#!/bin/bash
# Work only on a temporary copy. No path, device, listener or mount arguments.
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_NET_OFFLINE=true RUSTUP_AUTO_INSTALL=0 CARGO_INCREMENTAL=0
export CARGO_PROFILE_TEST_DEBUG=1
unset CARGO_ENCODED_RUSTFLAGS RUSTFLAGS
nightly=nightly-2026-11-10
mode=${1:-default}
usage() { echo "Usage: $0 [pure|sanitizers|miri|rust-asan]"; }
if (( $# > 1 )); then usage >&2; exit 2; fi
case "$mode" in
    default|pure|sanitizers|miri|rust-asan) ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
esac
cd "$(dirname "$0")/../.."
if [[ "$mode" != pure && "$mode" != miri ]]; then
    host_arch=$(uname -m)
    if [[ $EUID == 0 || $(uname -s) != Darwin || ! $host_arch =~ ^(arm64|x86_64)$ ]]; then
        echo "Image tests require a regular user on Apple Silicon or Intel macOS." >&2
        exit 1
    fi
    target=${host_arch/arm64/aarch64}-apple-darwin
    for tool in mkntfs ntfscp ntfscat ntfsfix; do
        if [[ ! -x vendor/ntfs-3g/bin/$tool ]]; then
            echo "Prepare the vendored tools with ./scripts/build-ntfs.sh first." >&2
            exit 1
        fi
    done
fi

umask 077
work=$(mktemp -d /tmp/localnfs-safety-XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' INT TERM HUP
export TMPDIR="$work/tmp" CARGO_TARGET_DIR="$work/target"
mkdir "$TMPDIR" "$work/.cargo"
cp .cargo/config.toml "$work/.cargo/"
cp -R Cargo.toml Cargo.lock crates "$work/"
ln -s "$PWD/vendor" "$work/vendor"
cp scripts/safety/input.rs "$work/crates/localnfs-server/tests/safety_input.rs"
cp scripts/safety/bridge.rs "$work/crates/localnfs-ntfs/tests/safety_bridge.rs"
cd "$work"

if [[ "$mode" == miri ]]; then
    echo "Running the bounded pure Rust cases under Miri ($nightly)"
    cargo +"$nightly" miri test --locked --offline -p localnfs-server --test safety_input -- --test-threads=1
    exit 0
fi
if [[ "$mode" == pure || "$mode" == default ]]; then
    echo "Running the seeded pure Rust cases"
    cargo test --locked --offline -p localnfs-server --test safety_input -- --test-threads=1
    if [[ "$mode" == pure ]]; then exit 0; fi
fi

# The project's build.rs calls xcrun directly and does not read CFLAGS.
# Add flags only to the existing bridge compilation, in this process tree.
mkdir bin
cat > bin/xcrun <<'WRAPPER'
#!/bin/bash
if [[ "$*" == *" -c src/bridge.c "* ]]; then
    set -- "$@" -O1 -g -fno-omit-frame-pointer "-fsanitize=$BRIDGE_SANITIZERS" -fno-sanitize-recover=all
fi
exec /usr/bin/xcrun "$@"
WRAPPER
chmod +x bin/xcrun
export PATH="$work/bin:$PATH"
export ASAN_OPTIONS=halt_on_error=1 UBSAN_OPTIONS=halt_on_error=1:print_stacktrace=1
if [[ "$mode" == rust-asan ]]; then
    # Apple Clang and rustc use different ASan runtimes. Never load both.
    # Rust's runtime also provides the C undefined-behaviour handlers.
    echo "Running Rust ASan + C UBSan through the Rust FFI ($nightly)"
    export RUSTUP_TOOLCHAIN="$nightly"
    export BRIDGE_SANITIZERS=undefined RUSTFLAGS=-Zsanitizer=address
else
    echo "Running C ASan + UBSan through the Rust FFI"
    export BRIDGE_SANITIZERS=address,undefined
    # rustc passes -nodefaultlibs. Link Xcode's combined runtime explicitly.
    runtime=$(xcrun --sdk macosx clang -print-resource-dir)/lib/darwin
    export CARGO_ENCODED_RUSTFLAGS="-Clink-arg=$runtime/libclang_rt.asan_osx_dynamic.dylib"$'\x1f'"-Clink-arg=-Wl,-rpath,$runtime"
fi
args=(test --locked --offline --target "$target" -p localnfs-ntfs
    --test images --test streams --test stream_io --test batch --test native_boundary --test safety_bridge)
cargo "${args[@]}" --no-run
deps="$CARGO_TARGET_DIR/$target/debug"
# Fail if the build recipe changes and the C instrumentation stops applying.
nm -u "$(find "$deps/build" -name bridge.o -print)" > symbols
grep -q '__ubsan_handle_' symbols || { echo "Missing UBSan in bridge.o" >&2; exit 1; }
if [[ "$mode" == rust-asan ]]; then
    nm -u "$(find "$deps" -type f -name 'safety_bridge-*' -perm -100 -print | head -1)" > symbols
fi
grep -q '__asan_report_' symbols || { echo "Missing ASan instrumentation" >&2; exit 1; }
cargo "${args[@]}" -- --test-threads=1
