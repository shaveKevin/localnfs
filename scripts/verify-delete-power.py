#!/usr/bin/env python3
"""Strict release check, beyond the worker's refusal-to-write regression.

Uses only the Rust test's disposable images. A refused writable mount avoids
compounding damage but does not show that unrelated files are readable.
Fail on an incomplete run or any failed path lookup in the damage matrix.
"""

import argparse
import os
import re
import subprocess
import sys
from itertools import product
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TEST = "crash::delete_crash::logged_power_loss"
EXPECTED = set(
    product(("512", "4096"), ("false", "true"), ("/batch/keep", "/unrelated"))
)
PROBE = re.compile(
    r"recovered sector=(\d+) torn=(true|false) mount=(\w+) path=(\S+) readable=(true|false)"
)


def main():
    if os.geteuid() == 0:
        sys.exit("Run unprivileged on disposable images.")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--recovery-only",
        action="store_true",
        help="check the same-host recovery view only, not the raw release gate",
    )
    args = parser.parse_args()
    env = dict(os.environ)
    env.pop("LOCALNFS_TEST_REDO", None)
    result = subprocess.run(
        [
            "cargo",
            "test",
            "--locked",
            "--release",
            "-p",
            "localnfs-ntfs",
            "--lib",
            TEST,
            "--",
            "--exact",
            "--nocapture",
        ],
        check=False,
        cwd=ROOT,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    if result.returncode or "1 passed; 0 failed" not in result.stdout:
        sys.exit(result.stdout)
    raw = [
        line for line in result.stdout.splitlines() if line.startswith("raw sector=")
    ]
    keys = re.findall(
        r"raw sector=(\d+) torn=(true|false) path=(\S+) readable=(?:true|false)",
        result.stdout,
    )
    if set(keys) != EXPECTED or len(raw) != len(EXPECTED):
        sys.exit("Incomplete unassisted raw checks")
    print(*raw, sep="\n")
    missed = sum(line.endswith("readable=false") for line in raw)
    seen = set()
    failures = []
    for sector, torn, code, path, readable in PROBE.findall(result.stdout):
        key = (sector, torn, path)
        if key in seen or code not in {"DIRTY", "IO"}:
            sys.exit(f"Unexpected probe: {key} {code}")
        seen.add(key)
        if readable != "true":
            failures.append(key)
    if seen != EXPECTED:
        sys.exit(f"Incomplete damage matrix: {EXPECTED ^ seen}")
    for sector, torn, path in failures:
        print(f"UNREADABLE sector={sector} half_sector={torn} path={path}")
    if failures:
        sys.exit(f"FAIL {len(failures)}/{len(seen)} unrelated path probes unreadable")
    print(
        "PASS (read-only journal overlay only): unrelated paths readable in all eight partial-write probes"
    )
    # The historical eight cases run on just one of the two alternating
    # sector sets. Keep them comparable and enforce the complementary set
    # too, including serial deletes and a split at a full checkpoint.
    parity = re.findall(
        r"parity sector=(\d+) case=(\w+) offset=([01]) width=(\d+) file=(\S+) intact=(true|false)",
        result.stdout,
    )
    matrix = {
        (str(sec), case, start, str(width), path)
        for sec in (512, 4096)
        for case in ("redo_applied", "serial", "checkpoint")
        for start in ("0", "1")
        for width in (sec, sec // 2)
        for path in ("/unrelated", "/batch/keep")
    }
    if {row[:-1] for row in parity} != matrix or len(parity) != len(matrix):
        sys.exit("Incomplete extended damage matrix")
    bad = [row for row in parity if row[-1] == "false"]
    print(
        f"Extended raw matrix (includes original): {len(bad)}/{len(matrix)} unreadable"
    )
    print(
        "Prefix/suffix recovery probes:",
        sum(map(int, re.findall(r"prefix/suffix probes=(\d+)", result.stdout))),
    )
    if not args.recovery_only and (missed or bad):
        sys.exit(
            f"FAIL unassisted native access: {missed}/{len(raw)} original, {len(bad)}/{len(matrix)} extended"
        )


if __name__ == "__main__":
    main()
