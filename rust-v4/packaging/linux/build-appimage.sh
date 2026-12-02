#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)"
OUTPUT_DIR="${APPIMAGE_OUTPUT_DIR:-"$ROOT_DIR/target/appimage"}"
APP_ID="io.github.kelvindaniyar.iphone-link"
LINUXDEPLOY="${LINUXDEPLOY:-linuxdeploy}"
GTK_PLUGIN_SOURCE="$(command -v linuxdeploy-plugin-gtk.sh || true)"
GSTREAMER_PLUGIN_SOURCE="$(command -v linuxdeploy-plugin-gstreamer.sh || true)"
APPIMAGE_PLUGIN_SOURCE="$(command -v linuxdeploy-plugin-appimage || true)"
LINUXDEPLOY_PATH="$(command -v "$LINUXDEPLOY" || true)"

if [ -z "$LINUXDEPLOY_PATH" ]; then
    printf 'Missing linuxdeploy; set LINUXDEPLOY to its executable path.\n' >&2
    exit 1
fi
if [ -z "$GTK_PLUGIN_SOURCE" ]; then
    printf 'Missing linuxdeploy-plugin-gtk.sh; add the GTK plugin to PATH.\n' >&2
    exit 1
fi
if [ -z "$GSTREAMER_PLUGIN_SOURCE" ]; then
    printf 'Missing linuxdeploy-plugin-gstreamer.sh; add the GStreamer plugin to PATH.\n' >&2
    exit 1
fi
if [ -z "$APPIMAGE_PLUGIN_SOURCE" ]; then
    printf 'Missing linuxdeploy-plugin-appimage; add the AppImage output plugin to PATH.\n' >&2
    exit 1
fi

cargo build --locked --release --manifest-path "$ROOT_DIR/Cargo.toml" -p iphone-link-gnome

mkdir -p "$OUTPUT_DIR"
OUTPUT_DIR="$(cd "$OUTPUT_DIR" && pwd)"
APPDIR="$OUTPUT_DIR/iphone-link.AppDir"

PLUGIN_DIR="$(mktemp -d "${TMPDIR:-/tmp}/iphone-link-appimage-plugins.XXXXXX")"
trap 'rm -rf -- "$PLUGIN_DIR"' EXIT
GTK_PLUGIN_COPY="$PLUGIN_DIR/linuxdeploy-plugin-gtk.sh"
cp "$GTK_PLUGIN_SOURCE" "$GTK_PLUGIN_COPY"
python3 - "$GTK_PLUGIN_COPY" <<'PY'
from pathlib import Path
import sys

plugin = Path(sys.argv[1])
contents = plugin.read_text()
old_copy_tree = '''copy_tree() {
    local src=("${@:1:$#-1}")
    local dst="${*:$#}"

    for elem in "${src[@]}"; do
        mkdir -p "${dst::-1}$elem"
        cp "$elem" --archive --parents --target-directory="$dst" $verbose
    done
}'''
new_copy_tree = '''copy_tree() {
    local dst="${!#}"
    local src=("${@:1:$#-1}")

    for elem in "${src[@]}"; do
        local target="${dst%/}/${elem#/}"
        mkdir -p "$target"
        cp --archive -- "$elem/." "$target/"
    done
}'''
if old_copy_tree not in contents and new_copy_tree not in contents:
    raise SystemExit("Unsupported linuxdeploy GTK plugin copy_tree implementation")
contents = contents.replace(old_copy_tree, new_copy_tree, 1)
contents = contents.replace('local dst="${*:$#}"', 'local dst="${!#}"')
old_backend = 'export GDK_BACKEND=x11 # Crash with Wayland backend on Wayland'
new_backend = 'export GDK_BACKEND="${GDK_BACKEND:-wayland,x11}"'
if old_backend not in contents and new_backend not in contents:
    raise SystemExit("Unsupported linuxdeploy GTK plugin GDK_BACKEND implementation")
contents = contents.replace(old_backend, new_backend, 1)
old_theme_default = 'APPIMAGE_GTK_THEME="${APPIMAGE_GTK_THEME:-"Adwaita:$GTK_THEME_VARIANT"}" # Allow user to override theme (discouraged)'
new_theme_default = 'APPIMAGE_GTK_THEME="${APPIMAGE_GTK_THEME:-}"'
old_theme_export = 'export GTK_THEME="$APPIMAGE_GTK_THEME" # Custom themes are broken'
new_theme_export = 'if [ -n "${APPIMAGE_GTK_THEME:-}" ]; then export GTK_THEME="$APPIMAGE_GTK_THEME"; fi'
if old_theme_default in contents:
    contents = contents.replace(old_theme_default, new_theme_default, 1)
if old_theme_export in contents:
    contents = contents.replace(old_theme_export, new_theme_export, 1)
plugin.write_text(contents)
PY
chmod +x "$GTK_PLUGIN_COPY"

rm -rf -- "$APPDIR"
install -Dm755 "$ROOT_DIR/target/release/iphone-link" "$APPDIR/usr/bin/iphone-link"
install -Dm644 "$ROOT_DIR/packaging/linux/$APP_ID.desktop" \
    "$APPDIR/usr/share/applications/$APP_ID.desktop"
install -Dm644 "$ROOT_DIR/packaging/linux/$APP_ID.metainfo.xml" \
    "$APPDIR/usr/share/metainfo/$APP_ID.metainfo.xml"
install -Dm644 "$ROOT_DIR/apps/iphone-link-desktop/ui/assets/logo.png" \
    "$APPDIR/usr/share/icons/hicolor/512x512/apps/$APP_ID.png"
install -Dm644 "$ROOT_DIR/packaging/linux/ocr-models/text-detection.onnx" \
    "$APPDIR/usr/share/iphone-link/ocr-models/text-detection.onnx"
install -Dm644 "$ROOT_DIR/packaging/linux/ocr-models/text-recognition.onnx" \
    "$APPDIR/usr/share/iphone-link/ocr-models/text-recognition.onnx"
install -Dm644 "$ROOT_DIR/packaging/linux/ocr-models/ATTRIBUTION.txt" \
    "$APPDIR/usr/share/iphone-link/ocr-models/ATTRIBUTION.txt"

(
    cd "$OUTPUT_DIR"
    APPIMAGE_EXTRACT_AND_RUN=1 "$LINUXDEPLOY_PATH" \
        --appdir "$APPDIR" \
        --executable "$APPDIR/usr/bin/iphone-link" \
        --desktop-file "$APPDIR/usr/share/applications/$APP_ID.desktop" \
        --icon-file "$APPDIR/usr/share/icons/hicolor/512x512/apps/$APP_ID.png"

    LINUXDEPLOY="$LINUXDEPLOY_PATH" \
        APPIMAGE_EXTRACT_AND_RUN=1 \
        DEPLOY_GTK_VERSION=4 \
        "$GTK_PLUGIN_COPY" --appdir "$APPDIR"

    LINUXDEPLOY="$LINUXDEPLOY_PATH" \
        APPIMAGE_EXTRACT_AND_RUN=1 \
        "$GSTREAMER_PLUGIN_SOURCE" --appdir "$APPDIR"

    APPIMAGE_EXTRACT_AND_RUN=1 ARCH=x86_64 "$LINUXDEPLOY_PATH" \
        --appdir "$APPDIR" \
        --output appimage

    rm -rf -- "$APPDIR"
)
