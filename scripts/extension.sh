#!/bin/bash
# Assemble l'extension dans dist/extension : dossier « chrome », dossier et archive « firefox ».
set -euo pipefail
cd "$(dirname "$0")/.."

icons=$(mktemp -d)
trap 'rm -rf "$icons"' EXIT
mkdir "$icons/set"
swift scripts/icon.swift assets/icon.svg "$icons/set"
# Sans la marge des icônes macOS, trop large dans une barre d'outils.
sips -c 840 840 "$icons/set/icon_512x512@2x.png" --out "$icons/full.png" >/dev/null

for browser in chrome firefox; do
    out="dist/extension/$browser"
    mkdir -p "$out/icons"
    cp extension/common/* "extension/$browser/manifest.json" "$out/"
    for size in 16 32 48 128; do
        sips -z $size $size "$icons/full.png" --out "$out/icons/$size.png" >/dev/null
    done
done
rm -f dist/extension/firefox.zip
(cd dist/extension/firefox && zip -qrX ../firefox.zip . -x '.*')
echo "dist/extension"
