#!/usr/bin/env bash
# Deterministically download, integrity-verify, and bundle pinned native-player
# frontend libraries into public/player/vendor/.
#
# Fetches a portable Node.js binary into ~/.cache/mchub-player-vendor/ (verified
# against nodejs.org SHASUMS256 and pinned digests). Node.js is never needed to
# build or run McHub itself because the outputs are committed.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VENDOR_META_DIR="${REPO_ROOT}/scripts/player-vendor"
OUT_ROOT="${REPO_ROOT}/public/player/vendor"
CACHE_DIR="${MCHUB_VENDOR_CACHE_DIR:-${HOME}/.cache/mchub-player-vendor}"
TARBALL_DIR="${CACHE_DIR}/tarballs"
WORK_DIR="${CACHE_DIR}/work"

NODE_VER="v22.14.0"
UNAME_S="$(uname -s)"
UNAME_M="$(uname -m)"
case "${UNAME_S}:${UNAME_M}" in
  Linux:x86_64)
    NODE_DIST="node-${NODE_VER}-linux-x64"
    NODE_EXT="tar.xz"
    NODE_PINNED_SHA256="69b09dba5c8dcb05c4e4273a4340db1005abeafe3927efda2bc5b249e80437ec"
    ;;
  Linux:aarch64|Linux:arm64)
    NODE_DIST="node-${NODE_VER}-linux-arm64"
    NODE_EXT="tar.xz"
    NODE_PINNED_SHA256="08bfbf538bad0e8cbb0269f0173cca28d705874a67a22f60b57d99dc99e30050"
    ;;
  Darwin:arm64)
    NODE_DIST="node-${NODE_VER}-darwin-arm64"
    NODE_EXT="tar.xz"
    NODE_PINNED_SHA256="4e845cb71b4e897289312743b2e31c405a8a48720655404d82a4dce23fc43527"
    ;;
  Darwin:x86_64)
    NODE_DIST="node-${NODE_VER}-darwin-x64"
    NODE_EXT="tar.xz"
    NODE_PINNED_SHA256="deb5b211c25f3f803cd49c1c3fc3964e6c3725546d7d9608d994270388dcbf02"
    ;;
  *)
    echo "Unsupported platform for portable Node.js: ${UNAME_S}/${UNAME_M}" >&2
    exit 1
    ;;
esac

mkdir -p "${CACHE_DIR}" "${TARBALL_DIR}"

sha256_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    shasum -a 256 "$1" | awk '{print $1}'
  fi
}

sri_sha512_file() {
  printf 'sha512-%s' "$(openssl dgst -sha512 -binary "$1" | openssl base64 -A)"
}

ensure_node() {
  local node_home="${CACHE_DIR}/${NODE_DIST}"
  local archive="${CACHE_DIR}/${NODE_DIST}.${NODE_EXT}"
  if [[ -x "${node_home}/bin/node" ]]; then
    return 0
  fi
  echo "[vendor] fetching nodejs.org SHASUMS256 for ${NODE_VER}"
  local shasums="${CACHE_DIR}/SHASUMS256-${NODE_VER}.txt"
  curl -fsSL "https://nodejs.org/dist/${NODE_VER}/SHASUMS256.txt" -o "${shasums}.tmp"
  mv "${shasums}.tmp" "${shasums}"
  local listed_sha
  listed_sha="$(awk -v f="${NODE_DIST}.${NODE_EXT}" '$2 == f {print $1}' "${shasums}")"
  if [[ "${listed_sha}" != "${NODE_PINNED_SHA256}" ]]; then
    echo "Node.js SHASUMS256 mismatch: expected ${NODE_PINNED_SHA256}, upstream listed ${listed_sha}" >&2
    exit 1
  fi
  echo "[vendor] downloading ${NODE_DIST}.${NODE_EXT}"
  curl -fsSL "https://nodejs.org/dist/${NODE_VER}/${NODE_DIST}.${NODE_EXT}" -o "${archive}.tmp"
  local actual_sha
  actual_sha="$(sha256_file "${archive}.tmp")"
  if [[ "${actual_sha}" != "${NODE_PINNED_SHA256}" ]]; then
    rm -f "${archive}.tmp"
    echo "Node.js tarball SHA-256 mismatch: expected ${NODE_PINNED_SHA256}, got ${actual_sha}" >&2
    exit 1
  fi
  mv "${archive}.tmp" "${archive}"
  rm -rf "${node_home}"
  tar -xJf "${archive}" -C "${CACHE_DIR}"
}

fetch_and_verify_npm_tarball() {
  local name="$1"
  local version="$2"
  local expected_integrity="$3"
  local filename="${name}-${version}.tgz"
  local dest="${TARBALL_DIR}/${filename}"
  local url="https://registry.npmjs.org/${name}/-/${filename}"

  if [[ -f "${dest}" ]]; then
    local existing_integrity
    existing_integrity="$(sri_sha512_file "${dest}")"
    if [[ "${existing_integrity}" == "${expected_integrity}" ]]; then
      echo "[vendor] using verified cached ${filename}"
      return 0
    fi
    rm -f "${dest}"
  fi

  echo "[vendor] downloading ${url}"
  curl -fsSL "${url}" -o "${dest}.tmp"
  local actual_integrity
  actual_integrity="$(sri_sha512_file "${dest}.tmp")"
  if [[ "${actual_integrity}" != "${expected_integrity}" ]]; then
    rm -f "${dest}.tmp"
    echo "Integrity mismatch for ${filename}: expected ${expected_integrity}, got ${actual_integrity}" >&2
    exit 1
  fi
  mv "${dest}.tmp" "${dest}"
  echo "[vendor] verified ${filename} (${actual_integrity})"
}

ensure_node
export PATH="${CACHE_DIR}/${NODE_DIST}/bin:${PATH}"

export HLS_VER="1.7.5"
export HLS_INTEGRITY="sha512-QeE7+eC4fQ5LoeUbfg86tf6M5Nr9LMPMtRCRN42SsKM7AAKGjNULFFlWfKlNZDtBbFBmwQ8VM/pKIcx7TvNE5g=="

export JASSUB_VER="2.5.38"
export JASSUB_INTEGRITY="sha512-JlWOEobmIPLlAquiD3kEdzkyNVh8HH9nFnMhBKHmh7ORPLuqBW9VPFpUDub0rwI7KvHXHF01t7EOWo96YfWsvg=="

export LIBBITSUB_VER="1.13.3"
export LIBBITSUB_INTEGRITY="sha512-5KKffROFUIDxOD5TlgsNTzgI4UcQmHNubOJfsuaOu7T++0l0dWMP6AcfFfods9M7LFRUU8Z9XM0NwpkmX8wImg=="

fetch_and_verify_npm_tarball "hls.js" "${HLS_VER}" "${HLS_INTEGRITY}"
fetch_and_verify_npm_tarball "jassub" "${JASSUB_VER}" "${JASSUB_INTEGRITY}"
fetch_and_verify_npm_tarball "libbitsub" "${LIBBITSUB_VER}" "${LIBBITSUB_INTEGRITY}"

rm -rf "${WORK_DIR}"
mkdir -p "${WORK_DIR}/unpacked/hls.js" "${WORK_DIR}/unpacked/jassub" "${WORK_DIR}/unpacked/libbitsub"

tar -xzf "${TARBALL_DIR}/hls.js-${HLS_VER}.tgz" -C "${WORK_DIR}/unpacked/hls.js"
tar -xzf "${TARBALL_DIR}/jassub-${JASSUB_VER}.tgz" -C "${WORK_DIR}/unpacked/jassub"
tar -xzf "${TARBALL_DIR}/libbitsub-${LIBBITSUB_VER}.tgz" -C "${WORK_DIR}/unpacked/libbitsub"

cp "${VENDOR_META_DIR}/package.json" "${WORK_DIR}/package.json"
cp "${VENDOR_META_DIR}/package-lock.json" "${WORK_DIR}/package-lock.json"

echo "[vendor] installing bundling dependencies with npm ci --ignore-scripts"
(cd "${WORK_DIR}" && npm ci --ignore-scripts --no-audit --no-fund)

echo "[vendor] bundling ESM assets"
node "${VENDOR_META_DIR}/bundle.mjs" "${WORK_DIR}" "${OUT_ROOT}" "${VENDOR_META_DIR}"
