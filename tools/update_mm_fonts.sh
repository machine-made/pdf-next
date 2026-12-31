#!/bin/sh
# Use the released family tags, or a single release tag for all four fonts.
set -eu
export LC_ALL=C
repo=${1:?usage: tools/update_mm_fonts.sh <type checkout> [release tag]}
tag=${2:-}
out=src/vendor/machine-made-type
tmp=$(mktemp -d src/vendor/.mm-type-XXXXXXXX)
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/fonts"
copy() {
  git -C "$repo" show "$commit:fonts/$family/webfonts/MachineMade$name$1.woff2" > "$tmp/fonts/MachineMade$name$2.woff2"
}
{
  echo "machine-made Weft, Sans and Heddle (variable WOFF2), Warp (static WOFF2)."
  echo "SIL Open Font License 1.1. Unmodified webfonts. Trailing spaces stripped from licence text."
  echo "Source: https://github.com/machine-made/type, fonts/*/webfonts/"
  for item in Weft:0.3.0 Sans:0.2.0 Heddle:0.2.0 Warp:0.3.0; do
    name=${item%:*}
    family=$(printf %s "$name" | tr A-Z a-z)
    ref=${tag:-$family-v${item#*:}}
    commit=$(git -C "$repo" rev-parse --verify "refs/tags/$ref^{commit}")
    echo "  $name $ref $commit"
    git -C "$repo" show "$commit:$family/OFL.txt" > "$tmp/OFL.txt"
    sed 's/[[:space:]]*$//' "$tmp/OFL.txt" > "$tmp/fonts/OFL-$name.txt"
    case "$name" in
      Weft) copy '[FRAG,wght]' -Variable ;;
      Sans) copy '[wght]' -Variable; copy '-Italic[wght]' -Italic-Variable ;;
      Heddle) copy '[wdth,wght]' -Variable ;;
      Warp) for face in Regular Italic Bold BoldItalic; do copy "-$face" "-$face"; done ;;
    esac
  done
  echo "Update with: tools/update_mm_fonts.sh <type checkout>${tag:+ $tag}"
  echo "SHA-256:"
  (cd "$tmp/fonts" && sha256sum ./*.woff2 ./OFL-*.txt | sed 's|  \./|  |; s/^/  /')
} > "$tmp/fonts/VERSION"
mkdir -p "$out"
cp "$tmp/fonts/"* "$out/"
