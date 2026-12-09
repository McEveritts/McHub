#!/usr/bin/env bash
set -euo pipefail

export PATH="${HOME}/.cargo/bin:${PATH}"
ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${ROOT_DIR}"

echo "[mchub] Building Leptos WASM frontend into ./dist..."
trunk build --release

echo "[mchub] Building native mchub-server (release)..."
cargo build --release -p mchub-server

echo "[mchub] Build complete:"
echo "  Frontend: ${ROOT_DIR}/dist"
echo "  Binary:   ${ROOT_DIR}/target/release/mchub-server"
