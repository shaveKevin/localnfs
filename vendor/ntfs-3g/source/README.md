# Corresponding source for NTFS-3G 2026.9.28 on Intel and Apple Silicon

This directory is self-contained. On either type of Mac with Xcode or the Command
Line Tools and a macOS 13 or newer SDK, run the following from this directory.

```sh
/bin/bash build.sh ./ntfs-3g-universal2
```

The build verifies the archive, compiles the library and five image utilities
as Universal 2 binaries using the supplied Darwin configuration, and checks
each runnable architecture on its own disposable 64 MiB regular file. It writes `bin/`, `include/` and `lib/` under the output
directory. Keep `bin/` and `lib/` together when moving the tools. The build
requires no network access, system installation, device or system mount.

The unmodified [Tuxera tag archive](https://github.com/tuxera/ntfs-3g/archive/refs/tags/2026.9.28.tar.gz)
has SHA-256 `8a75293f07bf40df5701d296de32a4cb0e46d6ae135abb4f41b438df9868a390`.
The local build inputs are `build.sh`, `config.h`, `darwin-runlist.patch` and
`localnfs-delete.patch`.
The build applies both patches after archive verification with zero fuzz.
On 2026-12-17 LocalNFS changed `libntfs-3g/runlist.c` to bound the encoded
lengths before reading, decode signed deltas without signed left shift and
reject cluster number overflow. Keep this patch with the corresponding
source. The archive and the public headers remain unchanged.

On 2026-12-18 LocalNFS added a private journaled unlink entry point in
`libntfs-3g/dir.c`. It updates the parent’s standard-information timestamps
without dirtying its ancestor index solely to copy those timestamps. Duplicate
index timestamps may lag. Ordinary ntfs_delete and read paths are unchanged.

The upstream README licenses libntfs-3g and the ntfsprogs utilities under
GPL-2.0-or-later. See `COPYING`, `AUTHORS`, `CREDITS` and the notices in
the archive. `COPYING.LIB` covers fuse-lite, present only in the source
archive. The build omits both fuse-lite and the FUSE driver. The software
comes without warranty. Preserve this directory when distributing these
binaries. Any downstream changes or linked application code may require
additional corresponding source.
