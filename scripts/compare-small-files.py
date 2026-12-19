#!/usr/bin/env python3
"""Rotate two LocalNFS builds and FUSE-T over identical disposable NTFS workloads."""

import argparse
import hashlib
import importlib.util
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
from contextlib import contextmanager
from pathlib import Path
from time import monotonic as clock

sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location(
    "paired", Path(__file__).with_name("compare-legacy.py")
)
paired = importlib.util.module_from_spec(spec)
spec.loader.exec_module(paired)
v = paired.v


@contextmanager
def volume(binary, base, image, ro):
    if binary.is_dir():
        with paired.volume(None, binary, base, image, ro) as root:
            yield root
    else:
        opts = ["--no-appledouble", "--rsize", "524288", "--wsize", "524288"]
        if ro:
            opts.append("--read-only")
        with v.mounted(binary, base, image, *opts) as (root, _):
            yield root


def listing(root, files):
    for folder in files:
        names = [x for x in os.listdir(root / folder) if not x.startswith("._")]
        v.require(sorted(names) == sorted(files[folder]), "unexpected folder contents")


def trial(label, binary, number, files, chunks, digest):
    base = Path(tempfile.mkdtemp(dir="/private/tmp", prefix="rnfs-triplet-"))
    v.note("start", engine=label, trial=number, scratch=str(base))
    image = v.make_image(base, "bench", 512 + len(chunks))
    times = {}
    with volume(binary, base, image, False) as root:
        params = v.run("/usr/bin/nfsstat", "-m", root).decode().rsplit(
            "Current mount parameters:", 1
        )[-1]
        v.require("rsize=524288" in params and "wsize=524288" in params, params)
        for folder in files:
            (root / folder).mkdir()
        start = clock()
        for folder, entries in files.items():
            for name, data in entries.items():
                with (root / folder / name).open("xb") as f:
                    v.require(f.write(data) == len(data), "short write")
        times["create_s"] = clock() - start
        start = clock()
        with (root / "stream.bin").open("xb") as f:
            for chunk in chunks:
                v.require(f.write(chunk) == len(chunk), "short stream write")
            f.flush()
            os.fsync(f.fileno())
        times["write_mib_s"] = len(chunks) / (clock() - start)
        start = clock()
    times["close_s"] = clock() - start
    with volume(binary, base, image, True) as root:
        start = clock()
        listing(root, files)
        for folder, entries in files.items():
            for name, data in entries.items():
                v.require((root / folder / name).stat().st_size == len(data), name)
        times["list_stat_s"] = clock() - start
        start = clock()
        for folder, entries in files.items():
            for name, data in entries.items():
                v.require((root / folder / name).read_bytes() == data, name)
        times["read_verify_s"] = clock() - start
        start = clock()
        v.require(v.sha(root / "stream.bin") == digest, "remounted hash")
        times["read_hash_mib_s"] = len(chunks) / (clock() - start)
    with volume(binary, base, image, False) as root:
        start = clock()
        for folder, entries in files.items():
            for name in entries:
                (root / folder / name).rename(root / folder / ("r-" + name))
        times["rename_s"] = clock() - start
        for folder, entries in files.items():
            for name, data in entries.items():
                v.require((root / folder / ("r-" + name)).read_bytes() == data, name)
        start = clock()
        for folder, entries in files.items():
            for name in entries:
                (root / folder / ("r-" + name)).unlink()
        times["delete_s"] = clock() - start
    with volume(binary, base, image, True) as root:
        listing(root, dict.fromkeys(files, ()))
    with subprocess.Popen(
        [v.TOOLS / "ntfscat", image, "/stream.bin"], stdout=subprocess.PIPE
    ) as cat:
        actual = hashlib.sha256()
        while piece := cat.stdout.read(v.MIB):
            actual.update(piece)
        v.require(cat.wait(timeout=20) == 0 and actual.hexdigest() == digest, "native hash")
    v.run(v.TOOLS / "ntfsfix", "--no-action", image)
    v.require(str(base) not in v.run("/sbin/mount").decode(), "still mounted")
    shutil.rmtree(base)
    result = {key: round(value, 5) for key, value in times.items()}
    v.note("trial", engine=label, trial=number, **result)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("before", "after", "legacy-bin"):
        parser.add_argument("--" + arg, type=Path, required=True)
    parser.add_argument("--count", type=int, default=1000)
    parser.add_argument("--mib", type=int, default=1240)
    parser.add_argument("--rounds", type=int, default=3)
    args = parser.parse_args()
    v.require(os.geteuid() != 0, "run as an ordinary user")
    v.require(1 <= args.count <= 10000 and 1 <= args.mib <= 2048, "invalid size")
    v.require(1 <= args.rounds <= 12, "invalid rounds")
    engines = [
        ("before", args.before.resolve(strict=True)),
        ("after", args.after.resolve(strict=True)),
        ("FUSE-T", args.legacy_bin.resolve(strict=True)),
    ]
    for label, path in engines:
        for exe in ([path / "go-nfsv4", path / "ntfs-3g"] if label == "FUSE-T" else [path]):
            v.require(exe.is_file() and os.access(exe, os.X_OK), exe)
            v.note("binary", engine=label, name=exe.name, sha256=v.sha(exe))
    files = {}
    for i in range(args.count):
        folder = "bulk" if i < args.count // 2 else f"folder-{i % 10}"
        size = [128, 512, 1024, 4096, 16384][i % 5]
        name = f"{i:07d}-资料-{'x' * (i % 30)}.dat"
        files.setdefault(folder, {})[name] = hashlib.shake_256(name.encode()).digest(size)
    pool = [hashlib.shake_256(bytes([i])).digest(v.MIB) for i in range(16)]
    chunks = [pool[i % len(pool)] for i in range(args.mib)]
    digest = hashlib.sha256()
    for chunk in chunks:
        digest.update(chunk)
    v.note("workload", files=args.count, dirs=len(files), mib=args.mib, sha256=digest.hexdigest())
    rows = {name: [] for name, _ in engines}
    for number in range(1, args.rounds + 1):
        for name, binary in engines:
            rows[name].append(trial(name, binary, number, files, chunks, digest.hexdigest()))
        engines = engines[1:] + engines[:1]
    for name, trials in rows.items():
        v.note("median", engine=name, **{
            key: statistics.median(t[key] for t in trials) for key in trials[0]
        })


if __name__ == "__main__":
    main()
