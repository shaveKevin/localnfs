#!/usr/bin/env python3
"""Process and descriptor separation checks on ordinary disposable images."""

import argparse
import fcntl
import importlib.util
import os
import re
import shutil
import signal
import subprocess as sp
import tempfile
import time
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "verify", Path(__file__).with_name("verify-macos.py")
)
v = importlib.util.module_from_spec(spec)
spec.loader.exec_module(v)
require = v.require


def verify_pair(ready, broker, image, sentinel):
    worker = ready["workerPid"]
    require(
        ready["event"] == "ready"
        and ready["pid"] == broker.pid
        and worker > 1
        and worker != broker.pid,
        ready,
    )
    identity = v.run("/bin/ps", "-p", str(worker), "-o", "ppid=,uid=").split()
    require(list(map(int, identity)) == [broker.pid, os.getuid()], "unrelated process")

    def handles(pid):
        return v.run("/usr/sbin/lsof", "-nP", "-p", str(pid), "-Fn").decode()

    parent = handles(broker.pid)
    child = handles(worker)
    require(
        str(sentinel) in parent and str(sentinel) not in child, "unrelated fd leaked"
    )
    require(str(image) not in parent and str(image) in child, "wrong backing fd owner")
    for name in ("broker.log", "inherited"):
        require(str(image.parent / name) not in child, "broker file leaked to worker")
    return worker


def exercise(engine, base):
    image = v.make_image(base, "isolation", 64)
    other = v.make_image(base, "other", 64)
    sentinel = base / "receipt"
    token = os.urandom(64)
    sentinel.write_bytes(token)
    before = v.sha(image)
    with sentinel.open("r+b") as receipt, (base / "broker.log").open("ab") as log:
        # A genuine supervised RPC listener, deliberately never mounted.
        with (base / "inherited").open("xb") as unrelated:
            high = fcntl.fcntl(unrelated.fileno(), fcntl.F_DUPFD_CLOEXEC, 160)
            try:
                broker = sp.Popen(
                    [engine, "--image", image, "--read-only", "--no-mount", "--json"],
                    stdin=receipt,
                    stdout=sp.PIPE,
                    stderr=log,
                    pass_fds=(high,),
                    env={**os.environ, "RUST_LOG": "localnfs_perf=trace"},
                    bufsize=0,
                )
            finally:
                os.close(high)
        try:
            ready = v.event(broker)
            worker = verify_pair(ready, broker, image, sentinel)
            with v.mounted(engine, base, other) as (folder, _):
                (folder / "keep").write_bytes(b"keep")
                os.kill(worker, signal.SIGTERM)
                time.sleep(0.1)
                require(broker.poll() is None, "worker bypassed orderly close")
                require(
                    verify_pair(ready, broker, image, sentinel) == worker,
                    "worker changed",
                )
                os.kill(worker, signal.SIGKILL)
                error = v.event(broker)
                require(
                    error["event"] == "error" and broker.wait(timeout=15) != 0, error
                )
                require(not broker.stdout.read(), "misleading close receipt")
                require(
                    (folder / "keep").read_bytes() == b"keep", "unrelated export failed"
                )
                (folder / "still-live").write_bytes(b"ok")
        finally:
            if broker.poll() is None:
                broker.terminate()
            broker.wait(timeout=15)
            broker.stdout.close()
    require(
        sentinel.read_bytes() == token and v.sha(image) == before,
        "changed receipt or read-only image",
    )
    require(
        v.run(v.TOOLS / "ntfscat", other, "/still-live") == b"ok",
        "independent volume lost data",
    )
    sock = Path(ready["source"][1:-3])
    require(not sock.exists() and not sock.parent.exists(), "orphan socket")
    with v.mounted(engine, base, image, "--read-only") as (m, _):
        require(not os.listdir(m), "failed reopen")
    v.note("descriptor-isolation-worker-termination-no-false-ack")


def orphan(engine, base, mounted):
    # A manual client can outlive its broker. Terminate
    # only the broker we own. A detached worker must see the kernel table,
    # drain, and drop the lock without an acknowledgment or a second signal.
    image = v.make_image(base, "mounted-orphan" if mounted else "orphan", 64)
    folder = base / "manual"
    options = ["--nobrowse"] if mounted else ["--read-only"]
    if mounted:
        folder.mkdir(mode=0o700)
    attached = False
    before = v.sha(image)
    with (
        (base / "receipt").open("rb") as receipt,
        (base / "broker.log").open("ab") as log,
    ):
        with sp.Popen(
            [engine, "--image", image, *options, "--no-mount", "--json"],
            stdin=receipt,
            stdout=sp.PIPE,
            stderr=log,
            bufsize=0,
        ) as broker:
            try:
                ready = v.event(broker)
                worker = verify_pair(ready, broker, image, base / "receipt")
                require(ready["mount"] is None, "unexpected mount")
                match = re.fullmatch(
                    r"<(/private/tmp/localnfs-[a-zA-Z0-9-]+/rpc)>:/", ready["source"]
                )
                require(match, ready)
                sock = Path(match[1])
                saved = sock.lstat()
                require(sock.is_socket() and saved.st_uid == os.getuid(), "bad socket")
                require(
                    ready["source"] not in v.run("/sbin/mount").decode(),
                    "unexpected client",
                )
                if mounted:
                    v.run(
                        "/sbin/mount_nfs",
                        "-o",
                        ready["options"],
                        ready["source"],
                        folder,
                    )
                    attached = True
                    (folder / "before").write_bytes(b"preserved")
                broker.kill()
                require(broker.wait(timeout=5) == -signal.SIGKILL, "wrong broker exit")
                require(not broker.stdout.read(), "orphan returned success")
                if mounted:
                    # Allow multiple orphan mount-table polls before new I/O.
                    time.sleep(1.5)
                    require(
                        (folder / "before").read_bytes() == b"preserved",
                        "read after loss",
                    )
                    with (folder / "after").open("xb") as f:
                        f.write(b"after broker loss")
                        f.flush()
                        os.fsync(f.fileno())
            finally:
                if attached:
                    expected = f"{ready['source']} on {folder} (nfs,"
                    lines = v.run("/sbin/mount").decode().splitlines()
                    require(
                        sum(line.startswith(expected) for line in lines) == 1, lines
                    )
                    v.run("/sbin/umount", folder)
                if broker.poll() is None:
                    broker.terminate()
        end = time.monotonic() + (15 if mounted else 40)
        while True:
            try:
                os.kill(worker, 0)
            except ProcessLookupError:
                break
            require(time.monotonic() < end, "worker did not drain after broker loss")
            time.sleep(0.2)
        require(ready["source"] not in v.run("/sbin/mount").decode(), "new client")
        require(os.path.samestat(saved, sock.lstat()), "socket replaced")
        sock.unlink()
        sock.parent.rmdir()
    if mounted:
        require(
            v.run(v.TOOLS / "ntfscat", image, "/after") == b"after broker loss",
            "offline readback",
        )
        with v.mounted(engine, base, image) as (m, _):
            require((m / "before").read_bytes() == b"preserved", "reopen")
        v.note("broker-loss-live-io-clean-detach-reopen")
    else:
        require(v.sha(image) == before, "changed read-only image")
        v.note("broker-loss-unmounted-worker-drained")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--engine", type=Path, default=v.ROOT / "target/release/localnfs"
    )
    args = parser.parse_args()
    require(os.geteuid() != 0, "run as a regular user")
    base = Path(tempfile.mkdtemp(dir="/private/tmp", prefix="rnfs-worker-"))
    print("scratch", base, flush=True)
    exercise(args.engine.resolve(), base)
    orphan(args.engine.resolve(), base, True)
    orphan(args.engine.resolve(), base, False)
    require(str(base) not in v.run("/sbin/mount").decode(), "mount still active")
    shutil.rmtree(base)
