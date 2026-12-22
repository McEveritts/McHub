#!/usr/bin/env bash
# Builds the PO-token helper that ships in McHub's Linux release archives.
#
#   scripts/build_pot_helper.sh [output directory]     (default: target/pot-provider)
#
# Needs git, npm and Node.js 22.13+. No package install scripts are run. The result is plain
# JavaScript, so one build serves every CPU architecture.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
RECIPE="${ROOT}/helpers/pot-provider"
OUT="$(realpath -m "${1:-${ROOT}/target/pot-provider}")"

WORK="$(mktemp -d)"
HELPER_PID=""
cleanup() {
    [[ -z "${HELPER_PID}" ]] || kill "${HELPER_PID}" 2>/dev/null || true
    rm -rf -- "${WORK}"
}
trap cleanup EXIT

cp -- "${RECIPE}"/{package.json,package-lock.json,build.mjs,run.cjs,README.md} "${WORK}/"
REPOSITORY="$(node -p 'require(process.argv[1]).upstream.repository' "${WORK}/package.json")"
COMMIT="$(node -p 'require(process.argv[1]).upstream.commit' "${WORK}/package.json")"
if [[ ! "${COMMIT}" =~ ^[0-9a-f]{40}$ ]]; then
    echo "upstream.commit must be a full commit id, got '${COMMIT}'" >&2
    exit 1
fi

echo "Fetching ${REPOSITORY} at ${COMMIT}"
git init -q "${WORK}/upstream"
git -C "${WORK}/upstream" fetch -q --depth 1 "${REPOSITORY}" "${COMMIT}"
git -C "${WORK}/upstream" -c advice.detachedHead=false checkout -q FETCH_HEAD
if [[ "$(git -C "${WORK}/upstream" rev-parse HEAD)" != "${COMMIT}" ]]; then
    echo "Fetched commit does not match ${COMMIT}" >&2
    exit 1
fi

cd "${WORK}"
npm ci --ignore-scripts --no-audit --no-fund
node build.mjs --upstream "${WORK}/upstream" --out "${OUT}"

# McHub's updater refuses links and special files in a release archive.
if [[ -n "$(find "${OUT}" ! -type f ! -type d -print -quit)" ]]; then
    echo "The packed helper contains something other than plain files" >&2
    exit 1
fi
find "${OUT}" -type d -exec chmod 0755 {} +
find "${OUT}" -type f -exec chmod 0644 {} +

# Start it with the same restrictions McHub uses (crates/mchub-server/src/tube/pot_helper.rs).
echo "Checking that the packed helper starts"
PORT="$(node -e 'const s=require("net").createServer().listen(0,"127.0.0.1",()=>{console.log(s.address().port);s.close()})')"
mkfifo "${WORK}/stdin"
NODE_FLAGS=()
if [[ "$(node -p 'process.allowedNodeEnvironmentFlags.has("--allow-net")')" == true ]]; then
    NODE_FLAGS+=(--allow-net)
fi
env -i "$(command -v node)" --permission "--allow-fs-read=${OUT}" --jitless --max-old-space-size=256 \
    "${NODE_FLAGS[@]}" "${OUT}/run.cjs" --host 127.0.0.1 --port "${PORT}" <"${WORK}/stdin" >"${WORK}/helper.log" 2>&1 &
HELPER_PID=$!
exec 9>"${WORK}/stdin"
for _ in $(seq 100); do
    if PING="$(curl -fsS --max-time 2 "http://127.0.0.1:${PORT}/ping" 2>/dev/null)"; then
        break
    fi
    kill -0 "${HELPER_PID}" 2>/dev/null || break
    sleep 0.1
done
if [[ -z "${PING:-}" ]]; then
    echo "The packed helper did not start:" >&2
    cat "${WORK}/helper.log" >&2
    exit 1
fi
echo "Helper answered: ${PING}"

# Closing stdin is how McHub going away looks to the helper.
exec 9>&-
for _ in $(seq 50); do
    kill -0 "${HELPER_PID}" 2>/dev/null || { HELPER_PID=""; break; }
    sleep 0.1
done
if [[ -n "${HELPER_PID}" ]]; then
    echo "The packed helper kept running after its stdin closed" >&2
    exit 1
fi
echo "Built ${OUT} ($(du -sh "${OUT}" | cut -f1), $(find "${OUT}" -type f | wc -l) files)"
