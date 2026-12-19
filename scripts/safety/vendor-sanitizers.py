#!/usr/bin/python3
"""Build an isolated NTFS-3G dylib and run only the project's image tests."""

import argparse
import hashlib
import json
import os
import platform
import resource
import shutil
import signal
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
VENDOR = ROOT / "vendor" / "ntfs-3g"
HOST_ARCH = platform.machine()
TARGETS = {"arm64": "aarch64-apple-darwin", "x86_64": "x86_64-apple-darwin"}
VERSION = "ntfs-3g-2026.9.28"
SHA256 = "8a75293f07bf40df5701d296de32a4cb0e46d6ae135abb4f41b438df9868a390"
SUITES = ("images", "streams", "stream_io", "native_boundary", "batch", "safety_bridge")
FLAGS = ["-O1", "-g", "-fno-omit-frame-pointer", "-fno-sanitize-recover=all"]


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def output(*args):
    return subprocess.check_output(args, text=True, timeout=30)


def run(args, cwd, timeout, stdout=None, env=None):
    # Keep a timed-out compiler or test's own children inside the cleanup boundary.
    with subprocess.Popen(
        args, cwd=cwd, stdout=stdout, env=env, start_new_session=True
    ) as proc:
        try:
            status = proc.wait(timeout=timeout)
        except BaseException:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            raise
        if status:
            raise subprocess.CalledProcessError(status, args)


def check_instrumentation(path, ubsan=True):
    symbols = output("nm", "-u", path)
    require("__asan_report_" in symbols, f"{path} lacks ASan instrumentation")
    if ubsan:
        require("__ubsan_handle_" in symbols, f"{path} lacks UBSan instrumentation")


def build_library(work, vendor, asan_only):
    archive = VENDOR / "source" / f"{VERSION}.tar.gz"
    data = archive.read_bytes()
    require(hashlib.sha256(data).hexdigest() == SHA256, f"Wrong checksum for {archive}")
    subprocess.run(["tar", "-xzf", "-"], input=data, cwd=work, check=True, timeout=30)
    source = work / VERSION
    fixes = (VENDOR / "source" / "darwin-runlist.patch").read_bytes()
    fixes += (VENDOR / "source" / "localnfs-delete.patch").read_bytes()
    subprocess.run(
        ["/usr/bin/patch", "-F", "0", "-p1"],
        input=fixes,
        cwd=source,
        check=True,
        timeout=30,
    )
    shutil.copyfile(VENDOR / "source" / "config.h", source / "config.h")
    (vendor / "include").symlink_to(source / "include")
    (vendor / "source").symlink_to(source)

    # The existing fixture tools use @loader_path/../lib/libntfs-3g.91.dylib.
    # Give the diagnostic library a distinct, absolute install name so only the
    # test executables use it, independent of rpath order.
    (vendor / "bin").mkdir()
    for name in ("mkntfs", "ntfscp", "ntfscat", "ntfsfix"):
        shutil.copy(VENDOR / "bin" / name, vendor / "bin")
    (vendor / "lib").mkdir()
    shutil.copy(VENDOR / "lib" / "libntfs-3g.91.dylib", vendor / "lib")
    library = vendor / "lib" / "libntfs-3g.dylib"
    sources = sorted(
        p.relative_to(source)
        for p in (source / "libntfs-3g").glob("*.c")
        if p.name != "win32_io.c"
    )
    sanitizers = "address" if asan_only else "address,undefined"
    print(f"Building {VERSION} with -fsanitize={sanitizers}", flush=True)
    run(
        [
            "xcrun",
            "--sdk",
            "macosx",
            "clang",
            "-target",
            f"{HOST_ARCH}-apple-macos13.0",
            "-std=gnu11",
            "-fno-strict-aliasing",
            "-Werror=unguarded-availability",
            "-DHAVE_CONFIG_H",
            "-I.",
            "-Iinclude/ntfs-3g",
            *FLAGS,
            f"-fsanitize={sanitizers}",
            "-dynamiclib",
            "-install_name",
            library,
            "-compatibility_version",
            "92",
            "-current_version",
            "92",
            "-framework",
            "CoreFoundation",
            "-o",
            library,
            *sources,
        ],
        source,
        180,
    )
    check_instrumentation(library, ubsan=not asan_only)
    return library


def build_tests(work, library):
    target = TARGETS[HOST_ARCH]
    for name in ("Cargo.toml", "Cargo.lock"):
        shutil.copy(ROOT / name, work)
    shutil.copytree(ROOT / "crates", work / "crates")
    (work / ".cargo").mkdir()
    shutil.copy(ROOT / ".cargo" / "config.toml", work / ".cargo")
    # A corresponding-source archive replaces crates.io with vendor/cargo.
    # The instrumented NTFS library lives separately under vendor/ntfs-3g.
    bundled = ROOT / "vendor" / "cargo"
    if bundled.is_dir():
        (work / "vendor" / "cargo").symlink_to(bundled, target_is_directory=True)
    shutil.copy(
        ROOT / "scripts/safety/bridge.rs",
        work / "crates/localnfs-ntfs/tests/safety_bridge.rs",
    )

    # build.rs invokes xcrun directly; only alter the bridge command in this build.
    wrapper = work / "bin" / "xcrun"
    wrapper.parent.mkdir()
    wrapper.write_text(f"""#!/bin/bash
if [[ "$*" == *" -c src/bridge.c "* ]]; then
    set -- "$@" {" ".join(FLAGS)} -fsanitize=address,undefined
fi
exec /usr/bin/xcrun "$@"
""")
    wrapper.chmod(0o700)
    resources = output("xcrun", "--sdk", "macosx", "clang", "-print-resource-dir")
    runtime = Path(resources.strip()) / "lib/darwin"
    os.environ.update(
        PATH=f"{wrapper.parent}:{os.environ['PATH']}",
        CARGO_TARGET_DIR=str(work / "target"),
        CARGO_BUILD_BUILD_DIR=str(work / "target"),
        CARGO_ENCODED_RUSTFLAGS=f"-Clink-arg={runtime}/libclang_rt.asan_osx_dynamic.dylib\x1f"
        f"-Clink-arg=-Wl,-rpath,{runtime}",
    )
    args = [
        "cargo",
        "test",
        "--locked",
        "--offline",
        "-j2",
        "--no-run",
        "--target",
        target,
        "-p",
        "localnfs-ntfs",
        "--message-format=json-render-diagnostics",
    ]
    for suite in SUITES:
        args.extend(["--test", suite])
    with (work / "cargo.jsonl").open("w+") as messages:
        run(args, work, 300, stdout=messages)
        messages.seek(0)
        binaries = {
            msg["target"]["name"]: Path(msg["executable"])
            for msg in map(json.loads, messages)
            if msg["reason"] == "compiler-artifact" and msg.get("executable")
        }
    objects = list((work / "target").rglob("bridge.o"))
    require(len(objects) == 1, f"Expected one bridge.o, found {len(objects)}")
    check_instrumentation(objects[0])
    tests = []
    for suite in SUITES:
        require(suite in binaries, f"Missing test executable for {suite}")
        binary = binaries[suite]
        linked = output("otool", "-L", binary)
        require(
            str(library) in linked and "libclang_rt.asan_osx_dynamic.dylib" in linked,
            f"Missing diagnostic library or ASan runtime in {binary}",
        )
        tests.append(binary)
    return tests


def run_tests(work, tests):
    build_kib = int(output("du", "-sk", work).split()[0])
    print(
        f"Verified instrumented library and bridge; build uses {build_kib} KiB",
        flush=True,
    )
    require(build_kib < 1536 * 1024, "Insufficient scratch budget for image tests")
    # Exit nonzero on diagnostics without invoking Darwin's crash reporter.
    os.environ.update(
        ASAN_OPTIONS="halt_on_error=1:abort_on_error=0:quarantine_size_mb=64",
        UBSAN_OPTIONS="halt_on_error=1:abort_on_error=0:print_stacktrace=1",
    )
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    file_limit = min(128 << 20, resource.getrlimit(resource.RLIMIT_FSIZE)[0])
    resource.setrlimit(resource.RLIMIT_FSIZE, (file_limit, file_limit))
    passed, failed = 0, []
    # A sanitizer stops its process immediately. Isolate cases so the remaining
    # regressions still run and even an aborted case leaves no image behind.
    for test in tests:
        listing = output(test, "--list", "--format", "terse").splitlines()
        cases = [
            line.removesuffix(": test") for line in listing if line.endswith(": test")
        ]
        require(cases, f"No test cases in {test}")
        print(f"Running {len(cases)} cases from {test.name}", flush=True)
        for case in cases:
            with tempfile.TemporaryDirectory(dir=work / "tmp") as tmp:
                try:
                    run(
                        [test, "--exact", case, "--test-threads=1"],
                        work / "crates/localnfs-ntfs",
                        30,
                        env=dict(os.environ, TMPDIR=tmp),
                    )
                    passed += 1
                except (
                    subprocess.CalledProcessError,
                    subprocess.TimeoutExpired,
                ) as error:
                    print(error, file=sys.stderr)
                    failed.append(f"{test.name}::{case}")
    print(f"{passed} passed, {len(failed)} failed", flush=True)
    if failed:
        sys.exit("\n".join(failed))


def interrupted(signum, _frame):
    sys.exit(128 + signum)


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument(
        "--vendor-asan-only",
        action="store_true",
        help="omit UBSan on NTFS-3G only; the bridge keeps both sanitizers",
    )
    args = parser.parse_args()
    require(
        os.geteuid() and platform.system() == "Darwin" and HOST_ARCH in TARGETS,
        "Use a regular user on Apple Silicon or Intel macOS",
    )
    for signum in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(signum, interrupted)
    os.umask(0o077)
    for name in (
        "CPATH",
        "C_INCLUDE_PATH",
        "LIBRARY_PATH",
        "SDKROOT",
        "RUSTFLAGS",
        "DYLD_LIBRARY_PATH",
        "DYLD_FALLBACK_LIBRARY_PATH",
        "DYLD_INSERT_LIBRARIES",
        "LOCALNFS_NTFS_TEST_ABRUPT_EXIT",
    ):
        os.environ.pop(name, None)
    with tempfile.TemporaryDirectory(prefix="localnfs-vendor-", dir="/tmp") as tmp:
        work = Path(tmp).resolve()
        (work / "tmp").mkdir()
        os.environ.update(
            PATH=f"{Path.home()}/.cargo/bin:/usr/bin:/bin:/usr/sbin:/sbin",
            TMPDIR=str(work / "tmp"),
            MACOSX_DEPLOYMENT_TARGET="13.0",
            LC_ALL="en_US.UTF-8",
            CARGO_NET_OFFLINE="true",
            CARGO_INCREMENTAL="0",
            CARGO_PROFILE_TEST_DEBUG="1",
            RUSTUP_AUTO_INSTALL="0",
        )
        vendor = work / "vendor" / "ntfs-3g"
        vendor.mkdir(parents=True)
        library = build_library(work, vendor, args.vendor_asan_only)
        tests = build_tests(work, library)
        run_tests(work, tests)


if __name__ == "__main__":
    try:
        main()
    except (OSError, subprocess.SubprocessError) as error:
        sys.exit(str(error))
