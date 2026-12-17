#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Run on each macOS host. Never infer runtime compatibility from minos.
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ $# -ne 0 || $EUID == 0 || $(uname -s) != Darwin || $(uname -m) != arm64 ]]; then
    echo "Run without arguments as an ordinary user on Apple Silicon macOS." >&2
    exit 2
fi
export PATH="$HOME/.cargo/bin:$PATH" CARGO_NET_OFFLINE=true
export CARGO_TARGET_DIR="$PWD/target" MACOSX_DEPLOYMENT_TARGET=13.0
unset RUST_LOG
/usr/bin/sw_vers
/usr/bin/uname -m
/usr/bin/xcrun --show-sdk-version
rustc -Vv
cargo build --locked --release -p localnfs-cli
cmp vendor/ntfs-3g/lib/libntfs-3g.91.dylib target/release/lib/libntfs-3g.91.dylib
for binary in target/release/{localnfs,lib/libntfs-3g.91.dylib} vendor/ntfs-3g/bin/{mkntfs,ntfscat,ntfscp,ntfsfix,ntfsls}; do
    /usr/bin/lipo -verify_arch arm64 "$binary"
    /usr/bin/codesign --verify --strict "$binary"
    /usr/bin/otool -arch arm64 -l "$binary" | awk '$1=="minos" && $2=="13.0" {seen=1} END {exit !seen}'
    /usr/bin/otool -arch arm64 -L "$binary" | awk '
        /^\t/ && $1 !~ /^(\/usr\/lib\/|\/System\/Library\/|@rpath\/libntfs-3g\.91\.dylib$|@loader_path\/([.][.]\/)?lib\/libntfs-3g\.91\.dylib$)/ {
            print "Unexpected dependency", $1
            bad=1
        }
        END {exit bad}
    '
    /usr/bin/shasum -a 256 "$binary"
done
/usr/bin/python3 -B scripts/verify-macos.py --case filesystem
/usr/bin/python3 -B scripts/verify-macos.py --case metadata
/usr/bin/python3 -B scripts/verify-macos.py --case recovery
/usr/bin/python3 -B scripts/verify-fuse.py
/usr/bin/python3 -B scripts/verify-legacy.py
/usr/bin/python3 -B scripts/verify-isolation.py
echo "PASS on macOS $(/usr/bin/sw_vers -productVersion) $(/usr/bin/uname -m)"
