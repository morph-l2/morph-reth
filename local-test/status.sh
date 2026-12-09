#!/usr/bin/env bash

set -euo pipefail

# shellcheck disable=SC1091
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/common.sh"
cd "${REPO_ROOT}"

echo "=========================================="
echo "Morph ${MORPH_NETWORK} Node Status (with morph-reth)"
echo "=========================================="
echo

# Process status via pm2
echo "--- Process Status (pm2) ---"
pm2 list --no-color 2>/dev/null | grep -E "morph-reth|morph-node|morph-proofs-bootstrap|name" || echo "No pm2 processes found"
echo

# morph-reth RPC status
echo "--- morph-reth RPC ---"

# Chain ID
echo -n "Chain ID: "
chain_id=$(reth_rpc_call "eth_chainId" "[]" | jq -r '.result // "error"' 2>/dev/null || echo "error")
if [[ "${chain_id}" != "error" && "${chain_id}" != "null" && -n "${chain_id}" ]]; then
  # Convert hex to decimal
  chain_id_dec=$((chain_id))
  echo "${chain_id} (${chain_id_dec})"
else
  echo "unavailable"
fi

# Block number
echo -n "Block Number: "
block_num=$(reth_rpc_call "eth_blockNumber" "[]" | jq -r '.result // "error"' 2>/dev/null || echo "error")
if [[ "${block_num}" != "error" && "${block_num}" != "null" && -n "${block_num}" ]]; then
  block_num_dec=$((block_num))
  echo "${block_num} (${block_num_dec})"
else
  echo "unavailable"
fi

# Peer count
echo -n "Peer Count: "
peer_count=$(reth_rpc_call "net_peerCount" "[]" | jq -r '.result // "error"' 2>/dev/null || echo "error")
if [[ "${peer_count}" != "error" && "${peer_count}" != "null" && -n "${peer_count}" ]]; then
  peer_count_dec=$((peer_count))
  echo "${peer_count} (${peer_count_dec})"
else
  echo "unavailable"
fi

# Syncing status (avoid jq `//` which treats boolean false as falsy)
echo -n "Syncing: "
syncing=$(reth_rpc_call "eth_syncing" "[]" | jq -r 'if (.result | type) == "boolean" then (.result | tostring) elif (.result | type) == "object" then "true" else "error" end' 2>/dev/null || echo "error")
if [[ "${syncing}" == "false" ]]; then
  echo "false (synced)"
elif [[ "${syncing}" == "true" ]]; then
  echo "true (in progress)"
else
  echo "unavailable"
fi

# Historical proof status
print_proofs_sync_status
if pm2_is_running "morph-proofs-bootstrap"; then
  echo "Proof Bootstrap: active (waiting for tip sync before auto proofs init)"
fi

echo

# morphnode status
echo "--- morphnode Status ---"
morphnode_status=$(curl -s --connect-timeout 2 --max-time 5 "${MORPH_NODE_RPC_URL}/status" 2>/dev/null || true)
if [[ -n "${morphnode_status}" ]]; then
  echo -n "Latest Block Height: "
  echo "${morphnode_status}" | jq -r '.result.sync_info.latest_block_height // "unknown"'
  echo -n "Latest Block Time: "
  echo "${morphnode_status}" | jq -r '.result.sync_info.latest_block_time // "unknown"'
  echo -n "Catching Up: "
  echo "${morphnode_status}" | jq -r 'if (.result.sync_info.catching_up | type) == "boolean" then (.result.sync_info.catching_up | tostring) else "unknown" end'
else
  echo "morphnode RPC not available"
fi

echo

# morphnode net_info
echo "--- morphnode Network ---"
morphnode_netinfo=$(curl -s --connect-timeout 2 --max-time 5 "${MORPH_NODE_RPC_URL}/net_info" 2>/dev/null || true)
if [[ -n "${morphnode_netinfo}" ]]; then
  echo -n "Peers: "
  echo "${morphnode_netinfo}" | jq -r '.result.n_peers // "unknown"'
else
  echo "morphnode RPC not available"
fi

echo
echo "=========================================="
echo "Logs:"
echo "  - pm2 logs morph-reth"
echo "  - pm2 logs morph-node"
echo "  - pm2 monit  (real-time monitoring)"
echo "=========================================="
