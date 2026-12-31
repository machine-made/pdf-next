#!/bin/sh
# Refresh all four families from one Type release.
set -eu
export LC_ALL=C
repo=${1:?usage: tools/update_mm_fonts.sh <type checkout> [release tag]}
tag=${2:-v0.5.0}
commit=$(git -C "$repo" rev-parse --verify "refs/tags/$tag^{commit}")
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
  echo "Release: $tag $commit"
  for name in Weft Sans Heddle Warp; do
    family=$(printf %s "$name" | tr '[:upper:]' '[:lower:]')
    git -C "$repo" show "$commit:$family/OFL.txt" > "$tmp/OFL.txt"
    sed 's/[[:space:]]*$//' "$tmp/OFL.txt" > "$tmp/fonts/OFL-$name.txt"
    case "$name" in
      Weft) copy '[FRAG,wght]' -Variable ;;
      Sans) copy '[wght]' -Variable; copy '-Italic[wght]' -Italic-Variable ;;
      Heddle) copy '[wdth,wght]' -Variable ;;
      Warp) for face in Regular Italic Bold BoldItalic; do copy "-$face" "-$face"; done ;;
    esac
  done
  echo "Update with: tools/update_mm_fonts.sh <type checkout> $tag"
  echo "SHA-256:"
  (cd "$tmp/fonts" && sha256sum ./*.woff2 ./OFL-*.txt | sed 's|  \./|  |; s/^/  /')
} > "$tmp/fonts/VERSION"
mkdir -p "$out"
cp "$tmp/fonts/"* "$out/"
for name in Sans Weft; do
  cp "$out/MachineMade$name-Variable.woff2" "$out/OFL-$name.txt" site/fonts/
done
