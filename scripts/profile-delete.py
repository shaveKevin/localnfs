#!/usr/bin/env python3
"""Measure only the mutating worker job in NFS REMOVE on cloned test images.

Run as a regular user with one or more LocalNFS executables. Reports backend
I/O and barrier time, not USB traffic or end-to-end client latency.
"""
import argparse
import os
from pathlib import Path
import re
import runpy
import shutil
import tempfile

helpers = runpy.run_path(str(Path(__file__).with_name("compare-bulk-delete.py")))
volume, delete, v = (helpers[key] for key in ("volume", "delete", "v"))
FILES = 1000
GUARD = b"untouched sibling"


def summarize(log):
    """Reject partial traces, ambiguous compounds and missing durability fences."""
    totals = dict.fromkeys(("read_bytes", "write_bytes", "barriers", "barrier_us", "worker_us"), 0)
    jobs = []
    count = 0
    with log.open() as lines:
        for line in lines:
            if "compound lock_us=" in line:
                jobs.clear()
            elif "worker queue_us=" in line:
                fields = {k: int(n) for k, n in re.findall(r"(\w+)=(\d+)", line)}
                if fields["write_bytes"]:
                    jobs.append(fields)
            elif "operation op=28 " in line:
                v.require("status=0 " in line, "failed REMOVE")
                v.require(len(jobs) == 1 and jobs[0]["barriers"] > 0, "missing or ambiguous fence")
                for key in totals:
                    totals[key] += jobs[0][key]
                count += 1
                jobs.clear()
    v.require(count == FILES + 1, f"incomplete REMOVE trace ({count})")
    return totals


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("engines", nargs="+", type=Path)
    args = parser.parse_args()
    engines = [path.resolve(strict=True) for path in args.engines]
    v.require(os.geteuid() != 0 and all(p.is_file() for p in engines), "expected user and binaries")
    base = Path(tempfile.mkdtemp(dir="/private/tmp", prefix="localnfs-remove-"))
    v.note("start", scratch=str(base))
    seed = v.make_image(base, "seed", 96)
    with volume(engines[0], base, seed, False) as m:
        tree = m / "tree"
        tree.mkdir()
        for i in range(FILES):
            (tree / f"m-{i:05}").write_bytes(i.to_bytes(8, "big"))
        (m / "guard").write_bytes(GUARD)
    os.environ["RUST_LOG"] = "localnfs_perf=trace"
    for i, engine in enumerate(engines):
        image = base / "trial.img"
        v.run("/bin/cp", "-c", seed, image)
        log = base / "挂载测试.log"
        log.unlink(missing_ok=True)
        with volume(engine, base, image, False) as m:
            delete(m, m / "tree", True)
            v.require((m / "guard").read_bytes() == GUARD, "lost sibling")
        result = summarize(log)
        with volume(engine, base, image, True) as m:
            v.require("tree" not in os.listdir(m) and (m / "guard").read_bytes() == GUARD,
                      "remount mismatch")
        v.run(v.TOOLS / "ntfsfix", "--no-action", image)
        v.note("remove", index=i, engine=v.sha(engine), files=FILES, **result)
        image.unlink()
    v.require(str(base) not in v.run("/sbin/mount").decode(), "still mounted")
    shutil.rmtree(base)


if __name__ == "__main__":
    main()
