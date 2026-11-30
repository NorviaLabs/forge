#!/bin/sh
# Regenerate every raster icon and icon.icns from icons/icon.png.
#
# `icon.png` is the 1024x1024 master. Run this after replacing it:
#
#     crates/forge-desktop/icons/render.sh
#
# Needs ImageMagick (`magick`) and macOS `iconutil`. Set TMPDIR if `mktemp`
# cannot write to /tmp. The .app bundle reads
# 32x32.png, 128x128.png, 128x128@2x.png and icon.icns (see tauri.conf.json).

set -eu

cd "$(dirname "$0")"

master=icon.png
size=$(magick identify -format '%w' "$master")
[ "$size" = "1024" ] || {
    printf 'render.sh: %s must be 1024x1024 (it is %sx%s)\n' "$master" "$size" "$size" >&2
    exit 1
}

set_size() {
    magick "$master" -filter Lanczos -resize "$1x$1" "PNG32:$2"
}

set_size 32 32x32.png
set_size 128 128x128.png
set_size 256 128x128@2x.png
set_size 512 512x512.png

# iconutil wants an iconset; every macOS size is derived from the 1024 master
# rather than from an already-downscaled copy, so each stays crisp.
iconset=$(mktemp -d "${TMPDIR:-/tmp}/forge-icons.XXXXXX")/Forge.iconset
mkdir -p "$iconset"
for base in 16 32 128 256 512; do
    set_size "$base" "$iconset/icon_${base}x${base}.png"
    set_size "$((base * 2))" "$iconset/icon_${base}x${base}@2x.png"
done
iconutil -c icns "$iconset" -o icon.icns
rm -rf "$(dirname "$iconset")"

printf 'render.sh: wrote 32x32.png, 128x128.png, 128x128@2x.png, 512x512.png, icon.icns\n'
