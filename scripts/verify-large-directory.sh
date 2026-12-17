#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --locked --release -p localnfs-cli
export LOCALNFS_ENGINE="$PWD/target/release/localnfs"
cargo test --locked --release -p localnfs-ntfs --test large_directory -- --ignored --nocapture
