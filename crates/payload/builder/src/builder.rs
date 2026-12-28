//! Morph payload builder implementation.

use crate::metrics::MorphPayloadBuilderMetrics;
use crate::{MorphBuilderConfig, MorphPayloadBuilderError, config::PayloadBuildingBreaker};
use alloy_consensus::{BlockHeader, Transaction, Typed2718, transaction::TxHashRef};
use alloy_eips::{BlockId, eip2718::Encodable2718};
use alloy_primitives::{Address, B256, Bytes, U256};
use evm2::{DatabaseError, Version, evm::State, registry::HandlerError, version::GasId};
use morph_chainspec::{
    L2_MESSAGE_QUEUE_ADDRESS, L2_MESSAGE_QUEUE_WITHDRAW_TRIE_ROOT_SLOT, MorphChainSpec,
    MorphHardforks,
};
use morph_evm::{
    BlockGasPool, MorphEvmConfig, MorphInvalidTransaction, MorphNextBlockEnvAttributes,
};
use morph_payload_types::{
    ExecutableL2Data, MorphBuiltPayload, MorphPayloadAttributes, MorphPayloadBuilderAttributes,
};
use morph_primitives::{
    MorphHeader, MorphTxEnvelope,
    transaction::morph_transaction::{MORPH_TX_VERSION_1, MORPH_TX_VERSION_2},
};
use reth_basic_payload_builder::{
    BuildArguments, BuildOutcome, BuildOutcomeKind, MissingPayloadBehaviour, PayloadBuilder,
    PayloadConfig, is_better_payload,
};
use reth_chainspec::ChainSpecProvider;
use reth_evm::{
    BlockBuilder, BlockBuilderOutcome, BlockExecutionError, BlockValidationError, ConfigureEvm,
    Database, EvmEnv as _, InvalidTxError, NextBlockEnvAttributes, OnStateHook,
    database::StateProviderDatabase,
};
use reth_execution_cache::{CachedStateMetrics, CachedStateMetricsSource, CachedStateProvider};
use reth_execution_types::BlockExecutionOutput;
use reth_payload_builder::PayloadId;
use reth_payload_primitives::{BuiltPayloadExecutedBlock, PayloadBuilderError};
use reth_payload_util::{BestPayloadTransactions, NoopPayloadTransactions, PayloadTransactions};
use reth_primitives_traits::{FastInstant as Instant, RecoveredBlock, SealedHeader};
use reth_storage_api::{EvmStateProvider, StateProvider, StateProviderFactory};
use reth_tasks::CancelOnDrop;
use reth_transaction_pool::{BestTransactionsAttributes, PoolTransaction, TransactionPool};
use std::collections::HashSet;
use std::sync::Arc;

/// Returns true when `error` wraps a deterministic Morph token-fee error that cannot
/// succeed without an on-chain configuration or token-contract state change, so a failing
/// pool transaction should be evicted rather than left in `Pending` to burn up to 200k gas
/// on every subsequent block-building tick.
///
/// Explicitly excludes [`MorphInvalidTransaction::InsufficientTokenBalance`], which is a
/// normal balance shortfall (and may be caused by an earlier transaction in the same block).
fn is_evictable_token_fee_error(error: &dyn InvalidTxError) -> bool {
    let Some(morph_err) = error
        .as_any()
        .downcast_ref::<HandlerError>()
        .and_then(|err| err.external_ref::<MorphInvalidTransaction>())
        .or_else(|| error.as_any().downcast_ref::<MorphInvalidTransaction>())
    else {
        return false;
    };
    matches!(
        morph_err,
        MorphInvalidTransaction::TokenTransferFailed { .. }
            | MorphInvalidTransaction::TokenBalanceQueryFailed
            | MorphInvalidTransaction::TokenNotRegistered(_)
            | MorphInvalidTransaction::TokenNotActive(_)
            | MorphInvalidTransaction::InvalidTokenConfig(_)
    )
}

/// Returns true when `parent_hash` is still the current canonical head and the pool's
/// `last_seen_block_hash` has not moved onto a different head.
fn is_synchronized_canonical_parent<Pool, Client>(
    client: &Client,
    pool: &Pool,
    parent_hash: B256,
) -> bool
where
    Pool: TransactionPool,
    Client: StateProviderFactory,
{
    let canonical_head_hash = client.block_hash_for_id(BlockId::latest()).ok().flatten();
    let pool_seen_hash = pool.block_info().last_seen_block_hash;
    canonical_head_hash == Some(parent_hash)
        && (pool_seen_hash.is_zero() || pool_seen_hash == parent_hash)
}

/// Validates MorphTx (0x7F) hardfork activation gates and structural field rules against
/// the target block timestamp, matching `MorphConsensus::validate_block_pre_execution`.
fn validate_morph_tx_for_block(
    tx: &MorphTxEnvelope,
    chain_spec: &MorphChainSpec,
    block_timestamp: u64,
) -> Result<(), String> {
    let MorphTxEnvelope::Morph(signed) = tx else {
        return Ok(());
    };
    let morph_tx = signed.tx();

    if !chain_spec.is_emerald_active_at_timestamp(block_timestamp) {
        return Err("MorphTx type is not yet active (emerald fork not reached)".into());
    }
    if !chain_spec.is_jade_active_at_timestamp(block_timestamp)
        && morph_tx.version == MORPH_TX_VERSION_1
    {
        return Err("MorphTx version 1 is not yet active (jade fork not reached)".into());
    }
    if !chain_spec.is_celadon_active_at_timestamp(block_timestamp)
        && morph_tx.version == MORPH_TX_VERSION_2
    {
        return Err("MorphTx version 2 is not yet active (celadon fork not reached)".into());
    }
    morph_tx.validate().map_err(str::to_string)
}

/// Returns the least gas a transaction can have: 21,000 before Monteverde, and the 12,000 of a
/// transaction to oneself from then on (EIP-2780).
fn min_tx_gas(version: &Version) -> u64 {
    version.gas_params.get(GasId::TxBaseStipend)
}

/// Reads the withdraw trie root from the L2MessageQueue contract storage.
fn read_withdraw_trie_root(state: &mut State<'_>) -> Result<B256, DatabaseError> {
    let value = state.storage_slot_untracked(
        &L2_MESSAGE_QUEUE_ADDRESS,
        &L2_MESSAGE_QUEUE_WITHDRAW_TRIE_ROOT_SLOT,
    )?;
    Ok(B256::from(value))
}

// =============================================================================
// Payload Transactions
// =============================================================================

/// A type that returns the [`PayloadTransactions`] that should be included in the pool.
pub trait MorphPayloadTransactions<Transaction>: Clone + Send + Sync + Unpin + 'static {
    /// Returns an iterator that yields the transactions in the order they should get included in
    /// the new payload.
    fn best_transactions<Pool: TransactionPool<Transaction = Transaction>>(
        &self,
        pool: Pool,
        attr: BestTransactionsAttributes,
    ) -> impl PayloadTransactions<Transaction = Transaction>;
}

impl<T: PoolTransaction> MorphPayloadTransactions<T> for () {
    fn best_transactions<Pool: TransactionPool<Transaction = T>>(
        &self,
        pool: Pool,
        attr: BestTransactionsAttributes,
    ) -> impl PayloadTransactions<Transaction = T> {
        BestPayloadTransactions::new(pool.best_transactions_with_attributes(attr))
    }
}

/// Morph's payload builder.
///
/// Builds L2 blocks by executing:
/// 1. the transactions supplied in the payload attributes, in order
/// 2. the best pool transactions — unless the attributes set `no_tx_pool`
///
/// The sequencer normally supplies only L1 messages in step 1. Any supplied L2 transactions
/// count toward the same DA limit as the pool transactions in step 2. Derivation sets
/// `no_tx_pool` and supplies the complete committed transaction list, matching go-ethereum's
/// `NewSafeL2Block`.
#[derive(Clone, Debug)]
pub struct MorphPayloadBuilder<Pool, Client, Txs = ()> {
    /// The EVM configuration.
    pub evm_config: MorphEvmConfig,
    /// Transaction pool.
    pub pool: Pool,
    /// Node client for state access.
    pub client: Client,
    /// The type responsible for yielding the best transactions to include.
    pub best_transactions: Txs,
    /// Builder configuration.
    pub config: MorphBuilderConfig,
}

impl<Pool, Client> MorphPayloadBuilder<Pool, Client, ()> {
    /// Creates a new [`MorphPayloadBuilder`] with default configuration.
    pub fn new(pool: Pool, evm_config: MorphEvmConfig, client: Client) -> Self {
        Self {
            evm_config,
            pool,
            client,
            best_transactions: (),
            config: MorphBuilderConfig::default(),
        }
    }

    /// Creates a new [`MorphPayloadBuilder`] with the specified configuration.
    pub const fn with_config(
        pool: Pool,
        evm_config: MorphEvmConfig,
        client: Client,
        config: MorphBuilderConfig,
    ) -> Self {
        Self {
            evm_config,
            pool,
            client,
            best_transactions: (),
            config,
        }
    }
}

impl<Pool, Client, Txs> MorphPayloadBuilder<Pool, Client, Txs> {
    /// Configures the type responsible for yielding the transactions that should be included in
    /// the payload.
    pub fn with_transactions<T>(self, best_transactions: T) -> MorphPayloadBuilder<Pool, Client, T>
    where
        T: MorphPayloadTransactions<Pool::Transaction>,
        Pool: TransactionPool,
    {
        let Self {
            evm_config,
            pool,
            client,
            config,
            ..
        } = self;
        MorphPayloadBuilder {
            evm_config,
            pool,
            client,
            best_transactions,
            config,
        }
    }

    /// Sets the builder configuration.
    pub fn set_config(mut self, config: MorphBuilderConfig) -> Self {
        self.config = config;
        self
    }
}

impl<Pool, Client, Txs> MorphPayloadBuilder<Pool, Client, Txs>
where
    Pool: TransactionPool<Transaction: PoolTransaction<Consensus = MorphTxEnvelope>>,
    Client: StateProviderFactory + ChainSpecProvider<ChainSpec = MorphChainSpec>,
{
    /// Constructs a Morph payload from the transactions sent via the payload attributes.
    fn build_payload<'a, BestTxs>(
        &self,
        args: BuildArguments<MorphPayloadAttributes, MorphBuiltPayload>,
        best: impl FnOnce(BestTransactionsAttributes) -> BestTxs + Send + Sync + 'a,
    ) -> Result<BuildOutcome<MorphBuiltPayload>, PayloadBuilderError>
    where
        BestTxs:
            PayloadTransactions<Transaction: PoolTransaction<Consensus = MorphTxEnvelope>> + 'a,
    {
        let BuildArguments {
            mut cached_reads,
            execution_cache,
            state_root_handle,
            config,
            cancel,
            best_payload,
        } = args;

        // Convert RPC-level MorphPayloadAttributes to builder-level MorphPayloadBuilderAttributes
        let parent_hash = config.parent_header.hash();
        let payload_id = config.payload_id;
        let parent_header = config.parent_header.clone();
        let parent_block_info = config.parent_block_info;
        let builder_attrs = MorphPayloadBuilderAttributes::try_new(
            parent_hash,
            config.attributes,
            morph_payload_types::MORPH_PAYLOAD_BUILDER_VERSION,
        )
        .map_err(|e| PayloadBuilderError::Other(e.into()))?;
        let builder_config = PayloadConfig {
            parent_header,
            parent_block_info,
            attributes: builder_attrs,
            payload_id,
        };

        // Only evict failing pool transactions when building on the current canonical head
        // AND the pool has not moved onto a different head: a non-canonical parent (e.g.,
        // `assembleL2BlockV2` rebuilding on an older block before a token was activated)
        // must never remove transactions that are valid on the canonical chain.
        let can_evict_from_pool =
            is_synchronized_canonical_parent(&self.client, &self.pool, parent_hash);

        let ctx = MorphPayloadBuilderCtx {
            evm_config: self.evm_config.clone(),
            config: builder_config,
            cancel,
            best_payload,
            builder_config: self.config.clone(),
            can_evict_from_pool,
            metrics: MorphPayloadBuilderMetrics::default(),
        };

        // When `--engine.share-execution-cache-with-payload-builder` is set,
        // reth's engine provides a SavedCache snapshot associated with the parent
        // block. Wrap the state provider so account/storage/code reads consult
        // the cache before hitting the DB — amortizes cross-block cost when the
        // payload builder and engine both touch overlapping state.
        let state_provider = self.client.state_by_block_hash(ctx.parent().hash())?;
        let evm_state_provider = (&state_provider).into_evm_state_provider();
        // reth v2.2.0 dropped `SavedCache::metrics`; the canonical pattern
        // (see `reth-ethereum-payload`) is to materialize a fresh zeroed
        // metrics handle on every payload build — cheap because morph-reth
        // builds payloads on demand rather than every 12s like upstream.
        let cached_state_provider = execution_cache.map(|execution_cache| {
            CachedStateProvider::new(
                &evm_state_provider,
                execution_cache.cache().clone(),
                Some(CachedStateMetrics::zeroed(
                    CachedStateMetricsSource::Builder,
                )),
            )
        });
        let state = StateProviderDatabase::new(
            cached_state_provider
                .as_ref()
                .map(|provider| provider as &dyn EvmStateProvider)
                .unwrap_or(&evm_state_provider),
        );

        // Reuse cached reads from previous runs for incremental payload building
        build_payload_inner(
            cached_reads.as_db_mut(state),
            state_provider.as_ref(),
            &self.client,
            &self.pool,
            ctx,
            best,
            state_root_handle,
        )
        .map(|out| out.with_cached_reads(cached_reads))
    }
}

/// Implementation of the [`PayloadBuilder`] trait for [`MorphPayloadBuilder`].
impl<Pool, Client, Txs> PayloadBuilder for MorphPayloadBuilder<Pool, Client, Txs>
where
    Pool: TransactionPool<Transaction: PoolTransaction<Consensus = MorphTxEnvelope>> + Clone,
    Client: StateProviderFactory + ChainSpecProvider<ChainSpec = MorphChainSpec> + Clone,
    Txs: MorphPayloadTransactions<Pool::Transaction>,
{
    type Attributes = MorphPayloadAttributes;
    type BuiltPayload = MorphBuiltPayload;

    fn try_build(
        &self,
        args: BuildArguments<Self::Attributes, Self::BuiltPayload>,
    ) -> Result<BuildOutcome<Self::BuiltPayload>, PayloadBuilderError> {
        let pool = self.pool.clone();
        self.build_payload(args, |attrs| {
            self.best_transactions.best_transactions(pool, attrs)
        })
    }

    fn on_missing_payload(
        &self,
        _args: BuildArguments<Self::Attributes, Self::BuiltPayload>,
    ) -> MissingPayloadBehaviour<Self::BuiltPayload> {
        // Wait for the job that's already in progress
        MissingPayloadBehaviour::AwaitInProgress
    }

    fn build_empty_payload(
        &self,
        config: PayloadConfig<Self::Attributes, MorphHeader>,
    ) -> Result<Self::BuiltPayload, PayloadBuilderError> {
        let args = BuildArguments {
            config,
            cached_reads: Default::default(),
            execution_cache: None,
            state_root_handle: None,
            cancel: Default::default(),
            best_payload: None,
        };
        self.build_payload(args, |_| {
            NoopPayloadTransactions::<Pool::Transaction>::default()
        })?
        .into_payload()
        .ok_or(PayloadBuilderError::MissingPayload)
    }
}

/// Container type that holds all necessities to build a new payload.
#[derive(Debug)]
struct MorphPayloadBuilderCtx {
    /// The EVM configuration.
    evm_config: MorphEvmConfig,
    /// Payload configuration.
    config: PayloadConfig<MorphPayloadBuilderAttributes, MorphHeader>,
    /// Marker to check whether the job has been cancelled.
    cancel: CancelOnDrop,
    /// The currently best payload.
    best_payload: Option<MorphBuiltPayload>,
    /// Builder configuration with limits.
    builder_config: MorphBuilderConfig,
    /// Whether this build targets the current canonical head synchronized with the pool,
    /// permitting deterministic token-fee eviction from the global pool.
    can_evict_from_pool: bool,
    /// Prometheus metrics for this payload build job.
    metrics: MorphPayloadBuilderMetrics,
}

impl MorphPayloadBuilderCtx {
    /// Returns the parent block the payload will be built on.
    fn parent(&self) -> &SealedHeader<MorphHeader> {
        &self.config.parent_header
    }

    /// Returns the builder attributes.
    fn attributes(&self) -> &MorphPayloadBuilderAttributes {
        &self.config.attributes
    }

    /// Returns the unique ID for this payload job.
    fn payload_id(&self) -> PayloadId {
        self.attributes().payload_id()
    }

    /// Returns true if the fees are higher than the previous payload.
    fn is_better_payload(&self, total_fees: U256) -> bool {
        is_better_payload(self.best_payload.as_ref(), total_fees)
    }

    /// Returns the current fee settings for transactions from the mempool.
    fn best_transaction_attributes(&self, base_fee: u64) -> BestTransactionsAttributes {
        BestTransactionsAttributes::new(base_fee, None)
    }

    /// Executes the transactions supplied in the payload attributes, in order.
    ///
    /// L1 messages execute first and carry strictly sequential queue indices. During
    /// sequencer assembly, any supplied L2 transactions share the DA limit with the pool.
    /// A deterministic build (`no_tx_pool`) reproduces the complete L1-committed list
    /// regardless of the local DA limit.
    ///
    /// Behaviour when a transaction does not fit the remaining block gas depends on the policy:
    ///
    /// - assembly (`!no_tx_pool`): an L1 message that does not fit stops L1 packing and rolls
    ///   over (with any subsequent L1 messages) to the next block via `next_l1_msg_index`; a
    ///   single L1 message larger than the whole block gas limit is skipped for this height so
    ///   assembly still produces a block. By contrast, a caller-supplied L2 transaction that
    ///   does not fit remaining block gas is rejected as [`MorphPayloadBuilderError::InvalidSuppliedTransaction`].
    /// - deterministic build (`no_tx_pool`): this is a hard error for both L1 and L2
    ///   transactions, mirroring go-ethereum's `ProcessBlock` returning `ErrGasLimitReached`
    ///   and rejecting the whole block.
    ///
    /// Returns the executed transaction bytes for inclusion in ExecutableL2Data.
    fn execute_supplied_transactions(
        &self,
        builder: &mut impl BlockBuilder<Primitives = morph_primitives::MorphPrimitives>,
        info: &mut ExecutionInfo,
    ) -> Result<Vec<Bytes>, PayloadBuilderError> {
        let block_gas_limit = builder
            .evm_env()
            .block_env()
            .gas_limit
            .saturating_to::<u64>();
        let version = *builder.evm_env().version();
        let base_fee = builder.evm_env().block_base_fee();
        let supplied_tx_count = self.attributes().transactions.len();
        let mut executed_txs: Vec<Bytes> = Vec::with_capacity(supplied_tx_count);

        // Validate ordering, L1 queue-index continuity/overflow, blob rejection, and MorphTx
        // hardfork/structural gates across the entire supplied list *before* executing anything.
        // Checking the full slice up front guarantees that an L1 gas-rollover stop cannot skip
        // structural errors in later elements (e.g. a trailing L1 message after an L2 tx), and
        // avoids mutating block state when supplied attributes are structurally malformed.
        let mut saw_l2_transaction = false;
        let mut first_l1_msg = true;
        let mut expected_l1_index = info.next_l1_message_index;
        for tx_with_encoded in &self.attributes().transactions {
            let recovered_tx = tx_with_encoded.value();
            if recovered_tx.is_eip4844() {
                return Err(PayloadBuilderError::other(
                    MorphPayloadBuilderError::BlobTransactionRejected,
                ));
            }
            if recovered_tx.is_l1_msg() {
                if saw_l2_transaction {
                    return Err(PayloadBuilderError::other(
                        MorphPayloadBuilderError::L1MessageAfterRegularTx,
                    ));
                }
                let queue_index = recovered_tx.queue_index().ok_or_else(|| {
                    PayloadBuilderError::other(
                        MorphPayloadBuilderError::InvalidSuppliedTransaction {
                            error: "L1 message transaction is missing queue index".to_string(),
                        },
                    )
                })?;
                // Sequencer assembly (`!no_tx_pool`) requires exact continuity with
                // `info.next_l1_message_index` (matching morph-geth's `miner/worker.go`).
                // Deterministic L1 derivation (`no_tx_pool`) permits the leading L1 message
                // to skip past `parent.next_l1_msg_index` when L1 messages were skipped,
                // while still rejecting cross-block replays (`<`) and requiring strict
                // sequential indices for subsequent L1 messages in the same block.
                let allow_forward_skip = self.attributes().no_tx_pool && first_l1_msg;
                first_l1_msg = false;
                let invalid_queue_index = if allow_forward_skip {
                    queue_index < expected_l1_index
                } else {
                    queue_index != expected_l1_index
                };
                if invalid_queue_index {
                    return Err(PayloadBuilderError::other(
                        MorphPayloadBuilderError::InvalidSuppliedTransaction {
                            error: format!(
                                "invalid L1 message queue index: expected {expected_l1_index}, got {queue_index}",
                            ),
                        },
                    ));
                }
                expected_l1_index = queue_index.checked_add(1).ok_or_else(|| {
                    PayloadBuilderError::other(
                        MorphPayloadBuilderError::InvalidSuppliedTransaction {
                            error: format!("L1 message queue index overflow: {queue_index}"),
                        },
                    )
                })?;
            } else {
                saw_l2_transaction = true;
                if let Err(reason) = validate_morph_tx_for_block(
                    recovered_tx.inner(),
                    self.evm_config.chain_spec(),
                    self.attributes().timestamp,
                ) {
                    return Err(PayloadBuilderError::other(
                        MorphPayloadBuilderError::InvalidSuppliedTransaction { error: reason },
                    ));
                }
            }
        }

        let mut l1_packing_stopped = false;
        for (tx_idx, tx_with_encoded) in self.attributes().transactions.iter().enumerate() {
            // The transaction is already recovered in `try_new` via `try_into_recovered()`.
            // For L1 message transactions (which have no signature), this extracts
            // the `from` address directly from the transaction.
            let recovered_tx = tx_with_encoded.value();
            let tx_bytes = tx_with_encoded.encoded_bytes();
            let is_l1_msg = recovered_tx.is_l1_msg();

            if is_l1_msg {
                if l1_packing_stopped {
                    continue;
                }
            } else if self.attributes().include_tx_pool()
                && info.exceeds_da_limit(tx_bytes.len() as u64)
            {
                return Err(PayloadBuilderError::other(
                    MorphPayloadBuilderError::InvalidSuppliedTransaction {
                        error: format!("L2 transaction {tx_idx} exceeds the block DA limit"),
                    },
                ));
            }

            let tx_gas = recovered_tx.gas_limit();

            // Match morph-geth: stop L1 packing when the next message does not fit
            // remaining gas, and still seal the block with what already fits.
            // L1 messages are excluded from DA payload size (prepaid on L1).
            if let Err(block_available_gas) =
                info.gas_pool
                    .check(&version, block_gas_limit, tx_gas, is_l1_msg)
            {
                // A deterministic build must reproduce the committed block exactly. Dropping
                // the tail would silently seal a *different* block, and since SafeL2Data
                // carries no expected hash to check against, the divergence would only
                // surface many blocks later. Reject instead, as go-ethereum's ProcessBlock
                // does via ErrGasLimitReached.
                if self.attributes().no_tx_pool {
                    return Err(PayloadBuilderError::other(
                        MorphPayloadBuilderError::BlockGasLimitExceeded {
                            tx_index: tx_idx,
                            tx_gas,
                            block_available_gas,
                            block_gas_limit,
                        },
                    ));
                }

                if !is_l1_msg {
                    return Err(PayloadBuilderError::other(
                        MorphPayloadBuilderError::InvalidSuppliedTransaction {
                            error: format!(
                                "L2 transaction {tx_idx} exceeds remaining block gas: \
                                 tx_gas={tx_gas}, block_available_gas={block_available_gas}, \
                                 block_gas_limit={block_gas_limit}"
                            ),
                        },
                    ));
                }

                if info.transaction_count == 0 {
                    tracing::warn!(
                        target: "payload_builder",
                        tx_index = tx_idx,
                        tx_gas,
                        block_gas_limit,
                        "Single L1 message gas limit exceeded for current block"
                    );
                } else {
                    tracing::debug!(
                        target: "payload_builder",
                        tx_index = tx_idx,
                        tx_gas,
                        cumulative_gas_used = info.cumulative_gas_used,
                        block_available_gas,
                        block_gas_limit,
                        "L1 message would exceed remaining block gas; stopping L1 packing"
                    );
                }
                l1_packing_stopped = true;
                continue;
            }

            // Execute the transaction and record EVM execution time.
            let apply_started = Instant::now();
            let gas = match builder.execute_transaction(recovered_tx.clone()) {
                Ok(gas) => gas,
                Err(BlockExecutionError::Validation(BlockValidationError::InvalidTx {
                    error,
                    ..
                })) => {
                    tracing::warn!(
                        target: "payload_builder",
                        tx_index = tx_idx,
                        %error,
                        ?recovered_tx,
                        "invalid supplied transaction in payload attributes"
                    );
                    return Err(PayloadBuilderError::other(
                        MorphPayloadBuilderError::InvalidSuppliedTransaction {
                            error: error.to_string(),
                        },
                    ));
                }
                Err(BlockExecutionError::Validation(err)) => {
                    tracing::warn!(
                        target: "payload_builder",
                        tx_index = tx_idx,
                        %err,
                        ?recovered_tx,
                        "validation error in supplied transaction"
                    );
                    return Err(PayloadBuilderError::other(
                        MorphPayloadBuilderError::InvalidSuppliedTransaction {
                            error: err.to_string(),
                        },
                    ));
                }
                Err(err) => {
                    // Fatal error - this is a bug or misconfiguration
                    tracing::error!(
                        target: "payload_builder",
                        tx_index = tx_idx,
                        %err,
                        ?recovered_tx,
                        "fatal EVM execution error on supplied transaction"
                    );
                    return Err(PayloadBuilderError::EvmExecutionError(Box::new(err)));
                }
            };
            self.metrics
                .commit_tx_apply_duration_seconds
                .record(apply_started.elapsed());

            // For L1 messages, advance the next L1 message index.
            // L1 gas is prepaid on L1, so no fees are collected here.
            if is_l1_msg {
                info.next_l1_message_index =
                    recovered_tx.queue_index().expect("validated above") + 1;
            } else {
                info.cumulative_da_bytes_used += tx_bytes.len() as u64;
                // Calculate fees for L2 transactions: effective_tip * gas_used
                let effective_tip = recovered_tx
                    .effective_tip_per_gas(base_fee)
                    .unwrap_or_default();
                info.total_fees += U256::from(effective_tip) * U256::from(gas.tx_gas_used());
            }

            info.cumulative_gas_used += gas.tx_gas_used();
            info.gas_pool.consume(tx_gas, is_l1_msg, &gas);

            // Track sender only after successful execution so later pool txs from the same
            // sender are never evicted if they fail against in-block mutated sender state.
            info.executed_senders.insert(recovered_tx.signer());

            // Increment transaction count
            info.transaction_count += 1;

            // Store the original transaction bytes for ExecutableL2Data
            executed_txs.push(tx_bytes.clone());
        }

        Ok(executed_txs)
    }

    /// Executes the best transactions from the mempool.
    ///
    /// Returns `Ok(Some(()))` if the job was cancelled or breaker triggered, `Ok(None)` otherwise.
    /// Executed transaction bytes are appended to the provided vector.
    #[expect(clippy::too_many_arguments)]
    fn execute_pool_transactions<BestTxs, Client, Pool>(
        &self,
        builder: &mut impl BlockBuilder<Primitives = morph_primitives::MorphPrimitives>,
        info: &mut ExecutionInfo,
        executed_txs: &mut Vec<Bytes>,
        best_txs: BestTxs,
        client: &Client,
        pool: &Pool,
        breaker: &PayloadBuildingBreaker,
    ) -> Result<Option<()>, PayloadBuilderError>
    where
        BestTxs: PayloadTransactions<Transaction: PoolTransaction<Consensus = MorphTxEnvelope>>,
        Client: StateProviderFactory,
        Pool: TransactionPool<Transaction: PoolTransaction<Consensus = MorphTxEnvelope>>,
    {
        let parent_hash = self.parent().hash();
        self.execute_pool_transactions_with_evictor(
            builder,
            info,
            executed_txs,
            best_txs,
            breaker,
            || is_synchronized_canonical_parent(client, pool, parent_hash),
            |tx_hash| {
                pool.remove_transactions(vec![tx_hash]);
            },
        )
    }

    #[expect(clippy::too_many_arguments)]
    fn execute_pool_transactions_with_evictor<BestTxs>(
        &self,
        builder: &mut impl BlockBuilder<Primitives = morph_primitives::MorphPrimitives>,
        info: &mut ExecutionInfo,
        executed_txs: &mut Vec<Bytes>,
        mut best_txs: BestTxs,
        breaker: &PayloadBuildingBreaker,
        mut is_still_canonical_parent: impl FnMut() -> bool,
        mut evict_from_pool: impl FnMut(B256),
    ) -> Result<Option<()>, PayloadBuilderError>
    where
        BestTxs: PayloadTransactions<Transaction: PoolTransaction<Consensus = MorphTxEnvelope>>,
    {
        let block_gas_limit = builder
            .evm_env()
            .block_env()
            .gas_limit
            .saturating_to::<u64>();
        let version = *builder.evm_env().version();
        let base_fee = builder.evm_env().block_base_fee();

        while let Some(tx) = best_txs.next(()) {
            // Check if the job was cancelled. This must stay `is_cancelled`: `is_interrupted`
            // also reports a requested finalization, which every `engine_assembleL2Block`
            // issues right after the job starts and would truncate the block.
            if self.cancel.is_cancelled() {
                return Ok(Some(()));
            }

            // Check if the breaker triggers (time, gas, or DA limits)
            if breaker.should_break(info.gas_pool.max_used(), info.cumulative_da_bytes_used) {
                tracing::debug!(
                    target: "payload_builder",
                    cumulative_gas_used = info.cumulative_gas_used,
                    gas_pool_used = info.gas_pool.max_used(),
                    cumulative_da_bytes_used = info.cumulative_da_bytes_used,
                    transaction_count = info.transaction_count,
                    elapsed = ?breaker.elapsed(),
                    "breaker triggered, stopping pool transaction execution"
                );
                return Ok(Some(()));
            }

            let tx = tx.into_consensus();

            // Skip blob transactions and L1 messages from pool. These should
            // never reach the pool under normal operation (pool filters them
            // out at admission), so their presence here indicates either a
            // bug in the admission path or a node configuration mismatch —
            // warn loudly.
            if tx.is_eip4844() || tx.is_l1_msg() {
                tracing::warn!(
                    target: "payload_builder",
                    signer = %tx.signer(),
                    nonce = tx.nonce(),
                    is_blob = tx.is_eip4844(),
                    is_l1_msg = tx.is_l1_msg(),
                    "unexpected blob or L1-message transaction in the pool; skipping"
                );
                best_txs.mark_invalid(tx.signer(), tx.nonce());
                continue;
            }

            // Enforce MorphTx hardfork gates and structural validation against the target
            // block's timestamp (a reorg build via assembleL2BlockV2 may target an older
            // fork than the canonical head at which the pool admitted the tx).
            if let Err(reason) = validate_morph_tx_for_block(
                tx.inner(),
                self.evm_config.chain_spec(),
                self.attributes().timestamp,
            ) {
                tracing::debug!(
                    target: "payload_builder",
                    signer = %tx.signer(),
                    nonce = tx.nonce(),
                    block_timestamp = self.attributes().timestamp,
                    %reason,
                    "skipping pool MorphTx invalid for target block timestamp"
                );
                best_txs.mark_invalid(tx.signer(), tx.nonce());
                continue;
            }

            // Skip transactions that cannot fit in remaining block gas or DA size.
            let tx_size = tx.encode_2718_len() as u64;
            if info.is_tx_over_limits(&version, tx.gas_limit(), tx_size, block_gas_limit) {
                tracing::debug!(
                    target: "payload_builder",
                    signer = %tx.signer(),
                    nonce = tx.nonce(),
                    tx_gas_limit = tx.gas_limit(),
                    tx_size,
                    block_gas_limit,
                    max_da_block_size = self.builder_config.max_da_block_size,
                    "pool transaction exceeds remaining block gas or DA size; skipping"
                );
                best_txs.mark_invalid(tx.signer(), tx.nonce());
                continue;
            }

            let apply_started = Instant::now();
            let gas = match builder.execute_transaction(tx.clone()) {
                Ok(gas) => gas,
                Err(BlockExecutionError::Validation(BlockValidationError::InvalidTx {
                    error,
                    ..
                })) => {
                    // These three variants fire on the fast path of every
                    // pool sweep and can be extremely noisy under load. Keep
                    // them at `trace` so default operation stays quiet; turn
                    // on `RUST_LOG=morph_payload_builder=trace` to diagnose
                    // pool-skip rates.
                    if error.is_nonce_too_low() {
                        // Nonce too low: sender may have other valid txs.
                        tracing::trace!(
                            target: "payload_builder",
                            %error,
                            ?tx,
                            "skipping nonce too low transaction"
                        );
                    } else {
                        // Other invalid: skip this tx AND its descendants.
                        tracing::trace!(
                            target: "payload_builder",
                            %error,
                            ?tx,
                            "skipping invalid transaction and its descendants"
                        );
                        best_txs.mark_invalid(tx.signer(), tx.nonce());
                        // Re-check canonical/pool head alignment right before evicting so a
                        // canonical head advance or reorg while this build job was running
                        // cannot delete a transaction valid on the new head.
                        if self.can_evict_from_pool
                            && is_evictable_token_fee_error(error.as_ref())
                            && !info.executed_senders.contains(&tx.signer())
                            && is_still_canonical_parent()
                        {
                            tracing::debug!(
                                target: "payload_builder",
                                tx_hash = %tx.tx_hash(),
                                signer = %tx.signer(),
                                nonce = tx.nonce(),
                                %error,
                                "evicting pool transaction after deterministic token-fee failure"
                            );
                            evict_from_pool(*tx.tx_hash());
                        }
                    }
                    continue;
                }
                Err(BlockExecutionError::Validation(err)) => {
                    // Other validation errors - skip transaction and descendants.
                    tracing::trace!(
                        target: "payload_builder",
                        %err,
                        ?tx,
                        "validation error in pool transaction, skipping"
                    );
                    best_txs.mark_invalid(tx.signer(), tx.nonce());
                    continue;
                }
                Err(err) => {
                    // Fatal error - should not continue.
                    tracing::error!(
                        target: "payload_builder",
                        signer = %tx.signer(),
                        nonce = tx.nonce(),
                        %err,
                        "fatal EVM execution error on pool transaction; aborting build"
                    );
                    return Err(PayloadBuilderError::EvmExecutionError(Box::new(err)));
                }
            };
            self.metrics
                .commit_tx_apply_duration_seconds
                .record(apply_started.elapsed());
            info.executed_senders.insert(tx.signer());

            // Update execution info
            info.cumulative_gas_used += gas.tx_gas_used();
            info.gas_pool.consume(tx.gas_limit(), false, &gas);
            info.cumulative_da_bytes_used += tx_size;
            info.transaction_count += 1;

            // Calculate fees: effective_tip * gas_used
            let effective_tip = tx.effective_tip_per_gas(base_fee).unwrap_or_default();
            info.total_fees += U256::from(effective_tip) * U256::from(gas.tx_gas_used());

            // Store the transaction bytes for ExecutableL2Data
            let mut tx_bytes = Vec::with_capacity(tx.encode_2718_len());
            tx.encode_2718(&mut tx_bytes);
            executed_txs.push(Bytes::from(tx_bytes));
        }

        Ok(None)
    }
}

/// Execution information collected during payload building.
#[derive(Debug, Default)]
struct ExecutionInfo {
    /// Cumulative gas reported in transaction receipts.
    cumulative_gas_used: u64,
    /// Gas unavailable to later transactions, tracked exactly as the block executor does.
    gas_pool: BlockGasPool,
    /// Cumulative encoded L2 transaction bytes counted toward the DA packing cap.
    /// L1 messages are not included.
    cumulative_da_bytes_used: u64,
    /// Total fees collected from executed transactions.
    total_fees: U256,
    /// Next L1 message queue index.
    next_l1_message_index: u64,
    /// Number of transactions executed (including both sequencer and pool transactions).
    transaction_count: u64,
    /// Senders that have already executed at least one transaction (supplied or pool) in this block.
    executed_senders: HashSet<Address>,
    /// Maximum DA block size from the builder config.
    max_da_block_size: Option<u64>,
}

impl ExecutionInfo {
    /// Creates a new [`ExecutionInfo`] with the initial next L1 message index from parent.
    fn new(next_l1_message_index: u64, max_da_block_size: Option<u64>) -> Self {
        Self {
            cumulative_gas_used: 0,
            gas_pool: BlockGasPool::default(),
            cumulative_da_bytes_used: 0,
            total_fees: U256::ZERO,
            next_l1_message_index,
            transaction_count: 0,
            executed_senders: HashSet::new(),
            max_da_block_size,
        }
    }

    /// Returns true if a pool transaction would exceed remaining block gas or DA size.
    fn is_tx_over_limits(
        &self,
        version: &Version,
        tx_gas_limit: u64,
        tx_size: u64,
        block_gas_limit: u64,
    ) -> bool {
        self.gas_pool
            .check(version, block_gas_limit, tx_gas_limit, false)
            .is_err()
            || self.exceeds_da_limit(tx_size)
    }

    /// Check the encoded L2 bytes from both sources. Overflow exceeds any configured limit.
    fn exceeds_da_limit(&self, tx_size: u64) -> bool {
        self.max_da_block_size.is_some_and(|limit| {
            self.cumulative_da_bytes_used
                .checked_add(tx_size)
                .is_none_or(|total| total > limit)
        })
    }
}

/// Builds the payload on top of the state.
fn build_payload_inner<'a, DB, BestTxs, Client, Pool>(
    db: DB,
    state_provider: &(impl StateProvider + ?Sized),
    client: &Client,
    pool: &Pool,
    ctx: MorphPayloadBuilderCtx,
    best: impl FnOnce(BestTransactionsAttributes) -> BestTxs + Send + Sync + 'a,
    mut state_root_handle: Option<reth_trie_parallel::state_root_task::PayloadStateRootHandle>,
) -> Result<BuildOutcomeKind<MorphBuiltPayload>, PayloadBuilderError>
where
    DB: Database + 'a,
    BestTxs: PayloadTransactions<Transaction: PoolTransaction<Consensus = MorphTxEnvelope>> + 'a,
    Client: StateProviderFactory,
    Pool: TransactionPool<Transaction: PoolTransaction<Consensus = MorphTxEnvelope>>,
{
    let build_started = Instant::now();
    let attributes = ctx.attributes();

    tracing::debug!(
        target: "payload_builder",
        id = %ctx.payload_id(),
        parent_hash = ?ctx.parent().hash(),
        parent_number = ctx.parent().number(),
        "building new payload"
    );

    // Build next block env attributes
    let next_block_attrs = MorphNextBlockEnvAttributes {
        inner: NextBlockEnvAttributes {
            timestamp: attributes.timestamp,
            suggested_fee_recipient: attributes.suggested_fee_recipient,
            prev_randao: attributes.prev_randao,
            gas_limit: ctx
                .builder_config
                .next_header_gas_limit(ctx.parent().gas_limit(), attributes.gas_limit),
            withdrawals: Some(attributes.withdrawals.clone()),
            parent_beacon_block_root: attributes.parent_beacon_block_root,
            extra_data: Default::default(),
            // Morph L2 has no PoS slot semantics; field added in alloy 2.0.
            slot_number: None,
        },
        base_fee_per_gas: attributes.base_fee_per_gas,
    };

    // Create block builder
    let mut builder = ctx
        .evm_config
        .builder_for_next_block(db, ctx.parent(), next_block_attrs)
        .map_err(PayloadBuilderError::other)?;

    // If the engine tree provided a sparse-trie state root handle, wire the
    // state hook so per-tx state diffs stream to the background trie task
    // during execution. The final `state_root()` recv() at finish time will
    // return quickly since most work is done concurrently.
    if let Some(handle) = state_root_handle.as_mut() {
        let mut hook = handle.take_state_hook();
        builder.set_state_hook(move |state| hook.on_state(state));
    }

    // 1. Apply pre-execution changes (system contracts, etc.)
    builder.apply_pre_execution_changes().map_err(|err| {
        tracing::warn!(target: "payload_builder", %err, "failed to apply pre-execution changes");
        PayloadBuilderError::Internal(err.into())
    })?;

    // Initialize next_l1_message_index from parent header
    let mut info = ExecutionInfo::new(
        ctx.parent().next_l1_msg_index,
        ctx.builder_config.max_da_block_size,
    );
    let base_fee = builder.evm_env().block_base_fee();
    let block_gas_limit = builder
        .evm_env()
        .block_env()
        .gas_limit
        .saturating_to::<u64>();

    // Create breaker for early exit from pool transaction execution
    let min_tx_gas = min_tx_gas(builder.evm_env().version());
    let breaker = ctx.builder_config.breaker(block_gas_limit, min_tx_gas);

    // Execute the supplied transactions (L1 messages must form a sequential prefix).
    let txs_all_started = Instant::now();
    let mut executed_txs = ctx.execute_supplied_transactions(&mut builder, &mut info)?;

    // Append the best pool transactions, unless the caller demanded a deterministic build.
    //
    // Derivation (`engine_newSafeL2Block`) sets `no_tx_pool`: a follower's pool holds
    // gossiped transactions that the sequencer committed to *later* blocks, so appending
    // them here would fork the follower off the sequencer chain.
    if ctx.attributes().include_tx_pool() {
        let best_txs = best(ctx.best_transaction_attributes(base_fee));
        if ctx
            .execute_pool_transactions(
                &mut builder,
                &mut info,
                &mut executed_txs,
                best_txs,
                client,
                pool,
                &breaker,
            )?
            .is_some()
        {
            // Check if it was a cancellation or just breaker triggered
            if ctx.cancel.is_cancelled() {
                return Ok(BuildOutcomeKind::Cancelled);
            }
            // Breaker triggered - continue with current transactions
            tracing::debug!(
                target: "payload_builder",
                elapsed = ?breaker.elapsed(),
                cumulative_gas_used = info.cumulative_gas_used,
                gas_pool_used = info.gas_pool.max_used(),
                cumulative_da_bytes_used = info.cumulative_da_bytes_used,
                tx_count = executed_txs.len(),
                "breaker stopped pool execution, finalizing payload"
            );
        }
    } else {
        tracing::debug!(
            target: "payload_builder",
            tx_count = executed_txs.len(),
            "skipping txpool inclusion: deterministic build requested"
        );
    }

    // Record total transaction execution time.
    ctx.metrics
        .commit_txs_all_duration_seconds
        .record(txs_all_started.elapsed());

    // Check if this payload is better than the previous one
    if !ctx.is_better_payload(info.total_fees) {
        return Ok(BuildOutcomeKind::Aborted {
            fees: info.total_fees,
        });
    }

    // Read withdraw_trie_root from L2MessageQueue contract storage
    // This must be done before finish() consumes the builder
    let withdraw_trie_root =
        read_withdraw_trie_root(builder.evm_mut().state_mut()).map_err(|err| {
            PayloadBuilderError::other(MorphPayloadBuilderError::Storage(err.to_string()))
        })?;

    // 6. Finish building the block.
    //
    // Finishing consumes the executor, which drops the state hook and so signals
    // FinishedStateUpdates to the background sparse trie task before the closure waits
    // for the final root. Fall back to a synchronous state root if the task fails.
    let BlockBuilderOutcome {
        execution_result,
        execution_state,
        hashed_state,
        trie_updates,
        mut block,
        block_access_list: _,
    } = if let Some(mut handle) = state_root_handle {
        builder.finish_with_state_root(state_provider, |_| match handle.state_root() {
            Ok(outcome) => Ok(Some((
                outcome.state_root,
                Arc::unwrap_or_clone(outcome.trie_updates),
            ))),
            Err(err) => {
                tracing::warn!(
                    target: "payload_builder",
                    id = %ctx.payload_id(),
                    %err,
                    "sparse trie task failed, falling back to sync state root",
                );
                Ok(None)
            }
        })?
    } else {
        builder.finish(state_provider, None)?
    };

    // Update MorphHeader with next_l1_msg_index.
    // Since hash_slow() only hashes the inner header, we can update the
    // MorphHeader's L2-specific fields without changing the block hash.
    let (mut morph_block, senders) = block.split();
    morph_block = morph_block.map_header(|mut header: MorphHeader| {
        header.next_l1_msg_index = info.next_l1_message_index;
        header
    });
    block = RecoveredBlock::new_unhashed(morph_block, senders);

    // Get the sealed block from the recovered block
    let sealed_block = Arc::new(block.sealed_block().clone());
    let header = sealed_block.header();

    tracing::debug!(
        target: "payload_builder",
        id = %ctx.payload_id(),
        sealed_block_header = ?header,
        "sealed built block"
    );

    // Build ExecutableL2Data from the sealed block
    // ExecutableL2Data expects raw 256-byte bloom, not RLP-encoded bytes.
    let logs_bloom_bytes = header.logs_bloom().as_slice().to_vec();
    let has_transactions = !executed_txs.is_empty();

    let executable_data = ExecutableL2Data {
        parent_hash: header.parent_hash(),
        miner: header.beneficiary(),
        number: header.number(),
        gas_limit: header.gas_limit(),
        base_fee_per_gas: header.base_fee_per_gas().map(|f| f as u128),
        timestamp: header.timestamp(),
        transactions: executed_txs,
        state_root: header.state_root(),
        gas_used: execution_result.gas_used,
        receipts_root: header.receipts_root(),
        logs_bloom: Bytes::from(logs_bloom_bytes),
        withdraw_trie_root,
        next_l1_message_index: info.next_l1_message_index,
        hash: sealed_block.hash(),
    };

    // reth inserts every resolved payload into the engine tree as an already-executed
    // block, and the tree only prunes such non-canonical blocks below a finalized block.
    // A sequencer assembles a candidate on every fast tick, discards the empty ones
    // without telling the EL, and never receives a finalized tag, so pre-inserted empty
    // candidates would stay in memory for the life of the process. Empty blocks
    // therefore carry no execution artifacts: the ones the CL does commit are executed
    // again on import, which costs nothing for a block without transactions. Blocks
    // with transactions keep the artifacts so their import remains a no-op.
    let executed = has_transactions.then(|| {
        let execution_output = BlockExecutionOutput {
            result: execution_result,
            state: execution_state,
        };
        BuiltPayloadExecutedBlock {
            recovered_block: Arc::new(block),
            execution_output: Arc::new(execution_output),
            // Keep unsorted; conversion to sorted is deferred until required.
            hashed_state: Arc::new(hashed_state),
            trie_updates: Arc::new(trie_updates),
        }
    });

    let payload = MorphBuiltPayload::new(
        ctx.payload_id(),
        sealed_block,
        info.total_fees,
        executable_data,
        executed,
    );

    // Only record block_transactions for successfully built payloads (not Aborted or Cancelled).
    ctx.metrics
        .block_transactions
        .set(info.transaction_count as f64);
    ctx.metrics
        .payload_build_duration_seconds
        .record(build_started.elapsed());

    Ok(BuildOutcomeKind::Better { payload })
}

#[cfg(test)]
mod tests {
    use super::*;
    use evm2::SpecId;
    use reth_chainspec::MIN_TRANSACTION_GAS;
    use reth_evm::GasOutput;

    // =========================================================================
    // ExecutionInfo tests
    // =========================================================================

    #[test]
    fn test_execution_info_default() {
        let info = ExecutionInfo::default();
        assert_eq!(info.cumulative_gas_used, 0);
        assert_eq!(info.gas_pool, BlockGasPool::default());
        assert_eq!(info.cumulative_da_bytes_used, 0);
        assert_eq!(info.total_fees, U256::ZERO);
        assert_eq!(info.next_l1_message_index, 0);
        assert_eq!(info.transaction_count, 0);
        assert_eq!(info.max_da_block_size, None);
    }

    #[test]
    fn test_execution_info_new_with_l1_index() {
        let info = ExecutionInfo::new(42, Some(720 * 1024));
        assert_eq!(info.next_l1_message_index, 42);
        assert_eq!(info.cumulative_gas_used, 0);
        assert_eq!(info.gas_pool, BlockGasPool::default());
        assert_eq!(info.cumulative_da_bytes_used, 0);
        assert_eq!(info.total_fees, U256::ZERO);
        assert_eq!(info.transaction_count, 0);
        assert_eq!(info.max_da_block_size, Some(720 * 1024));
    }

    #[test]
    fn test_execution_info_new_with_zero_index() {
        let info = ExecutionInfo::new(0, None);
        assert_eq!(info.next_l1_message_index, 0);
    }

    #[test]
    fn test_execution_info_new_with_max_index() {
        let info = ExecutionInfo::new(u64::MAX, None);
        assert_eq!(info.next_l1_message_index, u64::MAX);
    }

    // =========================================================================
    // is_tx_over_limits tests
    // =========================================================================

    /// A pool with `used` gas taken by regular transactions.
    fn gas_pool(used: u64) -> BlockGasPool {
        let mut pool = BlockGasPool::default();
        pool.consume(0, false, &GasOutput::new(used, 0));
        pool
    }

    /// Checks the limits under the rules of a fork without state gas.
    fn is_tx_over_limits(
        info: &ExecutionInfo,
        tx_gas_limit: u64,
        tx_size: u64,
        block_gas_limit: u64,
    ) -> bool {
        let version = Version::base(SpecId::OSAKA);
        info.is_tx_over_limits(version, tx_gas_limit, tx_size, block_gas_limit)
    }

    #[test]
    fn test_is_tx_over_limits_within_gas() {
        let info = ExecutionInfo {
            gas_pool: gas_pool(100_000),
            ..Default::default()
        };
        // tx_gas + gas_pool_used = 100_000 + 21_000 = 121_000, block limit = 30_000_000
        assert!(!is_tx_over_limits(&info, 21_000, 100, 30_000_000));
    }

    #[test]
    fn test_is_tx_over_limits_exceeds_gas_limit() {
        let info = ExecutionInfo {
            gas_pool: gas_pool(29_990_000),
            ..Default::default()
        };
        // tx_gas + gas_pool_used = 29_990_000 + 21_000 = 30_011_000 > 30_000_000
        assert!(is_tx_over_limits(&info, 21_000, 100, 30_000_000));
    }

    #[test]
    fn test_is_tx_over_limits_exactly_at_gas_limit() {
        let info = ExecutionInfo {
            gas_pool: gas_pool(29_979_000),
            ..Default::default()
        };
        // tx_gas + gas_pool_used = 29_979_000 + 21_000 = 30_000_000 == block limit
        // Uses > comparison, so exactly at limit is NOT over
        assert!(!is_tx_over_limits(&info, 21_000, 100, 30_000_000));
    }

    #[test]
    fn test_is_tx_over_limits_one_over_gas_limit() {
        let info = ExecutionInfo {
            gas_pool: gas_pool(29_979_001),
            ..Default::default()
        };
        // tx_gas + gas_pool_used = 29_979_001 + 21_000 = 30_000_001 > 30_000_000
        assert!(is_tx_over_limits(&info, 21_000, 100, 30_000_000));
    }

    #[test]
    fn test_is_tx_over_limits_zero_gas_tx() {
        let info = ExecutionInfo::default();
        assert!(!is_tx_over_limits(&info, 0, 0, 30_000_000));
    }

    #[test]
    fn test_is_tx_over_limits_zero_block_gas_limit() {
        let info = ExecutionInfo::default();
        assert!(is_tx_over_limits(&info, 1, 0, 0));
        // 0 > 0 is false
        assert!(!is_tx_over_limits(&info, 0, 0, 0));
    }

    #[test]
    fn test_is_tx_over_limits_gas_sum_overflow() {
        let info = ExecutionInfo {
            gas_pool: gas_pool(1),
            ..Default::default()
        };
        // Wrapping would yield 0 and wrongly report "fits"; overflow must count as over.
        assert!(is_tx_over_limits(&info, u64::MAX, 0, 30_000_000));
    }

    #[test]
    fn test_is_tx_over_limits_exceeds_da_limit() {
        let info = ExecutionInfo {
            cumulative_da_bytes_used: 700_000,
            max_da_block_size: Some(720 * 1024),
            ..Default::default()
        };
        // 700_000 + 40_000 = 740_000 > 737_280
        assert!(is_tx_over_limits(&info, 21_000, 40_000, 30_000_000));
        // 700_000 + 10_000 = 710_000 < 737_280
        assert!(!is_tx_over_limits(&info, 21_000, 10_000, 30_000_000));
        assert!(!is_tx_over_limits(&info, 21_000, 37_280, 30_000_000));
        assert!(is_tx_over_limits(&info, 21_000, 37_281, 30_000_000));
    }

    #[test]
    fn test_is_tx_over_limits_da_limit_none_ignores_da() {
        let info = ExecutionInfo {
            cumulative_da_bytes_used: u64::MAX,
            max_da_block_size: None,
            ..Default::default()
        };
        assert!(!is_tx_over_limits(&info, 21_000, 1_000, 30_000_000));
    }

    #[test]
    fn test_is_tx_over_limits_da_sum_overflow() {
        let info = ExecutionInfo {
            cumulative_da_bytes_used: 1,
            max_da_block_size: Some(720 * 1024),
            ..Default::default()
        };
        assert!(is_tx_over_limits(&info, 21_000, u64::MAX, 30_000_000));
    }

    // =========================================================================
    // MorphPayloadBuilder constructor tests
    // =========================================================================

    fn test_evm_config() -> MorphEvmConfig {
        MorphEvmConfig::new_with_default_factory(morph_chainspec::MORPH_MAINNET.clone())
    }

    #[test]
    fn test_morph_payload_builder_new_default_config() {
        let builder = MorphPayloadBuilder::<(), ()>::new((), test_evm_config(), ());
        assert_eq!(builder.config, MorphBuilderConfig::default());
    }

    #[test]
    fn test_morph_payload_builder_with_config() {
        let config = MorphBuilderConfig::default().with_gas_limit(10_000_000);
        let builder =
            MorphPayloadBuilder::<(), ()>::with_config((), test_evm_config(), (), config.clone());
        assert_eq!(builder.config, config);
    }

    #[test]
    fn test_morph_payload_builder_set_config() {
        let builder = MorphPayloadBuilder::<(), ()>::new((), test_evm_config(), ());
        let config = MorphBuilderConfig::default().with_gas_limit(5_000_000);
        let builder = builder.set_config(config.clone());
        assert_eq!(builder.config, config);
    }

    // =========================================================================
    // MorphPayloadBuilderCtx helper tests
    // =========================================================================

    fn test_ctx(best_payload: Option<MorphBuiltPayload>) -> MorphPayloadBuilderCtx {
        let attrs = MorphPayloadBuilderAttributes::try_new(
            B256::ZERO,
            morph_payload_types::MorphPayloadAttributes::default(),
            morph_payload_types::MORPH_PAYLOAD_BUILDER_VERSION,
        )
        .unwrap();
        let payload_id = attrs.payload_id();
        MorphPayloadBuilderCtx {
            evm_config: test_evm_config(),
            config: PayloadConfig::new(
                Arc::new(SealedHeader::seal_slow(MorphHeader::default())),
                attrs,
                payload_id,
            ),
            cancel: Default::default(),
            best_payload,
            builder_config: MorphBuilderConfig::default(),
            can_evict_from_pool: true,
            metrics: MorphPayloadBuilderMetrics::default(),
        }
    }

    #[test]
    fn test_best_transaction_attributes() {
        let ctx = test_ctx(None);
        let attrs = ctx.best_transaction_attributes(7_000_000_000);
        assert_eq!(attrs.basefee, 7_000_000_000);
        assert!(attrs.blob_fee.is_none());
    }

    #[test]
    fn test_is_better_payload_no_previous() {
        let ctx = test_ctx(None);
        assert!(ctx.is_better_payload(U256::ZERO));
        assert!(ctx.is_better_payload(U256::from(100)));
    }

    #[test]
    fn test_payload_id_is_deterministic() {
        let ctx = test_ctx(None);
        let id1 = ctx.payload_id();
        let id2 = ctx.payload_id();
        assert_eq!(id1, id2);
    }

    #[test]
    fn test_parent_returns_correct_header() {
        let ctx = test_ctx(None);
        assert_eq!(ctx.parent().number(), 0);
    }

    // =========================================================================
    // read_withdraw_trie_root tests (requires mock DB)
    // =========================================================================

    fn state_with_withdraw_trie_root(value: U256) -> State<'static> {
        let mut db = evm2::evm::InMemoryDB::default();
        db.insert_account_storage(
            &L2_MESSAGE_QUEUE_ADDRESS,
            &L2_MESSAGE_QUEUE_WITHDRAW_TRIE_ROOT_SLOT,
            &value,
        );
        State::new(db)
    }

    #[test]
    fn test_read_withdraw_trie_root_zero() {
        let mut state = state_with_withdraw_trie_root(U256::ZERO);
        let root = read_withdraw_trie_root(&mut state).unwrap();
        assert_eq!(root, B256::ZERO);
    }

    #[test]
    fn test_read_withdraw_trie_root_nonzero() {
        let expected = B256::from([0xAB; 32]);
        let mut state = state_with_withdraw_trie_root(expected.into());
        let root = read_withdraw_trie_root(&mut state).unwrap();
        assert_eq!(root, expected);
    }

    #[test]
    fn test_read_withdraw_trie_root_max_value() {
        let mut state = state_with_withdraw_trie_root(U256::MAX);
        let root = read_withdraw_trie_root(&mut state).unwrap();
        assert_eq!(root, B256::from(U256::MAX));
    }

    // =========================================================================
    // Shared scripted test helpers for M-H09, M-H10, and M-M12
    // =========================================================================

    /// Mirrors `morph_evm::block::MorphInvalidTxError`: wraps [`HandlerError`] and exposes it
    /// via `as_any()` so `is_evictable_token_fee_error` exercises the real production downcast.
    #[derive(Debug)]
    struct TestInvalidTxError(HandlerError);

    impl core::fmt::Display for TestInvalidTxError {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            self.0.fmt(f)
        }
    }

    impl core::error::Error for TestInvalidTxError {}

    impl InvalidTxError for TestInvalidTxError {
        fn is_nonce_too_low(&self) -> bool {
            matches!(self.0, HandlerError::InvalidNonce { expected, got } if got < expected)
        }

        fn is_gas_limit_too_high(&self) -> bool {
            matches!(
                self.0,
                HandlerError::GasLimitMoreThanBlock { .. }
                    | HandlerError::TxGasLimitGreaterThanCap { .. }
                    | HandlerError::IntrinsicGasGreaterThanCap { .. }
            )
        }

        fn is_gas_limit_too_low(&self) -> bool {
            matches!(
                self.0,
                HandlerError::IntrinsicGasTooLow { .. } | HandlerError::GasLimitBelowFloor { .. }
            )
        }

        fn as_any(&self) -> &(dyn std::any::Any + 'static) {
            &self.0
        }
    }

    struct ScriptedBlockBuilder {
        evm_env: morph_evm::MorphEvmEnv,
        outcomes: std::collections::HashMap<B256, Result<u64, HandlerError>>,
        executed_count: usize,
    }

    impl ScriptedBlockBuilder {
        fn new(outcomes: std::collections::HashMap<B256, Result<u64, HandlerError>>) -> Self {
            let header = MorphHeader {
                inner: alloy_consensus::Header {
                    gas_limit: 30_000_000,
                    base_fee_per_gas: Some(1),
                    timestamp: 1_800_000_000,
                    ..Default::default()
                },
                ..Default::default()
            };
            let evm_env = test_evm_config().evm_env(&header).expect("evm_env");
            Self {
                evm_env,
                outcomes,
                executed_count: 0,
            }
        }
    }

    impl BlockBuilder for ScriptedBlockBuilder {
        type Primitives = morph_primitives::MorphPrimitives;
        type Executor = morph_evm::MorphBlockExecutor<'static>;
        type EvmEnv = morph_evm::MorphEvmEnv;

        fn evm_env(&self) -> &Self::EvmEnv {
            &self.evm_env
        }

        fn apply_pre_execution_changes(&mut self) -> Result<(), BlockExecutionError> {
            Ok(())
        }

        fn execute_transaction_with_commit_condition(
            &mut self,
            tx: impl reth_evm::ExecutorTx<Self::Executor>,
            _f: impl FnOnce(
                &evm2::TxResult<morph_evm::MorphEvmTypes>,
                evm2::TxStateChanges<'_>,
            ) -> reth_evm::CommitChanges,
        ) -> Result<Option<reth_evm::GasOutput>, BlockExecutionError> {
            use reth_evm::RecoveredTx as _;
            self.executed_count += 1;
            let (_tx_env, recovered) = tx.into_parts();
            let hash = *recovered.tx().tx_hash();
            match self.outcomes.remove(&hash).expect("scripted outcome") {
                Ok(gas_used) => Ok(Some(reth_evm::GasOutput::new(gas_used, 0))),
                Err(err) => Err(BlockExecutionError::Validation(
                    BlockValidationError::InvalidTx {
                        hash,
                        error: Box::new(TestInvalidTxError(err)),
                    },
                )),
            }
        }

        fn execute_transaction_with_result_closure(
            &mut self,
            _tx: impl reth_evm::ExecutorTx<Self::Executor>,
            _f: impl FnOnce(&morph_evm::MorphTxResult),
        ) -> Result<reth_evm::GasOutput, BlockExecutionError> {
            unreachable!()
        }

        fn finish_with_state_root(
            self,
            _state_provider: impl StateProvider,
            _state_root: impl FnOnce(
                &BlockExecutionOutput<morph_primitives::MorphReceipt>,
            ) -> Result<
                Option<(B256, reth_trie_common::updates::TrieUpdates)>,
                BlockExecutionError,
            >,
        ) -> Result<BlockBuilderOutcome<Self::Primitives>, BlockExecutionError> {
            unreachable!()
        }

        fn executor_mut(&mut self) -> &mut Self::Executor {
            unreachable!()
        }

        fn executor(&self) -> &Self::Executor {
            unreachable!()
        }

        fn into_executor(self) -> Self::Executor {
            unreachable!()
        }
    }

    struct ScriptedPoolTxs {
        txs: std::collections::VecDeque<morph_txpool::MorphPooledTransaction>,
        marked_invalid: Vec<(Address, u64)>,
    }

    impl PayloadTransactions for ScriptedPoolTxs {
        type Transaction = morph_txpool::MorphPooledTransaction;

        fn next(&mut self, _ctx: ()) -> Option<Self::Transaction> {
            self.txs.pop_front()
        }

        fn mark_invalid(&mut self, sender: Address, nonce: u64) {
            self.marked_invalid.push((sender, nonce));
        }
    }

    fn test_ctx_with_timestamp_and_txs(
        timestamp: u64,
        transactions: Vec<Bytes>,
    ) -> MorphPayloadBuilderCtx {
        let mut rpc_attrs = morph_payload_types::MorphPayloadAttributes::default();
        rpc_attrs.inner.timestamp = timestamp;
        rpc_attrs.transactions = Some(transactions);
        let attrs = MorphPayloadBuilderAttributes::try_new(
            B256::ZERO,
            rpc_attrs,
            morph_payload_types::MORPH_PAYLOAD_BUILDER_VERSION,
        )
        .unwrap();
        let payload_id = attrs.payload_id();
        MorphPayloadBuilderCtx {
            evm_config: test_evm_config(),
            config: PayloadConfig::new(
                Arc::new(SealedHeader::seal_slow(MorphHeader::default())),
                attrs,
                payload_id,
            ),
            cancel: Default::default(),
            best_payload: None,
            builder_config: MorphBuilderConfig::default(),
            can_evict_from_pool: true,
            metrics: MorphPayloadBuilderMetrics::default(),
        }
    }

    // =========================================================================
    // M-H09: Pre-execution queue_index validation & overflow protection tests
    // =========================================================================

    #[test]
    fn test_execute_supplied_transactions_rejects_bad_queue_index_before_execution() {
        use alloy_consensus::Sealable;
        use morph_primitives::TxL1Msg;

        let l1_msg = TxL1Msg {
            queue_index: 5,
            gas_limit: 50_000,
            to: Address::repeat_byte(0xaa),
            value: U256::ZERO,
            sender: Address::repeat_byte(0xbb),
            input: Bytes::new(),
        };
        let encoded = Bytes::from(MorphTxEnvelope::L1Msg(l1_msg.seal_slow()).encoded_2718());
        let ctx = test_ctx_with_timestamp_and_txs(1_800_000_000, vec![encoded]);
        let mut builder = ScriptedBlockBuilder::new(std::collections::HashMap::new());
        let mut info = ExecutionInfo::new(0, None);

        let err = ctx
            .execute_supplied_transactions(&mut builder, &mut info)
            .expect_err("non-sequential queue_index must be rejected");
        assert!(
            err.to_string()
                .contains("invalid L1 message queue index: expected 0, got 5"),
            "unexpected error: {err}"
        );
        assert_eq!(
            builder.executed_count, 0,
            "bad queue_index must be rejected before EVM execution"
        );
    }

    #[test]
    fn test_execute_supplied_transactions_rejects_queue_index_overflow() {
        use alloy_consensus::Sealable;
        use morph_primitives::TxL1Msg;

        let l1_msg = TxL1Msg {
            queue_index: u64::MAX,
            gas_limit: 50_000,
            to: Address::repeat_byte(0xaa),
            value: U256::ZERO,
            sender: Address::repeat_byte(0xbb),
            input: Bytes::new(),
        };
        let encoded = Bytes::from(MorphTxEnvelope::L1Msg(l1_msg.seal_slow()).encoded_2718());
        let ctx = test_ctx_with_timestamp_and_txs(1_800_000_000, vec![encoded]);
        let mut builder = ScriptedBlockBuilder::new(std::collections::HashMap::new());
        let mut info = ExecutionInfo::new(u64::MAX, None);

        let err = ctx
            .execute_supplied_transactions(&mut builder, &mut info)
            .expect_err("u64::MAX queue_index overflow must be rejected cleanly");
        assert!(
            err.to_string().contains("queue index overflow"),
            "unexpected error: {err}"
        );
        assert_eq!(
            builder.executed_count, 0,
            "overflowing queue_index must be rejected before EVM execution"
        );
    }

    // =========================================================================
    // M-H10: MorphTx hardfork & structural validation tests
    // =========================================================================

    #[test]
    fn test_validate_morph_tx_for_block_enforces_hardfork_gates_and_validate() {
        use alloy_consensus::Signed;
        use alloy_primitives::{Signature, TxKind};
        use morph_primitives::TxMorph;

        let chain_spec = morph_chainspec::MORPH_MAINNET.as_ref();
        // Mainnet fork timestamps: emerald=1767765600, jade=1775628000, celadon=1793772000
        let pre_emerald = 1_767_765_599;
        let pre_jade = 1_775_627_999;
        let pre_celadon = 1_793_771_999;
        let celadon = 1_793_772_000;

        let wrap = |tx: TxMorph| {
            MorphTxEnvelope::Morph(Signed::new_unchecked(
                tx,
                Signature::test_signature(),
                B256::repeat_byte(0x01),
            ))
        };

        let v0 = wrap(TxMorph {
            chain_id: 2818,
            gas_limit: 50_000,
            max_fee_per_gas: 100,
            max_priority_fee_per_gas: 10,
            to: TxKind::Call(Address::repeat_byte(0xee)),
            fee_token_id: 1,
            version: 0,
            ..Default::default()
        });
        let v1 = wrap(TxMorph {
            chain_id: 2818,
            gas_limit: 50_000,
            max_fee_per_gas: 100,
            max_priority_fee_per_gas: 10,
            to: TxKind::Call(Address::repeat_byte(0xee)),
            fee_token_id: 0,
            version: MORPH_TX_VERSION_1,
            ..Default::default()
        });
        let v2 = wrap(TxMorph {
            chain_id: 2818,
            gas_limit: 50_000,
            max_fee_per_gas: 100,
            max_priority_fee_per_gas: 10,
            to: TxKind::Call(Address::repeat_byte(0xee)),
            fee_token_id: 0,
            version: MORPH_TX_VERSION_2,
            ..Default::default()
        });
        let bad_v1_fee_limit = wrap(TxMorph {
            chain_id: 2818,
            gas_limit: 50_000,
            max_fee_per_gas: 100,
            max_priority_fee_per_gas: 10,
            to: TxKind::Call(Address::repeat_byte(0xee)),
            fee_token_id: 0,
            fee_limit: U256::from(100),
            version: MORPH_TX_VERSION_1,
            ..Default::default()
        });

        // Pre-Emerald rejects every MorphTx version.
        assert!(validate_morph_tx_for_block(&v0, chain_spec, pre_emerald).is_err());
        assert!(validate_morph_tx_for_block(&v1, chain_spec, pre_emerald).is_err());
        assert!(validate_morph_tx_for_block(&v2, chain_spec, pre_emerald).is_err());

        // Emerald (pre-Jade) permits V0, rejects V1 & V2.
        assert!(validate_morph_tx_for_block(&v0, chain_spec, pre_jade).is_ok());
        assert!(validate_morph_tx_for_block(&v1, chain_spec, pre_jade).is_err());
        assert!(validate_morph_tx_for_block(&v2, chain_spec, pre_jade).is_err());

        // Jade (pre-Celadon) permits V0 & V1, rejects V2.
        assert!(validate_morph_tx_for_block(&v0, chain_spec, pre_celadon).is_ok());
        assert!(validate_morph_tx_for_block(&v1, chain_spec, pre_celadon).is_ok());
        assert!(validate_morph_tx_for_block(&v2, chain_spec, pre_celadon).is_err());

        // Celadon permits V2, but structural `TxMorph::validate()` still rejects bad fields.
        assert!(validate_morph_tx_for_block(&v2, chain_spec, celadon).is_ok());
        assert!(validate_morph_tx_for_block(&bad_v1_fee_limit, chain_spec, celadon).is_err());
    }

    #[test]
    fn test_execute_pool_transactions_skips_pre_celadon_v2_without_executing_or_evicting() {
        use alloy_consensus::Signed;
        use alloy_primitives::{Signature, TxKind};
        use morph_primitives::TxMorph;
        use morph_txpool::MorphPooledTransaction;
        use reth_primitives_traits::Recovered;

        let sender_v2 = Address::repeat_byte(0x11);
        let sender_v1 = Address::repeat_byte(0x22);

        let v2_tx = TxMorph {
            chain_id: 2818,
            nonce: 0,
            gas_limit: 50_000,
            max_fee_per_gas: 100,
            max_priority_fee_per_gas: 10,
            to: TxKind::Call(Address::repeat_byte(0xee)),
            fee_token_id: 0,
            version: MORPH_TX_VERSION_2,
            ..Default::default()
        };
        let v2_hash = B256::repeat_byte(0xaa);
        let v2_rec = Recovered::new_unchecked(
            MorphTxEnvelope::Morph(Signed::new_unchecked(
                v2_tx,
                Signature::test_signature(),
                v2_hash,
            )),
            sender_v2,
        );
        let v2_len = v2_rec.encode_2718_len();
        let v2_pooled = MorphPooledTransaction::new(v2_rec, v2_len);

        let v1_tx = TxMorph {
            chain_id: 2818,
            nonce: 0,
            gas_limit: 50_000,
            max_fee_per_gas: 100,
            max_priority_fee_per_gas: 10,
            to: TxKind::Call(Address::repeat_byte(0xee)),
            fee_token_id: 0,
            version: MORPH_TX_VERSION_1,
            ..Default::default()
        };
        let v1_hash = B256::repeat_byte(0xbb);
        let v1_rec = Recovered::new_unchecked(
            MorphTxEnvelope::Morph(Signed::new_unchecked(
                v1_tx,
                Signature::test_signature(),
                v1_hash,
            )),
            sender_v1,
        );
        let v1_len = v1_rec.encode_2718_len();
        let v1_pooled = MorphPooledTransaction::new(v1_rec, v1_len);

        // Only v1_hash has a scripted outcome; if v2 were executed it would panic.
        let mut outcomes = std::collections::HashMap::new();
        outcomes.insert(v1_hash, Ok(21_000));
        let mut builder = ScriptedBlockBuilder::new(outcomes);
        let mut info = ExecutionInfo::default();
        let mut executed_txs = Vec::new();
        let best_txs = ScriptedPoolTxs {
            txs: std::collections::VecDeque::from([v2_pooled, v1_pooled]),
            marked_invalid: Vec::new(),
        };
        // Pre-Celadon, post-Jade timestamp on MORPH_MAINNET.
        let ctx = test_ctx_with_timestamp_and_txs(1_793_771_999, vec![]);
        let breaker = ctx.builder_config.breaker(30_000_000, MIN_TRANSACTION_GAS);
        let mut evicted = Vec::new();

        ctx.execute_pool_transactions_with_evictor(
            &mut builder,
            &mut info,
            &mut executed_txs,
            best_txs,
            &breaker,
            || true,
            |hash| evicted.push(hash),
        )
        .expect("pool execution should complete");

        assert_eq!(
            builder.executed_count, 1,
            "only V1 should execute; V2 must be skipped pre-Celadon"
        );
        assert_eq!(executed_txs.len(), 1);
        assert!(
            evicted.is_empty(),
            "fork-gated skip during reorg build must not evict from pool"
        );
    }

    #[test]
    fn supplied_l2_over_da_limit_is_rejected_before_execution() {
        let tx = pool_tx(0, EXISTING, 0, 30_000).into_consensus();
        let encoded = Bytes::from(tx.encoded_2718());
        let mut info = ExecutionInfo::new(0, Some(encoded.len() as u64 - 1));
        let ctx = test_ctx_with_timestamp_and_txs(1_800_000_000, vec![encoded]);
        let mut builder = ScriptedBlockBuilder::new(Default::default());
        let error = ctx
            .execute_supplied_transactions(&mut builder, &mut info)
            .expect_err("the supplied L2 transaction exceeds the block DA limit");
        assert!(error.to_string().contains("block DA limit"), "{error}");
        assert_eq!(builder.executed_count, 0);
        assert_eq!(info.cumulative_da_bytes_used, 0);
    }

    #[test]
    fn test_execute_supplied_transactions_rejects_pre_celadon_v2_before_execution() {
        use alloy_consensus::Signed;
        use alloy_primitives::{Signature, TxKind};
        use morph_primitives::TxMorph;

        let v2_tx = TxMorph {
            chain_id: 2818,
            nonce: 0,
            gas_limit: 50_000,
            max_fee_per_gas: 100,
            max_priority_fee_per_gas: 10,
            to: TxKind::Call(Address::repeat_byte(0xee)),
            fee_token_id: 0,
            version: MORPH_TX_VERSION_2,
            ..Default::default()
        };
        let encoded = Bytes::from(
            MorphTxEnvelope::Morph(Signed::new_unchecked(
                v2_tx,
                Signature::test_signature(),
                B256::repeat_byte(0xcc),
            ))
            .encoded_2718(),
        );
        // Pre-Celadon timestamp on MORPH_MAINNET.
        let ctx = test_ctx_with_timestamp_and_txs(1_793_771_999, vec![encoded]);
        let mut builder = ScriptedBlockBuilder::new(std::collections::HashMap::new());
        let mut info = ExecutionInfo::default();

        let err = ctx
            .execute_supplied_transactions(&mut builder, &mut info)
            .expect_err("pre-Celadon supplied MorphTx V2 must be rejected");
        assert!(
            err.to_string().contains("celadon fork not reached"),
            "unexpected error: {err}"
        );
        assert_eq!(
            builder.executed_count, 0,
            "fork-invalid supplied MorphTx must be rejected before EVM execution"
        );
    }

    // =========================================================================
    // M-M12: Deterministic token-fee failure pool eviction tests
    // =========================================================================

    #[test]
    fn test_is_evictable_token_fee_error_classification() {
        let wrap = |err: HandlerError| TestInvalidTxError(err);

        // Deterministic token-fee failures MUST evict.
        assert!(is_evictable_token_fee_error(&wrap(
            MorphInvalidTransaction::TokenTransferFailed {
                reason: "reverted".into(),
            }
            .into(),
        )));
        assert!(is_evictable_token_fee_error(&wrap(
            MorphInvalidTransaction::TokenBalanceQueryFailed.into(),
        )));
        assert!(is_evictable_token_fee_error(&wrap(
            MorphInvalidTransaction::TokenNotRegistered(1).into(),
        )));
        assert!(is_evictable_token_fee_error(&wrap(
            MorphInvalidTransaction::TokenNotActive(1).into(),
        )));
        assert!(is_evictable_token_fee_error(&wrap(
            MorphInvalidTransaction::InvalidTokenConfig(1).into(),
        )));

        // InsufficientTokenBalance and standard ETH errors MUST NOT evict.
        assert!(!is_evictable_token_fee_error(&wrap(
            MorphInvalidTransaction::InsufficientTokenBalance {
                required: U256::from(100),
                available: U256::from(50),
            }
            .into(),
        )));
        assert!(!is_evictable_token_fee_error(&wrap(
            HandlerError::InvalidNonce {
                expected: 1,
                got: 0,
            },
        )));
        assert!(!is_evictable_token_fee_error(&wrap(
            HandlerError::InsufficientFunds {
                fee: U256::from(100),
                balance: U256::ZERO,
            },
        )));
    }

    #[test]
    fn test_execute_pool_transactions_evicts_only_unexecuted_senders_deterministic_token_errors() {
        use alloy_consensus::{Signed, TxEip1559};
        use alloy_primitives::{Signature, TxKind};
        use morph_primitives::TxMorph;
        use morph_txpool::MorphPooledTransaction;
        use reth_primitives_traits::Recovered;
        use std::collections::{HashMap, VecDeque};

        let make_morph_tx = |signer: Address, tx_seq: u64, tag: u8| {
            let tx = TxMorph {
                chain_id: 2818,
                nonce: tx_seq,
                gas_limit: 50_000,
                max_fee_per_gas: 100,
                max_priority_fee_per_gas: 10,
                to: TxKind::Call(Address::repeat_byte(0xee)),
                fee_token_id: 1,
                ..Default::default()
            };
            let hash = B256::repeat_byte(tag);
            let env = MorphTxEnvelope::Morph(Signed::new_unchecked(
                tx,
                Signature::test_signature(),
                hash,
            ));
            let recovered = Recovered::new_unchecked(env, signer);
            let len = recovered.encode_2718_len();
            (hash, MorphPooledTransaction::new(recovered, len))
        };

        let make_eth_tx = |signer: Address, nonce: u64, tag: u8| {
            let tx = TxEip1559 {
                chain_id: 2818,
                nonce,
                gas_limit: 21_000,
                max_fee_per_gas: 100,
                max_priority_fee_per_gas: 10,
                to: TxKind::Call(Address::repeat_byte(0xee)),
                ..Default::default()
            };
            let hash = B256::repeat_byte(tag);
            let env = MorphTxEnvelope::Eip1559(Signed::new_unchecked(
                tx,
                Signature::test_signature(),
                hash,
            ));
            let recovered = Recovered::new_unchecked(env, signer);
            let len = recovered.encode_2718_len();
            (hash, MorphPooledTransaction::new(recovered, len))
        };

        let sender_blacklisted = Address::repeat_byte(0x01);
        let sender_low_bal = Address::repeat_byte(0x02);
        let sender_already_executed = Address::repeat_byte(0x03);
        let sender_inactive = Address::repeat_byte(0x04);

        let (h_transfer_fail, tx_transfer_fail) = make_morph_tx(sender_blacklisted, 0, 0x11);
        let (h_low_bal, tx_low_bal) = make_morph_tx(sender_low_bal, 0, 0x22);
        let (h_exec_ok, tx_exec_ok) = make_eth_tx(sender_already_executed, 0, 0x33);
        let (h_exec_then_fail, tx_exec_then_fail) = make_morph_tx(sender_already_executed, 1, 0x34);
        let (h_inactive, tx_inactive) = make_morph_tx(sender_inactive, 0, 0x44);

        let mut outcomes = HashMap::new();
        outcomes.insert(
            h_transfer_fail,
            Err(MorphInvalidTransaction::TokenTransferFailed {
                reason: "blacklisted".into(),
            }
            .into()),
        );
        outcomes.insert(
            h_low_bal,
            Err(MorphInvalidTransaction::InsufficientTokenBalance {
                required: U256::from(100),
                available: U256::from(10),
            }
            .into()),
        );
        outcomes.insert(h_exec_ok, Ok(21_000));
        outcomes.insert(
            h_exec_then_fail,
            Err(MorphInvalidTransaction::TokenTransferFailed {
                reason: "post-tx state change".into(),
            }
            .into()),
        );
        outcomes.insert(
            h_inactive,
            Err(MorphInvalidTransaction::TokenNotActive(1).into()),
        );

        let mut builder = ScriptedBlockBuilder::new(outcomes);
        let mut info = ExecutionInfo::default();
        let mut executed_txs = Vec::new();
        let best_txs = ScriptedPoolTxs {
            txs: VecDeque::from([
                tx_transfer_fail,
                tx_low_bal,
                tx_exec_ok,
                tx_exec_then_fail,
                tx_inactive,
            ]),
            marked_invalid: Vec::new(),
        };
        // Post-Celadon timestamp so MorphTx hardfork gates pass.
        let ctx = test_ctx_with_timestamp_and_txs(1_800_000_000, vec![]);
        let breaker = ctx.builder_config.breaker(30_000_000, MIN_TRANSACTION_GAS);
        let mut evicted = Vec::new();

        ctx.execute_pool_transactions_with_evictor(
            &mut builder,
            &mut info,
            &mut executed_txs,
            best_txs,
            &breaker,
            || true,
            |hash| evicted.push(hash),
        )
        .expect("pool execution should complete");

        // Only sender_blacklisted (TokenTransferFailed, unexecuted) and sender_inactive
        // (TokenNotActive, unexecuted) should be evicted.
        // - sender_low_bal (InsufficientTokenBalance) must NOT be evicted.
        // - sender_already_executed nonce 1 (had nonce 0 succeed in this block) must NOT be evicted.
        assert_eq!(evicted, vec![h_transfer_fail, h_inactive]);
        assert_eq!(executed_txs.len(), 1);
    }

    #[test]
    fn test_execute_pool_transactions_does_not_evict_when_non_canonical_or_supplied_sender() {
        use alloy_consensus::{Sealable, Signed};
        use alloy_primitives::{Signature, TxKind};
        use morph_primitives::{TxL1Msg, TxMorph};
        use morph_txpool::MorphPooledTransaction;
        use reth_primitives_traits::Recovered;
        use std::collections::{HashMap, VecDeque};

        let make_morph_tx = |signer: Address, tx_seq: u64, tag: u8| {
            let tx = TxMorph {
                chain_id: 2818,
                nonce: tx_seq,
                gas_limit: 50_000,
                max_fee_per_gas: 100,
                max_priority_fee_per_gas: 10,
                to: TxKind::Call(Address::repeat_byte(0xee)),
                fee_token_id: 1,
                ..Default::default()
            };
            let hash = B256::repeat_byte(tag);
            let env = MorphTxEnvelope::Morph(Signed::new_unchecked(
                tx,
                Signature::test_signature(),
                hash,
            ));
            let recovered = Recovered::new_unchecked(env, signer);
            let len = recovered.encode_2718_len();
            (hash, MorphPooledTransaction::new(recovered, len))
        };

        // 1. Non-canonical parent build (`can_evict_from_pool == false`): never evicts.
        let sender_a = Address::repeat_byte(0x10);
        let (h_stale_inactive, tx_stale_inactive) = make_morph_tx(sender_a, 0, 0xa1);
        let mut outcomes = HashMap::new();
        outcomes.insert(
            h_stale_inactive,
            Err(MorphInvalidTransaction::TokenNotActive(1).into()),
        );
        let mut builder = ScriptedBlockBuilder::new(outcomes);
        let mut info = ExecutionInfo::default();
        let mut executed_txs = Vec::new();
        let mut ctx = test_ctx_with_timestamp_and_txs(1_800_000_000, vec![]);
        ctx.can_evict_from_pool = false;
        let breaker = ctx.builder_config.breaker(30_000_000, MIN_TRANSACTION_GAS);
        let mut evicted = Vec::new();

        ctx.execute_pool_transactions_with_evictor(
            &mut builder,
            &mut info,
            &mut executed_txs,
            ScriptedPoolTxs {
                txs: VecDeque::from([tx_stale_inactive]),
                marked_invalid: Vec::new(),
            },
            &breaker,
            || panic!("live canonical recheck should not run when can_evict_from_pool is false"),
            |hash| evicted.push(hash),
        )
        .expect("pool execution should complete");
        assert!(
            evicted.is_empty(),
            "non-canonical parent build must never evict from global pool"
        );

        // 2. Supplied L1 message from `sender_l1` seeds `info.executed_senders`, preventing
        //    eviction of a subsequent failing pool tx from `sender_l1`.
        let sender_l1 = Address::repeat_byte(0x30);
        let l1_msg = TxL1Msg {
            queue_index: 0,
            gas_limit: 50_000,
            to: Address::repeat_byte(0xaa),
            value: U256::ZERO,
            sender: sender_l1,
            input: Bytes::new(),
        };
        let l1_sealed = l1_msg.seal_slow();
        let l1_hash = l1_sealed.hash();
        let l1_encoded = Bytes::from(MorphTxEnvelope::L1Msg(l1_sealed).encoded_2718());
        let (h_l1_sender_pool_tx, tx_l1_sender_pool_tx) = make_morph_tx(sender_l1, 0, 0xc1);

        let mut outcomes = HashMap::new();
        outcomes.insert(l1_hash, Ok(21_000));
        outcomes.insert(
            h_l1_sender_pool_tx,
            Err(MorphInvalidTransaction::TokenTransferFailed {
                reason: "l1 msg changed sender state".into(),
            }
            .into()),
        );
        let mut builder = ScriptedBlockBuilder::new(outcomes);
        let mut info = ExecutionInfo::default();
        let ctx = test_ctx_with_timestamp_and_txs(1_800_000_000, vec![l1_encoded]);
        let mut executed_txs = ctx
            .execute_supplied_transactions(&mut builder, &mut info)
            .expect("supplied L1 msg should execute");
        assert!(info.executed_senders.contains(&sender_l1));

        let breaker = ctx.builder_config.breaker(30_000_000, MIN_TRANSACTION_GAS);
        let mut evicted = Vec::new();
        ctx.execute_pool_transactions_with_evictor(
            &mut builder,
            &mut info,
            &mut executed_txs,
            ScriptedPoolTxs {
                txs: VecDeque::from([tx_l1_sender_pool_tx]),
                marked_invalid: Vec::new(),
            },
            &breaker,
            || true,
            |hash| evicted.push(hash),
        )
        .expect("pool execution should complete");
        assert!(
            evicted.is_empty(),
            "sender with executed supplied L1 message in block must not be evicted"
        );

        // 3. Mid-build canonical head advance / reorg suppresses global pool eviction.
        let sender_race = Address::repeat_byte(0x40);
        let (h_race, tx_race) = make_morph_tx(sender_race, 0, 0xd1);
        let mut outcomes = HashMap::new();
        outcomes.insert(
            h_race,
            Err(MorphInvalidTransaction::TokenNotRegistered(99).into()),
        );
        let mut builder = ScriptedBlockBuilder::new(outcomes);
        let mut info = ExecutionInfo::default();
        let mut executed_txs = Vec::new();
        let ctx = test_ctx_with_timestamp_and_txs(1_800_000_000, vec![]);
        let breaker = ctx.builder_config.breaker(30_000_000, MIN_TRANSACTION_GAS);
        let mut evicted = Vec::new();
        ctx.execute_pool_transactions_with_evictor(
            &mut builder,
            &mut info,
            &mut executed_txs,
            ScriptedPoolTxs {
                txs: VecDeque::from([tx_race]),
                marked_invalid: Vec::new(),
            },
            &breaker,
            || false,
            |hash| evicted.push(hash),
        )
        .expect("pool execution should complete");
        assert!(
            evicted.is_empty(),
            "canonical head advance mid-build must suppress pool eviction"
        );
    }

    #[test]
    fn test_execute_supplied_transactions_no_tx_pool_allows_leading_l1_forward_skip_only() {
        use alloy_consensus::Sealable;
        use morph_primitives::TxL1Msg;
        use std::collections::HashMap;

        let make_l1 = |queue_index: u64| {
            let sealed = TxL1Msg {
                queue_index,
                gas_limit: 50_000,
                to: Address::repeat_byte(0xaa),
                value: U256::ZERO,
                sender: Address::repeat_byte(0xbb),
                input: Bytes::new(),
            }
            .seal_slow();
            let hash = sealed.hash();
            let bytes = Bytes::from(MorphTxEnvelope::L1Msg(sealed).encoded_2718());
            (hash, bytes)
        };

        let make_no_pool_ctx = |txs: Vec<Bytes>| {
            let mut rpc_attrs = morph_payload_types::MorphPayloadAttributes::default();
            rpc_attrs.inner.timestamp = 1_800_000_000;
            rpc_attrs.transactions = Some(txs);
            rpc_attrs.no_tx_pool = true;
            let attrs = MorphPayloadBuilderAttributes::try_new(
                B256::ZERO,
                rpc_attrs,
                morph_payload_types::MORPH_PAYLOAD_BUILDER_VERSION,
            )
            .unwrap();
            let payload_id = attrs.payload_id();
            MorphPayloadBuilderCtx {
                evm_config: test_evm_config(),
                config: PayloadConfig::new(
                    Arc::new(SealedHeader::seal_slow(MorphHeader::default())),
                    attrs,
                    payload_id,
                ),
                cancel: Default::default(),
                best_payload: None,
                builder_config: MorphBuilderConfig::default(),
                can_evict_from_pool: false,
                metrics: MorphPayloadBuilderMetrics::default(),
            }
        };

        // Forward skip on leading L1 msg (parent next=2, msgs=[5, 6]) succeeds under `no_tx_pool`.
        let (h5, b5) = make_l1(5);
        let (h6, b6) = make_l1(6);
        let mut outcomes = HashMap::new();
        outcomes.insert(h5, Ok(21_000));
        outcomes.insert(h6, Ok(21_000));
        let mut builder = ScriptedBlockBuilder::new(outcomes);
        let mut info = ExecutionInfo::new(2, None);
        let ctx = make_no_pool_ctx(vec![b5.clone(), b6]);
        let executed = ctx
            .execute_supplied_transactions(&mut builder, &mut info)
            .expect("leading forward skip in deterministic safe build must succeed");
        assert_eq!(executed.len(), 2);
        assert_eq!(info.next_l1_message_index, 7);

        // Cross-block replay (`queue_index = 1 < parent next = 2`) still fails.
        let (_h1, b1) = make_l1(1);
        let mut builder = ScriptedBlockBuilder::new(HashMap::new());
        let mut info = ExecutionInfo::new(2, None);
        let ctx = make_no_pool_ctx(vec![b1]);
        assert!(
            ctx.execute_supplied_transactions(&mut builder, &mut info)
                .is_err()
        );

        // Non-contiguous second L1 message (`[5, 8]`) still fails.
        let (_h8, b8) = make_l1(8);
        let mut outcomes = HashMap::new();
        outcomes.insert(h5, Ok(21_000));
        let mut builder = ScriptedBlockBuilder::new(outcomes);
        let mut info = ExecutionInfo::new(2, None);
        let ctx = make_no_pool_ctx(vec![b5, b8]);
        assert!(
            ctx.execute_supplied_transactions(&mut builder, &mut info)
                .is_err()
        );
    }
    // =========================================================================
    // Monteverde: separate execution and state gas
    // =========================================================================

    /// What the builder packed, together with what execution made of it.
    struct Packed {
        info: ExecutionInfo,
        transactions: Vec<Bytes>,
        output: BlockExecutionOutput<morph_primitives::MorphReceipt>,
    }

    /// Uses all the gas of a call.
    const BURNER: Address = Address::repeat_byte(0xb0);
    /// Writes a new storage slot for each caller.
    const WRITER: Address = Address::repeat_byte(0xb1);
    /// Clears a storage slot, which earns a refund. The slot is set for every test sender.
    const CLEARER: Address = Address::repeat_byte(0xb2);
    const EXISTING: Address = Address::repeat_byte(0xb3);
    const L1_SENDER: Address = Address::repeat_byte(0x11);

    fn monteverde_state() -> evm2::evm::InMemoryDB {
        use evm2::{bytecode::Bytecode, evm::AccountInfo};

        let mut db = evm2::evm::InMemoryDB::default();
        for (address, code) in [
            // JUMPDEST; PUSH0; JUMP
            (BURNER, &[0x5b, 0x5f, 0x56][..]),
            // PUSH1 1; CALLER; SSTORE
            (WRITER, &[0x60, 0x01, 0x33, 0x55]),
            // PUSH0; CALLER; SSTORE
            (CLEARER, &[0x5f, 0x33, 0x55]),
            (EXISTING, &[]),
        ] {
            let code = Bytecode::new_legacy(Bytes::copy_from_slice(code));
            let account = AccountInfo::default().with_nonce(1).with_code(code);
            db.insert_account_info(&address, account);
        }
        for index in 0..u8::MAX {
            let sender = sender(index);
            let balance = U256::from(10u128.pow(18));
            db.insert_account_info(&sender, AccountInfo::default().with_balance(balance));
            let slot = U256::from_be_bytes(sender.into_word().0);
            db.insert_account_storage(&CLEARER, &slot, &U256::from(1));
        }
        db
    }

    fn sender(index: u8) -> Address {
        Address::with_last_byte(index).create(0)
    }

    /// The first transaction of the sender with the given index. The gas price is different for
    /// every sender, which makes the encodings unique.
    fn pool_tx(
        index: u8,
        to: Address,
        value: u64,
        gas_limit: u64,
    ) -> morph_txpool::MorphPooledTransaction {
        use alloy_consensus::{Signed, TxLegacy};
        use alloy_primitives::{Signature, TxKind};

        let tx = MorphTxEnvelope::Legacy(Signed::new_unhashed(
            TxLegacy {
                chain_id: Some(1337),
                gas_price: 1_000 + u128::from(index),
                gas_limit,
                to: TxKind::Call(to),
                value: U256::from(value),
                ..Default::default()
            },
            Signature::test_signature(),
        ));
        let tx = reth_primitives_traits::Recovered::new_unchecked(tx, sender(index));
        let len = tx.encode_2718_len();
        morph_txpool::MorphPooledTransaction::new(tx, len)
    }

    fn l1_message(queue_index: u64, to: Address, gas_limit: u64) -> Bytes {
        use alloy_consensus::Sealable;

        let message = morph_primitives::TxL1Msg {
            queue_index,
            gas_limit,
            to,
            value: U256::ZERO,
            sender: L1_SENDER,
            input: Bytes::new(),
        };
        MorphTxEnvelope::L1Msg(message.seal_slow())
            .encoded_2718()
            .into()
    }

    fn monteverde_evm_config() -> MorphEvmConfig {
        let genesis = serde_json::from_value(serde_json::json!({
            "config": {
                "chainId": 1337,
                "londonBlock": 0,
                "bernoulliBlock": 0,
                "curieBlock": 0,
                "morph203Time": 0,
                "viridianTime": 0,
                "emeraldTime": 0,
                "jadeForkTime": 0,
                "celadonTime": 0,
                "monteverdeTime": 0,
                "morph": {}
            },
            "alloc": {}
        }))
        .unwrap();
        MorphEvmConfig::new_with_default_factory(Arc::new(MorphChainSpec::from_genesis(genesis)))
    }

    fn parent_header(gas_limit: u64) -> SealedHeader<MorphHeader> {
        let mut parent = MorphHeader::default();
        parent.inner.gas_limit = gas_limit;
        parent.inner.base_fee_per_gas = Some(1);
        SealedHeader::seal_slow(parent)
    }

    /// A builder for the block after `parent` that runs transactions as the node does.
    fn block_builder<'a>(
        evm_config: &'a MorphEvmConfig,
        parent: &'a SealedHeader<MorphHeader>,
    ) -> impl BlockBuilder<
        Primitives = morph_primitives::MorphPrimitives,
        Executor = morph_evm::MorphBlockExecutor<'a>,
    > {
        let attributes = MorphNextBlockEnvAttributes {
            inner: NextBlockEnvAttributes {
                timestamp: 1_800_000_000,
                suggested_fee_recipient: Address::ZERO,
                prev_randao: B256::ZERO,
                gas_limit: parent.gas_limit(),
                withdrawals: None,
                parent_beacon_block_root: None,
                extra_data: Default::default(),
                slot_number: None,
            },
            base_fee_per_gas: Some(1),
        };
        evm_config
            .builder_for_next_block(monteverde_state(), parent, attributes)
            .unwrap()
    }

    /// Fills a block on a Monteverde chain.
    fn pack(
        block_gas_limit: u64,
        l1_messages: Vec<Bytes>,
        pool: &[morph_txpool::MorphPooledTransaction],
    ) -> Packed {
        let evm_config = monteverde_evm_config();
        let mut ctx = test_ctx_with_timestamp_and_txs(1_800_000_000, l1_messages);
        ctx.evm_config = evm_config.clone();
        let parent = parent_header(block_gas_limit);
        let mut builder = block_builder(&evm_config, &parent);

        let mut info = ExecutionInfo::new(0, None);
        let mut transactions = ctx
            .execute_supplied_transactions(&mut builder, &mut info)
            .unwrap();
        let min_tx_gas = min_tx_gas(builder.evm_env().version());
        let breaker = ctx.builder_config.breaker(block_gas_limit, min_tx_gas);
        ctx.execute_pool_transactions_with_evictor(
            &mut builder,
            &mut info,
            &mut transactions,
            ScriptedPoolTxs {
                txs: pool.iter().cloned().collect(),
                marked_invalid: Vec::new(),
            },
            &breaker,
            || false,
            |_| unreachable!(),
        )
        .unwrap();

        // The builder has to know what is left of the block exactly as the executor does.
        // Otherwise it would drop transactions that fit, or offer the executor ones that do not.
        let version = *builder.evm_env().version();
        let largest_fitting = |fits: &mut dyn FnMut(u64) -> bool| {
            let (mut low, mut high) = (0, block_gas_limit + 1);
            while high - low > 1 {
                let middle = low + (high - low) / 2;
                if fits(middle) {
                    low = middle;
                } else {
                    high = middle;
                }
            }
            low
        };
        let by_builder = largest_fitting(&mut |gas_limit| {
            let pool = &info.gas_pool;
            pool.check(&version, block_gas_limit, gas_limit, false)
                .is_ok()
        });
        let by_executor = largest_fitting(&mut |gas_limit| {
            use reth_evm::BlockExecutor;
            let executor = builder.executor_mut();
            executor.validate_transaction_gas_limit(gas_limit).is_ok()
        });
        assert_eq!(by_builder, by_executor);

        let output = reth_evm::BlockExecutor::finish(builder.into_executor()).unwrap();
        assert!(output.result.gas_used <= block_gas_limit);
        assert_eq!(output.result.receipts.len(), transactions.len());
        Packed {
            info,
            transactions,
            output,
        }
    }

    /// The indices of the pool transactions that made it into the block.
    fn packed_indices(
        packed: &Packed,
        pool: &[morph_txpool::MorphPooledTransaction],
    ) -> Vec<usize> {
        let is_packed = |tx: &morph_txpool::MorphPooledTransaction| {
            let encoded = tx.clone().into_consensus().encoded_2718();
            packed.transactions.iter().any(|tx| **tx == *encoded)
        };
        (0..pool.len())
            .filter(|index| is_packed(&pool[*index]))
            .collect()
    }

    #[test]
    fn min_tx_gas_drops_with_monteverde() {
        assert_eq!(min_tx_gas(Version::base(SpecId::OSAKA)), 21_000);
        assert_eq!(min_tx_gas(Version::base(SpecId::AMSTERDAM)), 12_000);
    }

    #[test]
    fn monteverde_block_fills_up_with_state_gas() {
        let new_account = |index| Address::repeat_byte(index);
        let pool = [
            pool_tx(0, new_account(0xc0), 1, 204_600),
            pool_tx(1, new_account(0xc1), 1, 204_600),
            // Needs more state gas than the 32,800 that are left.
            pool_tx(2, new_account(0xc2), 1, 204_600),
            // Creates nothing, but its gas limit would allow it to.
            pool_tx(3, EXISTING, 1, 32_801),
            pool_tx(4, EXISTING, 1, 32_800),
            pool_tx(5, EXISTING, 0, 15_000),
        ];
        let packed = pack(400_000, vec![], &pool);
        assert_eq!(packed_indices(&packed, &pool), [0, 1, 4, 5]);
        // 2 * 183,600 state gas against 3 * 21,000 + 15,000 execution gas.
        assert_eq!(packed.output.result.gas_used, 367_200);
        assert_eq!(packed.info.gas_pool.max_used(), 367_200);
        assert_eq!(packed.info.cumulative_gas_used, 367_200 + 78_000);
    }

    #[test]
    fn monteverde_block_fills_up_with_execution_gas() {
        let pool = [
            // Uses 16,777,216 of its 20 million gas, and leaves 13,222,784.
            pool_tx(0, BURNER, 0, 20_000_000),
            // More than is left, and below the cap that would limit it to less.
            pool_tx(1, BURNER, 0, 13_222_785),
            pool_tx(2, BURNER, 0, 13_200_000),
            pool_tx(3, EXISTING, 0, 22_784),
            // 7,784 are left, less than any transaction needs.
            pool_tx(4, sender(4), 0, 12_000),
        ];
        let packed = pack(30_000_000, vec![], &pool);
        assert_eq!(packed_indices(&packed, &pool), [0, 2, 3]);
        assert_eq!(packed.output.result.gas_used, 29_992_216);
    }

    /// Below 12,000 gas the builder stops looking at the pool, above it even the smallest
    /// transaction is still packed. It needed 21,000 before the fork.
    #[test]
    fn monteverde_block_has_room_for_a_12000_gas_transaction() {
        let pool = [
            pool_tx(0, BURNER, 0, 988_000),
            pool_tx(1, sender(1), 0, 12_000),
        ];
        let packed = pack(1_000_000, vec![], &pool);
        assert_eq!(packed_indices(&packed, &pool), [0, 1]);
        assert_eq!(packed.output.result.gas_used, 1_000_000);
    }

    /// An L1 message takes its whole gas limit from the block, of both kinds of gas.
    #[test]
    fn monteverde_l1_messages_reserve_their_gas_limit() {
        let pool = [
            pool_tx(0, EXISTING, 0, 8_000_001),
            pool_tx(1, EXISTING, 0, 8_000_000),
        ];
        let messages = vec![
            l1_message(0, EXISTING, 20_000_000),
            l1_message(1, EXISTING, 2_000_000),
            // Rolls over to the next block.
            l1_message(2, EXISTING, 8_000_001),
        ];
        let packed = pack(30_000_000, messages, &pool);
        assert_eq!(packed.info.next_l1_message_index, 2);
        assert_eq!(packed_indices(&packed, &pool), [1]);
        // The header reports only what was used.
        assert_eq!(packed.output.result.gas_used, 3 * 15_000);
    }

    #[test]
    fn monteverde_assembly_rejects_oversized_supplied_l2_and_validates_tail_after_l1_rollover() {
        let evm_config = monteverde_evm_config();
        let supplied_l2 = |index: u8, gas_limit: u64| -> Bytes {
            pool_tx(index, EXISTING, 0, gas_limit)
                .into_consensus()
                .encoded_2718()
                .into()
        };
        let run = |block_gas_limit: u64, supplied: Vec<Bytes>| {
            let mut ctx = test_ctx_with_timestamp_and_txs(1_800_000_000, supplied);
            ctx.evm_config = evm_config.clone();
            let mut state = monteverde_state();
            for tx in &ctx.attributes().transactions {
                if !tx.value().is_l1_msg() {
                    state.insert_account_info(
                        &tx.value().signer(),
                        evm2::evm::AccountInfo::default().with_balance(U256::from(10u128.pow(18))),
                    );
                }
            }
            let parent = parent_header(block_gas_limit);
            let attributes = MorphNextBlockEnvAttributes {
                inner: NextBlockEnvAttributes {
                    timestamp: 1_800_000_000,
                    suggested_fee_recipient: Address::ZERO,
                    prev_randao: B256::ZERO,
                    gas_limit: parent.gas_limit(),
                    withdrawals: None,
                    parent_beacon_block_root: None,
                    extra_data: Default::default(),
                    slot_number: None,
                },
                base_fee_per_gas: Some(1),
            };
            let mut builder = evm_config
                .builder_for_next_block(state, &parent, attributes)
                .unwrap();
            let mut info = ExecutionInfo::new(0, None);
            ctx.execute_supplied_transactions(&mut builder, &mut info)
                .map(|txs| (txs, info))
        };

        // 1. Supplied L2 transaction exceeding remaining block gas after an L1 message is rejected
        //    rather than silently dropped as an L1 rollover.
        let err = run(
            30_000_000,
            vec![
                l1_message(0, EXISTING, 25_000_000),
                supplied_l2(0, 6_000_000),
            ],
        )
        .expect_err("supplied L2 tx exceeding remaining block gas must error");
        assert!(
            err.to_string().contains("exceeds remaining block gas"),
            "unexpected error: {err}"
        );

        // 2. Supplied L2 transaction exceeding the whole block gas limit on Monteverde is rejected
        //    up front rather than breaking out of supplied packing.
        let err = run(30_000_000, vec![supplied_l2(0, 30_000_001)])
            .expect_err("supplied L2 tx above block gas limit must error");
        assert!(
            err.to_string().contains("exceeds remaining block gas"),
            "unexpected error: {err}"
        );

        // 3. Structural errors after an oversized L1 message (such as a trailing L1 message placed
        //    after an L2 transaction, or a non-sequential L1 queue index) are still rejected.
        let err = run(
            30_000_000,
            vec![
                l1_message(0, EXISTING, 40_000_000),
                supplied_l2(0, 50_000),
                l1_message(1, EXISTING, 50_000),
            ],
        )
        .expect_err("trailing L1 message after L2 tx must still fail when leading L1 rolls over");
        assert!(
            err.to_string()
                .contains("L1 message appears after regular transaction"),
            "unexpected error: {err}"
        );

        let err = run(
            30_000_000,
            vec![
                l1_message(0, EXISTING, 40_000_000),
                l1_message(5, EXISTING, 50_000),
            ],
        )
        .expect_err("non-sequential L1 queue index after an oversized L1 message must fail");
        assert!(
            err.to_string().contains("invalid L1 message queue index"),
            "unexpected error: {err}"
        );

        // 4. When an oversized L1 message rolls over, a fitting supplied L2 transaction after the
        //    L1 prefix is still executed and `next_l1_message_index` stops at the rolled-over L1.
        let fit_l2 = supplied_l2(0, 50_000);
        let (executed, info) = run(
            30_000_000,
            vec![
                l1_message(0, EXISTING, 1_000_000),
                l1_message(1, EXISTING, 40_000_000),
                l1_message(2, EXISTING, 100_000),
                fit_l2.clone(),
            ],
        )
        .expect("fitting supplied L2 tx after rolled-over L1 suffix should succeed");
        assert_eq!(info.next_l1_message_index, 1);
        assert_eq!(executed.len(), 2);
        assert_eq!(executed[1], fit_l2);
    }

    /// Whatever the pool holds, other nodes can execute the block the builder packs, and get the
    /// same gas. The builder counts the tips of the gas that users pay for.
    #[test]
    fn monteverde_blocks_of_random_transactions_are_valid() {
        use alloy_consensus::{TxReceipt, transaction::Transaction as _};
        use alloy_eips::eip2718::Decodable2718;
        use alloy_primitives::keccak256;
        use reth_primitives_traits::Recovered;

        let evm_config = monteverde_evm_config();
        let (mut skipped, mut with_state_gas) = (0, 0);
        for seed in 0..60u64 {
            let random = |salt: &str, index: u64, end: u64| {
                let hash = keccak256(format!("{salt}/{seed}/{index}"));
                u64::from_be_bytes(hash[..8].try_into().unwrap()) % end
            };
            let messages = (0..random("messages", 0, 4))
                .map(|i| {
                    let to = [EXISTING, WRITER, BURNER][random("message", i, 3) as usize];
                    l1_message(i, to, 100_000 + random("message gas", i, 200_000))
                })
                .collect();
            let pool: Vec<_> = (0..40u8)
                .map(|index| {
                    let i = u64::from(index);
                    let (to, value) = match random("target", i, 5) {
                        0 => (Address::repeat_byte(0xc0).create(i), 1),
                        1 => (WRITER, 0),
                        2 => (CLEARER, 0),
                        3 => (BURNER, 0),
                        _ => (EXISTING, 0),
                    };
                    pool_tx(index, to, value, 21_000 + random("gas", i, 260_000))
                })
                .collect();
            let block_gas_limit = 1_000_000 + random("block", 0, 2_000_000);

            let packed = pack(block_gas_limit, messages, &pool);
            let indices = packed_indices(&packed, &pool);
            let receipts = &packed.output.result.receipts;
            let l1_count = receipts.len() - indices.len();
            skipped += pool.len() - indices.len();
            with_state_gas +=
                usize::from(packed.info.cumulative_gas_used > packed.output.result.gas_used);

            let parent = parent_header(block_gas_limit);
            let mut follower = block_builder(&evm_config, &parent);
            for (position, encoded) in packed.transactions.iter().enumerate() {
                let tx = MorphTxEnvelope::decode_2718_exact(encoded).unwrap();
                let signer = match position.checked_sub(l1_count) {
                    Some(position) => sender(indices[position] as u8),
                    None => L1_SENDER,
                };
                follower
                    .execute_transaction(Recovered::new_unchecked(tx, signer))
                    .unwrap();
            }
            let output = reth_evm::BlockExecutor::finish(follower.into_executor()).unwrap();
            assert_eq!(output.result, packed.output.result, "seed {seed}");

            let mut tips = U256::ZERO;
            for (position, index) in indices.iter().enumerate() {
                let cumulative = |i: usize| receipts[i].cumulative_gas_used();
                let position = l1_count + position;
                let before = position.checked_sub(1).map_or(0, cumulative);
                let tip = pool[*index].clone().into_consensus().gas_price().unwrap() - 1;
                tips += U256::from(tip) * U256::from(cumulative(position) - before);
            }
            assert_eq!(packed.info.total_fees, tips, "seed {seed}");
            assert_eq!(
                packed.info.cumulative_gas_used,
                receipts
                    .last()
                    .map_or(0, |receipt| receipt.cumulative_gas_used())
            );
        }
        assert!(skipped > 100, "{skipped} transactions did not fit");
        assert!(with_state_gas > 30, "{with_state_gas} blocks use state gas");
    }
}
