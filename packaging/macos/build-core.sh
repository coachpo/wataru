#!/usr/bin/env bash
# 在目标架构的 Mac 上构建随包内核。依赖须已按锁文件取得，不联网；签名由调用方完成。
set -euo pipefail
[ "$#" -eq 1 ] || { echo "用法：bash packaging/macos/build-core.sh <输出文件>" >&2; exit 2; }
output=$1
[[ "$output" == /* ]] || output="$PWD/$output"
cd "$(dirname "$0")/../.."
arch=$(python3 -IB packaging/macos/verify.py --native-arch)
case "$arch" in
  arm64) target=aarch64-apple-darwin ;;
  x86_64) target=x86_64-apple-darwin ;;
esac
build="${CARGO_TARGET_DIR:-$PWD/core/target}/macos"
cargo_home=${CARGO_HOME:-$HOME/.cargo}
export MACOSX_DEPLOYMENT_TARGET=14.0
# 精简安装的 Rust 工具链不含自己的 strip，改用系统的。
export CARGO_PROFILE_RELEASE_STRIP=none
# 崩溃信息和 C 断言会记录源文件路径，不把构建者的目录写进成品。
separator=$'\x1f'
sysroot=$(rustc --print sysroot)
export CARGO_ENCODED_RUSTFLAGS="--remap-path-prefix=$PWD=twinferry${separator}--remap-path-prefix=$cargo_home=cargo${separator}--remap-path-prefix=$sysroot/lib/rustlib/src/rust=rust"
export CFLAGS="-ffile-prefix-map=$cargo_home=cargo"

cargo build --locked --offline --release --target-dir "$build" --target "$target" \
  --manifest-path core/Cargo.toml -p twinferry-app
mkdir -p "$(dirname "$output")"
install -m 755 "$build/$target/release/twinferry-core" "$output"
strip -S -x "$output"
if grep -aFq "$HOME/" "$output"; then
  echo "内核中残留构建者的目录" >&2
  exit 1
fi
