//! Transaction validator for Morph L2.
//!
//! This module provides Morph-specific transaction validation that extends the standard
//! Ethereum transaction validation with L2 checks:
//! - Rejection of EIP-4844 blob transactions
//! - EIP-3860 max initcode size enforcement
//! - Rejection of L1 message transactions from the pool
//! - Rejection of EIP-7702 transactions before Viridian and MorphTx before Emerald
//! - L1 data fee validation
//! - MorphTx (0x7F) ERC20 token balance validation

use crate::{
    MorphTxError, MorphTxValidationError,
    morph_tx_validation::{
        validate_morph_tx_fork_gate, validate_morph_tx_format, validate_morph_tx_with,
    },
    state_cache::{StateCache, StateCacheDb, TokenFeeValidator},
};
use alloy_consensus::{BlockHeader, Sealable, Transaction};
use alloy_eips::{Encodable2718, Typed2718};
use alloy_primitives::{B256, KECCAK256_EMPTY, U256};
use morph_chainspec::hardfork::MorphHardforks;
use morph_primitives::{MorphHeader, MorphTxEnvelope};
use morph_revm::{L1BlockInfo, MorphEvmEnv};
use parking_lot::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use reth_chainspec::ChainSpecProvider;
use reth_evm::{ConfigureEvm, EvmEnv as _, EvmEnvFor, database::StateProviderDatabase};
use reth_primitives_traits::{
    BlockTy, GotExpected, HeaderTy, SealedBlock, SealedHeader,
    transaction::error::InvalidTransactionError,
};
use reth_storage_api::{
    BlockReaderIdExt, StateProvider as _, StateProviderBox, StateProviderFactory,
};
use reth_transaction_pool::{
    EthPoolTransaction, EthTransactionValidator, PoolTransaction, TransactionOrigin,
    TransactionValidationOutcome, TransactionValidator, error::InvalidPoolTransactionError,
};
use std::sync::{Arc, atomic::Ordering};

type ValidationStateResult<H> =
    Result<MorphValidationState<H>, Box<dyn std::error::Error + Send + Sync>>;

/// A complete set of fee-validation inputs and tip-scoped state cache for one block.
#[derive(Debug)]
pub(crate) struct MorphValidationHead<H> {
    // Keep the actual header so even a batch on an orphaned block can use its rules.
    header: SealedHeader<H>,
    pub(crate) l1_block_info: L1BlockInfo,
    pub(crate) evm_env: MorphEvmEnv,
    pub(crate) state_cache: Arc<StateCache>,
}

/// Tracks L1 fee parameters, the matching block environment, and the tip-scoped state cache.
///
/// A complete head is published atomically. Readers retain an immutable snapshot while
/// later canonical updates prepare and publish a replacement.
#[derive(Debug, Default)]
pub struct MorphL1BlockInfo<H = MorphHeader> {
    head: RwLock<Option<Arc<MorphValidationHead<H>>>>,
}

impl MorphL1BlockInfo {
    /// Creates an uninitialized tracker; the validator publishes each canonical head into it.
    pub fn new() -> Self {
        Self::default()
    }
}

impl<H: BlockHeader + Sealable + Clone> MorphL1BlockInfo<H> {
    /// Returns the current L1 block info, or its default before initialization.
    pub fn l1_block_info(&self) -> L1BlockInfo {
        self.head
            .read()
            .as_ref()
            .map(|head| head.l1_block_info)
            .unwrap_or_default()
    }

    /// Publishes fee parameters and the environment for the supplied header together.
    ///
    /// `info` must be read from this header's post-state and `evm_env` must be built
    /// for the same header. Partial updates are not supported.
    pub fn update(&self, info: L1BlockInfo, header: &H, evm_env: MorphEvmEnv) {
        *self.head.write() = Some(Arc::new(MorphValidationHead {
            header: SealedHeader::seal_slow(header.clone()),
            l1_block_info: info,
            evm_env,
            state_cache: Arc::new(StateCache::default()),
        }));
    }

    /// Returns the current block timestamp, or zero before initialization.
    pub fn timestamp(&self) -> u64 {
        self.head
            .read()
            .as_ref()
            .map(|head| head.header.timestamp())
            .unwrap_or_default()
    }

    /// Returns the current block number, or zero before initialization.
    pub fn number(&self) -> u64 {
        self.head
            .read()
            .as_ref()
            .map(|head| head.header.number())
            .unwrap_or_default()
    }

    /// Returns the current block base fee per gas.
    pub fn base_fee_per_gas(&self) -> Option<u64> {
        self.head
            .read()
            .as_ref()
            .and_then(|head| head.header.base_fee_per_gas())
    }
}

/// State and fee-validation inputs pinned to one block for a transaction batch.
///
/// Created lazily by [`MorphTransactionValidator::validate_one_with_state`]; pass the same
/// `&mut Option<MorphValidationState>` across calls in a batch to reuse the state provider,
/// validation rules, L1 fee parameters, and tip-scoped [`StateCache`].
pub struct MorphValidationState<H = MorphHeader> {
    pub(crate) head: Arc<MorphValidationHead<H>>,
    pub(crate) provider: StateProviderBox,
}

/// Opens the state, L1 fee parameters, EVM environment, and a fresh tip-scoped [`StateCache`]
/// for `header`.
pub(crate) fn validation_state_for_header<Client, Evm>(
    client: &Client,
    evm_config: &Evm,
    header: &HeaderTy<Evm::Primitives>,
) -> ValidationStateResult<HeaderTy<Evm::Primitives>>
where
    Client: StateProviderFactory,
    Evm: ConfigureEvm,
    EvmEnvFor<Evm>: Into<MorphEvmEnv>,
{
    let hash = header.hash_slow();
    let provider = client.state_by_block_hash(hash)?;
    let evm_env: MorphEvmEnv = evm_config.evm_env(header)?.into();
    let state_cache = Arc::new(StateCache::default());
    let hardfork = evm_env.spec;
    let l1_block_info = {
        let evm_state_provider = (&provider).into_evm_state_provider();
        let mut db = StateCacheDb::new(
            &state_cache,
            StateProviderDatabase::new(&evm_state_provider),
        );
        L1BlockInfo::try_fetch(&mut db, hardfork)?
    };

    Ok(MorphValidationState {
        head: Arc::new(MorphValidationHead {
            header: SealedHeader::new(header.clone(), hash),
            l1_block_info,
            evm_env,
            state_cache,
        }),
        provider,
    })
}

/// Validator for Morph L2 transactions.
///
/// This validator extends [`EthTransactionValidator`] with Morph-specific checks:
/// - Rejects EIP-4844 blob transactions (not supported on L2)
/// - Rejects L1 message transactions (only included by sequencer)
/// - Rejects EIP-7702 transactions before Viridian and MorphTx before Emerald
/// - Enforces EIP-3860 max initcode size regardless of Shanghai activation
/// - Validates L1 data fee affordability
/// - Validates MorphTx (0x7F) ERC20 token balance and fee_limit
///
/// # Balance Check Configuration
///
/// When using MorphTx, the inner `EthTransactionValidator` should have balance
/// checking disabled via `disable_balance_check()`, since MorphTx users may have
/// zero ETH balance but sufficient ERC20 tokens for gas payment.
#[derive(Debug)]
pub struct MorphTransactionValidator<Client, Tx, Evm: ConfigureEvm = morph_evm::MorphEvmConfig> {
    /// The type that performs the actual validation.
    inner: EthTransactionValidator<Client, Tx, Evm>,
    /// Header whose rules are loaded in `inner`. Readers pin them through both reth checks.
    inner_head: RwLock<Option<B256>>,
    /// Published canonical head, independent of the batch currently using `inner`.
    block_info: Arc<MorphL1BlockInfo<HeaderTy<Evm::Primitives>>>,
}

impl<Client, Tx, Evm: ConfigureEvm> MorphTransactionValidator<Client, Tx, Evm> {
    /// Returns the configured chain spec.
    pub fn chain_spec(&self) -> Arc<Client::ChainSpec>
    where
        Client: ChainSpecProvider,
    {
        self.inner.chain_spec()
    }

    /// Returns the configured client.
    pub const fn client(&self) -> &Client {
        self.inner.client()
    }

    /// Returns a reference to the block info tracker.
    pub fn block_info(&self) -> &Arc<MorphL1BlockInfo<HeaderTy<Evm::Primitives>>> {
        &self.block_info
    }
}

fn insufficient_funds_outcome<Tx: PoolTransaction>(
    transaction: Tx,
    balance: U256,
    cost: U256,
) -> TransactionValidationOutcome<Tx> {
    TransactionValidationOutcome::Invalid(
        transaction,
        InvalidTransactionError::InsufficientFunds(
            GotExpected {
                got: balance,
                expected: cost,
            }
            .into(),
        )
        .into(),
    )
}

impl<Client, Tx, Evm> MorphTransactionValidator<Client, Tx, Evm>
where
    Client: ChainSpecProvider<ChainSpec: MorphHardforks>
        + StateProviderFactory
        + BlockReaderIdExt<Header = HeaderTy<Evm::Primitives>>,
    Tx: EthPoolTransaction<Consensus = MorphTxEnvelope>,
    Evm: ConfigureEvm,
    // Pins the cached environment to Morph's, so call-mode `balanceOf` runs in
    // exactly what the execution layer would use.
    EvmEnvFor<Evm>: Into<MorphEvmEnv>,
{
    /// Create a new [`MorphTransactionValidator`].
    pub fn new(inner: EthTransactionValidator<Client, Tx, Evm>) -> Self {
        let this = Self::with_block_info(inner, MorphL1BlockInfo::default());
        if let Ok(Some(header)) = this.inner.client().latest_header() {
            this.update_l1_block_info(header.header());
        }

        this
    }

    /// Create a new [`MorphTransactionValidator`] with the given [`MorphL1BlockInfo`].
    pub fn with_block_info(
        inner: EthTransactionValidator<Client, Tx, Evm>,
        block_info: MorphL1BlockInfo<HeaderTy<Evm::Primitives>>,
    ) -> Self {
        Self {
            inner,
            inner_head: RwLock::new(None),
            block_info: Arc::new(block_info),
        }
    }

    /// Pins reth's mutable validation rules to the requested header. Batches can
    /// overlap a head change, so the last batch to use reth may be on either fork.
    ///
    /// Only this method changes the inner validator. Publishing a new canonical
    /// head never waits for an in-flight state read or changes its rules.
    fn pin_inner_rules(
        &self,
        header: &SealedHeader<HeaderTy<Evm::Primitives>>,
    ) -> RwLockReadGuard<'_, Option<B256>> {
        let hash = Some(header.hash());
        let current = self.inner_head.read();
        if *current == hash {
            return current;
        }
        drop(current);

        let mut current = self.inner_head.write();
        if *current != hash {
            // Reth only sets newly active flags. Clear them on a rewind so its
            // header callback can also restore pre-fork sender bytecode checks.
            let forks = self.inner.fork_tracker();
            if header.timestamp() < forks.tip_timestamp() {
                for flag in [
                    &forks.shanghai,
                    &forks.cancun,
                    &forks.prague,
                    &forks.osaka,
                    &forks.amsterdam,
                ] {
                    flag.store(false, Ordering::Relaxed);
                }
            }

            // Reth only inspects the header, so no block body needs to be fetched.
            let block = SealedBlock::<BlockTy<Evm::Primitives>>::from_sealed_parts(
                header.clone(),
                Default::default(),
            );
            self.inner.on_new_head_block(&block);
            *current = hash;
        }
        RwLockWriteGuard::downgrade(current)
    }

    /// Update the L1 block info for the given header.
    pub fn update_l1_block_info(&self, header: &HeaderTy<Evm::Primitives>) {
        match validation_state_for_header(self.client(), self.inner.evm_config(), header) {
            Ok(state) => *self.block_info.head.write() = Some(state.head),
            Err(err) => {
                // Clear any stale/orphaned head so `current_validation_state` falls back
                // to `latest_header()` instead of staying pinned to an unreadable block.
                *self.block_info.head.write() = None;
                tracing::warn!(target: "morph::txpool", %err, "Failed to refresh fee-validation head");
            }
        }
    }

    /// Opens the state of the head last published through `on_new_head_block`.
    ///
    /// If no head has been published yet, if the canonical tip has moved ahead
    /// (for example after a `depth > max_update_depth` catch-up where upstream
    /// maintenance skips `on_new_head_block`), or if the cached head's state is
    /// no longer available (pruned or orphaned), falls back to the provider's
    /// latest canonical header and refreshes the cached head without downgrading
    /// a newer concurrent `on_new_head_block`.
    fn current_validation_state(&self) -> ValidationStateResult<HeaderTy<Evm::Primitives>> {
        let cached_head = self.block_info.head.read().clone();
        let canonical_tip = self.client().chain_info().ok();

        if let Some(ref head) = cached_head {
            let matches_tip = canonical_tip
                .as_ref()
                .is_none_or(|tip| tip.best_hash.is_zero() || tip.best_hash == head.header.hash());
            if matches_tip {
                match self.client().state_by_block_hash(head.header.hash()) {
                    Ok(provider) => {
                        return Ok(MorphValidationState {
                            head: Arc::clone(head),
                            provider,
                        });
                    }
                    Err(err) => {
                        tracing::debug!(
                            target: "morph::txpool",
                            cached_hash = %head.header.hash(),
                            cached_number = head.header.number(),
                            %err,
                            "Cached validation head state unavailable; refreshing from latest header"
                        );
                    }
                }
            }
        }

        let latest = self
            .client()
            .latest_header()?
            .ok_or_else(|| std::io::Error::other("latest validation header is unavailable"))?;
        let state =
            validation_state_for_header(self.client(), self.inner.evm_config(), latest.header())?;

        // Publish the refreshed head only when no newer `on_new_head_block` raced ahead.
        let mut guard = self.block_info.head.write();
        let can_replace = match (guard.as_ref(), cached_head.as_ref()) {
            (None, _) => true,
            (Some(current), Some(seen)) if current.header.hash() == seen.header.hash() => true,
            (Some(current), _) if current.header.number() < state.head.header.number() => true,
            _ => false,
        };
        if can_replace {
            *guard = Some(Arc::clone(&state.head));
        }

        Ok(state)
    }

    /// Validates a single transaction.
    ///
    /// See also [`TransactionValidator::validate_transaction`]
    ///
    /// This behaves the same as [`EthTransactionValidator::validate_one`], but in addition:
    /// - Rejects EIP-4844 blob transactions
    /// - Rejects L1 message transactions
    /// - Rejects EIP-7702 transactions before Viridian and MorphTx before Emerald
    /// - Enforces the EIP-3860 initcode size limit regardless of Shanghai activation
    /// - Validates MorphTx (0x7F) ERC20 token balance and fee_limit
    /// - Ensures that the account has enough balance to cover the L1 gas cost
    pub fn validate_one(
        &self,
        origin: TransactionOrigin,
        transaction: Tx,
    ) -> TransactionValidationOutcome<Tx> {
        self.validate_one_with_state(origin, transaction, &mut None)
    }

    /// Validates a single transaction, reusing a state and head snapshot.
    ///
    /// When `state` is `None`, validation opens the state of the head last published by
    /// `on_new_head_block` (refreshing automatically if the canonical head has moved).
    /// Subsequent transactions reuse that header's rules, provider and [`StateCache`].
    /// Reset `state` to `None` to pick up a newer head.
    pub fn validate_one_with_state(
        &self,
        origin: TransactionOrigin,
        transaction: Tx,
        state: &mut Option<MorphValidationState<HeaderTy<Evm::Primitives>>>,
    ) -> TransactionValidationOutcome<Tx> {
        if let Some(err) = reject_unsupported_tx_type(&transaction) {
            return TransactionValidationOutcome::Invalid(transaction, err);
        }
        if state.is_none() {
            match self.current_validation_state() {
                Ok(snapshot) => *state = Some(snapshot),
                Err(err) => return TransactionValidationOutcome::Error(*transaction.hash(), err),
            }
        }
        let snapshot = state.as_ref().expect("validation state initialized above");
        self.validate_one_with_snapshot(origin, transaction, snapshot, None)
    }

    fn validate_one_with_snapshot(
        &self,
        origin: TransactionOrigin,
        transaction: Tx,
        state: &MorphValidationState<HeaderTy<Evm::Primitives>>,
        mut token_validator: Option<&mut TokenFeeValidator<'_>>,
    ) -> TransactionValidationOutcome<Tx> {
        if let Some(err) = reject_unsupported_tx_type(&transaction) {
            return TransactionValidationOutcome::Invalid(transaction, err);
        }
        let head = &state.head;

        // Reject EIP-7702 transactions before Viridian hardfork (PRAGUE).
        // Use `ForkNotActive` (`is_bad_transaction() == false`) so a peer one block ahead
        // across the fork boundary is not penalized.
        if transaction.is_eip7702()
            && !self
                .chain_spec()
                .is_viridian_active_at_timestamp(head.header.timestamp())
        {
            return TransactionValidationOutcome::Invalid(
                transaction,
                MorphTxError::ForkNotActive {
                    reason: "EIP-7702 transactions are not yet active (viridian fork not reached)"
                        .to_string(),
                }
                .into(),
            );
        }

        // Check if this is a MorphTx (0x7F) - need special handling for ERC20 gas payment
        let is_morph_tx = is_morph_tx(&transaction);

        // Reject MorphTx (0x7F) before Emerald hardfork.
        // go-ethereum's MakeSigner only registers MorphTxType from forks.Emerald onwards.
        if is_morph_tx
            && !self
                .chain_spec()
                .is_emerald_active_at_timestamp(head.header.timestamp())
        {
            return TransactionValidationOutcome::Invalid(
                transaction,
                MorphTxError::ForkNotActive {
                    reason: "MorphTx type is not yet active (emerald fork not reached)".to_string(),
                }
                .into(),
            );
        }

        let hardfork = head.evm_env.spec;

        // Run MorphTx hardfork version gates (Jade V1 / Celadon V2) before upstream
        // stateless validation so peers one block ahead across a fork boundary always
        // get non-penalizing `ForkNotActive`.
        if is_morph_tx {
            let fork_gate_res = match transaction.consensus_ref().into_inner() {
                MorphTxEnvelope::Morph(signed) => {
                    validate_morph_tx_fork_gate(signed.tx(), hardfork)
                }
                _ => Err(MorphTxError::InvalidTokenId),
            };
            if let Err(err) = fork_gate_res {
                return TransactionValidationOutcome::Invalid(transaction, err.into());
            }
        }

        // EIP-3860: enforce max initcode size on contract-creation transactions. The limit is
        // the one execution applies: 48 KiB, and 128 KiB from Monteverde on (EIP-7954).
        //
        // Morph has been post-Shanghai since genesis (morph-geth's
        // `shanghaiBlock = 0` / `IsShanghai(num)`), so this check must always
        // fire. We can't reuse reth's `EthTransactionValidator` Shanghai gating
        // because morph-mainnet/hoodi genesis uses the non-standard
        // `shanghaiBlock` field (inherited from scroll-tech), which alloy's
        // `Genesis` parser ignores in favour of `shanghaiTime`. Force-activating
        // Shanghai/Cancun in the chainspec would also flip
        // `is_shanghai_active_at_timestamp` for `EthStorage::read_block_bodies`,
        // making body.withdrawals leak into RPC responses and diverging from
        // morph-geth, which has no withdrawals slot. Enforcing the bound here
        // keeps the chainspec untouched and the RPC output bit-identical to
        // morph-geth.
        //
        // Placed after the L1-message / EIP-7702 / MorphTx type gates so a
        // transaction rejected purely on its type still surfaces that type error
        // (matching morph-geth), and before the inner validator so we skip its
        // state lookups for oversized payloads.
        let max_initcode_size = head
            .evm_env
            .transaction_validation_limits()
            .max_initcode_size;
        if let Err(err) = transaction.ensure_max_init_code_size(max_initcode_size) {
            return TransactionValidationOutcome::Invalid(transaction, err);
        }

        // Token-fee MorphTx reports only its ETH value through cost(), so reth's
        // cost() - value() fee-cap check sees zero. Preserve the configured local
        // fee cap using the gas budget, independently of the pool's ETH budget.
        if is_morph_tx
            && self
                .inner
                .local_transactions_config()
                .is_local(origin, transaction.sender_ref())
            && let Some(tx_fee_cap_wei) = self.inner.tx_fee_cap().filter(|cap| *cap != 0)
        {
            let max_tx_fee_wei = U256::from(transaction.gas_limit())
                .saturating_mul(U256::from(transaction.max_fee_per_gas()));
            if max_tx_fee_wei > U256::from(tx_fee_cap_wei) {
                return TransactionValidationOutcome::Invalid(
                    transaction,
                    InvalidPoolTransactionError::ExceedsFeeCap {
                        max_tx_fee_wei: max_tx_fee_wei.saturating_to(),
                        tx_fee_cap_wei,
                    },
                );
            }
        }

        // Stateless checks use the gas schedule and stateful checks consult the
        // Prague flag for delegated senders. Keep both on this snapshot.
        let rules = self.pin_inner_rules(&head.header);
        if let Err(err) = self.inner.validate_stateless(origin, &transaction) {
            return TransactionValidationOutcome::Invalid(transaction, err);
        }

        // Run MorphTx-specific structural checks (`TxMorph::validate`) AFTER
        // `inner.validate_stateless` — so shared checks like `tip > feeCap` keep
        // upstream `InvalidTransactionError::TipAboveFeeCap` (`is_bad_transaction() == false`,
        // standard RPC error, and metrics) — and BEFORE `inner.validate_stateful` so
        // malformed MorphTx payloads never pay for DB / account / authority reads.
        if is_morph_tx {
            let format_res = match transaction.consensus_ref().into_inner() {
                MorphTxEnvelope::Morph(signed) => validate_morph_tx_format(signed.tx()),
                _ => Err(MorphTxError::InvalidTokenId),
            };
            if let Err(err) = format_res {
                return TransactionValidationOutcome::Invalid(transaction, err.into());
            }
        }

        let outcome = self
            .inner
            .validate_stateful(origin, transaction, &state.provider);
        drop(rules);
        if outcome.is_invalid() || outcome.is_error() {
            tracing::trace!(target: "morph::txpool", ?outcome, "tx pool validation failed");
            return outcome;
        }

        // Ensure that the account has enough balance to cover fees
        if let TransactionValidationOutcome::Valid {
            balance,
            state_nonce,
            transaction: valid_tx,
            propagate,
            bytecode_hash,
            authorities,
        } = outcome
        {
            let l1_block_info = head.l1_block_info;

            // Calculate L1 data fee (always calculated for all transactions).
            // Clone consensus tx once — reused for both L1 fee encoding and MorphTx validation.
            let consensus_tx = valid_tx.transaction().clone_into_consensus();
            let mut encoded = Vec::with_capacity(consensus_tx.encode_2718_len());
            consensus_tx.encode_2718(&mut encoded);
            let l1_data_fee = l1_block_info.calculate_tx_l1_cost(&encoded, hardfork);

            if is_morph_tx {
                // MorphTx: validate structural rules and ERC20 token balance via
                // the shared helper used by both admission and maintenance.
                let input = crate::MorphTxValidationInput {
                    consensus_tx: &consensus_tx,
                    sender: consensus_tx.signer(),
                    sender_exists: state_nonce > 0
                        || !balance.is_zero()
                        || bytecode_hash.is_some_and(|hash| hash != KECCAK256_EMPTY),
                    eth_balance: balance,
                    l1_data_fee,
                    hardfork,
                    evm_env: &head.evm_env,
                };
                let validation_res = match token_validator.take() {
                    Some(validator) => {
                        self.validate_morph_tx_balance_with_validator(&input, validator)
                    }
                    None => self.validate_morph_tx_balance(&input, state),
                };
                if let Err(err) = validation_res {
                    return morph_tx_validation_outcome(valid_tx.into_transaction(), err);
                }
            } else {
                // Regular transaction: validate ETH balance covers cost + L1 fee
                let cost = valid_tx.transaction().cost().saturating_add(l1_data_fee);
                if cost > balance {
                    return insufficient_funds_outcome(valid_tx.into_transaction(), balance, cost);
                }
            }

            return TransactionValidationOutcome::Valid {
                balance,
                state_nonce,
                bytecode_hash,
                transaction: valid_tx,
                propagate,
                authorities,
            };
        }

        outcome
    }

    /// Validates MorphTx (0x7F) ERC20 token balance and fee_limit against `state`.
    fn validate_morph_tx_balance(
        &self,
        input: &crate::MorphTxValidationInput<'_>,
        state: &MorphValidationState<HeaderTy<Evm::Primitives>>,
    ) -> Result<crate::MorphTxValidationResult, MorphTxValidationError<String>> {
        let evm_state_provider = (&state.provider).into_evm_state_provider();
        let mut validator = TokenFeeValidator::new(
            &state.head.state_cache,
            StateProviderDatabase::new(&evm_state_provider),
            state.head.evm_env.clone(),
        );
        self.validate_morph_tx_balance_with_validator(input, &mut validator)
    }

    fn validate_morph_tx_balance_with_validator(
        &self,
        input: &crate::MorphTxValidationInput<'_>,
        token_validator: &mut TokenFeeValidator<'_>,
    ) -> Result<crate::MorphTxValidationResult, MorphTxValidationError<String>> {
        let result = validate_morph_tx_with(input, |token_id, caller| {
            token_validator.resolve_token_fee_info(token_id, caller)
        })?;
        let token_balance = result
            .token_info
            .as_ref()
            .map(|info| info.balance)
            .unwrap_or_default();

        tracing::trace!(
            target: "morph::txpool",
            fee_token_id = ?input.consensus_tx.fee_token_id(),
            fee_limit = ?input.consensus_tx.fee_limit(),
            uses_token_fee = result.uses_token_fee,
            required_token_amount = ?result.required_token_amount,
            token_balance = ?token_balance,
            l1_data_fee = ?input.l1_data_fee,
            eth_balance = ?input.eth_balance,
            tx_value = ?input.consensus_tx.value(),
            "MorphTx validation passed"
        );

        Ok(result)
    }

    /// Validates all given transactions, reusing a single state provider and `MorphEvm`
    /// across the batch while sharing [`StateCache`] reads across concurrent validations at the
    /// same canonical tip.
    ///
    /// Returns all outcomes for the given transactions in the same order.
    ///
    /// See also [`Self::validate_one`]
    pub fn validate_all(
        &self,
        transactions: Vec<(TransactionOrigin, Tx)>,
    ) -> Vec<TransactionValidationOutcome<Tx>> {
        if !transactions.iter().any(|(_, tx)| is_morph_tx(tx)) {
            let mut state = None;
            return transactions
                .into_iter()
                .map(|(origin, tx)| self.validate_one_with_state(origin, tx, &mut state))
                .collect();
        }

        let snapshot = match self.current_validation_state() {
            Ok(snapshot) => snapshot,
            Err(err) => {
                // Avoid dropping transactions silently; report the same state error per tx.
                let message = err.to_string();
                return transactions
                    .into_iter()
                    .map(|(_origin, tx)| {
                        if let Some(err) = reject_unsupported_tx_type(&tx) {
                            return TransactionValidationOutcome::Invalid(tx, err);
                        }
                        TransactionValidationOutcome::Error(
                            *tx.hash(),
                            Box::new(std::io::Error::other(message.clone())),
                        )
                    })
                    .collect();
            }
        };

        let evm_state_provider = (&snapshot.provider).into_evm_state_provider();
        let mut token_validator = TokenFeeValidator::new(
            &snapshot.head.state_cache,
            StateProviderDatabase::new(&evm_state_provider),
            snapshot.head.evm_env.clone(),
        );

        // Reuse `token_validator` across the whole batch so `MorphEvm` and its pooled frames
        // are allocated at most once per batch.
        transactions
            .into_iter()
            .map(|(origin, tx)| {
                self.validate_one_with_snapshot(origin, tx, &snapshot, Some(&mut token_validator))
            })
            .collect()
    }
}

impl<Client, Tx, Evm> TransactionValidator for MorphTransactionValidator<Client, Tx, Evm>
where
    Client: ChainSpecProvider<ChainSpec: MorphHardforks>
        + StateProviderFactory
        + BlockReaderIdExt<Header = HeaderTy<Evm::Primitives>>,
    Tx: EthPoolTransaction<Consensus = MorphTxEnvelope>,
    Evm: ConfigureEvm,
    EvmEnvFor<Evm>: Into<MorphEvmEnv>,
{
    type Transaction = Tx;
    type Block = BlockTy<Evm::Primitives>;

    async fn validate_transaction(
        &self,
        origin: TransactionOrigin,
        transaction: Self::Transaction,
    ) -> TransactionValidationOutcome<Self::Transaction> {
        self.validate_one(origin, transaction)
    }

    async fn validate_transactions(
        &self,
        transactions: impl IntoIterator<Item = (TransactionOrigin, Self::Transaction), IntoIter: Send>
        + Send,
    ) -> Vec<TransactionValidationOutcome<Self::Transaction>> {
        self.validate_all(transactions.into_iter().collect())
    }

    fn on_new_head_block(&self, new_tip_block: &SealedBlock<Self::Block>) {
        // Build the snapshot outside the write lock. Each batch pins reth's rules
        // when it uses them, so older batches can finish on their original header.
        let refreshed = validation_state_for_header(
            self.client(),
            self.inner.evm_config(),
            new_tip_block.header(),
        );
        let mut guard = self.block_info.head.write();
        if guard
            .as_ref()
            .is_some_and(|current| current.header.number() > new_tip_block.number())
            && self.client().chain_info().is_ok_and(|tip| {
                !tip.best_hash.is_zero()
                    && tip.best_hash != new_tip_block.hash()
                    && tip.best_number > new_tip_block.number()
            })
        {
            return;
        }
        match refreshed {
            Ok(state) => *guard = Some(state.head),
            Err(err) => {
                *guard = None;
                tracing::warn!(target: "morph::txpool", %err, "Failed to refresh fee-validation head");
            }
        }
    }
}

/// Maps a [`MorphTxValidationError`] onto the right validation outcome.
///
/// [`TransactionValidationOutcome::Invalid`] is a verdict on the transaction: the pool
/// can record it as known-bad. Peer penalties are decided separately by the error type.
/// A failed state read is not such a verdict — the transaction may be perfectly valid and
/// simply could not be checked — so it is reported as
/// [`TransactionValidationOutcome::Error`], which discards this attempt without blaming
/// anyone and leaves the sender free to try again.
fn morph_tx_validation_outcome<Tx: EthPoolTransaction>(
    transaction: Tx,
    err: MorphTxValidationError<String>,
) -> TransactionValidationOutcome<Tx> {
    match err {
        MorphTxValidationError::State(err) => TransactionValidationOutcome::Error(
            *transaction.hash(),
            Box::new(std::io::Error::other(err)),
        ),
        MorphTxValidationError::Invalid(err) => {
            TransactionValidationOutcome::Invalid(transaction, err.into())
        }
    }
}

/// Helper function to check if a transaction is an L1 message.
fn is_l1_message(tx: &impl Typed2718) -> bool {
    tx.ty() == morph_primitives::L1_TX_TYPE_ID
}

/// Rejects transaction types that are unconditionally disallowed in the Morph txpool
/// (EIP-4844 blob transactions and L1 message transactions).
fn reject_unsupported_tx_type<Tx: EthPoolTransaction>(
    transaction: &Tx,
) -> Option<InvalidPoolTransactionError> {
    if transaction.is_eip4844() {
        return Some(InvalidTransactionError::Eip4844Disabled.into());
    }
    if is_l1_message(transaction) {
        return Some(InvalidTransactionError::TxTypeNotSupported.into());
    }
    None
}

/// Helper function to check if a transaction is a MorphTx (0x7F).
fn is_morph_tx(tx: &impl Typed2718) -> bool {
    tx.ty() == morph_primitives::MORPH_TX_TYPE_ID
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MorphPooledTransaction;
    use crate::morph_tx_validation::tests::{
        BALANCE_OF_RUNTIME, FAILING_BALANCE_OF, call_mode_registry_storage, test_evm_env,
        token_balance_key,
    };
    use alloy_consensus::{Signed, TxEip1559, TxEip2930, TxLegacy};
    use alloy_eips::{
        eip2718::Encodable2718,
        eip2930::{AccessList, AccessListItem},
    };
    use alloy_primitives::{Address, Bytes, Signature, TxKind, address};
    use morph_chainspec::{MORPH_MAINNET, MorphChainSpec, MorphHardfork};
    use morph_evm::MorphEvmConfig;
    use morph_primitives::{MorphHeader, MorphPrimitives, TxL1Msg, TxMorph};
    use morph_revm::L2_TOKEN_REGISTRY_ADDRESS;
    use reth_chainspec::{EthChainSpec, ForkCondition};
    use reth_primitives_traits::Recovered;
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
    use reth_transaction_pool::{
        LocalTransactionConfig, blobstore::InMemoryBlobStore,
        validate::EthTransactionValidatorBuilder,
    };

    const FEE_TOKEN: Address = address!("5300000000000000000000000000000000000042");
    const SIGNER: Address = address!("0000000000000000000000000000000000000001");

    fn new_mock_provider() -> MockEthProvider<MorphPrimitives, MorphChainSpec> {
        MockEthProvider::<MorphPrimitives, _>::new()
            .with_chain_spec((**MORPH_MAINNET).clone())
            .with_genesis_block()
    }

    /// Mainnet with Monteverde at `fork`.
    fn mock_provider_with_monteverde_at(
        fork: u64,
    ) -> MockEthProvider<MorphPrimitives, MorphChainSpec> {
        let mut chain_spec = (**MORPH_MAINNET).clone();
        chain_spec
            .inner
            .hardforks
            .insert(MorphHardfork::Monteverde, ForkCondition::Timestamp(fork));
        MockEthProvider::<MorphPrimitives, _>::new()
            .with_chain_spec(chain_spec)
            .with_genesis_block()
    }

    fn storage_key(slot: U256) -> B256 {
        B256::from(slot.to_be_bytes::<32>())
    }

    fn call_mode_token_accounts(
        token_id: u16,
        token: Address,
        payer: Address,
        token_balance: U256,
        runtime: &[u8],
    ) -> [(Address, ExtendedAccount); 2] {
        let registry = ExtendedAccount::new(0, U256::ZERO).extend_storage(
            call_mode_registry_storage(token_id, token)
                .into_iter()
                .map(|(k, v)| (storage_key(k), v)),
        );
        let token_account = ExtendedAccount::new(0, U256::ZERO)
            .with_bytecode(Bytes::copy_from_slice(runtime))
            .extend_storage([(storage_key(token_balance_key(payer)), token_balance)]);
        [
            (L2_TOKEN_REGISTRY_ADDRESS, registry),
            (token, token_account),
        ]
    }

    fn head_at(number: u64, timestamp: u64, gas_limit: u64) -> MorphHeader {
        MorphHeader {
            inner: alloy_consensus::Header {
                number,
                timestamp,
                gas_limit,
                base_fee_per_gas: Some(1),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn validator_at_head(
        client: MockEthProvider<MorphPrimitives, MorphChainSpec>,
        header: MorphHeader,
        tx_fee_cap: u128,
    ) -> MorphTransactionValidator<
        MockEthProvider<MorphPrimitives, MorphChainSpec>,
        MorphPooledTransaction,
        MorphEvmConfig,
    > {
        let hash = header.hash_slow();
        let block = morph_primitives::Block::new(header, Default::default());
        client.add_block(hash, block);
        let morph_evm_config = MorphEvmConfig::new_with_default_factory(client.chain_spec());
        let eth_validator = EthTransactionValidatorBuilder::new(client, morph_evm_config)
            .disable_balance_check()
            .with_custom_tx_type(morph_primitives::MORPH_TX_TYPE_ID)
            .set_tx_fee_cap(tx_fee_cap)
            .with_local_transactions_config(LocalTransactionConfig::default())
            .no_shanghai()
            .no_cancun()
            .build::<MorphPooledTransaction, _>(InMemoryBlobStore::default());
        MorphTransactionValidator::new(eth_validator)
    }

    fn legacy_with_zeros(to: TxKind, gas_limit: u64, len: usize) -> MorphPooledTransaction {
        let tx = TxLegacy {
            chain_id: Some(MORPH_MAINNET.chain().id()),
            gas_price: 1_000,
            gas_limit,
            to,
            input: Bytes::from(vec![0; len]),
            ..Default::default()
        };
        MorphPooledTransaction::from_pooled(Recovered::new_unchecked(
            MorphTxEnvelope::Legacy(Signed::new_unhashed(tx, Signature::test_signature())),
            SIGNER,
        ))
    }

    fn pooled_morph_tx(
        version: u8,
        fee_token_id: u16,
        gas_limit: u64,
        max_fee_per_gas: u128,
        fee_limit: U256,
        value: U256,
    ) -> MorphPooledTransaction {
        let tx = TxMorph {
            chain_id: MORPH_MAINNET.chain().id(),
            nonce: 0,
            gas_limit,
            max_fee_per_gas,
            max_priority_fee_per_gas: max_fee_per_gas,
            to: TxKind::Call(address!("0000000000000000000000000000000000000002")),
            value,
            access_list: Default::default(),
            version,
            fee_token_id,
            fee_limit,
            reference: None,
            memo: None,
            authorization_list: Vec::new(),
            input: Bytes::new(),
        };
        let envelope = MorphTxEnvelope::Morph(Signed::new_unchecked(
            tx,
            Signature::test_signature(),
            B256::ZERO,
        ));
        let recovered = Recovered::new_unchecked(envelope, SIGNER);
        let len = recovered.encode_2718_len();
        MorphPooledTransaction::new(recovered, len)
    }

    #[test]
    fn test_morph_l1_block_info_default() {
        let info = MorphL1BlockInfo::new();
        assert_eq!(info.timestamp(), 0);
        assert_eq!(info.number(), 0);
        assert_eq!(info.base_fee_per_gas(), None);
    }

    #[test]
    fn test_morph_l1_block_info_update() {
        let info = MorphL1BlockInfo::new();
        let header = head_at(100, 1234, 30_000_000);
        info.update(
            L1BlockInfo::default(),
            &header,
            test_evm_env(MorphHardfork::Celadon),
        );

        assert_eq!(info.timestamp(), 1234);
        assert_eq!(info.number(), 100);
        assert_eq!(info.base_fee_per_gas(), Some(1));
    }

    #[test]
    fn validate_l1_message_rejected() {
        let client = new_mock_provider();
        let morph_evm_config = MorphEvmConfig::new_with_default_factory(MORPH_MAINNET.clone());
        let eth_validator = EthTransactionValidatorBuilder::new(client, morph_evm_config)
            .no_shanghai()
            .no_cancun()
            .build::<MorphPooledTransaction, _>(InMemoryBlobStore::default());
        let validator = MorphTransactionValidator::new(eth_validator);

        let l1_msg_tx = TxL1Msg {
            queue_index: 0,
            gas_limit: 21_000,
            to: address!("0000000000000000000000000000000000000002"),
            value: U256::ZERO,
            input: Default::default(),
            sender: SIGNER,
        };
        let envelope = MorphTxEnvelope::L1Msg(alloy_consensus::Sealed::new_unchecked(
            l1_msg_tx,
            B256::ZERO,
        ));
        let recovered = Recovered::new_unchecked(envelope, SIGNER);
        let len = recovered.encode_2718_len();
        let pooled_tx = MorphPooledTransaction::new(recovered, len);

        let outcome = validator.validate_one(TransactionOrigin::External, pooled_tx);
        assert!(outcome.is_invalid());
    }

    #[test]
    fn fork_not_active_rejections_do_not_penalize_peers() {
        use alloy_primitives::TxHash;
        use reth_transaction_pool::error::PoolError;

        let client = new_mock_provider();
        client.add_account(SIGNER, ExtendedAccount::new(0, U256::from(10u128.pow(18))));
        // Timestamp 0 is before Viridian, Emerald, Jade, and Celadon on mainnet.
        let validator = validator_at_head(client, head_at(1, 0, 30_000_000), 0);

        // Pre-Emerald MorphTx -> ForkNotActive, not bad tx.
        let tx = pooled_morph_tx(0, 0, 21_000, 1_000_000, U256::ZERO, U256::ZERO);
        let outcome = validator.validate_one(TransactionOrigin::External, tx);
        let TransactionValidationOutcome::Invalid(_, err) = outcome else {
            panic!("expected pre-Emerald MorphTx to be rejected");
        };
        assert!(!PoolError::new(TxHash::ZERO, err).is_bad_transaction());
    }

    #[test]
    fn malformed_morph_tx_rejected_before_stateful_validation() {
        let client = new_mock_provider();
        // Post-Celadon timestamp (way in the future) so fork gates pass.
        let validator = validator_at_head(client, head_at(1, 2_000_000_000, 30_000_000), 0);
        // Invalid format: fee_token_id == 0 with non-zero fee_limit (V1).
        let tx = pooled_morph_tx(1, 0, 21_000, 1_000_000, U256::from(1u64), U256::ZERO);
        let outcome = validator.validate_one(TransactionOrigin::External, tx);
        let TransactionValidationOutcome::Invalid(_, err) = outcome else {
            panic!("expected malformed MorphTx to be rejected");
        };
        assert!(
            err.to_string().contains("invalid MorphTx format"),
            "expected InvalidFormat before stateful check, got: {err}"
        );
    }

    #[test]
    fn morph_tx_tip_above_fee_cap_returns_standard_non_penalizing_error() {
        use alloy_primitives::TxHash;
        use reth_transaction_pool::error::PoolError;

        let client = new_mock_provider();
        let validator = validator_at_head(client, head_at(1, 2_000_000_000, 30_000_000), 0);

        let tx = TxMorph {
            chain_id: MORPH_MAINNET.chain().id(),
            nonce: 0,
            gas_limit: 21_000,
            max_fee_per_gas: 100,
            max_priority_fee_per_gas: 200,
            to: TxKind::Call(address!("0000000000000000000000000000000000000002")),
            value: U256::ZERO,
            access_list: Default::default(),
            version: 1,
            fee_token_id: 0,
            fee_limit: U256::ZERO,
            reference: None,
            memo: None,
            authorization_list: Vec::new(),
            input: Bytes::new(),
        };
        let envelope = MorphTxEnvelope::Morph(Signed::new_unchecked(
            tx,
            Signature::test_signature(),
            B256::ZERO,
        ));
        let recovered = Recovered::new_unchecked(envelope, SIGNER);
        let len = recovered.encode_2718_len();
        let pooled = MorphPooledTransaction::new(recovered, len);

        let outcome = validator.validate_one(TransactionOrigin::External, pooled);
        let TransactionValidationOutcome::Invalid(_, err) = outcome else {
            panic!("expected tip > feeCap MorphTx to be rejected");
        };
        assert!(
            matches!(
                err,
                InvalidPoolTransactionError::Consensus(InvalidTransactionError::TipAboveFeeCap)
            ),
            "expected upstream TipAboveFeeCap error, got: {err:?}"
        );
        assert!(
            !PoolError::new(TxHash::ZERO, err).is_bad_transaction(),
            "MorphTx tip > feeCap must match EIP-1559 and not penalize peers"
        );
    }

    #[test]
    fn local_token_fee_morph_tx_still_enforces_tx_fee_cap() {
        let client = new_mock_provider();
        for (addr, acc) in call_mode_token_accounts(
            1,
            FEE_TOKEN,
            SIGNER,
            U256::from(10u128.pow(18)),
            BALANCE_OF_RUNTIME,
        ) {
            client.add_account(addr, acc);
        }
        client.add_account(SIGNER, ExtendedAccount::new(0, U256::ZERO));

        // Cap at 1_000_000 wei; tx budget is 21_000 * 100 = 2_100_000 wei > cap.
        let validator = validator_at_head(client, head_at(1, 2_000_000_000, 30_000_000), 1_000_000);
        let tx = pooled_morph_tx(0, 1, 21_000, 100, U256::ZERO, U256::ZERO);
        let outcome = validator.validate_one(TransactionOrigin::Local, tx);
        assert!(matches!(
            outcome,
            TransactionValidationOutcome::Invalid(
                _,
                InvalidPoolTransactionError::ExceedsFeeCap { .. }
            )
        ));
    }

    #[test]
    fn call_mode_token_fee_validation_and_reverts() {
        for (label, runtime) in FAILING_BALANCE_OF {
            let client = new_mock_provider();
            for (addr, acc) in
                call_mode_token_accounts(1, FEE_TOKEN, SIGNER, U256::from(10_000_000u64), runtime)
            {
                client.add_account(addr, acc);
            }
            client.add_account(SIGNER, ExtendedAccount::new(0, U256::ZERO));
            let validator = validator_at_head(client, head_at(1, 2_000_000_000, 30_000_000), 0);
            let tx = pooled_morph_tx(0, 1, 21_000, 100, U256::ZERO, U256::ZERO);
            let outcome = validator.validate_one(TransactionOrigin::External, tx);
            let TransactionValidationOutcome::Invalid(_, err) = outcome else {
                panic!("expected invalid outcome for failing balanceOf case {label}");
            };
            assert!(err.to_string().contains("balanceOf failed"));
        }
    }

    #[test]
    fn stale_head_auto_refreshes_when_canonical_tip_advances() {
        let client = new_mock_provider();
        client.add_account(SIGNER, ExtendedAccount::new(0, U256::from(10u128.pow(18))));
        // Start at timestamp 0 (pre-Emerald), with block gas limit 100_000.
        let validator = validator_at_head(client.clone(), head_at(1, 0, 100_000), 0);
        assert_eq!(validator.block_info().number(), 1);

        // Advance canonical tip in provider WITHOUT calling `on_new_head_block`
        // (simulating deep catch-up where upstream maintenance skips `on_new_head_block`).
        let new_header = head_at(50, 2_000_000_000, 30_000_000);
        let new_hash = new_header.hash_slow();
        client.add_block(
            new_hash,
            morph_primitives::Block::new(new_header, Default::default()),
        );

        // A post-Celadon MorphTx with gas_limit 200_000 (above old 100_000 limit!) must now pass
        // because validation picks up the canonical header and its gas limit together.
        let tx = pooled_morph_tx(2, 0, 200_000, 100, U256::ZERO, U256::ZERO);
        let outcome = validator.validate_one(TransactionOrigin::Local, tx);
        assert!(
            outcome.is_valid(),
            "expected stale validation head to auto-refresh, got {outcome:?}"
        );
        assert_eq!(validator.block_info().number(), 50);

        // A delayed `on_new_head_block` notification for an older superseded block must not
        // downgrade the published validation head.
        let stale_block = SealedBlock::seal_slow(morph_primitives::Block::new(
            head_at(2, 0, 100_000),
            Default::default(),
        ));
        validator.on_new_head_block(&stale_block);
        assert_eq!(validator.block_info().number(), 50);
        let tx2 = pooled_morph_tx(2, 0, 200_000, 100, U256::ZERO, U256::ZERO);
        assert!(
            validator
                .validate_one(TransactionOrigin::Local, tx2)
                .is_valid()
        );
    }

    /// The pool follows the rules of its head, so what it accepts changes with the first
    /// Monteverde block.
    #[test]
    fn admission_rules_change_with_the_first_monteverde_block() {
        const FORK: u64 = 2_000_000_000;
        let client = mock_provider_with_monteverde_at(FORK);
        client.add_account(SIGNER, ExtendedAccount::new(0, U256::from(10u128.pow(18))));
        let validator = validator_at_head(client.clone(), head_at(1, FORK - 1, 45_000_000), 0);

        let pooled = |envelope: MorphTxEnvelope| {
            let recovered = Recovered::new_unchecked(envelope, SIGNER);
            let len = recovered.encode_2718_len();
            MorphPooledTransaction::new(recovered, len)
        };
        // Costs 9.9 million gas before it runs, and 17.2 million after the fork.
        let access_list_tx = pooled(MorphTxEnvelope::Eip2930(Signed::new_unhashed(
            TxEip2930 {
                chain_id: MORPH_MAINNET.chain().id(),
                nonce: 0,
                gas_price: 1_000,
                gas_limit: 40_000_000,
                to: SIGNER.into(),
                value: U256::ZERO,
                access_list: AccessList(vec![AccessListItem::default(); 4_100]),
                input: Bytes::new(),
            },
            Signature::test_signature(),
        )));
        let other = TxKind::Call(address!("0000000000000000000000000000000000000002"));
        let cases = [
            // Name, transaction, whether it is valid before and after the fork.
            (
                "self transfer",
                legacy_with_zeros(SIGNER.into(), 12_000, 0),
                false,
                true,
            ),
            (
                "empty call",
                legacy_with_zeros(other, 15_000, 0),
                false,
                true,
            ),
            (
                "below the floor",
                legacy_with_zeros(other, 78_999, 1_000),
                true,
                false,
            ),
            (
                "at the floor",
                legacy_with_zeros(other, 79_000, 1_000),
                true,
                true,
            ),
            (
                "gas limit above the execution cap",
                legacy_with_zeros(other, 40_000_000, 0),
                true,
                true,
            ),
            (
                "intrinsic gas above the execution cap",
                access_list_tx,
                true,
                false,
            ),
            (
                "48 KiB of initcode",
                legacy_with_zeros(TxKind::Create, 10_000_000, 48 * 1024),
                true,
                true,
            ),
            (
                "64 KiB of initcode",
                legacy_with_zeros(TxKind::Create, 10_000_000, 64 * 1024),
                false,
                true,
            ),
        ];
        let check = |after: bool, state: &mut Option<MorphValidationState>| {
            for (name, tx, valid_before, valid_after) in &cases {
                let outcome = validator.validate_one_with_state(
                    TransactionOrigin::External,
                    tx.clone(),
                    state,
                );
                let expected = if after { valid_after } else { valid_before };
                assert!(!outcome.is_error(), "{name}: {outcome:?}");
                assert_eq!(outcome.is_valid(), *expected, "{name}: {outcome:?}");
            }
        };
        let mut celadon = None;
        check(false, &mut celadon);

        let header = head_at(2, FORK, 45_000_000);
        let block = morph_primitives::Block::new(header.clone(), Default::default());
        client.add_block(header.hash_slow(), block.clone());
        validator.on_new_head_block(&SealedBlock::seal_slow(block));
        let mut monteverde = None;
        check(true, &mut monteverde);

        // A batch started on either side of the fork retains its gas schedule even
        // if another batch runs in between. The published head stays at Monteverde.
        check(false, &mut celadon);
        check(true, &mut monteverde);
        assert_eq!(validator.block_info().timestamp(), FORK);
        check(true, &mut None);
    }

    #[test]
    fn mixed_batch_keeps_its_gas_rules_during_a_head_update() {
        use std::{
            sync::{Once, mpsc},
            time::Duration,
        };

        const FORK: u64 = 2_000_000_000;
        let client = mock_provider_with_monteverde_at(FORK);
        client.add_account(SIGNER, ExtendedAccount::new(0, U256::from(10u128.pow(18))));
        let mut validator = validator_at_head(client.clone(), head_at(1, FORK - 1, 30_000_000), 0);
        let morph = pooled_morph_tx(2, 0, 30_000, 100, U256::ZERO, U256::ZERO);
        let legacy = legacy_with_zeros(FEE_TOKEN.into(), 25_000, 1_000);

        // Publish the new head while reth is still checking the first transaction.
        let (started, wait_for_start) = mpsc::channel();
        let (resume, wait_for_head) = mpsc::channel();
        let wait_for_head = parking_lot::Mutex::new(wait_for_head);
        let first = Once::new();
        let timeout = Duration::from_secs(5);
        validator
            .inner
            .set_additional_stateless_validation(move |_, _| {
                first.call_once(|| {
                    started.send(()).unwrap();
                    wait_for_head.lock().recv_timeout(timeout).unwrap();
                });
                Ok(())
            });
        let origin = TransactionOrigin::External;
        let batch = vec![(origin, morph), (origin, legacy.clone())];
        let results = std::thread::scope(|scope| {
            let task = scope.spawn(|| validator.validate_all(batch));
            wait_for_start.recv_timeout(timeout).unwrap();
            let header = head_at(2, FORK, 30_000_000);
            let block = morph_primitives::Block::new(header.clone(), Default::default());
            client.add_block(header.hash_slow(), block.clone());
            validator.on_new_head_block(&SealedBlock::seal_slow(block));
            resume.send(()).unwrap();
            task.join().unwrap()
        });
        assert!(
            results.iter().all(TransactionValidationOutcome::is_valid),
            "{results:?}"
        );
        assert!(matches!(
            validator.validate_one(origin, legacy).as_invalid(),
            Some(InvalidPoolTransactionError::IntrinsicGasTooLow)
        ));
    }

    #[test]
    fn validation_snapshots_keep_the_block_gas_limit_across_a_same_height_reorg() {
        let client = new_mock_provider();
        client.add_account(SIGNER, ExtendedAccount::new(0, U256::from(10u128.pow(18))));
        let validator = validator_at_head(client.clone(), head_at(1, 2_000_000_000, 300_000), 0);
        let tx = pooled_morph_tx(2, 0, 200_000, 100, U256::ZERO, U256::ZERO);
        let validate = |state: &mut Option<_>| {
            validator.validate_one_with_state(TransactionOrigin::External, tx.clone(), state)
        };
        let mut original = None;
        assert!(validate(&mut original).is_valid());

        let sibling = SealedBlock::seal_slow(morph_primitives::Block::new(
            head_at(1, 2_000_000_000, 100_000),
            Default::default(),
        ));
        validator.on_new_head_block(&sibling);
        client.set_next_chain_info(reth_chainspec::ChainInfo {
            best_hash: sibling.hash(),
            best_number: 1,
        });
        let mut replacement = None;
        assert!(matches!(
            validate(&mut replacement).as_invalid(),
            Some(InvalidPoolTransactionError::ExceedsGasLimit(
                200_000, 100_000
            ))
        ));
        assert!(validate(&mut original).is_valid());
        assert!(matches!(
            validate(&mut replacement).as_invalid(),
            Some(InvalidPoolTransactionError::ExceedsGasLimit(
                200_000, 100_000
            ))
        ));
    }

    #[test]
    fn delegated_sender_checks_follow_the_snapshot_across_viridian() {
        let client = new_mock_provider();
        let code = evm2::bytecode::Bytecode::new_eip7702(FEE_TOKEN);
        client.add_account(
            SIGNER,
            ExtendedAccount::new(0, U256::from(10u128.pow(18)))
                .with_bytecode(code.original_bytes()),
        );
        let validator = validator_at_head(client.clone(), head_at(1, 0, 30_000_000), 0);
        // A legacy transaction reaches reth's sender check on both sides of Viridian.
        let tx = legacy_with_zeros(SIGNER.into(), 21_000, 0);
        let validate = |state: &mut Option<_>| {
            validator.validate_one_with_state(TransactionOrigin::External, tx.clone(), state)
        };
        let mut before = None;
        let mut after = None;
        assert!(validate(&mut before).is_invalid());
        // Skip the notification to exercise the canonical fallback as well.
        let header = head_at(2, 2_000_000_000, 30_000_000);
        client.add_block(
            header.hash_slow(),
            morph_primitives::Block::new(header, Default::default()),
        );
        let outcome = validate(&mut after);
        assert!(outcome.is_valid(), "{outcome:?}");
        assert!(matches!(
            validate(&mut before).as_invalid(),
            Some(InvalidPoolTransactionError::Consensus(
                InvalidTransactionError::SignerAccountHasBytecode
            ))
        ));
        assert!(validate(&mut after).is_valid());
    }

    /// The first transaction of a sender that holds only tokens creates the sender's account. One
    /// that cannot pay for that is never included, so the pool must not take it.
    #[test]
    fn first_token_fee_transaction_pays_for_the_account_of_the_sender() {
        const FORK: u64 = 2_000_000_000;
        // 15,000 for an empty call and 183,600 for the account.
        const REQUIRED: u64 = 198_600;
        for (timestamp, eth, gas_limit, expected) in [
            (FORK - 1, 0, 21_000, None),
            (FORK, 0, REQUIRED - 1, Some(REQUIRED)),
            (FORK, 0, REQUIRED, None),
            // Any ETH makes an account.
            (FORK, 1, 15_000, None),
        ] {
            let client = mock_provider_with_monteverde_at(FORK);
            let tokens = U256::from(REQUIRED * 100);
            for (address, account) in
                call_mode_token_accounts(1, FEE_TOKEN, SIGNER, tokens, BALANCE_OF_RUNTIME)
            {
                client.add_account(address, account);
            }
            if eth > 0 {
                client.add_account(SIGNER, ExtendedAccount::new(0, U256::from(eth)));
            }
            let validator = validator_at_head(client, head_at(1, timestamp, 30_000_000), 0);
            let tx = pooled_morph_tx(0, 1, gas_limit, 100, U256::ZERO, U256::ZERO);

            match (
                validator.validate_one(TransactionOrigin::External, tx),
                expected,
            ) {
                (TransactionValidationOutcome::Valid { .. }, None) => {}
                (TransactionValidationOutcome::Invalid(_, err), Some(required)) => {
                    assert_eq!(
                        err.downcast_other_ref::<MorphTxError>(),
                        Some(&MorphTxError::NewSenderGasTooLow {
                            gas_limit,
                            required,
                        })
                    );
                }
                (outcome, expected) => panic!("{gas_limit}, {expected:?}: {outcome:?}"),
            }
        }
    }

    #[test]
    fn post_viridian_calldata_heavy_tx_accepted_without_eip7623_floor_gas() {
        let client = new_mock_provider();
        client.add_account(SIGNER, ExtendedAccount::new(0, U256::from(10u128.pow(18))));
        let validator = validator_at_head(client, head_at(1, 2_000_000_000, 30_000_000), 0);

        // 1,024 non-zero calldata bytes:
        // - standard intrinsic gas: 21_000 + 16 * 1_024 = 37_384
        // - EIP-7623 floor gas:     21_000 + 40 * 1_024 = 61_960
        let tx = TxEip1559 {
            chain_id: MORPH_MAINNET.chain().id(),
            nonce: 0,
            gas_limit: 40_000,
            max_fee_per_gas: 1_000_000,
            max_priority_fee_per_gas: 100,
            to: TxKind::Call(address!("0000000000000000000000000000000000000002")),
            value: U256::ZERO,
            access_list: Default::default(),
            input: Bytes::from(vec![0xab; 1_024]),
        };
        let envelope = MorphTxEnvelope::Eip1559(Signed::new_unchecked(
            tx,
            Signature::test_signature(),
            B256::ZERO,
        ));
        let recovered = Recovered::new_unchecked(envelope, SIGNER);
        let len = recovered.encode_2718_len();
        let pooled = MorphPooledTransaction::new(recovered, len);

        let outcome = validator.validate_one(TransactionOrigin::External, pooled);
        assert!(
            outcome.is_valid(),
            "post-Viridian tx below EIP-7623 floor must be accepted: {outcome:?}"
        );

        // Also ensure pre-Viridian legacy initcode word cost (EIP-3860) is enforced.
        let legacy = TxLegacy {
            chain_id: Some(MORPH_MAINNET.chain().id()),
            nonce: 0,
            gas_price: 1_000_000,
            gas_limit: 21_000,
            to: TxKind::Create,
            value: U256::ZERO,
            input: Bytes::from(vec![0x00; 64]),
        };
        let envelope = MorphTxEnvelope::Legacy(Signed::new_unchecked(
            legacy,
            Signature::test_signature(),
            B256::ZERO,
        ));
        let recovered = Recovered::new_unchecked(envelope, SIGNER);
        let len = recovered.encode_2718_len();
        let pooled = MorphPooledTransaction::new(recovered, len);
        assert!(
            validator
                .validate_one(TransactionOrigin::External, pooled)
                .is_invalid()
        );
    }
}
