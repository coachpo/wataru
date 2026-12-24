#!/usr/bin/env bash
# 仅供获准向 Apple 提交指定分发镜像时手工运行；不参与本地构建或常规 CI。
set -euo pipefail
cd "$(dirname "$0")/../.."
if [ "$#" -ne 3 ] || [ "$1" != --submit ]; then
  echo "用法：bash packaging/macos/notarize.sh --submit arm64|x64 <钥匙串配置名>" >&2
  exit 2
fi
arch=$(python3 -IB packaging/macos/verify.py --native-arch)
case "$arch:$2" in
  arm64:arm64|x86_64:x64) ;;
  *) echo "只允许处理本机原生架构的镜像" >&2; exit 2 ;;
esac
image="dist/TwinFerry-v$(<VERSION)-macos-$2.dmg"
[ -f "$image" ] && [ ! -L "$image" ] || { echo "未找到分发镜像：$image" >&2; exit 1; }
hdiutil verify -quiet "$image"
codesign --verify --strict "$image"
codesign -dvv "$image" 2>&1 | grep '^Authority=Developer ID Application:'
report=$(xcrun notarytool submit "$image" --keychain-profile "$3" --wait --output-format json)
plutil -extract id raw - <<<"$report"
status=$(plutil -extract status raw - <<<"$report")
if [ "$status" != Accepted ]; then
  echo "公证未通过：$status。请用 notarytool log 查询上述提交。" >&2
  exit 1
fi
xcrun stapler staple "$image"
xcrun stapler validate "$image"
hdiutil verify -quiet "$image"
spctl --assess --type open --context context:primary-signature --verbose=4 "$image"
shasum -a 256 "$image"
