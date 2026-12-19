#!/usr/bin/env python3
"""Exercise Darwin block I/O on an owned, freshly attached virtual partition.
No parameters, no elevation, no format, fix or force-unmount on a device.
"""

import json
import os
import plistlib
import re
import select
import shutil
import struct
import subprocess as sp
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TOOLS = ROOT / "vendor/ntfs-3g/bin"


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def plist(*args):
    return plistlib.loads(sp.check_output(args, timeout=30))


def attached(image, node):
    images = plist("/usr/bin/hdiutil", "info", "-plist")["images"]
    return any(
        item.get("image-path") == str(image)
        and node in [part.get("dev-entry") for part in item.get("system-entities", [])]
        for item in images
    )


def event(child):
    require(select.select([child.stdout], [], [], 45)[0], "missing CLI event")
    return json.loads(child.stdout.readline())


def run():
    require(os.geteuid() != 0, "run as a normal user")
    base = Path(tempfile.mkdtemp(dir="/private/tmp", prefix="localnfs-virtual-"))
    standalone = base / "partition.raw"
    image = base / "test.img"
    mount = base / "mount"
    mount.mkdir()
    print("scratch", base, flush=True)
    with standalone.open("xb") as f:
        f.truncate(96 * 1024**2)
    require(
        standalone.is_file() and not standalone.is_symlink(),
        "not a private regular file",
    )
    sp.run(
        [TOOLS / "mkntfs", "-QF", "-L", "ScratchNTFS", standalone],
        capture_output=True,
        check=True,
    )
    # The only format operation above was on the private file. Construct
    # an MBR with one data partition before attaching it to macOS.
    with image.open("xb") as f:
        sector = bytearray(512)
        sector[446:462] = struct.pack(
            "<B3sB3sII",
            0,
            b"\0\x02\x00",
            7,
            b"\xfe\xff\xff",
            2048,
            standalone.stat().st_size // 512,
        )
        sector[510:] = b"\x55\xaa"
        f.write(sector)
        f.seek(2048 * 512)
        with standalone.open("rb") as src:
            shutil.copyfileobj(src, f)
    reply = plist(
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
    whole = next(n for n in nodes if re.fullmatch(r"/dev/disk[0-9]+", n))
    payload = os.urandom(1024 * 1024 + 77)
    try:
        partition = whole + "s1"
        require(
            partition in nodes and attached(image, partition),
            "partition identity mismatch",
        )
        info = plist("/usr/sbin/diskutil", "info", "-plist", partition)
        require(
            info["DeviceNode"] == partition
            and info.get("BusProtocol") == "Disk Image"
            and info.get("VolumeName") == "ScratchNTFS"
            and not info.get("MountPoint")
            and info["FilesystemType"] == "ntfs"
            and not info["WholeDisk"]
            and os.stat(partition).st_uid == os.getuid(),
            "not an owned NTFS test image",
        )
        media = plist("/usr/sbin/ioreg", "-a", "-r", "-c", "IOMedia", "-d", "1")
        key = next(
            v["IORegistryEntryID"]
            for v in media
            if v.get("BSD Name") == Path(partition).name
        )
        engine = ROOT / "target/release/localnfs"
        mismatch = sp.run(
            [
                engine,
                "--device",
                partition,
                "--media-id",
                str(key + 1),
                "--no-mount",
                "--json",
            ],
            capture_output=True,
            timeout=15,
            check=False,
        )
        require(
            mismatch.returncode != 0
            and json.loads(mismatch.stdout).get("code") == "DISCONNECTED",
            "wrong media ID was accepted",
        )
        child = sp.Popen(
            [
                engine,
                "--device",
                partition,
                "--media-id",
                str(key),
                "--json",
                "--no-mount",
                "--nobrowse",
            ],
            stdout=sp.PIPE,
            env=dict(os.environ, HOME=str(base)),
            bufsize=0,
        )
        mounted = False
        try:
            ready = event(child)
            require(ready["event"] == "ready", ready)
            sp.run(
                ["/sbin/mount_nfs", "-o", ready["options"], ready["source"], mount],
                check=True,
                timeout=30,
            )
            mounted = True
            require(
                os.path.ismount(mount) and attached(image, partition), "attachment lost"
            )
            with (mount / "block.bin").open("xb") as f:
                f.write(payload)
                f.flush()
                os.fsync(f.fileno())
            for i in range(70):
                (mount / f"delete-{i}").write_bytes(payload[:2048])
            for i in range(70):
                (mount / f"delete-{i}").unlink()
            require(not list(mount.glob("delete-*")), "incomplete block delete")
            require((mount / "block.bin").read_bytes() == payload, "readback mismatch")
        finally:
            if mounted:
                sp.run(["/sbin/umount", mount], check=True, timeout=30)
            if child.poll() is None:
                child.terminate()
                stopped = event(child)
                require(
                    stopped["event"] == "stopped" and child.wait(timeout=20) == 0,
                    stopped,
                )
    finally:
        require(
            not os.path.ismount(mount) and attached(image, whole),
            "retaining attached image for inspection",
        )
        sp.run(["/usr/bin/hdiutil", "detach", whole], check=True, timeout=30)
    extracted = base / "extracted.ntfs"
    with image.open("rb") as f, extracted.open("xb") as out:
        f.seek(2048 * 512)
        shutil.copyfileobj(f, out)
    require(
        sp.check_output([TOOLS / "ntfscat", extracted, "/block.bin"]) == payload,
        "post-detach mismatch",
    )
    sp.run([TOOLS / "ntfsfix", "--no-action", extracted], check=True)
    print(
        "PASS virtual block device, unaligned final write, fsync, detach and native readback"
    )
    shutil.rmtree(base)


if __name__ == "__main__":
    run()
