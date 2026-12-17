#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-or-later
# Offline build. The optional argument is the output directory.
set -euo pipefail
export PATH=/usr/bin:/bin:/usr/sbin:/sbin LC_ALL=C
unset CPATH C_INCLUDE_PATH LIBRARY_PATH SDKROOT MACOSX_DEPLOYMENT_TARGET
unset DYLD_LIBRARY_PATH DYLD_FALLBACK_LIBRARY_PATH DYLD_INSERT_LIBRARIES

fail() { echo "ntfs-3g: $*" >&2; exit 1; }
[[ $# -le 1 ]] || fail "usage: $0 [output-directory]"
[[ $(uname -s) == Darwin && $(uname -m) == arm64 ]] || fail "requires native arm64 macOS"
output=${1:-"$PWD/ntfs-3g-arm64"}
[[ $output == /* ]] || output=$PWD/$output
cd "$(dirname "$0")"
source_dir=$PWD
archive=ntfs-3g-2026.9.28.tar.gz
sha256=8a75293f07bf40df5701d296de32a4cb0e46d6ae135abb4f41b438df9868a390
printf '%s  %s\n' "$sha256" "$archive" | shasum -a 256 -c -

work=$(mktemp -d /tmp/ntfs-3g.XXXXXXXX)
trap 'rm -rf "$work"' EXIT
tar -xzf "$archive" -C "$work"
cd "$work/ntfs-3g-2026.9.28"
cp "$source_dir/config.h" .
/usr/bin/patch -F 0 -p1 < "$source_dir/darwin-runlist.patch"
mkdir -p out/{bin,lib}
cc=(xcrun --sdk macosx clang -target arm64-apple-macos13.0 -std=gnu11 -O2
    -fno-strict-aliasing -Werror=unguarded-availability -DHAVE_CONFIG_H -I. -Iinclude/ntfs-3g)

# libntfs-3g/Makefile.am selects unix_io on Darwin. Libtool version-info 91
# gives a .91 filename and Mach-O compatibility/current version 92.
library=libntfs-3g.91.dylib
sources=()
for file in libntfs-3g/*.c; do
    [[ $file == libntfs-3g/win32_io.c ]] || sources+=("$file")
done
"${cc[@]}" -dynamiclib -install_name "@rpath/$library" -compatibility_version 92 \
    -current_version 92 -framework CoreFoundation -o "out/lib/$library" "${sources[@]}"

for tool in mkntfs ntfscat ntfscp ntfsls ntfsfix; do
    sources=(ntfsprogs/utils.c "ntfsprogs/$tool.c")
    if [[ $tool == mkntfs ]]; then
        sources+=(ntfsprogs/{attrdef,boot,sd}.c)
    fi
    "${cc[@]}" -Wl,-rpath,@loader_path/../lib "${sources[@]}" "out/lib/$library" -o "out/bin/$tool"
done

# Check the actual Mach-O files before replacing any previous build.
[[ $(otool -D "out/lib/$library" | tail -1) == "@rpath/$library" ]] || fail "wrong dylib ID"
for file in out/lib/* out/bin/*; do
    [[ $(lipo -archs "$file") == arm64 ]] || fail "$file: wrong architecture"
    commands=$(otool -l "$file")
    minos=$(awk '$1 == "minos" {print $2}' <<< "$commands")
    [[ $minos == 13.0 || $minos == 13.0.0 ]] || fail "$file: minimum OS $minos"
    if [[ $file == out/bin/* ]]; then
        rpath=$(awk '$1 == "path" {print $2}' <<< "$commands")
        [[ $rpath == @loader_path/../lib ]] || fail "$file: wrong rpath"
    fi
    deps=$(otool -L "$file" | awk 'NR > 1 {print $1}')
    while read -r dep; do
        case "$dep" in
            "@rpath/$library"|/usr/lib/libSystem.B.dylib|/System/Library/Frameworks/CoreFoundation.framework/*) ;;
            *) fail "$file: unexpected dependency $dep" ;;
        esac
    done <<< "$deps"
    codesign --verify --strict "$file"
done

# No supplied path is ever passed to a formatter. Only use a new regular
# file in the private temporary directory. No system mount is involved.
export LC_ALL=en_US.UTF-8
image=$work/test.raw
mkfile -n 64m "$image"
[[ -f $image && ! -L $image ]] || fail "invalid temporary image"
out/bin/mkntfs --force --quick --quiet --label LocalNFS "$image"
out/bin/ntfscp "$image" "$source_dir/$archive" /测试.bin
out/bin/ntfsls "$image" | grep -Fx 测试.bin
out/bin/ntfscat "$image" /测试.bin > "$work/readback"
cmp "$source_dir/$archive" "$work/readback"
out/bin/ntfsfix --no-action "$image"

mkdir -p "$output"/{bin,lib,include/ntfs-3g}
install -C -m 755 "out/lib/$library" "$output/lib/"
ln -sfn "$library" "$output/lib/libntfs-3g.dylib"
install -C -m 755 out/bin/* "$output/bin/"
install -C -m 644 include/ntfs-3g/*.h "$output/include/ntfs-3g/"
echo "Verified ntfs-3g 2026.9.28 for arm64 macOS 13.0 in $output"
