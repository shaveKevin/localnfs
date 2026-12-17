#!/usr/bin/env python3
"""Measure actual NFS writes including fsync, then verify each window.
Only generated data on a private image. Last window is independently reread.
"""

import argparse
import hashlib
import importlib.util
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location(
    "verify", Path(__file__).with_name("verify-macos.py")
)
verify = importlib.util.module_from_spec(spec)
spec.loader.exec_module(verify)
MIB = verify.MIB


def benchmark(engine, base, size, passes, block):
    image = verify.make_image(base, "throughput", max(size + 256, 2 * size))
    opts = ["--rsize", str(block), "--wsize", str(block)]
    pattern = os.urandom(MIB - 16)
    write_seconds = read_seconds = 0
    with verify.mounted(engine, base, image, *opts) as (mount, _):
        params = verify.run("/usr/bin/nfsstat", "-m", mount).decode()
        verify.require(
            f"rsize={block}" in params and f"wsize={block}" in params, params
        )
        path = mount / "stream.bin"
        for window in range(passes):
            expect = hashlib.sha256()
            started = time.monotonic()
            with path.open("wb") as f:
                for n in range(size):
                    chunk = window.to_bytes(8, "big") + n.to_bytes(8, "big") + pattern
                    expect.update(chunk)
                    f.write(chunk)
                f.flush()
                os.fsync(f.fileno())
            written = time.monotonic()
            digest = verify.sha(path)
            end = time.monotonic()
            verify.require(digest == expect.hexdigest(), ("stream hash", window))
            write_seconds += written - started
            read_seconds += end - written
            if not window or (window + 1) % 10 == 0:
                verify.note(
                    "progress",
                    completed=window + 1,
                    mib_per_window=size,
                    write_mib_s=round(size / (written - started), 1),
                )
    process = subprocess.Popen(
        [verify.TOOLS / "ntfscat", image, "/stream.bin"], stdout=subprocess.PIPE
    )
    actual = hashlib.sha256()
    with process.stdout:
        while chunk := process.stdout.read(MIB):
            actual.update(chunk)
    verify.require(
        process.wait() == 0 and actual.hexdigest() == digest, "native stream hash"
    )
    verify.run(verify.TOOLS / "ntfsfix", "--no-action", image)
    verify.note(
        "throughput",
        total_mib=size * passes,
        windows=passes,
        window_mib=size,
        io_size=block,
        write_with_sha_fsync_mib_s=round(size * passes / write_seconds, 2),
        read_with_sha_including_cache_mib_s=round(size * passes / read_seconds, 2),
        final_sha256=actual.hexdigest(),
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--engine", type=Path, default=verify.ROOT / "target/release/localnfs"
    )
    parser.add_argument("--mib", type=int, default=256)
    parser.add_argument("--passes", type=int, default=1)
    parser.add_argument("--block", type=int, default=524288)
    args = parser.parse_args()
    verify.require(
        1 <= args.mib <= 8192 and 1 <= args.passes <= 1024,
        "invalid window size or pass count",
    )
    verify.require(
        shutil.disk_usage("/private/tmp").free > (2 * args.mib + 2048) * MIB,
        "not enough free space",
    )
    work = Path(tempfile.mkdtemp(prefix="rnfs4-bench-", dir="/private/tmp"))
    print("scratch", work, flush=True)
    benchmark(args.engine.resolve(), work, args.mib, args.passes, args.block)
    verify.require(
        str(work) not in verify.run("/sbin/mount").decode(), "mount still active"
    )
    shutil.rmtree(work)
