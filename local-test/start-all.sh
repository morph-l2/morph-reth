#!/usr/bin/env bash

set -euo pipefail

# shellcheck disable=SC1091
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/common.sh"
cd "${REPO_ROOT}"

usage() {
  cat <<EOF
Usage: $(rel_path "${SCRIPT_DIR}")/start-all.sh [mainnet|hoodi] [options]

Options:
  --proofs-history   Enable historical proofs (auto-syncs to tip, runs proofs init, and restarts if uninitialized)
  --init-now         With --proofs-history, initialize immediately from existing local DB without waiting for tip sync
  --background       With --proofs-history, run sync-wait + proofs init + restart in the background via pm2
  -h, --help         Show this help
EOF
}

init_now_flag=0
background_flag=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --init-now)
      init_now_flag=1
      PROOFS_HISTORY_WAIT_SYNC=0
      ;;
    --background)
      background_flag=1
      PROOFS_HISTORY_BOOTSTRAP_BG=1
      ;;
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

if [[ "${PROOFS_HISTORY}" != "1" ]]; then
  if [[ ${init_now_flag} -eq 1 || ${background_flag} -eq 1 ]]; then
    echo "ERROR: --init-now and --background require --proofs-history (or PROOFS_HISTORY=1)"
    usage
    exit 1
  fi
fi

if [[ ${init_now_flag} -eq 1 && ${background_flag} -eq 1 ]]; then
  echo "ERROR: --init-now and --background cannot be combined"
  usage
  exit 1
fi

if [[ "${PROOFS_HISTORY_WAIT_SYNC}" != "0" && "${PROOFS_HISTORY_WAIT_SYNC}" != "1" ]]; then
  echo "ERROR: PROOFS_HISTORY_WAIT_SYNC must be '0' or '1', got '${PROOFS_HISTORY_WAIT_SYNC}'"
  exit 1
fi

if [[ "${PROOFS_HISTORY_BOOTSTRAP_BG}" != "0" && "${PROOFS_HISTORY_BOOTSTRAP_BG}" != "1" ]]; then
  echo "ERROR: PROOFS_HISTORY_BOOTSTRAP_BG must be '0' or '1', got '${PROOFS_HISTORY_BOOTSTRAP_BG}'"
  exit 1
fi

export PROOFS_HISTORY_WAIT_SYNC PROOFS_HISTORY_BOOTSTRAP_BG

print_useful_commands() {
  echo
  echo "Useful commands:"
  echo "  pm2 list              - view process status"
  echo "  pm2 logs              - view all logs"
  echo "  pm2 logs morph-reth   - view morph-reth logs"
  echo "  pm2 logs morph-node   - view morphnode logs"
  echo "  pm2 monit             - real-time monitoring"
  echo "  pm2 save              - save process list for restart"
  echo
  echo "Check status: $(rel_path "${SCRIPT_DIR}")/status.sh ${MORPH_NETWORK}"
}

echo "=========================================="
if [[ "${PROOFS_HISTORY}" == "1" ]]; then
  echo "Starting Morph ${MORPH_NETWORK} full node with proofs-history (pm2)"
else
  echo "Starting Morph ${MORPH_NETWORK} full node (pm2)"
fi
echo "=========================================="

# Step 1: Check pm2
echo "[1/4] Checking pm2..."
pm2_check

# Step 2: Prepare configuration
echo "[2/4] Preparing configuration..."
"${SCRIPT_DIR}/prepare.sh"

if [[ "${PROOFS_HISTORY}" != "1" ]]; then
  # Standard start without historical proofs
  echo "[3/4] Starting morph-reth..."
  "${SCRIPT_DIR}/reth-start.sh"
  wait_for_reth_rpc

  echo "[4/4] Starting morphnode..."
  "${SCRIPT_DIR}/node-start.sh"

  echo
  echo "Full node started (${MORPH_NETWORK})"
  echo "RPC: $(reth_rpc_url)"
  print_useful_commands
  exit 0
fi

# ─── Historical proofs mode (--proofs-history / PROOFS_HISTORY=1) ────────────

# Case 1: Already running with active proof history
if pm2_is_running "morph-reth" && proofs_rpc_is_active; then
  pm2_stop_quiet "morph-proofs-bootstrap"
  echo "[3/4] morph-reth is already running with --proofs-history"
  echo "[4/4] Ensuring morphnode is running..."
  "${SCRIPT_DIR}/node-start.sh"

  echo
  print_proofs_sync_status
  echo "Full node running with --proofs-history (${MORPH_NETWORK})"
  echo "RPC: $(reth_rpc_url)"
  print_useful_commands
  exit 0
fi

# Avoid interrupting an active `morph-reth proofs init` / restart handoff.
if proofs_init_in_progress; then
  init_pid="$(cat "$(proofs_init_lock_file)" 2>/dev/null || echo "?")"
  echo "[3/4] Proof history initialization is already in progress (pid=${init_pid})."
  echo "Wait for it to finish rather than interrupting MDBX initialization."
  echo "Bootstrap logs: pm2 logs morph-proofs-bootstrap"
  print_useful_commands
  exit 0
fi

# Case 2: Proof DB already exists, or user asked to initialize immediately from existing local DB
if proofs_storage_has_db || [[ "${PROOFS_HISTORY_WAIT_SYNC}" == "0" ]]; then
  pm2_stop_quiet "morph-proofs-bootstrap"
  if pm2_exists "morph-node" || pm2_exists "morph-reth"; then
    echo "Stopping running services before enabling --proofs-history..."
    pm2_stop_quiet "morph-node"
    pm2_stop_quiet "morph-reth"
  fi

  echo "[3/4] Ensuring proof history is initialized and starting morph-reth..."
  run_proofs_init
  PROOFS_HISTORY=1 PROOFS_HISTORY_SKIP_INIT_CHECK=1 "${SCRIPT_DIR}/reth-start.sh"
  wait_for_reth_rpc

  echo "[4/4] Starting morphnode..."
  "${SCRIPT_DIR}/node-start.sh"

  echo
  print_proofs_sync_status
  echo "Full node started with --proofs-history (${MORPH_NETWORK})"
  echo "RPC: $(reth_rpc_url)"
  print_useful_commands
  exit 0
fi

# Case 3: Fresh/uninitialized proof DB — sync to tip first, then auto stop -> proofs init -> restart
echo "[3/4] Proof history not initialized yet; starting initial sync without --proofs-history..."
if ! pm2_is_running "morph-reth"; then
  PROOFS_HISTORY=0 "${SCRIPT_DIR}/reth-start.sh"
fi
wait_for_reth_rpc
if ! pm2_is_running "morph-node"; then
  "${SCRIPT_DIR}/node-start.sh"
fi

echo "[4/4] Bootstrapping proof history once synced to chain tip..."
if [[ "${PROOFS_HISTORY_BOOTSTRAP_BG}" == "1" ]]; then
  if pm2_is_running "morph-proofs-bootstrap"; then
    echo "Restarting morph-proofs-bootstrap with current script and config..."
  fi
  pm2_stop_quiet "morph-proofs-bootstrap"
  pm2 start "${SCRIPT_DIR}/proofs-init.sh" \
    --name morph-proofs-bootstrap \
    --interpreter bash \
    --no-autorestart \
    -- "${MORPH_NETWORK}" --wait --restart
  echo
  echo "Initial sync started (${MORPH_NETWORK}); proof history will auto-init and restart once at tip."
  echo "RPC: $(reth_rpc_url)"
  echo "Bootstrap logs: pm2 logs morph-proofs-bootstrap"
  print_useful_commands
else
  pm2_stop_quiet "morph-proofs-bootstrap"
  "${SCRIPT_DIR}/proofs-init.sh" "${MORPH_NETWORK}" --wait --restart
  print_useful_commands
fi
