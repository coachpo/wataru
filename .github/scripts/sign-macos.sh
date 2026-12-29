#!/usr/bin/env bash
# 仅由获准的 macos-signing 作业在一次性 Mac 上使用。
set -euo pipefail
umask 077
work=$(mktemp -d "$RUNNER_TEMP/sign.XXXXXXXX")
keychain="$work/sign.keychain-db"
password=$(openssl rand -hex 32)
trap 'rm -r -- "$work"' EXIT
security create-keychain -p "$password" "$keychain"
trap 'security delete-keychain "$keychain"; rm -r -- "$work"' EXIT
security unlock-keychain -p "$password" "$keychain"
security list-keychains -d user -s "$keychain"
printf %s "$P12_BASE64" | base64 -D > "$work/identity.p12"
security import "$work/identity.p12" -k "$keychain" -P "$P12_PASSWORD" -T /usr/bin/codesign
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$password" "$keychain" >/dev/null
export WATARU_APP_PROFILE="$work/app.provisionprofile" WATARU_NETWORK_PROFILE="$work/network.provisionprofile"
printf %s "$APP_PROFILE_BASE64" | base64 -D > "$WATARU_APP_PROFILE"
printf %s "$NETWORK_PROFILE_BASE64" | base64 -D > "$WATARU_NETWORK_PROFILE"
unset P12_BASE64 P12_PASSWORD APP_PROFILE_BASE64 NETWORK_PROFILE_BASE64
umask 022
bin/build-macos --distribution --from-service --dmg
