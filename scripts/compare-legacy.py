#!/usr/bin/env python3
"""Alternating, equal-sized I/O on separate new NTFS images with native readback."""

import argparse
import hashlib
import importlib.util
import os
import shutil
import statistics
import subprocess
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "legacy", Path(__file__).with_name("verify-legacy.py")
)
legacy = importlib.util.module_from_spec(spec)
spec.loader.exec_module(legacy)
v = legacy.v
BLOCK = 524288


@contextmanager
def volume(engine, old, base, image, read_only):
    if old is not None:
        with legacy.old(old, base, image, read_only, block=BLOCK) as m:
            yield m
    else:
        args = ["--rsize", str(BLOCK), "--wsize", str(BLOCK)]
        if read_only:
            args.append("--read-only")
        with v.mounted(engine, base, image, *args, name="modern") as (m, _):
            yield m


def trial(engine, old, index, chunks, digest):
    base = Path(tempfile.mkdtemp(dir="/private/tmp", prefix="rnfs-paired-"))
    label = "FUSE-T" if old is not None else "LocalNFS"
    v.note("start", engine=label, trial=index, scratch=str(base))
    image = v.make_image(base, "benchmark", 1664)
    names = [f"{i:07}资料-{'x' * (i % 30)}.txt" for i in range(500)]
    with volume(engine, old, base, image, False) as m:
        options = (
            v.run("/usr/bin/nfsstat", "-m", m)
            .decode()
            .rsplit("Current mount parameters:", 1)[-1]
        )
        v.require(f"rsize={BLOCK}" in options and f"wsize={BLOCK}" in options, options)
        stream = m / "stream.bin"
        started = time.monotonic()
        with stream.open("xb") as f:
            for data in chunks:
                v.require(f.write(data) == len(data), "short write")
            f.flush()
            os.fsync(f.fileno())
        written = time.monotonic()
        v.require(v.sha(stream) == digest, "mounted hash")
        folder = m / "files"
        t = time.monotonic()
        folder.mkdir()
        for i, name in enumerate(names):
            data = str(i).encode()
            v.require((folder / name).write_bytes(data) == len(data), "short file")
        created = time.monotonic() - t
    with volume(engine, old, base, image, True) as m:
        folder = m / "files"
        t = time.monotonic()
        entries = [s for s in os.listdir(folder) if not s.startswith("._")]
        v.require(sorted(entries) == names, "directory mismatch")
        for i in range(0, len(names), 45):
            v.require(
                (folder / names[i]).read_bytes() == str(i).encode(), "sample mismatch"
            )
        listed = time.monotonic() - t
        t = time.monotonic()
        v.require(v.sha(m / "stream.bin") == digest, "remount hash")
        read = time.monotonic() - t
    with subprocess.Popen(
        [v.TOOLS / "ntfscat", image, "/stream.bin"], stdout=subprocess.PIPE
    ) as cat:
        actual = hashlib.sha256()
        while piece := cat.stdout.read(v.MIB):
            actual.update(piece)
        v.require(
            cat.wait(timeout=20) == 0 and actual.hexdigest() == digest, "native hash"
        )
    v.run(v.TOOLS / "ntfsfix", "--no-action", image)
    v.require(str(base) not in v.run("/sbin/mount").decode(), "still mounted")
    shutil.rmtree(base)
    metrics = {
        "write_fsync_mib_s": round(len(chunks) / (written - started), 2),
        "reopen_read_hash_mib_s": round(len(chunks) / read, 2),
        "create_500_s": round(created, 3),
        "list_sample_ms": round(1000 * listed, 3),
    }
    v.note("trial", engine=label, trial=index, sha256=digest, **metrics)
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
        v.note("binary", name=path.name, sha256=v.sha(path))
    chunks = [os.urandom(v.MIB) for _ in range(16)] * 64
    digest = hashlib.sha256()
    for chunk in chunks:
        digest.update(chunk)
    results = {}
    for n in range(1, 4):
        for previous in (old, None) if n % 2 else (None, old):
            key, metrics = trial(engine, previous, n, chunks, digest.hexdigest())
            results.setdefault(key, []).append(metrics)
    for label, rows in results.items():
        v.note(
            "median",
            engine=label,
            **{k: statistics.median(row[k] for row in rows) for k in rows[0]},
        )


if __name__ == "__main__":
    main()
