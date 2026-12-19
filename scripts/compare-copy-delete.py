#!/usr/bin/env python3
"""macOS copy followed by xattr enumeration and removefile on disposable images."""
import argparse
import ctypes as c
import os
import runpy
import shutil
import subprocess
import tempfile
from pathlib import Path
from time import monotonic

helpers = runpy.run_path(str(Path(__file__).with_name("compare-bulk-delete.py")))
v, volume, delete = (helpers[key] for key in ("v", "volume", "delete"))
lib = c.CDLL(None, use_errno=True)
lib.setxattr.argtypes = [c.c_char_p, c.c_char_p, c.c_char_p, c.c_size_t, c.c_uint32, c.c_int]
lib.getxattr.argtypes = [c.c_char_p, c.c_char_p, c.c_void_p, c.c_size_t, c.c_uint32, c.c_int]
lib.listxattr.argtypes = [c.c_char_p, c.c_void_p, c.c_size_t, c.c_int]
lib.getxattr.restype = lib.listxattr.restype = c.c_ssize_t
KEYS = (b"com.purentfs.source", b"com.purentfs.tags", b"com.purentfs.flags")
GUARD = b"outside the copied tree"


def body(i):
    return i.to_bytes(4, "big") * (1 + i % 1024)


def fixture(src, args):
    src.mkdir()
    folders = [Path(".venv/lib"), Path("node_modules/pkg"), Path("Pods/Sources")]
    for i in range(args.dirs):
        (src / folders[i % 3] / f"工程-{i:04}").mkdir(parents=True)
    files = []
    for i in range(args.files):
        j = i % args.dirs
        name = folders[j % 3] / f"工程-{j:04}" / f"项目-{i:06}.pdf"
        f = src / name
        f.write_bytes(body(i))
        if args.attrs:
            for key in KEYS:
                val = key + i.to_bytes(4, "big")
                if lib.setxattr(os.fsencode(f), key, val, len(val), 0, 1):
                    raise OSError(c.get_errno(), "setxattr")
        files.append(name)
    for i in range(args.links):
        (src / f"链接-{i}").symlink_to(files[i % len(files)])
    return files


def verify(f, i, attributes, full):
    path = os.fsencode(f)
    buf = c.create_string_buffer(4096)
    n = lib.listxattr(path, buf, len(buf), 1)
    if n < 0:
        raise OSError(c.get_errno(), "listxattr")
    if attributes:
        v.require(set(KEYS).issubset(buf.raw[:n].split(b"\0")), f"missing attrs on {f}")
    if full:
        v.require(f.read_bytes() == body(i), f"bad data on {f}")
        if attributes:
            for key in KEYS:
                n = lib.getxattr(path, key, buf, len(buf), 0, 1)
                if n < 0:
                    raise OSError(c.get_errno(), "getxattr")
                v.require(buf.raw[:n] == key + i.to_bytes(4, "big"), f"bad xattr on {f}")


def trial(label, engine, base, seed, files, args, number):
    info = dict(engine=label, trial=number)
    image = base / "clone.raw"
    v.require(not image.exists(), "old clone")
    v.run("/bin/cp", "-c", seed, image)
    problems = {}
    with volume(engine, base, image, False) as m:
        params = v.run("/usr/bin/nfsstat", "-m", m).decode().rsplit(
            "Current mount parameters:", 1)[-1]
        v.require("rsize=524288" in params and "wsize=524288" in params, params)
        d = m / "batch"
        (m / "keep").write_bytes(GUARD)
        v.note("start", **info)
        start = monotonic()
        cp = subprocess.run(["/usr/bin/ditto", base / "source", d], capture_output=True,
                            timeout=1800)
        info["copy_s"] = round(monotonic() - start, 6)
        v.require(cp.returncode == 0 and not cp.stderr, cp.stderr[:1024])
        v.note("copied", **info)
        indices = range(len(files)) if args.full else sorted(
            {0, 1, 5, len(files)//2, len(files)-1} | set(range(min(16, args.dirs))))
        for i in indices:
            try:
                verify(d / files[i], i, args.attrs, args.full)
            except OSError as err:
                if label == "after":
                    raise
                k = f"{err.strerror}:{err.errno}"
                problems[k] = problems.get(k, 0) + 1
        for i in range(args.links):
            v.require(os.readlink(d / f"链接-{i}") == str(files[i % len(files)]), "bad symlink")
        info["errors"] = problems
        v.note("checked", checked=len(indices), **info)
        start = monotonic()
        try:
            delete(m, d, args.slim)
            info["delete_s"] = round(monotonic() - start, 6)
        except OSError as err:
            if label == "after":
                raise
            info["delete_errno"] = err.errno
        v.require((m / "keep").read_bytes() == GUARD, "lost sibling")
        start = monotonic()
    info["detach_s"] = round(monotonic() - start, 6)
    with volume(engine, base, image, True) as m:
        v.require(("batch" in os.listdir(m)) == ("delete_errno" in info), "unexpected residue")
        v.require((m / "keep").read_bytes() == GUARD, "remount mismatch")
    v.require(v.run(v.TOOLS / "ntfscat", image, "/keep") == GUARD, "offline mismatch")
    v.run(v.TOOLS / "ntfsfix", "--no-action", image)
    v.require(str(base) not in v.run("/sbin/mount").decode(), "still mounted")
    image.unlink()
    v.note("partial" if problems or "delete_errno" in info else "verified", **info)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", type=Path)
    parser.add_argument("--after", type=Path, required=True)
    parser.add_argument("--legacy-bin", type=Path)
    parser.add_argument("--files", type=int, default=2301)
    parser.add_argument("--dirs", type=int, default=36)
    parser.add_argument("--links", type=int, default=0)
    parser.add_argument("--rounds", type=int, default=1)
    parser.add_argument("--attrs", action="store_true")
    parser.add_argument("--full", action="store_true")
    parser.add_argument("--slim", action="store_true")
    args = parser.parse_args()
    v.require(os.geteuid() and 6 <= args.files <= 50000 and 1 <= args.dirs <= args.files
              and 0 <= args.links <= args.files and 1 <= args.rounds <= 12, "invalid workload")
    os.environ.pop("RUST_LOG", None)
    engines = [(k, p.resolve(strict=True)) for k, p in
               [("before", args.before), ("after", args.after), ("FUSE-T", args.legacy_bin)] if p]
    base = Path(tempfile.mkdtemp(dir="/private/tmp", prefix="localnfs-copy-delete-"))
    v.note("fixture", scratch=str(base), args=str(args),
           hashes={k: v.sha(p / "go-nfsv4" if p.is_dir() else p) for k, p in engines})
    files = fixture(base / "source", args)
    seed = v.make_image(base, "seed", 128 + (args.files + args.dirs + args.links)//32)
    for n in range(args.rounds):
        for label, engine in engines:
            trial(label, engine, base, seed, files, args, n+1)
        engines = engines[1:] + engines[:1]
    v.require(str(base) not in v.run("/sbin/mount").decode(), "still mounted")
    shutil.rmtree(base)


if __name__ == "__main__":
    main()
