#!/usr/bin/env python3
"""Offline undo experiment on generated images. No existing image accepted.

Instrument a disposable source copy only. Each write saves its before-image
and intended bytes to a private file and flushes this file before pwrite.
Replay is entirely in memory. Assumes an intact, trusted trace. This is not
an on-volume journal, a media recovery tool, or a shipping code path.
"""
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
HOOK = """static _Thread_local int trace_undo = -1;
void start_undo(int fd) { trace_undo = fd; }
"""
RECORD = """    if (writing && trace_undo >= 0) {
        unsigned char old[65536];
        uint64_t head[2] = {pos, n};
        if (d->media || n > sizeof(old) || pread(d->fd, old, n, pos) != (ssize_t)n ||
            write(trace_undo, head, sizeof(head)) != sizeof(head) ||
            write(trace_undo, old, n) != (ssize_t)n ||
            write(trace_undo, buf, n) != (ssize_t)n ||
            fcntl(trace_undo, F_FULLFSYNC, 0)) abort();
    }
"""
FIXTURE = """
#[tokio::test]
async fn record_real_writes() {
    use std::os::fd::AsRawFd;
    unsafe extern "C" { fn start_undo(fd: i32); }
    for sector in [512, 4096] {
        let img = Image::with_sector(sector);
        let fs = img.mount();
        let dir = seed(&fs).await;
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("undo-{sector}"));
        fs::create_dir(&base).unwrap();
        fs::copy(&img.path, base.join("initial")).unwrap();
        let log = File::create_new(base.join("journal")).unwrap();
        let fd = log.as_raw_fd();
        fs.call(move |_| { unsafe { start_undo(fd); } Ok(()) }).await.unwrap();
        for r in burst(&fs, dir, &NAMES) { r.await.unwrap().unwrap(); }
        fs.call(move |_| { unsafe { start_undo(-1); } Ok(()) }).await.unwrap();
        fs::copy(&img.path, base.join("after")).unwrap();
        fs.unmount().await.unwrap();
        drop(log);
    }
}
"""


def instrument(work):
    for name in ("Cargo.lock", "Cargo.toml"):
        shutil.copyfile(ROOT / name, work / name)
    shutil.copytree(ROOT / "crates", work / "crates")
    (work / "vendor").symlink_to(ROOT / "vendor", target_is_directory=True)
    crate = work / "crates/localnfs-ntfs"
    bridge = crate / "src/bridge.c"
    original = bridge.read_text()
    anchor = "    ssize_t result;\n    do {\n        result = writing ? pwrite"
    assert original.count(anchor) == original.count("static int transfer(") == 1
    text = original.replace("static int transfer(", HOOK + "static int transfer(")
    bridge.write_text(text.replace(anchor, RECORD + anchor))
    with (crate / "src/delete_crash.rs").open("a") as out:
        out.write(FIXTURE)
    env = dict(os.environ, CARGO_TARGET_DIR=str(work / "target"), TMPDIR=str(work))
    subprocess.run(["cargo", "test", "--locked", "--offline", "--release", "-p",
                    "localnfs-ntfs", "--lib", "record_real_writes"], check=True,
                   cwd=work, env=env)
    return crate


def replay(base, sector):
    initial = (base / "initial").read_bytes()
    current = bytearray(initial)
    buf = (base / "journal").read_bytes()
    steps = []
    unique = set()
    i = cases = partial = 0
    while i < len(buf):
        off, n = struct.unpack_from("<QQ", buf, i)
        i += 16
        assert n and n % sector == off % sector == 0 and off + n <= len(current)
        prior, post = buf[i:i + n], buf[i + n:i + n * 2]
        i += n * 2
        assert len(post) == n and current[off:off + n] == prior
        steps.append((off, prior))
        unique.update(range(off, off + n, sector))
        for cut in range(0, n + 1, sector // 2):
            current[off:off + n] = post[:cut] + prior[cut:]
            recovered = current.copy()
            for addr, old in reversed(steps):
                recovered[addr:addr + len(old)] = old
            assert recovered == initial
            partial += int(0 < cut < n)
            cases += 1
    assert steps and i == len(buf) and current == (base / "after").read_bytes()
    with (base / "undo-only").open("xb") as out:
        out.write(recovered)
    for name, pattern in [("/unrelated", b"\xb7" * 16385), ("/batch/keep", b"\xa6" * 8193)]:
        payload = subprocess.check_output([ROOT / "vendor/ntfs-3g/bin/ntfscat", "-f",
                                           base / "undo-only", name], stderr=subprocess.PIPE)
        assert payload == pattern
    print(json.dumps(dict(sector=sector, writes=len(steps), scenarios=cases,
                          partial=partial, undo_bytes=sum(len(data) for _, data in steps),
                          unique_sectors=len(unique), full_compare=True)), flush=True)


if __name__ == "__main__":
    if os.geteuid() == 0 or len(sys.argv) != 1 or not __debug__:
        sys.exit("Run unprivileged with assertions enabled and no arguments.")
    with tempfile.TemporaryDirectory(prefix="localnfs-undo-", dir="/private/tmp") as tmp:
        root = instrument(Path(tmp))
        for size in (512, 4096):
            replay(root / f"undo-{size}", size)
