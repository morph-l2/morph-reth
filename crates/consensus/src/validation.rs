//! Morph L2 consensus validation.
//!
//! This module provides consensus validation for Morph L2 blocks, implementing
//! reth's `Consensus`, `HeaderValidator`, and `FullConsensus` traits.
//!
//! # Validation Rules
//!
//! ## Header Validation
//!
//! - Extra data must be empty (Morph L2 specific)
//! - Nonce must be 0 (post-merge)
//! - Ommers hash must be empty (post-merge)
//! - Difficulty must be 0 (post-merge)
//! - Coinbase must be zero when FeeVault is enabled
//! - Timestamp cannot be in the future
//! - Gas limit must be within bounds
//! - Base fee must always be set (EIP-1559 is always active)
//! - Fields after the base fee must be absent (from Monteverde on)
//!
//! ## L1 Message Rules
//!
//! - All L1 messages must be at the beginning of the block
//! - Within a block, L1 messages must have strictly sequential `queue_index`
//! - Cross-block gaps are allowed (the sequencer may skip queue indices)
//!
//! ## Block Body Validation
//!
//! - No uncle blocks allowed
//! - Withdrawals field must not be present
//! - Transaction root must be valid
//! - L2 transaction payload (EIP-2718 encoded, L1 messages excluded) must not
//!   exceed the limit configured in the chain genesis
//! - MorphTx (0x7F) must be active (Emerald), use an active version (V1 needs Jade),
//!   and pass field validation
//!
//! ## Post-Execution Validation
//!
//! - Gas used must match the block's execution. From Monteverde on, that is not the cumulative gas
//!   from receipts
//! - Receipts root must be valid
//! - Logs bloom must be valid
//!
use crate::MorphConsensusError;
use alloy_consensus::{BlockHeader as _, EMPTY_OMMER_ROOT_HASH, Header, TxReceipt};
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{B256, Bloom};
use morph_chainspec::{MINIMUM_GAS_LIMIT, MorphChainSpec, MorphHardforks};
use morph_primitives::{
    Block, BlockBody, MorphHeader, MorphReceipt, MorphTxEnvelope,
    transaction::morph_transaction::{MORPH_TX_VERSION_1, MORPH_TX_VERSION_2},
};
use reth_consensus::{Consensus, ConsensusError, FullConsensus, HeaderValidator, ReceiptRootBloom};
use reth_consensus_common::validation::{
    validate_against_parent_hash_number, validate_body_against_header,
};
use reth_execution_types::BlockExecutionResult;
use reth_primitives_traits::{
    BlockBody as BlockBodyTrait, BlockHeader, GotExpected, RecoveredBlock, SealedBlock,
    SealedHeader,
};
use std::sync::Arc;

// ============================================================================
// Constants
// ============================================================================

/// Maximum allowed base fee (10 Gwei)
const MORPH_MAXIMUM_BASE_FEE: u64 = 10_000_000_000;

/// Maximum gas limit (2^63 - 1)
const MAX_GAS_LIMIT: u64 = 0x7fffffffffffffff;

/// The bound divisor of the gas limit, used in update calculations.
const GAS_LIMIT_BOUND_DIVISOR: u64 = 1024;

// ============================================================================
// MorphConsensus
// ============================================================================

/// Morph L2 consensus engine.
///
/// Validates Morph L2 blocks according to the L2 consensus rules.
/// See module-level documentation for detailed validation rules.
///
/// # L1 Message Validation Architecture
///
/// L1 message ordering requires both body data (transactions) and parent header data.
/// Since reth's `Consensus` trait methods provide these separately — `validate_block_pre_execution`
/// has the block body but not the parent header, while `validate_header_against_parent` has
/// both headers but not the body — the validation is split into three independent checks:
///
/// 1. **Internal consistency** (`validate_block_pre_execution`): L1 messages are at the block
///    start, have sequential queue indices, and are consistent with `header.next_l1_msg_index`.
/// 2. **Cross-block monotonicity** (`validate_header_against_parent`): `header.next_l1_msg_index`
///    is monotonically non-decreasing relative to the parent.
/// 3. **Parent-aware exactness** (`MorphTreeEngineValidator`): once the engine tree has
///    both parent header and block body, Jade blocks must exactly match the value derived
///    from `parent.next_l1_msg_index` and the block's leading L1 messages.
///
/// The consensus trait methods have no ordering dependency and share no mutable state. The strict
/// cross-block equality check (`header.next` equals `parent.next` advanced past the block's
/// leading L1 messages) requires simultaneous access to both parent header and block body,
/// which reth's trait API does not provide in any single method, so Morph performs that final
/// check in the engine tree payload validator before a block is accepted.
#[derive(Debug, Clone)]
pub struct MorphConsensus {
    /// Chain specification containing hardfork information and chain config.
    chain_spec: Arc<MorphChainSpec>,
}

impl MorphConsensus {
    /// Creates a new [`MorphConsensus`] instance.
    pub fn new(chain_spec: Arc<MorphChainSpec>) -> Self {
        Self { chain_spec }
    }

    /// Returns a reference to the chain specification.
    pub fn chain_spec(&self) -> &MorphChainSpec {
        &self.chain_spec
    }

    /// Validates structural header invariants that apply even to locally built and
    /// L1-derived safe blocks (exempting wall-clock `TimestampIsInFuture`, `MAX_GAS_LIMIT`,
    /// and `MORPH_MAXIMUM_BASE_FEE`).
    pub fn validate_header_structural(
        &self,
        header: &SealedHeader<MorphHeader>,
    ) -> Result<(), ConsensusError> {
        if !header.extra_data().is_empty() {
            return Err(ConsensusError::ExtraDataExceedsMax {
                len: header.extra_data().len(),
            });
        }

        if !header.nonce().is_some_and(|nonce| nonce.is_zero()) {
            return Err(ConsensusError::TheMergeNonceIsNotZero);
        }

        if header.ommers_hash() != EMPTY_OMMER_ROOT_HASH {
            return Err(ConsensusError::TheMergeOmmerRootIsNotEmpty);
        }

        if !header.difficulty().is_zero() {
            return Err(ConsensusError::TheMergeDifficultyIsNotZero);
        }

        if self.chain_spec.is_fee_vault_enabled()
            && header.beneficiary() != alloy_primitives::Address::ZERO
        {
            return Err(ConsensusError::other(MorphConsensusError::InvalidCoinbase(
                header.beneficiary(),
            )));
        }

        if header.gas_used() > header.gas_limit() {
            return Err(ConsensusError::HeaderGasUsedExceedsGasLimit {
                gas_used: header.gas_used(),
                gas_limit: header.gas_limit(),
            });
        }

        if header.base_fee_per_gas().is_none() {
            return Err(ConsensusError::BaseFeeMissing);
        }

        if self
            .chain_spec
            .is_monteverde_active_at_timestamp(header.timestamp())
        {
            validate_unused_header_fields(&header.inner)?;
        }

        Ok(())
    }

    /// Validates structural parent-header continuity (`parent_hash`, `number == parent + 1`,
    /// and from Jade onward L1 message index monotonicity), exempting timestamp and 1/1024
    /// gas-limit bounds.
    pub fn validate_header_against_parent_structural(
        &self,
        header: &SealedHeader<MorphHeader>,
        parent: &SealedHeader<MorphHeader>,
    ) -> Result<(), ConsensusError> {
        validate_against_parent_hash_number(header.header(), parent)?;

        // From Jade onward, `next_l1_msg_index` must never decrease across blocks.
        // Pre-Jade historical blocks without L1 messages are permitted to carry an older/zero
        // `next_l1_msg_index` (matching morph-geth's `blockchain_l2.go` pre-Jade skip and
        // `MorphConsensus::validate_l1_msg_index_against_parent`); pre-Jade blocks that DO
        // contain L1 messages remain constrained by `first_queue_index >= parent.next` and
        // `header.next >= last_queue_index + 1`.
        if self
            .chain_spec
            .is_jade_active_at_timestamp(header.timestamp())
            && header.next_l1_msg_index < parent.next_l1_msg_index
        {
            return Err(ConsensusError::other(
                MorphConsensusError::InvalidNextL1MessageIndex {
                    expected: parent.next_l1_msg_index,
                    actual: header.next_l1_msg_index,
                },
            ));
        }

        Ok(())
    }

    /// Validates cross-block L1 message queue invariants against `parent`:
    ///
    /// 1. Across **all** hardforks (pre-Jade and post-Jade), if the block contains leading L1
    ///    messages, the first message's `queue_index` must be `>= parent.next_l1_msg_index`.
    ///    Violations are cross-block replays and return cacheable
    ///    [`MorphConsensusError::L1MessagesNotInOrder`] (since transactions are committed by the
    ///    block hash). Forward skips (`first_queue_index > parent.next_l1_msg_index`) are allowed.
    /// 2. From Jade onward, `header.next_l1_msg_index` must equal the exact derived index
    ///    (`parent.next_l1_msg_index` when no L1 messages are present, or `last_queue_index + 1`
    ///    otherwise). Mismatches return transient [`MorphConsensusError::InvalidNextL1MessageIndex`]
    ///    so an unhashed header field cannot poison `invalid_headers`.
    pub fn validate_l1_msg_index_against_parent(
        &self,
        block: &SealedBlock<Block>,
        parent: &MorphHeader,
    ) -> Result<(), ConsensusError> {
        let mut expected = parent.next_l1_msg_index;
        let mut first_l1_msg = true;
        for tx in block.body().transactions() {
            if !tx.is_l1_msg() {
                break;
            }
            let queue_index = tx.queue_index().ok_or_else(|| {
                ConsensusError::msg("L1 message transaction is missing queue index")
            })?;
            if first_l1_msg {
                first_l1_msg = false;
                if queue_index < parent.next_l1_msg_index {
                    return Err(ConsensusError::other(
                        MorphConsensusError::L1MessagesNotInOrder {
                            expected: parent.next_l1_msg_index,
                            actual: queue_index,
                        },
                    ));
                }
            }
            expected = queue_index.checked_add(1).ok_or_else(|| {
                ConsensusError::other(MorphConsensusError::InvalidNextL1MessageIndex {
                    expected: u64::MAX,
                    actual: block.header().next_l1_msg_index,
                })
            })?;
        }

        if !self
            .chain_spec
            .is_jade_active_at_timestamp(block.header().timestamp())
        {
            return Ok(());
        }

        let actual = block.header().next_l1_msg_index;
        if actual != expected {
            return Err(ConsensusError::other(
                MorphConsensusError::InvalidNextL1MessageIndex { expected, actual },
            ));
        }
        Ok(())
    }

    /// Validates only the unhashed `header.next_l1_msg_index` field against `parent`.
    ///
    /// Called during payload conversion so `AlreadySeen` hits cannot bypass an unhashed
    /// `next_l1_msg_index` tamper without poisoning `invalid_headers`. Malformed or replayed L1
    /// messages are committed by the block hash and left to full validation.
    pub fn validate_unhashed_next_l1_msg_index(
        &self,
        block: &SealedBlock<Block>,
        parent: &MorphHeader,
    ) -> Result<(), MorphConsensusError> {
        let mut expected = parent.next_l1_msg_index;
        let mut first_l1_msg = true;
        for tx in block.body().transactions() {
            if !tx.is_l1_msg() {
                break;
            }
            let Some(queue_index) = tx.queue_index() else {
                return Ok(());
            };
            if first_l1_msg {
                first_l1_msg = false;
                if queue_index < parent.next_l1_msg_index {
                    return Ok(());
                }
            }
            expected = queue_index.checked_add(1).ok_or(
                MorphConsensusError::InvalidNextL1MessageIndex {
                    expected: u64::MAX,
                    actual: block.header().next_l1_msg_index,
                },
            )?;
        }

        let has_l1_msgs = !first_l1_msg;
        let actual = block.header().next_l1_msg_index;
        let is_jade = self
            .chain_spec
            .is_jade_active_at_timestamp(block.header().timestamp());
        let invalid = if is_jade {
            actual != expected
        } else {
            has_l1_msgs && actual < expected
        };
        if invalid {
            return Err(MorphConsensusError::InvalidNextL1MessageIndex { expected, actual });
        }

        Ok(())
    }

    /// Validates pre-execution body invariants except the local per-block DA byte limit
    /// (`max_tx_payload_bytes_per_block`), matching morph-geth's `NewSafeL2Block` (`safe = true`)
    /// exemption.
    pub fn validate_block_pre_execution_without_da_limit(
        &self,
        block: &SealedBlock<Block>,
    ) -> Result<(), ConsensusError> {
        let ommers_len = block.body().ommers().map(|o| o.len()).unwrap_or_default();
        if ommers_len > 0 {
            return Err(ConsensusError::msg("uncles not allowed"));
        }

        if block.ommers_hash() != EMPTY_OMMER_ROOT_HASH {
            return Err(ConsensusError::BodyOmmersHashDiff(
                GotExpected {
                    got: block.ommers_hash(),
                    expected: EMPTY_OMMER_ROOT_HASH,
                }
                .into(),
            ));
        }

        if let Err(error) = block.ensure_transaction_root_valid() {
            return Err(ConsensusError::BodyTransactionRootDiff(error.into()));
        }

        if block.body().withdrawals().is_some() {
            return Err(ConsensusError::other(
                MorphConsensusError::WithdrawalsNonEmpty,
            ));
        }

        let is_emerald = self
            .chain_spec
            .is_emerald_active_at_timestamp(block.header().timestamp());
        let is_jade = self
            .chain_spec
            .is_jade_active_at_timestamp(block.header().timestamp());
        let is_celadon = self
            .chain_spec
            .is_celadon_active_at_timestamp(block.header().timestamp());
        validate_morph_txs(&block.body().transactions, is_emerald, is_jade, is_celadon)?;

        validate_l1_messages_in_block(
            &block.body().transactions,
            block.header().next_l1_msg_index,
            is_jade,
        )?;

        Ok(())
    }
}

// ============================================================================
// HeaderValidator Implementation
// ============================================================================

impl HeaderValidator<MorphHeader> for MorphConsensus {
    /// Validates a block header according to Morph L2 consensus rules.
    ///
    /// # Validation Steps
    ///
    /// 1. **Extra Data**: Must be empty (Morph L2 specific)
    /// 2. **Nonce**: Must be 0 (post-merge Ethereum)
    /// 3. **Ommers Hash**: Must be empty ommer root hash (post-merge)
    /// 4. **Difficulty**: Must be 0 (post-merge)
    /// 5. **Coinbase**: Must be zero address if FeeVault is enabled
    /// 6. **Timestamp**: Must not be in the future
    /// 7. **Gas Limit**: Must be <= MAX_GAS_LIMIT
    /// 8. **Gas Used**: Must be <= gas limit
    /// 9. **Base Fee**: Must always be set (EIP-1559 is always active) and <= 10 Gwei
    fn validate_header(&self, header: &SealedHeader<MorphHeader>) -> Result<(), ConsensusError> {
        self.validate_header_structural(header)?;

        // Check timestamp is not in the future
        let now = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .expect("system time should never be before UNIX EPOCH")
            .as_secs();

        if header.timestamp() > now {
            return Err(ConsensusError::TimestampIsInFuture {
                timestamp: header.timestamp(),
                present_timestamp: now,
            });
        }

        // Gas limit must be <= MAX_GAS_LIMIT
        if header.gas_limit() > MAX_GAS_LIMIT {
            return Err(ConsensusError::HeaderGasLimitExceedsMax {
                gas_limit: header.gas_limit(),
            });
        }

        // Validate base fee upper bound (presence is checked in validate_header_structural)
        let base_fee = header
            .base_fee_per_gas()
            .ok_or(ConsensusError::BaseFeeMissing)?;
        if base_fee > MORPH_MAXIMUM_BASE_FEE {
            return Err(ConsensusError::other(
                MorphConsensusError::BaseFeeOverLimit(base_fee),
            ));
        }
        Ok(())
    }

    /// Validates a block header against its parent header.
    ///
    /// # Validation Steps
    ///
    /// 1. **Parent Hash**: Header's parent_hash must match parent's hash
    /// 2. **Block Number**: Header's number must be parent's number + 1
    /// 3. **Timestamp**: Header's timestamp must be > parent's timestamp (>= from Emerald onward)
    /// 4. **Gas Limit**: Change must be within 1/1024 of parent's limit
    /// 5. **L1 Message Index**: `next_l1_msg_index` must not decrease relative to the parent (post-Jade)
    fn validate_header_against_parent(
        &self,
        header: &SealedHeader<MorphHeader>,
        parent: &SealedHeader<MorphHeader>,
    ) -> Result<(), ConsensusError> {
        // Validate parent hash, block number, and (from Jade onward) L1 message index monotonicity
        self.validate_header_against_parent_structural(header, parent)?;

        // Validate timestamp against parent (pre-Emerald: strict >, post-Emerald: >=)
        let is_emerald = self
            .chain_spec
            .is_emerald_active_at_timestamp(header.timestamp());
        validate_against_parent_timestamp(header.header(), parent.header(), is_emerald)?;

        // Validate gas limit change
        validate_against_parent_gas_limit(header.header(), parent.header())?;

        Ok(())
    }
}

// ============================================================================
// Consensus Implementation
// ============================================================================

impl Consensus<Block> for MorphConsensus {
    /// Validates the block body against the header.
    ///
    /// Checks that the body's computed transaction root matches the header's.
    fn validate_body_against_header(
        &self,
        body: &BlockBody,
        header: &SealedHeader<MorphHeader>,
    ) -> Result<(), ConsensusError> {
        validate_body_against_header(body, header.header())
    }

    /// Validates the block before execution.
    ///
    /// # Validation Steps
    ///
    /// 1. **No Uncle Blocks**: Morph L2 doesn't support uncle blocks
    /// 2. **Ommers Hash**: Must be the empty ommer root hash
    /// 3. **Transaction Root**: Must be valid
    /// 4. **Withdrawals**: Must be empty (Morph L2 doesn't support withdrawals)
    /// 5. **L2 Payload Size**: Encoded L2 txs (L1 messages excluded) must not
    ///    exceed the limit configured in the chain genesis
    /// 6. **MorphTx**: Type active (Emerald), version active (V1 needs Jade), fields valid
    /// 7. **L1 Messages**: Must be ordered correctly (sequential queue indices, L1 before L2)
    fn validate_block_pre_execution(
        &self,
        block: &SealedBlock<Block>,
    ) -> Result<(), ConsensusError> {
        // Check no uncles, ommers hash, tx root, withdrawals, MorphTx, and L1 message rules.
        self.validate_block_pre_execution_without_da_limit(block)?;

        // Matches go-ethereum's BlockValidator.ValidateBody() → IsValidBlockSize().
        validate_l2_tx_payload_size(
            &block.body().transactions,
            self.chain_spec.max_tx_payload_bytes_per_block(),
        )?;

        Ok(())
    }

    /// Rejections that reth must not record in its invalid-header cache.
    ///
    /// reth caches a rejection under the block hash, so only verdicts that hold however
    /// that hash reaches the tree may be cached. Two kinds of check do not:
    ///
    /// - Checks that L1-derived safe blocks (`engine_newSafeL2Block`) are exempt from: the
    ///   wall-clock and parent timestamp bounds, the gas-limit bounds, the base-fee cap, and
    ///   the local DA payload cap. A block rejected by one of them via `engine_newL2Block`
    ///   must stay importable when L1 derivation later submits the same block as safe.
    /// - Checks on a payload field the block hash does not commit to (see
    ///   [`MorphConsensusError::is_unhashed_field_error`]). A peer can relay a validly
    ///   signed block with such a field corrupted, and the honest block shares its hash.
    ///
    /// Caching either would make the tree refuse the block without re-validating it until
    /// the entry is evicted or the node restarts.
    fn is_transient_error(&self, error: &ConsensusError) -> bool {
        match error {
            ConsensusError::TimestampIsInFuture { .. }
            | ConsensusError::TimestampIsInPast { .. }
            | ConsensusError::HeaderGasLimitExceedsMax { .. }
            | ConsensusError::GasLimitInvalidIncrease { .. }
            | ConsensusError::GasLimitInvalidDecrease { .. }
            | ConsensusError::GasLimitInvalidMinimum { .. } => true,
            ConsensusError::Other(err) => {
                err.downcast_ref::<MorphConsensusError>()
                    .is_some_and(|err| {
                        err.is_unhashed_field_error()
                            || matches!(
                                err,
                                MorphConsensusError::BaseFeeOverLimit(_)
                                    | MorphConsensusError::InvalidBlockPayloadSize { .. }
                            )
                    })
            }
            _ => false,
        }
    }
}

// ============================================================================
// FullConsensus Implementation
// ============================================================================

impl FullConsensus<morph_primitives::MorphPrimitives> for MorphConsensus {
    /// Validates the block after execution.
    ///
    /// This is called after all transactions have been executed and compares
    /// the execution results against the block header.
    ///
    /// # Validation Steps
    ///
    /// 1. **Gas Used**: The gas used by the block's execution must match the header's `gas_used`
    ///    field.
    /// 2. **Receipts Root**: The computed receipts root must match the header's.
    /// 3. **Logs Bloom**: The combined bloom filter of all receipts must match
    ///    the header's `logs_bloom` field.
    fn validate_block_post_execution(
        &self,
        block: &RecoveredBlock<Block>,
        result: &BlockExecutionResult<MorphReceipt>,
        receipt_root_bloom: Option<ReceiptRootBloom>,
        _block_access_list_hash: Option<B256>,
    ) -> Result<(), ConsensusError> {
        // Verify the block gas used. Until Monteverde this is the cumulative gas of the last
        // receipt. From then on the header reports the larger of the block's execution and state
        // gas, before refunds, which receipts cannot tell.
        if block.gas_used() != result.gas_used {
            return Err(ConsensusError::BlockGasUsed {
                gas: GotExpected {
                    got: result.gas_used,
                    expected: block.gas_used(),
                },
                gas_spent_by_tx: reth_primitives_traits::receipt::gas_spent_by_transactions(
                    &result.receipts,
                ),
            });
        }

        // Verify the receipts logs bloom and root.
        // Use pre-computed (root, bloom) from the executor when available to avoid
        // redundant hashing; fall back to computing from receipts otherwise.
        if let Some((receipts_root, logs_bloom)) = receipt_root_bloom {
            verify_receipts_precomputed(
                block.receipts_root(),
                block.logs_bloom(),
                receipts_root,
                logs_bloom,
            )?;
        } else {
            verify_receipts(block.receipts_root(), block.logs_bloom(), &result.receipts)?;
        }

        Ok(())
    }
}

/// Validates that a header leaves out the optional fields that no Morph fork uses.
///
/// Headers are encoded by position: when the fields before it are missing too, a block access list
/// hash decodes as a withdrawals root. Rejecting only the fields that came with Amsterdam would
/// therefore miss it, so all fields after the base fee are checked.
///
/// Takes the inner header because [`MorphHeader`] reports the last two as absent in any case.
fn validate_unused_header_fields(header: &Header) -> Result<(), ConsensusError> {
    if header.withdrawals_root.is_some() {
        return Err(ConsensusError::WithdrawalsRootUnexpected);
    }
    if header.blob_gas_used.is_some() {
        return Err(ConsensusError::BlobGasUsedUnexpected);
    }
    if header.excess_blob_gas.is_some() {
        return Err(ConsensusError::ExcessBlobGasUnexpected);
    }
    if header.parent_beacon_block_root.is_some() {
        return Err(ConsensusError::ParentBeaconBlockRootUnexpected);
    }
    if header.requests_hash.is_some() {
        return Err(ConsensusError::RequestsHashUnexpected);
    }
    if header.block_access_list_hash.is_some() {
        return Err(ConsensusError::BlockAccessListHashUnexpected);
    }
    if header.slot_number.is_some() {
        return Err(ConsensusError::SlotNumberUnexpected);
    }
    Ok(())
}

/// Validates that the header's timestamp is valid relative to the parent's timestamp.
///
/// # Hardfork Behavior
///
/// - **Pre-Emerald**: Timestamp must be strictly greater than parent's timestamp.
/// - **Post-Emerald**: Timestamp must be greater than or equal to parent's timestamp.
///
/// This matches go-ethereum's `consensus/l2/consensus.go:155-157`.
///
/// # Errors
///
/// Returns [`ConsensusError::TimestampIsInPast`] if the header's timestamp
/// violates the hardfork-specific constraint.
#[inline]
fn validate_against_parent_timestamp<H: BlockHeader>(
    header: &H,
    parent: &H,
    is_emerald: bool,
) -> Result<(), ConsensusError> {
    if header.timestamp() < parent.timestamp()
        || (header.timestamp() == parent.timestamp() && !is_emerald)
    {
        return Err(ConsensusError::TimestampIsInPast {
            parent_timestamp: parent.timestamp(),
            timestamp: header.timestamp(),
        });
    }
    Ok(())
}

/// Validates gas limit change against parent.
///
/// The gas limit change between consecutive blocks must be strictly less than
/// `parent_gas_limit / GAS_LIMIT_BOUND_DIVISOR` (1/1024 of parent's limit).
///
/// Additionally, the gas limit must be at least [`MINIMUM_GAS_LIMIT`] (5000).
///
/// # Errors
///
/// - [`ConsensusError::GasLimitInvalidIncrease`] if gas limit increased too much
/// - [`ConsensusError::GasLimitInvalidDecrease`] if gas limit decreased too much
/// - [`ConsensusError::GasLimitInvalidMinimum`] if gas limit is below minimum
#[inline]
fn validate_against_parent_gas_limit<H: BlockHeader>(
    header: &H,
    parent: &H,
) -> Result<(), ConsensusError> {
    let diff = header.gas_limit().abs_diff(parent.gas_limit());
    let limit = parent.gas_limit() / GAS_LIMIT_BOUND_DIVISOR;
    if diff >= limit {
        return if header.gas_limit() > parent.gas_limit() {
            Err(ConsensusError::GasLimitInvalidIncrease {
                parent_gas_limit: parent.gas_limit(),
                child_gas_limit: header.gas_limit(),
            })
        } else {
            Err(ConsensusError::GasLimitInvalidDecrease {
                parent_gas_limit: parent.gas_limit(),
                child_gas_limit: header.gas_limit(),
            })
        };
    }
    // Check that the gas limit is above the minimum allowed gas limit.
    if header.gas_limit() < MINIMUM_GAS_LIMIT {
        return Err(ConsensusError::GasLimitInvalidMinimum {
            child_gas_limit: header.gas_limit(),
        });
    }

    Ok(())
}

// ============================================================================
// L2 Payload Size Validation
// ============================================================================

/// Sum of EIP-2718 encoded L2 transaction bytes.
///
/// Matches go-ethereum `Block.PayloadSize()`: L1 messages are excluded because
/// their calldata is already published on L1.
fn l2_tx_payload_bytes(txs: &[MorphTxEnvelope]) -> u64 {
    txs.iter()
        .filter(|tx| !tx.is_l1_msg())
        .map(|tx| tx.encode_2718_len() as u64)
        .fold(0, u64::saturating_add)
}

/// Rejects blocks whose L2 payload exceeds `max_tx_payload_bytes_per_block`.
///
/// Matches go-ethereum `MorphConfig.IsValidBlockSize` (`size <= limit`).
fn validate_l2_tx_payload_size(
    txs: &[MorphTxEnvelope],
    max_tx_payload_bytes_per_block: u64,
) -> Result<(), ConsensusError> {
    let size = l2_tx_payload_bytes(txs);
    if size > max_tx_payload_bytes_per_block {
        return Err(ConsensusError::other(
            MorphConsensusError::InvalidBlockPayloadSize {
                size,
                limit: max_tx_payload_bytes_per_block,
            },
        ));
    }
    Ok(())
}

// ============================================================================
// L1 Message Validation
// ============================================================================

/// Validates L1 message ordering and internal consistency within a single block.
///
/// This is a **stateless** validation that uses only the block's own transactions
/// and header — it does not require the parent header or any shared mutable state.
///
/// # Checks Performed
///
/// 1. **Position**: All L1 messages must appear at the beginning of the block.
///    Once a regular (L2) transaction appears, no more L1 messages are allowed.
///
/// 2. **Sequential Queue Index**: L1 messages must have strictly sequential
///    `queue_index` values (each = previous + 1).
///
/// 3. **Header Consistency**: If L1 messages are present, `header.next_l1_msg_index`
///    is checked against `last_queue_index + 1`. The strictness depends on the fork:
///    - **Jade onward** (`is_jade == true`): must equal `last_queue_index + 1` exactly,
///      matching go-ethereum's `writeBlockStateWithoutHead` hard-fail (PR #331).
///    - **Pre-Jade**: must be `>= last_queue_index + 1`; it may be strictly greater
///      because the sequencer was permitted to "skip" queue indices not included in
///      the block body ("early L1 msg skip").
///
/// # Cross-Block Validation
///
/// The cross-block check (ensuring `next_l1_msg_index >= parent.next_l1_msg_index`)
/// is performed separately in `validate_header_against_parent`, which has access to
/// the parent header. See the [`MorphConsensus`] doc comment for the full architecture.
///
/// # Example (Valid)
///
/// ```text
/// [L1Msg(queue=5), L1Msg(queue=6), L1Msg(queue=7), RegularTx]
/// // header.next_l1_msg_index = 8  ✓ (exact match, required from Jade onward)
/// // header.next_l1_msg_index = 10 ✓ pre-Jade only (skipped queue indices 8, 9);
/// //                              ❌ rejected from Jade onward
/// ```
///
/// # Example (Invalid - L1 after L2)
///
/// ```text
/// [L1Msg(queue=0), RegularTx, L1Msg(queue=1)]  // ❌ L1 after L2
/// ```
#[inline]
fn validate_l1_messages_in_block(
    txs: &[MorphTxEnvelope],
    header_next_l1_msg_index: u64,
    is_jade: bool,
) -> Result<(), ConsensusError> {
    let mut l1_msg_count = 0u64;
    let mut saw_l2_transaction = false;
    let mut prev_queue_index: Option<u64> = None;

    for tx in txs {
        if tx.is_l1_msg() {
            // Check L1 messages are only at the start of the block (before any L2 tx)
            if saw_l2_transaction {
                return Err(ConsensusError::other(
                    MorphConsensusError::InvalidL1MessageOrder,
                ));
            }

            let tx_queue_index = tx
                .queue_index()
                .ok_or_else(|| ConsensusError::other(MorphConsensusError::MalformedL1Message))?;

            // Check queue indices are strictly sequential (each = previous + 1).
            // Use checked_add to prevent overflow at u64::MAX.
            if let Some(prev) = prev_queue_index {
                let expected = prev.checked_add(1).ok_or_else(|| {
                    ConsensusError::other(MorphConsensusError::L1MessagesNotInOrder {
                        expected: u64::MAX,
                        actual: tx_queue_index,
                    })
                })?;
                if tx_queue_index != expected {
                    return Err(ConsensusError::other(
                        MorphConsensusError::L1MessagesNotInOrder {
                            expected,
                            actual: tx_queue_index,
                        },
                    ));
                }
            }

            prev_queue_index = Some(tx_queue_index);
            l1_msg_count += 1;
        } else {
            saw_l2_transaction = true;
        }
    }

    // Validate header consistency against the L1 messages included in this block.
    //
    // Jade onward: if this block contains L1 messages, `header.next_l1_msg_index`
    // must EXACTLY equal `last_queue_index + 1`.
    //
    // Pre-Jade keeps the lenient lower bound (`>= last_queue_index + 1`): the sequencer
    // was permitted to advance past queue indices not included in the block body
    // ("early L1 msg skip"), so the value may be strictly greater.
    //
    // For blocks with no L1 messages this stateless check is skipped. The engine
    // tree payload validator performs the parent-aware exact check (`parent.next + 0`)
    // once both parent header and block body are available.
    if l1_msg_count > 0 {
        let last_queue_index = prev_queue_index.ok_or_else(|| {
            ConsensusError::msg("internal error: l1_msg_count > 0 but prev_queue_index is None")
        })?;
        let expected = last_queue_index.checked_add(1).ok_or_else(|| {
            ConsensusError::other(MorphConsensusError::InvalidNextL1MessageIndex {
                expected: u64::MAX,
                actual: header_next_l1_msg_index,
            })
        })?;
        let inconsistent = if is_jade {
            header_next_l1_msg_index != expected
        } else {
            header_next_l1_msg_index < expected
        };
        if inconsistent {
            return Err(ConsensusError::other(
                MorphConsensusError::InvalidNextL1MessageIndex {
                    expected,
                    actual: header_next_l1_msg_index,
                },
            ));
        }
    }

    Ok(())
}

/// Validates all MorphTx (0x7F) transactions in a block.
///
/// Performs three checks per MorphTx:
/// 1. **Type hardfork gate**: rejects MorphTx before the Emerald fork is active
/// 2. **Version hardfork gate**: rejects V1 transactions before the Jade fork is
///    active and V2 transactions before the Celadon fork is active
/// 3. **Field validation**: delegates to [`TxMorph::validate()`] for version-specific
///    field constraints (including the V2 authorization-list rules), memo length,
///    and gas price ordering
///
/// See [`TxMorph::validate()`] for the detailed per-version rules.
fn validate_morph_txs(
    txs: &[MorphTxEnvelope],
    is_emerald: bool,
    is_jade: bool,
    is_celadon: bool,
) -> Result<(), ConsensusError> {
    for tx in txs {
        let morph_tx = match tx {
            MorphTxEnvelope::Morph(signed) => signed.tx(),
            _ => continue,
        };

        // Match geth's signer gate: MorphTx type is not supported before Emerald.
        if !is_emerald {
            return Err(ConsensusError::other(MorphConsensusError::InvalidBody(
                "MorphTx type is not yet active (emerald fork not reached)".into(),
            )));
        }

        // Reject MorphTx V1 before Jade fork (hardfork-gated, consensus-only check).
        if !is_jade && morph_tx.version == MORPH_TX_VERSION_1 {
            return Err(ConsensusError::other(MorphConsensusError::InvalidBody(
                "MorphTx version 1 is not yet active (jade fork not reached)".into(),
            )));
        }

        // Reject MorphTx V2 (EIP-7702 authorization list) before Celadon fork.
        if !is_celadon && morph_tx.version == MORPH_TX_VERSION_2 {
            return Err(ConsensusError::other(MorphConsensusError::InvalidBody(
                "MorphTx version 2 is not yet active (celadon fork not reached)".into(),
            )));
        }

        // Reuse primitive-layer validation (version, fee_token_id, reference,
        // memo length, fee_limit constraints, gas price ordering).
        if let Err(reason) = morph_tx.validate() {
            return Err(ConsensusError::other(MorphConsensusError::InvalidBody(
                reason.to_string(),
            )));
        }
    }

    Ok(())
}

// ============================================================================
// Receipts Validation
// ============================================================================

/// Compares a receipts root and logs bloom pre-computed by the executor against the
/// expected values from the block header.
#[inline]
fn verify_receipts_precomputed(
    expected_receipts_root: B256,
    expected_logs_bloom: Bloom,
    receipts_root: B256,
    logs_bloom: Bloom,
) -> Result<(), ConsensusError> {
    if receipts_root != expected_receipts_root {
        return Err(ConsensusError::BodyReceiptRootDiff(
            GotExpected {
                got: receipts_root,
                expected: expected_receipts_root,
            }
            .into(),
        ));
    }
    if logs_bloom != expected_logs_bloom {
        return Err(ConsensusError::BodyBloomLogDiff(
            GotExpected {
                got: logs_bloom,
                expected: expected_logs_bloom,
            }
            .into(),
        ));
    }
    Ok(())
}

/// Verifies the receipts root and logs bloom against the expected values.
///
/// This function:
/// 1. Calculates the receipts root from the provided receipts
/// 2. Calculates the logs bloom by combining all receipt blooms
/// 3. Compares both against the expected values from the block header
fn verify_receipts(
    expected_receipts_root: B256,
    expected_logs_bloom: Bloom,
    receipts: &[MorphReceipt],
) -> Result<(), ConsensusError> {
    // Calculate receipts root
    let receipts_with_bloom: Vec<_> = receipts.iter().map(TxReceipt::with_bloom_ref).collect();
    let receipts_root = alloy_consensus::proofs::calculate_receipt_root(&receipts_with_bloom);

    // Calculate logs bloom by combining all receipt blooms
    let logs_bloom = receipts_with_bloom
        .iter()
        .fold(Bloom::ZERO, |bloom, r| bloom | r.bloom_ref());

    // Compare receipts root
    if receipts_root != expected_receipts_root {
        return Err(ConsensusError::BodyReceiptRootDiff(
            GotExpected {
                got: receipts_root,
                expected: expected_receipts_root,
            }
            .into(),
        ));
    }

    // Compare logs bloom
    if logs_bloom != expected_logs_bloom {
        return Err(ConsensusError::BodyBloomLogDiff(
            GotExpected {
                got: logs_bloom,
                expected: expected_logs_bloom,
            }
            .into(),
        ));
    }

    Ok(())
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::Signed;
    use alloy_genesis::Genesis;
    use alloy_primitives::{Address, B64, B256, Bytes, Signature, U256};
    use morph_chainspec::MORPH_MAX_TX_PAYLOAD_BYTES_PER_BLOCK;
    use morph_primitives::transaction::{MAX_MEMO_LENGTH, MORPH_TX_VERSION_0, TxL1Msg};

    fn create_test_chainspec() -> Arc<MorphChainSpec> {
        create_test_chainspec_with_payload_limit(MORPH_MAX_TX_PAYLOAD_BYTES_PER_BLOCK)
    }

    fn create_test_chainspec_with_payload_limit(
        max_tx_payload_bytes_per_block: u64,
    ) -> Arc<MorphChainSpec> {
        let genesis_json = serde_json::json!({
            "config": {
                "chainId": 1337,
                "homesteadBlock": 0,
                "eip150Block": 0,
                "eip155Block": 0,
                "eip158Block": 0,
                "byzantiumBlock": 0,
                "constantinopleBlock": 0,
                "petersburgBlock": 0,
                "istanbulBlock": 0,
                "berlinBlock": 0,
                "londonBlock": 0,
                "bernoulliBlock": 0,
                "curieBlock": 0,
                "morph203Time": 0,
                "viridianTime": 0,
                "emeraldTime": 0,
                "jadeForkTime": 0,
                "morph": {
                    "maxTxPayloadBytesPerBlock": max_tx_payload_bytes_per_block
                }
            },
            "alloc": {}
        });

        let genesis: Genesis = serde_json::from_value(genesis_json).unwrap();
        Arc::new(MorphChainSpec::from(genesis))
    }

    fn create_l1_msg_tx(queue_index: u64) -> MorphTxEnvelope {
        create_l1_msg_tx_with_input(queue_index, Bytes::default())
    }

    fn create_l1_msg_tx_with_input(queue_index: u64, input: Bytes) -> MorphTxEnvelope {
        use alloy_consensus::Sealed;
        let tx = TxL1Msg {
            queue_index,
            gas_limit: 21000,
            to: Address::ZERO,
            value: U256::ZERO,
            input,
            sender: Address::ZERO,
        };
        // L1 messages have no signature - use Sealed instead of Signed
        MorphTxEnvelope::L1Msg(Sealed::new(tx))
    }

    fn create_regular_tx() -> MorphTxEnvelope {
        create_legacy_tx_with_input(Bytes::default())
    }

    fn create_legacy_tx_with_input(input: Bytes) -> MorphTxEnvelope {
        use alloy_consensus::TxLegacy;
        let tx = TxLegacy {
            gas_limit: 1_000_000,
            input,
            ..Default::default()
        };
        let sig = Signature::new(U256::ZERO, U256::ZERO, false);
        MorphTxEnvelope::Legacy(Signed::new_unchecked(tx, sig, B256::ZERO))
    }

    fn create_sealed_block(
        timestamp: u64,
        transactions: Vec<MorphTxEnvelope>,
    ) -> SealedBlock<Block> {
        create_sealed_block_with_next_l1(timestamp, transactions, 0)
    }

    fn create_sealed_block_with_next_l1(
        timestamp: u64,
        transactions: Vec<MorphTxEnvelope>,
        next_l1_msg_index: u64,
    ) -> SealedBlock<Block> {
        use alloy_consensus::proofs::calculate_transaction_root;
        use reth_primitives_traits::Block as _;

        let transactions_root = calculate_transaction_root(&transactions);
        let mut header = create_morph_header(Header {
            timestamp,
            transactions_root,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            ..Default::default()
        });
        header.next_l1_msg_index = next_l1_msg_index;
        Block::new(
            header,
            BlockBody {
                transactions,
                ommers: Default::default(),
                withdrawals: None,
            },
        )
        .seal_slow()
    }

    /// Create a MorphHeader from a standard Header
    fn create_morph_header(inner: Header) -> MorphHeader {
        inner.into()
    }

    #[test]
    fn test_morph_consensus_creation() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);
        assert_eq!(consensus.chain_spec().inner.chain.id(), 1337);
    }

    #[test]
    fn test_validate_l1_messages_in_block_valid() {
        let txs = [
            create_l1_msg_tx(0),
            create_l1_msg_tx(1),
            create_regular_tx(),
        ];

        // L1 msgs: 0, 1 → last+1=2==header_next
        assert!(validate_l1_messages_in_block(&txs, 2, true).is_ok());
    }

    #[test]
    fn test_validate_l1_messages_in_block_after_regular() {
        let txs = [
            create_l1_msg_tx(0),
            create_regular_tx(),
            create_l1_msg_tx(1),
        ];

        assert!(validate_l1_messages_in_block(&txs, 2, true).is_err());
    }

    #[test]
    fn test_validate_header_extra_data_not_empty() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);
        let header = create_morph_header(Header {
            extra_data: Bytes::from([1, 2, 3].as_slice()),
            nonce: B64::ZERO,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            ..Default::default()
        });
        let sealed = SealedHeader::seal_slow(header);
        let result = consensus.validate_header(&sealed);
        assert!(matches!(
            result,
            Err(ConsensusError::ExtraDataExceedsMax { .. })
        ));
    }

    #[test]
    fn test_validate_header_invalid_difficulty() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);
        let header = create_morph_header(Header {
            difficulty: U256::from(1),
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            nonce: B64::ZERO,
            ..Default::default()
        });
        let sealed = SealedHeader::seal_slow(header);
        let result = consensus.validate_header(&sealed);
        assert!(matches!(
            result,
            Err(ConsensusError::TheMergeDifficultyIsNotZero)
        ));
    }

    #[test]
    fn test_validate_header_invalid_nonce() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);
        let header = create_morph_header(Header {
            nonce: B64::from(1u64),
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            ..Default::default()
        });
        let sealed = SealedHeader::seal_slow(header);
        let result = consensus.validate_header(&sealed);
        assert!(matches!(
            result,
            Err(ConsensusError::TheMergeNonceIsNotZero)
        ));
    }

    #[test]
    fn test_validate_header_invalid_ommers() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);
        let header = create_morph_header(Header {
            nonce: B64::ZERO,
            ommers_hash: B256::ZERO, // not EMPTY_OMMER_ROOT_HASH
            ..Default::default()
        });
        let sealed = SealedHeader::seal_slow(header);
        let result = consensus.validate_header(&sealed);
        assert!(matches!(
            result,
            Err(ConsensusError::TheMergeOmmerRootIsNotEmpty)
        ));
    }

    #[test]
    fn test_validate_header_gas_used_exceeds_limit() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);
        let header = create_morph_header(Header {
            nonce: B64::ZERO,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            gas_limit: 1000,
            gas_used: 2000, // exceeds gas_limit
            ..Default::default()
        });
        let sealed = SealedHeader::seal_slow(header);
        let result = consensus.validate_header(&sealed);
        assert!(matches!(
            result,
            Err(ConsensusError::HeaderGasUsedExceedsGasLimit { .. })
        ));
    }

    #[test]
    fn test_validate_header_valid() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);
        // Create a valid header with timestamp not in the future
        let now = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let header = create_morph_header(Header {
            nonce: B64::ZERO,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            gas_limit: 30_000_000,
            gas_used: 21_000,
            timestamp: now - 10,               // 10 seconds ago
            base_fee_per_gas: Some(1_000_000), // 0.001 Gwei (after Curie)
            ..Default::default()
        });
        let sealed = SealedHeader::seal_slow(header);
        let result = consensus.validate_header(&sealed);
        assert!(result.is_ok());
    }

    // ========================================================================
    // L1 Message Validation Tests
    // ========================================================================

    #[test]
    fn test_validate_l1_messages_in_block_empty_block() {
        let txs: [MorphTxEnvelope; 0] = [];

        // Empty block: no L1 messages → internal check always passes.
        // Any header_next value is accepted because the cross-block
        // monotonicity check is in validate_header_against_parent.
        assert!(validate_l1_messages_in_block(&txs, 0, true).is_ok());
        assert!(validate_l1_messages_in_block(&txs, 5, true).is_ok());
        assert!(validate_l1_messages_in_block(&txs, 100, true).is_ok());
    }

    #[test]
    fn test_validate_l1_messages_in_block_only_l1_messages() {
        let txs = [
            create_l1_msg_tx(0),
            create_l1_msg_tx(1),
            create_l1_msg_tx(2),
        ];

        // last=2, 2+1=3==header_next
        assert!(validate_l1_messages_in_block(&txs, 3, true).is_ok());
    }

    #[test]
    fn test_validate_l1_messages_in_block_only_regular_txs() {
        let txs = [
            create_regular_tx(),
            create_regular_tx(),
            create_regular_tx(),
        ];

        // No L1 messages → internal check passes (header_next not checked)
        assert!(validate_l1_messages_in_block(&txs, 0, true).is_ok());
    }

    #[test]
    fn test_validate_l1_messages_in_block_skipped_index() {
        // Block has 0 then 2 (skipping 1) — caught by sequential check
        let txs = [create_l1_msg_tx(0), create_l1_msg_tx(2)];

        let result = validate_l1_messages_in_block(&txs, 3, true);
        assert!(result.is_err());
        let err_str = result.unwrap_err().to_string();
        assert!(err_str.contains("expected 1"));
        assert!(err_str.contains("got 2"));
    }

    #[test]
    fn test_validate_l1_messages_in_block_non_zero_start_index() {
        // Block starts L1 messages at queue_index 100
        let txs = [
            create_l1_msg_tx(100),
            create_l1_msg_tx(101),
            create_regular_tx(),
        ];

        // last=101, 101+1=102==header_next
        assert!(validate_l1_messages_in_block(&txs, 102, true).is_ok());
    }

    #[test]
    fn test_validate_l1_messages_jade_rejects_skipped_forward_index() {
        // Jade onward: header.next_l1_msg_index must equal last_queue_index + 1 exactly.
        // Here last=1, so the only valid value is 2; a "skipped forward" 5 is rejected,
        // matching go-ethereum's writeBlockStateWithoutHead hard-fail (PR #331).
        let txs = [create_l1_msg_tx(0), create_l1_msg_tx(1)];
        let result = validate_l1_messages_in_block(&txs, 5, true);
        assert!(
            result.is_err(),
            "Jade must reject next_l1_msg_index > last_queue_index + 1"
        );
    }

    #[test]
    fn test_validate_l1_messages_pre_jade_allows_skipped_forward_index() {
        // Pre-Jade keeps the lenient lower bound: the sequencer was permitted to advance
        // past queue indices not included in the block body ("early L1 msg skip").
        let txs = [create_l1_msg_tx(0), create_l1_msg_tx(1)];
        assert!(
            validate_l1_messages_in_block(&txs, 5, false).is_ok(),
            "pre-Jade must allow next_l1_msg_index > last_queue_index + 1"
        );
    }

    #[test]
    fn test_validate_l1_messages_jade_accepts_exact_index() {
        // The exact value (last_queue_index + 1) is accepted under Jade.
        let txs = [create_l1_msg_tx(0), create_l1_msg_tx(1)];
        assert!(validate_l1_messages_in_block(&txs, 2, true).is_ok());
    }

    #[test]
    fn test_validate_l1_messages_in_block_duplicate_index() {
        // Duplicate index: 0, 0 — caught by sequential check (prev=0, expected 1, got 0)
        let txs = [create_l1_msg_tx(0), create_l1_msg_tx(0)];

        let result = validate_l1_messages_in_block(&txs, 1, true);
        assert!(result.is_err());
        let err_str = result.unwrap_err().to_string();
        assert!(err_str.contains("expected 1"));
        assert!(err_str.contains("got 0"));
    }

    #[test]
    fn test_validate_l1_messages_in_block_out_of_order() {
        // Block has 1 then 0 — caught by sequential check (prev=1, expected 2, got 0)
        let txs = [create_l1_msg_tx(1), create_l1_msg_tx(0)];

        let result = validate_l1_messages_in_block(&txs, 2, true);
        assert!(result.is_err());
    }

    #[test]
    fn test_validate_l1_messages_in_block_wrong_next_l1_msg_index() {
        // Valid sequential L1 messages (0, 1, 2) but wrong next_l1_msg_index in header
        let txs = [
            create_l1_msg_tx(0),
            create_l1_msg_tx(1),
            create_l1_msg_tx(2),
            create_regular_tx(),
        ];

        // Header says 2 but should be 3 (last=2, 2+1=3). Value != expected triggers error.
        let result = validate_l1_messages_in_block(&txs, 2, true);
        assert!(result.is_err());
        let err_str = result.unwrap_err().to_string();
        assert!(err_str.contains("expected 3"));
        assert!(err_str.contains("got 2"));
    }

    #[test]
    fn test_validate_l1_messages_in_block_multiple_l1_after_regular() {
        // Multiple L1 messages after regular tx
        let txs = [
            create_l1_msg_tx(0),
            create_regular_tx(),
            create_l1_msg_tx(1),
            create_l1_msg_tx(2),
        ];

        assert!(validate_l1_messages_in_block(&txs, 3, true).is_err());
    }

    // ========================================================================
    // Header Validation Tests (Additional)
    // ========================================================================

    #[test]
    fn test_validate_header_timestamp_in_future() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);
        let future_ts = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600; // 1 hour in the future

        let header = create_morph_header(Header {
            nonce: B64::ZERO,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            gas_limit: 30_000_000,
            timestamp: future_ts,
            base_fee_per_gas: Some(1_000_000),
            ..Default::default()
        });
        let sealed = SealedHeader::seal_slow(header);
        let result = consensus.validate_header(&sealed);
        assert!(matches!(
            result,
            Err(ConsensusError::TimestampIsInFuture { .. })
        ));
    }

    #[test]
    fn test_timestamp_in_future_is_transient_error() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);
        let error = ConsensusError::TimestampIsInFuture {
            timestamp: 2,
            present_timestamp: 1,
        };

        assert!(Consensus::<Block>::is_transient_error(&consensus, &error));
    }

    #[test]
    fn unhashed_field_rejections_are_transient_errors() {
        let consensus = MorphConsensus::new(create_test_chainspec());
        for error in [
            MorphConsensusError::InvalidNextL1MessageIndex {
                expected: 1,
                actual: 2,
            },
            MorphConsensusError::WithdrawTrieRootMismatch {
                expected: alloy_primitives::B256::ZERO,
                actual: alloy_primitives::B256::with_last_byte(1),
            },
        ] {
            assert!(
                Consensus::<Block>::is_transient_error(
                    &consensus,
                    &ConsensusError::other(error.clone())
                ),
                "{error} must not be cached by block hash"
            );
        }
    }

    /// A block rejected via `engine_newL2Block` by a check that L1-derived safe blocks are
    /// exempt from must stay importable via `engine_newSafeL2Block`, which shares its hash.
    #[test]
    fn safe_block_exempt_rejections_are_transient_errors() {
        let consensus = MorphConsensus::new(create_test_chainspec_with_payload_limit(64));
        let parent = SealedHeader::seal_slow(create_valid_morph_header(1000, 30_000_000, 100));
        let child = |timestamp: u64, gas_limit: u64| {
            let mut header = create_valid_morph_header(timestamp, gas_limit, 101);
            header.inner.parent_hash = parent.hash();
            header
        };
        let mut rejections = Vec::new();

        let mut high_base_fee = child(1001, 30_000_000);
        high_base_fee.inner.base_fee_per_gas = Some(MORPH_MAXIMUM_BASE_FEE + 1);
        for header in [
            child(u64::MAX - 10, 30_000_000),
            child(1001, MAX_GAS_LIMIT + 1),
            high_base_fee,
        ] {
            let header = SealedHeader::seal_slow(header);
            assert!(consensus.validate_header_structural(&header).is_ok());
            rejections.push(consensus.validate_header(&header).unwrap_err());
        }

        for header in [
            child(999, 30_000_000),
            child(1001, 60_000_000),
            child(1001, 15_000_000),
        ] {
            let header = SealedHeader::seal_slow(header);
            assert!(
                consensus
                    .validate_header_against_parent_structural(&header, &parent)
                    .is_ok()
            );
            rejections.push(
                consensus
                    .validate_header_against_parent(&header, &parent)
                    .unwrap_err(),
            );
        }

        // Within the 1/1024 step of a parent at the floor, so only the minimum check fails.
        let floor_parent =
            SealedHeader::seal_slow(create_valid_morph_header(1000, MINIMUM_GAS_LIMIT, 100));
        let mut below_floor = create_valid_morph_header(1001, MINIMUM_GAS_LIMIT - 1, 101);
        below_floor.inner.parent_hash = floor_parent.hash();
        let below_floor = SealedHeader::seal_slow(below_floor);
        assert!(
            consensus
                .validate_header_against_parent_structural(&below_floor, &floor_parent)
                .is_ok()
        );
        rejections.push(
            consensus
                .validate_header_against_parent(&below_floor, &floor_parent)
                .unwrap_err(),
        );

        let oversized = create_sealed_block(
            0,
            vec![create_legacy_tx_with_input(Bytes::from(vec![0xab; 256]))],
        );
        assert!(
            consensus
                .validate_block_pre_execution_without_da_limit(&oversized)
                .is_ok()
        );
        rejections.push(
            consensus
                .validate_block_pre_execution(&oversized)
                .unwrap_err(),
        );

        for error in rejections {
            assert!(
                Consensus::<Block>::is_transient_error(&consensus, &error),
                "{error} must not be cached by block hash"
            );
        }
    }

    #[test]
    fn structural_rejections_are_not_transient_errors() {
        let consensus = MorphConsensus::new(create_test_chainspec());
        let gas_used = ConsensusError::HeaderGasUsedExceedsGasLimit {
            gas_used: 2,
            gas_limit: 1,
        };
        assert!(!Consensus::<Block>::is_transient_error(
            &consensus, &gas_used
        ));
        let order = ConsensusError::other(MorphConsensusError::InvalidL1MessageOrder);
        assert!(!Consensus::<Block>::is_transient_error(&consensus, &order));
    }

    #[test]
    fn test_validate_header_gas_limit_exceeds_max() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let header = create_morph_header(Header {
            nonce: B64::ZERO,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            gas_limit: MAX_GAS_LIMIT + 1, // Exceeds max
            timestamp: now - 10,
            base_fee_per_gas: Some(1_000_000),
            ..Default::default()
        });
        let sealed = SealedHeader::seal_slow(header);
        let result = consensus.validate_header(&sealed);
        assert!(matches!(
            result,
            Err(ConsensusError::HeaderGasLimitExceedsMax { .. })
        ));
    }

    #[test]
    fn test_validate_header_base_fee_over_limit() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let header = create_morph_header(Header {
            nonce: B64::ZERO,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            gas_limit: 30_000_000,
            timestamp: now - 10,
            base_fee_per_gas: Some(MORPH_MAXIMUM_BASE_FEE + 1), // Over limit
            ..Default::default()
        });
        let sealed = SealedHeader::seal_slow(header);
        let result = consensus.validate_header(&sealed);
        assert!(result.is_err());
        let err_str = result.unwrap_err().to_string();
        assert!(err_str.contains("over limit"));
    }

    #[test]
    fn test_validate_header_base_fee_missing() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let header = create_morph_header(Header {
            nonce: B64::ZERO,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            gas_limit: 30_000_000,
            timestamp: now - 10,
            base_fee_per_gas: None, // Missing (required)
            ..Default::default()
        });
        let sealed = SealedHeader::seal_slow(header);
        let result = consensus.validate_header(&sealed);
        assert!(matches!(result, Err(ConsensusError::BaseFeeMissing)));
    }

    #[test]
    fn test_validate_header_base_fee_at_max() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let header = create_morph_header(Header {
            nonce: B64::ZERO,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            gas_limit: 30_000_000,
            timestamp: now - 10,
            base_fee_per_gas: Some(MORPH_MAXIMUM_BASE_FEE), // Exactly at max (valid)
            ..Default::default()
        });
        let sealed = SealedHeader::seal_slow(header);
        let result = consensus.validate_header(&sealed);
        assert!(result.is_ok());
    }

    // ========================================================================
    // Header Against Parent Validation Tests
    // ========================================================================

    fn create_valid_morph_header(timestamp: u64, gas_limit: u64, number: u64) -> MorphHeader {
        create_morph_header(Header {
            nonce: B64::ZERO,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            gas_limit,
            timestamp,
            number,
            base_fee_per_gas: Some(1_000_000),
            ..Default::default()
        })
    }

    #[test]
    fn test_validate_header_against_parent_valid() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);

        let parent = create_valid_morph_header(1000, 30_000_000, 100);
        let parent_sealed = SealedHeader::seal_slow(parent);

        let mut child = create_valid_morph_header(1001, 30_000_000, 101);
        child.inner.parent_hash = parent_sealed.hash();
        let child_sealed = SealedHeader::seal_slow(child);

        let result = consensus.validate_header_against_parent(&child_sealed, &parent_sealed);
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_header_against_parent_l1_msg_index_monotonicity() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);

        // Parent has next_l1_msg_index = 10
        let mut parent = create_valid_morph_header(1000, 30_000_000, 100);
        parent.next_l1_msg_index = 10;
        let parent_sealed = SealedHeader::seal_slow(parent);

        // Child with next_l1_msg_index = 15 (increased, valid)
        let mut child = create_valid_morph_header(1001, 30_000_000, 101);
        child.inner.parent_hash = parent_sealed.hash();
        child.next_l1_msg_index = 15;
        let child_sealed = SealedHeader::seal_slow(child);
        assert!(
            consensus
                .validate_header_against_parent(&child_sealed, &parent_sealed)
                .is_ok()
        );

        // Child with next_l1_msg_index = 10 (unchanged, valid — no L1 msgs in block)
        let mut child_same = create_valid_morph_header(1001, 30_000_000, 101);
        child_same.inner.parent_hash = parent_sealed.hash();
        child_same.next_l1_msg_index = 10;
        let child_same_sealed = SealedHeader::seal_slow(child_same);
        assert!(
            consensus
                .validate_header_against_parent(&child_same_sealed, &parent_sealed)
                .is_ok()
        );

        // Child with next_l1_msg_index = 5 (decreased, INVALID)
        let mut child_dec = create_valid_morph_header(1001, 30_000_000, 101);
        child_dec.inner.parent_hash = parent_sealed.hash();
        child_dec.next_l1_msg_index = 5;
        let child_dec_sealed = SealedHeader::seal_slow(child_dec);
        let result = consensus.validate_header_against_parent(&child_dec_sealed, &parent_sealed);
        assert!(result.is_err());
        let err_str = result.unwrap_err().to_string();
        assert!(err_str.contains("expected 10"));
        assert!(err_str.contains("got 5"));
    }

    #[test]
    fn test_validate_header_against_parent_timestamp_less_than_parent() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);

        let parent = create_valid_morph_header(1000, 30_000_000, 100);
        let parent_sealed = SealedHeader::seal_slow(parent);

        let mut child = create_valid_morph_header(999, 30_000_000, 101); // timestamp < parent
        child.inner.parent_hash = parent_sealed.hash();
        let child_sealed = SealedHeader::seal_slow(child);

        let result = consensus.validate_header_against_parent(&child_sealed, &parent_sealed);
        assert!(matches!(
            result,
            Err(ConsensusError::TimestampIsInPast { .. })
        ));
    }

    #[test]
    fn test_validate_header_against_parent_timestamp_equal_to_parent() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);

        let parent = create_valid_morph_header(1000, 30_000_000, 100);
        let parent_sealed = SealedHeader::seal_slow(parent);

        let mut child = create_valid_morph_header(1000, 30_000_000, 101); // timestamp == parent (valid)
        child.inner.parent_hash = parent_sealed.hash();
        let child_sealed = SealedHeader::seal_slow(child);

        let result = consensus.validate_header_against_parent(&child_sealed, &parent_sealed);
        // timestamp >= parent is valid
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_header_against_parent_gas_limit_increase_too_much() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);

        let parent_gas_limit = 30_000_000u64;
        let max_increase = parent_gas_limit / GAS_LIMIT_BOUND_DIVISOR;

        let parent = create_valid_morph_header(1000, parent_gas_limit, 100);
        let parent_sealed = SealedHeader::seal_slow(parent);

        // Increase by more than allowed
        let mut child = create_valid_morph_header(1001, parent_gas_limit + max_increase + 1, 101);
        child.inner.parent_hash = parent_sealed.hash();
        let child_sealed = SealedHeader::seal_slow(child);

        let result = consensus.validate_header_against_parent(&child_sealed, &parent_sealed);
        assert!(matches!(
            result,
            Err(ConsensusError::GasLimitInvalidIncrease { .. })
        ));
    }

    #[test]
    fn test_validate_header_against_parent_gas_limit_decrease_too_much() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);

        let parent_gas_limit = 30_000_000u64;
        let max_decrease = parent_gas_limit / GAS_LIMIT_BOUND_DIVISOR;

        let parent = create_valid_morph_header(1000, parent_gas_limit, 100);
        let parent_sealed = SealedHeader::seal_slow(parent);

        // Decrease by more than allowed
        let mut child = create_valid_morph_header(1001, parent_gas_limit - max_decrease - 1, 101);
        child.inner.parent_hash = parent_sealed.hash();
        let child_sealed = SealedHeader::seal_slow(child);

        let result = consensus.validate_header_against_parent(&child_sealed, &parent_sealed);
        assert!(matches!(
            result,
            Err(ConsensusError::GasLimitInvalidDecrease { .. })
        ));
    }

    #[test]
    fn test_validate_header_against_parent_gas_limit_at_boundary() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);

        let parent_gas_limit = 30_000_000u64;
        let max_change = parent_gas_limit / GAS_LIMIT_BOUND_DIVISOR;

        let parent = create_valid_morph_header(1000, parent_gas_limit, 100);
        let parent_sealed = SealedHeader::seal_slow(parent);

        // Increase by exactly the boundary (diff == limit) should be REJECTED,
        // matching go-ethereum's `diff >= limit` check.
        let mut child_at_boundary =
            create_valid_morph_header(1001, parent_gas_limit + max_change, 101);
        child_at_boundary.inner.parent_hash = parent_sealed.hash();
        let child_sealed = SealedHeader::seal_slow(child_at_boundary);

        let result = consensus.validate_header_against_parent(&child_sealed, &parent_sealed);
        assert!(
            matches!(result, Err(ConsensusError::GasLimitInvalidIncrease { .. })),
            "gas limit change exactly at boundary should be rejected"
        );

        // Increase by one less than the boundary should be ACCEPTED
        let mut child_within =
            create_valid_morph_header(1001, parent_gas_limit + max_change - 1, 101);
        child_within.inner.parent_hash = parent_sealed.hash();
        let child_sealed = SealedHeader::seal_slow(child_within);

        let result = consensus.validate_header_against_parent(&child_sealed, &parent_sealed);
        assert!(
            result.is_ok(),
            "gas limit change within boundary should be accepted"
        );
    }

    #[test]
    fn test_validate_header_against_parent_gas_limit_below_minimum() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);

        // Use a parent gas limit that allows decreasing to below minimum within bounds
        // Parent = MINIMUM_GAS_LIMIT, so max decrease = MINIMUM_GAS_LIMIT / 1024 = 4
        // Child = MINIMUM_GAS_LIMIT - 1 = 4999, change = 1 which is < 4 (within bounds)
        let parent = create_valid_morph_header(1000, MINIMUM_GAS_LIMIT, 100);
        let parent_sealed = SealedHeader::seal_slow(parent);

        let mut child = create_valid_morph_header(1001, MINIMUM_GAS_LIMIT - 1, 101);
        child.inner.parent_hash = parent_sealed.hash();
        let child_sealed = SealedHeader::seal_slow(child);

        let result = consensus.validate_header_against_parent(&child_sealed, &parent_sealed);
        assert!(matches!(
            result,
            Err(ConsensusError::GasLimitInvalidMinimum { .. })
        ));
    }

    #[test]
    fn test_validate_header_against_parent_wrong_parent_hash() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);

        let parent = create_valid_morph_header(1000, 30_000_000, 100);
        let parent_sealed = SealedHeader::seal_slow(parent);

        let mut child = create_valid_morph_header(1001, 30_000_000, 101);
        child.inner.parent_hash = B256::random(); // Wrong parent hash
        let child_sealed = SealedHeader::seal_slow(child);

        let result = consensus.validate_header_against_parent(&child_sealed, &parent_sealed);
        assert!(matches!(result, Err(ConsensusError::ParentHashMismatch(_))));
    }

    #[test]
    fn test_validate_header_against_parent_wrong_block_number() {
        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);

        let parent = create_valid_morph_header(1000, 30_000_000, 100);
        let parent_sealed = SealedHeader::seal_slow(parent);

        let mut child = create_valid_morph_header(1001, 30_000_000, 102); // Should be 101
        child.inner.parent_hash = parent_sealed.hash();
        let child_sealed = SealedHeader::seal_slow(child);

        let result = consensus.validate_header_against_parent(&child_sealed, &parent_sealed);
        assert!(matches!(
            result,
            Err(ConsensusError::ParentBlockNumberMismatch { .. })
        ));
    }

    // ========================================================================
    // Receipts Validation Tests
    // ========================================================================

    #[test]
    fn test_verify_receipts_empty() {
        let receipts: [MorphReceipt; 0] = [];
        // Well-known Ethereum empty-trie root (keccak256 of RLP-encoded empty string).
        // Using a hardcoded constant instead of calculate_receipt_root(&[]) to avoid
        // a circular test that would pass even if the root computation is wrong.
        let empty_root: B256 = "0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421"
            .parse()
            .unwrap();
        let expected_bloom = Bloom::ZERO;

        let result = verify_receipts(empty_root, expected_bloom, &receipts);
        assert!(result.is_ok());
    }

    #[test]
    fn test_verify_receipts_root_mismatch() {
        let receipts: [MorphReceipt; 0] = [];
        let wrong_root = B256::random(); // Wrong root
        let expected_bloom = Bloom::ZERO;

        let result = verify_receipts(wrong_root, expected_bloom, &receipts);
        assert!(matches!(
            result,
            Err(ConsensusError::BodyReceiptRootDiff(_))
        ));
    }

    #[test]
    fn test_verify_receipts_bloom_mismatch() {
        let receipts: [MorphReceipt; 0] = [];
        let expected_root = alloy_consensus::proofs::calculate_receipt_root::<
            alloy_consensus::ReceiptWithBloom<&MorphReceipt>,
        >(&[]);
        let wrong_bloom = Bloom::repeat_byte(0xff); // Wrong bloom

        let result = verify_receipts(expected_root, wrong_bloom, &receipts);
        assert!(matches!(result, Err(ConsensusError::BodyBloomLogDiff(_))));
    }

    // ========================================================================
    // Gas Limit Validation Helper Tests
    // These use Header directly since the generic helper functions work
    // on any type implementing BlockHeader trait.
    // ========================================================================

    fn create_valid_header(timestamp: u64, gas_limit: u64, number: u64) -> Header {
        Header {
            nonce: B64::ZERO,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            gas_limit,
            timestamp,
            number,
            base_fee_per_gas: Some(1_000_000),
            ..Default::default()
        }
    }

    #[test]
    fn test_validate_against_parent_gas_limit_no_change() {
        let parent = create_valid_header(1000, 30_000_000, 100);
        let child = create_valid_header(1001, 30_000_000, 101);

        let result = validate_against_parent_gas_limit(&child, &parent);
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_against_parent_timestamp_valid() {
        let parent = create_valid_header(1000, 30_000_000, 100);
        let child = create_valid_header(1001, 30_000_000, 101);

        // Both pre-Emerald and post-Emerald: strictly greater is always ok
        assert!(validate_against_parent_timestamp(&child, &parent, false).is_ok());
        assert!(validate_against_parent_timestamp(&child, &parent, true).is_ok());
    }

    #[test]
    fn test_validate_against_parent_timestamp_equal_pre_emerald() {
        let parent = create_valid_header(1000, 30_000_000, 100);
        let child = create_valid_header(1000, 30_000_000, 101); // Same timestamp

        // Pre-Emerald: equal timestamp is rejected
        let result = validate_against_parent_timestamp(&child, &parent, false);
        assert!(matches!(
            result,
            Err(ConsensusError::TimestampIsInPast { .. })
        ));
    }

    #[test]
    fn test_validate_against_parent_timestamp_equal_post_emerald() {
        let parent = create_valid_header(1000, 30_000_000, 100);
        let child = create_valid_header(1000, 30_000_000, 101); // Same timestamp

        // Post-Emerald: equal timestamp is allowed
        let result = validate_against_parent_timestamp(&child, &parent, true);
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_against_parent_timestamp_past() {
        let parent = create_valid_header(1000, 30_000_000, 100);
        let child = create_valid_header(999, 30_000_000, 101); // Earlier timestamp

        // Both pre-Emerald and post-Emerald: strictly less is always rejected
        assert!(matches!(
            validate_against_parent_timestamp(&child, &parent, false),
            Err(ConsensusError::TimestampIsInPast { .. })
        ));
        assert!(matches!(
            validate_against_parent_timestamp(&child, &parent, true),
            Err(ConsensusError::TimestampIsInPast { .. })
        ));
    }

    // ========================================================================
    // Coinbase / FeeVault Validation Tests
    // ========================================================================

    #[test]
    fn test_validate_header_coinbase_non_zero_with_fee_vault() {
        // Create a chainspec with FeeVault explicitly enabled
        let genesis_json = serde_json::json!({
            "config": {
                "chainId": 1337,
                "homesteadBlock": 0,
                "eip150Block": 0,
                "eip155Block": 0,
                "eip158Block": 0,
                "byzantiumBlock": 0,
                "constantinopleBlock": 0,
                "petersburgBlock": 0,
                "istanbulBlock": 0,
                "berlinBlock": 0,
                "londonBlock": 0,
                "bernoulliBlock": 0,
                "curieBlock": 0,
                "morph203Time": 0,
                "viridianTime": 0,
                "emeraldTime": 0,
                "morph": {
                    "feeVaultAddress": "0x530000000000000000000000000000000000000a"
                }
            },
            "alloc": {}
        });
        let genesis: Genesis = serde_json::from_value(genesis_json).unwrap();
        let chain_spec = Arc::new(MorphChainSpec::from(genesis));
        assert!(
            chain_spec.is_fee_vault_enabled(),
            "test chainspec must have FeeVault enabled"
        );
        let consensus = MorphConsensus::new(chain_spec);

        let now = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        // Non-zero coinbase with fee vault enabled should fail
        let header = create_morph_header(Header {
            nonce: B64::ZERO,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            beneficiary: Address::repeat_byte(0x01),
            gas_limit: 30_000_000,
            timestamp: now - 10,
            base_fee_per_gas: Some(1_000_000),
            ..Default::default()
        });
        let sealed = SealedHeader::seal_slow(header);

        let result = consensus.validate_header(&sealed);
        assert!(result.is_err());
        let err_str = result.unwrap_err().to_string();
        assert!(err_str.contains("coinbase"));
    }

    // ========================================================================
    // MorphTx Version Validation Tests
    // ========================================================================

    fn create_morph_tx_v0(fee_token_id: u16) -> MorphTxEnvelope {
        use alloy_consensus::Signed;
        use morph_primitives::TxMorph;

        let tx = TxMorph {
            chain_id: 1337,
            nonce: 0,
            gas_limit: 21000,
            max_fee_per_gas: 2_000_000_000,
            max_priority_fee_per_gas: 1_000_000_000,
            to: alloy_primitives::TxKind::Call(Address::repeat_byte(0x01)),
            value: U256::ZERO,
            access_list: Default::default(),
            version: MORPH_TX_VERSION_0,
            fee_token_id,
            fee_limit: U256::from(1000u64),
            reference: None,
            memo: None,
            authorization_list: Vec::new(),
            input: Bytes::new(),
        };
        MorphTxEnvelope::Morph(Signed::new_unchecked(
            tx,
            Signature::new(U256::ZERO, U256::ZERO, false),
            B256::ZERO,
        ))
    }

    fn create_morph_tx_v1(fee_token_id: u16) -> MorphTxEnvelope {
        use alloy_consensus::Signed;
        use morph_primitives::TxMorph;

        let tx = TxMorph {
            chain_id: 1337,
            nonce: 0,
            gas_limit: 21000,
            max_fee_per_gas: 2_000_000_000,
            max_priority_fee_per_gas: 1_000_000_000,
            to: alloy_primitives::TxKind::Call(Address::repeat_byte(0x01)),
            value: U256::ZERO,
            access_list: Default::default(),
            version: MORPH_TX_VERSION_1,
            fee_token_id,
            fee_limit: U256::ZERO,
            reference: Some(B256::repeat_byte(0xab)),
            memo: Some(Bytes::from_static(b"test-memo")),
            authorization_list: Vec::new(),
            input: Bytes::new(),
        };
        MorphTxEnvelope::Morph(Signed::new_unchecked(
            tx,
            Signature::new(U256::ZERO, U256::ZERO, false),
            B256::ZERO,
        ))
    }

    #[test]
    fn test_validate_morph_tx_v0_valid() {
        // V0 with fee_token_id > 0 and no reference/memo
        let txs = [create_morph_tx_v0(1)];
        let result = validate_morph_txs(&txs, true, false, false);
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_morph_tx_v0_zero_fee_token_rejected() {
        // V0 with fee_token_id == 0 should be rejected
        let txs = [create_morph_tx_v0(0)];
        let result = validate_morph_txs(&txs, true, false, false);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("version 0 MorphTx requires FeeTokenID > 0")
        );
    }

    #[test]
    fn test_validate_morph_tx_v0_with_reference_rejected() {
        use alloy_consensus::Signed;
        use morph_primitives::TxMorph;

        let tx = TxMorph {
            chain_id: 1337,
            nonce: 0,
            gas_limit: 21000,
            max_fee_per_gas: 2_000_000_000,
            max_priority_fee_per_gas: 1_000_000_000,
            to: alloy_primitives::TxKind::Call(Address::repeat_byte(0x01)),
            value: U256::ZERO,
            access_list: Default::default(),
            version: MORPH_TX_VERSION_0,
            fee_token_id: 1,
            fee_limit: U256::from(1000u64),
            reference: Some(B256::repeat_byte(0x01)), // V0 should not have reference
            memo: None,
            authorization_list: Vec::new(),
            input: Bytes::new(),
        };
        let envelope = MorphTxEnvelope::Morph(Signed::new_unchecked(
            tx,
            Signature::new(U256::ZERO, U256::ZERO, false),
            B256::ZERO,
        ));

        let txs = [envelope];
        let result = validate_morph_txs(&txs, true, false, false);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("version 0 MorphTx does not support Reference field")
        );
    }

    #[test]
    fn test_validate_morph_tx_v1_before_jade_rejected() {
        // V1 before jade fork should be rejected
        let txs = [create_morph_tx_v1(1)];
        let result = validate_morph_txs(&txs, true, false, false);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("jade fork not reached")
        );
    }

    #[test]
    fn test_validate_morph_tx_v1_after_jade_valid() {
        // V1 after jade fork should pass
        let txs = [create_morph_tx_v1(1)];
        let result = validate_morph_txs(&txs, true, true, true);
        assert!(result.is_ok());
    }

    fn sample_authorization() -> alloy_eips::eip7702::SignedAuthorization {
        alloy_eips::eip7702::Authorization {
            chain_id: U256::from(1337),
            address: Address::repeat_byte(0x42),
            nonce: 0,
        }
        .into_signed(Signature::new(U256::from(1), U256::from(2), false))
    }

    fn create_morph_tx_v2_with(
        version: u8,
        authorization_list: Vec<alloy_eips::eip7702::SignedAuthorization>,
        to: alloy_primitives::TxKind,
    ) -> MorphTxEnvelope {
        use morph_primitives::TxMorph;

        let tx = TxMorph {
            chain_id: 1337,
            nonce: 0,
            gas_limit: 100_000,
            max_fee_per_gas: 2_000_000_000,
            max_priority_fee_per_gas: 1_000_000_000,
            to,
            value: U256::ZERO,
            access_list: Default::default(),
            version,
            fee_token_id: 0,
            fee_limit: U256::ZERO,
            reference: Some(B256::repeat_byte(0xab)),
            memo: Some(Bytes::from_static(b"test-memo")),
            authorization_list,
            input: Bytes::from_static(&[0x60, 0x80]),
        };
        MorphTxEnvelope::Morph(Signed::new_unchecked(
            tx,
            Signature::new(U256::ZERO, U256::ZERO, false),
            B256::ZERO,
        ))
    }

    fn create_morph_tx_v2() -> MorphTxEnvelope {
        create_morph_tx_v2_with(
            MORPH_TX_VERSION_2,
            vec![sample_authorization()],
            alloy_primitives::TxKind::Call(Address::repeat_byte(0x01)),
        )
    }

    #[test]
    fn test_validate_morph_tx_v2_before_celadon_rejected() {
        let txs = [create_morph_tx_v2()];
        let result = validate_morph_txs(&txs, true, true, false);
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("celadon fork not reached")
        );
    }

    #[test]
    fn test_validate_morph_tx_v2_after_celadon_valid() {
        let txs = [create_morph_tx_v2()];
        assert!(validate_morph_txs(&txs, true, true, true).is_ok());
    }

    /// A V2 with an empty list is valid after Celadon (and still Celadon-gated).
    #[test]
    fn test_validate_morph_tx_v2_empty_authorization_list_accepted() {
        let txs = [create_morph_tx_v2_with(
            MORPH_TX_VERSION_2,
            vec![],
            alloy_primitives::TxKind::Call(Address::repeat_byte(0x01)),
        )];
        assert!(validate_morph_txs(&txs, true, true, true).is_ok());
        assert!(
            validate_morph_txs(&txs, true, true, false)
                .unwrap_err()
                .to_string()
                .contains("celadon fork not reached")
        );
    }

    #[test]
    fn test_validate_morph_tx_v2_create_with_authorizations_rejected() {
        let txs = [create_morph_tx_v2_with(
            MORPH_TX_VERSION_2,
            vec![sample_authorization()],
            alloy_primitives::TxKind::Create,
        )];
        let err = validate_morph_txs(&txs, true, true, true)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("MorphTx with an authorization list cannot create a contract"),
            "unexpected error: {err}"
        );
    }

    /// Without authorizations a V2 may create a contract, exactly like V1.
    #[test]
    fn test_validate_morph_tx_v2_create_without_authorizations_accepted() {
        let txs = [create_morph_tx_v2_with(
            MORPH_TX_VERSION_2,
            vec![],
            alloy_primitives::TxKind::Create,
        )];
        assert!(validate_morph_txs(&txs, true, true, true).is_ok());
    }

    #[test]
    fn test_validate_morph_tx_v1_with_authorization_list_rejected() {
        let txs = [create_morph_tx_v2_with(
            MORPH_TX_VERSION_1,
            vec![sample_authorization()],
            alloy_primitives::TxKind::Call(Address::repeat_byte(0x01)),
        )];
        let err = validate_morph_txs(&txs, true, true, true)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("version 1 MorphTx does not support authorization list"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_validate_block_pre_execution_rejects_v2_without_celadon() {
        // `create_test_chainspec` schedules forks through Jade only.
        let consensus = MorphConsensus::new(create_test_chainspec());
        let block = create_sealed_block(0, vec![create_morph_tx_v2()]);

        let err = consensus
            .validate_block_pre_execution(&block)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("celadon fork not reached"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_validate_block_pre_execution_uses_chainspec_celadon_activation() {
        let genesis_json = serde_json::json!({
            "config": {
                "chainId": 1337,
                "homesteadBlock": 0,
                "eip150Block": 0,
                "eip155Block": 0,
                "eip158Block": 0,
                "byzantiumBlock": 0,
                "constantinopleBlock": 0,
                "petersburgBlock": 0,
                "istanbulBlock": 0,
                "berlinBlock": 0,
                "londonBlock": 0,
                "bernoulliBlock": 0,
                "curieBlock": 0,
                "morph203Time": 0,
                "viridianTime": 0,
                "emeraldTime": 0,
                "jadeForkTime": 0,
                "celadonTime": 1000,
                "morph": {}
            },
            "alloc": {}
        });
        let genesis: Genesis = serde_json::from_value(genesis_json).unwrap();
        let consensus = MorphConsensus::new(Arc::new(MorphChainSpec::from(genesis)));

        let before = create_sealed_block(999, vec![create_morph_tx_v2()]);
        let err = consensus
            .validate_block_pre_execution(&before)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("celadon fork not reached"),
            "unexpected error: {err}"
        );

        let after = create_sealed_block(1000, vec![create_morph_tx_v2()]);
        assert!(consensus.validate_block_pre_execution(&after).is_ok());
    }

    #[test]
    fn test_validate_block_pre_execution_uses_chainspec_jade_activation() {
        let consensus = MorphConsensus::new(create_test_chainspec());
        let block = create_sealed_block(0, vec![create_morph_tx_v1(1)]);

        let result = consensus.validate_block_pre_execution(&block);

        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_block_pre_execution_rejects_morph_tx_before_emerald() {
        let genesis_json = serde_json::json!({
            "config": {
                "chainId": 1337,
                "homesteadBlock": 0,
                "eip150Block": 0,
                "eip155Block": 0,
                "eip158Block": 0,
                "byzantiumBlock": 0,
                "constantinopleBlock": 0,
                "petersburgBlock": 0,
                "istanbulBlock": 0,
                "berlinBlock": 0,
                "londonBlock": 0,
                "bernoulliBlock": 0,
                "curieBlock": 0,
                "morph203Time": 0,
                "viridianTime": 0,
                "emeraldTime": 1000,
                "jadeForkTime": 2000,
                "morph": {}
            },
            "alloc": {}
        });
        let genesis: Genesis = serde_json::from_value(genesis_json).unwrap();
        let consensus = MorphConsensus::new(Arc::new(MorphChainSpec::from(genesis)));
        let block = create_sealed_block(999, vec![create_morph_tx_v0(1)]);

        let result = consensus.validate_block_pre_execution(&block);

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("emerald fork not reached")
        );
    }

    #[test]
    fn test_l2_tx_payload_bytes_excludes_l1_messages() {
        let l1 = create_l1_msg_tx_with_input(
            0,
            Bytes::from(vec![1u8; MORPH_MAX_TX_PAYLOAD_BYTES_PER_BLOCK as usize + 1]),
        );
        let l2 = create_regular_tx();

        assert_eq!(l2_tx_payload_bytes(std::slice::from_ref(&l1)), 0);
        assert_eq!(
            l2_tx_payload_bytes(&[l1, l2.clone()]),
            l2_tx_payload_bytes(std::slice::from_ref(&l2))
        );
    }

    #[test]
    fn test_validate_block_pre_execution_accepts_payload_under_default_limit() {
        let consensus = MorphConsensus::new(create_test_chainspec());
        // A default legacy tx is well under the 720 KiB cap.
        let block = create_sealed_block(0, vec![create_regular_tx()]);

        assert!(consensus.validate_block_pre_execution(&block).is_ok());
        assert!(
            l2_tx_payload_bytes(&block.body().transactions) <= MORPH_MAX_TX_PAYLOAD_BYTES_PER_BLOCK
        );
    }

    #[test]
    fn test_validate_block_pre_execution_rejects_oversized_l2_payload() {
        let consensus = MorphConsensus::new(create_test_chainspec());
        let oversized = create_legacy_tx_with_input(Bytes::from(vec![
            0u8;
            MORPH_MAX_TX_PAYLOAD_BYTES_PER_BLOCK
                as usize
        ]));
        let size = l2_tx_payload_bytes(std::slice::from_ref(&oversized));
        assert!(size > MORPH_MAX_TX_PAYLOAD_BYTES_PER_BLOCK);

        let block = create_sealed_block(0, vec![oversized]);
        let result = consensus.validate_block_pre_execution(&block);

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("invalid block payload size"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_validate_block_pre_execution_uses_genesis_payload_limit() {
        let tx = create_legacy_tx_with_input(Bytes::from(vec![0u8; 1024]));
        let size = l2_tx_payload_bytes(std::slice::from_ref(&tx));
        let block = create_sealed_block(0, vec![tx]);

        let at_limit = MorphConsensus::new(create_test_chainspec_with_payload_limit(size));
        assert!(at_limit.validate_block_pre_execution(&block).is_ok());

        let below_limit = MorphConsensus::new(create_test_chainspec_with_payload_limit(size - 1));
        let err = below_limit
            .validate_block_pre_execution(&block)
            .unwrap_err()
            .to_string();
        assert!(err.contains(&format!("exceeds limit {}", size - 1)));
    }

    #[test]
    fn test_validate_block_pre_execution_ignores_large_l1_messages() {
        let consensus = MorphConsensus::new(create_test_chainspec());
        let huge_l1 = create_l1_msg_tx_with_input(
            0,
            Bytes::from(vec![
                1u8;
                MORPH_MAX_TX_PAYLOAD_BYTES_PER_BLOCK as usize + 1024
            ]),
        );
        let block = create_sealed_block_with_next_l1(0, vec![huge_l1, create_regular_tx()], 1);

        assert!(consensus.validate_block_pre_execution(&block).is_ok());
    }

    #[test]
    fn test_validate_morph_tx_v1_fee_token_0_with_fee_limit_rejected() {
        use alloy_consensus::Signed;
        use morph_primitives::TxMorph;

        // V1 with fee_token_id == 0 and non-zero fee_limit is invalid
        let tx = TxMorph {
            chain_id: 1337,
            nonce: 0,
            gas_limit: 21000,
            max_fee_per_gas: 2_000_000_000,
            max_priority_fee_per_gas: 1_000_000_000,
            to: alloy_primitives::TxKind::Call(Address::repeat_byte(0x01)),
            value: U256::ZERO,
            access_list: Default::default(),
            version: MORPH_TX_VERSION_1,
            fee_token_id: 0,
            fee_limit: U256::from(100u64), // non-zero with fee_token_id=0
            reference: None,
            memo: None,
            authorization_list: Vec::new(),
            input: Bytes::new(),
        };
        let envelope = MorphTxEnvelope::Morph(Signed::new_unchecked(
            tx,
            Signature::new(U256::ZERO, U256::ZERO, false),
            B256::ZERO,
        ));

        let txs = [envelope];
        let result = validate_morph_txs(&txs, true, true, true);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("version 1 MorphTx cannot have FeeLimit when FeeTokenID is 0")
        );
    }

    #[test]
    fn test_validate_morph_tx_v1_memo_too_long_rejected() {
        use alloy_consensus::Signed;
        use morph_primitives::TxMorph;

        let tx = TxMorph {
            chain_id: 1337,
            nonce: 0,
            gas_limit: 21000,
            max_fee_per_gas: 2_000_000_000,
            max_priority_fee_per_gas: 1_000_000_000,
            to: alloy_primitives::TxKind::Call(Address::repeat_byte(0x01)),
            value: U256::ZERO,
            access_list: Default::default(),
            version: MORPH_TX_VERSION_1,
            fee_token_id: 1,
            fee_limit: U256::from(100u64),
            reference: None,
            memo: Some(Bytes::from(vec![0xab; MAX_MEMO_LENGTH + 1])), // too long
            authorization_list: Vec::new(),
            input: Bytes::new(),
        };
        let envelope = MorphTxEnvelope::Morph(Signed::new_unchecked(
            tx,
            Signature::new(U256::ZERO, U256::ZERO, false),
            B256::ZERO,
        ));

        let txs = [envelope];
        let result = validate_morph_txs(&txs, true, true, true);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("memo exceeds maximum length")
        );
    }

    #[test]
    fn test_validate_morph_tx_unsupported_version_rejected() {
        use alloy_consensus::Signed;
        use morph_primitives::TxMorph;

        let tx = TxMorph {
            chain_id: 1337,
            nonce: 0,
            gas_limit: 21000,
            max_fee_per_gas: 2_000_000_000,
            max_priority_fee_per_gas: 1_000_000_000,
            to: alloy_primitives::TxKind::Call(Address::repeat_byte(0x01)),
            value: U256::ZERO,
            access_list: Default::default(),
            version: 99, // Unsupported version
            fee_token_id: 1,
            fee_limit: U256::from(100u64),
            reference: None,
            memo: None,
            authorization_list: Vec::new(),
            input: Bytes::new(),
        };
        let envelope = MorphTxEnvelope::Morph(Signed::new_unchecked(
            tx,
            Signature::new(U256::ZERO, U256::ZERO, false),
            B256::ZERO,
        ));

        let txs = [envelope];
        let result = validate_morph_txs(&txs, true, true, true);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("unsupported MorphTx version")
        );
    }

    #[test]
    fn test_validate_morph_txs_skips_non_morph_tx() {
        // Regular transactions should be skipped entirely
        let txs = [create_regular_tx(), create_l1_msg_tx(0)];
        let result = validate_morph_txs(&txs, false, false, false);
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_morph_txs_mixed_block() {
        // Mixed block with valid V0 MorphTx and regular txs
        let txs = [
            create_l1_msg_tx(0),
            create_regular_tx(),
            create_morph_tx_v0(1),
        ];
        let result = validate_morph_txs(&txs, true, false, false);
        assert!(result.is_ok());
    }

    // ========================================================================
    // L1 Message Queue Index Overflow Tests
    // ========================================================================

    #[test]
    fn test_validate_l1_messages_in_block_queue_index_overflow() {
        // When prev_queue_index is u64::MAX, checked_add should fail
        let txs = [create_l1_msg_tx(u64::MAX - 1), create_l1_msg_tx(u64::MAX)];

        // last=MAX, MAX+1 overflows
        let result = validate_l1_messages_in_block(&txs, 0, true);
        assert!(result.is_err());
    }

    #[test]
    fn test_validate_l1_messages_in_block_single_l1() {
        let txs = [create_l1_msg_tx(42)];
        // last=42, 42+1=43==header_next
        assert!(validate_l1_messages_in_block(&txs, 43, true).is_ok());
        // Wrong header_next
        assert!(validate_l1_messages_in_block(&txs, 42, true).is_err());
    }

    // ========================================================================
    // Post-Execution Validation Tests
    // ========================================================================

    #[test]
    fn test_validate_block_post_execution_gas_mismatch() {
        use alloy_consensus::Receipt;
        use morph_primitives::{MorphReceipt, MorphTransactionReceipt};

        let chain_spec = create_test_chainspec();
        let consensus = MorphConsensus::new(chain_spec);

        // Create a receipt with cumulative_gas_used = 21000
        let receipt = MorphReceipt::Legacy(MorphTransactionReceipt::with_l1_fee(
            Receipt {
                status: true.into(),
                cumulative_gas_used: 21000,
                logs: vec![],
            },
            U256::ZERO,
        ));

        let result = BlockExecutionResult {
            receipts: vec![receipt],
            requests: Default::default(),
            gas_used: 21000,
            blob_gas_used: 0,
        };

        // Create a block header with gas_used = 50000 (mismatch!)
        let header = create_morph_header(Header {
            nonce: B64::ZERO,
            ommers_hash: EMPTY_OMMER_ROOT_HASH,
            gas_limit: 30_000_000,
            gas_used: 50000, // Does not match receipt
            timestamp: 1000,
            base_fee_per_gas: Some(1_000_000),
            ..Default::default()
        });
        let body = morph_primitives::BlockBody {
            transactions: vec![create_regular_tx()],
            ommers: vec![],
            withdrawals: None,
        };
        let block = morph_primitives::Block { header, body };
        let recovered =
            reth_primitives_traits::RecoveredBlock::new_unhashed(block, vec![Address::ZERO]);

        let post_result = consensus.validate_block_post_execution(&recovered, &result, None, None);
        assert!(matches!(
            post_result,
            Err(ConsensusError::BlockGasUsed { .. })
        ));
    }

    /// The gas a header reports is that of the block, which from Monteverde on is not the sum of
    /// what its transactions paid for.
    #[test]
    fn post_execution_gas_used_is_the_executors_not_the_receipts() {
        use alloy_consensus::Receipt;
        use morph_primitives::MorphTransactionReceipt;

        // Three transfers of which one creates an account: 63,000 execution gas and 183,600
        // state gas.
        let receipts: Vec<_> = [204_600, 225_600, 246_600]
            .into_iter()
            .map(|cumulative_gas_used| {
                MorphReceipt::Legacy(MorphTransactionReceipt::with_l1_fee(
                    Receipt {
                        status: true.into(),
                        cumulative_gas_used,
                        logs: vec![],
                    },
                    U256::ZERO,
                ))
            })
            .collect();
        let receipts_root = alloy_consensus::proofs::calculate_receipt_root(
            &receipts
                .iter()
                .map(TxReceipt::with_bloom_ref)
                .collect::<Vec<_>>(),
        );
        let result = BlockExecutionResult {
            receipts,
            requests: Default::default(),
            gas_used: 183_600,
            blob_gas_used: 0,
        };

        let consensus = MorphConsensus::new(create_test_chainspec());
        let validate = |gas_used| {
            let block = Block {
                header: create_morph_header(Header {
                    gas_limit: 30_000_000,
                    gas_used,
                    receipts_root,
                    ..Default::default()
                }),
                body: BlockBody::default(),
            };
            let block = RecoveredBlock::new_unhashed(block, vec![]);
            consensus.validate_block_post_execution(&block, &result, None, None)
        };
        assert!(validate(183_600).is_ok());
        for wrong in [63_000, 246_600] {
            assert!(matches!(
                validate(wrong),
                Err(ConsensusError::BlockGasUsed { .. })
            ));
        }
    }

    const MONTEVERDE_TIME: u64 = 2_000;

    fn monteverde_consensus() -> MorphConsensus {
        let genesis: Genesis = serde_json::from_value(serde_json::json!({
            "config": {
                "chainId": 1337,
                "bernoulliBlock": 0,
                "curieBlock": 0,
                "morph203Time": 0,
                "viridianTime": 0,
                "emeraldTime": 0,
                "jadeForkTime": 0,
                "celadonTime": 0,
                "monteverdeTime": MONTEVERDE_TIME,
                "morph": {}
            },
            "alloc": {}
        }))
        .unwrap();
        MorphConsensus::new(Arc::new(MorphChainSpec::from(genesis)))
    }

    #[test]
    fn monteverde_rejects_header_fields_morph_does_not_use() {
        type Case = (fn(&mut Header), ConsensusError);
        let cases: [Case; 7] = [
            (
                |header| header.withdrawals_root = Some(B256::ZERO),
                ConsensusError::WithdrawalsRootUnexpected,
            ),
            (
                |header| header.blob_gas_used = Some(0),
                ConsensusError::BlobGasUsedUnexpected,
            ),
            (
                |header| header.excess_blob_gas = Some(0),
                ConsensusError::ExcessBlobGasUnexpected,
            ),
            (
                |header| header.parent_beacon_block_root = Some(B256::ZERO),
                ConsensusError::ParentBeaconBlockRootUnexpected,
            ),
            (
                |header| header.requests_hash = Some(B256::ZERO),
                ConsensusError::RequestsHashUnexpected,
            ),
            (
                |header| header.block_access_list_hash = Some(B256::ZERO),
                ConsensusError::BlockAccessListHashUnexpected,
            ),
            (
                |header| header.slot_number = Some(0),
                ConsensusError::SlotNumberUnexpected,
            ),
        ];

        let consensus = monteverde_consensus();
        let validate = |timestamp, set: fn(&mut Header)| {
            let mut header = create_valid_morph_header(timestamp, 30_000_000, 100);
            set(&mut header.inner);
            consensus.validate_header(&SealedHeader::seal_slow(header))
        };
        assert!(validate(MONTEVERDE_TIME, |_| {}).is_ok());
        for (set, expected) in cases {
            let error = validate(MONTEVERDE_TIME, set).unwrap_err();
            assert_eq!(error.to_string(), expected.to_string());
            // The block hash commits to these fields, so the verdict can be cached.
            assert!(!Consensus::<Block>::is_transient_error(&consensus, &error));

            // Blocks from before the fork stay as valid as they were.
            assert!(validate(MONTEVERDE_TIME - 1, set).is_ok());
        }
    }

    /// With nothing before it, a block access list hash arrives at other nodes as a withdrawals
    /// root. The header keeps its hash, so it has to be rejected in that form as well.
    #[test]
    fn monteverde_rejects_a_block_access_list_hash_in_disguise() {
        let mut header = create_valid_morph_header(MONTEVERDE_TIME, 30_000_000, 100).inner;
        header.block_access_list_hash = Some(B256::repeat_byte(7));
        let decoded: Header = alloy_rlp::decode_exact(alloy_rlp::encode(&header)).unwrap();
        assert_eq!(decoded.hash_slow(), header.hash_slow());
        assert_eq!(decoded.block_access_list_hash, None);

        let decoded = SealedHeader::seal_slow(create_morph_header(decoded));
        assert!(matches!(
            monteverde_consensus().validate_header(&decoded),
            Err(ConsensusError::WithdrawalsRootUnexpected)
        ));
    }

    #[test]
    fn test_structural_exemptions_preserve_hard_invariants() {
        let consensus = MorphConsensus::new(create_test_chainspec_with_payload_limit(64));

        let parent = SealedHeader::seal_slow(create_valid_morph_header(1000, 30_000_000, 100));

        // Future timestamp, doubled gas_limit (> 1/1024), and base_fee > MORPH_MAXIMUM_BASE_FEE:
        // full validation rejects each, while structural (Safe) validation exempts them.
        let future_ts = u64::MAX - 10;
        let mut child = create_valid_morph_header(future_ts, 60_000_000, 101);
        child.inner.parent_hash = parent.hash();
        child.inner.base_fee_per_gas = Some(MORPH_MAXIMUM_BASE_FEE + 1);
        let child_sealed = SealedHeader::seal_slow(child.clone());

        assert!(matches!(
            consensus.validate_header(&child_sealed),
            Err(ConsensusError::TimestampIsInFuture { .. })
        ));
        assert!(consensus.validate_header_structural(&child_sealed).is_ok());

        assert!(matches!(
            consensus.validate_header_against_parent(&child_sealed, &parent),
            Err(ConsensusError::GasLimitInvalidIncrease { .. })
        ));
        assert!(
            consensus
                .validate_header_against_parent_structural(&child_sealed, &parent)
                .is_ok()
        );

        // Timestamp behind parent: rejected by full validation, exempted for Safe (structural).
        let mut past_child = child;
        past_child.inner.timestamp = 999;
        let past_sealed = SealedHeader::seal_slow(past_child);
        assert!(matches!(
            consensus.validate_header_against_parent(&past_sealed, &parent),
            Err(ConsensusError::TimestampIsInPast { .. })
        ));
        assert!(
            consensus
                .validate_header_against_parent_structural(&past_sealed, &parent)
                .is_ok()
        );

        // Structural violations (e.g. non-empty extra_data or gas_used > gas_limit) still fail.
        let mut bad_extra = create_valid_morph_header(1001, 30_000_000, 101);
        bad_extra.inner.extra_data = Bytes::from_static(b"bad");
        assert!(
            consensus
                .validate_header_structural(&SealedHeader::seal_slow(bad_extra))
                .is_err()
        );

        // Oversized L2 payload: rejected by full pre-execution, accepted by without_da_limit.
        let oversized_tx = create_legacy_tx_with_input(Bytes::from(vec![0xab; 256]));
        let oversized_block = create_sealed_block(0, vec![oversized_tx]);
        assert!(
            consensus
                .validate_block_pre_execution(&oversized_block)
                .is_err()
        );
        assert!(
            consensus
                .validate_block_pre_execution_without_da_limit(&oversized_block)
                .is_ok()
        );
    }

    #[test]
    fn test_validate_header_against_parent_allows_pre_jade_decreased_l1_msg_index() {
        let genesis_json = serde_json::json!({
            "config": {
                "chainId": 1337,
                "homesteadBlock": 0,
                "eip150Block": 0,
                "eip155Block": 0,
                "eip158Block": 0,
                "byzantiumBlock": 0,
                "constantinopleBlock": 0,
                "petersburgBlock": 0,
                "istanbulBlock": 0,
                "berlinBlock": 0,
                "londonBlock": 0,
                "bernoulliBlock": 0,
                "curieBlock": 0,
                "morph203Time": 0,
                "viridianTime": 0,
                "emeraldTime": 0,
                "jadeForkTime": 2000,
                "morph": {}
            },
            "alloc": {}
        });
        let genesis: Genesis = serde_json::from_value(genesis_json).unwrap();
        let consensus = MorphConsensus::new(Arc::new(MorphChainSpec::from(genesis)));

        let mut parent = create_valid_morph_header(1000, 30_000_000, 100);
        parent.next_l1_msg_index = 10;
        let parent_sealed = SealedHeader::seal_slow(parent);

        // Pre-Jade (timestamp 1001 < 2000): decreased next_l1_msg_index is allowed on headers.
        let mut pre_jade_child = create_valid_morph_header(1001, 30_000_000, 101);
        pre_jade_child.inner.parent_hash = parent_sealed.hash();
        pre_jade_child.next_l1_msg_index = 0;
        let pre_jade_sealed = SealedHeader::seal_slow(pre_jade_child);
        assert!(
            consensus
                .validate_header_against_parent(&pre_jade_sealed, &parent_sealed)
                .is_ok()
        );

        // Post-Jade (timestamp 2000 >= 2000): decreased next_l1_msg_index is rejected.
        let mut post_jade_child = create_valid_morph_header(2000, 30_000_000, 101);
        post_jade_child.inner.parent_hash = parent_sealed.hash();
        post_jade_child.next_l1_msg_index = 0;
        let post_jade_sealed = SealedHeader::seal_slow(post_jade_child);
        assert!(
            consensus
                .validate_header_against_parent(&post_jade_sealed, &parent_sealed)
                .is_err()
        );
    }
}
