#!/usr/bin/env bash
set -euo pipefail

# Stage the static GitHub Pages bundle from site/ plus shared repo assets
# (icon, self-hosted AF Inter fonts, third-party licenses, and screenshots)
# without duplicating binary files in git.
OUT_DIR="${1:-_pages}"
ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

rm -rf "${OUT_DIR}"
mkdir -p "${OUT_DIR}/assets" "${OUT_DIR}/fonts" "${OUT_DIR}/screenshots"

cp "${ROOT_DIR}/site/index.html" "${OUT_DIR}/index.html"
cp "${ROOT_DIR}/site/site.css" "${OUT_DIR}/site.css"
cp "${ROOT_DIR}/site/site.js" "${OUT_DIR}/site.js"
touch "${OUT_DIR}/.nojekyll"

cp "${ROOT_DIR}/assets/icon.svg" "${OUT_DIR}/assets/icon.svg"
cp "${ROOT_DIR}/public/icons/icon-192.png" "${OUT_DIR}/assets/icon-192.png"
cp "${ROOT_DIR}/public/apple-touch-icon.png" "${OUT_DIR}/assets/apple-touch-icon.png"
cp "${ROOT_DIR}/public/LICENSE-Lucide.txt" "${OUT_DIR}/assets/LICENSE-Lucide.txt"

cp "${ROOT_DIR}/public/fonts/Inter-latin.woff2" "${OUT_DIR}/fonts/Inter-latin.woff2"
cp "${ROOT_DIR}/public/fonts/Inter-latin-ext.woff2" "${OUT_DIR}/fonts/Inter-latin-ext.woff2"
cp "${ROOT_DIR}/public/fonts/LICENSE-Inter.txt" "${OUT_DIR}/fonts/LICENSE-Inter.txt"

shopt -s nullglob
screenshots=("${ROOT_DIR}/docs/screenshots/"*.png)
if [ "${#screenshots[@]}" -eq 0 ]; then
  echo "error: no PNG screenshots found in ${ROOT_DIR}/docs/screenshots" >&2
  exit 1
fi
cp "${screenshots[@]}" "${OUT_DIR}/screenshots/"

if [ -f "${ROOT_DIR}/docs/social-preview.png" ]; then
  cp "${ROOT_DIR}/docs/social-preview.png" "${OUT_DIR}/assets/social-preview.png"
fi

echo "Staged GitHub Pages site in ${OUT_DIR}"
