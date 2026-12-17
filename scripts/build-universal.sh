#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Build from either a checkout or the corresponding source archive.
set -euo pipefail
cd "$(dirname "$0")/.."
[[ $# == 0 && $(uname -s) == Darwin ]] || { echo "Run on macOS without arguments." >&2; exit 2; }
export MACOSX_DEPLOYMENT_TARGET=13.0 CARGO_TARGET_DIR="$PWD/target"
library=libntfs-3g.91.dylib
./scripts/build-ntfs.sh
cargo build --release --locked -p localnfs-cli \
    --target aarch64-apple-darwin --target x86_64-apple-darwin
out=target/universal2/release
mkdir -p "$out/lib"
# Stage on the same filesystem. Do not truncate a library used by a running mount.
stage=$(mktemp -d target/universal2/build.XXXXXXXX)
trap 'rm -rf "$stage"' EXIT
mkdir "$stage/lib"
lipo -create target/{aarch64,x86_64}-apple-darwin/release/localnfs -output "$stage/localnfs"
install -m 755 "vendor/ntfs-3g/lib/$library" "$stage/lib/"
./scripts/verify-universal.sh "$stage"
mv -f "$stage/lib/$library" "$out/lib/"
mv -f "$stage/localnfs" "$out/"
echo "Built $out/localnfs"
