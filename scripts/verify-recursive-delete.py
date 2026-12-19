#!/usr/bin/env python3
"""macOS streaming removal, limited to trees generated on private NTFS images."""

import argparse
import ctypes
import errno
import importlib.util
import os
import shutil
import sys
import tempfile
from pathlib import Path

sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location(
    "legacy", Path(__file__).with_name("verify-legacy.py")
)
legacy = importlib.util.module_from_spec(spec)
spec.loader.exec_module(legacy)
v = legacy.v
TREES = (
    (".venv/lib/python3.12/site-packages/openai/types/realtime", ".cpython-312.pyc"),
    ("node_modules/@fixture/core/dist/modules", ".d.ts"),
    ("Pods/Target Support Files/项目", ".swift"),
)
# Darwin removefile.h. SLIM streams directory entries while mutating the tree.
RECURSIVE = 1
SLIM = 1 << 11
removefile = ctypes.CDLL(None, use_errno=True).removefile
removefile.argtypes = [ctypes.c_char_p, ctypes.c_void_p, ctypes.c_uint32]
removefile.restype = ctypes.c_int
GUARD = b"unrelated sibling must survive"


def name(index):
    return f"5-AI大模型原理与API使用-{index}"


def populate(mount, index, count, dirs):
    target, suffix = TREES[index]
    root = mount / name(index)
    deep = root / target
    deep.mkdir(parents=True)
    siblings = []
    for i in range(dirs - 1 - len(Path(target).parts)):
        child = deep.parent / f"分组-{i:03d}"
        child.mkdir()
        siblings.append(child)
    wide = min(1000, count - len(siblings))
    for i in range(count):
        folder = deep if i < wide else siblings[(i - wide) % len(siblings)]
        data = str(i).encode()
        path = folder / f"client_data_event_{i:04d}{suffix}"
        v.require(path.write_bytes(data) == len(data), "short write")


def delete(mount, root, slim):
    v.require(
        root.parent == mount and os.path.ismount(mount)
        and not root.is_symlink() and root.is_dir()
        and root.stat().st_dev == mount.stat().st_dev,
        "unexpected test target",
    )
    if removefile(os.fsencode(root), None, RECURSIVE | (SLIM if slim else 0)):
        error = ctypes.get_errno()
        raise OSError(error, os.strerror(error), str(root))
    v.require(not os.path.lexists(root), "tree still present")


def run_case(engine, base, seed, hidden, cache, slim):
    image = base / f"delete-{hidden}-{cache}-{slim}.raw"
    # Always start from an identical, cleanly unmounted image.
    shutil.copyfile(seed, image)
    opts = ["--cache-ms", str(cache)] + (["--no-appledouble"] if hidden else [])
    with v.mounted(engine, base, image, *opts) as (m, _):
        for i, (tree, _) in enumerate(TREES):
            delete(m, m / name(i), slim)
            v.require((m / "outside.txt").read_bytes() == GUARD, "sibling changed")
            v.note("deleted", tree=tree, hidden=hidden, cache_ms=cache, slim=slim)
    with v.mounted(engine, base, image, "--read-only") as (m, _):
        for i in range(len(TREES)):
            v.require(name(i) not in os.listdir(m), "tree reappeared on remount")
        v.require((m / "outside.txt").read_bytes() == GUARD, "lost sibling")
    v.require(v.run(v.TOOLS / "ntfscat", image, "/outside.txt") == GUARD, "native read")
    v.run(v.TOOLS / "ntfsfix", "--no-action", image)
    v.require(str(base) not in v.run("/sbin/mount").decode(), "still mounted")
    image.unlink()


def companions(engine, base):
    image = v.make_image(base, "companions", 96)
    with v.mounted(engine, base, image) as (m, _):
        check_name_limit(m)
        (m / "pair").mkdir()
        (m / "pair/doc").write_bytes(b"body")
        (m / "protected").mkdir()
    legacy.seed(image, base, "pair/._doc", legacy.fixture())
    legacy.seed(image, base, "protected/._user", GUARD)
    with v.mounted(engine, base, image, "--no-appledouble") as (m, _):
        v.require(os.listdir(m / "pair") == ["doc"], "sidecar exposed")
        delete(m, m / "pair", True)
        v.require(not os.listdir(m / "protected"), "orphan exposed")
        try:
            (m / "protected").rmdir()
        except OSError as error:
            v.require(error.errno == errno.ENOTEMPTY, error)
        else:
            raise RuntimeError("removed hidden user data")
    with v.mounted(engine, base, image, "--read-only") as (m, _):
        v.require("pair" not in os.listdir(m), "verified pair remains")
        v.require((m / "protected/._user").read_bytes() == GUARD, "orphan changed")
    v.run(v.TOOLS / "ntfsfix", "--no-action", image)
    v.note("companions", paired="deleted", orphan="preserved")


def check_name_limit(mount):
    # MAXNAME counts UTF-8 bytes, while NTFS checks UTF-16 code units.
    for text in ("长" * 255, "🧪" * 127 + "中"):
        target = mount / text
        v.require(target.write_bytes(GUARD) == len(GUARD), "long name short write")
        v.require(target.read_bytes() == GUARD, "long name changed")
        target.unlink()
    for text in ("a" * 256, "🧪" * 128):
        try:
            (mount / text).touch(exist_ok=False)
        except OSError as exc:
            v.require(exc.errno == errno.ENAMETOOLONG, exc)
        else:
            raise RuntimeError("NTFS accepted more than 255 UTF-16 units")


def limits(engine, base):
    # Reproduce the previously failing cardinalities through the kernel.
    image = v.make_image(base, "limits", 512)
    with v.mounted(engine, base, image, "--no-appledouble") as (m, _):
        check_name_limit(m)
        (m / "outside.txt").write_bytes(GUARD)
        for name, count in (("nested", 4700), ("long", 13000), ("wide", 66100)):
            root = m / name
            root.mkdir()
            suffix = ("长" * 205 if name == "long" else "") + "数据.bin"
            for i in range(count):
                path = root / f"part-{i:06}-{suffix}"
                if name == "nested":
                    path.mkdir()
                    (path / "a").touch(exist_ok=False)
                    (path / "b").touch(exist_ok=False)
                else:
                    v.require(path.write_bytes(i.to_bytes(8, "big")) == 8, "short write")
            v.note("seed", tree=name, count=count)
    with v.mounted(engine, base, image, "--no-appledouble") as (m, _):
        for name, count in (("nested", 4700), ("long", 13000), ("wide", 66100)):
            root = m / name
            v.require(len(set(os.listdir(root))) == count, "incomplete directory")
            if name == "long":
                for i in (0, 5600, count - 1):
                    path = root / (f"part-{i:06}-" + "长" * 205 + "数据.bin")
                    v.require(path.read_bytes() == i.to_bytes(8, "big"), "long path")
            delete(m, root, True)
            v.require((m / "outside.txt").read_bytes() == GUARD, "sibling lost")
            v.note("limit-deleted", tree=name, count=count)
    with v.mounted(engine, base, image, "--read-only") as (m, _):
        v.require(not {"nested", "long", "wide"}.intersection(os.listdir(m)), "residue")
        v.require((m / "outside.txt").read_bytes() == GUARD, "sibling changed")
    v.require(v.run(v.TOOLS / "ntfscat", image, "/outside.txt") == GUARD, "native read")
    v.run(v.TOOLS / "ntfsfix", "--no-action", image)
    v.require(str(base) not in v.run("/sbin/mount").decode(), "still mounted")
    image.unlink()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--engine", type=Path, default=v.ROOT / "target/release/localnfs")
    parser.add_argument("--full", action="store_true")
    parser.add_argument("--limits", action="store_true", help="also test wide trees and long names")
    args = parser.parse_args()
    v.require(os.geteuid() != 0 and sys.platform == "darwin", "requires ordinary macOS user")
    engine = args.engine.resolve(strict=True)
    base = Path(tempfile.mkdtemp(prefix="rnfs-recursive-", dir="/private/tmp"))
    count, dirs = (3535, 405) if args.full else (512, 26)
    v.note("start", scratch=str(base), files_per_tree=count, dirs_per_tree=dirs,
           engine=v.sha(engine))
    seed = v.make_image(base, "seed", 256)
    with v.mounted(engine, base, seed, "--no-appledouble") as (m, _):
        (m / "outside.txt").write_bytes(GUARD)
        for i in range(len(TREES)):
            populate(m, i, count, dirs)
    with v.mounted(engine, base, seed, "--read-only") as (m, _):
        for i in range(len(TREES)):
            sizes = [len(files) for _, _, files in os.walk(m / name(i))]
            v.require((sum(sizes), len(sizes)) == (count, dirs), "seed tree incomplete")
    for hidden in (True, False):
        run_case(engine, base, seed, hidden, 100, True)
    if args.full:
        run_case(engine, base, seed, True, 0, True)
        run_case(engine, base, seed, True, 100, False)
    companions(engine, base)
    if args.limits:
        limits(engine, base)
    v.require(str(base) not in v.run("/sbin/mount").decode(), "still mounted")
    shutil.rmtree(base)
    v.note("passed", full=args.full)


if __name__ == "__main__":
    main()
