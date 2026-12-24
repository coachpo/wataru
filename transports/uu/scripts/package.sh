#!/usr/bin/env bash
# Build from a locked, prefetched source tree; no network or user login.
set -euo pipefail
cd "$(dirname "$0")/.."

target=${1:?usage: bash transports/uu/scripts/package.sh RUST_TARGET [TAG]}
case "$target" in
  x86_64-unknown-linux-gnu) arch=amd64 ;;
  aarch64-unknown-linux-gnu) arch=arm64 ;;
  *) echo "Unsupported release target: $target" >&2; exit 2 ;;
esac
if [[ $(uname -s) != Linux || $target != "$(uname -m)-unknown-linux-gnu" ||
      $target != "$(rustc -vV | sed -n 's/^host: //p')" ]]; then
  echo "Build uu-host with the native GNU Linux toolchain for $target" >&2
  exit 2
fi
version=$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml)
tag=${2:-v$version}
if [[ "$tag" != "v$version" || ! "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "Expected a stable tag matching Cargo.toml: v$version" >&2
  exit 2
fi
profile="$PWD/crates/uu-identity/src/netease.json"
build="${CARGO_TARGET_DIR:-target}/release-host"
out="dist/uu-host-$tag-linux-$arch.tar.gz"
UU_TRANSPORT_APPLICATION="$profile" cargo build --locked --offline --release \
  --target-dir "$build" --target "$target" -p uu-host
bin="$build/$target/release"
bash tests/network-only.sh "$target" "$bin"
python3 - "$bin/uu-host" "$profile" <<'PY'
from pathlib import Path
import sys
exe, profile = map(Path, sys.argv[1:])
data = exe.read_bytes()
if profile.read_bytes() not in data or profile.with_name("loopback.json").read_bytes() in data:
    raise SystemExit("Incorrect embedded application")
if Path("crates/uu-identity/assets/port-mapping.png").read_bytes() not in data:
    raise SystemExit("Missing device card image")
PY

mkdir -p dist
stage=$(mktemp -d)
trap 'rm -f -- "$stage/uu-host" "$stage/LICENSE" "$stage/README.md"; rmdir -- "$stage"' EXIT
install -m 755 "$bin/uu-host" "$stage/uu-host"
install -m 644 LICENSE "$stage/LICENSE"
install -m 644 docs/install.md "$stage/README.md"
tar -C "$stage" -czf "$out" uu-host README.md LICENSE
tar -tzf "$out"
