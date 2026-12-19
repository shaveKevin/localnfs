#!/usr/bin/env python3
"""Recover a torn test partition through the restricted CLI and macOS NFS.

No device, path or journal can be supplied as input. Run as a normal user.
"""

import importlib.util
import json
import os
import re
import shutil
import struct
import subprocess as sp
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location(
    "virtual", ROOT / "scripts/verify-device.py"
)
virtual = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(virtual)
require = virtual.require


def fixture(base, portable):
    env = dict(
        os.environ,
        TMPDIR=str(base),
        LOCALNFS_TEST_REDO="512.media-redo_applied" if portable else "512.redo_applied",
    )
    child = sp.run(
        [
            "cargo",
            "test",
            "--locked",
            "--release",
            "-p",
            "localnfs-ntfs",
            "--lib",
            "crash::delete_crash::logged_power_loss",
            "--",
            "--exact",
            "--nocapture",
        ],
        cwd=ROOT,
        env=env,
        check=False,
        capture_output=True,
        text=True,
        timeout=180,
    )
    require(child.returncode and "exit status: 73" in child.stderr, child.stderr[-800:])
    (scratch,) = base.glob("localnfs-ntfs-*")
    require(
        scratch.is_dir() and not scratch.is_symlink(), "unexpected temporary directory"
    )
    old = (scratch / "stable").read_bytes()
    new = (scratch / "test.img").read_bytes()
    data = bytearray(old)
    require(len(new) == len(old) == 64 * 1024**2, "unexpected image size")
    diff = [p for p in range(0, len(new), 512) if old[p : p + 512] != new[p : p + 512]]
    if portable:
        # Preserve the already-stable stream, tear only actual NTFS
        # home sectors. Discard the host journal before recovery.
        log = scratch / "host.log"
        record = log.read_bytes()
        count = struct.unpack_from("<Q", record, 80)[0]
        diff = [
            struct.unpack_from("<Q", record, 88 + i * 1032)[0] for i in range(count)
        ]
        require(
            all(p % 512 == 0 and 4096 <= p <= len(new) - 512 for p in diff),
            "bad offsets",
        )
        data = bytearray(new)
        for p in diff:
            data[p : p + 512] = old[p : p + 512]
        log.unlink()
    for p in diff[::-2]:
        data[p : p + 256] = new[p : p + 256]
    require(data not in (old, new), "missing partial write")
    damaged = base / "damaged.ntfs"
    damaged.write_bytes(data)
    raw = sp.run(
        [virtual.TOOLS / "ntfscat", "-f", damaged, "/unrelated"],
        check=False,
        capture_output=True,
    )
    require(
        not raw.returncode and raw.stdout == bytes([0xB7]) * 16385,
        "unrelated root damage",
    )
    child_path = sp.run(
        [virtual.TOOLS / "ntfscat", "-f", damaged, "/batch/keep"],
        check=False,
        capture_output=True,
    )
    require(
        child_path.returncode and not child_path.stdout, "damage was not reproduced"
    )
    engine = Path(
        os.environ.get("LOCALNFS_TEST_ENGINE", ROOT / "target/release/localnfs")
    )
    copy = base / "portable.ntfs"
    args = [engine, "--image", damaged, "--recover-deletes", scratch / "host.log", copy]
    if portable:
        args = [engine, "--image", damaged, "--recover-portable", copy]
    result = sp.run(args, check=True, capture_output=True, timeout=30)
    require(
        json.loads(result.stdout)["dirty"] and copy.read_bytes() == new,
        "invalid recovery image",
    )
    require(
        sp.run(args, check=False, capture_output=True, timeout=30).returncode != 0,
        "replaced output",
    )
    require(
        damaged.read_bytes() == data and copy.read_bytes() == new,
        "input or copy changed",
    )
    for path, expected in [
        ("/unrelated", bytes([0xB7]) * 16385),
        ("/batch/keep", bytes([0xA6]) * 8193),
    ]:
        content = sp.run(
            [virtual.TOOLS / "ntfscat", "-f", copy, path],
            capture_output=True,
            check=True,
        )
        require(content.stdout == expected, "incorrect file on standalone image")
    mbr = bytearray(2048 * 512)
    mbr[446:462] = struct.pack(
        "<B3sB3sII", 0, b"\0\x02\x00", 7, b"\xfe\xff\xff", 2048, len(data) // 512
    )
    mbr[510:512] = b"\x55\xaa"
    image = base / "recovery.img"
    image.write_bytes(mbr + data)
    directory = base / ".localnfs-deletes"
    directory.mkdir(mode=0o700)
    wal = directory / f"mbr-{int.from_bytes(data[72:80], 'little'):016x}.wal"
    if portable:
        wal.touch(mode=0o600)
    else:
        shutil.copy(scratch / "host.log", wal)
    return image, wal


def run(portable):
    require(os.geteuid() != 0, "run as normal user")
    base = Path(tempfile.mkdtemp(dir="/private/tmp", prefix="localnfs-recovery-"))
    print("scratch", base, flush=True)
    image, wal = fixture(base, portable)
    mount = base / "mount"
    mount.mkdir()
    original = image.read_bytes(), wal.read_bytes()
    reply = virtual.plist(
        "/usr/bin/hdiutil",
        "attach",
        "-nomount",
        "-plist",
        "-noautofsck",
        "-imagekey",
        "diskimage-class=CRawDiskImage",
        image,
    )
    nodes = [d["dev-entry"] for d in reply["system-entities"]]
    (whole,) = [n for n in nodes if re.fullmatch(r"/dev/disk[0-9]+", n)]
    part = whole + "s1"
    try:
        require(part in nodes and virtual.attached(image, part), "attachment mismatch")
        info = virtual.plist("/usr/sbin/diskutil", "info", "-plist", part)
        require(
            info["DeviceNode"] == part
            and info.get("BusProtocol") == "Disk Image"
            and not info.get("MountPoint")
            and os.stat(part).st_uid == os.getuid(),
            "not ours",
        )
        media = virtual.plist("/usr/sbin/ioreg", "-a", "-r", "-c", "IOMedia", "-d", "1")
        (key,) = [
            v["IORegistryEntryID"]
            for v in media
            if v.get("BSD Name") == Path(part).name
        ]
        engine = Path(
            os.environ.get("LOCALNFS_TEST_ENGINE", ROOT / "target/release/localnfs")
        )
        args = [
            engine,
            "--device",
            part,
            "--media-id",
            str(key),
            "--json",
            "--no-mount",
            "--nobrowse",
        ]
        env = dict(os.environ, HOME=str(base))
        # The optional stable-socket session opens its own volume. It
        # must not bypass the broker's protection against a pending WAL.
        restart = base / "restart"
        restart.mkdir(mode=0o700)
        for extra in ([], ["--recovery-dir", restart]):
            refused = sp.run(
                [*args, *extra], check=False, capture_output=True, timeout=30, env=env
            )
            require(
                refused.returncode
                and json.loads(refused.stdout)["code"]
                == "DELETE_RECOVERY",
                refused.stdout,
            )
        if not portable:
            # Refuse altered metadata and a damaged record pair before
            # publishing any endpoint. Mutate only the temporary host log.
            complete = wal.read_bytes()
            mirror = int.from_bytes(complete[8:16], "little")
            require(mirror * 2 == len(complete), "expected one pair")
            damaged = bytearray(complete)
            damaged[0] ^= 1
            damaged[mirror] ^= 1
            for name, value in [("bad-pair", damaged), ("truncated", complete[:-1])]:
                wal.write_bytes(value)
                bad = sp.run(
                    [*args, "--read-only"],
                    env=env,
                    timeout=20,
                    check=False,
                    capture_output=True,
                )
                require(bad.returncode and json.loads(bad.stdout)["code"] == "IO", name)
            wal.write_bytes(complete)
            alias = base / "alias"
            os.link(wal, alias)
            refused = sp.run(
                [*args, "--read-only"],
                env=env,
                timeout=20,
                check=False,
                capture_output=True,
            )
            require(
                refused.returncode and json.loads(refused.stdout)["code"] == "IO",
                "hard-linked log accepted",
            )
            alias.unlink()
        child = sp.Popen([*args, "--read-only"], stdout=sp.PIPE, env=env, bufsize=0)
        try:
            ready = virtual.event(child)
            require(ready["event"] == "ready" and ready["readOnly"], ready)
            sp.run(
                ["/sbin/mount_nfs", "-o", ready["options"], ready["source"], mount],
                check=True,
                timeout=30,
            )
            require(
                os.path.ismount(mount) and virtual.attached(image, part), "lost mount"
            )
            require(os.statvfs(mount).f_flag & os.ST_RDONLY, "mount writable")
            require(
                (mount / "unrelated").read_bytes() == bytes([0xB7]) * 16385,
                "root mismatch",
            )
            require(
                (mount / "batch/keep").read_bytes() == bytes([0xA6]) * 8193,
                "child mismatch",
            )
            require(os.listdir(mount / "batch") == ["keep"], "directory mismatch")
        finally:
            if os.path.ismount(mount):
                sp.run(["/sbin/umount", mount], check=True, timeout=30)
            if child.poll() is None:
                child.terminate()
                require(
                    virtual.event(child)["event"] == "stopped"
                    and child.wait(timeout=20) == 0,
                    "unclean shutdown",
                )
    finally:
        require(
            not os.path.ismount(mount) and virtual.attached(image, whole),
            "unsafe detach",
        )
        sp.run(["/usr/bin/hdiutil", "detach", whole], check=True, timeout=30)
    require(original == (image.read_bytes(), wal.read_bytes()), "source changed")
    shutil.rmtree(base)
    print(
        ("portable" if portable else "host"),
        "PASS: raw lookup failed, RW refused, managed RO recovered both files, image and WAL unchanged",
    )


if __name__ == "__main__":
    run(False)
    run(True)
