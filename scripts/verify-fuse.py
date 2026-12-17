#!/usr/bin/env python3
"""Compile an unchanged C callback example for three header versions, mount only RAM."""

import errno
import os
import signal
import subprocess as sp
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CRATE = ROOT / "crates/localnfs-fuse"


def check(value, message):
    if not value:
        raise RuntimeError(message)


def run(binary, folder, api):
    mount = folder / f"volume-{api}"
    mount.mkdir(mode=0o700)
    options = "nobrowse,noappledouble" if api == 312 else "nobrowse"
    proc = sp.Popen([binary, "-f", "-s", "-o", options, mount])
    try:
        deadline = time.monotonic() + 20
        while not os.path.ismount(mount):
            check(proc.poll() is None and time.monotonic() < deadline, "mount failed")
            time.sleep(0.05)
        check(
            (mount / "hello.txt").read_bytes() == b"Hello from LocalNFS!\n", "seed file"
        )
        stats = os.statvfs(mount)
        check(stats.f_blocks * stats.f_frsize == 128 * 1024**2, "capacity")
        directory = mount / "目录"
        directory.mkdir()
        path = directory / "文件.bin"
        data = os.urandom(800_001)
        with path.open("wb") as f:
            f.write(data)
            f.flush()
            os.fsync(f.fileno())
        check(path.read_bytes() == data, "readback")
        fork = bytes(range(256)) * 17
        for owner, key, value in [
            (path, "com.apple.ResourceFork", fork),
            (directory, "com.purentfs.directory", b"dir\0metadata"),
        ]:
            sp.run(
                ["/usr/bin/xattr", "-wx", key, value.hex(), owner],
                check=True,
                timeout=20,
            )
        path.chmod(0o600)
        check(path.stat().st_mode & 0o777 == 0o600, "chmod")
        stamp = 1713378505
        os.utime(path, (stamp, stamp))
        check(int(path.stat().st_mtime) == stamp, "mtime")
        os.truncate(path, 173)
        path.rename(directory / "published")
        directory.rename(mount / "moved")
        target = mount / "moved"
        entries = os.listdir(target)
        for owner, key, expected in [
            (target / "published", "com.apple.ResourceFork", fork),
            (target, "com.purentfs.directory", b"dir\0metadata"),
        ]:
            value = sp.check_output(["/usr/bin/xattr", "-px", key, owner], timeout=20)
            check(bytes.fromhex(value.decode()) == expected, ("xattr mismatch", key))
            sp.run(["/usr/bin/xattr", "-d", key, owner], check=True, timeout=20)
            listing = sp.check_output(["/usr/bin/xattr", owner], timeout=20).decode()
            check(key not in listing.splitlines(), ("xattr removal", key))
        check(entries == ["published"], ("unexpected sidecar", entries))
        if api == 312:
            try:
                (target / "._new").write_bytes(b"hidden")
            except OSError as e:
                check(e.errno in (errno.EPERM, errno.EACCES, errno.ENOENT), str(e))
            else:
                raise RuntimeError("sidecar write was accepted")
        check((target / "published").read_bytes() == data[:173], "truncated data")
        twin = target / "same-data"
        os.link(target / "published", twin)
        check(
            twin.samefile(target / "published") and twin.stat().st_nlink == 2,
            "hard link identity",
        )
        (target / "published").unlink()
        check(
            twin.read_bytes() == data[:173] and twin.stat().st_nlink == 1,
            "hard link removed early",
        )
        twin.unlink()
        target.rmdir()
        if api == 31:
            sp.run(["/sbin/umount", mount], check=True, timeout=20)
            check(proc.wait(timeout=10) == 0, "external detach")
    finally:
        if proc.poll() is None:
            proc.send_signal(signal.SIGTERM)
        check(proc.wait(timeout=20) == 0 and not os.path.ismount(mount), "unmount")
    mount.rmdir()
    print(
        "PASS FUSE_USE_VERSION",
        api,
        "read/write, statfs, fsync, mode, time, truncate, resource fork, directory xattr, rename, hard link, delete, detach",
    )


if __name__ == "__main__":
    check(os.geteuid() != 0, "use an unprivileged account")
    folder = Path(tempfile.mkdtemp(dir="/private/tmp", prefix="rnfs4-fuse-"))
    print("scratch", folder, flush=True)
    sp.run(
        ["cargo", "build", "--locked", "--release", "-p", "localnfs-fuse"],
        cwd=ROOT,
        check=True,
    )
    output = Path(os.getenv("CARGO_TARGET_DIR", ROOT / "target"))
    for api in [29, 31, 312]:
        program = folder / f"ram-{api}"
        sp.run(
            [
                "xcrun",
                "clang",
                "-std=gnu11",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-I",
                CRATE / "include",
                f"-DFUSE_USE_VERSION={api}",
                CRATE / "examples/ram.c",
                output / "release/liblocalnfs_fuse.a",
                "-o",
                program,
            ],
            check=True,
        )
        run(program, folder, api)
        program.unlink()
    folder.rmdir()
