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
arch=$(python3 -IB "$root/packaging/macos/verify.py" --native-arch)
work=$(mktemp -d /private/tmp/tf-package.XXXXXXXX)
trap 'rm -r -- "$work"' EXIT
app="$work/$name.app"
ditto "$bundle" "$app"
cd "$root"
python3 -IB packaging/macos/verify.py "$app" "$application" LOCALBUILD
contents="$app/Contents"
resources="$contents/Resources"
if find "$resources" \( -name '*.pem' -o -name '*.token' -o -name tunnel.env -o -name test -o -name fixtures \) |
    grep .; then
  echo "应用中不应包含凭据、证书或测试目录" >&2
  exit 1
fi

cp tests/packaging/macos.cjs core/test/fixtures/{tls-ca,tls-server,tls-server-key}.pem "$work/"
mkdir "$work/user" "$work/state" "$work/tmp"
cd "$work"
env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin LANG=en_US.UTF-8 ${SDKROOT:+SDKROOT="$SDKROOT"} \
  HOME="$work/user" CFFIXED_USER_HOME="$work/user" TMPDIR="$work/tmp" \
  CLANG_MODULE_CACHE_PATH="$work/modules" XDG_STATE_HOME="$work/xdg" \
  TUNNEL_STATE_DIR="$work/state" TUNNEL_ENV="$work/unused" bash "$root/tests/packaging/build-peer.sh"
if [ "$arch" = x86_64 ]; then set -- NODE_OPTIONS=--jitless; else set --; fi
env -i "$@" PATH=/usr/bin:/bin LANG=en_US.UTF-8 HOME="$work/user" TMPDIR="$work/tmp" \
  CFFIXED_USER_HOME="$work/user" XDG_STATE_HOME="$work/xdg" TUNNEL_STATE_DIR="$work/state" TUNNEL_ENV="$work/unused" \
  "$contents/Helpers/node" macos.cjs "$resources/core"
codesign --verify --deep --strict "$app"
