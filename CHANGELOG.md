# Changelog

All notable changes to LocalNFS are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

For 1.x, the public API covers the `localnfs` command line, its JSON events, the on-disk NTFS format identifiers (`LocalNFS.xattr.*`, `LocalNFS.mode`, `LocalNFS.intent.*` and the `.localnfs-*` link names), and the public Rust APIs of the five crates.

## [Unreleased]

## [1.0.0] - 2026-12-17

### Universal 2 refresh (2026-12-19)

- Improve small-file copies, directory enumeration during mutation, and AppleDouble handling.
- Batch deletes, persist recovery records, and synchronize directory changes before reclaiming storage.
- **Known limitation** — Interrupted directory writes can leave files unreadable to ordinary NTFS readers before recovery. Keep backups and eject safely. See the [fault tests](docs/PERFORMANCE-DELETE-BUILD24.md).

First public release.

### Added

- Universal 2 for Intel and Apple Silicon Macs running macOS 13 or later. The updated 1.0.0 archive replaces the initial arm64-only download. The CLI, NTFS library and all five image tools build for both architectures.

- `localnfs` command: mounts an external NTFS partition, an NTFS partition image or a temporary memory volume through the macOS NFSv4.0 client over a private Unix socket. No kernel extension, FUSE or SIP change is required.
- NFSv4.0 server (`localnfs-server`): ONC RPC and XDR, COMPOUND, leases, share reservations, open state, byte-range locks, `READ`/`WRITE`/`COMMIT`, named attributes, a replay cache, and a per-connection three-stage request pipeline.
- Filesystem layer (`localnfs-vfs`): async `Vfs` trait, `ExportFs` with read-only policy, short-lived caches, named-attribute directories and synthetic handles, and a `MemFs` reference backend.
- NTFS backend (`localnfs-ntfs`) on libntfs-3g 2026.9.28, with one dedicated thread per volume, 100 ns timestamps and creation times, Windows symlinks exported read-only, and checks that refuse hibernated, dirty, BitLocker and unsupported volumes for writing.
- Crash-recoverable renames, replacements and deletes through checksummed intent records; `--recovery-report` and `--recover-copy` for offline inspection and resolution on a copy.
- Process isolation: a supervisor opens the source and owns the mount, and a worker parses NTFS as `nobody` inside a Darwin sandbox.
- `--durability ordered` (default) and `--durability full` sync levels, with a background drive cache flush within 0.5 s in ordered mode.
- Direct paths in ordered mode for deleting closed single-name files and empty directories, and for renaming single-name files to a free name: one ordered sync and no intent record.
- Darwin AppleDouble compatibility with volumes written by FUSE-T: `._*` metadata is read as named attributes, kept paired on rename, migrated to native streams on change, and migrated before a companion is deleted, so `rm -rf` works.
- `--import-appledouble` and `--export-appledouble` for explicit per-file conversion on images.
- Support for the `$Volume` flag `0x0080` (8.3 short names disabled), set by default on Windows 8.1 and later non-boot volumes; the flag is preserved when writing.
- `localnfs-fuse`: a source-compatible subset of the FUSE 2.9 and 3.x high-level C API as a static library, verified with versions 29, 31 and 312.
- `--version` flag.
- Test suites: unit and integration tests, crash-boundary tests, real mounts of private images, a virtual block device check, sanitizer and Miri runs, soak tests, and benchmark scripts against FUSE-T.

[Unreleased]: https://github.com/shaveKevin/localnfs/compare/v1.0.0...HEAD
[1.0.0]: https://github.com/shaveKevin/localnfs/releases/tag/v1.0.0
