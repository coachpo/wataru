#!/usr/bin/env bash
# 仅在调用方的独立工作目录与临时用户环境内编译。SwiftPM 测试宿主不能代替第三方进程。
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
arch=$(python3 -IB "$root/packaging/macos/verify.py" --native-arch)
sources=(Channel.swift BridgeTLS.swift BridgeProtocol.swift PacketSettings.swift)
for file in "${sources[@]}"; do cp "$root/apps/macos/Extensions/$file" .; done
cp "$root/tests/packaging/PacketPeer.swift" .
swiftc -swift-version 6 -target "$arch-apple-macosx14.0" -warnings-as-errors \
  -parse-as-library "${sources[@]}" PacketPeer.swift -o peer
[[ "$(lipo -archs peer)" = "$arch" ]]
