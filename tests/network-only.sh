#!/usr/bin/env bash
# 在已构建的源码副本根目录运行：bash tests/network-only.sh <rust-target> <binary-directory> [uu-host|uu-client]
set -euo pipefail

target=${1:?missing Rust target}
dir=${2:?missing binary directory}
program=${3:-uu-host}
case "$target" in
  aarch64-unknown-linux-gnu|x86_64-unknown-linux-gnu) ;;
  *) echo "Unsupported check target: $target" >&2; exit 2 ;;
esac
executable="$dir/$program"
packages=$(cargo tree --locked --offline --prefix none --target "$target" -p "$program" -e normal,build | awk '{print $1}' | sort -u)
for layer in dtls turn stun webrtc-data webrtc-ice webrtc-sctp webrtc-util; do
  grep -Fx "$layer" <<<"$packages"
done
if grep -E '^(webrtc|webrtc-(media|srtp)|rtp|rtcp|srtp|interceptor|ffmpeg.*|x11.*|gtk.*|sdl2.*|pipewire.*|libpulse.*|wayland-.*|zbus)$' <<<"$packages"; then
  echo 'Forbidden media, desktop or terminal dependency' >&2
  exit 1
fi

description=$(readelf -h "$executable" | grep Machine)
links=$(readelf -d "$executable" | grep NEEDED)
printf '%s\n%s\n' "$description" "$links"
case "$target" in
  aarch64-*) grep -Eiq 'aarch64|arm64' <<<"$description" ;;
  x86_64-*) grep -Eiq 'x86-64|x86_64' <<<"$description" ;;
  *) exit 2 ;;
esac
if grep -Eiq 'lib(X11|Xext|Xtst|Xfixes|wayland|gtk|SDL|pulse|pipewire|asound|avcodec|avformat|x264|opus|Qt|EGL|GLX)|/(AppKit|MetalKit|ScreenCaptureKit|VideoToolbox|AVFoundation|CoreAudio|SwiftUI)\.framework' <<<"$links"; then
  echo 'Unexpected GUI/media dependency' >&2
  exit 1
fi
echo "Checked $program for $target: $(wc -l <<<"$packages") distinct runtime and build dependencies (including root)"
