#!/usr/bin/env bash
set -euo pipefail

export PATH="${HOME}/.cargo/bin:${PATH}"
ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${ROOT_DIR}"

if [[ "${1:-}" == "--demo" ]]; then
  export MCHUB_DEMO_MODE=true
  export MCHUB_BIND="${MCHUB_BIND:-127.0.0.1:8080}"
  export MCHUB_PUBLIC_URL="${MCHUB_PUBLIC_URL:-http://127.0.0.1:8080}"
  export MCHUB_TRUST_PROXY=false
  echo "[mchub] Starting in DEMO mode at ${MCHUB_PUBLIC_URL} (accounts: alex/demo, sam/demo, admin/admin)"
fi

if [[ ! -f "${ROOT_DIR}/dist/index.html" ]]; then
  echo "[mchub] ./dist/index.html missing — getting the web app first..."
  python3 scripts/web_dist.py
fi

exec cargo run --release -p mchub-server
