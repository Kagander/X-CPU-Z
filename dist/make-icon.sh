#!/bin/sh
# Render assets/icon.svg into every form the app needs.
#
# Headless Chrome is the renderer because it is the only SVG rasteriser
# present on a stock macOS install that honours gradients and corner radii
# correctly; qlmanage's output is unreliable at small sizes. Pass a different
# browser binary as $CHROME if yours lives elsewhere.
#
# Produces:
#   dist/xcpuz.icns        the macOS bundle icon
#   assets/icon.ico        the icon embedded in the Windows executable
#   assets/icon-64.rgba    raw RGBA for the Linux/Windows window icon
#
# Both are committed, so building the app does not require a browser. Run this
# only after changing assets/icon.svg.
set -eu
cd "$(dirname "$0")/.."

CHROME=${CHROME:-/Applications/Google Chrome.app/Contents/MacOS/Google Chrome}
[ -x "$CHROME" ] || { echo "no Chrome at $CHROME; set \$CHROME" >&2; exit 1; }

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

render() { # size, output
  # The SVG is embedded verbatim and sized by CSS. Rewriting its width and
  # height attributes is tempting and wrong: the full-canvas background rect
  # carries the same width="1024" height="1024", so a textual substitution
  # shrinks the tile to a speck and leaves everything else full size.
  cat > "$WORK/page.html" <<HTML
<!doctype html><html><head><style>
  html,body{margin:0;padding:0}
  svg{display:block;width:${1}px;height:${1}px}
</style></head><body>
$(cat assets/icon.svg)
</body></html>
HTML
  "$CHROME" --headless=new --disable-gpu --no-sandbox --hide-scrollbars \
    --default-background-color=00000000 --screenshot="$2" \
    --window-size="$1,$1" "file://$WORK/page.html" >/dev/null 2>&1
}

SET="$WORK/xcpuz.iconset"
mkdir -p "$SET"
# The sizes iconutil expects. Each @2x is the next size up rendered fresh
# rather than upscaled, so no size is ever a blurred copy of another.
for s in 16 32 128 256 512; do
  render "$s"            "$SET/icon_${s}x${s}.png"
  render "$((s * 2))"    "$SET/icon_${s}x${s}@2x.png"
done
iconutil -c icns "$SET" -o dist/xcpuz.icns

# The Windows shell reads a program's icon out of the executable, so the icon
# has to exist as an .ico the Windows build can embed at link time. These are
# the sizes Explorer asks for across its view modes.
ICO="$WORK/ico"
mkdir -p "$ICO"
ICO_PNGS=""
for s in 16 24 32 48 64 128 256; do
  render "$s" "$ICO/$s.png"
  ICO_PNGS="$ICO_PNGS $ICO/$s.png"
done
# shellcheck disable=SC2086  # the list is ours and holds no spaces
python3 "$(dirname "$0")/png_to_ico.py" assets/icon.ico $ICO_PNGS

# The window icon for platforms with no bundle to read one from.
render 64 "$WORK/icon64.png"
python3 "$(dirname "$0")/png_to_rgba.py" "$WORK/icon64.png" assets/icon-64.rgba

echo "built dist/xcpuz.icns, assets/icon.ico and assets/icon-64.rgba from assets/icon.svg"
