#!/usr/bin/env python3
"""Exercise private macOS NFS mounts of freshly formatted regular files."""

import argparse
import ctypes
import errno
import hashlib
import importlib.util
import json
import multiprocessing
import os
import re
import shutil
import signal
import subprocess as sp
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager
from pathlib import Path

sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location(
    "verify", Path(__file__).with_name("verify-macos.py")
)
verify = importlib.util.module_from_spec(spec)
spec.loader.exec_module(verify)
require, run = verify.require, verify.run
interrupted = None


def note(case, **fields):
    print(json.dumps({"case": case, **fields}), flush=True)


def interrupt(signum, frame):
    # Never unwind midway through Popen, wait or an unmount.
    global interrupted
    interrupted = signal.Signals(signum).name


def check_signal():
    if interrupted:
        raise InterruptedError(interrupted)


def snapshot(base, profile):
    # A concurrent build must not change the worker executable between spawns.
    build = verify.ROOT / "target" / profile
    (base / "lib").mkdir()
    for name in ("localnfs", "lib/libntfs-3g.91.dylib"):
        source = build / name
        require(source.is_file() and source.stat().st_size < 128 << 20, source)
        shutil.copy(source, base / name)
    return base / "localnfs"


def low_fd(exe, image):
    # Only the child inherits the reduced limit. No kernel mount is requested,
    # even if a future version manages to start with this few descriptors.
    launch = """
import os, resource, sys
resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
resource.setrlimit(resource.RLIMIT_NOFILE, (16, 16))
os.execv(sys.argv[1], sys.argv[1:])
"""
    before = verify.sha(image)
    proc = sp.Popen(
        [
            sys.executable,
            "-I",
            "-c",
            launch,
            exe,
            "--image",
            image,
            "--no-mount",
            "--read-only",
            "--json",
            "--supervised",
        ],
        stdout=sp.PIPE,
        bufsize=0,
        start_new_session=True,
    )
    try:
        event = verify.event(proc, timeout=15)
        require(
            event.get("event") == "error"
            and event.get("code") == "IO"
            and f"(os error {errno.EMFILE})" in event.get("message", ""),
            event,
        )
        extra, _ = proc.communicate(timeout=10)
        require(proc.returncode == 1 and not extra, (proc.returncode, extra))
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=20)
        proc.stdout.close()
    require(verify.sha(image) == before, "low-fd failure changed the image")
    note("low-fd", limit=16, exit=proc.returncode, error=event, sha256=before)


def mounts():
    return run("/sbin/mount").decode(errors="surrogateescape")


def drain(proc):
    # A BUSY reply means it is still serving. Never kill a mounted engine.
    for attempt in range(4):
        if proc.poll() is not None:
            break
        proc.terminate()
        event = verify.event(proc)
        if event.get("event") == "stopped":
            require(proc.wait(timeout=20) == 0 and not proc.stdout.read(), event)
            return
        require(event.get("event") == "error" and event.get("code") == "BUSY", event)
        time.sleep(0.5 * (attempt + 1))
    raise RuntimeError(f"no clean stop for broker {proc.pid}, exit={proc.poll()}")


def detached(mount, worker, source):
    table = mounts()
    require(
        str(mount) not in table and source not in table and not mount.exists(),
        f"mount survived stopped: {mount}",
    )
    require(
        not Path(source[1:-3]).parent.exists(), f"socket survived stopped: {source}"
    )
    try:
        os.kill(worker, 0)
    except ProcessLookupError:
        return
    raise RuntimeError(f"worker {worker} survived stopped")


def release_orphan(mount, source):
    # A worker can keep serving after a broker crash. Only request a normal
    # detach of the exact private export we confirmed before running I/O.
    entries = [line for line in mounts().splitlines() if f" on {mount} (" in line]
    if len(entries) == 1 and entries[0].startswith(f"{source} on {mount} (nfs,"):
        run("/sbin/umount", mount)
        require(str(mount) not in mounts(), f"orphan mount remains: {mount}")


@contextmanager
def mounted(exe, image):
    check_signal()
    mount = image.with_suffix(".mnt")
    proc = sp.Popen(
        verify.cmd(exe, image, mount, "--supervised"),
        stdout=sp.PIPE,
        bufsize=0,
        start_new_session=True,
    )
    with proc.stdout:
        confirmed = False
        try:
            ready = verify.event(proc)
            require(
                ready.get("event") == "ready"
                and ready["pid"] == proc.pid
                and ready["mount"] == str(mount)
                and ready["port"] == 0
                and ready["readOnly"] is False,
                ready,
            )
            worker, source = ready["workerPid"], ready["source"]
            require(type(worker) is int and worker > 1 and worker != proc.pid, ready)
            require(
                re.fullmatch(r"</private/tmp/localnfs-[a-f0-9]{24}/rpc>:/", source)
                and f"{source} on {mount} (nfs," in mounts(),
                ready,
            )
            confirmed = True
            yield mount, proc.pid, worker
        finally:
            try:
                if proc.poll() is None:
                    drain(proc)
                elif confirmed:
                    raise RuntimeError(
                        f"broker {proc.pid} exited early ({proc.returncode})"
                    )
                if confirmed:
                    detached(mount, worker, source)
            except BaseException:
                if confirmed and proc.poll() is not None:
                    release_orphan(mount, source)
                raise


def sample(sessions, stats):
    # Darwin PROC_PIDLISTFDS returns the byte count for an array of
    # struct proc_fdinfo { int32_t proc_fd; uint32_t proc_fdtype; }.
    proc_info = ctypes.CDLL("/usr/lib/libproc.dylib", use_errno=True).proc_pidinfo
    proc_info.argtypes = (
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_uint64,
        ctypes.c_void_p,
        ctypes.c_int,
    )
    buffer = ctypes.create_string_buffer(8192)
    ids = ",".join(str(pid) for _, *pair in sessions for pid in pair)
    rows = run("/bin/ps", "-p", ids, "-o", "pid=,ppid=,uid=,rss=")
    processes = {}
    for line in rows.splitlines():
        pid, parent, uid, rss = map(int, line.split())
        processes[pid] = parent, uid, rss
    for mount, broker, worker in sessions:
        for role, pid, ppid in (
            ("broker", broker, os.getpid()),
            ("worker", worker, broker),
        ):
            parent, uid, rss = processes[pid]
            require(
                (parent, uid) == (ppid, os.getuid()) and rss > 0, (role, pid, processes)
            )
            size = proc_info(pid, 1, 0, buffer, len(buffer))
            require(
                0 < size < len(buffer) and size % 8 == 0,
                ("cannot count fds", pid, size, ctypes.get_errno()),
            )
            fds = size // 8
            data = stats.setdefault(
                pid,
                {
                    "role": role,
                    "volume": mount.stem,
                    "pid": pid,
                    "first_fds": fds,
                    "peak_fds": fds,
                    "first_rss_kib": rss,
                    "peak_rss_kib": rss,
                },
            )
            data.update(
                last_fds=fds,
                last_rss_kib=rss,
                peak_fds=max(fds, data["peak_fds"]),
                peak_rss_kib=max(rss, data["peak_rss_kib"]),
            )
            require(
                fds <= data["first_fds"] + 8 and rss <= data["first_rss_kib"] + 65536,
                ("resource growth exceeded budget", data),
            )


def payload(volume, lane, generation):
    key = f"soak/{volume}/{lane}/{generation}".encode()
    size = (8193, 65539, 131073)[generation % 3]
    return hashlib.shake_256(key).digest(size)


def edit(barrier, mount, lane, generation):
    pending, final = mount / f"tmp-{lane}", mount / f"slot-{lane}"
    data = payload(mount.stem, lane, generation)
    barrier.wait(timeout=15)
    if generation > 1:
        require(
            final.read_bytes() == payload(mount.stem, lane, generation - 1),
            ("previous generation", final, generation),
        )
    with pending.open("xb", buffering=0) as f:
        raw = data[:4093] + bytes(17) + data[4110:] + b"tail"
        require(f.write(raw) == len(raw), ("short write", pending))
        require(os.pwrite(f.fileno(), data[4093:4110], 4093) == 17, pending)
        f.truncate(len(data))
        os.fsync(f.fileno())
    os.replace(pending, final)
    require(
        final.stat().st_size == len(data) and final.read_bytes() == data,
        ("committed bytes", final, generation),
    )
    with pending.open("xb") as f:
        f.write(b"delete me")
    pending.unlink()
    require(not pending.exists(), ("unlink failed", pending))


def load(paths, lanes, generation, seconds, progress):
    # A separate client process lets the supervisor time out stalled NFS I/O.
    jobs = [(path, lane) for path in paths for lane in range(lanes)]
    barrier = threading.Barrier(len(jobs))
    with ThreadPoolExecutor(max_workers=len(jobs)) as pool:
        end = time.monotonic() + seconds
        while True:
            generation += 1
            futures = [
                pool.submit(edit, barrier, path, lane, generation)
                for path, lane in jobs
            ]
            for future in futures:
                future.result()
            progress.send(generation)
            if time.monotonic() >= end:
                return
            time.sleep(0.15)


def disk_full(paths, progress):
    (mount,) = paths

    def save(lane):
        path = mount / f"slot-{lane}"
        data = payload(mount.stem, lane, 1)
        with path.open("xb") as f:
            require(f.write(data) == len(data), path)
            f.flush()
            os.fsync(f.fileno())
        return path

    marker = save(0)
    fill = mount / "fill"
    block = b"F" * verify.MIB
    try:
        with fill.open("xb", buffering=0) as f:
            for _ in range(40):
                # A short write alone is not evidence of ENOSPC.
                require(f.write(block) > 0, "write made no progress")
                os.fsync(f.fileno())
    except OSError as exc:
        require(exc.errno == errno.ENOSPC, exc)
    else:
        raise RuntimeError("expected ENOSPC on the 32 MiB volume")
    require(marker.read_bytes() == payload(mount.stem, 0, 1), marker)
    fill.unlink()
    save(1)
    progress.send(1)


def exercise(sessions, cycle, task, **params):
    ctx = multiprocessing.get_context("spawn")
    receive, send = ctx.Pipe(duplex=False)
    paths = [mount for mount, _, _ in sessions]
    seconds = params.get("seconds", 0)
    generation = params.get("generation", 0)
    client = ctx.Process(
        target=task, args=(paths,), kwargs={"progress": send, **params}
    )
    stats = {}
    sample(sessions, stats)
    count = 1
    start = last = time.monotonic()
    next_sample = start + 5
    first = generation
    client.start()
    send.close()
    try:
        while True:
            check_signal()
            if receive.poll(0.5):
                try:
                    number = receive.recv()
                except EOFError:
                    break
                require(number == generation + 1, number)
                generation = number
                last = time.monotonic()
            now = time.monotonic()
            require(now - last < 45 and now - start < seconds + 90, "I/O timeout")
            if now >= next_sample:
                sample(sessions, stats)
                count += 1
                next_sample = now + 5
                if (count - 1) % 12 == 0:
                    note("progress", cycle=cycle, generation=generation, samples=count)
        client.join(timeout=10)
        require(
            client.exitcode == 0 and generation > first, ("client", client.exitcode)
        )
    finally:
        receive.close()
        if client.is_alive():
            client.terminate()
            client.join(timeout=10)
        client.close()
    sample(sessions, stats)
    note(
        "resources",
        cycle=cycle,
        rounds=generation - first,
        samples=count + 1,
        seconds=round(time.monotonic() - start, 3),
        processes=list(stats.values()),
    )
    return generation


def independent(image, lanes, generation):
    names = [f"slot-{lane}" for lane in range(lanes)]
    actual = run(verify.TOOLS / "ntfsls", "-p", "/", image).decode().splitlines()
    require(sorted(actual) == sorted(names), ("native names", image, actual))
    for lane, name in enumerate(names):
        data = run(verify.TOOLS / "ntfscat", image, "/" + name)
        require(
            data == payload(image.stem, lane, generation), ("native bytes", image, name)
        )
    run(verify.TOOLS / "ntfsfix", "--no-action", image)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--profile", choices=["debug", "release"], default="debug")
    parser.add_argument("--cycles", type=int, default=6)
    parser.add_argument("--seconds-per-cycle", type=int, default=30)
    parser.add_argument("--volumes", type=int, default=2)
    parser.add_argument("--threads-per-volume", type=int, default=2)
    args = parser.parse_args()
    require(
        sys.platform == "darwin" and os.getuid() == os.geteuid() != 0,
        "requires an ordinary macOS user",
    )
    require(
        1 <= args.cycles <= 10000 and 1 <= args.seconds_per_cycle <= 86400,
        "cycles 1..10000, seconds-per-cycle 1..86400",
    )
    lanes = args.threads_per_volume
    require(
        2 <= args.volumes <= 4 and 2 <= lanes <= 4,
        "volumes and threads-per-volume 2..4",
    )
    for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, interrupt)
    os.environ["RUST_LOG"] = "error"
    base = Path(tempfile.mkdtemp(prefix="rnfs4-soak-", dir="/private/tmp"))
    start = time.monotonic()
    try:
        exe = snapshot(base, args.profile)
        note("start", scratch=str(base), sha256=verify.sha(exe), **vars(args))
        images = [verify.make_image(base, f"vol{n}", 64) for n in range(args.volumes)]
        low_fd(exe, images[0])
        space = verify.make_image(base, "space", 32)
        with mounted(exe, space) as session:
            exercise([session], "disk-full", disk_full)
        independent(space, 2, 1)
        note("disk-full", error="ENOSPC", detached=1, native_files=2)
        generation = 0
        for cycle in range(1, args.cycles + 1):
            check_signal()
            with ExitStack() as stack:
                sessions = [
                    stack.enter_context(mounted(exe, image)) for image in images
                ]
                generation = exercise(
                    sessions,
                    cycle,
                    load,
                    lanes=lanes,
                    generation=generation,
                    seconds=args.seconds_per_cycle,
                )
            for image in images:
                independent(image, lanes, generation)
            note(
                "verified",
                cycle=cycle,
                detached=len(images),
                native_files=lanes * len(images),
                generation=generation,
            )
        check_signal()
    except BaseException:
        print(f"Failed. Inspect {base} and the mount table.", file=sys.stderr)
        raise
    else:
        require(str(base) not in mounts(), "mount still active")
        shutil.rmtree(base)
        note(
            "passed",
            mounts=1 + args.cycles * len(images),
            edits=generation * len(images) * lanes,
            native_files=2 + args.cycles * len(images) * lanes,
            elapsed_s=round(time.monotonic() - start, 3),
        )


if __name__ == "__main__":
    main()
