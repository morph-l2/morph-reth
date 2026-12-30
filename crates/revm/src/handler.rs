//! Morph transaction handler.
//!
//! Every Morph transaction type runs through [`prepare`] and [`execute`], in the order
//! go-ethereum's `TransitionDb` runs them: charge the fee, reset the per-transaction access
//! state, apply EIP-7702 authorizations, run the message, then refund and pay the fee recipient.
//! That one flow keeps the rules below in a single place instead of split between the standard
//! evm2 handlers and hooks:
//!
//! - L1 data fee calculation and deduction
//! - ERC20 token fee deduction and reimbursement for MorphTx (0x7F)
//! - L2 execution fee handling, paid in full to the fee recipient
//! - L1 message transactions (0x7E), which pay no fees on L2

use std::sync::OnceLock;

use alloy_primitives::{Address, B256, Bytes, U256};
use evm2::{
    EvmFeatures, SpecId, TxResult, Version,
    bytecode::Bytecode,
    env::TxEnvExt,
    ethereum::{
        access_list_counts,
        eip7702::{AuthRefunds, RuntimeAuthCharges, apply_auth_list, eip7702_authorization_gas},
        execute_initial_frame, finalize_gas, halted_initial_frame, initial_gas_and_reservoir,
        intrinsic_and_floor_gas, prepare_initial_frame, validate_block_gas_limit,
        validate_chain_id, validate_create_initcode, validate_execution_gas_limit_cap,
        validate_floor_gas, validate_gas_price, validate_intrinsic_gas,
        validate_nonce_not_overflow, validate_priority_fee, validate_tx_gas_limit_cap,
        warm_access_list, warm_base_accounts,
    },
    evm::{DbResult, State},
    handler::GasSettlement,
    interpreter::{GasTracker, Host, Message, MessageExt, MessageKind, MessageResult, Word},
    registry::{HandlerError, HandlerResult, TxRegistry, TxRequest, handler},
};
use morph_chainspec::hardfork::MorphHardfork;
use morph_primitives::{
    L1_TX_TYPE_ID, MORPH_TX_TYPE_ID, transaction::morph_transaction::MORPH_TX_VERSION_2,
};

use crate::{
    MorphInvalidTransaction, MorphTxEnv,
    evm::{MorphEvm, MorphEvmTypes, MorphMessageExt, MorphTxResultExt},
    l1block::{L1_GAS_PRICE_ORACLE_ADDRESS, L1BlockInfo},
    token_fee::{
        TokenFeeInfo, TokenRegistryEntry, compute_mapping_slot_for_address,
        encode_balance_of_calldata, read_balance_from_storage,
    },
    tx::MorphTxExt,
};

const LEGACY_TX_TYPE: u8 = 0x00;
const EIP2930_TX_TYPE: u8 = 0x01;
const EIP1559_TX_TYPE: u8 = 0x02;
const EIP7702_TX_TYPE: u8 = 0x04;

/// Gas limit for internal EVM calls (ERC20 transfer, balanceOf).
const EVM_CALL_GAS_LIMIT: u64 = 200_000;

/// State-gas reservoir budget for internal mutable fee-token EVM calls under EIP-8037.
///
/// Invisible to the `GAS` opcode and unusable for computation loops, while allowing call-mode fee
/// tokens whose `transfer` initializes multiple fresh (`original == 0`) slots to complete without
/// spilling state-creation charges out of [`EVM_CALL_GAS_LIMIT`].
const EVM_CALL_STATE_GAS_RESERVOIR: u64 = 500_000;

/// Reserved protocol sentinel address whose transient storage tracks `0 -> X` slots created by
/// unmetered pre-transaction token-fee deduction under EIP-8037.
///
/// User contracts cannot read or write this address's transient storage because `TLOAD`/`TSTORE`
/// operate exclusively on `message.destination`, and `State::tstore` never materializes an entry
/// in `State::accounts` (leaving `PendingState`, state roots, and execution witnesses untouched).
pub(crate) const FEE_CREATED_SLOT_SENTINEL: Address =
    alloy_primitives::address!("53000000000000000000000000000000000000ff");

/// A transaction request as seen by the Morph handler.
type MorphTxRequest<'a, 'host> = TxRequest<'a, 'host, MorphEvmTypes, MorphTxEnv>;

/// Returns the transaction registry of a Morph hardfork.
///
/// EIP-7702 transactions exist from Prague on. Every other type is accepted by every Morph
/// hardfork, all of which are at least Cancun.
pub fn morph_tx_registry(
    spec: MorphHardfork,
) -> TxRegistry<MorphEvmTypes, TxResult<MorphEvmTypes>> {
    static WITH_EIP7702: OnceLock<TxRegistry<MorphEvmTypes, TxResult<MorphEvmTypes>>> =
        OnceLock::new();
    static WITHOUT_EIP7702: OnceLock<TxRegistry<MorphEvmTypes, TxResult<MorphEvmTypes>>> =
        OnceLock::new();

    if SpecId::from(spec).enables(SpecId::PRAGUE) {
        WITH_EIP7702.get_or_init(|| build_registry(true)).clone()
    } else {
        WITHOUT_EIP7702
            .get_or_init(|| build_registry(false))
            .clone()
    }
}

fn build_registry(eip7702: bool) -> TxRegistry<MorphEvmTypes, TxResult<MorphEvmTypes>> {
    let mut registry = TxRegistry::new();
    let tx_types = [
        LEGACY_TX_TYPE,
        EIP2930_TX_TYPE,
        EIP1559_TX_TYPE,
        L1_TX_TYPE_ID,
        MORPH_TX_TYPE_ID,
    ];
    for tx_type in tx_types {
        registry.register(
            tx_type,
            |tx: &MorphTxEnv| Some(tx),
            handler(prepare, execute),
        );
    }
    if eip7702 {
        registry.register(
            EIP7702_TX_TYPE,
            |tx: &MorphTxEnv| Some(tx),
            handler(prepare, execute),
        );
    }
    registry
}

/// The token fee charged by [`prepare`], needed again to refund unused gas.
#[derive(Clone, Copy, Debug)]
struct AppliedTokenFee {
    /// Fee token identifier in `L2TokenRegistry`, used to reload the live `(token_address,
    /// balance_slot)` routing target during post-execution reimbursement (`[MR-03]`).
    token_id: u16,
    /// Registry data of the fee token, so that the deduction and the refund use the same
    /// `price_ratio`/`scale`, matching go-ethereum's `st.feeRate`/`st.tokenScale`.
    info: TokenFeeInfo,
    /// Token-unit numerator the deduction overcharged by rounding up.
    ///
    /// From Celadon on, the unused-gas refund adds this back before rounding down, so the
    /// caller pays `ceil` of the net fee instead of `ceil(prepaid) - ceil(refund)`, which
    /// under-collects. Mirrors go-ethereum's `st.altFeeRoundingCredit`.
    rounding_credit: U256,
    /// Signed refund counter of the fee deduction call. Applied before the final refund cap;
    /// the refund transfer's own counter is excluded.
    refund_counter: i64,
}

/// What [`prepare`] established for [`execute`].
#[derive(Debug)]
pub struct PreparedMorphTx {
    caller: Address,
    /// Effective gas price of the transaction.
    gas_price: U256,
    intrinsic: u64,
    /// State gas for the account of a new sender, see [`new_sender_state_gas`].
    initial_state_gas: u64,
    floor_gas: u64,
    /// The sender's nonce before this transaction bumped it, which names a created contract.
    sender_nonce: u64,
    l1_data_fee: U256,
    token_fee: Option<AppliedTokenFee>,
}

/// Validates a transaction and applies its pre-execution state changes.
fn prepare(req: &mut MorphTxRequest<'_, '_>) -> HandlerResult<PreparedMorphTx> {
    let caller = req.tx.signer();
    let tx: &MorphTxEnv = req.tx.inner();
    let host: &mut MorphEvm<'_> = req.host;

    let basefee = host.block().basefee.saturating_to::<u128>();
    let gas_price = U256::from(tx.effective_gas_price_at(basefee));
    let chain_id = host.version().chain_id;
    *host.tx_env_mut() = TxEnvExt {
        origin: caller,
        gas_price,
        chain_id: U256::from(chain_id),
        ..TxEnvExt::default()
    };

    if tx.is_l1_msg() {
        // If intrinsic gas exceeds the gas limit, fall back to the gas limit: L1 messages
        // prepay gas on L1 and must always execute, matching go-ethereum.
        let (intrinsic, _) = intrinsic_gas(host, tx, caller);
        let sender_nonce = bump_sender_nonce(host, caller)?;
        warm_transaction_accounts(host, tx, caller)?;
        return Ok(PreparedMorphTx {
            caller,
            gas_price,
            intrinsic: intrinsic.min(tx.gas_limit),
            // The message may create the account of its sender. It has to be included in any case,
            // so a charge could not prevent that, only make the message fail.
            initial_state_gas: 0,
            floor_gas: 0,
            sender_nonce,
            l1_data_fee: U256::ZERO,
            token_fee: None,
        });
    }

    validate_env(host, tx)?;
    let (intrinsic, floor_gas) = intrinsic_gas(host, tx, caller);
    let mut initial_state_gas = 0;
    if tx.uses_token_fee() {
        let sender = host.state_mut().account_info_untracked(&caller)?;
        if sender.is_none_or(|account| account.is_empty()) {
            initial_state_gas = new_sender_state_gas(host.version());
        }
    }
    validate_intrinsic_gas(tx.gas_limit, intrinsic, initial_state_gas)?;
    validate_floor_gas(tx.gas_limit, floor_gas)?;
    validate_execution_gas_limit_cap(host.version(), tx.gas_limit, intrinsic, floor_gas)?;

    let charged = if tx.uses_token_fee() {
        let token_id = tx.fee_token_id.unwrap_or_default();
        deduct_token_fee(host, tx, caller, gas_price, token_id)?
    } else {
        deduct_eth_fee(host, tx, caller)?
    };
    warm_transaction_accounts(host, tx, caller)?;

    Ok(PreparedMorphTx {
        caller,
        gas_price,
        intrinsic,
        initial_state_gas,
        floor_gas,
        sender_nonce: charged.sender_nonce,
        l1_data_fee: charged.l1_data_fee,
        token_fee: charged.token_fee,
    })
}

/// Executes a prepared transaction and settles its gas.
fn execute(
    req: MorphTxRequest<'_, '_>,
    prepared: PreparedMorphTx,
) -> HandlerResult<TxResult<MorphEvmTypes>> {
    let PreparedMorphTx {
        caller,
        gas_price,
        intrinsic,
        initial_state_gas,
        floor_gas,
        sender_nonce,
        l1_data_fee,
        token_fee,
    } = prepared;
    let tx: &MorphTxEnv = req.tx.inner();
    let host: &mut MorphEvm<'_> = req.host;

    // Gas above the EIP-7825 cap can only pay for state gas. L1 messages are exempt from the cap:
    // their gas limit was bought on L1 and they cannot be split into smaller ones.
    let (execution_gas_limit, reservoir) = if tx.is_l1_msg() {
        (tx.gas_limit - intrinsic, 0)
    } else {
        initial_gas_and_reservoir(host.version(), tx.gas_limit, intrinsic, initial_state_gas)
    };
    let mut tx_gas =
        GasTracker::new_with_execution_gas_and_reservoir(execution_gas_limit, reservoir);

    let runtime_checkpoint = host.state().checkpoint();
    let (auth_out_of_gas, execution_refund) = apply_authorizations(host, tx, caller, &mut tx_gas)?;
    let frame = if auth_out_of_gas {
        halted_initial_frame(
            host,
            caller,
            sender_nonce,
            tx.kind,
            &tx.data,
            tx.value,
            &GasTracker::new_with_execution_gas_and_reservoir(execution_gas_limit, reservoir),
        )
    } else {
        prepare_initial_frame(
            host,
            caller,
            sender_nonce,
            tx.kind,
            &tx.data,
            tx.value,
            &mut tx_gas,
        )?
    };
    if frame.runtime_oog {
        // EIP-2780: a transaction that cannot pay for what it did before its first frame is
        // included and fails without any of it, delegations included. The fee and the nonce are
        // from before the checkpoint, so they stay.
        let features = host.version().features;
        host.state_mut().rollback(runtime_checkpoint, features);
    }
    let mut result =
        execute_initial_frame(host, frame, &mut tx_gas, execution_gas_limit, reservoir)?;

    if tx.is_l1_msg() {
        // L1 messages follow go-ethereum: no gas refund, so gas used is the gas consumed.
        result.gas.set_refunded(0);
        return settle(
            host,
            tx,
            caller,
            gas_price,
            initial_state_gas,
            floor_gas,
            result,
        );
    }

    let fee_refund = token_fee.map_or(0, |fee| fee.refund_counter);
    result.gas.record_refund(fee_refund);
    result
        .gas
        .record_refund(i64::try_from(execution_refund).unwrap_or(i64::MAX));
    let mut output = settle(
        host,
        tx,
        caller,
        gas_price,
        initial_state_gas,
        floor_gas,
        result,
    )?;

    let unused_gas = tx.gas_limit.saturating_sub(output.tx_gas_used());
    match token_fee {
        Some(fee) => reimburse_token_fee(host, caller, gas_price, unused_gas, fee)?,
        // A token-fee transaction that charged nothing (fee charging is disabled) has
        // nothing to reimburse or pay out, in either asset.
        None if tx.uses_token_fee() => {}
        None if host.feature(EvmFeatures::FEE_CHARGE) => {
            let refund = gas_price.saturating_mul(U256::from(unused_gas));
            host.state_mut().account(&caller)?.add_balance(refund);
            // Morph pays the whole fee to the fee recipient: there is no base fee burn.
            let beneficiary = host.block().beneficiary;
            let reward = gas_price
                .saturating_mul(U256::from(output.tx_gas_used()))
                .saturating_add(l1_data_fee);
            host.state_mut().account(&beneficiary)?.add_balance(reward);
        }
        None => {}
    }

    output.ext = MorphTxResultExt {
        l1_data_fee,
        token_fee_info: token_fee.map(|fee| fee.info),
    };
    Ok(output)
}

/// Finalizes gas accounting for the transaction.
fn settle(
    host: &mut MorphEvm<'_>,
    tx: &MorphTxEnv,
    caller: Address,
    gas_price: U256,
    initial_state_gas: u64,
    floor_gas: u64,
    result: MessageResult<MorphEvmTypes>,
) -> HandlerResult<TxResult<MorphEvmTypes>> {
    finalize_gas(
        host,
        GasSettlement {
            caller,
            gas_price,
            gas_limit: tx.gas_limit,
            floor_gas,
            initial_state_gas,
            result,
        },
    )
}

/// Validates the fields of a non-L1-message transaction that need no state.
fn validate_env(host: &MorphEvm<'_>, tx: &MorphTxEnv) -> HandlerResult<()> {
    let version = host.version();
    let basefee = host.block().basefee;
    let max_fee = U256::from(tx.gas_price);
    let priority_fee = U256::from(tx.gas_priority_fee.unwrap_or_default());
    let effective_gas_price = max_fee.min(basefee.saturating_add(priority_fee));

    // Legacy transactions are the only standard type that can omit the chain id.
    validate_chain_id(
        version,
        tx.chain_id,
        tx.tx_type == LEGACY_TX_TYPE || tx.is_morph_tx(),
    )?;
    validate_tx_gas_limit_cap(version, tx.gas_limit)?;

    match tx.tx_type {
        LEGACY_TX_TYPE | EIP2930_TX_TYPE => validate_gas_price(version, max_fee, basefee)?,
        EIP1559_TX_TYPE | MORPH_TX_TYPE_ID => {
            validate_priority_fee(version, max_fee, priority_fee)?;
            validate_gas_price(version, effective_gas_price, basefee)?;
        }
        EIP7702_TX_TYPE => {
            validate_priority_fee(version, max_fee, priority_fee)?;
            validate_gas_price(version, effective_gas_price, basefee)?;
            if tx.authorization_list.is_empty() {
                return Err(HandlerError::EmptyAuthorizationList);
            }
        }
        _ => {}
    }

    validate_block_gas_limit(version, tx.gas_limit, host.block().gas_limit)?;
    validate_create_initcode(version, tx.kind, &tx.data)?;
    validate_nonce_not_overflow(tx.nonce)?;

    if tx.is_morph_tx() {
        validate_morph_tx_authorization_list(host, tx)?;
    }

    Ok(())
}

/// Static EIP-7702 rules for MorphTx:
///
/// - V0/V1 must not carry an authorization list
/// - V2 with an empty list needs no extra checks (it behaves like V1)
/// - V2 with authorizations requires Prague (always true past Viridian,
///   asserted anyway) and a call target (no CREATE)
fn validate_morph_tx_authorization_list(host: &MorphEvm<'_>, tx: &MorphTxEnv) -> HandlerResult<()> {
    let version = tx.version.unwrap_or_default();

    if version < MORPH_TX_VERSION_2 {
        if !tx.authorization_list.is_empty() {
            return Err(MorphInvalidTransaction::AuthorizationListNotSupported { version }.into());
        }
        return Ok(());
    }

    // Enforce the Celadon hardfork gate for MorphTx V2 during real execution
    // (including V2 with an empty authorization list). When fee charging is
    // disabled (`eth_call` / `eth_estimateGas` simulation), preserve pre-Celadon
    // Prague simulation compatibility (matching morph-geth `transaction_args.go:234`).
    let hardfork = host.config_spec_id();
    if host.feature(EvmFeatures::FEE_CHARGE) && !hardfork.is_celadon() {
        return Err(MorphInvalidTransaction::Eip7702NotSupported.into());
    }

    if tx.authorization_list.is_empty() {
        return Ok(());
    }

    if !host.spec_id().enables(SpecId::PRAGUE) {
        return Err(MorphInvalidTransaction::Eip7702NotSupported.into());
    }
    if tx.kind.is_create() {
        return Err(MorphInvalidTransaction::AuthorizationListCreate.into());
    }

    Ok(())
}

/// Returns the intrinsic gas and calldata floor gas of `tx`.
fn intrinsic_gas(host: &MorphEvm<'_>, tx: &MorphTxEnv, caller: Address) -> (u64, u64) {
    let version = host.version();
    let (access_list_accounts, access_list_storage_keys) = access_list_counts(&tx.access_list);
    let (intrinsic, floor_gas) = intrinsic_and_floor_gas(
        version,
        caller,
        tx.kind,
        &tx.data,
        access_list_accounts,
        access_list_storage_keys,
        tx.value,
    );
    (
        intrinsic + eip7702_authorization_gas(version, tx.authorization_list.len()),
        floor_gas,
    )
}

/// Returns the state gas that the first transaction of a sender pays for the sender's own account,
/// if the sender pays its fee in tokens and holds nothing else (EIP-8037).
///
/// Ethereum has no such charge: a sender holds the ETH for its fee, so its account exists. Here the
/// nonce of that first transaction creates the account, which has to be paid for like any other.
/// That happens as soon as the transaction is included, whether it succeeds or not, so one that
/// cannot pay is invalid rather than failed.
pub fn new_sender_state_gas(version: &Version) -> u64 {
    if version.feature(EvmFeatures::EIP8037) {
        version.gas_params.new_account_state_gas()
    } else {
        0
    }
}

/// Rejects a sender that cannot send `tx`: a contract (EIP-3607) or the wrong nonce.
fn validate_sender(host: &mut MorphEvm<'_>, caller: Address, tx_nonce: u64) -> HandlerResult<()> {
    let eip3607 = host.feature(EvmFeatures::EIP3607);
    let nonce_check = host.feature(EvmFeatures::NONCE_CHECK);
    let mut sender = host.state_mut().account(&caller)?;

    if eip3607 && !sender.is_empty_code_hash() {
        let code = sender.load_code()?;
        if !code.is_empty() && !code.is_eip7702() {
            return Err(HandlerError::RejectCallerWithCode);
        }
    }
    if nonce_check && sender.nonce() != tx_nonce {
        return Err(HandlerError::InvalidNonce {
            expected: sender.nonce(),
            got: tx_nonce,
        });
    }
    Ok(())
}

/// Bumps the sender's nonce, returning its previous value.
fn bump_sender_nonce(host: &mut MorphEvm<'_>, caller: Address) -> HandlerResult<u64> {
    let mut sender = host.state_mut().account(&caller)?;
    let nonce = sender.nonce();
    sender.bump_nonce();
    Ok(nonce)
}

/// Warms what EIP-2929/2930/3651 start a transaction with, as `StateDB.Prepare` does.
///
/// This must run after the fee deduction: the deduction's own warmth has been dropped by then
/// (see [`cool_loaded_state`]) and these accounts are warm regardless of it.
fn warm_transaction_accounts(
    host: &mut MorphEvm<'_>,
    tx: &MorphTxEnv,
    caller: Address,
) -> HandlerResult<()> {
    host.state_mut().account(&caller)?.warm();
    warm_base_accounts(host, tx.kind);
    warm_access_list(host, &tx.access_list);
    Ok(())
}

/// Applies the transaction's EIP-7702 authorization list. Returns whether `tx_gas` ran out, and
/// the gas to refund.
///
/// A `0x04` transaction and a MorphTx V2 go through the same routine, with the same gas
/// accounting. The list is empty for every other transaction.
///
/// Until EIP-2780 the intrinsic gas covers the worst case of every authorization, and part of it
/// is refunded. With it, each authorization pays for what it changes just before it is applied.
/// The list stops at the first one `tx_gas` cannot pay for, and the caller has to roll back those
/// already applied.
fn apply_authorizations(
    host: &mut MorphEvm<'_>,
    tx: &MorphTxEnv,
    caller: Address,
    tx_gas: &mut GasTracker,
) -> HandlerResult<(bool, u64)> {
    if tx.authorization_list.is_empty() {
        return Ok((false, 0));
    }
    let chain_id = host.version().chain_id;
    if host.feature(EvmFeatures::EIP2780) {
        // The write to the account that receives the value is already paid for, as is that to the
        // caller. Only a simulation can combine authorizations with a creation, which has no such
        // account.
        let recipient = tx.kind.to().copied().unwrap_or(caller);
        let mut charges =
            RuntimeAuthCharges::new(host.version(), tx_gas, caller, recipient, tx.value);
        let out_of_gas = apply_auth_list(host, chain_id, &tx.authorization_list, &mut charges)?;
        return Ok((out_of_gas, 0));
    }
    let mut refunds = AuthRefunds::new(host.version());
    apply_auth_list(host, chain_id, &tx.authorization_list, &mut refunds)?;
    Ok((false, refunds.execution_refund))
}

/// The fee a transaction was charged during [`prepare`].
struct ChargedFee {
    l1_data_fee: U256,
    token_fee: Option<AppliedTokenFee>,
    sender_nonce: u64,
}

/// Whether the transaction is an RPC simulation of an unsigned call that carries no encoding.
///
/// Upstream `eth_simulateV1` executes each call in an empty `WithEncoded` envelope and treats
/// that as carrying no L1 cost on an L2 (`simulate::execute_transactions`). Morph's post-Curie
/// formula still charges a commit fee for zero bytes, so such calls are priced at zero L1 fee
/// here. `MorphBlockExecutor` gives `validation: true` simulations a placeholder-signature
/// encoding, so only `validation: false` simulations reach the handler unencoded.
///
/// EIP-3607 is never disabled during consensus execution, where every transaction carries its
/// signed encoding, so a missing encoding there is still priced by the formula instead of
/// silently becoming free.
#[inline]
fn is_unencoded_rpc_simulation(host: &MorphEvm<'_>, tx: &MorphTxEnv) -> bool {
    !host.feature(EvmFeatures::EIP3607)
        && tx.rlp_bytes.as_ref().is_none_or(|bytes| bytes.is_empty())
}

/// Reads `slot` of `address` without warming or journaling either.
///
/// go-ethereum's `StateDB.GetState` loads the account before it reads one of its slots, so an
/// execution witness built from what a block read carries the account together with its
/// storage. evm2's untracked slot read caches only the slot, and reth builds
/// `debug_executionWitness` from the accounts the execution cached, so the protocol's own reads
/// (the L1 gas price oracle, the token registry, a slot-mode fee token) would otherwise be left
/// out of the witness. The account is resolved through the same untracked path, which leaves
/// warmth and the journal untouched, so gas accounting does not change.
pub(crate) fn storage_slot_untracked_with_account(
    state: &mut State<'_>,
    address: &Address,
    slot: &Word,
) -> DbResult<Word> {
    state.account_info_untracked(address)?;
    state.storage_slot_untracked(address, slot)
}

/// Fetches the L1 data fee parameters for this transaction and prices it.
///
/// Must NOT use a per-block cache because the oracle can be updated by a regular transaction
/// (from the external gas-oracle service) within the same block. Subsequent user txs must see
/// the updated fee parameters, matching go-ethereum's per-tx `L1BlockInfo` read.
fn l1_data_fee(host: &mut MorphEvm<'_>, tx: &MorphTxEnv) -> HandlerResult<U256> {
    if is_unencoded_rpc_simulation(host, tx) {
        return Ok(U256::ZERO);
    }
    let hardfork = host.config_spec_id();
    let state = host.state_mut();
    let l1_block_info = L1BlockInfo::try_fetch_with(
        |slot| storage_slot_untracked_with_account(state, &L1_GAS_PRICE_ORACLE_ADDRESS, &slot),
        hardfork,
    )?;
    let rlp_bytes = tx.rlp_bytes.as_ref().map(Bytes::as_ref).unwrap_or_default();
    Ok(l1_block_info.calculate_tx_l1_cost(rlp_bytes, hardfork))
}

/// Validates the caller and deducts ETH-based gas fees, including the L1 data fee.
fn deduct_eth_fee(
    host: &mut MorphEvm<'_>,
    tx: &MorphTxEnv,
    caller: Address,
) -> HandlerResult<ChargedFee> {
    let fee_charge = host.feature(EvmFeatures::FEE_CHARGE);
    let l1_data_fee = if fee_charge {
        l1_data_fee(host, tx)?
    } else {
        U256::ZERO
    };
    validate_sender(host, caller, tx.nonce)?;

    let basefee = host.block().basefee.saturating_to::<u128>();
    let balance_check = host.feature(EvmFeatures::BALANCE_CHECK);

    let mut sender = host.state_mut().account(&caller)?;
    let new_balance = calculate_caller_fee_with_l1_cost(
        sender.balance(),
        tx,
        basefee,
        l1_data_fee,
        fee_charge,
        balance_check,
    )?;
    sender.set_balance(new_balance);
    let sender_nonce = sender.nonce();
    sender.bump_nonce();

    Ok(ChargedFee {
        l1_data_fee,
        token_fee: None,
        sender_nonce,
    })
}

/// Validates the caller and deducts token-based gas fees.
///
/// This handles gas payment using ERC20 tokens instead of ETH.
///
/// The token's `Transfer` log is the first of the receipt. That of the ETH the transaction carries
/// (EIP-7708) follows it, because the transaction starts after it has paid.
fn deduct_token_fee(
    host: &mut MorphEvm<'_>,
    tx: &MorphTxEnv,
    caller: Address,
    gas_price: U256,
    token_id: u16,
) -> HandlerResult<ChargedFee> {
    // Token ID 0 means ETH — routed through deduct_eth_fee instead.
    if token_id == 0 {
        return Err(MorphInvalidTransaction::TokenIdZeroNotSupported.into());
    }

    // Validate account nonce and code (EIP-3607) BEFORE any state mutations.
    validate_sender(host, caller, tx.nonce)?;

    let fee_charge = host.feature(EvmFeatures::FEE_CHARGE);

    // Real transactions must cover the transferred ETH value before token metadata is loaded.
    // Simulations retain the existing value-check behavior and only add token eligibility.
    if fee_charge && !tx.value.is_zero() {
        let balance = host.state_mut().account(&caller)?.balance();
        if balance < tx.value {
            return Err(HandlerError::InsufficientFunds {
                fee: tx.value,
                balance,
            });
        }
    }

    let state = host.state_mut();
    let token_registry_entry = TokenRegistryEntry::load_with(
        |address, slot| storage_slot_untracked_with_account(state, &address, &slot),
        token_id,
    )?
    .ok_or(MorphInvalidTransaction::TokenNotRegistered(token_id))?
    .ensure_usable(token_id)?;

    // Simulations validate token eligibility but skip balance lookup and fee deduction.
    if !fee_charge {
        let sender_nonce = bump_sender_nonce(host, caller)?;
        return Ok(ChargedFee {
            l1_data_fee: U256::ZERO,
            token_fee: None,
            sender_nonce,
        });
    }

    let token_fee_info = load_token_fee_info(host, token_registry_entry, caller)?;

    let beneficiary = host.block().beneficiary;
    let fee_limit_from_tx = tx.fee_limit.unwrap_or_default();

    // Get RLP-encoded transaction bytes for L1 fee calculation
    let l1_data_fee = l1_data_fee(host, tx)?;

    // Calculate L2 gas fee using effective_gas_price (= min(gasTipCap + baseFee, gasFeeCap)),
    // matching go-ethereum's buyAltTokenGas() which uses st.gasPrice (effective gas price).
    // Using the max fee would overcharge when tip + basefee < feeCap.
    let l2_gas_fee = U256::from(tx.gas_limit).saturating_mul(gas_price);

    // Total fee in ETH
    let total_eth_fee = l2_gas_fee.saturating_add(l1_data_fee);

    // Calculate token amount required for total fee. The credit is the part of
    // one token unit the rounding-up overcharged; from Celadon on the refund
    // hands it back (see `reimburse_token_fee`).
    let (token_amount_required, rounding_credit) =
        token_fee_info.eth_to_token_amount_with_credit(total_eth_fee);

    let fee_limit = token_fee_info.effective_fee_limit(fee_limit_from_tx);

    // Check if caller has sufficient token balance
    if fee_limit < token_amount_required {
        return Err(MorphInvalidTransaction::InsufficientTokenBalance {
            required: token_amount_required,
            available: fee_limit,
        }
        .into());
    }

    let mut refund_counter = 0;
    if token_amount_required.is_zero() {
        // Geth skips both transfer modes for a zero fee. Nonce and fee bookkeeping below
        // still need their normal per-transaction updates.
    } else if let Some(balance_slot) = token_fee_info.balance_slot {
        // Transfer with token slot.
        transfer_erc20_with_slot(
            host,
            caller,
            beneficiary,
            token_fee_info.token_address,
            token_amount_required,
            balance_slot,
        )?;
    } else {
        // Transfer with evm call (from=caller, balance known from token registry).
        refund_counter = transfer_erc20_with_evm(
            host,
            caller,
            beneficiary,
            token_fee_info.token_address,
            token_amount_required,
            Some(token_fee_info.balance),
        )?;
    }

    // Everything the deduction touched stays, but none of its access metadata may reach
    // the main transaction. A zero fee still ran `balanceOf`, which warmed the token.
    cool_loaded_state(host.state_mut());
    if host.feature(EvmFeatures::EIP8037) {
        mark_unmetered_fee_created_slots(host.state_mut())?;
    }

    let sender_nonce = bump_sender_nonce(host, caller)?;

    Ok(ChargedFee {
        l1_data_fee,
        token_fee: Some(AppliedTokenFee {
            token_id,
            info: token_fee_info,
            rounding_credit,
            refund_counter,
        }),
        sender_nonce,
    })
}

/// Drops the access metadata a fee deduction left behind, keeping its state writes.
///
/// go-ethereum's `StateDB.Prepare` rebuilds the access list and resets transient storage after
/// the deduction, before the main transaction (core/state/statedb.go:1066). The equivalent
/// here is to mark everything cold and clear transient storage: the slots' `original` values
/// are untouched, so the EIP-2200 metering of a main-frame SSTORE still sees the slot's
/// pre-transaction value and its gas stays equal to go-ethereum's.
///
/// Transient storage can only belong to accounts a frame ran in, and those are all loaded.
fn cool_loaded_state(state: &mut State<'_>) {
    let loaded: Vec<(Address, Vec<Word>)> = state
        .loaded_accounts()
        .map(|(address, slots)| (*address, slots.copied().collect()))
        .collect();

    for (address, slots) in loaded {
        state.set_account_warm(&address, false);
        for slot in slots {
            state.set_storage_warm(&address, slot, false);
        }
        state.take_transient_storage(&address);
    }
}

/// Derives the transient-storage key on [`FEE_CREATED_SLOT_SENTINEL`] for `(address, slot)`.
#[inline]
pub(crate) fn fee_created_slot_marker_key(address: &Address, slot: &Word) -> Word {
    let mut buf = [0u8; 52];
    buf[..20].copy_from_slice(address.as_slice());
    buf[20..].copy_from_slice(&slot.to_be_bytes::<32>());
    Word::from_be_bytes(alloy_primitives::keccak256(buf).0)
}

/// Records a one-time transient marker for every storage slot that pre-transaction fee deduction
/// transitioned from `0` to a non-zero value without charging EIP-8037 state gas.
fn mark_unmetered_fee_created_slots(state: &mut State<'_>) -> DbResult<()> {
    let loaded: Vec<(Address, Vec<Word>)> = state
        .loaded_accounts()
        .map(|(address, slots)| (*address, slots.copied().collect()))
        .collect();

    let mut markers = Vec::new();
    for (address, slots) in loaded {
        for slot in slots {
            let handle = state.storage_slot(&address, slot)?;
            if handle.original().is_zero() && !handle.current().is_zero() {
                markers.push(fee_created_slot_marker_key(&address, &slot));
            }
        }
    }
    for marker in markers {
        state.tstore(&FEE_CREATED_SLOT_SENTINEL, &marker, &Word::ONE);
    }
    Ok(())
}

/// Reimburse unused gas fees in ERC20 tokens.
///
/// Uses the exchange rate (`price_ratio`/`scale`) cached from the deduction phase
/// (matching go-ethereum's `st.feeRate`/`st.tokenScale`), while reloading the live
/// `(token_address, balance_slot)` routing target from `L2TokenRegistry` so mid-transaction
/// registry updates match go-ethereum's `refundGas()` (`[MR-03]`).
fn reimburse_token_fee(
    host: &mut MorphEvm<'_>,
    caller: Address,
    gas_price: U256,
    unused_gas: u64,
    fee: AppliedTokenFee,
) -> HandlerResult<()> {
    let beneficiary = host.block().beneficiary;
    let hardfork = host.config_spec_id();
    let AppliedTokenFee {
        token_id,
        info,
        rounding_credit,
        ..
    } = fee;

    let reimburse_eth = gas_price.saturating_mul(U256::from(unused_gas));
    if reimburse_eth.is_zero() {
        return Ok(());
    }

    // From Celadon on, add back the numerator the deduction's rounding-up
    // overcharged and round down, so the caller ends up paying `ceil` of the
    // net fee. Before Celadon both halves round up independently, which
    // under-collects; that is mainnet's history and must stay bit-identical.
    // Matches go-ethereum's `refundGas` gate on `IsCeladon`.
    let token_amount_required = if hardfork.is_celadon() {
        info.eth_to_token_amount_floor(reimburse_eth, rounding_credit)
    } else {
        info.eth_to_token_amount(reimburse_eth)
    };

    // Rounding down can land on zero, which the ceiling never did for a
    // non-zero `reimburse_eth`. go-ethereum's `TransferAltTokenHybrid`
    // returns early on a zero amount: no `Transfer(.., 0)` log on the
    // call path, and no slot writes on the direct-slot path.
    if token_amount_required.is_zero() {
        return Ok(());
    }

    // Reload the live `(token_address, balance_slot)` from `L2TokenRegistry` without
    // re-checking `is_active` (matching go-ethereum's `fees.GetTokenInfo` inside `refundGas`).
    let state = host.state_mut();
    let Some((live_token_address, live_balance_slot)) =
        TokenRegistryEntry::load_transfer_target_with(
            |address, slot| storage_slot_untracked_with_account(state, &address, &slot),
            token_id,
        )?
    else {
        return Ok(());
    };

    // Attempt token refund. Matches go-ethereum's refundGas() which silently logs
    // and continues on failure: "Continue execution even if refund fails - refund
    // should not cause transaction to fail" (state_transition.go:698).
    let refund_result = if let Some(balance_slot) = live_balance_slot {
        transfer_erc20_with_slot(
            host,
            beneficiary,
            caller,
            live_token_address,
            token_amount_required,
            balance_slot,
        )
    } else {
        // Deduction markers only apply during user execution. Drop them before calling the
        // token because nested calls (e.g. a proxy's DELEGATECALL) do not inherit `fee_frame`.
        if host.feature(EvmFeatures::EIP8037) {
            host.state_mut()
                .take_transient_storage(&FEE_CREATED_SLOT_SENTINEL);
        }
        transfer_erc20_with_evm(
            host,
            beneficiary,
            caller,
            live_token_address,
            token_amount_required,
            None,
        )
        .map(|_| ())
    };

    if let Err(err) = refund_result {
        // A contract may reject a refund, but unavailable state is not a verdict
        // about the contract, so it must reach the executor.
        if matches!(err, HandlerError::Database(_) | HandlerError::Fatal(_)) {
            return Err(err);
        }
        tracing::error!(
            target: "morph::evm",
            token = %live_token_address,
            %err,
            "failed to refund alt token gas, continuing execution"
        );
    }

    Ok(())
}

/// Performs an ERC20 balance transfer by directly reading and writing the token contract storage
/// using the known `balance` mapping base slot.
///
/// The token is touched ahead of the checkpoint, so that it stays among the transaction's state
/// changes even for a self-transfer that writes no slot, as go-ethereum's `SetState` still marks
/// it dirty. A failure undoes the balance writes; the token stays touched.
fn transfer_erc20_with_slot(
    host: &mut MorphEvm<'_>,
    from: Address,
    to: Address,
    token: Address,
    token_amount: U256,
    token_balance_slot: U256,
) -> HandlerResult<()> {
    host.state_mut().account(&token)?.touch();

    let features = host.version().features;
    let checkpoint = host.state().checkpoint();
    let result = write_erc20_balances(
        host.state_mut(),
        from,
        to,
        token,
        token_amount,
        token_balance_slot,
    );
    if result.is_err() {
        host.state_mut().rollback(checkpoint, features);
    }
    result
}

fn write_erc20_balances(
    state: &mut State<'_>,
    from: Address,
    to: Address,
    token: Address,
    token_amount: U256,
    token_balance_slot: U256,
) -> HandlerResult<()> {
    // Sub amount (checked: reject if insufficient, matching go-ethereum's
    // changeAltTokenBalanceByState which returns an error on underflow)
    let from_storage_slot = compute_mapping_slot_for_address(token_balance_slot, from);
    let from_balance = state.storage_slot(&token, from_storage_slot)?.current();
    let new_from_balance = from_balance.checked_sub(token_amount).ok_or(
        MorphInvalidTransaction::InsufficientTokenBalance {
            required: token_amount,
            available: from_balance,
        },
    )?;

    // Self-transfers are a no-op after the balance check above.
    let to_storage_slot = compute_mapping_slot_for_address(token_balance_slot, to);
    if from_storage_slot == to_storage_slot {
        return Ok(());
    }

    // Add amount (checked: unlike go-ethereum's unbounded big.Int Add,
    // we reject on overflow to maintain token conservation)
    let to_balance = state.storage_slot(&token, to_storage_slot)?.current();
    let new_to_balance = to_balance.checked_add(token_amount).ok_or_else(|| {
        MorphInvalidTransaction::TokenTransferFailed {
            reason: "recipient token balance overflow".into(),
        }
    })?;

    state
        .storage_slot(&token, from_storage_slot)?
        .set(new_from_balance);
    state
        .storage_slot(&token, to_storage_slot)?
        .set(new_to_balance);
    Ok(())
}

/// Loads internal-call code without changing the account's access-list temperature.
/// Geth's direct Call/StaticCall resolve code without executing a CALL opcode.
fn internal_call_code(host: &mut MorphEvm<'_>, address: Address) -> HandlerResult<Bytecode> {
    Ok(host.state_mut().account(&address)?.load_code()?)
}

/// Executes a fee-token frame while retaining the outer transaction's ORIGIN/GASPRICE.
/// The frame owns its VM checkpoint; a successful call is not rolled back merely
/// because the token's return value or balance delta fails a later business check.
fn evm_call(
    host: &mut MorphEvm<'_>,
    caller: Address,
    target: Address,
    calldata: Bytes,
    is_static: bool,
) -> HandlerResult<MessageResult<MorphEvmTypes>> {
    let mut code = internal_call_code(host, target)?;
    let mut code_address = target;
    if let Some(delegate) = code.eip7702_address() {
        code = internal_call_code(host, delegate)?;
        code_address = delegate;
    }

    let reservoir = if !is_static && host.feature(EvmFeatures::EIP8037) {
        EVM_CALL_STATE_GAS_RESERVOIR
    } else {
        0
    };

    let mut message: Message<MorphEvmTypes> = MessageExt {
        kind: if is_static {
            MessageKind::StaticCall
        } else {
            MessageKind::Call
        },
        depth: host.initial_call_depth(),
        gas_limit: EVM_CALL_GAS_LIMIT,
        reservoir,
        destination: target,
        call_target: target,
        caller,
        input: calldata.into(),
        // A zero transfer also performs geth StaticCall's legacy account touch.
        value: U256::ZERO,
        code,
        code_address,
        caller_is_static: false,
        salt: B256::ZERO,
        ext: MorphMessageExt { fee_frame: true },
        _non_exhaustive: (),
    };
    Ok(host.execute_message(&mut message)?)
}

/// Queries the token using a genuine static frame, as geth's StaticCall does.
/// Successful reads retain access-list warming; writes and malformed results fail.
pub(crate) fn evm_call_balance_of(
    host: &mut MorphEvm<'_>,
    token: Address,
    account: Address,
) -> HandlerResult<U256> {
    let result = evm_call(
        host,
        account,
        token,
        encode_balance_of_calldata(account),
        true,
    )?;
    if !result.stop.is_success() || result.output.len() < 32 {
        return Err(MorphInvalidTransaction::TokenBalanceQueryFailed.into());
    }
    Ok(U256::from_be_slice(&result.output[..32]))
}

/// Resolves the caller's fee-token balance against the **executing** EVM.
///
/// go-ethereum reads it through `st.evm` (`GetAltTokenBalanceHybrid`, core/token_gas.go:43),
/// so the `balanceOf` call sees the real block context, the real chain config and the user as
/// `msg.sender`.
fn load_token_fee_info(
    host: &mut MorphEvm<'_>,
    entry: TokenRegistryEntry,
    caller: Address,
) -> HandlerResult<TokenFeeInfo> {
    let balance = match entry.balance_slot() {
        // Slot mode is a plain storage read with no environment to get wrong. It must not
        // go through the journaled accessors: a tracked load would warm a slot that the fee
        // deduction below is careful to leave cold.
        Some(slot) => {
            let state = host.state_mut();
            read_balance_from_storage(
                |address, slot| storage_slot_untracked_with_account(state, &address, &slot),
                entry.token_address(),
                caller,
                slot,
            )?
        }
        None => evm_call_balance_of(host, entry.token_address(), caller)?,
    };
    Ok(entry.into_fee_info(caller, balance))
}

/// Matches go-ethereum's `transferAltTokenByEVM` validation:
/// 1. Checks EVM call succeeded (no revert)
/// 2. Validates ABI-decoded bool return value (supports old tokens with no return data)
/// 3. Verifies sender balance changed by the expected amount
///
/// `from_balance_before` is the sender's balance before the transfer. If `None`,
/// the balance is queried via EVM call (matching go-eth's nil `userBalanceBefore`).
/// Returns the signed refund counter for successful transfers; the deduction phase
/// carries it into transaction gas accounting, while reimbursement ignores it.
fn transfer_erc20_with_evm(
    host: &mut MorphEvm<'_>,
    from: Address,
    to: Address,
    token_address: Address,
    token_amount: U256,
    from_balance_before: Option<U256>,
) -> HandlerResult<i64> {
    if token_amount.is_zero() {
        return Ok(0);
    }
    // Read sender balance before transfer if not provided.
    let from_balance_before = match from_balance_before {
        Some(balance) => balance,
        None => evm_call_balance_of(host, token_address, from)?,
    };

    // Geth checks affordability before executing the token contract.
    let expected_balance = from_balance_before
        .checked_sub(token_amount)
        .ok_or_else(|| MorphInvalidTransaction::TokenTransferFailed {
            reason: format!(
                "sender balance {from_balance_before} less than token amount {token_amount}"
            ),
        })?;

    let calldata = build_transfer_calldata(to, token_amount);
    let result = evm_call(host, from, token_address, calldata, false)?;

    if !result.stop.is_success() {
        return Err(MorphInvalidTransaction::TokenTransferFailed {
            reason: format!("{:?}", result.stop),
        }
        .into());
    }

    // Validate ABI bool return value, matching go-ethereum behavior:
    // - No return data: accepted (old tokens that don't return bool)
    // - 32+ bytes with last byte == 1: accepted (standard ERC20)
    // - Otherwise: rejected
    let output = &result.output;
    if !output.is_empty() && (output.len() < 32 || output[31] != 1) {
        return Err(MorphInvalidTransaction::TokenTransferFailed {
            reason: "alt token transfer returned failure".to_string(),
        }
        .into());
    }

    // Verify sender balance changed by the expected amount, matching go-ethereum.
    let from_balance_after = evm_call_balance_of(host, token_address, from)?;

    // Verify sender balance decreased by exactly the transfer amount.
    // Matches go-ethereum's transferAltTokenByEVM which always checks this,
    // even for self-transfers (from == to), where it would fail because the
    // net balance change is zero but the expected decrease is `token_amount`.
    if from_balance_after != expected_balance {
        return Err(MorphInvalidTransaction::TokenTransferFailed {
            reason: format!(
                "sender balance mismatch: expected {expected_balance}, got {from_balance_after}"
            ),
        }
        .into());
    }

    Ok(result.gas.refunded())
}

/// Build the calldata for ERC20 `transfer(address,uint256)` call.
///
/// Method selector: `0xa9059cbb`
#[inline]
fn build_transfer_calldata(to: Address, token_amount: U256) -> Bytes {
    let method_id = [0xa9u8, 0x05, 0x9c, 0xbb];
    // Encode calldata: method_id + padded to address + amount
    let mut calldata = Vec::with_capacity(68);
    calldata.extend_from_slice(&method_id);
    let mut address_bytes = [0u8; 32];
    address_bytes[12..32].copy_from_slice(to.as_slice());
    calldata.extend_from_slice(&address_bytes);
    calldata.extend_from_slice(&token_amount.to_be_bytes::<32>());
    Bytes::from(calldata)
}

/// Calculate the new balance after deducting L2 fees and L1 data fee.
///
/// # Returns
/// The new balance after deducting all fees, or an error if balance is insufficient.
fn calculate_caller_fee_with_l1_cost(
    balance: U256,
    tx: &MorphTxEnv,
    basefee: u128,
    l1_data_fee: U256,
    fee_charge: bool,
    balance_check: bool,
) -> HandlerResult<U256> {
    // Simulation paths must not consume the caller balance.
    if !fee_charge {
        return Ok(balance);
    }

    // Validate balance against max possible spending using max_fee_per_gas (not effective_gas_price).
    // go-eth's buyGas() checks: balance >= gasFeeCap * gas + value + l1DataFee.
    // This ensures the sender can afford the worst-case gas cost before deducting the actual cost.
    if balance_check {
        let max_gas_spending = (tx.gas_limit as u128)
            .checked_mul(tx.gas_price)
            .map(U256::from)
            .ok_or(MorphInvalidTransaction::OverflowPaymentInTransaction)?;
        let max_spending = max_gas_spending
            .checked_add(tx.value)
            .and_then(|v| v.checked_add(l1_data_fee))
            .ok_or(MorphInvalidTransaction::OverflowPaymentInTransaction)?;
        if balance < max_spending {
            return Err(HandlerError::InsufficientFunds {
                fee: max_spending,
                balance,
            });
        }
    }

    // Deduct using effective_gas_price (not max_fee_per_gas).
    // go-eth's buyGas(): SubBalance(from, gasPrice * gas + l1DataFee)
    let gas_balance_spending = (tx.gas_limit as u128)
        .checked_mul(tx.effective_gas_price_at(basefee))
        .map(U256::from)
        .ok_or(MorphInvalidTransaction::OverflowPaymentInTransaction)?;
    let total_fee_deduction = gas_balance_spending.saturating_add(l1_data_fee);

    let mut new_balance = balance.saturating_sub(total_fee_deduction);

    if !balance_check {
        // Make sure the caller's balance is at least the value of the transaction.
        new_balance = new_balance.max(tx.value);
    }

    Ok(new_balance)
}

#[cfg(test)]
mod refund_rounding_tests;
#[cfg(test)]
mod tests;
