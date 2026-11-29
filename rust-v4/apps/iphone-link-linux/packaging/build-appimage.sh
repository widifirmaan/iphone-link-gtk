#!/usr/bin/env bash
set -euo pipefail

crate=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
workspace=$(cd "$crate/../.." && pwd)
repo=$(cd "$workspace/.." && pwd)
appdir="$workspace/target/appimage/iPhone-Link.AppDir"
output="$workspace/target/iPhone-Link-x86_64.AppImage"

cd "$workspace"
cargo build --release -p iphone-link-desktop-linux

rm -rf "$appdir"
install -Dm755 "$workspace/target/release/iphone-link" "$appdir/usr/bin/iphone-link"
install -Dm644 "$crate/data/io.github.kelvindaniyar.IphoneLink.desktop" \
    "$appdir/usr/share/applications/io.github.kelvindaniyar.IphoneLink.desktop"
install -Dm644 "$crate/data/io.github.kelvindaniyar.IphoneLink.metainfo.xml" \
    "$appdir/usr/share/metainfo/io.github.kelvindaniyar.IphoneLink.metainfo.xml"
install -Dm644 "$crate/data/icons/hicolor/scalable/apps/io.github.kelvindaniyar.IphoneLink.svg" \
    "$appdir/usr/share/icons/hicolor/scalable/apps/io.github.kelvindaniyar.IphoneLink.svg"
install -Dm644 "$crate/data/io.github.kelvindaniyar.IphoneLink.desktop" \
    "$appdir/io.github.kelvindaniyar.IphoneLink.desktop"
install -Dm644 "$crate/data/icons/hicolor/scalable/apps/io.github.kelvindaniyar.IphoneLink.svg" \
    "$appdir/io.github.kelvindaniyar.IphoneLink.svg"
ln -sfn io.github.kelvindaniyar.IphoneLink.svg "$appdir/.DirIcon"
install -Dm644 "$repo/LICENSE" "$appdir/LICENSE"
install -Dm755 "$crate/packaging/AppRun" "$appdir/AppRun"

tool="${APPIMAGETOOL:-$workspace/target/appimagetool}"
if [ ! -x "$tool" ]; then
    mkdir -p "$workspace/target"
    curl -fL --retry 3 -o "$tool" \
        https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage
    chmod +x "$tool"
fi

ARCH=x86_64 "$tool" --no-appstream "$appdir" "$output"
printf '%s\n' "$output"
