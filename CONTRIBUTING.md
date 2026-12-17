# Contributing to LocalNFS

Thank you for helping. LocalNFS writes to other people's disks, so correctness and data safety come before features and speed. This guide explains how to build, test and submit changes.

## Ways to help

- **Test reports.** Results from other Macs, macOS versions and drives are valuable, especially a Windows `chkdsk` check after LocalNFS has written to a volume. Open an issue with the bug report form even when everything worked.
- **Bug reports.** Include the exact command, the `--json` events or log output, and `localnfs --recovery-report` output for the affected image when relevant.
- **Pull requests.** For anything larger than a small fix, open an issue first so the design can be discussed.

Never attach a disk image that contains personal data. Reproduce problems on a freshly formatted test image whenever possible.

## Development setup

Requirements: an Intel or Apple Silicon Mac with macOS 13 or later, Xcode Command Line Tools, Rust stable (`rustup`), Python 3.9 or later for the verification scripts.

```sh
./scripts/build-ntfs.sh                 # builds libntfs-3g from vendor/ and self-tests it
cargo build --locked --release -p localnfs-cli
```

`build-ntfs.sh` only formats a new temporary regular file. It writes `vendor/ntfs-3g/{bin,include,lib}`, which are build outputs and are not committed.

## Universal 2

```sh
rustup target add aarch64-apple-darwin x86_64-apple-darwin
./scripts/build-universal.sh
./scripts/verify-cross-arch.py         # Apple Silicon with Rosetta, disposable NFS mounts
```

The build checks both slices and runs a sandboxed read-only report on each architecture this Mac can execute. To check an unpacked distribution after building the NTFS tools, run `./scripts/verify-universal.sh <directory>`. The cross-architecture test requires both slices to run and checks a round trip on a single NTFS image.

## Tests

Run these before opening a pull request:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
./scripts/check-engine.sh               # includes real mounts of private images
```

- Changes to the NTFS backend, the C bridge or durability should also pass `./scripts/check-engine.sh --virtual`, which attaches a generated image as a block device.
- Changes to unsafe code or the C bridge should pass `./scripts/check-engine.sh --safety` (see [docs/SAFETY-TESTS.md](docs/SAFETY-TESTS.md)).
- Every test script runs as an ordinary user and only touches images it creates. Do not change that. Tests must never accept a device path, use `sudo`, or touch an existing volume.

Add a test that fails without your change. For a change to any multi-step namespace operation, extend the crash-boundary tests in `crates/localnfs-ntfs/src/crash.rs` so that every new step is interrupted at least once.

## Code guidelines

- Keep `cargo fmt` and `cargo clippy -D warnings` clean.
- No blocking calls on Tokio worker threads. Native NTFS calls run only on the volume's dedicated thread.
- Fail closed. When the state on disk cannot be verified, return an error and leave the evidence in place rather than guessing.
- Comments explain why, not what. Document safety arguments next to every `unsafe` block.
- Update the relevant README and [CHANGELOG.md](CHANGELOG.md) (under `Unreleased`) in the same pull request.
- The on-disk identifiers listed in the changelog are part of the 1.x compatibility promise. Changing them requires a major version.

## Commits and pull requests

- Keep each pull request focused on one change. Use a clear, imperative commit subject, for example `Preserve volume flag 0x0080 on write`.
- Describe what changed, why, and how you tested it, including which scripts you ran and on which macOS version.
- CI must pass.

## Licensing of contributions

LocalNFS is dual-licensed by component (see [NOTICE.md](NOTICE.md)). Unless you state otherwise, a contribution you submit is licensed under the license of the files it changes: MIT OR Apache-2.0 for `localnfs-vfs`, `localnfs-server` and `localnfs-fuse`, and GPL-2.0-or-later for `localnfs-ntfs`, `localnfs-cli`, `scripts/` and `vendor/`. Do not submit code you do not have the right to license this way.

## Releasing

Maintainers only:

1. Move the `Unreleased` changelog entries under a new version and update `version` in the root `Cargo.toml`.
2. Install both Rust targets as above and run the full test list, then use `./scripts/package-release.sh` from a clean checkout, which builds the release archive, the source archive and `SHA256SUMS` in `dist/`.
3. Tag `vX.Y.Z`, push the tag, and create a GitHub release with the files from `dist/` and the changelog section as notes.

## Security issues

Do not open public issues for vulnerabilities. Follow [SECURITY.md](SECURITY.md).
