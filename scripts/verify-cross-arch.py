#!/usr/bin/env python3
"""Mount one disposable image alternately with both slices of a Universal 2 build."""

import argparse
import importlib.util
import os
import shutil
import tempfile
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "verify", Path(__file__).with_name("verify-macos.py")
)
v = importlib.util.module_from_spec(spec)
spec.loader.exec_module(v)


def extract(package, base, arch):
    # Thin the CLI so that posix_spawn of the worker also uses the selected CPU.
    engine = base / arch / "localnfs"
    engine.parent.mkdir()
    (engine.parent / "lib").symlink_to(package / "lib", target_is_directory=True)
    v.run("/usr/bin/lipo", package / "localnfs", "-thin", arch, "-output", engine)
    v.run("/usr/bin/codesign", "--verify", "--strict", engine)
    v.run(engine, "--version")
    return engine


def round_trip(package, base):
    arm = extract(package, base, "arm64")
    intel = extract(package, base, "x86_64")
    image = v.make_image(base, "CrossArch", 64)
    data = os.urandom(v.MIB + 73)
    suffix = b"\0x86_64"
    attrs = {
        "com.apple.ResourceFork": bytes(range(256)) * 5,
        "com.localnfs.test": b"\x00\xffmac",
    }
    name = "跨架构.bin"
    moved = "改名.bin"

    def check(path, payload):
        v.require(path.read_bytes() == payload, "content changed across architectures")
        for key, value in attrs.items():
            raw = v.run("/usr/bin/xattr", "-px", key, path)
            v.require(bytes.fromhex(raw.decode()) == value, key)

    with v.mounted(arm, base, image) as (root, _):
        (root / name).write_bytes(data)
        for key, value in attrs.items():
            v.run("/usr/bin/xattr", "-wx", key, value.hex(), root / name)
    with v.mounted(intel, base, image) as (root, _):
        check(root / name, data)
        (root / name).rename(root / moved)
        with (root / moved).open("ab") as f:
            f.write(suffix)
            f.flush()
            os.fsync(f.fileno())
    before = v.sha(image)
    with v.mounted(arm, base, image, "--read-only") as (root, _):
        v.require(not (root / name).exists(), "old name survived rename")
        check(root / moved, data + suffix)
    v.require(before == v.sha(image), "read-only remount changed image")
    v.run(v.TOOLS / "ntfsfix", "--no-action", image)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "package", type=Path, nargs="?", default=v.ROOT / "target/universal2/release"
    )
    args = parser.parse_args()
    v.require(os.geteuid() != 0, "run as a regular user")
    scratch = Path(tempfile.mkdtemp(dir="/private/tmp", prefix="localnfs-cross-"))
    print("scratch", scratch, flush=True)
    round_trip(args.package.resolve(), scratch)
    v.require(str(scratch) not in v.run("/sbin/mount").decode(), "mount still active")
    shutil.rmtree(scratch)
    print("PASS arm64 → x86_64 → arm64 content, rename, fsync, xattrs and resource fork")
