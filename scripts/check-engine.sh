#!/bin/bash
# LocalNFS only. All data comes from newly created images or the RAM fixture.
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
stress=0
virtual=0
safety=0
soak=0
for flag in "$@"; do
    case "$flag" in
        --stress) stress=1 ;;
        --virtual) virtual=1 ;;
        --safety) safety=1 ;;
        --soak) soak=1 ;;
        -h|--help)
            echo "Usage: $0 [--stress] [--virtual] [--safety] [--soak]"
            echo "Default: Rust, C and macOS kernel tests on disposable images."
            echo "--stress: million-entry tests and two 4097 MiB transfers."
            echo "--virtual: also attach and detach a newly generated disk image."
            echo "--safety: seeded cases, C and Rust sanitizer builds and Miri (nightly required)."
            echo "--soak: regular image concurrency and exhaustion tests, six 30-second cycles."
            exit 0 ;;
        *) echo "Unknown option: $flag" >&2; exit 2 ;;
    esac
done
if [[ $(uname -s) != Darwin || ! $(uname -m) =~ ^(arm64|x86_64)$ || $EUID == 0 ]]; then
    echo "Run as a regular user on Apple Silicon or Intel macOS." >&2
    exit 1
fi
if [[ ! -x vendor/ntfs-3g/bin/mkntfs || ! -f vendor/ntfs-3g/lib/libntfs-3g.91.dylib ]]; then
    echo "Build the vendored library first with ./scripts/build-ntfs.sh" >&2
    exit 1
fi
# The integration scripts use this exact binary and library directory.
export CARGO_TARGET_DIR="$PWD/target"
cargo fmt --all -- --check
check_workspace() {
    cargo clippy --workspace --all-targets --locked "$@" -- -D warnings
    cargo test --workspace --locked "$@"
}
check_workspace
check_workspace --release
cargo clippy --locked -p localnfs-fuse --no-default-features --all-targets -- -D warnings
cargo test --locked -p localnfs-fuse --no-default-features
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --locked --no-deps
cargo build --locked --release -p localnfs-cli
/usr/bin/python3 -B scripts/verify-macos.py
# Finder-style streaming removal also needs to pass with AppleDouble visible.
if (( stress )); then
    /usr/bin/python3 -B scripts/verify-recursive-delete.py --full --limits
else
    /usr/bin/python3 -B scripts/verify-recursive-delete.py
fi
# Exercise live filehandles after a copy, before any remount. More than
# 8192 identities even if the host adds no metadata of its own.
/usr/bin/python3 -B scripts/compare-copy-delete.py --after "$PWD/target/release/localnfs" \
    --attrs --full --slim --links 12
/usr/bin/python3 -B scripts/verify-fuse.py
/usr/bin/python3 -B scripts/verify-legacy.py
/usr/bin/python3 -B scripts/verify-isolation.py
if (( safety )); then
    ./scripts/safety/run.sh
    ./scripts/safety/run.sh miri
    ./scripts/safety/run.sh rust-asan
    ./scripts/safety/vendor-sanitizers.py
fi
if (( soak )); then
    /usr/bin/python3 -B scripts/verify-soak.py --profile release
fi
if (( virtual )); then
    /usr/bin/python3 -B scripts/verify-device.py
    # Report the protected view separately from the standalone raw release gate.
    /usr/bin/python3 -B scripts/verify-delete-power.py --recovery-only
    /usr/bin/python3 -B scripts/verify-delete-log.py
    /usr/bin/python3 -B scripts/verify-delete-recovery.py
fi
if (( stress )); then
    # Keep the top-level continuation alive while more than 4096 child
    # listings are consumed and the corresponding directories removed.
    /usr/bin/python3 -B scripts/compare-copy-delete.py --after "$PWD/target/release/localnfs" \
        --files 20177 --dirs 4240 --links 448 --attrs --slim
    LOCALNFS_DIRECTORY_COUNT=1000000 cargo test --locked --release -p localnfs-ntfs --lib \
        -- --ignored --nocapture --test-threads=1
    LOCALNFS_KERNEL_COUNT=1000000 ./scripts/verify-large-directory.sh
    /usr/bin/python3 -B scripts/profile-macos.py --entries 100
    for block in 524288 1048576; do
        /usr/bin/python3 -B scripts/benchmark-macos.py --mib 4097 --passes 1 --block "$block"
    done
fi
echo "LocalNFS checks passed."
