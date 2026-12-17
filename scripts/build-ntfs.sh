#!/bin/bash
set -euo pipefail

# Keep the complete offline build recipe with the redistributable sources.
if (( $# )); then
    echo "usage: $0" >&2
    exit 1
fi
cd "$(dirname "$0")/../vendor/ntfs-3g"
exec /bin/bash source/build.sh "$PWD"
