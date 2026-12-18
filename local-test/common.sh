#!/usr/bin/env bash

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

# Network selection: mainnet (default) or hoodi.
# Accept network and --proofs-history in any position, leaving script-specific flags intact.
_common_remaining_args=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    mainnet|hoodi)
      MORPH_NETWORK="$1"
      ;;
    --proofs-history)
      PROOFS_HISTORY=1
      ;;
    *)
      _common_remaining_args+=("$1")
      ;;
  esac
  shift
done
if [[ ${#_common_remaining_args[@]} -gt 0 ]]; then
  set -- "${_common_remaining_args[@]}"
else
  set --
fi
unset _common_remaining_args

: "${MORPH_NETWORK:=mainnet}"
: "${PROOFS_HISTORY:=0}"

if [[ "${MORPH_NETWORK}" != "mainnet" && "${MORPH_NETWORK}" != "hoodi" ]]; then
  echo "ERROR: MORPH_NETWORK must be 'mainnet' or 'hoodi', got '${MORPH_NETWORK}'"
  exit 1
fi

if [[ "${PROOFS_HISTORY}" != "0" && "${PROOFS_HISTORY}" != "1" ]]; then
  echo "ERROR: PROOFS_HISTORY must be '0' or '1', got '${PROOFS_HISTORY}'"
  exit 1
fi

# Export so child processes (reth-start.sh, node-start.sh, proofs-init.sh, etc.) inherit the values.
export MORPH_NETWORK
export PROOFS_HISTORY

# ─── Network-specific defaults ────────────────────────────────────────────────

if [[ "${MORPH_NETWORK}" == "mainnet" ]]; then
  : "${MORPH_NODE_L1_RPC:=${MORPH_NODE_L1_ETH_RPC:-https://ethereum.publicnode.com}}"
  # L1 Beacon (CL) endpoint — a fullnode (no sequencer signer) derives L2 blocks
  # from batches posted to L1 as EIP-4844 blobs, so the beacon blob API is required.
  : "${MORPH_NODE_L1_BEACON_RPC:=${MORPH_NODE_L1_ETH_BEACON_RPC:-https://ethereum-beacon-api.publicnode.com}}"
  : "${MORPH_NODE_DEPOSIT_CONTRACT:=${MORPH_NODE_SYNC_DEPOSIT_CONTRACT_ADDRESS:-0x3931ade842f5bb8763164bdd81e5361dce6cc1ef}}"
  : "${MORPH_NODE_ROLLUP_CONTRACT:=}"
  : "${MORPH_NODE_EXTRA_FLAGS:=--mainnet}"
  : "${CONFIG_ZIP_URL:=https://raw.githubusercontent.com/morph-l2/run-morph-node/main/mainnet/data.zip}"
  : "${CONFIG_ZIP_PATH:=./local-test/mainnet-data.zip}"
  : "${MORPH_CHAIN:=mainnet}"
else
  : "${MORPH_NODE_L1_RPC:=${MORPH_NODE_L1_ETH_RPC:-https://ethereum-hoodi-rpc.publicnode.com}}"
  # L1 Beacon (CL) endpoint — see mainnet branch above for why this is required.
  : "${MORPH_NODE_L1_BEACON_RPC:=${MORPH_NODE_L1_ETH_BEACON_RPC:-https://ethereum-hoodi-beacon-api.publicnode.com}}"
  : "${MORPH_NODE_DEPOSIT_CONTRACT:=${MORPH_NODE_SYNC_DEPOSIT_CONTRACT_ADDRESS:-0xd7f39d837f4790b215ba67e0ab63665912648dbe}}"
  : "${MORPH_NODE_ROLLUP_CONTRACT:=0x57e0e6dde89dc52c01fe785774271504b1e04664}"
  : "${MORPH_NODE_EXTRA_FLAGS:=--hoodi}"
  : "${CONFIG_ZIP_URL:=https://raw.githubusercontent.com/morph-l2/run-morph-node/main/hoodi/data.zip}"
  : "${CONFIG_ZIP_PATH:=./local-test/hoodi-data.zip}"
  : "${MORPH_CHAIN:=hoodi}"
fi

# ─── Shared configuration ─────────────────────────────────────────────────────

: "${MORPHNODE_BIN:=../morph/node/build/bin/morphnode}"
: "${NODE_HOME:=./local-test/${MORPH_NETWORK}/node-data}"
: "${JWT_SECRET:=./local-test/jwt-secret.txt}"
: "${NODE_LOG_FILE:=./local-test/${MORPH_NETWORK}/node.log}"
: "${MORPH_NODE_RPC_URL:=http://127.0.0.1:26657}"
: "${DOWNLOAD_CONFIG_IF_MISSING:=1}"
: "${KEEP_CONFIG_ARTIFACTS:=0}"
: "${AUTO_RESET_ON_WRONG_BLOCK:=0}"

: "${RETH_BIN:=./target/release/morph-reth}"
: "${RETH_DATA_DIR:=./local-test/${MORPH_NETWORK}/reth-data}"
: "${RETH_LOG_FILE:=./local-test/${MORPH_NETWORK}/reth.log}"
: "${RETH_HTTP_ADDR:=0.0.0.0}"
: "${RETH_HTTP_PORT:=8545}"
: "${RETH_AUTHRPC_ADDR:=0.0.0.0}"
: "${RETH_AUTHRPC_PORT:=8551}"
: "${RETH_EXTRA_FLAGS:=}"

# Historical proofs configuration
: "${PROOFS_HISTORY_STORAGE_PATH:=${RETH_DATA_DIR}/historical-proofs}"
: "${PROOFS_HISTORY_WINDOW:=}"
: "${PROOFS_HISTORY_VERIFICATION_INTERVAL:=}"
: "${PROOFS_HISTORY_MAX_MULTI_PROOF_TARGETS:=}"
: "${PROOFS_HISTORY_WAIT_SYNC:=1}"
: "${PROOFS_HISTORY_BOOTSTRAP_BG:=0}"
: "${PROOFS_HISTORY_SYNC_POLL_SECS:=30}"
: "${PROOFS_HISTORY_MAX_HEAD_AGE_SECS:=120}"
: "${PM2_KILL_TIMEOUT_MS:=30000}"

# Export shared configuration so child scripts and background pm2 jobs stay aligned.
export MORPHNODE_BIN NODE_HOME JWT_SECRET NODE_LOG_FILE MORPH_NODE_RPC_URL
export RETH_BIN RETH_DATA_DIR RETH_LOG_FILE RETH_HTTP_ADDR RETH_HTTP_PORT
export RETH_AUTHRPC_ADDR RETH_AUTHRPC_PORT RETH_EXTRA_FLAGS
export PROOFS_HISTORY_STORAGE_PATH PROOFS_HISTORY_WINDOW
export PROOFS_HISTORY_VERIFICATION_INTERVAL PROOFS_HISTORY_MAX_MULTI_PROOF_TARGETS
export PROOFS_HISTORY_WAIT_SYNC PROOFS_HISTORY_BOOTSTRAP_BG
export PROOFS_HISTORY_SYNC_POLL_SECS PROOFS_HISTORY_MAX_HEAD_AGE_SECS
export PM2_KILL_TIMEOUT_MS

# ─── Helper functions ─────────────────────────────────────────────────────────

check_binary() {
  local bin_path="$1"
  local build_hint="$2"
  if [[ ! -x "${bin_path}" ]]; then
    echo "Missing executable: ${bin_path}"
    echo "Build hint: ${build_hint}"
    return 1
  fi
}

cleanup_runtime_logs() {
  rm -f "${NODE_LOG_FILE}" "${RETH_LOG_FILE}"
  rm -rf "$(dirname "${RETH_LOG_FILE}")"/{[0-9]*,*.log*}
}

pm2_check() {
  if ! command -v pm2 &> /dev/null; then
    echo "ERROR: pm2 is not installed"
    echo "Install with: npm install -g pm2"
    return 1
  fi
}

pm2_exists() {
  local name="$1"
  pm2 describe "${name}" &>/dev/null
}

pm2_is_running() {
  local name="$1"
  pm2_exists "${name}" && \
    [[ "$(pm2 jlist 2>/dev/null | jq -r "[.[] | select(.name==\"${name}\") | .pm2_env.status] | first // empty")" == "online" ]]
}

pm2_stop() {
  local name="$1"
  if pm2_exists "${name}"; then
    local pid
    pid="$(pm2 jlist 2>/dev/null | jq -r "[.[] | select(.name==\"${name}\") | .pid] | first // empty" 2>/dev/null || true)"
    pm2 stop "${name}" 2>/dev/null || true
    if [[ -n "${pid}" && "${pid}" != "0" ]]; then
      local waited=0
      local max_wait=$(( (PM2_KILL_TIMEOUT_MS / 1000) + 5 ))
      while kill -0 "${pid}" 2>/dev/null && [[ ${waited} -lt ${max_wait} ]]; do
        sleep 1
        waited=$((waited + 1))
      done
    fi
    pm2 delete "${name}" 2>/dev/null || true
    echo "${name}: stopped"
  else
    echo "${name}: not running"
  fi
}

pm2_stop_quiet() {
  local name="$1"
  if pm2_exists "${name}"; then
    pm2_stop "${name}"
  fi
}

reth_rpc_url() {
  local host="${RETH_HTTP_ADDR}"
  if [[ "${host}" == "0.0.0.0" || "${host}" == "::" ]]; then
    host="127.0.0.1"
  fi
  echo "http://${host}:${RETH_HTTP_PORT}"
}

reth_rpc_call() {
  local method="$1"
  local params="${2:-[]}"
  curl -s --connect-timeout 2 --max-time 5 -X POST \
    -H "Content-Type: application/json" \
    --data "{\"jsonrpc\":\"2.0\",\"method\":\"${method}\",\"params\":${params},\"id\":1}" \
    "$(reth_rpc_url)" 2>/dev/null || true
}

wait_for_reth_rpc() {
  local max_retries="${1:-60}"
  local retry_count=0
  local rpc_url
  rpc_url="$(reth_rpc_url)"

  echo "Waiting for RPC (${rpc_url})..."
  while [[ ${retry_count} -lt ${max_retries} ]]; do
    if reth_rpc_call "eth_chainId" "[]" | grep -q '"result"'; then
      echo "RPC ready"
      return 0
    fi

    retry_count=$((retry_count + 1))
    if [[ $((retry_count % 10)) -eq 0 ]]; then
      echo "Still waiting... (${retry_count}/${max_retries})"
    fi
    sleep 1
  done

  echo "ERROR: RPC did not become ready after ${max_retries} seconds"
  echo "Check logs: pm2 logs morph-reth"
  return 1
}

proofs_storage_has_db() {
  [[ -f "${PROOFS_HISTORY_STORAGE_PATH}/mdbx.dat" ]]
}

proofs_init_lock_file() {
  echo "${RETH_DATA_DIR}/.proofs-init.lock"
}

proofs_init_in_progress() {
  local lock_file pid
  lock_file="$(proofs_init_lock_file)"
  if [[ ! -f "${lock_file}" ]]; then
    return 1
  fi
  pid="$(cat "${lock_file}" 2>/dev/null || true)"
  if [[ "${pid}" =~ ^[0-9]+$ ]] && kill -0 "${pid}" 2>/dev/null; then
    return 0
  fi
  rm -f "${lock_file}"
  return 1
}

proofs_rpc_is_active() {
  local resp
  resp="$(reth_rpc_call "debug_proofsSyncStatus" "[]")"
  [[ -n "${resp}" ]] && echo "${resp}" | jq -e '(.result | type) == "object" and .result.earliest != null and .result.latest != null' >/dev/null 2>&1
}

print_proofs_sync_status() {
  local resp
  resp="$(reth_rpc_call "debug_proofsSyncStatus" "[]")"
  if [[ -z "${resp}" ]]; then
    echo "Proof History: unavailable"
    return 0
  fi

  if echo "${resp}" | jq -e '(.result | type) == "object"' >/dev/null 2>&1; then
    local earliest latest
    earliest="$(echo "${resp}" | jq -r 'if .result.earliest == null then "null" else (.result.earliest | tostring) end')"
    latest="$(echo "${resp}" | jq -r 'if .result.latest == null then "null" else (.result.latest | tostring) end')"
    if [[ "${earliest}" =~ ^[0-9]+$ && "${latest}" =~ ^[0-9]+$ ]]; then
      local span=$((latest - earliest + 1))
      echo "Proof History: enabled (earliest=${earliest}, latest=${latest}, retained=${span} blocks)"
    else
      echo "Proof History: enabled (earliest=${earliest}, latest=${latest})"
    fi
  elif echo "${resp}" | jq -e '.error.code == -32601' >/dev/null 2>&1; then
    echo "Proof History: disabled"
  else
    local err_msg
    err_msg="$(echo "${resp}" | jq -r '.error.message // "unknown error"' 2>/dev/null || echo "unavailable")"
    echo "Proof History: error (${err_msg})"
  fi
}

run_proofs_init() {
  check_binary "${RETH_BIN}" "cargo build --release --bin morph-reth"
  if [[ ! -d "${RETH_DATA_DIR}/db" ]]; then
    echo "ERROR: Chain database not found at ${RETH_DATA_DIR}/db."
    echo "Sync the node first, or run: $(rel_path "${SCRIPT_DIR}")/start-all.sh ${MORPH_NETWORK} --proofs-history"
    return 1
  fi

  local init_args=(
    proofs init
    --chain "${MORPH_CHAIN}"
    --datadir "${RETH_DATA_DIR}"
  )
  if [[ "${PROOFS_HISTORY_STORAGE_PATH}" != "${RETH_DATA_DIR}/historical-proofs" ]]; then
    init_args+=(--proofs-history.storage-path "${PROOFS_HISTORY_STORAGE_PATH}")
  fi

  echo "Initializing proof history (${MORPH_NETWORK}) at ${PROOFS_HISTORY_STORAGE_PATH}..."
  "${RETH_BIN}" "${init_args[@]}"
}

rel_path() {
  local path="$1"
  echo "${path#./}"
}
