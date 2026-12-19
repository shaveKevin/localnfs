#!/usr/bin/env python3
"""Time deletion only on APFS clones of one verified, disposable NTFS image."""
import argparse
import errno
import os
import runpy
import shutil
import statistics
import tempfile
from pathlib import Path
from time import monotonic

here = Path(__file__).resolve().parent
bench = runpy.run_path(str(here / "compare-small-files.py"))
volume, v = bench["volume"], bench["v"]
delete = runpy.run_path(str(here / "verify-recursive-delete.py"))["delete"]
guard = b"keep this sibling"
cases = ("flat", "projects", "wide")


def contents():
    for i in range(1000):
        yield f"flat/item{i:04}.txt"
    for i in range(40):
        for j in range(30):
            folder = (".venv/lib", "Pods/Sources", "node_modules/pkg",
                      f"App{i}.xcodeproj/project.xcworkspace", "src")[j % 5]
            yield f"projects/工程{i}/{folder}/module{j}.py"
    for i in range(6000):
        yield f"wide/client_event_{i:06}.cpython-312.pyc"


def seed(engine, base):
    image = v.make_image(base, "seed", 160)
    with volume(engine, base, image, False) as m:
        (m / "keep").write_bytes(guard)
        dirs = set()
        for i, name in enumerate(contents()):
            f = m / name
            if f.parent not in dirs:
                f.parent.mkdir(parents=True, exist_ok=True)
                dirs.add(f.parent)
            v.require(f.write_bytes(i.to_bytes(8, "big")) == 8, "short write")
    with volume(engine, base, image, True) as m:
        files = {str((Path(folder) / n).relative_to(m)) for tree in cases
                 for folder, _, names in os.walk(m / tree) for n in names}
        v.require(files == set(contents()), "invalid seed")
    v.run(v.TOOLS / "ntfsfix", "--no-action", image)
    return image


def trial(label, binary, base, seed_image, digest, number, slim):
    image = base / "clone.raw"
    v.require(not image.exists(), "leftover clone")
    v.run("/bin/cp", "-c", seed_image, image)
    v.require(v.sha(image) == digest, "clone mismatch")
    with volume(binary, base, image, False) as m:
        opts = v.run("/usr/bin/nfsstat", "-m", m).decode().rsplit(
            "Current mount parameters:", 1)[-1]
        v.require("rsize=524288" in opts and "wsize=524288" in opts, opts)
        results = {}
        incomplete = set()
        for tree in cases:
            start = monotonic()
            try:
                delete(m, m / tree, slim)
            except OSError as err:
                v.note("failure", engine=label, trial=number, tree=tree, errno=err.errno)
                # The legacy client can stop after the first page. Preserve
                # this as a failed sample, never as a short winning time.
                if label != "FUSE-T" or not slim or err.errno != errno.ENOTEMPTY:
                    raise
                incomplete.add(tree)
                results[tree] = None
                continue
            results[tree] = round(monotonic() - start, 6)
            v.require((m / "keep").read_bytes() == guard, "sibling lost")
            v.note("timing", engine=label, trial=number, tree=tree, seconds=results[tree])
        start = monotonic()
    results["detach"] = round(monotonic() - start, 6)
    with volume(binary, base, image, True) as m:
        v.require(set(cases).intersection(os.listdir(m)) == incomplete, "reappeared")
        for tree in sorted(incomplete):
            def error(err):
                raise err
            remaining = sum(len(files) for _, _, files in os.walk(m / tree, onerror=error))
            v.require(remaining > 0, "no residue despite ENOTEMPTY")
            v.note("incomplete", engine=label, trial=number, tree=tree, remaining=remaining)
        v.require((m / "keep").read_bytes() == guard, "lost sibling")
    v.require(v.run(v.TOOLS / "ntfscat", image, "/keep") == guard, "offline mismatch")
    v.run(v.TOOLS / "ntfsfix", "--no-action", image)
    v.require(str(base) not in v.run("/sbin/mount").decode(), "still mounted")
    image.unlink()
    v.note("partial" if incomplete else "verified", engine=label, trial=number, **results)
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", required=True, type=Path)
    parser.add_argument("--after", type=Path, required=True)
    parser.add_argument("--legacy-bin", required=True, type=Path)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--mode", choices=["classic", "slim", "both"], default="both")
    args = parser.parse_args()
    v.require(os.geteuid() and 1 <= args.rounds <= 12, "ordinary user, 1..12 rounds")
    os.environ.pop("RUST_LOG", None)
    engines = {"before": args.before.resolve(strict=True), "after": args.after.resolve(strict=True),
               "FUSE-T": args.legacy_bin.resolve(strict=True)}
    base = Path(tempfile.mkdtemp(dir="/private/tmp", prefix="localnfs-bulk-"))
    v.note("start", scratch=str(base),
           ntfs3g=v.sha(engines["FUSE-T"] / "ntfs-3g"),
           hashes={k: v.sha(b / "go-nfsv4" if b.is_dir() else b) for k, b in engines.items()})
    image = seed(engines["before"], base)
    digest = v.sha(image)
    v.note("seed", sha256=digest)
    modes = ("classic", "slim") if args.mode == "both" else (args.mode,)
    failed = False
    for mode in modes:
        v.note("mode", mode=mode)
        data = {label: [] for label in engines}
        keys = list(engines)
        for n in range(args.rounds):
            for label in keys:
                data[label].append(trial(label, engines[label], base, image, digest,
                                         n+1, mode == "slim"))
            keys = keys[1:] + keys[:1]
        for label, rows in data.items():
            medians = {}
            for k in rows[0]:
                samples = [row[k] for row in rows]
                if None in samples:
                    failed = True
                    medians[k] = None
                else:
                    medians[k] = statistics.median(samples)
            v.note("median", mode=mode, engine=label, **medians)
    v.require(str(base) not in v.run("/sbin/mount").decode(), "still mounted")
    shutil.rmtree(base)
    if failed:
        raise SystemExit("Incomplete legacy trees excluded from comparison")


if __name__ == "__main__":
    main()
