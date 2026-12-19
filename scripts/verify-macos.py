#!/usr/bin/env python3
"""Black-box macOS NFS tests. No device paths, sudo or preexisting images."""

import argparse
import ctypes
import errno
import fcntl
import hashlib
import json
import os
import select
import shutil
import signal
import sqlite3
import struct
import subprocess as sp
import sys
import tempfile
import time
import unicodedata
from contextlib import closing, contextmanager
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TOOLS = ROOT / "vendor/ntfs-3g/bin"
MIB = 1 << 20
records = []


def note(case, **values):
    result = {"case": case, **values}
    records.append(result)
    print(json.dumps(result, ensure_ascii=False), flush=True)


def run(*args, **kwargs):
    return sp.run(args, capture_output=True, check=True, timeout=60, **kwargs).stdout


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def sha(path):
    h = hashlib.sha256()
    with path.open("rb") as f:
        while data := f.read(MIB):
            h.update(data)
    return h.hexdigest()


def make_image(base, name, mib):
    path = base / (name + ".raw")
    with path.open("xb") as f:
        f.truncate(mib * MIB)
    require(
        path.is_file() and not path.is_symlink() and path.parent == base,
        "unsafe test image",
    )
    run(TOOLS / "mkntfs", "-QF", "-L", name, path)
    return path


def event(proc, timeout=35):
    if not select.select([proc.stdout], [], [], timeout)[0]:
        raise TimeoutError(f"No engine reply (pid {proc.pid})")
    line = proc.stdout.readline()
    if not line:
        raise RuntimeError(f"Engine exited without an event ({proc.poll()})")
    return json.loads(line)


def cmd(exe, image, mount, *opts):
    return [exe, "--image", image, "--mount", mount, "--json", "--nobrowse", *opts]


def reject(exe, image, mount, code, *opts):
    p = sp.run(
        cmd(exe, image, mount, *opts), timeout=25, capture_output=True, check=False
    )
    response = json.loads(p.stdout)
    require(p.returncode != 0 and response.get("code") == code, (code, response))


@contextmanager
def mounted(exe, base, image, *opts, name="挂载测试"):
    mount = base / name
    log = base / (name + ".log")
    with log.open("ab") as out:
        p = sp.Popen(
            cmd(exe, image, mount, *opts), stdout=sp.PIPE, stderr=out, bufsize=0
        )
        try:
            reply = event(p)
            require(reply["event"] == "ready" and reply["mount"] == str(mount), reply)
            require(
                reply["source"].startswith("</private/tmp/localnfs-"),
                "not a private endpoint",
            )
            require(os.path.ismount(mount), "missing kernel mount")
            yield mount, p
        finally:
            if p.poll() is None:
                p.send_signal(signal.SIGTERM)
                stopped = event(p)
                require(stopped["event"] == "stopped", (stopped, p.pid, mount))
            require(p.wait(timeout=30) == 0 and not os.path.ismount(mount), log)
            p.stdout.close()


def check_busy(p, mount):
    with (mount / "busy").open("wb") as f:
        f.write(b"before")
        f.flush()
        os.fsync(f.fileno())
        p.terminate()
        reply = event(p)
        require(reply.get("code") == "BUSY" and p.poll() is None, reply)
        f.write(b"after")
    require((mount / "busy").read_bytes() == b"beforeafter", "busy unmount lost data")
    note("busy-keeps-serving")


def check_lock(path):
    with path.open("r+b") as f:
        fcntl.lockf(f, fcntl.LOCK_EX | fcntl.LOCK_NB, 8)
        proc = sp.run(
            [
                sys.executable,
                "-c",
                """
import errno,fcntl,sys
with open(sys.argv[1], 'r+b') as f:
    try: fcntl.lockf(f,fcntl.LOCK_EX|fcntl.LOCK_NB,8)
    except OSError as e: sys.exit(0 if e.errno in (errno.EACCES,errno.EAGAIN) else 3)
    sys.exit(2)
""",
                str(path),
            ],
            timeout=20,
            check=False,
        )
        require(proc.returncode == 0, "conflicting byte range lock succeeded")
    note("cross-process-lock")


def set_birthtime(path, secs, nanos):
    # Darwin attrlist and 64-bit timespec. Test the native API directly:
    # copy tools need not issue a request to preserve the source birth time.
    attr = struct.pack("HHIIIII", 5, 0, 0x200, 0, 0, 0, 0)  # ATTR_CMN_CRTIME
    value = struct.pack("qq", secs, nanos)
    native = ctypes.CDLL(None, use_errno=True).setattrlist
    native.argtypes = [
        ctypes.c_char_p,
        ctypes.c_void_p,
        ctypes.c_void_p,
        ctypes.c_size_t,
        ctypes.c_ulong,
    ]
    if native(os.fsencode(path), attr, value, len(value), 0):
        code = ctypes.get_errno()
        raise OSError(code, os.strerror(code), path)


def filesystem(exe, base):
    image = make_image(base, "one", 160)
    second = make_image(base, "two", 64)
    payload = bytes(range(256)) * 4096 + b"cross-boundary"
    hidden = base / "hidden"
    hidden.write_bytes(b"keep existing metadata")
    run(TOOLS / "ntfscp", image, hidden, "/._kept")
    with mounted(exe, base, image, "--no-appledouble") as (m, p):
        params = run("/usr/bin/nfsstat", "-m", m).decode()
        require("rsize=524288" in params and "wsize=524288" in params, params)
        stats = os.statvfs(m)
        total = stats.f_blocks * stats.f_frsize
        require(150 * MIB < total <= 160 * MIB, f"bad total bytes {total}")
        note("kernel-mount", capacity=total, available=stats.f_bavail * stats.f_frsize)
        reject(exe, image, base / "duplicate", "BUSY")
        require(
            "._kept" not in os.listdir(m) and not (m / "._kept").exists(),
            "AppleDouble visible",
        )
        try:
            (m / "._new").write_bytes(payload)
        except OSError:
            pass
        else:
            raise RuntimeError("sidecar write silently succeeded")
        with mounted(exe, base, second, name="第二个卷") as (other, _):
            (other / "file").write_bytes(b"second")
            require(not (m / "file").exists(), "cross-volume leak")
            (m / "file").write_bytes(b"first")
            require((other / "file").read_bytes() == b"second", "cross-volume write")
        note("two-volumes-and-exclusive-open")
        folder = m / "中文 📚"
        folder.mkdir()
        path = folder / "Résumé.txt"
        path.write_bytes(b"previous")
        try:
            path.open("xb").close()
        except FileExistsError:
            pass
        else:
            raise RuntimeError("exclusive open succeeded")
        require(path.read_bytes() == b"previous", "guarded open truncated data")
        temp = folder / "tmp"
        with temp.open("wb") as f:
            f.write(payload)
            f.flush()
            os.fsync(f.fileno())
        birth = 1600000000.456789
        set_birthtime(temp, 1600000000, 456789000)
        os.replace(temp, path)
        require(
            (folder / unicodedata.normalize("NFD", "résumé.TXT")).read_bytes()
            == payload,
            "name alias",
        )
        require(path.read_bytes() == payload, "replace mismatch")
        run("/usr/bin/xattr", "-wx", "com.purentfs.test", b"one\0two".hex(), path)
        require(
            bytes.fromhex(
                run("/usr/bin/xattr", "-px", "com.purentfs.test", path).decode()
            )
            == b"one\0two",
            "named attr",
        )
        run("/usr/bin/xattr", "-w", "com.purentfs.temporary", "value", path)
        run("/usr/bin/xattr", "-d", "com.purentfs.temporary", path)
        require(
            "com.purentfs.temporary"
            not in run("/usr/bin/xattr", path).decode().splitlines(),
            "remove xattr",
        )
        check_lock(path)
        stamp = 1687188110123456700
        os.utime(path, ns=(stamp, stamp))
        require(abs(path.stat().st_mtime_ns - stamp) < 1000000, "mtime")
        require(abs(path.stat().st_birthtime - birth) < 0.000001, "replace birthtime")
        note("exclusive-replace-nfc-xattr-time", birthtime=path.stat().st_birthtime)
        check_busy(p, m)
        # Same child must still respond after a failed unmount.
        (m / "out.bin").write_bytes(payload)
    require(run(TOOLS / "ntfscat", image, "/out.bin") == payload, "native readback")
    require(
        run(TOOLS / "ntfscat", image, "/._kept") == hidden.read_bytes(),
        "deleted preexisting sidecar",
    )
    run(TOOLS / "ntfsfix", "--no-action", image)
    before = sha(image)
    with mounted(exe, base, image, "--read-only") as (m, _):
        path = m / "中文 📚" / "Résumé.txt"
        require(path.read_bytes() == payload, "remount content")
        require(
            bytes.fromhex(
                run("/usr/bin/xattr", "-px", "com.purentfs.test", path).decode()
            )
            == b"one\0two",
            "remount xattr",
        )
        require(abs(path.stat().st_mtime_ns - stamp) < 1000000, "remount mtime")
        require(abs(path.stat().st_birthtime - birth) < 0.000001, "remount birthtime")
        require((m / "busy").read_bytes() == b"beforeafter", "remount after busy")
        try:
            (m / "forbidden").write_bytes(b"x")
        except OSError as e:
            require(e.errno in (errno.EROFS, errno.EACCES, errno.EPERM), e)
        else:
            raise RuntimeError("write to read-only mount")
    require(sha(image) == before, "read-only changed image bytes")
    note("remount-and-read-only", sha256=before)
    # Finder may detach an idle mount without contacting the CLI.
    with mounted(exe, base, second) as (m, p):
        run("/sbin/umount", m)
        require(
            event(p)["event"] == "stopped" and p.wait(timeout=15) == 0,
            "external unmount",
        )
    note("external-unmount")


def workflows(exe, base):
    image = make_image(base, "workflows", 128)
    with mounted(exe, base, image) as (m, _):
        (m / "stage").mkdir()
        (m / "dest").mkdir()
        new, old = m / "stage/draft", m / "dest/saved"
        old.write_bytes(b"old")
        new.write_bytes(b"saved")
        os.replace(new, old)
        require(
            not new.exists() and old.read_bytes() == b"saved",
            "cross-directory replacement",
        )
        link = m / "hardlink"
        os.link(old, link)
        require(old.samefile(link) and old.stat().st_nlink == 2, "hard link")
        link.unlink()
        symlink = m / "link"
        symlink.symlink_to("dest/saved")
        require(
            os.readlink(symlink) == "dest/saved" and symlink.read_bytes() == b"saved",
            "symlink",
        )
        pending = m / "deleted"
        pending.write_bytes(b"private")
        with pending.open("r+b") as handle:
            pending.unlink()
            require(not pending.exists() and handle.read() == b"private", "open unlink")
            handle.write(b" tail")
            handle.flush()
            os.fsync(handle.fileno())
        note("replace-links-open-unlink")
        with closing(sqlite3.connect(m / "edits.db", timeout=3)) as db:
            db.execute("PRAGMA journal_mode=DELETE")
            db.execute("PRAGMA synchronous=FULL")
            db.execute("CREATE TABLE saved (n INTEGER PRIMARY KEY, value TEXT)")
            db.executemany(
                "INSERT INTO saved VALUES (?,?)", ((i, f"内容 {i}") for i in range(500))
            )
            db.commit()
            db.execute("DELETE FROM saved")
            db.rollback()
        note("sqlite-commit-rollback")
    with mounted(exe, base, image, "--read-only") as (m, _):
        require((m / "link").read_bytes() == b"saved", "remount symlink")
        require(not (m / "deleted").exists(), "deleted reappeared")
        with closing(
            sqlite3.connect((m / "edits.db").as_uri() + "?mode=ro", uri=True)
        ) as db:
            require(
                db.execute("PRAGMA integrity_check").fetchone() == ("ok",),
                "sqlite integrity",
            )
            require(
                db.execute("SELECT count(*) FROM saved").fetchone() == (500,),
                "sqlite count",
            )
            require(
                db.execute("SELECT value FROM saved WHERE n=499").fetchone()
                == ("内容 499",),
                "sqlite row",
            )
    run(TOOLS / "ntfsfix", "--no-action", image)
    note("remount-links-sqlite-integrity")


def metadata(exe, base):
    image = make_image(base, "metadata", 128)
    folder = base / "资料"
    folder.mkdir()
    src = folder / "Résumé.bin"
    data = os.urandom(MIB + 73)
    src.write_bytes(data)
    src.chmod(0o640)
    attrs = {
        "com.apple.FinderInfo": b"TEXTttxt" + bytes(24),
        "com.apple.ResourceFork": bytes(range(256)) * 29,
        "com.purentfs.binary": b"one\0two\xff",
    }
    for key, value in attrs.items():
        run("/usr/bin/xattr", "-wx", key, value.hex(), src)

    def compare(path):
        require(path.read_bytes() == data, ("copy data", path))
        require(path.stat().st_mode & 0o777 == 0o640, ("copy mode", path))
        for key, value in attrs.items():
            actual = bytes.fromhex(run("/usr/bin/xattr", "-px", key, path).decode())
            require(actual == value, ("metadata", key, path, len(actual)))

    archive = base / "metadata.zip"
    nested = folder / "子目录"
    nested.mkdir()
    run("/usr/bin/xattr", "-wx", "com.purentfs.binary", attrs["com.purentfs.binary"].hex(), nested)
    run("/bin/cp", "-p", src, nested / "数据.bin")
    run("/usr/bin/ditto", "-c", "-k", "--sequesterRsrc", folder, archive)

    def check_archive(target):
        compare(target / src.name)
        compare(target / nested.name / "数据.bin")
        value = run("/usr/bin/xattr", "-px", "com.purentfs.binary", target / nested.name)
        require(bytes.fromhex(value.decode()) == attrs["com.purentfs.binary"], "directory xattr")
        require(not (target / "__MACOSX").exists(), "ZIP staging directory left behind")

    names = ["ditto", "copy", "filtered", "unpacked"]
    with mounted(exe, base, image, "--no-appledouble") as (m, _):
        run("/usr/bin/ditto", "--rsrc", "--extattr", folder, m / "ditto")
        run("/bin/cp", "-pR", folder, m / "copy")
        for name in names[:2]:
            compare(m / name / src.name)
        target = m / "filtered"
        target.mkdir()
        os.listdir(target)
        run("/usr/bin/ditto", "-x", "-k", archive, target)
        check_archive(target)
    with mounted(exe, base, image) as (m, _):
        # Inspect again without filtering: nothing should merely be hidden.
        check_archive(m / "filtered")
        run("/usr/bin/ditto", "-x", "-k", archive, m / "unpacked")
        check_archive(m / "unpacked")
    note("zip-appledouble-filter-on-off-nested-cleanup")
    before = sha(image)
    with mounted(exe, base, image, "--no-appledouble", "--read-only") as (m, _):
        check_archive(m / "filtered")
        for name in names:
            stored = m / name / src.name
            compare(stored)
            restored = base / ("restore-" + name)
            run("/usr/bin/ditto", "--rsrc", "--extattr", stored, restored)
            compare(restored)
    require(sha(image) == before, "read-only copy changed NTFS")
    note("ditto-cp-zip-finderinfo-resource-fork")


def resource_fork(exe, base):
    image = make_image(base, "fork", 128)
    data = bytearray(bytes(range(256)) * (32 * 1024))
    with mounted(exe, base, image, "--no-appledouble") as (mount, _):
        file = mount / "document"
        file.write_bytes(b"main data")
        # Darwin can return ENOATTR for O_CREAT on a missing named fork.
        # Create it using setxattr, then exercise ordinary positional I/O.
        run("/usr/bin/xattr", "-wx", "com.apple.ResourceFork", "41", file)
        fork = file / "..namedfork" / "rsrc"
        with fork.open("wb") as f:
            require(f.write(data) == len(data), "short fork write")
            f.flush()
            os.fsync(f.fileno())
        with fork.open("r+b", buffering=0) as f:
            require(os.pwrite(f.fileno(), b"payload", 65533) == 7, "fork patch")
            data[65533:65540] = b"payload"
            require(os.pread(f.fileno(), 7, 65533) == b"payload", "fork range")
            os.ftruncate(f.fileno(), len(data) - 11)
            del data[-11:]
            os.fsync(f.fileno())
        require(fork.stat().st_size == len(data), "fork truncate")
    before = sha(image)
    with mounted(exe, base, image, "--read-only") as (mount, _):
        file = mount / "document"
        require((file / "..namedfork" / "rsrc").read_bytes() == data, "fork content")
        require(file.read_bytes() == b"main data", "fork changed main data")
    require(sha(image) == before, "fork read changed NTFS")
    note("resource-fork-offset-truncate-remount", bytes=len(data))


def supervision(exe, base):
    image = make_image(base, "supervised", 96)
    mount = base / "supervised"
    # Only the disposable relay is killed. The engine outlives it and must
    # continue servicing open files even when both supervision pipes vanish.
    relay = """import subprocess, sys
subprocess.Popen(sys.argv[1:], stdin=subprocess.DEVNULL)
sys.stdin.buffer.read(1)
"""
    with (base / "supervised.log").open("ab") as log:
        parent = sp.Popen(
            [sys.executable, "-c", relay, *cmd(exe, image, mount, "--supervised")],
            stdin=sp.PIPE,
            stdout=sp.PIPE,
            stderr=log,
            bufsize=0,
        )
        try:
            ready = event(parent)
            require(
                ready.get("event") == "ready" and ready["mount"] == str(mount), ready
            )
            require(os.path.ismount(mount), "missing supervised mount")
            with (mount / "open").open("xb") as f:
                f.write(b"before")
                f.flush()
                os.fsync(f.fileno())
                parent.kill()
                parent.wait(timeout=10)
                busy = event(parent)
                require(busy.get("code") == "BUSY" and os.path.ismount(mount), busy)
                parent.stdout.close()
                f.write(b"after")
                f.flush()
                os.fsync(f.fileno())
        finally:
            parent.stdin.close()
            parent.wait(timeout=10)
            parent.stdout.close()

    deadline = time.monotonic() + 30
    while os.path.ismount(mount) or mount.exists():
        require(time.monotonic() < deadline, "orphaned server failed to drain")
        time.sleep(0.1)
    require(
        run(TOOLS / "ntfscat", image, "/open") == b"beforeafter", "orphan write loss"
    )
    with mounted(exe, base, image) as (m, _):
        require((m / "open").read_bytes() == b"beforeafter", "unclean supervised close")
    note("supervisor-loss-busy-retry")


def recovery(exe, base):
    image = make_image(base, "restart", 64)
    path = base / "recover"
    path.mkdir(mode=0o700)
    mount = base / "manual"
    mount.mkdir(mode=0o700)
    before = sha(image)
    args = [
        exe,
        "--json",
        "--read-only",
        "--no-mount",
        "--nobrowse",
        "--recovery-dir",
        path,
        "--image",
    ]
    sock = path / "localnfs.rpc"
    journal = path / "nfs4.state"
    with (base / "recovery.log").open("ab") as log:
        # Simulate process loss without ever killing a mounted server.
        proc = sp.Popen([*args, image], stdout=sp.PIPE, stderr=log, bufsize=0)
        try:
            ready = event(proc)
            require(ready.get("source") == f"<{sock}>:/" and sock.is_socket(), ready)
        finally:
            if proc.poll() is None:
                proc.kill()
            proc.wait(timeout=10)
            proc.stdout.close()
        require(journal.is_file() and sock.is_socket(), "no restart fixture")
        with sp.Popen([*args, image], stdout=sp.PIPE, stderr=log, bufsize=0) as proc:
            installed = False
            try:
                again = event(proc)
                require(again.get("source") == ready["source"], again)
                run("/sbin/mount_nfs", "-o", again["options"], again["source"], mount)
                installed = True
                require(
                    os.path.ismount(mount) and not os.listdir(mount),
                    "manual mount failed",
                )
                proc.terminate()
                busy = event(proc)
                require(busy.get("code") == "BUSY" and proc.poll() is None, busy)
            finally:
                if installed:
                    run("/sbin/umount", mount)
                if proc.poll() is None:
                    proc.terminate()
                    require(event(proc)["event"] == "stopped", "failed clean drain")
                require(proc.wait(timeout=20) == 0, "journal shutdown")
    require(not sock.exists(), "stale socket on normal exit")
    # Even an exact byte copy has a different inode and cannot inherit grants.
    copy = base / "copy.raw"
    shutil.copyfile(image, copy)
    saved = journal.read_bytes()
    for source in (copy, image):
        if source == image:
            journal.write_bytes(saved[:-1] + bytes([saved[-1] ^ 1]))
        result = sp.run([*args, source], timeout=20, capture_output=True, check=False)
        require(
            result.returncode != 0 and json.loads(result.stdout).get("code") == "IO",
            result,
        )
        require(not sock.exists(), "published a rejected export")
    require(sha(image) == before and sha(copy) == before, "changed read-only media")
    report = json.loads(run(exe, "--image", image, "--recovery-report"))
    require(
        report.get("readOnly") and report["intents"] == [] and sha(image) == before,
        report,
    )
    note("stable-socket-restart-reject-clone-corruption-report")


def invalid(exe, base):
    image = base / "invalid.raw"
    image.write_bytes(bytes(8192))
    reject(exe, image, base / "bad", "NOT_NTFS")
    image.write_bytes(b"\0" * 3 + b"-FVE-FS-" + bytes(8181))
    reject(exe, image, base / "locked", "LOCKED")
    not_empty = base / "not-empty"
    not_empty.mkdir()
    (not_empty / "mine").write_bytes(b"keep")
    reject(exe, image, not_empty, "BUSY")
    require((not_empty / "mine").read_bytes() == b"keep", "directory contents changed")
    note("invalid-locked-and-occupied")


def directory(exe, base, count):
    image = make_image(base, "directory", max(256, count // 200))
    # Keep the default test in one large directory. For very large corpora,
    # add several independent directories to exercise random traversal too.
    splits = max(1, (count + 1999) // 2000)

    def path_for(n):
        return f"{n:07d}资料-{'x' * (n % 30)}.txt"

    with mounted(exe, base, image) as (m, _):
        t = time.monotonic()
        for d in range(splits):
            folder = m / f"folder-{d}"
            folder.mkdir()
            for n in range(d, count, splits):
                (folder / path_for(n)).write_bytes(str(n).encode())
            if splits > 1:
                note("created-directory", number=d + 1, total=splits)
        write_time = time.monotonic() - t
    with mounted(exe, base, image, "--read-only") as (m, _):
        t = time.monotonic()
        for d in range(splits):
            folder = m / f"folder-{d}"
            expected = {path_for(n) for n in range(d, count, splits)}
            actual = os.listdir(folder)
            require(
                set(actual) == expected and len(actual) == len(expected),
                ("READDIR", d, len(actual), len(expected)),
            )
            for n in range(d, count, splits * 179):
                require(
                    (folder / path_for(n)).read_bytes() == str(n).encode(),
                    ("bad entry", n),
                )
        note(
            "directory",
            files=count,
            dirs=splits,
            create_s=round(write_time, 3),
            enumerate_sample_s=round(time.monotonic() - t, 3),
        )


def full(exe, base):
    image = make_image(base, "full", 32)
    with mounted(exe, base, image) as (m, _):
        marker = m / "marker"
        marker.write_bytes(b"preserve me")
        with marker.open("rb") as f:
            os.fsync(f.fileno())
        try:
            with (m / "fill").open("wb", buffering=0) as f:
                for _ in range(40):
                    f.write(b"X" * MIB)
                    os.fsync(f.fileno())
        except OSError as e:
            require(e.errno == errno.ENOSPC, ("expected ENOSPC", e))
        else:
            raise RuntimeError("no out-of-space error")
        require(marker.read_bytes() == b"preserve me", "unrelated file lost")
    require(
        run(TOOLS / "ntfscat", image, "/marker") == b"preserve me",
        "full-volume remount",
    )
    run(TOOLS / "ntfsfix", "--no-action", image)
    note("disk-full")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--engine", type=Path, default=ROOT / "target/release/localnfs"
    )
    parser.add_argument(
        "--case",
        choices=[
            "all",
            "filesystem",
            "workflows",
            "directory",
            "invalid",
            "full",
            "metadata",
            "resource_fork",
            "supervision",
            "recovery",
        ],
        default="all",
    )
    parser.add_argument("--entries", type=int, default=2000)
    args = parser.parse_args()
    require(1 <= args.entries <= 100000, "entries must be 1..100000")
    work = Path(tempfile.mkdtemp(prefix="rnfs4-check-", dir="/private/tmp"))
    print("scratch", work, flush=True)
    try:
        for test in (
            invalid,
            filesystem,
            workflows,
            full,
            metadata,
            resource_fork,
            supervision,
            recovery,
            directory,
        ):
            if args.case in ("all", test.__name__):
                params = [args.entries] if test == directory else []
                test(args.engine.resolve(), work, *params)
    except BaseException:
        print("Failed. Logs and image retained in", work, file=sys.stderr)
        raise
    else:
        require(records, "no cases ran")
        listing = run("/sbin/mount").decode()
        require(str(work) not in listing, "test mount still active")
        shutil.rmtree(work)
        note("passed", cases=len(records))
