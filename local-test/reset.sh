#!/usr/bin/env bash

set -euo pipefail

# shellcheck disable=SC1091
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/common.sh"
cd "${REPO_ROOT}"

assume_yes=0
if [[ "${1:-}" == "--yes" ]]; then
  assume_yes=1
fi

echo "=========================================="
echo "Reset local sync state (${MORPH_NETWORK}: morph-reth + node)"
echo "=========================================="
echo
echo "This will remove:"
echo "  - ${RETH_DATA_DIR}/db"
echo "  - ${RETH_DATA_DIR}/rocksdb"
echo "  - ${RETH_DATA_DIR}/static_files"
echo "  - ${RETH_DATA_DIR}/exex"
echo "  - ${RETH_DATA_DIR}/morph"
echo "  - ${RETH_DATA_DIR}/historical-proofs"
if [[ "${PROOFS_HISTORY_STORAGE_PATH}" != "${RETH_DATA_DIR}/historical-proofs" ]]; then
  echo "  - ${PROOFS_HISTORY_STORAGE_PATH}"
fi
echo "  - ${NODE_HOME}/data"
echo
echo "This keeps:"
echo "  - ${NODE_HOME}/config (genesis/keys)"
echo "  - ${RETH_DATA_DIR}/discovery-secret and ${RETH_DATA_DIR}/reth.toml"
echo "  - log files"
echo

if [[ ${assume_yes} -ne 1 ]]; then
  read -r -p "Continue? [y/N] " confirm
  if [[ "${confirm}" != "y" && "${confirm}" != "Y" ]]; then
    echo "Cancelled."
    exit 0
  fi
fi

"${SCRIPT_DIR}/stop-all.sh" || true

rm -rf \
  "${RETH_DATA_DIR}/db" \
  "${RETH_DATA_DIR}/rocksdb" \
  "${RETH_DATA_DIR}/static_files" \
  "${RETH_DATA_DIR}/exex" \
  "${RETH_DATA_DIR}/morph" \
  "${RETH_DATA_DIR}/historical-proofs" \
  "${RETH_DATA_DIR}/.proofs-init.lock" \
  "${PROOFS_HISTORY_STORAGE_PATH}" \
  "${NODE_HOME}/data"
mkdir -p "${RETH_DATA_DIR}" "${NODE_HOME}/data"

cat > "${NODE_HOME}/data/priv_validator_state.json" <<'EOF'
{"height":"0","round":0,"step":0}
EOF
cleanup_runtime_logs

echo
echo "Reset finished."
echo "Next steps:"
echo "  1) $(rel_path "${SCRIPT_DIR}")/prepare.sh"
echo "  2) $(rel_path "${SCRIPT_DIR}")/start-all.sh"
