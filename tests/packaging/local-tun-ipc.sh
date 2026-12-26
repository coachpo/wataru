#!/usr/bin/env bash
# 在临时签名应用中测试匿名 XPC，不安装、启动特权服务或修改系统网络。
set -euo pipefail
[ "$#" -eq 0 ] && [ "$(id -u)" != 0 ] || exit 2
cd "$(dirname "$0")/../.."
arch=$(python3 -IB packaging/macos/verify.py --native-arch)
work=$(mktemp -d /private/tmp/wataru-tun-ipc.XXXXXXXX)
detach="$PWD/tests/packaging/detach-metal.py"
trap 'python3 -IB "$detach" "$work/user"; rm -rx -- "$work"' EXIT
mkdir "$work/user" "$work/state" "$work/tmp"
cp -R apps/macos/Sources/{LocalTunService,LocalTunIPC} "$work/"
cp apps/macos/Sources/Wataru/LocalTun/{ServiceClient,ServiceInstallation}.swift tests/packaging/TunPeer.swift "$work/"
cd "$work"
env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin LANG=en_US.UTF-8 HOME="$work/user" \
  CFFIXED_USER_HOME="$work/user" TMPDIR="$work/tmp" XDG_STATE_HOME="$work/xdg" \
  TUNNEL_STATE_DIR="$work/state" TUNNEL_ENV="$work/unused" CLANG_MODULE_CACHE_PATH="$work/modules" \
  NATIVE_ARCH="$arch" bash -eu <<'CHECK'
ulimit -c 0
bundle="Wataru's Loopback.app"
dir="$bundle/Contents"
identifier=local.wataru.loopback
mkdir -p "$dir/MacOS" "$dir/Helpers"
set -- -swift-version 6 -target "$NATIVE_ARCH-apple-macosx14.0" -parse-as-library -package-name wataru -warnings-as-errors
swiftc "$@" -module-name LocalTunIPC -emit-library -static -emit-module \
  -o libLocalTunIPC.a LocalTunIPC/*.swift
set -- "$@" -I . -L . -lLocalTunIPC
swiftc "$@" -o "$dir/Helpers/LocalTunService" LocalTunService/*.swift
swiftc "$@" -o "$dir/MacOS/TunPeer" TunPeer.swift ServiceClient.swift ServiceInstallation.swift \
  LocalTunService/{TunListener,LeaseRegistry}.swift LocalTunService/Network*.swift
plutil -create xml1 "$dir/Info.plist"
plutil -insert CFBundleExecutable -string TunPeer "$dir/Info.plist"
plutil -insert CFBundleIdentifier -string "$identifier" "$dir/Info.plist"
plutil -insert CFBundlePackageType -string APPL "$dir/Info.plist"
codesign --force --options runtime --sign - --timestamp=none --identifier "$identifier.localtun" "$dir/Helpers/LocalTunService"
codesign --force --options runtime --sign - --timestamp=none "$bundle"
codesign --verify --deep --strict "$bundle"
"$dir/MacOS/TunPeer"
CHECK
