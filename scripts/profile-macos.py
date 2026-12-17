#!/usr/bin/env python3
"""Measure NFS and NTFS work on throwaway images, without tracing user data.

The three timing layers overlap. Barrier times exclude the final unmount.
Use verify-macos.py --case directory for wall-clock comparisons without tracing.
"""

import argparse
import collections
import importlib.util
import math
import os
import re
import shutil
import sys
import tempfile
from pathlib import Path

sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location(
    "verify", Path(__file__).with_name("verify-macos.py")
)
verify = importlib.util.module_from_spec(spec)
spec.loader.exec_module(verify)


def summary(values):
    values.sort()
    stats = {"count": len(values), "sum_us": sum(values)}
    for percent in (50, 95, 99):
        stats[f"p{percent}_us"] = (
            values[math.ceil(len(values) * percent / 100) - 1] if values else 0
        )
    return stats


def summarize(log):
    samples = collections.defaultdict(list)
    counts = collections.Counter()
    for line in log:
        if "localnfs_perf:" not in line:
            continue
        row = {k: int(v) for k, v in re.findall(r"([a-z_]+)=(\d+)", line)}
        if "op" in row:
            samples[f"op_{row['op']}"].append(row["op_us"])
        elif "queue_us" in row:
            samples["queue"].append(row["queue_us"])
            samples["worker"].append(row["worker_us"])
            for field in ("read_bytes", "write_bytes", "barriers"):
                counts[field] += row[field]
            if row["barriers"]:
                samples["barrier_per_job"].append(row["barrier_us"])
        elif "lock_us" in row:
            samples["lock_and_expiry"].append(row["lock_us"])
    verify.require(samples["worker"] and samples["op_38"], "missing engine traces")
    verify.note("physical_io", **counts)
    for key, values in sorted(samples.items()):
        verify.note(key, **summary(values))


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--engine", type=Path, default=verify.ROOT / "target/release/localnfs"
    )
    parser.add_argument("--entries", type=int, default=100)
    args = parser.parse_args()
    verify.require(1 <= args.entries <= 2000, "entries must be 1..2000")
    base = Path(tempfile.mkdtemp(prefix="rnfs4-profile-", dir="/private/tmp"))
    print("scratch", base, flush=True)
    os.environ["RUST_LOG"] = "localnfs_perf=trace"
    verify.directory(args.engine.resolve(), base, args.entries)
    verify.require(str(base) not in verify.run("/sbin/mount").decode(), "mount active")
    with (base / "挂载测试.log").open() as log:
        summarize(log)
    shutil.rmtree(base)
