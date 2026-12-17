# LocalNFS licensing notice

Copyright (c) 2026 LocalNFS contributors.

## Components and licenses

| Component | License |
| --- | --- |
| `crates/localnfs-vfs`, `crates/localnfs-server`, `crates/localnfs-fuse` | MIT OR Apache-2.0, at your option. See [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE). |
| `crates/localnfs-ntfs` (including its C bridge), `crates/localnfs-cli` and the `localnfs` executable | GNU General Public License, version 2 or, at your option, any later version. See [LICENSE-GPL-2.0](LICENSE-GPL-2.0). |
| Verification, benchmark and native build scripts in `scripts/` and `vendor/` | GPL-2.0-or-later |
| NTFS-3G 2026.9.28 in `vendor/ntfs-3g/source` | Its original licenses: GPL-2.0-or-later for libntfs-3g and the ntfsprogs tools (`COPYING`). `COPYING.LIB` (LGPL-2.0) covers fuse-lite, which is in the archive but is not built or shipped. |

The `localnfs` executable links libntfs-3g, so the executable as a whole is distributed under the GPL. The three permissively licensed crates do not depend on any GPL code and can be used on their own.

The NTFS engine comes **WITHOUT ANY WARRANTY**, without even the implied warranty of merchantability or fitness for a particular purpose. See the GPL for details.

## NTFS-3G

NTFS-3G 2026.9.28 is redistributed unmodified as the upstream source archive `vendor/ntfs-3g/source/ntfs-3g-2026.9.28.tar.gz`, together with its `AUTHORS`, `CREDITS`, `COPYING` and `COPYING.LIB` files. Copyright belongs to its respective authors.

LocalNFS modifies mapping-pair decoding in `libntfs-3g/runlist.c`. The modification is supplied as [vendor/ntfs-3g/source/darwin-runlist.patch](vendor/ntfs-3g/source/darwin-runlist.patch) under the same GPL terms, and [vendor/ntfs-3g/source/build.sh](vendor/ntfs-3g/source/build.sh) applies it while building. The build recipe and configuration are in the same directory.

## Redistributing binaries

When you distribute the `localnfs` executable or `libntfs-3g.91.dylib`, you must also provide, or offer in writing, the complete corresponding source code under the GPL. The tagged source of this repository is that source: it contains the Rust crates, the C bridge, the NTFS-3G archive, the patch and the build scripts. Keep this file, the license files and the NTFS-3G notices with the binaries.

Rust dependencies retain their own licenses, listed in `Cargo.lock` and in each dependency's package metadata.

## Trademarks

NTFS, Windows and BitLocker are trademarks of Microsoft Corporation. macOS and Finder are trademarks of Apple Inc. FUSE-T is referenced only for comparison. LocalNFS is not affiliated with or endorsed by any of them.
