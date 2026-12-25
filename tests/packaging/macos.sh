#!/usr/bin/env bash
# 仅在明确获准的 Mac 上运行；不注册扩展、不启用代理、不启动真实外层线路。
set -euo pipefail
application=loopback
name="TwinFerry Loopback"
if [ "${1:-}" = --service ]; then
  application=service
  name=TwinFerry
  shift
fi
if [ "$#" -ne 1 ]; then
  echo "用法：bash tests/packaging/macos.sh [--service] <应用路径>" >&2
  exit 2
fi
bundle=$1
root=$(cd "$(dirname "$0")/../.." && pwd)
work=$(mktemp -d /private/tmp/tf-package.XXXXXXXX)
trap 'rm -r -- "$work"' EXIT
app="$work/$name.app"
ditto "$bundle" "$app"
cd "$root"
python3 -IB packaging/macos/verify.py "$app" "$application" LOCALBUILD
contents="$app/Contents"
if find "$contents/Resources" \( -name '*.pem' -o -name '*.token' -o -name tunnel.env -o -name test -o -name fixtures \
    -o -name '*.js' \) | grep .; then
  echo "应用中不应包含凭据、证书、测试目录或脚本" >&2
  exit 1
fi

cp core/test/fixtures/{tls-ca,tls-server,tls-server-key}.pem "$work/"
mkdir "$work/user" "$work/state" "$work/tmp"
cd "$work"
env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin LANG=en_US.UTF-8 ${SDKROOT:+SDKROOT="$SDKROOT"} \
  HOME="$work/user" CFFIXED_USER_HOME="$work/user" TMPDIR="$work/tmp" \
  CLANG_MODULE_CACHE_PATH="$work/modules" XDG_STATE_HOME="$work/xdg" \
  TUNNEL_STATE_DIR="$work/state" TUNNEL_ENV="$work/unused" bash "$root/tests/packaging/build-peer.sh"
env -i PATH=/usr/bin:/bin LANG=en_US.UTF-8 HOME="$work/user" TMPDIR="$work/tmp" \
  CFFIXED_USER_HOME="$work/user" XDG_STATE_HOME="$work/xdg" TUNNEL_STATE_DIR="$work/state" TUNNEL_ENV="$work/unused" \
  python3 -B "$root/tests/packaging/macos.py" "$contents/Helpers/twinferry-core"
codesign --verify --deep --strict "$app"
