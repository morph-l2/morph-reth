#!/usr/bin/env bash

set -euo pipefail

# shellcheck disable=SC1091
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/common.sh"
cd "${REPO_ROOT}"

usage() {
  cat <<EOF
Usage: $(rel_path "${SCRIPT_DIR}")/proofs-init.sh [mainnet|hoodi] [--wait] [--restart]

Safely stop local services (if running), run \`morph-reth proofs init\`, and optionally
restart morph-reth with --proofs-history enabled.

Options:
  --wait       Wait until morphnode and morph-reth sync to the chain tip before stopping and initializing
  --restart    Start morph-reth (--proofs-history) and morphnode after initialization completes
  -h, --help   Show this help
EOF
}

wait_sync=0
restart_after=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --wait)
      wait_sync=1
      ;;
    --restart)
      restart_after=1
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

if ! [[ "${PROOFS_HISTORY_SYNC_POLL_SECS}" =~ ^[1-9][0-9]*$ ]]; then
  echo "ERROR: PROOFS_HISTORY_SYNC_POLL_SECS must be a positive integer, got '${PROOFS_HISTORY_SYNC_POLL_SECS}'"
  exit 1
fi

if ! [[ "${PROOFS_HISTORY_MAX_HEAD_AGE_SECS}" =~ ^[0-9]+$ ]]; then
  echo "ERROR: PROOFS_HISTORY_MAX_HEAD_AGE_SECS must be a non-negative integer, got '${PROOFS_HISTORY_MAX_HEAD_AGE_SECS}'"
  exit 1
fi

wait_for_chain_tip() {
  if ! pm2_exists "morph-reth" || ! pm2_exists "morph-node"; then
    echo "ERROR: morph-reth and morph-node must be running before waiting for sync."
    echo "Run: $(rel_path "${SCRIPT_DIR}")/start-all.sh ${MORPH_NETWORK} --proofs-history"
    return 1
  fi

  echo "Waiting for ${MORPH_NETWORK} to sync to the chain tip before running proofs init..."
  echo "  Poll interval: ${PROOFS_HISTORY_SYNC_POLL_SECS}s | Max head age: ${PROOFS_HISTORY_MAX_HEAD_AGE_SECS}s"
  echo "  Press Ctrl+C to stop waiting (morph-reth & morph-node will keep syncing in pm2)."

  local startup_grace=30
  local elapsed=0
  local reth_down_polls=0
  local node_down_polls=0
  local max_down_polls=3

  while true; do
    if [[ ${elapsed} -ge ${startup_grace} ]]; then
      if ! pm2_exists "morph-reth"; then
        echo "ERROR: morph-reth was removed from pm2 while waiting for sync."
        return 1
      fi
      if ! pm2_exists "morph-node"; then
        echo "ERROR: morph-node was removed from pm2 while waiting for sync."
        return 1
      fi

      if pm2_is_running "morph-reth"; then
        reth_down_polls=0
      else
        reth_down_polls=$((reth_down_polls + 1))
        echo "WARNING: morph-reth is not online (${reth_down_polls}/${max_down_polls}); waiting for pm2 recovery..."
        if [[ ${reth_down_polls} -ge ${max_down_polls} ]]; then
          echo "ERROR: morph-reth stopped while waiting for sync."
          echo "Check logs: pm2 logs morph-reth"
          return 1
        fi
      fi

      if pm2_is_running "morph-node"; then
        node_down_polls=0
      else
        node_down_polls=$((node_down_polls + 1))
        echo "WARNING: morph-node is not online (${node_down_polls}/${max_down_polls}); waiting for pm2 recovery..."
        if [[ ${node_down_polls} -ge ${max_down_polls} ]]; then
          echo "ERROR: morph-node stopped while waiting for sync."
          echo "Check logs: pm2 logs morph-node"
          return 1
        fi
      fi
    fi

    local reth_block_json reth_block_num_hex reth_block_ts_hex
    local reth_block_num=0 reth_block_ts=0 head_age=-1
    reth_block_json="$(reth_rpc_call "eth_getBlockByNumber" '["latest",false]')"
    reth_block_num_hex="$(echo "${reth_block_json}" | jq -r '.result.number // empty' 2>/dev/null || true)"
    reth_block_ts_hex="$(echo "${reth_block_json}" | jq -r '.result.timestamp // empty' 2>/dev/null || true)"
    if [[ "${reth_block_num_hex}" =~ ^0x[0-9a-fA-F]+$ ]]; then
      reth_block_num=$((reth_block_num_hex))
    fi
    if [[ "${reth_block_ts_hex}" =~ ^0x[0-9a-fA-F]+$ ]]; then
      reth_block_ts=$((reth_block_ts_hex))
      head_age=$(( $(date +%s) - reth_block_ts ))
    fi

    local reth_syncing
    reth_syncing="$(reth_rpc_call "eth_syncing" "[]" | jq -r 'if (.result | type) == "boolean" then (.result | tostring) elif (.result | type) == "object" then "true" else "error" end' 2>/dev/null || echo "error")"

    local node_status catching_up node_height node_peers
    node_status="$(curl -s --connect-timeout 2 --max-time 5 "${MORPH_NODE_RPC_URL}/status" 2>/dev/null || true)"
    catching_up="$(echo "${node_status}" | jq -r 'if (.result.sync_info.catching_up | type) == "boolean" then (.result.sync_info.catching_up | tostring) else "unknown" end' 2>/dev/null || echo "unknown")"
    node_height="$(echo "${node_status}" | jq -r '.result.sync_info.latest_block_height // "0"' 2>/dev/null || echo "0")"
    node_peers="$(curl -s --connect-timeout 2 --max-time 5 "${MORPH_NODE_RPC_URL}/net_info" 2>/dev/null | jq -r '.result.n_peers // "?"' 2>/dev/null || echo "?")"

    if ! [[ "${node_height}" =~ ^[0-9]+$ ]]; then
      node_height=0
    fi

    local age_display="unknown"
    if [[ ${reth_block_ts} -gt 0 ]]; then
      age_display="${head_age}s"
    fi

    printf "[%s] reth_block=%s reth_syncing=%s head_age=%s node_height=%s catching_up=%s node_peers=%s\n" \
      "$(date '+%H:%M:%S')" \
      "${reth_block_num}" \
      "${reth_syncing}" \
      "${age_display}" \
      "${node_height}" \
      "${catching_up}" \
      "${node_peers}"

    # After Morph's centralized-sequencer upgrade (BlockV2), morphnode's Tendermint
    # blocksync switches to the SEQUENCER broadcast reactor instead of calling
    # ConsensusReactor.SwitchToConsensus(), and BlockV2 blocks are applied directly
    # to morph-reth rather than Tendermint's BlockStore. As a result, Tendermint
    # /status keeps catching_up=true permanently and latest_block_height freezes at
    # the upgrade height (or 0 on post-upgrade snapshots).
    #
    # Therefore, when head-age checking is enabled (default), treat morph-reth's own
    # head freshness + eth_syncing=false as the authoritative tip-sync signal. Only
    # fall back to Tendermint's catching_up=false when PROOFS_HISTORY_MAX_HEAD_AGE_SECS=0.
    local tip_synced=0
    if [[ "${reth_syncing}" == "false" && ${reth_block_num} -gt 0 ]]; then
      if [[ "${PROOFS_HISTORY_MAX_HEAD_AGE_SECS}" == "0" ]]; then
        if [[ "${catching_up}" == "false" && ${node_height} -gt 0 ]]; then
          tip_synced=1
        fi
      elif [[ ${reth_block_ts} -gt 0 && ${head_age} -le ${PROOFS_HISTORY_MAX_HEAD_AGE_SECS} ]]; then
        tip_synced=1
      fi
    fi

    if [[ ${tip_synced} -eq 1 ]]; then
      echo "Synced to chain tip (reth block #${reth_block_num}, head age ${age_display}, node height #${node_height}, catching_up=${catching_up})."
      return 0
    fi

    sleep "${PROOFS_HISTORY_SYNC_POLL_SECS}"
    elapsed=$((elapsed + PROOFS_HISTORY_SYNC_POLL_SECS))
  done
}

check_binary "${RETH_BIN}" "cargo build --release --bin morph-reth"

if [[ ${wait_sync} -eq 1 || ${restart_after} -eq 1 ]]; then
  pm2_check
fi

if [[ ${wait_sync} -eq 1 ]]; then
  wait_for_chain_tip
fi

init_lock_file="$(proofs_init_lock_file)"
mkdir -p "$(dirname "${init_lock_file}")"
echo "$$" > "${init_lock_file}"
cleanup_init_lock() {
  if [[ -f "${init_lock_file}" ]] && [[ "$(cat "${init_lock_file}" 2>/dev/null || true)" == "$$" ]]; then
    rm -f "${init_lock_file}"
  fi
}
trap cleanup_init_lock EXIT

# Stop services directly (not stop-all.sh) so a pm2-hosted morph-proofs-bootstrap does not kill itself.
if command -v pm2 >/dev/null 2>&1; then
  if pm2_exists "morph-node" || pm2_exists "morph-reth"; then
    echo "Stopping morph-node and morph-reth for a clean proofs init..."
    pm2_stop_quiet "morph-node"
    pm2_stop_quiet "morph-reth"
  fi
fi

run_proofs_init

if [[ ${restart_after} -eq 1 ]]; then
  echo "Starting morph-reth (${MORPH_NETWORK}) with --proofs-history..."
  PROOFS_HISTORY=1 PROOFS_HISTORY_SKIP_INIT_CHECK=1 "${SCRIPT_DIR}/reth-start.sh"
  wait_for_reth_rpc
  "${SCRIPT_DIR}/node-start.sh"
  echo
  print_proofs_sync_status
  echo "Full node restarted with --proofs-history (${MORPH_NETWORK})"
  echo "RPC: $(reth_rpc_url)"
else
  echo
  echo "Proof history initialized (${MORPH_NETWORK})."
  echo "Start with proofs history: $(rel_path "${SCRIPT_DIR}")/start-all.sh ${MORPH_NETWORK} --proofs-history"
fi
