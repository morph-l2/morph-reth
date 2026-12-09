#!/usr/bin/env bash

set -euo pipefail

# shellcheck disable=SC1091
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/common.sh"
cd "${REPO_ROOT}"

usage() {
  cat <<EOF
Usage: $(rel_path "${SCRIPT_DIR}")/reth-start.sh [mainnet|hoodi] [--proofs-history]

Options:
  --proofs-history   Enable historical proof index (auto-initializes if chain DB exists)
  -h, --help         Show this help
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "ERROR: Unknown option: $1"
      usage
      exit 1
      ;;
  esac
  shift
done

if [[ "${PROOFS_HISTORY}" == "1" ]]; then
  echo "Starting morph-reth (${MORPH_NETWORK}, proofs-history enabled)..."
else
  echo "Starting morph-reth (${MORPH_NETWORK})..."
fi

# Check prerequisites
pm2_check
check_binary "${RETH_BIN}" "cargo build --release --bin morph-reth"

# Check if already running
if pm2_is_running "morph-reth"; then
  if [[ "${PROOFS_HISTORY}" == "1" ]] && ! proofs_rpc_is_active; then
    echo "ERROR: morph-reth is already running without --proofs-history."
    echo "Stop it first ($(rel_path "${SCRIPT_DIR}")/stop-all.sh) or run:"
    echo "  $(rel_path "${SCRIPT_DIR}")/start-all.sh ${MORPH_NETWORK} --proofs-history"
    exit 1
  fi
  echo "morph-reth already running"
  pm2 describe morph-reth
  exit 0
fi

# Remove any stale stopped/errored pm2 entry so new CLI flags always take effect.
pm2_stop_quiet "morph-reth"

# Ensure data directory exists
mkdir -p "${RETH_DATA_DIR}"
mkdir -p "$(dirname "${RETH_LOG_FILE}")"

# Ensure historical proof database is initialized before launching with --proofs-history.
if [[ "${PROOFS_HISTORY}" == "1" && "${PROOFS_HISTORY_SKIP_INIT_CHECK:-0}" != "1" ]]; then
  run_proofs_init
fi

# Build command arguments
args=(
  node
  --chain "${MORPH_CHAIN}"
  --datadir "${RETH_DATA_DIR}"
  --http
  --http.addr "${RETH_HTTP_ADDR}"
  --http.port "${RETH_HTTP_PORT}"
  --http.api "web3,debug,eth,txpool,net,trace,admin,reth"
  --authrpc.addr "${RETH_AUTHRPC_ADDR}"
  --authrpc.port "${RETH_AUTHRPC_PORT}"
  --authrpc.jwtsecret "${JWT_SECRET}"
  --log.file.directory "$(dirname "${RETH_LOG_FILE}")"
  --log.file.filter info
  # Local testing: explicitly avoid external IP probes such as icanhazip.com.
  --nat none
  # Batch MDBX writes so they don't compete with Tendermint's LevelDB fsyncs
  # (v2.0.0 added persistence-backpressure-threshold, which must be > persistence-threshold)
  --engine.persistence-threshold 256
  --engine.memory-block-buffer-target 16
  --engine.persistence-backpressure-threshold 512
)

if [[ "${PROOFS_HISTORY}" == "1" ]]; then
  args+=(--proofs-history)
  if [[ "${PROOFS_HISTORY_STORAGE_PATH}" != "${RETH_DATA_DIR}/historical-proofs" ]]; then
    args+=(--proofs-history.storage-path "${PROOFS_HISTORY_STORAGE_PATH}")
  fi
  if [[ -n "${PROOFS_HISTORY_WINDOW}" ]]; then
    args+=(--proofs-history.window "${PROOFS_HISTORY_WINDOW}")
  fi
  if [[ -n "${PROOFS_HISTORY_VERIFICATION_INTERVAL}" ]]; then
    args+=(--proofs-history.verification-interval "${PROOFS_HISTORY_VERIFICATION_INTERVAL}")
  fi
  if [[ -n "${PROOFS_HISTORY_MAX_MULTI_PROOF_TARGETS}" ]]; then
    args+=(--proofs-history.max-multi-proof-targets "${PROOFS_HISTORY_MAX_MULTI_PROOF_TARGETS}")
  fi
fi

if [[ -n "${RETH_EXTRA_FLAGS}" ]]; then
  # shellcheck disable=SC2206
  extra_flags=(${RETH_EXTRA_FLAGS})
  if [[ ${#extra_flags[@]} -gt 0 ]]; then
    args+=("${extra_flags[@]}")
  fi
fi

# Start morph-reth with pm2 (longer kill-timeout lets MDBX flush buffered blocks cleanly)
pm2 start "${RETH_BIN}" --name morph-reth --kill-timeout "${PM2_KILL_TIMEOUT_MS}" -- "${args[@]}"

echo "Logs: pm2 logs morph-reth"
