//! Block execution for Morph L2.
//!
//! This module provides block execution functionality for Morph, including:
//! - [`MorphBlockExecutor`]: The main block executor
//! - [`BlockGasPool`]: The gas a block has left for more transactions
//! - [`MorphReceiptBuilder`]: Receipt construction for transactions

mod gas;
mod receipt;
mod simulate;

pub use gas::BlockGasPool;
pub(crate) use receipt::{
    DefaultMorphReceiptBuilder, MorphReceiptBuilder, MorphReceiptBuilderCtx, MorphReceiptTxFields,
};

use crate::evm::MorphEvm;
use alloy_consensus::{Transaction, transaction::TxHashRef};
use alloy_eip7928::{BlockAccessIndex, BlockAccessList};
use alloy_primitives::{Address, B256};
use evm2::{AnyError, EvmFeatures, TxResultWithState, evm::Bal, registry::HandlerError};
use morph_primitives::{MorphReceipt, MorphTxEnvelope, MorphTxType};
use morph_revm::{
    L1_GAS_PRICE_ORACLE_ADDRESS, MorphEvmTypes, MorphInvalidTransaction, TokenFeeInfo,
    encode_simulated_tx_for_l1_fee,
};
use reth_evm::{
    BlockExecutionError, BlockExecutionOutput, BlockExecutor, BlockTransactionResult,
    BlockValidationError, ExecutorTx, GasOutput, InternalBlockExecutionError, InvalidTxError,
    RecoveredTx, execute::map_database_error,
};
use reth_execution_types::{BlockExecutionResult, BlockState, StateUpdate};
use std::{any::Any, sync::Arc};

/// A transaction validation failure reported by the Morph EVM.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MorphInvalidTxError(HandlerError);

impl core::fmt::Display for MorphInvalidTxError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.fmt(f)
    }
}

impl core::error::Error for MorphInvalidTxError {}

impl InvalidTxError for MorphInvalidTxError {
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

    /// Exposes the wrapped [`HandlerError`] so RPC layers can recover the structured error.
    fn as_any(&self) -> &(dyn Any + 'static) {
        &self.0
    }
}

/// Maps a handler error for transaction `hash` onto reth's block execution errors.
///
/// Rejections of the transaction, Morph's own included, are block validation errors. A failed
/// state read is not a verdict on the transaction, so it stays an internal error unless the
/// database classifies it as invalid input.
fn map_transaction_error(error: HandlerError, hash: B256) -> BlockExecutionError {
    match error {
        HandlerError::Database(ref database_error) if !database_error.is_fatal() => {
            BlockValidationError::EVM {
                hash,
                error: AnyError::new(error),
            }
            .into()
        }
        HandlerError::Database(_)
        | HandlerError::Fatal(_)
        | HandlerError::WrongTransactionType { .. } => InternalBlockExecutionError::EVM {
            hash,
            error: AnyError::new(error),
        }
        .into(),
        error => BlockValidationError::InvalidTx {
            hash,
            error: Box::new(MorphInvalidTxError(error)),
        }
        .into(),
    }
}

/// Returns the Morph error carried by a block execution error, if there is one.
pub fn morph_invalid_tx_error(error: &BlockExecutionError) -> Option<&MorphInvalidTransaction> {
    let handler_error = match error {
        BlockExecutionError::Validation(BlockValidationError::InvalidTx { error, .. }) => {
            error.as_any().downcast_ref::<HandlerError>()?
        }
        BlockExecutionError::Validation(BlockValidationError::Other(error)) => {
            error.downcast_ref::<HandlerError>()?
        }
        _ => return None,
    };
    handler_error.external_ref::<MorphInvalidTransaction>()
}

/// The fields a receipt needs from the transaction itself.
#[derive(Debug, Clone)]
struct TxReceiptInput {
    tx_type: MorphTxType,
    is_l1_msg: bool,
    gas_limit: u64,
    sender: Address,
    morph_tx_fields: Option<MorphReceiptTxFields>,
}

/// The result of executing a Morph transaction.
///
/// Carries the EVM result together with the transaction data needed to build its receipt
/// during [`MorphBlockExecutor::commit_transaction`].
#[derive(Debug)]
pub struct MorphTxResult {
    /// The raw EVM execution result and state diff.
    result: TxResultWithState<MorphEvmTypes>,
    input: TxReceiptInput,
}

impl BlockTransactionResult<MorphEvmTypes> for MorphTxResult {
    fn result(&self) -> &TxResultWithState<MorphEvmTypes> {
        &self.result
    }

    fn into_result(self) -> TxResultWithState<MorphEvmTypes> {
        self.result
    }
}

/// Block executor for Morph L2 blocks.
///
/// This executor handles Morph-specific block execution logic, differing from
/// standard Ethereum execution in several key ways:
///
/// ## L1 Fee Calculation
/// All L2 transactions (except L1 messages) must pay an L1 data fee for posting
/// transaction data to L1. This fee is calculated based on:
/// - The RLP-encoded transaction size
/// - Current L1 gas price from the L1 Gas Price Oracle contract
/// - Hardfork-specific fee calculation logic (pre-Curie vs post-Curie)
///
/// ## Token Fee Support (MorphTx 0x7F)
/// MorphTx transactions allow users to pay gas fees using ERC20 tokens.
/// The executor extracts token fee information from the L2TokenRegistry contract,
/// including exchange rate and scale factor.
///
/// ## Execution Flow
/// 1. `apply_pre_execution_changes`: Set up state and load contracts
/// 2. `execute_transaction_without_commit`: Execute transaction in EVM
/// 3. `commit_transaction`: Build the receipt, commit state
/// 4. `finish`: Return final execution result with all receipts
#[expect(missing_debug_implementations)]
pub struct MorphBlockExecutor<'a> {
    /// The EVM used by executor (owned, not a reference)
    evm: MorphEvm<'a>,
    /// Receipt builder
    receipt_builder: DefaultMorphReceiptBuilder,
    /// Receipts of executed transactions
    receipts: Vec<MorphReceipt>,
    /// Sum of the gas transactions paid for, as receipts report it.
    gas_used: u64,
    /// Execution gas of the block. Counted before refunds from Monteverde on (EIP-7778), and equal
    /// to `gas_used` until then.
    execution_gas_used: u64,
    /// State gas of the block (EIP-8037). Zero before Monteverde.
    state_gas_used: u64,
    /// Gas unavailable to later transactions in this block.
    gas_pool: BlockGasPool,
    /// Accumulated state changes of the block.
    block_state: BlockState,
    state_update_hook: Option<Box<dyn FnMut(StateUpdate) + Send>>,
}

impl<'a> MorphBlockExecutor<'a> {
    /// Creates a new [`MorphBlockExecutor`].
    ///
    /// # Arguments
    /// * `evm` - The EVM instance configured for Morph execution
    /// * `receipt_builder` - Builder for constructing transaction receipts
    /// * `tx_count_hint` - Expected number of transactions, when known
    pub(crate) fn new(
        evm: MorphEvm<'a>,
        receipt_builder: DefaultMorphReceiptBuilder,
        tx_count_hint: Option<usize>,
    ) -> Self {
        Self {
            evm,
            receipt_builder,
            receipts: Vec::with_capacity(tx_count_hint.unwrap_or_default()),
            gas_used: 0,
            execution_gas_used: 0,
            state_gas_used: 0,
            gas_pool: BlockGasPool::default(),
            block_state: BlockState::new(),
            state_update_hook: None,
        }
    }

    /// Checks that the block has enough gas left for a transaction.
    ///
    /// Receipt gas cannot be used here: L1 messages report their actual execution cost in receipts
    /// but reserve their full gas limit for block packing.
    fn validate_block_gas_left(
        &self,
        tx_gas_limit: u64,
        is_l1_msg: bool,
    ) -> Result<(), BlockExecutionError> {
        self.gas_pool
            .check(
                self.evm.version(),
                self.evm.block().gas_limit.saturating_to(),
                tx_gas_limit,
                is_l1_msg,
            )
            .map_err(|block_available_gas| {
                BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                    transaction_gas_limit: tx_gas_limit,
                    block_available_gas,
                }
                .into()
            })
    }

    /// Extract MorphTx-specific fields for MorphTx (0x7F) transactions.
    ///
    /// MorphTx transactions include:
    /// - Token fee information (when using ERC20 for gas payment)
    /// - Transaction metadata (version, reference, memo)
    fn morph_tx_fields(
        tx: &MorphTxEnvelope,
    ) -> Result<Option<MorphReceiptTxFields>, BlockExecutionError> {
        if !tx.is_morph_tx() {
            return Ok(None);
        }

        let fee_token_id = tx
            .fee_token_id()
            .ok_or_else(|| BlockExecutionError::msg("MorphTx missing fee_token_id"))?;
        let fee_limit = tx
            .fee_limit()
            .ok_or_else(|| BlockExecutionError::msg("MorphTx missing fee_limit"))?;

        Ok(Some(MorphReceiptTxFields {
            version: tx.version().unwrap_or(0),
            fee_token_id,
            fee_rate: None,
            token_scale: None,
            fee_limit,
            reference: tx.reference(),
            memo: tx.memo().cloned(),
        }))
    }

    /// Completes `fields` with the token's exchange rate.
    ///
    /// Reuses the registry data the handler charged the fee with. Execution that did not charge
    /// a fee has none, so the rate comes straight from registry storage; only `price_ratio` and
    /// `scale` are read, and no temporary EVM is built to resolve a balance this receipt has no
    /// use for.
    fn fill_token_fee_fields(
        &mut self,
        mut fields: MorphReceiptTxFields,
        sender: Address,
        charged: Option<TokenFeeInfo>,
    ) -> Result<Option<MorphReceiptTxFields>, BlockExecutionError> {
        if fields.fee_token_id == 0 {
            return Ok(Some(fields));
        }

        let token_info = match charged {
            Some(info) => Some(info),
            None => {
                let state = self.evm.state_mut();
                TokenFeeInfo::load_storage_only_with(
                    |address, slot| state.storage_slot_untracked(&address, &slot),
                    fields.fee_token_id,
                    sender,
                )
                .map_err(map_database_error)?
            }
        };

        Ok(token_info.map(|info| {
            fields.fee_rate = Some(info.price_ratio);
            fields.token_scale = Some(info.scale);
            fields
        }))
    }

    fn emit_state(hook: &mut Option<Box<dyn FnMut(StateUpdate) + Send>>, update: StateUpdate) {
        if !update.is_empty()
            && let Some(hook) = hook
        {
            hook(update);
        }
    }
}

impl<'a> BlockExecutor for MorphBlockExecutor<'a> {
    type Transaction = MorphTxEnvelope;
    type Receipt = MorphReceipt;
    type Evm = MorphEvm<'a>;
    type TransactionResultWithState = MorphTxResult;
    type BlockAccessList = Bal;

    fn evm(&self) -> &Self::Evm {
        &self.evm
    }

    fn evm_mut(&mut self) -> &mut Self::Evm {
        &mut self.evm
    }

    fn set_state_hook(&mut self, hook: impl FnMut(StateUpdate) + Send + 'static) -> bool {
        self.state_update_hook = Some(Box::new(hook));
        true
    }

    fn convert_block_access_list(
        block_access_list: &BlockAccessList,
    ) -> Result<Self::BlockAccessList, BlockExecutionError> {
        Bal::try_from(block_access_list.as_slice()).map_err(BlockExecutionError::other)
    }

    fn set_block_access_list(&mut self, block_access_list: Arc<Self::BlockAccessList>) {
        self.evm.state_mut().set_bal(block_access_list);
    }

    fn set_block_access_index(&mut self, index: BlockAccessIndex) {
        self.evm.state_mut().set_bal_index(index);
    }

    /// Does nothing: no Morph fork has block access lists (EIP-7928), so recording one would be
    /// wasted work on whichever path asked for it.
    fn enable_block_access_list_builder(&mut self) {}

    fn take_block_access_list(&mut self) -> Option<BlockAccessList> {
        self.evm.state_mut().take_bal_builder().map(Into::into)
    }

    /// Applies pre-execution state changes before processing transactions.
    ///
    /// This method performs initialization required before executing any transactions:
    ///
    /// 1. **L1 Gas Oracle Cache**: Loads the L1 Gas Price Oracle contract into the
    ///    account cache to optimize L1 fee calculations for all transactions
    ///
    /// # Errors
    /// Returns error if:
    /// - L1 Gas Price Oracle account cannot be loaded
    fn apply_pre_execution_changes(&mut self) -> Result<(), BlockExecutionError> {
        // Pre-warm the L1 gas oracle contract in the underlying DB cache so that
        // subsequent per-tx L1BlockInfo reads in the handler are fast.
        let _ = self
            .evm
            .read_account_info(&L1_GAS_PRICE_ORACLE_ADDRESS)
            .map_err(map_database_error)?;

        Ok(())
    }

    fn into_state(self) -> reth_evm::BundleState {
        self.block_state.into_bundle()
    }

    /// Checks a gas limit as that of a regular transaction. This is exact for all of them and
    /// lenient for L1 messages above the execution gas cap, whose type is unknown here; executing
    /// one checks it again with its type.
    fn validate_transaction_gas_limit(
        &mut self,
        gas_limit: u64,
    ) -> Result<(), BlockExecutionError> {
        self.validate_block_gas_left(gas_limit, false)
    }

    fn execute_transaction_without_commit(
        &mut self,
        transaction: impl ExecutorTx<Self>,
    ) -> Result<Self::TransactionResultWithState, BlockExecutionError> {
        let (mut transaction, tx) = transaction.into_parts();
        self.validate_block_gas_left(tx.tx().gas_limit(), tx.tx().is_l1_msg())?;

        if simulate::needs_simulated_l1_encoding(self.evm.version(), transaction.rlp_bytes.as_ref())
        {
            transaction.inner_mut().rlp_bytes = Some(encode_simulated_tx_for_l1_fee(tx.tx()));
        }

        let input = TxReceiptInput {
            tx_type: tx.tx().tx_type(),
            is_l1_msg: tx.tx().is_l1_msg(),
            gas_limit: tx.tx().gas_limit(),
            sender: *tx.signer(),
            morph_tx_fields: Self::morph_tx_fields(tx.tx())?,
        };

        let result = morph_revm::MorphEvm::transact(&mut self.evm, &transaction)
            .map(|executed| executed.detach())
            .map_err(|err| map_transaction_error(err, *tx.tx().tx_hash()))?;

        Ok(MorphTxResult { result, input })
    }

    fn commit_transaction(
        &mut self,
        output: Self::TransactionResultWithState,
    ) -> Result<GasOutput, BlockExecutionError> {
        let MorphTxResult { result, input } = output;
        let TxResultWithState {
            result,
            pending_state,
            ..
        } = result;

        let gas = if self.evm.version().feature(EvmFeatures::EIP8037) {
            GasOutput::new_with_regular(
                result.tx_gas_used(),
                result.execution_gas_spent(),
                result.state_gas_spent(),
            )
        } else {
            GasOutput::new(result.tx_gas_used(), 0)
        };
        self.gas_used += gas.tx_gas_used();
        self.execution_gas_used += gas.regular_gas_used();
        self.state_gas_used += gas.state_gas_used();
        self.gas_pool
            .consume(input.gas_limit, input.is_l1_msg, &gas);

        let morph_tx_fields = match input.morph_tx_fields {
            Some(fields) => {
                self.fill_token_fee_fields(fields, input.sender, result.ext.token_fee_info)?
            }
            None => None,
        };

        // Build receipt.
        let ctx = MorphReceiptBuilderCtx {
            tx_type: input.tx_type,
            result,
            cumulative_gas_used: self.gas_used,
            morph_tx_fields,
        };
        self.receipts.push(self.receipt_builder.build_receipt(ctx));

        // Commit state changes.
        let mut update = self.state_update_hook.is_some().then(StateUpdate::default);
        for changes in pending_state.account_changes() {
            self.block_state
                .commit_account_changes(changes, update.as_mut());
        }
        if let Some(update) = update {
            Self::emit_state(&mut self.state_update_hook, update);
        }
        // Reattach the finalized transaction so evm2 retains its account capacity and recycles
        // storage maps for the next transaction instead of dropping the detached allocations.
        self.evm.state_mut().set_pending_state(pending_state);
        self.evm.state_mut().commit_transaction();

        Ok(gas)
    }

    fn receipts(&self) -> &[Self::Receipt] {
        &self.receipts
    }

    fn finish_with_block_access_list(
        self,
    ) -> Result<(BlockExecutionOutput<Self::Receipt>, Option<BlockAccessList>), BlockExecutionError>
    {
        Ok((
            BlockExecutionOutput::new(
                BlockExecutionResult {
                    receipts: self.receipts,
                    requests: Default::default(),
                    // The header reports the scarcer kind of gas (EIP-8037).
                    gas_used: self.execution_gas_used.max(self.state_gas_used),
                    blob_gas_used: 0,
                },
                self.block_state.into_bundle(),
            ),
            None,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MorphEvmConfig, evm::MorphEvmFactory};
    use alloy_consensus::{Sealed, Signed, TxLegacy, TxReceipt};
    use alloy_primitives::{Bytes, Signature, TxKind, U256};
    use evm2::{
        bytecode::Bytecode,
        evm::{AccountInfo, InMemoryDB},
    };
    use morph_chainspec::{MorphChainSpec, hardfork::MorphHardfork};
    use morph_primitives::TxL1Msg;
    use morph_revm::{MorphBlockEnv, MorphTxEnv, morph_evm_env};
    use reth_evm::BlockExecutorFactory;
    use reth_primitives_traits::Recovered;

    const SENDER: Address = Address::with_last_byte(0xaa);
    const TARGET: Address = Address::with_last_byte(0xbb);

    fn chain_spec() -> Arc<MorphChainSpec> {
        let genesis: alloy_genesis::Genesis = serde_json::from_value(serde_json::json!({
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
                "mergeNetsplitBlock": 0,
                "terminalTotalDifficulty": 0,
                "terminalTotalDifficultyPassed": true,
                "shanghaiTime": 0,
                "cancunTime": 0,
                "bernoulliBlock": 0,
                "curieBlock": 0,
                "morph203Time": 0,
                "viridianTime": 0,
                "morph": {}
            },
            "alloc": {}
        }))
        .unwrap();
        Arc::new(MorphChainSpec::from(genesis))
    }

    fn config() -> MorphEvmConfig {
        MorphEvmConfig::new(chain_spec(), MorphEvmFactory)
    }

    /// A signed transaction ready for the executor.
    fn executable(
        tx: MorphTxEnvelope,
    ) -> reth_evm::WithTxEnv<Recovered<MorphTxEnv>, Recovered<MorphTxEnvelope>> {
        reth_evm::WithTxEnv {
            tx_env: Recovered::new_unchecked(MorphTxEnv::from_envelope(&tx), SENDER),
            tx: Arc::new(Recovered::new_unchecked(tx, SENDER)),
        }
    }

    fn legacy_tx(tx_seq: u64, gas_limit: u64) -> MorphTxEnvelope {
        value_tx(tx_seq, gas_limit, TARGET, 0)
    }

    fn value_tx(tx_seq: u64, gas_limit: u64, to: Address, value: u64) -> MorphTxEnvelope {
        MorphTxEnvelope::Legacy(Signed::new_unhashed(
            TxLegacy {
                chain_id: Some(1337),
                nonce: tx_seq,
                gas_price: 1,
                gas_limit,
                to: TxKind::Call(to),
                value: U256::from(value),
                input: Bytes::new(),
            },
            Signature::test_signature(),
        ))
    }

    fn l1_msg_tx(queue_index: u64, gas_limit: u64) -> MorphTxEnvelope {
        MorphTxEnvelope::L1Msg(Sealed::new(TxL1Msg {
            queue_index,
            gas_limit,
            to: TARGET,
            value: U256::ZERO,
            input: Bytes::default(),
            sender: SENDER,
        }))
    }

    fn funded_db() -> InMemoryDB {
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &SENDER,
            AccountInfo::default().with_balance(U256::from(1_000_000_000u64)),
        );
        db
    }

    fn evm_with_gas_limit(db: InMemoryDB, gas_limit: u64) -> MorphEvm<'static> {
        evm_with_spec(MorphHardfork::default(), db, gas_limit)
    }

    fn evm_with_spec(spec: MorphHardfork, db: InMemoryDB, gas_limit: u64) -> MorphEvm<'static> {
        MorphEvm::new(
            db,
            morph_evm_env(
                spec,
                1337,
                gas_limit,
                MorphBlockEnv {
                    gas_limit: U256::from(gas_limit),
                    ..Default::default()
                },
            ),
        )
    }

    /// An L1 message reserves its whole gas limit in the block gas pool even though its receipt
    /// reports only the gas it used, so a later transaction cannot be packed into the rest.
    #[test]
    fn l1_message_reserves_its_gas_limit_in_the_block_gas_pool() {
        let mut executor = MorphBlockExecutor::new(
            evm_with_gas_limit(funded_db(), 100_000),
            DefaultMorphReceiptBuilder,
            None,
        );

        let gas = executor
            .execute_transaction(executable(l1_msg_tx(0, 90_000)))
            .unwrap();
        assert_eq!(gas.tx_gas_used(), 21_000);

        let error = executor
            .execute_transaction(executable(legacy_tx(0, 21_000)))
            .unwrap_err();
        assert!(
            matches!(
                error,
                BlockExecutionError::Validation(
                    BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                        transaction_gas_limit: 21_000,
                        block_available_gas: 10_000,
                    }
                )
            ),
            "{error:?}"
        );
    }

    #[test]
    fn regular_transactions_return_unused_gas_to_the_block_gas_pool() {
        let mut executor = MorphBlockExecutor::new(
            evm_with_gas_limit(funded_db(), 100_000),
            DefaultMorphReceiptBuilder,
            None,
        );

        executor
            .execute_transaction(executable(legacy_tx(0, 90_000)))
            .unwrap();
        executor
            .execute_transaction(executable(legacy_tx(1, 21_000)))
            .unwrap();

        assert_eq!(executor.receipts().len(), 2);
        let output = executor.finish().unwrap();
        assert_eq!(output.result.gas_used, 42_000);
    }

    /// An executor on Monteverde whose [`TARGET`] exists and runs `code`.
    fn monteverde_executor(gas_limit: u64, code: &'static [u8]) -> MorphBlockExecutor<'static> {
        executor_with_code(MorphHardfork::Monteverde, gas_limit, code)
    }

    fn executor_with_code(
        spec: MorphHardfork,
        gas_limit: u64,
        code: &'static [u8],
    ) -> MorphBlockExecutor<'static> {
        let mut db = funded_db();
        db.insert_account_info(
            &TARGET,
            AccountInfo::default()
                .with_nonce(1)
                .with_code(Bytecode::new_legacy(Bytes::from_static(code))),
        );
        db.insert_account_storage(&TARGET, &U256::from(9), &U256::from(1));
        let evm = evm_with_spec(spec, db, gas_limit);
        MorphBlockExecutor::new(evm, DefaultMorphReceiptBuilder, None)
    }

    fn available_gas(error: BlockExecutionError) -> u64 {
        match error {
            BlockExecutionError::Validation(
                BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                    block_available_gas,
                    ..
                },
            ) => block_available_gas,
            other => panic!("{other:?}"),
        }
    }

    /// Three transfers, of which the first creates an account. The receipts add up to 246,600 gas,
    /// but the block used 63,000 execution gas and 183,600 state gas.
    #[test]
    fn monteverde_header_reports_the_scarcer_gas() {
        let mut executor = monteverde_executor(1_000_000, &[]);
        let new_account = Address::with_last_byte(0xcc);
        let mut outputs = Vec::new();
        for (nonce, to) in [new_account, TARGET, TARGET].into_iter().enumerate() {
            let tx = value_tx(nonce as u64, 300_000, to, 1);
            outputs.push(executor.execute_transaction(executable(tx)).unwrap());
        }
        assert_eq!(
            outputs,
            [
                GasOutput::new_with_regular(204_600, 21_000, 183_600),
                GasOutput::new(21_000, 0),
                GasOutput::new(21_000, 0),
            ]
        );
        let cumulative: Vec<_> = executor
            .receipts()
            .iter()
            .map(|receipt| receipt.cumulative_gas_used())
            .collect();
        assert_eq!(cumulative, [204_600, 225_600, 246_600]);
        assert_eq!(executor.finish().unwrap().result.gas_used, 183_600);
    }

    /// EIP-7778: a refund for clearing a slot no longer lowers the gas of the block. Until then
    /// the header is the sum of what the receipts report, refunds included.
    #[test]
    fn monteverde_header_ignores_refunds() {
        for (spec, paid, in_header) in [
            (MorphHardfork::Celadon, 21_205, 21_205),
            (MorphHardfork::Monteverde, 21_684, 27_105),
        ] {
            // PUSH0; PUSH1 9; SSTORE
            let mut executor = executor_with_code(spec, 1_000_000, &[0x5f, 0x60, 0x09, 0x55]);
            let gas = executor
                .execute_transaction(executable(legacy_tx(0, 300_000)))
                .unwrap();
            assert_eq!(gas, GasOutput::new_with_regular(paid, in_header, 0));
            assert_eq!(executor.receipts()[0].cumulative_gas_used(), paid);
            assert_eq!(executor.finish().unwrap().result.gas_used, in_header);
        }
    }

    /// State gas that fills most of the block leaves room for execution, but only for
    /// transactions whose gas limit could not turn into more state gas than there is room for.
    #[test]
    fn monteverde_block_can_run_out_of_state_gas() {
        let mut executor = monteverde_executor(204_600, &[]);
        let new_account = value_tx(0, 204_600, Address::with_last_byte(0xcc), 1);
        executor
            .execute_transaction(executable(new_account))
            .unwrap();
        let error = executor
            .execute_transaction(executable(value_tx(1, 21_001, TARGET, 1)))
            .unwrap_err();
        assert_eq!(available_gas(error), 21_000);
        // 21,000 execution gas are used, and this uses as much again.
        executor
            .execute_transaction(executable(value_tx(1, 21_000, TARGET, 1)))
            .unwrap();
        assert_eq!(executor.finish().unwrap().result.gas_used, 183_600);
    }

    #[test]
    fn monteverde_block_can_run_out_of_execution_gas() {
        // JUMPDEST; PUSH0; JUMP
        let mut executor = monteverde_executor(30_000_000, &[0x5b, 0x5f, 0x56]);
        // Two transactions that would use all their gas, one after the other.
        executor
            .execute_transaction(executable(legacy_tx(0, 30_000_000)))
            .unwrap();
        let left = 30_000_000 - 16_777_216;
        let error = executor
            .execute_transaction(executable(legacy_tx(1, left + 1)))
            .unwrap_err();
        assert_eq!(available_gas(error), left);
        executor
            .execute_transaction(executable(legacy_tx(1, left)))
            .unwrap();
        assert_eq!(executor.finish().unwrap().result.gas_used, 30_000_000);
    }

    /// L1 messages may use more execution gas than the cap, so their whole gas limit has to fit
    /// that dimension too. Their unused gas is lost to the block but not reported by the header.
    #[test]
    fn monteverde_l1_message_reserves_both_dimensions() {
        let mut executor = monteverde_executor(30_000_000, &[]);
        let gas = executor
            .execute_transaction(executable(l1_msg_tx(0, 12_000_000)))
            .unwrap();
        assert_eq!(gas, GasOutput::new(15_000, 0));

        let error = executor
            .execute_transaction(executable(l1_msg_tx(1, 18_000_001)))
            .unwrap_err();
        assert_eq!(available_gas(error), 18_000_000);
        executor
            .execute_transaction(executable(l1_msg_tx(1, 17_990_000)))
            .unwrap();
        let error = executor
            .execute_transaction(executable(legacy_tx(2, 15_000)))
            .unwrap_err();
        assert_eq!(available_gas(error), 10_000);
        assert_eq!(executor.finish().unwrap().result.gas_used, 30_000);
    }

    /// The engine checks gas limits without knowing the transaction type. That must not reject
    /// what execution accepts, nor let execution accept more.
    #[test]
    fn monteverde_untyped_gas_limit_check_is_the_one_of_regular_transactions() {
        let mut executor = monteverde_executor(30_000_000, &[0x5b, 0x5f, 0x56]);
        executor
            .execute_transaction(executable(legacy_tx(0, 13_000_000)))
            .unwrap();
        // 17,000,000 execution gas are left: enough for the cap, not for all of an L1 message.
        assert!(executor.validate_transaction_gas_limit(20_000_000).is_ok());
        let error = executor
            .execute_transaction(executable(l1_msg_tx(0, 20_000_000)))
            .unwrap_err();
        assert_eq!(available_gas(error), 17_000_000);
        assert!(executor.validate_transaction_gas_limit(30_000_001).is_err());
    }

    /// Monteverde takes over Amsterdam's EVM rules without its block access lists.
    #[test]
    fn block_access_lists_are_never_recorded() {
        for spec in [MorphHardfork::Celadon, MorphHardfork::Monteverde] {
            let evm = evm_with_spec(spec, funded_db(), 1_000_000);
            let mut executor = MorphBlockExecutor::new(evm, DefaultMorphReceiptBuilder, None);
            executor.enable_block_access_list_builder();
            executor
                .execute_transaction(executable(legacy_tx(0, 100_000)))
                .unwrap();
            assert!(executor.evm().state().bal_builder().is_none());
            assert_eq!(executor.take_block_access_list(), None);
            let (_, block_access_list) = executor.finish_with_block_access_list().unwrap();
            assert_eq!(block_access_list, None);
        }
    }

    #[test]
    fn invalid_transactions_are_block_validation_errors() {
        let mut executor = MorphBlockExecutor::new(
            evm_with_gas_limit(funded_db(), 100_000),
            DefaultMorphReceiptBuilder,
            None,
        );

        let error = executor
            .execute_transaction(executable(legacy_tx(7, 21_000)))
            .unwrap_err();

        let BlockExecutionError::Validation(BlockValidationError::InvalidTx { error, .. }) = error
        else {
            panic!("expected an invalid transaction, got {error:?}");
        };
        assert!(!error.is_nonce_too_low(), "nonce 7 is too high");
    }

    #[test]
    fn database_failures_are_not_transaction_verdicts() {
        let hash = B256::repeat_byte(1);
        let fatal = evm2::DatabaseError::new(std::io::Error::other("read failed"), true);
        assert!(matches!(
            map_transaction_error(HandlerError::Database(fatal), hash),
            BlockExecutionError::Internal(InternalBlockExecutionError::EVM { .. })
        ));

        let invalid_input = evm2::DatabaseError::new(std::io::Error::other("bad input"), false);
        assert!(matches!(
            map_transaction_error(HandlerError::Database(invalid_input), hash),
            BlockExecutionError::Validation(BlockValidationError::EVM { .. })
        ));
    }

    #[test]
    fn morph_rejections_can_be_read_back() {
        let error = map_transaction_error(
            MorphInvalidTransaction::TokenNotActive(3).into(),
            B256::repeat_byte(1),
        );
        assert_eq!(
            morph_invalid_tx_error(&error),
            Some(&MorphInvalidTransaction::TokenNotActive(3))
        );

        let direct_error =
            evm2::block::map_handler_error(MorphInvalidTransaction::TokenNotActive(3).into());
        assert_eq!(
            morph_invalid_tx_error(&direct_error),
            Some(&MorphInvalidTransaction::TokenNotActive(3))
        );
    }

    #[test]
    fn factory_creates_an_executor_for_a_block() {
        let config = config();
        let evm = config.evm_with_env(
            funded_db(),
            morph_evm_env(
                MorphHardfork::default(),
                1337,
                30_000_000,
                MorphBlockEnv::default(),
            ),
        );
        let ctx = reth_evm_ethereum::EthBlockExecutionCtx {
            tx_count_hint: Some(3),
            parent_hash: B256::ZERO,
            parent_beacon_block_root: None,
            ommers: &[],
            withdrawals: None,
            extra_data: Bytes::new(),
            slot_number: None,
        };
        let executor = config.create_executor(evm, ctx);
        assert!(executor.receipts().is_empty());
    }

    #[test]
    fn invalid_tx_error_classifies_gas_limit_bounds() {
        for err in [
            HandlerError::IntrinsicGasTooLow {
                required: 21_000,
                got: 20_000,
            },
            HandlerError::GasLimitBelowFloor {
                required: 25_000,
                got: 21_000,
            },
        ] {
            let wrapped = MorphInvalidTxError(err);
            assert!(wrapped.is_gas_limit_too_low(), "{wrapped:?}");
            assert!(!wrapped.is_gas_limit_too_high(), "{wrapped:?}");
        }

        for err in [
            HandlerError::GasLimitMoreThanBlock {
                gas_limit: 31_000_000,
                block_gas_limit: U256::from(30_000_000),
            },
            HandlerError::TxGasLimitGreaterThanCap {
                gas_limit: 31_000_000,
                cap: 30_000_000,
            },
            HandlerError::IntrinsicGasGreaterThanCap {
                required: 31_000_000,
                cap: 30_000_000,
            },
        ] {
            let wrapped = MorphInvalidTxError(err);
            assert!(wrapped.is_gas_limit_too_high(), "{wrapped:?}");
            assert!(!wrapped.is_gas_limit_too_low(), "{wrapped:?}");
        }
    }

    #[test]
    fn inspect_transaction_without_commit_returns_inspector_and_hides_fee_frames() {
        use evm2::{
            Inspector,
            interpreter::{Interpreter, Message, MessageResult},
        };
        use morph_primitives::TxMorph;
        use morph_revm::{L2_TOKEN_REGISTRY_ADDRESS, compute_mapping_slot};

        #[derive(Debug, Default)]
        struct CallCounter(usize);

        impl Inspector<MorphEvmTypes> for CallCounter {
            fn call(
                &mut self,
                _interp: &mut Interpreter<'_, '_, MorphEvmTypes>,
                _message: &mut Message<MorphEvmTypes>,
            ) -> Option<MessageResult<MorphEvmTypes>> {
                self.0 += 1;
                None
            }
        }

        // Call-mode ERC20: `balanceOf` and `transfer` run real EVM frames during fee deduction
        // and reimbursement, which `FeeFrameFilter` must hide from `inspect_transaction_without_commit`.
        let token = Address::with_last_byte(0xcc);
        let erc20_code = Bytes::from_static(&[
            0x36, 0x60, 0x44, 0x14, 0x60, 0x13, 0x57, 0x60, 0x04, 0x35, 0x54, 0x60, 0x00, 0x52,
            0x60, 0x20, 0x60, 0x00, 0xf3, 0x5b, 0x60, 0x24, 0x35, 0x80, 0x33, 0x54, 0x03, 0x33,
            0x55, 0x60, 0x04, 0x35, 0x80, 0x54, 0x82, 0x01, 0x90, 0x55, 0x50, 0x60, 0x01, 0x60,
            0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3,
        ]);

        let mut db = InMemoryDB::default();
        db.insert_account_info(&SENDER, AccountInfo::default());
        db.insert_account_info(
            &token,
            AccountInfo::default().with_code(Bytecode::new_legacy(erc20_code)),
        );
        db.insert_account_storage(
            &token,
            &U256::from_be_bytes(SENDER.into_word().0),
            &U256::from(1_000_000u64),
        );

        // The registry is a predeploy, so it always exists in state.
        db.insert_account_info(
            &L2_TOKEN_REGISTRY_ADDRESS,
            AccountInfo::default().with_nonce(1),
        );
        let token_id = 1u16;
        let mut token_id_bytes = [0u8; 32];
        token_id_bytes[30..32].copy_from_slice(&token_id.to_be_bytes());
        let base = compute_mapping_slot(U256::from(151), &token_id_bytes);
        db.insert_account_storage(
            &L2_TOKEN_REGISTRY_ADDRESS,
            &base,
            &U256::from_be_bytes(token.into_word().0),
        );
        let mut status = [0u8; 32];
        status[30] = 18;
        status[31] = 1;
        db.insert_account_storage(
            &L2_TOKEN_REGISTRY_ADDRESS,
            &(base + U256::from(2)),
            &U256::from_be_bytes(status),
        );
        db.insert_account_storage(
            &L2_TOKEN_REGISTRY_ADDRESS,
            &(base + U256::from(3)),
            &U256::from(1),
        );
        db.insert_account_storage(
            &L2_TOKEN_REGISTRY_ADDRESS,
            &compute_mapping_slot(U256::from(153), &token_id_bytes),
            &U256::from(1),
        );

        let evm = MorphEvm::new(
            db,
            morph_evm_env(
                MorphHardfork::default(),
                1337,
                30_000_000,
                MorphBlockEnv {
                    basefee: U256::from(1),
                    gas_limit: U256::from(30_000_000),
                    beneficiary: Address::with_last_byte(0xbe),
                    ..Default::default()
                },
            ),
        );
        let mut executor = MorphBlockExecutor::new(evm, DefaultMorphReceiptBuilder, None);

        let morph_tx = MorphTxEnvelope::Morph(Signed::new_unhashed(
            TxMorph {
                chain_id: 1337,
                nonce: 0,
                gas_limit: 50_000,
                max_fee_per_gas: 2,
                max_priority_fee_per_gas: 1,
                to: TxKind::Call(TARGET),
                value: U256::ZERO,
                access_list: Default::default(),
                version: 1,
                fee_token_id: token_id,
                fee_limit: U256::from(1_000_000u64),
                reference: None,
                memo: None,
                input: Bytes::new(),
                authorization_list: Vec::new(),
            },
            Signature::test_signature(),
        ));

        let (inspector, output) = executor
            .inspect_transaction_without_commit(executable(morph_tx), CallCounter::default())
            .unwrap();
        assert!(output.result().result.status);
        // Only the user's top-level call to `TARGET` is observed; the fee-token `balanceOf` and
        // `transfer` frames stay hidden.
        assert_eq!(inspector.0, 1);
        assert!(reth_evm::Evm::take_inspector(executor.evm_mut()).is_none());
    }
}
