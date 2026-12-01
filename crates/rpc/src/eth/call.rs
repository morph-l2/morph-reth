//! Morph `eth_call` / `eth_estimateGas` / `eth_simulateV1` overrides.
//!
//! - [`EstimateCall::estimate_gas_at`] replaces `MorphEvmConfig::evm_env`'s
//!   `tx_gas_limit_cap = Some(header.gas_limit())` with `--rpc.gascap` (`0` =
//!   unlimited) before delegating to upstream [`EstimateCall::estimate_gas_with`].
//!   This both lets `blockOverrides.gasLimit` values above `header.gas_limit()`
//!   take effect and clamps all estimation paths (zero-priced, ETH-paid,
//!   token-paid, explicit `gas`, and diagnostic retries) to `call_gas_limit()`.
//! - [`Call::caller_gas_allowance`] is overridden so `eth_estimateGas` caps
//!   gas by `balance − value − l1_fee` (ETH path) or a token-denominated limit
//!   (MorphTx `fee_token_id > 0`, see `token_gas_allowance`), clamped to
//!   `call_gas_limit()` when non-zero. `eth_call` and sibling call/trace RPCs
//!   (`eth_callMany`, `eth_createAccessList`, `debug_traceCall*`,
//!   `trace_call*`) are detected via `cfg_env.disable_block_gas_limit = true`
//!   and skip the L1-fee extension: fee-token callers start from `u64::MAX`
//!   (since they may hold zero ETH) while ETH callers delegate to the upstream
//!   balance allowance, and both are clamped to `call_gas_limit()` when
//!   non-zero (backporting `paradigmxyz/reth#27586` so `--rpc.gascap` holds
//!   even under `blockOverrides.gasLimit`).
//! - [`EthCall::simulate_v1`] is overridden so `eth_simulateV1` prices Morph's
//!   L1 data fee like upstream does for L2s: `validation: false` calls run in an
//!   empty envelope that carries no L1 fee, while [`morph_evm::MorphBlockExecutor`]
//!   encodes `validation: true` calls with a full-size placeholder signature so
//!   they pay the L1 fee of a real transaction. Calls that combine Morph fields
//!   with legacy `gasPrice` are normalized first, and per-block execution is
//!   delegated to upstream [`simulate::execute_transactions`].

use crate::eth::{MorphEthApi, MorphNodeCore, transaction::normalize_simulate_call};
use crate::{MorphEthApiError, MorphTransactionRequest};
use alloy_consensus::BlockHeader;
use alloy_evm::{
    call::{CallError, caller_gas_allowance as upstream_caller_gas_allowance},
    overrides::{OverrideBlockHashes, apply_block_overrides, apply_state_overrides},
};
use alloy_primitives::{Address, B256, Bytes, U256, U512};
use alloy_rpc_types_eth::{
    BlockId,
    simulate::{SimBlock, SimulatePayload, SimulatedBlock},
    state::{EvmOverrides, StateOverride},
};
use morph_chainspec::{MorphChainSpec, MorphHardforks};
use morph_revm::{L1BlockInfo, MorphEvmEnv, MorphTxExt, TokenFeeInfo, TokenRegistryEntry};
use reth_chainspec::EthChainSpec;
use reth_errors::RethError;
use reth_evm::{
    ConfigureEvm, Evm, EvmEnvFor, TxEnvFor,
    env::BlockEnvironment,
    execute::{BlockBuilder, BlockBuilderOutcome, BlockExecutor},
};
use reth_provider::ChainSpecProvider;
use reth_revm::{database::StateProviderDatabase, db::State};
use reth_rpc_convert::{RpcConvert, RpcTxReq};
use reth_rpc_eth_api::{
    EthApiTypes, RpcBlock, RpcNodeCore, RpcTypes,
    helpers::{
        Call, EthCall, LoadBlock, LoadPendingBlock, LoadState, SpawnBlocking,
        call::SimulatedBlocksResult, estimate::EstimateCall,
    },
};
use reth_rpc_eth_types::{
    EthApiError,
    error::{AsEthApiError, FromEthApiError},
    simulate::{self, EthSimulateError},
};
use reth_storage_api::StateProvider;
use revm::{
    Database,
    bytecode::Bytecode,
    context::{Block, Transaction as RevmTransaction, result::EVMError},
    context_interface::{Cfg, result::ExecutionResult},
    database_interface::DBErrorMarker,
    state::AccountInfo,
};
use revm_inspectors::transfer::TransferInspector;
use std::{borrow::Cow, collections::BTreeMap};

/// Wrapper turning any [`EthApiError`] produced by an RPC database into a
/// `revm::database_interface::DBErrorMarker` error for `alloy_evm::Database`.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
struct EthApiDbError(EthApiError);

impl DBErrorMarker for EthApiDbError {}

/// Bridges `revm::Database<Error: Into<EthApiError>>` (which lacks `Debug` and
/// `DBErrorMarker`) to `alloy_evm::Database` so `TokenRegistryEntry::load_for_caller`
/// can execute call-mode `balanceOf` directly against the RPC state DB.
struct EthApiDbAdapter<'a, DB>(&'a mut DB);

impl<DB> core::fmt::Debug for EthApiDbAdapter<'_, DB> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("EthApiDbAdapter").finish_non_exhaustive()
    }
}

impl<DB> Database for EthApiDbAdapter<'_, DB>
where
    DB: Database,
    DB::Error: Into<EthApiError>,
{
    type Error = EthApiDbError;

    fn basic(&mut self, address: Address) -> Result<Option<AccountInfo>, Self::Error> {
        self.0.basic(address).map_err(|e| EthApiDbError(e.into()))
    }

    fn code_by_hash(&mut self, code_hash: B256) -> Result<Bytecode, Self::Error> {
        self.0
            .code_by_hash(code_hash)
            .map_err(|e| EthApiDbError(e.into()))
    }

    fn storage(&mut self, address: Address, index: U256) -> Result<U256, Self::Error> {
        self.0
            .storage(address, index)
            .map_err(|e| EthApiDbError(e.into()))
    }

    fn block_hash(&mut self, number: u64) -> Result<B256, Self::Error> {
        self.0
            .block_hash(number)
            .map_err(|e| EthApiDbError(e.into()))
    }
}

impl<N, Rpc> EthCall for MorphEthApi<N, Rpc>
where
    N: MorphNodeCore,
    N::Provider: ChainSpecProvider<ChainSpec = MorphChainSpec>,
    Rpc:
        reth_rpc_convert::RpcConvert<Primitives = N::Primitives, Error = EthApiError, Evm = N::Evm>,
    Rpc::Network: RpcTypes<TransactionRequest = MorphTransactionRequest>,
    MorphEthApiError: reth_rpc_eth_types::error::FromEvmError<N::Evm>,
{
    async fn simulate_v1(
        &self,
        payload: SimulatePayload<RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>>,
        block: Option<BlockId>,
    ) -> SimulatedBlocksResult<Self::NetworkTypes, Self::Error> {
        if payload.block_state_calls.len() > self.max_simulate_blocks() as usize {
            return Err(EthApiError::other(EthSimulateError::TooManyBlocks).into());
        }

        let block = block.unwrap_or_default();

        let SimulatePayload {
            block_state_calls,
            trace_transfers,
            validation,
            return_full_transactions,
        } = payload;

        if block_state_calls.is_empty() {
            return Err(EthApiError::InvalidParams(String::from("calls are empty.")).into());
        }

        let _permit = self
            .acquire_owned_blocking_io()
            .await
            .map_err(|_| EthApiError::InternalEthError)?;

        let base_block = self
            .recovered_block(block)
            .await?
            .ok_or_else(|| EthApiError::other(EthSimulateError::BlockNotFound { block }))?;
        let parent = base_block.sealed_header().clone();
        let max_simulate_blocks = self.max_simulate_blocks();

        self.spawn_with_state_at_block(block, move |this, db| {
            let state_provider = db.database.0.0;
            let mut db = State::builder()
                .with_database(StateProviderDatabase::new(&state_provider))
                .with_bundle_update()
                .build();
            let mut parent = parent;

            let chain_id = this.provider().chain_spec().chain_id();

            let block_state_calls = simulate::sanitize_chain(
                block_state_calls,
                &parent,
                chain_id,
                max_simulate_blocks,
            )?;

            let mut blocks: Vec<SimulatedBlock<RpcBlock<Self::NetworkTypes>>> =
                Vec::with_capacity(block_state_calls.len());

            let call_gas_limit = this.call_gas_limit();
            let mut remaining_call_gas_limit = (call_gas_limit > 0).then_some(call_gas_limit);

            for block in block_state_calls {
                let SimBlock {
                    block_overrides,
                    state_overrides,
                    calls,
                } = block;
                let calls = calls
                    .into_iter()
                    .map(normalize_simulate_call)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(Self::Error::from_eth_err)?;

                let attributes = this
                    .pending_env_builder()
                    .pending_env_attributes(&parent, block_overrides.as_ref())
                    .map_err(Self::Error::from_eth_err)?;

                let mut evm_env = this
                    .evm_config()
                    .next_evm_env(&parent, &attributes)
                    .map_err(RethError::other)
                    .map_err(Self::Error::from_eth_err)?;

                // Always disable EIP-3607 and relax `tx_gas_limit_cap` for simulated blocks.
                evm_env.cfg_env.disable_eip3607 = true;
                evm_env.cfg_env.tx_gas_limit_cap = Some(u64::MAX);

                // Fee charging stays on in both modes, as upstream: `validation: false` keeps the
                // balance check for `value` and charges an explicit gas price. Its calls run in
                // the empty envelope upstream uses to mean "no L1 cost", which the Morph handler
                // prices at zero L1 data fee; `validation: true` calls get a placeholder-signature
                // encoding from `MorphBlockExecutor` and pay the L1 fee of a real transaction.
                if !validation {
                    evm_env.cfg_env.disable_nonce_check = true;
                    evm_env.cfg_env.disable_base_fee = true;
                    evm_env.block_env.inner_mut().basefee = 0;
                }

                // Spec default MixDigest is zero-initialized unless overridden below.
                evm_env.block_env.inner_mut().prevrandao = Some(B256::ZERO);

                if let Some(block_overrides) = block_overrides {
                    if let Some(gas_limit_override) = block_overrides.gas_limit
                        && gas_limit_override > evm_env.block_env.gas_limit()
                        && gas_limit_override > this.call_gas_limit()
                    {
                        return Err(EthApiError::other(EthSimulateError::GasLimitReached).into());
                    }
                    apply_block_overrides(block_overrides, &mut db, evm_env.block_env.inner_mut());
                }
                if let Some(ref state_overrides) = state_overrides {
                    apply_state_overrides(state_overrides.clone(), &mut db)
                        .map_err(Self::Error::from_eth_err)?;
                }

                let chain_id = evm_env.cfg_env.chain_id;
                let ctx = this
                    .evm_config()
                    .context_for_next_block(&parent, attributes)
                    .map_err(RethError::other)
                    .map_err(Self::Error::from_eth_err)?;

                let compute_state_root = this.compute_state_root_for_eth_simulate();
                let (result, results) = if trace_transfers {
                    let inspector = TransferInspector::new(false).with_logs(true);
                    let evm = this
                        .evm_config()
                        .evm_with_env_and_inspector(&mut db, evm_env, inspector);
                    execute_simulated_block(
                        this.evm_config().create_block_builder(evm, &parent, ctx),
                        &state_provider,
                        state_overrides.as_ref(),
                        calls,
                        &mut remaining_call_gas_limit,
                        chain_id,
                        compute_state_root,
                        this.converter(),
                    )?
                } else {
                    let evm = this.evm_config().evm_with_env(&mut db, evm_env);
                    execute_simulated_block(
                        this.evm_config().create_block_builder(evm, &parent, ctx),
                        &state_provider,
                        state_overrides.as_ref(),
                        calls,
                        &mut remaining_call_gas_limit,
                        chain_id,
                        compute_state_root,
                        this.converter(),
                    )?
                };

                let simulated_header = result.block.clone_sealed_header();
                db.override_block_hashes(BTreeMap::from([(
                    simulated_header.number(),
                    simulated_header.hash(),
                )]));
                parent = simulated_header;

                let block = simulate::build_simulated_block::<Self::Error, _>(
                    result.block,
                    results,
                    return_full_transactions.into(),
                    this.converter(),
                )?;

                blocks.push(block);
            }

            Ok(blocks)
        })
        .await
    }
}

/// Applies precompile overrides and delegates block transaction execution to upstream
/// [`simulate::execute_transactions`], mapping simulate errors uniformly across both
/// `trace_transfers` and non-tracing EVM builders.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn execute_simulated_block<S, T>(
    mut builder: S,
    state_provider: impl StateProvider,
    state_overrides: Option<&StateOverride>,
    calls: Vec<RpcTxReq<T::Network>>,
    remaining_call_gas_limit: &mut Option<u64>,
    chain_id: u64,
    compute_state_root: bool,
    converter: &T,
) -> Result<
    (
        BlockBuilderOutcome<S::Primitives>,
        Vec<ExecutionResult<<<S::Executor as BlockExecutor>::Evm as Evm>::HaltReason>>,
    ),
    MorphEthApiError,
>
where
    S: BlockBuilder<
        Executor: BlockExecutor<
            Evm: Evm<
                DB: Database<Error: Into<EthApiError>>,
                Precompiles = alloy_evm::precompiles::PrecompilesMap,
            >,
        >,
    >,
    T: RpcConvert<Primitives = S::Primitives>,
{
    if let Some(state_overrides) = state_overrides {
        simulate::apply_precompile_overrides(state_overrides, builder.evm_mut().precompiles_mut())
            .map_err(|e| MorphEthApiError::from_eth_err(EthApiError::other(e)))?;
    }

    simulate::execute_transactions(
        builder,
        state_provider,
        calls,
        remaining_call_gas_limit,
        chain_id,
        compute_state_root,
        converter,
    )
    .map_err(|e| match e.as_simulate_error() {
        Some(sim_err) => MorphEthApiError::from_eth_err(EthApiError::other(sim_err)),
        None => MorphEthApiError::from_eth_err(e),
    })
}

impl<N, Rpc> EstimateCall for MorphEthApi<N, Rpc>
where
    N: MorphNodeCore,
    N::Provider: ChainSpecProvider<ChainSpec = MorphChainSpec>,
    Rpc:
        reth_rpc_convert::RpcConvert<Primitives = N::Primitives, Error = EthApiError, Evm = N::Evm>,
    MorphEthApiError: reth_rpc_eth_types::error::FromEvmError<N::Evm>,
{
    async fn estimate_gas_at(
        &self,
        request: RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>,
        at: BlockId,
        overrides: EvmOverrides,
    ) -> Result<U256, Self::Error>
    where
        Self: LoadPendingBlock,
    {
        let (mut evm_env, at) = self.evm_env_at(at).await?;
        // Morph does not enforce EIP-7825's 2^24 cap; `MorphEvmConfig::evm_env` seeds
        // `tx_gas_limit_cap = Some(header.gas_limit())` to neutralize Osaka's cap during
        // block execution. Replacing it with `--rpc.gascap` (`0` = unlimited) lets
        // `blockOverrides.gasLimit` above the header limit take effect while upstream
        // `estimate_gas_with` clamps all estimation paths to `call_gas_limit()`.
        let gas_cap = self.eth_api().gas_cap();
        evm_env.cfg_env.tx_gas_limit_cap = Some(if gas_cap == 0 { u64::MAX } else { gas_cap });

        self.spawn_blocking_io_fut(async move |this| {
            let state = this.state_at_block_id(at).await?;
            EstimateCall::estimate_gas_with(&this, evm_env, request, state, overrides)
        })
        .await
    }
}

impl<N, Rpc> Call for MorphEthApi<N, Rpc>
where
    N: MorphNodeCore,
    N::Provider: ChainSpecProvider<ChainSpec = MorphChainSpec>,
    Rpc:
        reth_rpc_convert::RpcConvert<Primitives = N::Primitives, Error = EthApiError, Evm = N::Evm>,
    MorphEthApiError: reth_rpc_eth_types::error::FromEvmError<N::Evm>,
{
    fn call_gas_limit(&self) -> u64 {
        self.eth_api().gas_cap()
    }

    fn max_simulate_blocks(&self) -> u64 {
        self.eth_api().max_simulate_blocks()
    }

    fn compute_state_root_for_eth_simulate(&self) -> bool {
        self.eth_api().compute_state_root_for_eth_simulate()
    }

    fn evm_memory_limit(&self) -> u64 {
        self.eth_api().evm_memory_limit()
    }

    fn caller_gas_allowance(
        &self,
        mut db: impl Database<Error: Into<EthApiError>>,
        evm_env: &EvmEnvFor<<Self as RpcNodeCore>::Evm>,
        tx_env: &TxEnvFor<<Self as RpcNodeCore>::Evm>,
    ) -> Result<u64, <Self as EthApiTypes>::Error> {
        // `eth_call` and sibling call/trace RPCs (`eth_callMany`,
        // `eth_createAccessList`, `debug_traceCall*`, `trace_call*`) reach
        // here via `prepare_call_env`, which sets
        // `cfg_env.disable_block_gas_limit = true`: no L1-fee cap.
        //
        // Token-fee callers can legitimately hold zero ETH, so start from
        // `u64::MAX` instead of the ETH balance cap. In both modes, clamp to
        // `call_gas_limit()` when non-zero (`0` means uncapped) so
        // `prepare_call_env`'s `cap.min(block_env.gas_limit())` cannot exceed
        // `--rpc.gascap` via `blockOverrides.gasLimit` or a block gas limit
        // above `--rpc.gascap` (backporting `paradigmxyz/reth#27586`).
        if evm_env.cfg_env.disable_block_gas_limit {
            let allowance = if tx_env.fee_token_id.is_some_and(|id| id > 0) {
                u64::MAX
            } else {
                upstream_caller_gas_allowance(&mut db, tx_env).map_err(|e| match e {
                    CallError::Database(db_err) => MorphEthApiError::Eth(db_err.into()),
                    CallError::InsufficientFunds(_) => {
                        MorphEthApiError::InsufficientFundsForTransfer
                    }
                })?
            };
            return Ok(cap_call_gas_allowance(allowance, self.call_gas_limit()));
        }

        // eth_estimateGas path.
        let l1_fee = self.estimate_l1_fee(&mut db, evm_env, tx_env)?;

        let allowance = if let Some(fee_token_id) = tx_env.fee_token_id.filter(|id| *id > 0) {
            load_caller_token_gas_allowance(
                &mut db,
                evm_env,
                tx_env.caller(),
                tx_env.value(),
                l1_fee,
                fee_token_id,
                tx_env.fee_limit,
                tx_env.gas_price(),
                self.eth_api().gas_cap(),
            )?
        } else {
            // allowance = (balance − value − l1_fee) / gas_price, done at wei
            // precision so the remainder is not lost across the two
            // subtractions.
            let balance = db
                .basic(tx_env.caller())
                .map_err(|e| MorphEthApiError::Eth(e.into()))?
                .map(|acc| acc.balance)
                .unwrap_or_default();
            let available = balance
                .checked_sub(tx_env.value())
                .ok_or(MorphEthApiError::InsufficientFundsForTransfer)?;
            // Reject at `l1_fee >= available` so the RPC surfaces the real
            // reason rather than a downstream "gas required exceeds allowance 0".
            if l1_fee >= available {
                return Err(MorphEthApiError::InsufficientFundsForL1Fee);
            }
            gas_allowance_from_balance(available - l1_fee, tx_env.gas_price())
        };

        Ok(cap_call_gas_allowance(allowance, self.call_gas_limit()))
    }
}

impl<N, Rpc> MorphEthApi<N, Rpc>
where
    N: MorphNodeCore,
    N::Provider: ChainSpecProvider<ChainSpec = MorphChainSpec>,
    Rpc:
        reth_rpc_convert::RpcConvert<Primitives = N::Primitives, Error = EthApiError, Evm = N::Evm>,
{
    /// Estimate the L1 data fee. Zero for L1 messages.
    fn estimate_l1_fee<DB>(
        &self,
        db: &mut DB,
        evm_env: &EvmEnvFor<<Self as RpcNodeCore>::Evm>,
        tx_env: &TxEnvFor<<Self as RpcNodeCore>::Evm>,
    ) -> Result<U256, EthApiError>
    where
        DB: Database,
        DB::Error: Into<EthApiError>,
    {
        if tx_env.is_l1_msg() {
            return Ok(U256::ZERO);
        }

        let block_number = u64::try_from(evm_env.block_env.inner.number)
            .map_err(|_| EthApiError::InvalidParams("invalid block number".to_string()))?;
        let timestamp = u64::try_from(evm_env.block_env.inner.timestamp)
            .map_err(|_| EthApiError::InvalidParams("invalid block timestamp".to_string()))?;
        let chain_spec = self.provider().chain_spec();
        let hardfork = chain_spec.morph_hardfork_at(block_number, timestamp);

        let rlp_bytes = estimate_l1_fee_rlp_bytes(evm_env, tx_env)?;

        let l1_info = L1BlockInfo::try_fetch(db, hardfork).map_err(|err| {
            EthApiError::InvalidParams(format!("failed to estimate L1 data fee: {err}"))
        })?;

        Ok(l1_info.calculate_tx_l1_cost(&rlp_bytes, hardfork))
    }
}

/// Loads token registry metadata, validates token usability before executing any
/// call-mode `balanceOf`, resolves the caller's token balance via
/// [`TokenRegistryEntry::load_for_caller`], and computes the caller's gas allowance.
///
/// Database errors from registry reads, account reads, or call-mode `balanceOf`
/// execution are propagated as [`MorphEthApiError::Eth`] rather than being masked
/// as [`MorphEthApiError::InvalidFeeToken`].
#[allow(clippy::too_many_arguments)]
fn load_caller_token_gas_allowance<DB>(
    db: &mut DB,
    evm_env: &MorphEvmEnv,
    caller: Address,
    value: U256,
    l1_fee: U256,
    fee_token_id: u16,
    fee_limit: Option<U256>,
    gas_price: u128,
    gas_cap: u64,
) -> Result<u64, MorphEthApiError>
where
    DB: revm::Database,
    DB::Error: Into<EthApiError>,
{
    let mut adapter = EthApiDbAdapter(db);
    let entry = TokenRegistryEntry::load(&mut adapter, fee_token_id)
        .map_err(|EthApiDbError(eth_err)| MorphEthApiError::Eth(eth_err))?
        .ok_or(MorphEthApiError::InvalidFeeToken)?;
    // Reject inactive or misconfigured (`price_ratio == 0` / `scale == 0`) tokens
    // before invoking call-mode `balanceOf`, avoiding an unnecessary EVM execution.
    let entry = entry
        .ensure_usable(fee_token_id)
        .map_err(|_| MorphEthApiError::InvalidFeeToken)?;

    // ETH only needs to cover `value`; gas + L1 fee are paid in tokens.
    // Checking `value` before call-mode `balanceOf` avoids spinning up an EVM
    // when the caller cannot even cover `tx.value`.
    let eth_balance = adapter
        .basic(caller)
        .map_err(|EthApiDbError(eth_err)| MorphEthApiError::Eth(eth_err))?
        .map(|acc| acc.balance)
        .unwrap_or_default();
    if eth_balance < value {
        return Err(MorphEthApiError::InsufficientFundsForTransfer);
    }

    let token_fee_info = entry
        .load_for_caller(&mut adapter, caller, evm_env)
        .map_err(|err| match err {
            EVMError::Database(EthApiDbError(eth_err)) => MorphEthApiError::Eth(eth_err),
            _ => MorphEthApiError::InvalidFeeToken,
        })?;

    token_gas_allowance(
        eth_balance,
        value,
        &token_fee_info,
        l1_fee,
        fee_limit,
        gas_price,
        gas_cap,
    )
}

/// Returns the EIP-2718 bytes used to size L1 data fees during `eth_estimateGas`.
///
/// Upstream `EstimateCall::estimate_gas_with` constructs `tx_env` before clamping its gas limit
/// to `min(tx_gas_limit_cap, block_gas_limit)`. When an oversized `gas` or `blockOverrides.gasLimit`
/// exceeds that effective cap, re-encode with the capped gas limit so L1 fee sizing matches
/// `morph-geth`'s `DoEstimateGas` / `ToMessage(gasCap)`.
fn estimate_l1_fee_rlp_bytes<'a>(
    evm_env: &morph_revm::MorphEvmEnv,
    tx_env: &'a morph_revm::MorphTxEnv,
) -> Result<Cow<'a, Bytes>, EthApiError> {
    let effective_cap = evm_env
        .cfg_env
        .tx_gas_limit_cap()
        .min(evm_env.block_env.gas_limit());
    if tx_env.inner.gas_limit > effective_cap {
        let mut capped = tx_env.clone();
        capped.inner.gas_limit = effective_cap;
        return Ok(Cow::Owned(
            capped.encode_for_l1_fee(evm_env.cfg_env.chain_id),
        ));
    }
    tx_env
        .rlp_bytes
        .as_ref()
        .map(Cow::Borrowed)
        .ok_or_else(|| EthApiError::InvalidParams("missing rlp bytes for l1 fee".to_string()))
}

/// Cap a call or estimation gas ceiling / allowance by the configured RPC gas cap (`--rpc.gascap`).
///
/// Matches upstream `reth` (`paradigmxyz/reth#27586`) and `morph-geth` (`DoEstimateGas`)
/// conventions where `gas_cap == 0` disables the cap (`--rpc.gascap max` maps to `u64::MAX`,
/// which is likewise a no-op under `.min(...)`).
fn cap_call_gas_allowance(allowance: u64, gas_cap: u64) -> u64 {
    if gas_cap == 0 {
        allowance
    } else {
        allowance.min(gas_cap)
    }
}

/// Compute the gas allowance for a MorphTx fee-token caller.
///
/// Pure function over the inputs `load_caller_token_gas_allowance` loads from
/// the database, factored out so the affordability and bounding logic can be
/// unit-tested without an EVM/DB stack.
///
/// The `gas_cap` argument is the per-call RPC ceiling (`EthApiNodeBackend::gas_cap()`),
/// normalized so `0` means unlimited (`u64::MAX`) to match upstream reth. In call mode
/// (`balance_slot.is_none()`), the resulting gas allowance is additionally clamped by
/// `effective_gas_cap` so a call-mode token reporting a huge `balanceOf` cannot bypass
/// an operator-configured `--rpc.gascap`.
fn token_gas_allowance(
    eth_balance: U256,
    value: U256,
    token_fee_info: &TokenFeeInfo,
    l1_fee: U256,
    fee_limit: Option<U256>,
    gas_price: u128,
    gas_cap: u64,
) -> Result<u64, MorphEthApiError> {
    if !token_fee_info.is_active
        || token_fee_info.price_ratio.is_zero()
        || token_fee_info.scale.is_zero()
    {
        return Err(MorphEthApiError::InvalidFeeToken);
    }

    if eth_balance < value {
        return Err(MorphEthApiError::InsufficientFundsForTransfer);
    }

    // Both slot-mode and call-mode carry the caller's resolved token balance
    // (`load_for_caller`), so both use `effective_fee_limit`: `min(balance, fee_limit)`
    // when `fee_limit > 0`, or `balance` when `fee_limit` is omitted / zero.
    let limit = token_fee_info.effective_fee_limit(fee_limit.unwrap_or_default());
    let allowance = gas_allowance_from_token_limit(limit, l1_fee, token_fee_info, gas_price)?;

    if token_fee_info.balance_slot.is_none() {
        let effective_gas_cap = if gas_cap == 0 { u64::MAX } else { gas_cap };
        Ok(allowance.min(effective_gas_cap))
    } else {
        Ok(allowance)
    }
}

/// Convert a token-denominated affordability cap into a gas allowance.
///
/// Computes the exact ETH-space budget `max_eth = floor(limit_token * price_ratio / scale)`
/// (the exact inverse of `ceil((l2_fee + l1_fee) * scale / price_ratio) <= limit_token`),
/// avoiding double-rounding the L1 fee in token space. Returns
/// `InsufficientFundsForL1Fee` when `max_eth < l1_fee` or when a non-zero L1 fee leaves
/// zero ETH for L2 execution gas; when `l1_fee == 0 && max_eth == 0`, returns `Ok(0)`
/// (or `u64::MAX` when `gas_price == 0`) rather than falsely reporting an L1 fee shortfall.
fn gas_allowance_from_token_limit(
    limit_token: U256,
    l1_fee: U256,
    token_info: &TokenFeeInfo,
    gas_price: u128,
) -> Result<u64, MorphEthApiError> {
    let max_eth =
        token_amount_to_eth(limit_token, token_info).ok_or(MorphEthApiError::InvalidFeeToken)?;
    let Some(available_eth) = max_eth.checked_sub(l1_fee) else {
        return Err(MorphEthApiError::InsufficientFundsForL1Fee);
    };
    if available_eth.is_zero() && !l1_fee.is_zero() {
        return Err(MorphEthApiError::InsufficientFundsForL1Fee);
    }
    Ok(gas_allowance_from_balance(available_eth, gas_price))
}

/// `U256 / u128 → u64`, saturating.
fn saturating_div_u128(dividend: U256, divisor: u128) -> u64 {
    if divisor == 0 {
        return 0;
    }
    let quotient = dividend / U256::from(divisor);
    if quotient > U256::from(u64::MAX) {
        u64::MAX
    } else {
        quotient.to::<u64>()
    }
}

/// Balance → gas units. `gas_price == 0` → `u64::MAX`.
fn gas_allowance_from_balance(balance: U256, gas_price: u128) -> u64 {
    if gas_price == 0 {
        return u64::MAX;
    }
    saturating_div_u128(balance, gas_price)
}

/// `eth = floor(token_amount * price_ratio / scale)`. `None` if
/// `price_ratio` or `scale` is zero.
///
/// Floor (not ceil) is deliberate: this is the inverse of the
/// protocol's `eth_to_token_amount`, which ceils to protect the
/// protocol (undercharging loses revenue). An affordability budget
/// must round in the opposite direction — the largest `eth` such
/// that the corresponding token charge still fits the user's
/// balance. With non-1:1 ratios, ceiling here would over-promise a
/// gas budget the user cannot actually settle at execution time.
fn token_amount_to_eth(token_amount: U256, info: &TokenFeeInfo) -> Option<U256> {
    if info.price_ratio.is_zero() || info.scale.is_zero() {
        return None;
    }
    let numerator = U512::from(token_amount) * U512::from(info.price_ratio);
    let quotient = numerator / U512::from(info.scale);
    Some(quotient.saturating_to::<U256>())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `(balance − value − l1_fee) / gas_price`, wei precision.
    /// `balance=15, value=0, l1_fee=6, gas_price=10` → 0 (not 1 from
    /// floor/floor composition).
    #[test]
    fn gas_allowance_subtracts_l1_fee_at_wei_precision() {
        let value = U256::ZERO;
        let l1_fee = U256::from(6u64);
        let gas_price = 10u128;

        let available = U256::from(15u64) - value - l1_fee;
        assert_eq!(gas_allowance_from_balance(available, gas_price), 0);

        let available = U256::from(16u64) - value - l1_fee;
        assert_eq!(gas_allowance_from_balance(available, gas_price), 1);
    }

    #[test]
    fn saturating_div_u128_handles_zero_divisor_and_overflow() {
        assert_eq!(saturating_div_u128(U256::from(100u64), 0), 0);
        assert_eq!(saturating_div_u128(U256::MAX, 1), u64::MAX);
        assert_eq!(saturating_div_u128(U256::from(9u64), 10), 0);
        assert_eq!(saturating_div_u128(U256::from(10u64), 10), 1);
    }

    #[test]
    fn gas_allowance_with_zero_gas_price_returns_u64_max() {
        assert_eq!(
            gas_allowance_from_balance(U256::from(1_000u64), 0),
            u64::MAX
        );
    }

    fn eth_path_allowance(
        balance: U256,
        value: U256,
        l1_fee: U256,
        gas_price: u128,
    ) -> Result<u64, MorphEthApiError> {
        let available = balance
            .checked_sub(value)
            .ok_or(MorphEthApiError::InsufficientFundsForTransfer)?;
        if l1_fee >= available {
            return Err(MorphEthApiError::InsufficientFundsForL1Fee);
        }
        Ok(gas_allowance_from_balance(available - l1_fee, gas_price))
    }

    #[test]
    fn eth_path_l1_fee_equal_to_available_errors_early() {
        let err = eth_path_allowance(U256::from(10u64), U256::ZERO, U256::from(10u64), 1)
            .expect_err("l1_fee == available must reject");
        assert!(matches!(err, MorphEthApiError::InsufficientFundsForL1Fee));
    }

    #[test]
    fn eth_path_one_wei_above_l1_fee_yields_positive_allowance() {
        let allowance = eth_path_allowance(U256::from(11u64), U256::ZERO, U256::from(10u64), 1)
            .expect("l1_fee < available must succeed");
        assert_eq!(allowance, 1);
    }

    #[test]
    fn eth_path_value_exceeds_balance_errors_before_l1_fee_check() {
        let err = eth_path_allowance(U256::from(5u64), U256::from(10u64), U256::ZERO, 1)
            .expect_err("value > balance must reject");
        assert!(matches!(
            err,
            MorphEthApiError::InsufficientFundsForTransfer
        ));
    }

    /// Build an active 1:1 token (`scale == price_ratio == 1`) so token math
    /// is identity and the test focuses on the limit-selection branches.
    fn token_1to1(balance_slot: Option<U256>, balance: U256) -> TokenFeeInfo {
        TokenFeeInfo {
            token_address: alloy_primitives::Address::ZERO,
            is_active: true,
            decimals: 18,
            price_ratio: U256::from(1u64),
            scale: U256::from(1u64),
            caller: alloy_primitives::Address::ZERO,
            balance,
            balance_slot,
        }
    }

    /// EVM-call mode with a user-supplied `fee_limit` bounded by `balanceOf(caller)`
    /// must return the remaining-budget gas, never `u64::MAX`.
    #[test]
    fn token_evm_call_mode_with_fee_limit_uses_user_budget() {
        let token = token_1to1(None, U256::from(1_000u64));
        let allowance = token_gas_allowance(
            /* eth_balance */ U256::from(1u64),
            /* value */ U256::ZERO,
            &token,
            /* l1_fee */ U256::from(10u64),
            /* fee_limit */ Some(U256::from(110u64)),
            /* gas_price */ 1,
            /* gas_cap */ 50_000_000,
        )
        .expect("fee_limit and balance cover L1 fee with 100 wei to spare");
        // (min(1000, 110) - 10) / 1 = 100 gas
        assert_eq!(allowance, 100);
    }

    /// EVM-call mode with zero caller balance cannot bypass affordability by
    /// specifying a large `fee_limit`.
    #[test]
    fn token_evm_call_mode_zero_balance_rejects_even_with_large_fee_limit() {
        let token = token_1to1(None, U256::ZERO);
        let err = token_gas_allowance(
            U256::ZERO,
            U256::ZERO,
            &token,
            /* l1_fee */ U256::from(10u64),
            /* fee_limit */ Some(U256::from(10_000u64)),
            1,
            50_000_000,
        )
        .expect_err("zero balance cannot cover non-zero L1 fee");
        assert!(matches!(err, MorphEthApiError::InsufficientFundsForL1Fee));
    }

    /// EVM-call mode + `fee_limit` ≤ L1 fee: surface `InsufficientFundsForL1Fee`
    /// rather than silently capping at zero.
    #[test]
    fn token_evm_call_mode_l1_fee_swallows_limit_returns_clear_error() {
        let token = token_1to1(None, U256::from(1_000u64));
        let err = token_gas_allowance(
            U256::ZERO,
            U256::ZERO,
            &token,
            /* l1_fee */ U256::from(100u64),
            /* fee_limit */ Some(U256::from(50u64)),
            1,
            50_000_000,
        )
        .expect_err("fee_limit cannot cover L1 fee");
        assert!(matches!(err, MorphEthApiError::InsufficientFundsForL1Fee));
    }

    /// EVM-call mode without a `fee_limit` uses the resolved token balance and
    /// still clamps to the per-call `gas_cap` (never `u64::MAX`).
    #[test]
    fn token_evm_call_mode_without_fee_limit_uses_balance_and_clamps_to_gas_cap() {
        let cap = 5_000_000u64;

        // Large resolved balance with no fee_limit clamps to `gas_cap`.
        let rich_token = token_1to1(None, U256::from(100_000_000u64));
        let allowance = token_gas_allowance(
            U256::ZERO,
            U256::ZERO,
            &rich_token,
            /* l1_fee */ U256::from(123u64),
            /* fee_limit */ None,
            1,
            cap,
        )
        .expect("large balance without fee_limit must clamp to gas_cap");
        assert_eq!(allowance, cap, "must equal gas_cap, not u64::MAX");

        // Explicit Some(0) behaves identically to None (whole balance, clamped to gas_cap).
        let allowance = token_gas_allowance(
            U256::ZERO,
            U256::ZERO,
            &rich_token,
            U256::from(123u64),
            Some(U256::ZERO),
            1,
            cap,
        )
        .expect("Some(0) fee_limit must use whole balance clamped to gas_cap");
        assert_eq!(allowance, cap);

        // Smaller resolved balance caps below `gas_cap`.
        let small_token = token_1to1(None, U256::from(500u64));
        let allowance = token_gas_allowance(
            U256::ZERO,
            U256::ZERO,
            &small_token,
            U256::from(123u64),
            None,
            1,
            cap,
        )
        .expect("balance of 500 covers L1 fee 123");
        assert_eq!(allowance, 377);
    }

    /// Slot-mode regression: `min(balance, fee_limit)` budget; gas_cap unused.
    #[test]
    fn token_slot_mode_caps_by_min_of_balance_and_fee_limit() {
        let token = token_1to1(
            Some(U256::from(42u64)),
            /* balance */ U256::from(1_000u64),
        );

        // fee_limit < balance → fee_limit binds.
        let allowance = token_gas_allowance(
            U256::ZERO,
            U256::ZERO,
            &token,
            /* l1_fee */ U256::from(50u64),
            /* fee_limit */ Some(U256::from(500u64)),
            /* gas_price */ 1,
            /* gas_cap (must NOT leak in) */ 9_999,
        )
        .expect("balance covers L1 fee");
        // (500 - 50) / 1 = 450
        assert_eq!(allowance, 450);

        // fee_limit > balance → balance binds.
        let allowance = token_gas_allowance(
            U256::ZERO,
            U256::ZERO,
            &token,
            U256::from(50u64),
            Some(U256::from(10_000u64)),
            1,
            9_999,
        )
        .expect("balance covers L1 fee");
        // (1000 - 50) / 1 = 950
        assert_eq!(allowance, 950);

        // No fee_limit → balance binds.
        let allowance = token_gas_allowance(
            U256::ZERO,
            U256::ZERO,
            &token,
            U256::from(50u64),
            None,
            1,
            9_999,
        )
        .expect("balance covers L1 fee");
        assert_eq!(allowance, 950);
    }

    /// Inactive / misconfigured token returns InvalidFeeToken before any
    /// limit math runs (regardless of mode).
    #[test]
    fn token_inactive_or_misconfigured_returns_invalid_fee_token() {
        let mut token = token_1to1(None, U256::ZERO);
        token.is_active = false;
        let err = token_gas_allowance(
            U256::ZERO,
            U256::ZERO,
            &token,
            U256::ZERO,
            Some(U256::from(1_000u64)),
            1,
            50_000_000,
        )
        .expect_err("inactive token must reject");
        assert!(matches!(err, MorphEthApiError::InvalidFeeToken));

        let mut token = token_1to1(Some(U256::from(1u64)), U256::from(1_000u64));
        token.price_ratio = U256::ZERO;
        let err = token_gas_allowance(
            U256::ZERO,
            U256::ZERO,
            &token,
            U256::ZERO,
            None,
            1,
            50_000_000,
        )
        .expect_err("zero price_ratio must reject");
        assert!(matches!(err, MorphEthApiError::InvalidFeeToken));
    }

    /// EVM-call mode with an absurd user-supplied `fee_limit` (e.g.
    /// `U256::MAX`) and huge resolved balance must clamp to `gas_cap`,
    /// never bypass the operator-configured `--rpc.gascap < block_gas_limit`.
    #[test]
    fn token_evm_call_mode_huge_fee_limit_clamps_to_gas_cap() {
        let token = token_1to1(None, U256::MAX);
        let cap = 5_000_000u64;
        let allowance = token_gas_allowance(
            U256::ZERO,
            U256::ZERO,
            &token,
            /* l1_fee */ U256::ZERO,
            /* fee_limit */ Some(U256::MAX),
            /* gas_price */ 1,
            /* gas_cap */ cap,
        )
        .expect("huge fee_limit must clamp, not error");
        assert_eq!(allowance, cap, "must clamp to gas_cap, not u64::MAX");
    }

    /// `gas_cap == 0` means unlimited in upstream reth and must normalize to `u64::MAX`
    /// rather than clamping call-mode token allowance to `0`.
    #[test]
    fn token_evm_call_mode_gas_cap_zero_means_unlimited() {
        let token = token_1to1(None, U256::from(1_000u64));
        let allowance = token_gas_allowance(
            U256::ZERO,
            U256::ZERO,
            &token,
            /* l1_fee */ U256::from(50u64),
            /* fee_limit */ None,
            /* gas_price */ 1,
            /* gas_cap == 0 (unlimited) */ 0,
        )
        .expect("gas_cap == 0 must not clamp to 0");
        assert_eq!(allowance, 950);

        let huge_token = token_1to1(None, U256::MAX);
        let allowance = token_gas_allowance(
            U256::ZERO,
            U256::ZERO,
            &huge_token,
            U256::ZERO,
            Some(U256::MAX),
            1,
            0,
        )
        .expect("gas_cap == 0 with huge balance must saturate to u64::MAX");
        assert_eq!(allowance, u64::MAX);
    }

    /// When `l1_fee == 0` and `limit == 0`, return `Ok(0)` instead of falsely
    /// surfacing `InsufficientFundsForL1Fee`.
    #[test]
    fn token_zero_limit_with_zero_l1_fee_returns_zero_allowance() {
        let token = token_1to1(None, U256::ZERO);
        let allowance = token_gas_allowance(
            U256::ZERO,
            U256::ZERO,
            &token,
            /* l1_fee */ U256::ZERO,
            /* fee_limit */ None,
            /* gas_price */ 1,
            50_000_000,
        )
        .expect("zero l1_fee with zero balance must return Ok(0), not InsufficientFundsForL1Fee");
        assert_eq!(allowance, 0);

        // With gas_price == 0 and l1_fee == 0, zero tokens still allow gas up to gas_cap.
        let allowance = token_gas_allowance(
            U256::ZERO,
            U256::ZERO,
            &token,
            U256::ZERO,
            None,
            0,
            50_000_000,
        )
        .expect("zero gas_price and zero l1_fee must succeed");
        assert_eq!(allowance, 50_000_000);
    }

    /// Tight `feeLimit` on a 6-decimal USDT/USDC-like token must avoid
    /// double-rounding the L1 fee in token space.
    ///
    /// With `scale = 10^6` and `price_ratio = 333_333_333_333_333` (~1 ETH = 3000 USDT),
    /// 1 raw token unit covers `floor(1 * price_ratio / scale) = 333_333_333` wei.
    /// A 100_000_000 wei L1 fee rounds up to 1 token on its own, so the old
    /// `limit - ceil(l1_fee)` path falsely rejected `limit = 1` with
    /// `InsufficientFundsForL1Fee` even though 233_333_333 wei of L2 gas budget remain.
    #[test]
    fn token_tight_fee_limit_avoids_l1_fee_double_rounding() {
        let usdt = TokenFeeInfo {
            decimals: 6,
            price_ratio: U256::from(333_333_333_333_333u64),
            scale: U256::from(1_000_000u64),
            balance: U256::from(1u64),
            ..token_1to1(None, U256::from(1u64))
        };
        let l1_fee = U256::from(100_000_000u64);
        let gas_price = 1_000u128;

        // Sanity check: the old code would have rejected because ceil(l1_fee) == 1 == limit.
        assert_eq!(usdt.eth_to_token_amount(l1_fee), U256::from(1u64));

        let allowance = gas_allowance_from_token_limit(U256::from(1u64), l1_fee, &usdt, gas_price)
            .expect("1 raw USDT covers 100M wei L1 fee + 233_333 gas at 1000 wei/gas");
        assert_eq!(allowance, 233_333);

        // Exact roundtrip verification: `allowance` gas settles within 1 token,
        // while `allowance + 1` gas requires 2 tokens.
        assert_eq!(
            usdt.eth_to_token_amount(l1_fee + U256::from(allowance) * U256::from(gas_price)),
            U256::from(1u64)
        );
        assert_eq!(
            usdt.eth_to_token_amount(l1_fee + U256::from(allowance + 1) * U256::from(gas_price)),
            U256::from(2u64)
        );

        // Exact boundary: `max_eth == l1_fee` with non-zero L1 fee leaves 0 wei for L2 gas -> Err.
        let exact_max_eth = U256::from(333_333_333u64);
        assert!(matches!(
            gas_allowance_from_token_limit(U256::from(1u64), exact_max_eth, &usdt, gas_price),
            Err(MorphEthApiError::InsufficientFundsForL1Fee)
        ));
        // `max_eth < l1_fee` -> Err.
        assert!(matches!(
            gas_allowance_from_token_limit(
                U256::from(1u64),
                exact_max_eth + U256::from(1u64),
                &usdt,
                gas_price
            ),
            Err(MorphEthApiError::InsufficientFundsForL1Fee)
        ));

        // U512 intermediate avoids premature U256 overflow when `limit * price_ratio > U256::MAX`.
        let unit_scaled = TokenFeeInfo {
            price_ratio: U256::from(1_000_000_000_000_000_000u64),
            scale: U256::from(1_000_000_000_000_000_000u64),
            ..token_1to1(None, U256::ZERO)
        };
        let half_max = U256::MAX >> 1;
        assert_eq!(token_amount_to_eth(half_max, &unit_scaled), Some(half_max));
    }

    /// Full `load_caller_token_gas_allowance` integration against an in-memory DB:
    /// verifies call-mode `balanceOf(caller)` resolution with and without `fee_limit`,
    /// fail-fast usability checks before EVM execution (`is_active`, `price_ratio`, `scale`),
    /// and DB error propagation as `MorphEthApiError::Eth` instead of `InvalidFeeToken`.
    #[test]
    fn load_caller_token_gas_allowance_call_mode_balance_usability_and_db_errors() {
        use alloy_primitives::{Bytes, address, keccak256};
        use morph_chainspec::hardfork::MorphHardfork;
        use morph_revm::{L2_TOKEN_REGISTRY_ADDRESS, MorphBlockEnv, compute_mapping_slot};
        use revm::{
            context::CfgEnv,
            database::{CacheDB, EmptyDB},
        };

        let caller = address!("1000000000000000000000000000000000000001");
        let token = address!("5300000000000000000000000000000000000042");
        let evm_env = MorphEvmEnv::new(
            CfgEnv::new_with_spec(MorphHardfork::Emerald),
            MorphBlockEnv::default(),
        );

        let build_call_mode_db = |balance: u64, is_active: bool, price_ratio: u64, scale: u64| {
            let mut db = CacheDB::new(EmptyDB::default());
            let mut key = [0u8; 32];
            key[30..].copy_from_slice(&1u16.to_be_bytes());
            let base = compute_mapping_slot(U256::from(151), &key);
            let mut packed = [0u8; 32];
            packed[30] = 18;
            packed[31] = u8::from(is_active);
            for (slot, val) in [
                (base, U256::from_be_bytes(token.into_word().0)),
                // balanceSlot == 0 selects call mode.
                (base + U256::from(1), U256::ZERO),
                (base + U256::from(2), U256::from_be_bytes(packed)),
                (base + U256::from(3), U256::from(scale)),
                (
                    compute_mapping_slot(U256::from(153), &key),
                    U256::from(price_ratio),
                ),
            ] {
                db.insert_account_storage(L2_TOKEN_REGISTRY_ADDRESS, slot, val)
                    .unwrap();
            }
            // Minimal `balanceOf(address)` returning storage[0].
            let code = Bytes::from_static(&[0x60, 0x00, 0x54, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]);
            db.insert_account_info(
                token,
                AccountInfo {
                    code_hash: keccak256(code.as_ref()),
                    code: Some(Bytecode::new_raw(code)),
                    ..Default::default()
                },
            );
            db.insert_account_storage(token, U256::ZERO, U256::from(balance))
                .unwrap();
            db
        };

        let eval = |balance: u64, fee_limit: Option<U256>| {
            let mut db = build_call_mode_db(balance, true, 1, 1);
            load_caller_token_gas_allowance(
                &mut db,
                &evm_env,
                caller,
                U256::ZERO,
                U256::from(50u64),
                1,
                fee_limit,
                1,
                50_000_000,
            )
        };

        // 1-4. Call-mode `balanceOf` resolution, `fee_limit` capping, and L1 fee shortfall.
        assert_eq!(eval(500, None).unwrap(), 450);
        assert_eq!(eval(500, Some(U256::from(200u64))).unwrap(), 150);
        assert_eq!(eval(500, Some(U256::from(1_000u64))).unwrap(), 450);
        assert!(matches!(
            eval(20, Some(U256::from(1_000u64))),
            Err(MorphEthApiError::InsufficientFundsForL1Fee)
        ));

        struct FailingAddrDb {
            inner: CacheDB<EmptyDB>,
            fail_addr: Address,
        }
        impl Database for FailingAddrDb {
            type Error = reth_errors::ProviderError;

            fn basic(&mut self, address: Address) -> Result<Option<AccountInfo>, Self::Error> {
                if address == self.fail_addr {
                    return Err(reth_errors::ProviderError::BestBlockNotFound);
                }
                Ok(self.inner.basic(address).unwrap())
            }
            fn code_by_hash(&mut self, code_hash: B256) -> Result<Bytecode, Self::Error> {
                Ok(self.inner.code_by_hash(code_hash).unwrap())
            }
            fn storage(&mut self, address: Address, index: U256) -> Result<U256, Self::Error> {
                if address == self.fail_addr {
                    return Err(reth_errors::ProviderError::BestBlockNotFound);
                }
                Ok(self.inner.storage(address, index).unwrap())
            }
            fn block_hash(&mut self, number: u64) -> Result<B256, Self::Error> {
                Ok(self.inner.block_hash(number).unwrap())
            }
        }
        let run_failing = |db: &mut FailingAddrDb| {
            load_caller_token_gas_allowance(
                db,
                &evm_env,
                caller,
                U256::ZERO,
                U256::from(50u64),
                1,
                None,
                1,
                50_000_000,
            )
        };

        // 5. Inactive / zero price_ratio / zero scale tokens fail fast as `InvalidFeeToken`
        //    WITHOUT touching `token` (if `balanceOf` ran, `FailingAddrDb` would return `Eth`).
        for (label, is_active, price_ratio, scale) in [
            ("inactive", false, 1, 1),
            ("zero price_ratio", true, 0, 1),
            ("zero scale", true, 1, 0),
        ] {
            let mut db = FailingAddrDb {
                inner: build_call_mode_db(500, is_active, price_ratio, scale),
                fail_addr: token,
            };
            let err = run_failing(&mut db).expect_err(label);
            assert!(
                matches!(err, MorphEthApiError::InvalidFeeToken),
                "{label}: {err:?}"
            );
        }

        // 6-7. DB failures during call-mode `balanceOf` or registry read propagate as `Eth`.
        for fail_addr in [token, L2_TOKEN_REGISTRY_ADDRESS] {
            let mut db = FailingAddrDb {
                inner: build_call_mode_db(500, true, 1, 1),
                fail_addr,
            };
            let err = run_failing(&mut db).expect_err("DB failure must propagate");
            assert!(
                matches!(err, MorphEthApiError::Eth(_)),
                "{fail_addr}: {err:?}"
            );
        }
    }

    /// `token_amount_to_eth` must floor, not ceil. Inverse of
    /// `eth_to_token_amount` (which ceils for protocol safety): an
    /// affordability budget must round toward the user so the returned
    /// wei budget is settleable at execution time.
    #[test]
    fn token_amount_to_eth_floors_non_unit_ratio() {
        // scale=10, price_ratio=3. eth_to_token_amount(1 wei) = ceil(10/3) = 4
        // tokens. So 1 token cannot afford even 1 wei of gas — budget = 0.
        let info = TokenFeeInfo {
            price_ratio: U256::from(3u64),
            scale: U256::from(10u64),
            ..token_1to1(None, U256::ZERO)
        };
        assert_eq!(
            token_amount_to_eth(U256::from(1u64), &info),
            Some(U256::ZERO)
        );
        assert_eq!(
            token_amount_to_eth(U256::from(3u64), &info),
            Some(U256::ZERO)
        );
        // 4 tokens → floor(12/10) = 1 wei. Roundtrip check:
        // eth_to_token_amount(1) = ceil(10/3) = 4, so 4 tokens → 1 wei is
        // exactly settleable.
        assert_eq!(
            token_amount_to_eth(U256::from(4u64), &info),
            Some(U256::from(1u64))
        );
        // Exact multiple: 10 tokens → 3 wei (floor and ceil agree).
        assert_eq!(
            token_amount_to_eth(U256::from(10u64), &info),
            Some(U256::from(3u64))
        );
    }

    #[test]
    fn cap_call_gas_allowance_clamps_nonzero_and_leaves_zero_uncapped() {
        let gas_cap = 50_000_000u64;
        assert_eq!(cap_call_gas_allowance(u64::MAX, gas_cap), gas_cap);
        assert_eq!(cap_call_gas_allowance(100_000_000, gas_cap), gas_cap);
        assert_eq!(cap_call_gas_allowance(gas_cap, gas_cap), gas_cap);
        assert_eq!(cap_call_gas_allowance(21_000, gas_cap), 21_000);
        assert_eq!(cap_call_gas_allowance(0, gas_cap), 0);
        assert_eq!(cap_call_gas_allowance(u64::MAX, 0), u64::MAX);
        assert_eq!(cap_call_gas_allowance(100_000_000, 0), 100_000_000);
    }

    #[test]
    fn token_evm_call_mode_zero_gas_cap_is_uncapped() {
        let token = token_1to1(None, U256::MAX);

        assert_eq!(
            token_gas_allowance(
                U256::ZERO,
                U256::ZERO,
                &token,
                U256::from(50u64),
                None,
                1,
                0,
            )
            .expect("gas_cap == 0 without fee_limit must be uncapped"),
            u64::MAX
        );
        assert_eq!(
            token_gas_allowance(
                U256::ZERO,
                U256::ZERO,
                &token,
                U256::from(50u64),
                Some(U256::from(500u64)),
                1,
                0,
            )
            .expect("gas_cap == 0 with fee_limit must preserve user budget"),
            450
        );
    }

    #[test]
    fn estimate_l1_fee_rlp_caps_oversized_gas_limit() {
        let mut evm_env = morph_revm::MorphEvmEnv::default();
        evm_env.cfg_env.chain_id = 2818;
        evm_env.cfg_env.tx_gas_limit_cap = Some(50_000_000);
        evm_env.block_env.inner.gas_limit = u64::MAX;

        let mut tx_capped = morph_revm::MorphTxEnv::default();
        tx_capped.inner.gas_limit = 50_000_000;
        let expected = tx_capped.encode_for_l1_fee(2818);
        tx_capped.rlp_bytes = Some(expected.clone());

        let mut tx_oversized = morph_revm::MorphTxEnv::default();
        tx_oversized.inner.gas_limit = u64::MAX;
        let uncapped = tx_oversized.encode_for_l1_fee(2818);
        tx_oversized.rlp_bytes = Some(uncapped.clone());

        let sized = estimate_l1_fee_rlp_bytes(&evm_env, &tx_oversized).unwrap();
        assert_eq!(sized.as_ref(), &expected);
        assert_eq!(uncapped.len() - sized.len(), 4);

        // Within cap: borrows pre-encoded bytes without re-encoding.
        let borrowed = estimate_l1_fee_rlp_bytes(&evm_env, &tx_capped).unwrap();
        assert!(matches!(borrowed, Cow::Borrowed(_)));
    }
}
