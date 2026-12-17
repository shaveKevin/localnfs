#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Build the release files in dist/ from a clean checkout:
#   localnfs-<version>-macos-arm64.tar.gz   executable, libntfs-3g, licenses
#   localnfs-<version>-source.tar.gz        complete corresponding source
#   SHA256SUMS
set -euo pipefail
cd "$(dirname "$0")/.."
fail() { echo "package-release: $*" >&2; exit 1; }

[[ $(uname -s) == Darwin && $(uname -m) == arm64 ]] || fail "requires native arm64 macOS"
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "cannot read the workspace version"
# The source archive must be exactly the source of the binary.
git rev-parse --verify HEAD >/dev/null 2>&1 || fail "not a git checkout"
[[ -z $(git status --porcelain) ]] || fail "working tree is not clean"

[[ -f vendor/ntfs-3g/lib/libntfs-3g.91.dylib ]] || ./scripts/build-ntfs.sh
cargo build --locked --release -p localnfs-cli

name=localnfs-$version-macos-arm64
stage=dist/$name
rm -rf dist
mkdir -p "$stage/lib" "$stage/licenses/ntfs-3g"
install -m 755 target/release/localnfs "$stage/"
install -m 755 target/release/lib/libntfs-3g.91.dylib "$stage/lib/"
install -m 644 README.md README.zh-CN.md CHANGELOG.md NOTICE.md \
    LICENSE-MIT LICENSE-APACHE LICENSE-GPL-2.0 "$stage/"
install -m 644 vendor/ntfs-3g/source/{AUTHORS,CREDITS,COPYING,README.md} \
    "$stage/licenses/ntfs-3g/"

# Check what is actually shipped, from its own directory.
[[ $("$stage/localnfs" --version) == "localnfs $version" ]] || fail "version mismatch"
for file in "$stage/localnfs" "$stage/lib/libntfs-3g.91.dylib"; do
    [[ $(lipo -archs "$file") == arm64 ]] || fail "$file: wrong architecture"
    codesign --verify --strict "$file" || fail "$file: invalid signature"
    while read -r dep; do
        case "$dep" in
            @rpath/libntfs-3g.91.dylib | /usr/lib/* | /System/Library/Frameworks/*) ;;
            *) fail "$file: unexpected dependency $dep" ;;
        esac
    done < <(otool -L "$file" | awk 'NR > 1 {print $1}')
done

export COPYFILE_DISABLE=1  # no ._* AppleDouble entries in the archives
tar --no-mac-metadata -czf "dist/$name.tar.gz" -C dist "$name"
git archive --format=tar.gz --prefix="localnfs-$version/" \
    -o "dist/localnfs-$version-source.tar.gz" HEAD
(cd dist && shasum -a 256 "$name.tar.gz" "localnfs-$version-source.tar.gz" > SHA256SUMS)
rm -rf "$stage"
echo "Release files for $version (commit $(git rev-parse --short HEAD)):"
ls -l dist
