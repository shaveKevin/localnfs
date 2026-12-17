#!/usr/bin/env python3
"""Alternating metadata workloads on separate new NTFS images: LocalNFS vs FUSE-T."""

import argparse
import importlib.util
import os
import shutil
import statistics
import tempfile
import time
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "paired", Path(__file__).with_name("compare-legacy.py")
)
paired = importlib.util.module_from_spec(spec)
spec.loader.exec_module(paired)
v = paired.v
FILES = 300


def trial(engine, old, index):
    base = Path(tempfile.mkdtemp(dir="/private/tmp", prefix="rnfs-metadata-"))
    label = "FUSE-T" if old is not None else "LocalNFS"
    image = v.make_image(base, "metadata", 512)
    metrics = {}

    def timed(key, action):
        started = time.monotonic()
        action()
        metrics[key] = round(time.monotonic() - started, 3)

    with paired.volume(engine, old, base, image, False) as m:
        folder = m / "files"
        folder.mkdir()
        names = [folder / f"{i:05}.txt" for i in range(FILES)]

        def create():
            for i, path in enumerate(names):
                path.write_bytes(b"x" * (i % 100))

        def rename():
            for path in names[0::3]:
                os.rename(path, path.with_name("r" + path.name))

        def delete():
            for path in names[1::3]:
                os.unlink(path)

        def stat():
            for _ in range(3):
                for entry in os.scandir(folder):
                    entry.stat()

        def directories():
            # FUSE-T may add ._* companions, so remove each name explicitly.
            sub = folder / "sub"
            sub.mkdir()
            for i in range(50):
                (sub / f"d{i}").mkdir()
            for i in range(50):
                os.rmdir(sub / f"d{i}")
            os.rmdir(sub)

        timed("create_300_s", create)
        timed("rename_100_s", rename)
        timed("delete_100_s", delete)
        timed("stat_3x300_s", stat)
        timed("mkdir_rmdir_50_s", directories)
    v.require(str(base) not in v.run("/sbin/mount").decode(), "still mounted")
    shutil.rmtree(base)
    v.note("trial", engine=label, trial=index, **metrics)
    return label, metrics


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--legacy-bin", type=Path, required=True)
    args = parser.parse_args()
    v.require(os.geteuid() != 0, "run as an ordinary user")
    engine = v.ROOT / "target/release/localnfs"
    old = args.legacy_bin.resolve(strict=True)
    for path in (engine, old / "ntfs-3g", old / "go-nfsv4"):
        v.require(path.is_file() and os.access(path, os.X_OK), path)
    results = {}
    for n in range(1, 4):
        for previous in (old, None) if n % 2 else (None, old):
            key, metrics = trial(engine, previous, n)
            results.setdefault(key, []).append(metrics)
    for label, rows in results.items():
        v.note(
            "median",
            engine=label,
            **{k: statistics.median(row[k] for row in rows) for k in rows[0]},
        )


if __name__ == "__main__":
    main()
