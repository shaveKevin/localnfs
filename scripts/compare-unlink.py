#!/usr/bin/env python3
"""Alternate deletion on disposable APFS clones of a single NTFS image."""

import argparse
from contextlib import ExitStack
import hashlib
import os
import runpy
import shutil
import statistics
import tempfile
from pathlib import Path
from time import monotonic

bench = runpy.run_path(str(Path(__file__).with_name("compare-small-files.py")))
volume, v = bench["volume"], bench["v"]


def interleave(base, template, files, digest, engines):
    paths = [Path(d) / n for d, group in files.items() for n in group]
    totals = {label: [] for label, _ in engines}
    for n in range(1, 9):
        clones = {}
        for label, _ in engines:
            image = base / f"{n}-{label}.raw"
            v.run("/bin/cp", "-c", template, image)
            v.require(v.sha(image) == digest, "clone differs")
            clones[label] = image
        elapsed = dict.fromkeys(clones, 0.0)
        with ExitStack() as stack:
            roots = {}
            for label, engine in engines:
                parent = base / f"{n}-{label}"
                parent.mkdir()
                roots[label] = stack.enter_context(volume(engine, parent, clones[label], False))
            for folder, entries in files.items():
                for name, data in entries.items():
                    for root in roots.values():
                        v.require((root / folder / name).read_bytes() == data, name)
            for k in range(0, len(paths), 50):
                block = paths[k:k + 50]
                order = list(roots) if k % 100 == 0 else list(reversed(roots))
                for label in order:
                    root = roots[label]
                    start = monotonic()
                    for path in block:
                        (root / path).unlink()
                    elapsed[label] += monotonic() - start
        for label, engine in engines:
            image = clones[label]
            with volume(engine, base, image, True) as root:
                bench["listing"](root, dict.fromkeys(files, ()))
            v.run(v.TOOLS / "ntfsfix", "--no-action", image)
            v.require(str(base) not in v.run("/sbin/mount").decode(), "still mounted")
            image.unlink()
            totals[label].append(elapsed[label])
        v.note("blocks", trial=n, **elapsed)
        engines.reverse()
    v.note("blocks_median", seed_sha256=digest,
           **{key: statistics.median(group) for key, group in totals.items()})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", type=Path, required=True)
    parser.add_argument("--after", type=Path, required=True)
    parser.add_argument("--interleave", action="store_true")
    args = parser.parse_args()
    v.require(os.geteuid() != 0, "run as ordinary user")
    engines = [(k, path.resolve(strict=True)) for k, path in vars(args).items() if k != "interleave"]
    for name, path in engines:
        v.require(path.is_file() and os.access(path, os.X_OK), path)
        v.note("binary", engine=name, sha256=v.sha(path))
    base = Path(tempfile.mkdtemp(dir="/private/tmp", prefix="rnfs-delete-"))
    v.note("start", scratch=str(base))
    template = v.make_image(base, "seed", 128)
    files = {}
    for i in range(1000):
        folder = "bulk" if i < 500 else f"folder-{i % 10}"
        size = [128, 512, 1024, 4096, 16384][i % 5]
        name = f"r-{i:07d}-资料-{'x' * (i % 30)}.dat"
        files.setdefault(folder, {})[name] = hashlib.shake_256(name.encode()).digest(size)
    with volume(engines[0][1], base, template, False) as root:
        for folder, entries in files.items():
            (root / folder).mkdir()
            for name, data in entries.items():
                v.require((root / folder / name).write_bytes(data) == len(data), name)
    digest = v.sha(template)
    if args.interleave:
        interleave(base, template, files, digest, engines)
        shutil.rmtree(base)
        return
    results = {key: [] for key, _ in engines}
    for n in range(1, 9):
        for label, engine in engines:
            image = base / f"{n}-{label}.raw"
            v.run("/bin/cp", "-c", template, image)
            v.require(v.sha(image) == digest, "clone differs")
            with volume(engine, base, image, False) as root:
                for folder, entries in files.items():
                    for name, data in entries.items():
                        v.require((root / folder / name).read_bytes() == data, name)
                start = monotonic()
                for folder, entries in files.items():
                    for name in entries:
                        (root / folder / name).unlink()
                elapsed = round(monotonic() - start, 5)
            with volume(engine, base, image, True) as root:
                bench["listing"](root, dict.fromkeys(files, ()))
            v.run(v.TOOLS / "ntfsfix", "--no-action", image)
            v.require(str(base) not in v.run("/sbin/mount").decode(), "still mounted")
            image.unlink()
            results[label].append(elapsed)
            v.note("delete_control", engine=label, trial=n, seconds=elapsed)
        engines.reverse()
    sums = {k: statistics.median(times) for k, times in results.items()}
    v.note("delete_median", seed_sha256=digest, **sums)
    shutil.rmtree(base)


if __name__ == "__main__":
    main()
