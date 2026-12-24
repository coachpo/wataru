#!/usr/bin/env bash
# Build uu-client on a Mac from a locked, prefetched source tree; no network or
# user login. Fetch first: cargo fetch --locked --target aarch64-apple-darwin
set -euo pipefail

usage="usage: bash scripts/package-macos.sh [--loopback] OUTPUT [arm64|x86_64]..."
kind=service
if [ "${1:-}" = --loopback ]; then kind=loopback; shift; fi
output=${1:?$usage}
shift
if [ $# -eq 0 ]; then set -- "$(uname -m)"; fi

identity="$PWD/crates/uu-identity/src"
version=$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml)
build="${CARGO_TARGET_DIR:-$PWD/target}/release-client-$kind"
cargo_home=${CARGO_HOME:-$HOME/.cargo}
export MACOSX_DEPLOYMENT_TARGET=14.0
# Apple's strip is used below; Rust's own needs an extra toolchain component.
export CARGO_PROFILE_RELEASE_STRIP=none
export UU_TRANSPORT_APPLICATION="$identity/netease.json"
other="$identity/loopback.json"
if [ "$kind" = loopback ]; then
  other=$UU_TRANSPORT_APPLICATION
  export UU_TRANSPORT_APPLICATION="$identity/loopback.json"
fi
# Panic messages and C assertions otherwise name the builder's directories. With
# the rust-src component, that includes the local copy of the standard library.
separator=$'\x1f'
sysroot=$(rustc --print sysroot)
export CARGO_ENCODED_RUSTFLAGS="--remap-path-prefix=$PWD=uu-transport${separator}--remap-path-prefix=$cargo_home=cargo${separator}--remap-path-prefix=$sysroot/lib/rustlib/src/rust=rust"
export CFLAGS="-ffile-prefix-map=$cargo_home=cargo"

slices=()
for arch in "$@"; do
  case "$arch" in
    arm64) target=aarch64-apple-darwin ;;
    x86_64) target=x86_64-apple-darwin ;;
    *) echo "$usage" >&2; exit 2 ;;
  esac
  cargo build --locked --offline --release --target-dir "$build" --target "$target" -p uu-client
  binary="$build/$target/release/uu-client"
  minimum=$(otool -l "$binary" | awk '/LC_BUILD_VERSION/ {found = 1} found && $1 == "minos" {print $2; exit}')
  if [ "$minimum" != "$MACOSX_DEPLOYMENT_TARGET" ]; then
    echo "$arch requires macOS $minimum instead of $MACOSX_DEPLOYMENT_TARGET" >&2
    exit 1
  fi
  if otool -L "$binary" | tail -n +2 | grep -Ev '^[[:space:]]+(/usr/lib/|/System/Library/)'; then
    echo "$arch links a library that macOS does not provide" >&2
    exit 1
  fi
  slices+=("$binary")
done

mkdir -p "$(dirname "$output")"
lipo -create "${slices[@]}" -output "$output"
strip -S -x "$output"
codesign --force --sign - --timestamp=none "$output"
python3 - "$output" "$UU_TRANSPORT_APPLICATION" "$other" "$HOME" <<'PY'
from pathlib import Path
import sys
binary, wanted, other = (Path(p).read_bytes() for p in sys.argv[1:4])
if wanted not in binary or other in binary:
    raise SystemExit("Incorrect embedded application")
if sys.argv[4].encode() in binary:
    raise SystemExit("The binary names the builder's home directory")
PY
chmod 755 "$output"
echo "uu-client $version ($kind, $(lipo -archs "$output")): $output"
