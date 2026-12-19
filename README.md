# LocalNFS

**Read and write NTFS drives on macOS without a kernel extension, without FUSE, and without disabling SIP.**

[![CI](https://github.com/shaveKevin/localnfs/actions/workflows/ci.yml/badge.svg)](https://github.com/shaveKevin/localnfs/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/shaveKevin/localnfs)](https://github.com/shaveKevin/localnfs/releases)
[![License](https://img.shields.io/badge/license-GPL--2.0--or--later%20%7C%20MIT%2FApache--2.0-blue)](#license)
![Platform](https://img.shields.io/badge/platform-macOS%2013%2B%20%C2%B7%20Intel%20%2B%20Apple%20Silicon-lightgrey)

[中文说明](README.zh-CN.md)

LocalNFS serves a filesystem from an ordinary user-space process to the NFSv4.0 client that ships with macOS, over a private Unix socket on the same machine. Nothing is exposed on the network and nothing is installed in the kernel. The bundled NTFS backend uses [libntfs-3g](https://github.com/tuxera/ntfs-3g) and adds crash-recoverable namespace changes, process isolation and a sandbox on top.

The NFS server and the filesystem abstraction are independent, permissively licensed Rust crates, so the same engine can serve other filesystems, including C filesystems written against the high-level FUSE API.

## Contents

- [Highlights](#highlights)
- [Status](#status)
- [Performance](#performance)
- [Install](#install)
- [Quick start](#quick-start)
- [Durability](#durability)
- [Working with FUSE-T volumes](#working-with-fuse-t-volumes)
- [Recovery tools](#recovery-tools)
- [How it works](#how-it-works)
- [Limitations](#limitations)
- [Testing](#testing)
- [Contributing](#contributing)
- [License](#license)

## Highlights

- **No kernel extension, no FUSE, no SIP changes.** Mounts through `mount_nfs` with `proto=ticotsord` on a private 0700 socket. AUTH_SYS accepts only the mounting user and root.
- **Isolated and sandboxed.** Each NTFS volume is parsed in a separate worker process that drops root to `nobody` and enters a Darwin sandbox before it reads the boot sector.
- **Recovery tools for recorded namespace changes.** Multi-step namespace changes write a checksummed intent record first. A read-only report and an offline `--recover-copy` resolve interrupted operations on a copy of the volume.
- **Small files on USB.** In our hard drive test, LocalNFS created 500 files in 8.87 s and FUSE-T in 13.0 s. FUSE-T was faster at renaming and deleting files. See [Performance](#performance).
- **Honest durability.** `fsync` and NFS `COMMIT` mean what they mean on a local macOS volume, and `--durability full` flushes the drive cache before every acknowledgment.
- **FUSE-T interoperability.** Reads Darwin AppleDouble `._*` files written by FUSE-T and moves their metadata to native NTFS streams, including when `rm -rf` deletes a companion first.
- **Windows 8.1+ volumes.** Preserves the `$Volume` flag that disables 8.3 short names. Refuses to write to hibernated, dirty or BitLocker volumes.

## Status

LocalNFS 1.0.0 ships as a **Universal 2** download for Intel and Apple Silicon Macs. The executable and its NTFS library each contain both architectures. Private image mounts were tested on macOS 27.2.1 with arm64 running natively and x86_64 running under Rosetta. See the [validation record](docs/VALIDATION.md) and [USB benchmarks](docs/PERFORMANCE.md).

Real power loss, a Windows `chkdsk` round trip and mounting a physical drive on Intel hardware remain untested. Keep a backup of any volume you mount read/write, and start with `--read-only`.

## Performance

Both setups used NTFS-3G. LocalNFS linked against `libntfs-3g`. The FUSE-T setup used `go-nfsv4` and `ntfs-3g` from an older app bundle. We alternated runs on the same Mac and report the median for each setup. See the [benchmark notes](docs/PERFORMANCE.md) (in Chinese).

![On a USB hard drive, LocalNFS took less time to create files, manage directories, stat and list entries. FUSE-T took less time to rename and delete files.](docs/ntfs-usb.svg)

External WD Elements 1 TB hard disk on a USB 2.0 link, empty NTFS partition:

| Workload | LocalNFS | FUSE-T |
| --- | ---: | ---: |
| Create 500 small files | **8.87 s** | 13.0 s |
| Rename 100 files | 0.55 s | **0.47 s** |
| Delete 100 files | 0.32 s | **0.13 s** |
| `mkdir` 50 directories, then `rmdir` | **0.75 s** | 1.42 s |
| `stat` 400 entries, three times | **10 ms** | 29 ms |
| List a 400-entry directory | **60 ms** | 163 ms |
| 1 GiB sequential write with `fsync` | 22.4 MiB/s | 22.8 MiB/s |
| Read back after remount | 22.8 MiB/s | 22.6 MiB/s |

The USB 2.0 link limited sequential throughput for both setups. In this test, LocalNFS waited for a disk sync on each rename or delete. The FUSE-T build we tested skipped that wait.

NTFS image on the internal SSD:

| Workload | LocalNFS | FUSE-T |
| --- | ---: | ---: |
| 1 GiB sequential write with `fsync` | **2276 MiB/s** | 994 MiB/s |
| Read back after remount, with SHA-256 | **2182 MiB/s** | 1664 MiB/s |
| Create 500 small files | **1.85 s** | 6.67 s |

## Install

Requires macOS 13 or later on Intel (x86_64) or Apple Silicon (arm64).

### Prebuilt binary

Download `localnfs-1.0.0-macos-universal2.tar.gz` from [Releases](https://github.com/shaveKevin/localnfs/releases), verify it against `SHA256SUMS`, and unpack it. Keep the `lib/` directory next to the `localnfs` executable.

```sh
shasum -a 256 -c SHA256SUMS --ignore-missing
tar -xzf localnfs-1.0.0-macos-universal2.tar.gz
cd localnfs-1.0.0-macos-universal2
xattr -dr com.apple.quarantine .   # the binary is ad-hoc signed, not notarized
./localnfs --version
```

### From source

For a native build, install Xcode Command Line Tools and stable Rust. The first step builds libntfs-3g from the source archive in `vendor/` and checks it on a temporary image.

```sh
git clone https://github.com/shaveKevin/localnfs.git
cd localnfs
./scripts/build-ntfs.sh
cargo build --locked --release -p localnfs-cli
target/release/localnfs --help
```

The executable loads `target/release/lib/libntfs-3g.91.dylib` through its `@executable_path/lib` rpath.

To build a single package for both architectures, run these commands from the source directory. The script also builds the NTFS library and tools.

```sh
rustup target add aarch64-apple-darwin x86_64-apple-darwin
./scripts/build-universal.sh
target/universal2/release/localnfs --version
```

## Quick start

### Try it without a disk

A temporary in-memory volume. The process stays in the foreground; Ctrl+C unmounts it and the data is gone.

```sh
localnfs --mem --mount "$(mktemp -d)/mount"
```

### Mount an NTFS disk image

The image must start with the NTFS boot sector (a partition image, not a whole-disk image with a partition table). Start read-only.

```sh
localnfs --image ~/Images/volume.raw --mount "$(mktemp -d)/ntfs" --read-only
```

### Mount an external NTFS partition

Only unmounted external partitions are accepted. macOS mounts NTFS read-only by itself, so release that mount first. Replace `disk4s2` with your partition.

```sh
diskutil list external                 # find the NTFS partition
diskutil info /dev/disk4s2             # check type, size and that it is external
diskutil unmount /dev/disk4s2          # release macOS's read-only mount
sudo localnfs --device /dev/disk4s2 --mount /Volumes/MyDisk \
  --uid "$(id -u)" --gid "$(id -g)"
```

Root is needed only to open the device. The NTFS parser runs as `nobody` in a sandbox, and files appear owned by the user given in `--uid`/`--gid`.

To stop, close files on the volume and press Ctrl+C (or send SIGTERM). LocalNFS unmounts, drains requests, syncs and closes the volume, then logs `volume closed`. Wait for that line before unplugging, then run `diskutil eject /dev/disk4` or `diskutil mount /dev/disk4s2` to hand the disk back to macOS.

Writing marks the NTFS volume dirty before the first change and clears the mark only after a clean close. LocalNFS refuses to mount read/write when the volume is:

| Code | Meaning | What to do |
| --- | --- | --- |
| `HIBERNATED` | Windows hibernation or Fast Startup data is present | Boot Windows and shut down fully |
| `DIRTY` | The volume or its journal was not closed cleanly | Back up read-only, then check it on Windows |
| `LOCKED` | BitLocker is enabled | Unlock and decrypt on Windows |
| `UNSUPPORTED` | Unknown `$Volume` flags or NTFS version | Mount read-only |
| `BUSY` | The mount is still in use at shutdown | Close the files and stop again; the volume stays served meanwhile |

`--remove-hiberfile` discards a hibernated Windows session. It is irreversible and never bypasses the dirty or journal checks.

### Options

Run `localnfs --help` for the full list. The most common ones:

| Option | Purpose |
| --- | --- |
| `--device PATH` / `--image PATH` / `--mem` | Source: external partition, partition image, or memory |
| `--mount PATH` | Mount point. Devices mount under `/Volumes` |
| `--read-only` | Refuse writes in both the export and the NTFS layer |
| `--uid UID --gid GID` | Owner of the mounted files |
| `--durability ordered\|full` | Sync strength, see [Durability](#durability) |
| `--no-appledouble` | Hide and block raw `._*` files. Keep named attributes and [verified ditto ZIP staging](crates/localnfs-vfs/README.md#zip-extraction) |
| `--nobrowse` | Keep the mount out of Finder's sidebar |
| `--json` | JSON events on stdout (`ready`, `error`, `stopped`) |
| `--rsize` / `--wsize` | NFS transfer size, 4 KiB to 1 MiB, default 512 KiB |

## Durability

`--durability ordered` (default) acknowledges `fsync`, `COMMIT` and namespace changes after the preceding writes have been handed to the device in order. A background flush empties the drive cache within 0.5 seconds, and unmount always flushes it. This matches `fsync(2)` on a local macOS volume: a sudden power loss can lose changes acknowledged in the last half second.

The steps of a multi-step rename, replacement or delete are ordered with a drive cache barrier on block devices. Ordered mode skips the intent record in two common cases.

- A closed, single-name regular file or an empty directory can be deleted directly.
- A single-name regular file can be renamed to a free name by linking the new name before removing the old one.

A single direct deletion waits for an ordered sync. The backend can share a full flush across up to sixteen eligible, already queued file deletions in one directory. Sequential NFS requests still sync individually. Neither mode makes an in-progress NTFS index update atomic. Partial writes can leave unrelated files unreachable by path. The driver refuses writable mounts when it detects a dirty flag or invalid metadata. See the [Build 20 fault tests](docs/PERFORMANCE-DELETE-BUILD20.md).

Build 23 is experimental. Ordered device mounts require a private host log and a fresh 16 MiB NTFS named stream on the root directory (`LocalNFS.Delete.v23`). Existing streams are never reused. Direct deletions wait for both logs to flush and pass readback. The worker combines changes to the same sectors until the next checkpoint. Clean shutdown removes the stream after verifying the allocation. Both logs may contain file names and resident data.

If the engine reports `DELETE_RECOVERY`, preserve the logs and use a managed read-only mount to copy files elsewhere. With no pending host log, the engine can use a validated stream on a dirty volume even under a different account. It overlays changes in memory only. To export an offline partition image into a new file in a private directory, use `localnfs --image damaged.img --recover-portable recovered.img`. Checksums detect corruption but cannot authenticate a disk. A damaged root or journal can prevent recovery. Native NTFS readers cannot replay these records. Direct access to the original volume still failed in simulated power loss tests. See the [Build 23 test report](docs/PERFORMANCE-DELETE-BUILD23.md).

For an offline partition image and a trusted, matching private journal, run
`localnfs --image damaged.img --recover-deletes host.wal recovered.img` as
the original unprivileged user. Use a private output directory and a new
filename. The tool writes only to a separate copy and verifies the directory
tree without the log before publishing. The copy stays dirty and is intended
for read-only rescue. This does not repair the device or recover lost logs.

`--durability full` flushes the drive cache (`F_FULLFSYNC` or `DKIOCSYNCHRONIZE`) before every acknowledgment and runs the full recovery protocol for every namespace change. It is much slower on small files.

## Working with FUSE-T volumes

FUSE-T stores extended attributes, Finder info and resource forks in Darwin AppleDouble `._name` files. LocalNFS reads them as named attributes, keeps them paired on rename, and moves them into native NTFS streams on the first attribute change. Deleting a `._name` file whose owner still exists moves its metadata to the owner first, so `rm -rf` works on trees written by FUSE-T without losing metadata.

To convert one file explicitly on an unmounted image, in either direction:

```sh
localnfs --image volume.raw --import-appledouble "Documents/report.txt"
localnfs --image volume.raw --export-appledouble "Documents/report.txt"
```

Both commands modify the image; use a backed-up copy. Details: [crates/localnfs-vfs/README.md](crates/localnfs-vfs/README.md).

## Recovery tools

```sh
# Read-only: list interrupted multi-step operations as JSON. Starts no server.
localnfs --image volume-copy.raw --recovery-report

# Resolve verified intents into a NEW image; the input is never modified.
localnfs --image volume-copy.raw --recover-copy recovered.raw
```

An empty report does not prove the volume is healthy. Neither command replays the journal, clears the dirty flag or repairs the volume; use Windows `chkdsk` for that. See [crates/localnfs-ntfs/README.md](crates/localnfs-ntfs/README.md).

## How it works

```
 Finder / apps
      │  POSIX calls
 macOS kernel NFSv4.0 client ── mount_nfs, proto=ticotsord
      │  private Unix socket (0700)
 localnfs supervisor ── opens the source, owns the mount and shutdown
      │  inherited descriptors only
 NTFS worker (nobody, sandboxed)
      ├─ localnfs-server   ONC RPC, XDR, NFSv4.0 COMPOUND, state, locks
      ├─ localnfs-vfs      Vfs trait, export policy, AppleDouble, caches
      └─ localnfs-ntfs     one thread per volume, C bridge to libntfs-3g
```

| Crate | Role | License |
| --- | --- | --- |
| [localnfs-vfs](crates/localnfs-vfs) | Async `Vfs` trait, `ExportFs` (read-only policy, caches, named-attribute directories, AppleDouble), `MemFs` reference backend | MIT OR Apache-2.0 |
| [localnfs-server](crates/localnfs-server) | NFSv4.0 server: RPC, XDR, COMPOUND, leases, share reservations, byte-range locks, replay cache, request pipeline | MIT OR Apache-2.0 |
| [localnfs-fuse](crates/localnfs-fuse) | Source-compatible subset of the FUSE 2.9 and 3.x high-level C API, as a static library | MIT OR Apache-2.0 |
| [localnfs-ntfs](crates/localnfs-ntfs) | NTFS backend: libntfs-3g bridge, intent records, recovery, sync levels | GPL-2.0-or-later |
| [localnfs-cli](crates/localnfs-cli) | The `localnfs` command: supervisor, sandboxed worker, mount lifecycle, JSON events | GPL-2.0-or-later |

A new backend implements `Vfs` and needs only `localnfs-vfs` and `localnfs-server`. C filesystems can be rebuilt against the headers in `crates/localnfs-fuse/include` and linked with `liblocalnfs_fuse.a`; see [crates/localnfs-fuse/README.md](crates/localnfs-fuse/README.md).

## Limitations

- Requires a 64-bit Intel or Apple Silicon Mac running macOS 13 or later.
- macOS sees the volume as an NFS mount: Spotlight does not index it, Time Machine does not back it up, and a few applications refuse network volumes.
- One process serves one volume. Only external partitions and partition images are accepted, never internal volumes or whole disks.
- Not supported: reparse points other than strictly validated relative Windows symlinks (exported read-only), EFS decryption, full Windows ACL mapping, NFS delegations, and binary compatibility with libfuse.
- The dirty flag is not a transaction. A multi-step replacement interrupted by power loss can leave a recovery link that the recovery tools report.

## Testing

```sh
cargo test --workspace --locked            # unit and integration tests, no mounts
./scripts/check-engine.sh                  # fmt, clippy, tests and real mounts of private images
./scripts/check-engine.sh --virtual        # also attach a generated image as a block device
```

All test entry points run as an ordinary user and only touch images they create. Further suites: `--stress`, `--safety` (Miri, ASan, UBSan, see [docs/SAFETY-TESTS.md](docs/SAFETY-TESTS.md)) and `--soak` ([docs/SOAK.md](docs/SOAK.md)). [scripts/compare-device.py](scripts/compare-device.py) reproduces the hard-disk benchmark against FUSE-T on an empty test partition. More documents are listed in [docs/](docs/README.md).

## Contributing

Bug reports, test results from other Macs and pull requests are welcome. Please read [CONTRIBUTING.md](CONTRIBUTING.md) first. Report security issues privately as described in [SECURITY.md](SECURITY.md). This project follows the [Code of Conduct](CODE_OF_CONDUCT.md).

## License

LocalNFS is dual-licensed by component:

- `localnfs-vfs`, `localnfs-server` and `localnfs-fuse` are licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
- `localnfs-ntfs`, `localnfs-cli` and therefore the `localnfs` executable link libntfs-3g and are licensed under the [GNU GPL, version 2 or later](LICENSE-GPL-2.0).

NTFS-3G is redistributed in source form in [vendor/ntfs-3g/source](vendor/ntfs-3g/source) with its authors' notices and a small patch. See [NOTICE.md](NOTICE.md) for details and for what to include when you redistribute binaries.

## Acknowledgements

- [NTFS-3G](https://github.com/tuxera/ntfs-3g) by Tuxera and its contributors, the NTFS implementation underneath.
- [FUSE-T](https://www.fuse-t.org/), which showed that the macOS NFS client can host user-space filesystems, and serves as the comparison baseline.

NTFS, Windows and BitLocker are trademarks of Microsoft. macOS, Finder, Spotlight and Time Machine are trademarks of Apple. LocalNFS is not affiliated with either company.
