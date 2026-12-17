#!/usr/bin/env python3
"""LocalNFS vs FUSE-T on one real, empty, external NTFS test partition.

Run with sudo, on a partition that holds nothing you need:

    sudo ./scripts/compare-device.py --device auto --expect-bytes BYTES \
        --legacy-bin /path/to/fuse-t/bin

BYTES is the partition's TotalSize from `diskutil info -plist`. --legacy-bin
is a directory containing FUSE-T's `ntfs-3g` and `go-nfsv4`.

Refuses unless the device is an external USB NTFS partition of exactly
--expect-bytes with under 4 GiB in use. Never formats or repairs. Writes only
inside new top-level localnfs-bench-* folders that it deletes again, then
checks the volume with `ntfsfix --no-action` and hands it back to macOS.

--image PATH rehearses the whole plan on an NTFS image file without sudo.
"""

import argparse
import hashlib
import json
import os
import plistlib
import re
import secrets
import select
import signal
import statistics
import subprocess as sp
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
ENGINE = ROOT / "target/release/localnfs"
LEGACY = None  # set from --legacy-bin
TOOLS = ROOT / "vendor/ntfs-3g/bin"
MIB = 1024 * 1024
IMAGE_MODE = False  # --image: rehearse the whole plan on an image file, no sudo
BLOCK = 524288


def note(case, **fields):
    print(json.dumps({"case": case, **fields}, ensure_ascii=False), flush=True)


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def info(device):
    return plistlib.loads(sp.check_output(["/usr/sbin/diskutil", "info", "-plist", device]))


def mounted(device):
    out = sp.run(["/sbin/mount"], capture_output=True, text=True).stdout
    return [line for line in out.splitlines() if line.startswith(device + " ")]


def release(device):
    if IMAGE_MODE:
        return
    # macOS's own read-only NTFS mount, or a Disk Arbitration remount.
    for _ in range(3):
        if not mounted(device):
            return
        sp.run(["/usr/sbin/diskutil", "unmount", device], capture_output=True)
        time.sleep(1)
    require(not mounted(device), f"{device} is still mounted by another driver")


def find_device(expect):
    # "--device auto": the one external USB NTFS partition of exactly this size.
    listing = plistlib.loads(sp.check_output(
        ["/usr/sbin/diskutil", "list", "-plist", "external", "physical"]))
    found = []
    for disk in listing.get("AllDisksAndPartitions", []):
        for part in disk.get("Partitions", []):
            node = "/dev/" + part["DeviceIdentifier"]
            d = info(node)
            if (d.get("FilesystemType") == "ntfs" and d.get("TotalSize") == expect
                    and d.get("BusProtocol") == "USB" and not d.get("Internal", True)):
                found.append(node)
    require(len(found) == 1, f"expected exactly one matching partition, found {found}")
    return found[0]


def check_device(device, expect):
    d = info(device)
    whole = info(d["ParentWholeDisk"])
    used = d["TotalSize"] - d.get("FreeSpace", d.get("APFSContainerFree", 0))
    facts = {
        "node": d["DeviceNode"],
        "media": whole.get("MediaName"),
        "protocol": d.get("BusProtocol"),
        "internal": d.get("Internal"),
        "fs": d.get("FilesystemType"),
        "bytes": d["TotalSize"],
        "used": used,
    }
    note("device", **facts)
    require(
        d["DeviceNode"] == device
        and not d["WholeDisk"]
        and not d.get("Internal", True)
        and d.get("BusProtocol") == "USB"
        and d.get("FilesystemType") == "ntfs"
        and d["TotalSize"] == expect
        and 0 <= used < 4096 * MIB,
        f"refusing device {facts}",
    )


class Engine:
    def __init__(self, label, device, mount, uid, gid, extra=()):
        self.label, self.device, self.mount = label, device, mount
        self.uid, self.gid, self.extra = uid, gid, list(extra)
        self.child = None

    def __enter__(self):
        release(self.device)
        require(not os.path.ismount(self.mount), f"{self.mount} busy")
        if self.label.startswith("FUSE-T"):
            self.mount.mkdir(mode=0o755, exist_ok=True)
            options = f"no_detach,nobrowse,nosuid,nodev,uid={self.uid},gid={self.gid},rwsize={BLOCK}"
            env = dict(os.environ, FUSE_NFSSRV_PATH=str(LEGACY / "go-nfsv4"))
            self.child = sp.Popen(
                [LEGACY / "ntfs-3g", self.device, self.mount, "-o", options],
                env=env, stdout=sp.DEVNULL, stderr=sp.DEVNULL,
            )
            deadline = time.monotonic() + 30
            while not os.path.ismount(self.mount):
                require(self.child.poll() is None and time.monotonic() < deadline,
                        "FUSE-T mount failed")
                time.sleep(0.05)
        else:
            self.child = sp.Popen(
                [ENGINE, "--image" if IMAGE_MODE else "--device", self.device, "--mount", self.mount,
                 "--uid", str(self.uid), "--gid", str(self.gid), "--nobrowse",
                 "--rsize", str(BLOCK), "--wsize", str(BLOCK), "--json", *self.extra],
                stdout=sp.PIPE, stderr=sp.DEVNULL, bufsize=0,
            )
            event = self.event()
            require(event.get("event") == "ready", event)
            require(os.path.ismount(self.mount), "missing kernel mount")
        return self.mount

    def event(self):
        require(select.select([self.child.stdout], [], [], 60)[0], "missing CLI event")
        return json.loads(self.child.stdout.readline())

    def __exit__(self, *exc):
        if self.label.startswith("FUSE-T"):
            if os.path.ismount(self.mount):
                sp.run(["/sbin/umount", self.mount], check=True, timeout=60)
            require(self.child.wait(timeout=60) == 0, "FUSE-T close failed")
            try:
                self.mount.rmdir()
            except OSError:
                pass
        else:
            self.child.send_signal(signal.SIGTERM)
            stopped = self.event()
            require(stopped.get("event") == "stopped", stopped)
            require(self.child.wait(timeout=60) == 0, "LocalNFS close failed")
        require(not os.path.ismount(self.mount), "still mounted")


def sha(path):
    h = hashlib.sha256()
    with path.open("rb") as f:
        while b := f.read(MIB):
            h.update(b)
    return h.hexdigest()


LEFTOVER = re.compile(r"localnfs-bench-[0-9a-f]{8}")


def gone(call, path):
    # macOS's NFS client deletes or renames a "._" companion together with
    # its file, so a listed "._" entry can vanish before it is reached.
    try:
        call(path)
    except FileNotFoundError:
        pass


def remove_tree(top):
    # Owners before "._" companions: LocalNFS refuses to delete a companion
    # whose owner still exists, and removes it together with the owner.
    entries = sorted(os.scandir(top), key=lambda e: e.name.startswith("._"))
    for entry in entries:
        if entry.is_dir(follow_symlinks=False):
            remove_tree(Path(entry.path))
        else:
            gone(os.unlink, entry.path)
    os.rmdir(top)


def sweep(engine):
    # Only this script's own folders, left by an interrupted earlier run.
    with engine as mount:
        for entry in os.listdir(mount):
            if LEFTOVER.fullmatch(entry):
                remove_tree(mount / entry)
                note("removed_leftover", folder=entry)


def trial(engine, folder, chunks, digest):
    m = {}
    with engine as mount:
        top = mount / folder
        top.mkdir()
        stream = top / "stream.bin"
        t = time.monotonic()
        with stream.open("xb") as f:
            for data in chunks:
                f.write(data)
            f.flush()
            os.fsync(f.fileno())
        m["write_fsync_mib_s"] = round(len(chunks) / (time.monotonic() - t), 1)
        files = top / "files"
        names = [f"{i:07}资料-{'x' * (i % 30)}.txt" for i in range(500)]
        t = time.monotonic()
        files.mkdir()
        for i, name in enumerate(names):
            (files / name).write_bytes(str(i).encode())
        m["create_500_s"] = round(time.monotonic() - t, 3)
        t = time.monotonic()
        for name in names[0:300:3]:
            os.rename(files / name, files / ("r" + name))
        m["rename_100_s"] = round(time.monotonic() - t, 3)
        t = time.monotonic()
        for name in names[1:300:3]:
            os.unlink(files / name)
        m["delete_100_s"] = round(time.monotonic() - t, 3)
        t = time.monotonic()
        for _ in range(3):
            for entry in os.scandir(files):
                if not entry.name.startswith("._"):
                    entry.stat()
        m["stat_3x_s"] = round(time.monotonic() - t, 3)
        t = time.monotonic()
        sub = top / "dirs"
        sub.mkdir()
        for i in range(50):
            (sub / f"d{i}").mkdir()
        for i in range(50):
            os.rmdir(sub / f"d{i}")
        os.rmdir(sub)
        m["mkdir_rmdir_50_s"] = round(time.monotonic() - t, 3)
    with engine as mount:
        top = mount / folder
        t = time.monotonic()
        require(sha(top / "stream.bin") == digest, "remount hash mismatch")
        m["reopen_read_hash_mib_s"] = round(len(chunks) / (time.monotonic() - t), 1)
        t = time.monotonic()
        kept = [s for s in os.listdir(top / "files") if not s.startswith("._")]
        require(len(kept) == 400, f"expected 400 entries, saw {len(kept)}")
        m["list_ms"] = round(1000 * (time.monotonic() - t), 1)
        # Remove everything this trial wrote. Not timed.
        remove_tree(top)
    return m


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--device")
    p.add_argument("--expect-bytes", type=int)
    p.add_argument("--image", type=Path, help="rehearsal on an NTFS image file")
    p.add_argument("--mount", type=Path, default=Path("/Volumes/RNFS-Bench"))
    p.add_argument("--mib", type=int, default=1024, help="size of the stream file")
    p.add_argument("--legacy-bin", type=Path, required=True,
                   help="directory with FUSE-T's ntfs-3g and go-nfsv4")
    p.add_argument("--rounds", type=int, default=2)
    a = p.parse_args()
    global IMAGE_MODE, LEGACY
    IMAGE_MODE = a.image is not None
    LEGACY = a.legacy_bin.resolve(strict=True)
    if IMAGE_MODE:
        require(a.device is None and os.geteuid() != 0, "--image runs without sudo")
        a.device = str(a.image.resolve(strict=True))
        uid, gid = os.getuid(), os.getgid()
    else:
        require(a.device and a.expect_bytes, "--device and --expect-bytes are required")
        if a.device == "auto":
            a.device = find_device(a.expect_bytes)
        require(os.geteuid() == 0, "run with sudo")
        uid, gid = int(os.environ["SUDO_UID"]), int(os.environ["SUDO_GID"])
    for path in (ENGINE, LEGACY / "ntfs-3g", LEGACY / "go-nfsv4", TOOLS / "ntfsfix"):
        require(path.is_file() and os.access(path, os.X_OK), path)
    if not IMAGE_MODE:
        check_device(a.device, a.expect_bytes)
    mount = a.mount
    require(a.mib % 16 == 0, "--mib must be a multiple of 16")
    chunks = [os.urandom(MIB) for _ in range(16)] * (a.mib // 16)
    h = hashlib.sha256()
    for c in chunks:
        h.update(c)
    digest = h.hexdigest()
    plan = []
    for n in range(a.rounds):
        pair = [("LocalNFS", ()), ("FUSE-T", ())]
        plan += pair if n % 2 == 0 else pair[::-1]
    plan.append(("LocalNFS-full", ("--durability", "full")))
    results = {}
    try:
        sweep(Engine("LocalNFS", a.device, mount, uid, gid))
        for index, (label, extra) in enumerate(plan, 1):
            folder = f"localnfs-bench-{secrets.token_hex(4)}"
            note("start", engine=label, trial=index, folder=folder)
            engine = Engine(label, a.device, mount, uid, gid, extra)
            m = trial(engine, folder, chunks, digest)
            note("trial", engine=label, trial=index, **m)
            results.setdefault(label, []).append(m)
        for label, rows in results.items():
            note("median", engine=label,
                 **{k: statistics.median(r[k] for r in rows) for k in rows[0]})
    finally:
        release(a.device)
        check = sp.run([TOOLS / "ntfsfix", "--no-action", a.device],
                       capture_output=True, text=True)
        note("ntfsfix_no_action", returncode=check.returncode,
             tail=check.stdout.strip().splitlines()[-1:] if check.stdout else [])
        if not IMAGE_MODE:
            sp.run(["/usr/sbin/diskutil", "mount", a.device], capture_output=True)
            note("restored", mounts=mounted(a.device))


if __name__ == "__main__":
    try:
        main()
    except Exception as e:  # report and exit non-zero for the log
        note("error", message=str(e))
        sys.exit(1)
