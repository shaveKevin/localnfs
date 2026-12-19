#!/usr/bin/env python3
"""Race Darwin du against ditto on an owned NTFS image, then verify and delete."""
import os
import runpy
import shutil
import subprocess as sp
import tempfile
import time
from pathlib import Path
from types import SimpleNamespace

helpers = runpy.run_path(str(Path(__file__).with_name("compare-copy-delete.py")))
v = helpers["v"]


def trial(engine, base, image, source, files, index):
    with v.mounted(engine, base, image, "--no-appledouble", name=f"trial{index}") as (m, _):
        dst = m / "tree"
        scans = 0
        failed = []
        with tempfile.TemporaryFile(dir=base) as error:
            with sp.Popen(["/usr/bin/ditto", source, dst], stderr=error) as copy:
                while copy.poll() is None:
                    if dst.exists():
                        scans += 1
                        out = sp.run(
                            ["/usr/bin/du", "-sk", dst], capture_output=True, timeout=90
                        )
                        if out.returncode or out.stderr:
                            failed.append(out.stderr[:240])
                    time.sleep(0.12)
                error.seek(0)
                if copy.wait() or error.read(1):
                    error.seek(0)
                    raise RuntimeError("ditto failed", error.read(500))
        print("concurrent scans", scans, "failed", len(failed), flush=True)
        for _ in range(3):
            sp.run(["/usr/bin/du", "-sk", dst], check=True, timeout=90)
        for i, path in enumerate(files):
            helpers["verify"](dst / path, i, True, True)
        helpers["delete"](m, dst, True)
        if os.path.lexists(dst) or not scans or failed:
            raise RuntimeError("incomplete or failed scan/delete", failed[:3])
    sp.run([v.TOOLS / "ntfsfix", "--no-action", image], check=True)


def main():
    if os.geteuid() == 0:
        raise RuntimeError("run as a normal user")
    default = Path(__file__).resolve().parents[1] / "target/release/localnfs"
    engine = os.environ.get("LOCALNFS_TEST_ENGINE", str(default))
    base = Path(tempfile.mkdtemp(dir="/private/tmp", prefix="localnfs-copy-scan-"))
    print("scratch", base, flush=True)
    image = v.make_image(base, "scan", 192)
    src = base / "src"
    files = helpers["fixture"](src, SimpleNamespace(files=1752, dirs=876, links=0, attrs=True))
    for i in range(2):
        trial(engine, base, image, src, files, i)
    if any(os.path.ismount(path) for path in base.iterdir()):
        raise RuntimeError("mount remains, preserving scratch")
    shutil.rmtree(base)
    print("PASS two scans during copy, content, attributes, recursive deletion")


if __name__ == "__main__":
    main()
