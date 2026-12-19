#!/usr/bin/env python3
"""Cut a checkpoint at its actual fence. Only disposable regular files."""
import json
import os
import struct
import subprocess as sp
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ENGINE = Path(os.environ.get("LOCALNFS_TEST_ENGINE", ROOT / "target/release/localnfs"))
CAT = ROOT / "vendor/ntfs-3g/bin/ntfscat"
KEEP = {"/batch/keep": b"\xa6" * 8193, "/unrelated": b"\xb7" * 16385}


def require(ok, reason):
    if not ok:
        raise RuntimeError(reason)


def checkpoint(base, sector):
    # Exit after NTFS directory readback and before any free operations.
    child = sp.run(
        ["cargo", "test", "--release", "--locked", "-p", "localnfs-ntfs", "--lib",
         "crash::delete_crash::logged_power_loss", "--", "--exact", "--nocapture"],
        cwd=ROOT,
        env=dict(os.environ, TMPDIR=str(base),
                 LOCALNFS_TEST_REDO=f"{sector}.media-namespace_durable"),
        capture_output=True, text=True, timeout=180,
    )
    require(child.returncode and "exit status: 73" in child.stderr, child.stderr[-500:])
    (directory,) = base.glob("localnfs-ntfs-*")
    old = (directory / "stable").read_bytes()
    mid = (directory / "test.img").read_bytes()
    require(len(old) == len(mid) == 64 << 20, "unexpected size")
    log = directory / "host.log"
    frame = log.read_bytes()
    length = struct.unpack_from("<Q", frame, 8)[0]
    require(length and frame[:length] == frame[length:], "expected one paired transaction")
    start, final = bytearray(mid), bytearray(mid)
    groups = {"directory": [], "release": []}
    count = struct.unpack_from("<Q", frame, 80)[0]
    for i in range(count):
        row = 88 + i * (8 + 2 * sector)
        pos = struct.unpack_from("<Q", frame, row)[0]
        require(pos % sector == 0 and 4096 <= pos <= len(mid) - sector, "bad offset")
        before = frame[row+8:row+8+sector]
        after = frame[row+8+sector:row+8+2*sector]
        here = slice(pos, pos + sector)
        require(before == old[here] and before != after and mid[here] in (before, after),
                "invalid cut")
        start[here] = before
        final[here] = after
        groups["directory" if mid[here] == after else "release"].append(pos)
    log.unlink()
    return start, mid, final, groups


def run(sector):
    with tempfile.TemporaryDirectory(prefix="localnfs-phase-") as tmp:
        base = Path(tmp).resolve()
        start, mid, final, groups = checkpoint(base, sector)
        for phase, offsets in groups.items():
            require(offsets, "missing write phase")
            first, last = (start, mid) if phase == "directory" else (mid, final)
            # Alternate sectors in both directions, then simulate half of
            # every changed sector reaching disk (including one-sector FILEs).
            cases = [(offsets[i::2], w) for w in (sector, sector//2) for i in range(2)
                     if offsets[i::2]]
            if len(offsets) > 1:
                cases.append((offsets, sector//2))
            misses = 0
            for selected, width in cases:
                image, output = base / "cut.img", base / "copy.img"
                damaged = bytearray(first)
                for off in selected:
                    damaged[off:off+width] = last[off:off+width]
                image.write_bytes(damaged)
                for path, data in KEEP.items():
                    raw = sp.run([CAT, "-f", image, path], capture_output=True, timeout=15)
                    if raw.returncode:
                        require(not raw.stdout, "partial native data")
                        misses += 1
                    else:
                        require(raw.stdout == data, "silent native corruption")
                result = sp.run([ENGINE, "--image", image, "--recover-portable", output],
                                capture_output=True, timeout=30, check=True)
                require(json.loads(result.stdout)["dirty"] and output.read_bytes() == final
                        and image.read_bytes() == damaged, "recovery mismatch")
                for path, data in KEEP.items():
                    require(sp.check_output([CAT, "-f", output, path], timeout=15) == data,
                            "recovered file mismatch")
                output.unlink()
            yield dict(sector=sector, phase=phase, changed=len(offsets), copies=len(cases),
                       paths=2*len(cases), native_failures=misses)


if __name__ == "__main__":
    require(os.geteuid() != 0, "run unprivileged")
    failures = 0
    for size in (512, 4096):
        for row in run(size):
            print(json.dumps(row), flush=True)
            failures += row["native_failures"]
    if failures:
        raise SystemExit(f"FAIL native reads at real checkpoint phases: {failures}")
