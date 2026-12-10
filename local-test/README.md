# Local Test Scripts

Scripts for running a morph-reth + morphnode full node locally, supporting both **mainnet** and **Hoodi testnet**.

## Prerequisites

- **morph-reth**: `cargo build --release --bin morph-reth`
- **morphnode**: `cd ../morph/node && make build`
- **pm2**: `npm install -g pm2`
- **jq**, **curl**, **unzip**

## Quick Start

```bash
# Mainnet (default)
./local-test/start-all.sh

# Hoodi testnet
./local-test/start-all.sh hoodi

# With historical proofs enabled (auto-syncs to tip -> stops -> proofs init -> restarts with --proofs-history)
./local-test/start-all.sh hoodi --proofs-history

# Same, but run the sync-wait + init + restart handoff in the background via pm2
./local-test/start-all.sh hoodi --proofs-history --background

# Already have a synced DB / snapshot and want to init immediately without waiting for tip sync
./local-test/start-all.sh hoodi --proofs-history --init-now
```

All scripts accept an optional network argument (`mainnet` or `hoodi`). If omitted, defaults to `mainnet`.

## Scripts

| Script | Description |
|--------|-------------|
| `start-all.sh [network] [options]` | Prepare config, start morph-reth, wait for RPC, start morphnode; supports `--proofs-history`, `--init-now`, `--background` |
| `stop-all.sh [network]` | Stop proofs bootstrapper (if running), morphnode, and morph-reth |
| `status.sh [network]` | Show process status, RPC info, proof-history window (`debug_proofsSyncStatus`), and morphnode sync progress |
| `reset.sh [network] [--yes]` | Wipe chain data (keeps config/keys), requires confirmation |
| `prepare.sh [network]` | Download config bundle and generate JWT secret if missing |
| `proofs-init.sh [network] [--wait] [--restart]` | Safely stop services, run `morph-reth proofs init`, and optionally wait for tip sync / restart with `--proofs-history` |
| `reth-start.sh [network] [--proofs-history]` | Start morph-reth only (auto-runs `proofs init` when `--proofs-history` is set and chain DB exists) |
| `reth-stop.sh [network]` | Stop morph-reth only |
| `node-start.sh [network]` | Start morphnode only |
| `node-stop.sh [network]` | Stop morphnode only |

## Historical Proofs Workflow

When running with `--proofs-history` (or `PROOFS_HISTORY=1`), `start-all.sh` automatically handles the multi-step lifecycle:

- **Already initialized**: verifies the proof DB idempotently and launches `morph-reth` directly with `--proofs-history`.
- **Uninitialized (default)**: starts `morph-reth` (without `--proofs-history`) and `morphnode`, waits until `morph-reth` reports `eth_syncing=false` and a fresh head block (`head_age <= PROOFS_HISTORY_MAX_HEAD_AGE_SECS`; post-sequencer-upgrade Tendermint `/status` keeps `catching_up=true` so it is only used as a fallback when `PROOFS_HISTORY_MAX_HEAD_AGE_SECS=0`), cleanly stops both services so MDBX flushes pending blocks, runs `morph-reth proofs init`, and restarts both services with `--proofs-history`.
  - Press `Ctrl+C` safely during the foreground wait — `morph-reth` and `morph-node` keep syncing in pm2, and re-running `start-all.sh [network] --proofs-history` resumes waiting.
  - Pass `--background` (or `PROOFS_HISTORY_BOOTSTRAP_BG=1`) to run the wait/init/restart handoff as a one-shot `morph-proofs-bootstrap` pm2 task (`pm2 logs morph-proofs-bootstrap`). Re-running `start-all.sh --proofs-history --background` refreshes any waiting bootstrap task (without interrupting an active `proofs init`).
- **Uninitialized with `--init-now`** (or `PROOFS_HISTORY_WAIT_SYNC=0`): skips sync waiting and immediately runs `morph-reth proofs init` against the existing local DB (useful after restoring a synced snapshot).

## Data Directory Layout

Each network gets its own isolated data directory:

```
local-test/
  jwt-secret.txt              # Shared JWT secret (auto-generated)
  mainnet/
    reth-data/                 # morph-reth chain database
    node-data/config/          # genesis.json, config.toml, keys
    node-data/data/            # Tendermint state
    reth.log, node.log
  hoodi/
    reth-data/
    node-data/config/
    node-data/data/
    reth.log, node.log
```

Switching networks does not require a reset — data is fully isolated.

## Configuration

All defaults can be overridden via environment variables. Common ones:

| Variable | Default | Description |
|----------|---------|-------------|
| `MORPH_NETWORK` | `mainnet` | Network selection (`mainnet` or `hoodi`) |
| `RETH_BIN` | `./target/release/morph-reth` | Path to morph-reth binary |
| `MORPHNODE_BIN` | `../morph/node/build/bin/morphnode` | Path to morphnode binary |
| `RETH_HTTP_PORT` | `8545` | HTTP RPC port |
| `RETH_AUTHRPC_PORT` | `8551` | Engine API auth RPC port |
| `MORPH_NODE_L1_RPC` | *(per-network default)* | L1 Ethereum execution RPC endpoint |
| `MORPH_NODE_L1_BEACON_RPC` | *(per-network default)* | L1 Ethereum beacon (blob) RPC endpoint — required for L1 derivation |
| `MORPH_NODE_RPC_URL` | `http://127.0.0.1:26657` | Local morphnode Tendermint RPC URL used by `status.sh` and sync waiting |
| `PROOFS_HISTORY` | `0` | Set to `1` (or pass `--proofs-history`) to enable historical proofs |
| `PROOFS_HISTORY_STORAGE_PATH` | `${RETH_DATA_DIR}/historical-proofs` | Override historical proof MDBX directory |
| `PROOFS_HISTORY_WINDOW` | *(morph-reth default: 604800)* | Optional `--proofs-history.window` override |
| `PROOFS_HISTORY_VERIFICATION_INTERVAL` | *(morph-reth default: 0)* | Optional `--proofs-history.verification-interval` override |
| `PROOFS_HISTORY_MAX_MULTI_PROOF_TARGETS` | *(morph-reth default: 256)* | Optional `--proofs-history.max-multi-proof-targets` override |
| `PROOFS_HISTORY_WAIT_SYNC` | `1` | Set to `0` (or pass `--init-now`) to run `proofs init` immediately on an existing DB without waiting for tip sync |
| `PROOFS_HISTORY_BOOTSTRAP_BG` | `0` | Set to `1` (or pass `--background`) to run sync-wait + init + restart in pm2 (`morph-proofs-bootstrap`) |
| `PROOFS_HISTORY_SYNC_POLL_SECS` | `30` | Polling interval in seconds while waiting for chain tip sync |
| `PROOFS_HISTORY_MAX_HEAD_AGE_SECS` | `120` | Max age in seconds of `morph-reth`'s latest block before treating the node as synced (`0` disables the age check) |
| `RETH_EXTRA_FLAGS` | *(empty)* | Extra CLI flags appended to `morph-reth node` |
| `PM2_KILL_TIMEOUT_MS` | `30000` | Graceful shutdown wait (ms) before pm2 sends `SIGKILL` |

Example with overrides:

```bash
RETH_HTTP_PORT=9545 ./local-test/start-all.sh hoodi
```

> **Note**: Morph bootnodes are hardcoded in the chainspec — no need to pass `--bootnodes` manually.

## Monitoring

```bash
pm2 list                    # Process status
pm2 logs                    # All logs (live)
pm2 logs morph-reth         # morph-reth logs only
pm2 logs morph-node         # morphnode logs only
pm2 monit                   # Real-time resource monitoring
./local-test/status.sh      # RPC status + morphnode sync info
```

## Reset

To wipe chain data and start syncing from scratch:

```bash
./local-test/reset.sh                # Reset mainnet (interactive)
./local-test/reset.sh hoodi --yes    # Reset hoodi (no confirmation)
```

This removes reth's canonical DB, RocksDB history indices, static files, ExEx state, Morph reference index state, historical proof MDBX state, and `node-data/data/` for the specified network. Config files (genesis, keys), `reth.toml`, discovery secrets, and logs are preserved.

## Storage & engine tuning

- **Storage V2 is reth's default from v2.0.0.** Hot/cold layout: MDBX for state/trie, RocksDB for history indices, static files for changesets. V1 and V2 databases are **not interchangeable** — upgrading from a V1 data directory requires a full re-sync via `reset.sh`.

- `reth-start.sh` passes `--engine.persistence-threshold 256` / `--engine.memory-block-buffer-target 16` / `--engine.persistence-backpressure-threshold 512` (upstream defaults are 8 / 4 / 16). These batch MDBX writes so they do not compete with the morphnode Tendermint LevelDB fsyncs when both run on the same host.

  - **Backpressure semantics**: the engine stops executing new payloads once `canonical_tip - last_persisted_block` exceeds the backpressure threshold. We raised it to 512 to absorb fsync spikes; reth enforces that it must be `>` `--engine.persistence-threshold`.
  - **When to revert**: if morphnode is moved to a separate host (or its fsyncs no longer contend with reth), these flags can be dropped back to defaults.
