#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Validate a staged build or an extracted release without mounting a volume.
set -euo pipefail
fail() { echo "verify-universal: $*" >&2; exit 1; }
[[ $# == 1 && $EUID != 0 && $(uname -s) == Darwin ]] || fail "usage: $0 <release-directory> (unprivileged macOS user)"
stage=$(cd "$1" && pwd -P)
cd "$(dirname "$0")/.."
unset DYLD_LIBRARY_PATH DYLD_FALLBACK_LIBRARY_PATH DYLD_INSERT_LIBRARIES
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
library=libntfs-3g.91.dylib
for file in "$stage/localnfs" "$stage/lib/$library"; do
    case $(lipo -archs "$file") in
        "arm64 x86_64"|"x86_64 arm64") ;;
        *) fail "$file: expected Universal 2" ;;
    esac
    codesign --verify --strict --all-architectures "$file"
    for slice in arm64 x86_64; do
        commands=$(otool -arch "$slice" -l "$file")
        minos=$(awk '$1=="minos" {print $2}' <<< "$commands")
        [[ $minos == 13.0 || $minos == 13.0.0 ]] || fail "$file ($slice): minimum OS $minos"
        paths=$(awk '$1=="path" {print $2}' <<< "$commands")
        if [[ $file == "$stage/localnfs" ]]; then
            [[ $paths == $'@executable_path/lib\n@executable_path/../../Frameworks' ]] || fail "$file ($slice): unexpected rpaths"
        else
            [[ -z $paths && $(otool -arch "$slice" -D "$file" | tail -1) == "@rpath/$library" ]] || fail "$file ($slice): invalid dylib"
        fi
        deps=$(otool -arch "$slice" -L "$file" | awk 'NR > 1 {print $1}')
        grep -Fxq "@rpath/$library" <<< "$deps" || fail "$file ($slice): missing NTFS dependency"
        while read -r dep; do
            case "$dep" in
                "@rpath/$library"|/usr/lib/*|/System/Library/Frameworks/*) ;;
                *) fail "$file ($slice): unexpected dependency $dep" ;;
            esac
        done <<< "$deps"
    done
done

# Exercise the bundled library and sandboxed worker, not just argument parsing.
work=$(mktemp -d /private/tmp/localnfs-universal.XXXXXXXX)
trap 'rm -rf "$work"' EXIT
mkfile -n 64m "$work/test.raw"
vendor/ntfs-3g/bin/mkntfs -QFq "$work/test.raw"
for slice in arm64 x86_64; do
    if [[ $slice != "$(uname -m)" ]] && ! arch "-$slice" /usr/bin/true 2>/dev/null; then
        echo "SKIP $slice runtime (unavailable on this Mac, both slices statically verified)"
        continue
    fi
    [[ $(arch "-$slice" "$stage/localnfs" --version) == "localnfs $version" ]] || fail "$slice: version mismatch"
    arch "-$slice" "$stage/localnfs" --image "$work/test.raw" --recovery-report --json |
        /usr/bin/python3 -c 'import json, sys
r = json.load(sys.stdin)
if r["event"] != "recovery-report" or r["readOnly"] is not True or r["intents"] != []:
    sys.exit("unexpected report: " + repr(r))'
    echo "PASS localnfs $version ($slice) version and read-only NTFS report"
done
