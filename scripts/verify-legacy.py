#!/usr/bin/env python3
"""Two-way metadata migration on a new ordinary image. No installation.

With --legacy-bin use the original FUSE-T bundle. Without it, seed a synthetic
Darwin v2 fixture with ntfscp and verify the export independently.
"""

import argparse
import importlib.util
import json
import os
import shutil
import struct
import subprocess as sp
import tempfile
import time
import unicodedata
from contextlib import contextmanager
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "verify", Path(__file__).with_name("verify-macos.py")
)
v = importlib.util.module_from_spec(spec)
spec.loader.exec_module(v)
require = v.require
attrs = {
    "com.apple.FinderInfo": b"TEXTttxt" + bytes(24),
    "com.apple.ResourceFork": bytes(range(256)) * 12,
    "com.purentfs.test": b"abc\0xyz",
}
body = b"document version 1"
original = "资料-Résumé.txt"
renamed = "renamed.txt"


def fixture():
    key = b"com.purentfs.test\0"
    data = attrs["com.purentfs.test"]
    fork = attrs["com.apple.ResourceFork"]
    head = bytearray(3810)
    struct.pack_into(
        ">II16sH6I",
        head,
        0,
        0x51607,
        0x20000,
        b"Mac OS X        ",
        2,
        9,
        50,
        len(head) - 50,
        2,
        len(head),
        len(fork),
    )
    head[50:82] = attrs["com.apple.FinderInfo"]
    struct.pack_into(
        ">4sIIII12xHH", head, 84, b"ATTR", 0, len(head), 152, len(data), 0, 1
    )
    struct.pack_into(">IIHB", head, 120, 152, len(data), 0, len(key))
    head[131 : 131 + len(key)] = key
    head[152 : 152 + len(data)] = data
    return head + fork


def seed(image, base, name, content):
    src = base / "input"
    src.write_bytes(content)
    v.run(v.TOOLS / "ntfscp", image, src, "/" + name)


@contextmanager
def old(bin_dir, base, image, ro=False, *, block=None):
    mount = base / "legacy"
    mount.mkdir(mode=0o700)
    options = [
        "no_detach",
        "nobrowse",
        "nosuid",
        "nodev",
        f"uid={os.getuid()}",
        f"gid={os.getgid()}",
    ]
    if block is not None:
        require(block == 524288, "expected 512 KiB")
        options.append(f"rwsize={block}")
    if ro:
        options.append("ro")
    env = dict(os.environ, FUSE_NFSSRV_PATH=str(bin_dir / "go-nfsv4"))
    with (base / "legacy.log").open("ab") as log:
        p = sp.Popen(
            [bin_dir / "ntfs-3g", image, mount, "-o", ",".join(options)],
            env=env,
            stdout=log,
            stderr=log,
        )
        try:
            deadline = time.monotonic() + 20
            while not os.path.ismount(mount):
                require(
                    p.poll() is None and time.monotonic() < deadline,
                    "legacy mount failed",
                )
                time.sleep(0.05)
            yield mount
        finally:
            if os.path.ismount(mount):
                v.run("/sbin/umount", mount)
            require(
                p.wait(timeout=20) == 0 and not os.path.ismount(mount),
                "legacy close failed",
            )
            mount.rmdir()


def check(path):
    require(path.read_bytes() == body, path)
    for key, data in attrs.items():
        require(
            bytes.fromhex(v.run("/usr/bin/xattr", "-px", key, path).decode()) == data,
            (key, path),
        )


def convert(engine, image, action, name):
    result = json.loads(
        v.run(engine, "--image", image, f"--{action}-appledouble", name)
    )
    require(result["operation"] == action and result["count"] >= 3, result)
    v.note("converted", **result)


def exercise(engine, base, legacy):
    image = v.make_image(base, "migration", 128)
    if legacy:
        with old(legacy, base, image) as m:
            f = m / original
            f.write_bytes(body)
            for k, value in attrs.items():
                v.run("/usr/bin/xattr", "-wx", k, value.hex(), f)
        with old(legacy, base, image, True) as m:
            check(m / original)
    else:
        seed(image, base, original, body)
        seed(image, base, "._" + original, fixture())

    before = v.sha(image)
    with v.mounted(engine, base, image, "--read-only", "--no-appledouble") as (m, _):
        check(m / unicodedata.normalize("NFD", original))
        require(not (m / ("._" + original)).exists(), "raw companion exposed")
    require(v.sha(image) == before, "read-only inspection changed image")
    with v.mounted(engine, base, image) as (m, _):
        check(m / original)
        original_sidecar = v.sha(m / ("._" + original))
        (m / original).rename(m / renamed)
        check(m / renamed)
        require(
            v.sha(m / ("._" + renamed)) == original_sidecar
            and not (m / ("._" + original)).exists(),
            "companion pairing",
        )
        (m / "replacement").write_bytes(b"keep both")
        try:
            os.replace(m / "replacement", m / renamed)
        except OSError:
            pass
        else:
            raise RuntimeError("replaced paired target")
        require((m / "replacement").read_bytes() == b"keep both", "lost replacement")
        check(m / renamed)
    if legacy:
        with old(legacy, base, image, True) as m:
            check(m / renamed)
    v.note("paired-rename", legacy=bool(legacy))
    convert(engine, image, "import", renamed)
    for k, value in attrs.items():
        require(
            v.run(
                v.TOOLS / "ntfscat", "-n", "LocalNFS.xattr." + k, image, "/" + renamed
            )
            == value,
            "native attribute",
        )
    with v.mounted(engine, base, image, "--read-only") as (m, _):
        check(m / renamed)
        require(not (m / ("._" + renamed)).exists(), "duplicate companion")
    convert(engine, image, "export", renamed)
    raw = v.run(v.TOOLS / "ntfscat", image, "/._" + renamed)
    require(
        raw[50:82] == attrs["com.apple.FinderInfo"]
        and raw.endswith(attrs["com.apple.ResourceFork"]),
        "invalid legacy values",
    )
    if legacy:
        with old(legacy, base, image, True) as m:
            check(m / renamed)
    convert(engine, image, "import", renamed)
    with v.mounted(engine, base, image, "--read-only") as (m, _):
        check(m / renamed)
    # Conflicting legacy bytes cannot replace an existing native value.
    conflicting = fixture()
    conflicting[-1] ^= 1
    seed(image, base, "._" + renamed, conflicting)
    for action in ("import", "export"):
        reply = sp.run(
            [engine, "--image", image, f"--{action}-appledouble", renamed],
            capture_output=True,
            timeout=20,
            check=False,
        )
        require(
            reply.returncode != 0 and json.loads(reply.stdout)["event"] == "error",
            reply,
        )
    require(
        v.run(v.TOOLS / "ntfscat", image, "/._" + renamed) == conflicting,
        "changed conflicting companion",
    )
    require(
        v.run(
            v.TOOLS / "ntfscat",
            "-n",
            "LocalNFS.xattr.com.apple.ResourceFork",
            image,
            "/" + renamed,
        )
        == attrs["com.apple.ResourceFork"],
        "changed conflicting fork",
    )
    v.run(v.TOOLS / "ntfsfix", "--no-action", image)
    v.note("conflict-preserved")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--legacy-bin", type=Path)
    parser.add_argument(
        "--engine", type=Path, default=v.ROOT / "target/release/localnfs"
    )
    args = parser.parse_args()
    require(os.geteuid() != 0, "run as an ordinary user")
    base = Path(tempfile.mkdtemp(dir="/private/tmp", prefix="rnfs-legacy-"))
    print("scratch", base, flush=True)
    exercise(
        args.engine.resolve(),
        base,
        args.legacy_bin.resolve() if args.legacy_bin else None,
    )
    require(str(base) not in v.run("/sbin/mount").decode(), "still mounted")
    shutil.rmtree(base)
