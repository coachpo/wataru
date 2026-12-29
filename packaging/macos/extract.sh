#!/usr/bin/env bash
# 只复制镜像内的应用。验包和分发组装都不在挂载点运行程序。
set -euo pipefail
image=$1
app=$2
[[ ! -e "$app" && ! -L "$app" ]]
hdiutil verify "$image"
mount=$(mktemp -d /private/tmp/wataru-image.XXXXXXXX)
trap 'rmdir "$mount"' EXIT
hdiutil attach -quiet -readonly -nobrowse -mountpoint "$mount" "$image"
trap 'hdiutil detach -quiet "$mount"; if [[ -d "$mount" ]]; then rmdir "$mount"; fi' EXIT
[[ $(readlink "$mount/Applications") == /Applications ]]
bundle="$mount/${app##*/}"
[[ -d "$bundle" && ! -L "$bundle" ]]
ditto "$bundle" "$app"
