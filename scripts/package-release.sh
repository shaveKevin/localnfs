#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Build Universal 2, complete corresponding source and SHA256SUMS in dist/.
set -euo pipefail
cd "$(dirname "$0")/.."
fail() { echo "package-release: $*" >&2; exit 1; }

[[ $# == 0 && $(uname -s) == Darwin ]] || fail "run on macOS without arguments"
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "cannot read the workspace version"
commit=$(git rev-parse --verify HEAD) || fail "not a git checkout"
[[ -z $(git status --porcelain) ]] || fail "working tree is not clean"

./scripts/build-universal.sh
name=localnfs-$version-macos-universal2
source=localnfs-$version-source.tar.gz
mkdir -p dist
work=$(mktemp -d dist/.package.XXXXXXXX)
trap 'rm -rf "$work"' EXIT
stage=$work/$name
mkdir -p "$stage/lib" "$stage/licenses/ntfs-3g"
install -m 755 target/universal2/release/localnfs "$stage/"
install -m 755 target/universal2/release/lib/libntfs-3g.91.dylib "$stage/lib/"
install -m 644 README.md README.zh-CN.md CHANGELOG.md NOTICE.md \
    LICENSE-MIT LICENSE-APACHE LICENSE-GPL-2.0 "$stage/"
install -m 644 vendor/ntfs-3g/source/{AUTHORS,CREDITS,COPYING,README.md} \
    "$stage/licenses/ntfs-3g/"

export COPYFILE_DISABLE=1  # no ._* AppleDouble entries in the archives
tar --no-mac-metadata -czf "$work/$name.tar.gz" -C "$work" "$name"
mkdir "$work/extracted"
tar -xzf "$work/$name.tar.gz" -C "$work/extracted"
./scripts/verify-universal.sh "$work/extracted/$name"
[[ $(git rev-parse HEAD) == "$commit" && -z $(git status --porcelain) ]] || fail "checkout changed during build"
git archive --format=tar.gz --prefix="localnfs-$version/" -o "$work/$source" "$commit"
(cd "$work" && shasum -a 256 "$name.tar.gz" "$source" > SHA256SUMS)
mv "$work/$name.tar.gz" "$work/$source" "$work/SHA256SUMS" dist/
echo "Release files for $version (commit $commit):"
cat dist/SHA256SUMS
