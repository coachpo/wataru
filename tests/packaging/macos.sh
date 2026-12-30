#!/usr/bin/env bash
# 仅在明确获准的 Mac 上运行；不注册扩展、不启用代理、不启动真实外层线路。
set -euo pipefail
application=loopback
name="Wataru Loopback"
team=LOCALBUILD
if [ "${1:-}" = --distribution ]; then
  team=${2:?需要 Team ID}
  [[ "$team" =~ ^[A-Z0-9]{10}$ && "$team" != LOCALBUILD ]] || exit 2
  application=service
  name=Wataru
  shift 2
elif [ "${1:-}" = --service ]; then
  application=service
  name=Wataru
  shift
fi
if [ "$#" -ne 1 ]; then
  echo "用法：bash tests/packaging/macos.sh [--service | --distribution TEAM] <应用或 DMG 路径>" >&2
  exit 2
fi
bundle=$1
root=$(cd "$(dirname "$0")/../.." && pwd)
# 固定调用方选定的原生测试解释器。隔离子进程的 PATH 后不能换成不支持 TLS 1.3 的系统 Python。
python=$(python3 -IB -c 'import sys; print(sys.executable)')
"$python" -IB "$root/packaging/macos/verify.py" --native-arch >/dev/null
target=aarch64-apple-darwin
# 应用包检查只需要从源码构建充当出口的测试工具，内核一律取自应用包。
build="${CARGO_TARGET_DIR:-$root/hosts/target}/macos-test"
[[ "$build" == /* ]] || build="$PWD/$build"
MACOSX_DEPLOYMENT_TARGET=14.0 cargo build --locked --offline --target-dir "$build" --target "$target" \
  --manifest-path "$root/hosts/Cargo.toml" -p wataru-lab
lab="$build/$target/debug/wataru-lab"
work=$(mktemp -d /private/tmp/wataru-package.XXXXXXXX)
trap '"$python" -IB "$root/tests/packaging/detach-metal.py" "$work/user"; rm -rx -- "$work"' EXIT
app="$work/$name.app"
if [[ "$bundle" == *.dmg ]]; then
  bash "$root/packaging/macos/extract.sh" "$bundle" "$app"
else
  ditto "$bundle" "$app"
fi
cd "$root"
"$python" -IB packaging/macos/verify.py "$app" "$application" "$team"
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
# 每项检查都在本次的临时用户环境里运行，只启动移出的应用里的程序。
check() {
  env -i PATH=/usr/bin:/bin LANG=en_US.UTF-8 HOME="$work/user" TMPDIR="$work/tmp" \
    CFFIXED_USER_HOME="$work/user" XDG_STATE_HOME="$work/xdg" TUNNEL_STATE_DIR="$work/state" TUNNEL_ENV="$work/unused" \
    "$python" -B "$root/$1" "${@:2}"
}
core="$contents/Helpers/wataru-core"
check tests/packaging/macos.py "$core"
check tests/packaging/local-tun.py "$contents/Helpers"
check networking/local-tun/tests/utun.py "$core"
check tests/packaging/local-tun-proof.py "$app" "$lab"
if [ "$application" = service ]; then check networking/local-tun/tests/streams.py "$core"; fi
bash "$root/tests/packaging/local-tun-ipc.sh"
codesign --verify --deep --strict "$app"
