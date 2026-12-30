//! Alt-token refund rounding, gated on Celadon.
//!
//! Uses the registry's direct-slot path so the arithmetic is the only variable;
//! the call path routes the same `token_amount_required` through an ERC20
//! `transfer`, which [`tests`](super::tests) already covers.

use super::*;
use crate::{
    L2_TOKEN_REGISTRY_ADDRESS, MorphBlockEnv, TokenFeeInfo, compute_mapping_slot,
    evm::{morph_evm, morph_evm_env},
};
use alloy_consensus::transaction::Recovered;
use alloy_primitives::{TxKind, address};
use evm2::evm::{AccountInfo, InMemoryDB};

const CALLER: Address = address!("1000000000000000000000000000000000000001");
const BENEFICIARY: Address = address!("2000000000000000000000000000000000000002");
const TOKEN: Address = address!("3000000000000000000000000000000000000003");
const BALANCE_SLOT: U256 = U256::from_limbs([7, 0, 0, 0]);
/// A `price_ratio` of 3 against a `scale` of 1 makes two of every three wei
/// an inexact conversion, which is what the two roundings disagree about.
const PRICE_RATIO: u64 = 3;
const FEE_TOKEN_ID: u16 = 1;
const VAULT_BALANCE: u64 = 1_000_000;
const STARTING_BALANCE: u64 = 1_000_000;

fn slot_of(account: Address) -> U256 {
    compute_mapping_slot_for_address(BALANCE_SLOT, account)
}

fn token_balance(evm: &mut MorphEvm<'_>, account: Address) -> U256 {
    evm.state_mut()
        .storage_slot_untracked(&TOKEN, &slot_of(account))
        .expect("read token balance")
}

fn ceil_to_token(eth_amount: u64) -> U256 {
    TokenFeeInfo {
        price_ratio: U256::from(PRICE_RATIO),
        scale: U256::from(1u64),
        ..Default::default()
    }
    .eth_to_token_amount(U256::from(eth_amount))
}

fn block() -> MorphBlockEnv {
    MorphBlockEnv {
        beneficiary: BENEFICIARY,
        basefee: U256::ZERO,
        gas_limit: U256::from(30_000_000),
        ..Default::default()
    }
}

// -------------------------------------------------------------------------
// Whole-transaction coverage: deduction, call, refund
// -------------------------------------------------------------------------

/// Registers the fee token in the L2TokenRegistry on the direct-slot path.
///
/// `balanceSlot` is stored one-based, so zero there means "call mode".
fn register_slot_mode_token(db: &mut InMemoryDB) {
    // The registry is a predeploy, so it always exists in state.
    db.insert_account_info(
        &L2_TOKEN_REGISTRY_ADDRESS,
        AccountInfo::default().with_nonce(1),
    );
    let mut token_id_bytes = [0u8; 32];
    token_id_bytes[30..32].copy_from_slice(&FEE_TOKEN_ID.to_be_bytes());
    let base = compute_mapping_slot(U256::from(151), &token_id_bytes);

    let mut put = |slot: U256, value: U256| {
        db.insert_account_storage(&L2_TOKEN_REGISTRY_ADDRESS, &slot, &value);
    };
    put(base, U256::from_be_bytes(TOKEN.into_word().0));
    put(base + U256::from(1), BALANCE_SLOT + U256::from(1));
    let mut status = [0u8; 32];
    status[30] = 18; // decimals
    status[31] = 1; // isActive
    put(base + U256::from(2), U256::from_be_bytes(status));
    put(base + U256::from(3), U256::from(1u64)); // scale
    put(
        compute_mapping_slot(U256::from(153), &token_id_bytes),
        U256::from(PRICE_RATIO),
    );
}

/// A funded caller with the fee token registered on the direct-slot path.
fn slot_mode_evm(spec: MorphHardfork) -> MorphEvm<'static> {
    let mut db = InMemoryDB::default();
    // Not empty, so that EIP-161 keeps the touched token when the transaction commits.
    db.insert_account_info(&TOKEN, AccountInfo::default().with_nonce(1));
    db.insert_account_info(&CALLER, AccountInfo::default());
    register_slot_mode_token(&mut db);
    db.insert_account_storage(&TOKEN, &slot_of(CALLER), &U256::from(STARTING_BALANCE));
    db.insert_account_storage(&TOKEN, &slot_of(BENEFICIARY), &U256::ZERO);

    morph_evm(db, morph_evm_env(spec, 1, 30_000_000, block()))
}

/// `calldata_len` bytes of non-zero calldata shift the transaction's gas
/// cost, which is what moves `gas_used` through its remainders modulo
/// `PRICE_RATIO`.
fn fee_tx(gas_limit: u64, calldata_len: usize) -> MorphTxEnv {
    MorphTxEnv {
        tx_type: MORPH_TX_TYPE_ID,
        kind: TxKind::Call(Address::repeat_byte(0x0e)),
        gas_limit,
        gas_price: 1,
        data: Bytes::from(vec![0x01; calldata_len]),
        fee_token_id: Some(FEE_TOKEN_ID),
        ..Default::default()
    }
}

/// Runs a whole token-fee transaction and reports
/// `(net token spend, gas used)`.
fn net_token_spend(spec: MorphHardfork, gas_limit: u64, calldata_len: usize) -> (U256, u64) {
    let mut evm = slot_mode_evm(spec);
    let tx = Recovered::new_unchecked(fee_tx(gas_limit, calldata_len), CALLER);
    let result = evm
        .transact(&tx)
        .expect("token-fee MorphTx must execute")
        .commit();
    assert!(result.status, "expected success, got {result:?}");

    (
        U256::from(STARTING_BALANCE) - token_balance(&mut evm, CALLER),
        result.tx_gas_used(),
    )
}

/// The deduction must hand the refund the numerator its rounding-up
/// overcharged.
///
/// Asserted directly, because whether the credit changes the refunded amount
/// depends on how prepaid and remaining gas land modulo `PRICE_RATIO` — an
/// end-to-end assertion alone passes with the credit stuck at zero.
#[test]
fn deduction_records_the_rounding_credit_for_the_refund() {
    for (gas_limit, want_credit) in [(99_999u64, 0u64), (100_000, 2), (100_001, 1)] {
        let mut evm = slot_mode_evm(MorphHardfork::Celadon);
        let tx = fee_tx(gas_limit, 0);
        let chain_id = evm.version().chain_id;
        *evm.tx_env_mut() = TxEnvExt {
            origin: CALLER,
            gas_price: U256::from(1),
            chain_id: U256::from(chain_id),
            ..TxEnvExt::default()
        };
        let charged = deduct_token_fee(&mut evm, &tx, CALLER, U256::from(1), FEE_TOKEN_ID)
            .unwrap_or_else(|err| panic!("deduction must succeed: {err}"));

        // The prepaid fee is `gas_limit` at price 1, so the credit is what
        // rounding `gas_limit / PRICE_RATIO` up left unused.
        assert_eq!(
            charged.token_fee.unwrap().rounding_credit,
            U256::from(want_credit),
            "gas_limit {gas_limit}"
        );
    }
}

/// From Celadon on, deduction and refund together charge exactly
/// `ceil(net ETH fee)` in token units, whatever the prepaid amount rounded to.
///
/// The sweep covers every remainder `gas_used` and the prepaid amount can
/// have modulo `PRICE_RATIO`; the credit only changes the refund for some of
/// those combinations, and the final assertion holds the sweep to covering
/// them.
#[test]
fn celadon_charges_the_ceiling_of_the_net_fee_end_to_end() {
    let mut seen_remainders = [false; PRICE_RATIO as usize];
    for calldata_len in 0..PRICE_RATIO as usize {
        for gas_limit in 100_000u64..100_000 + PRICE_RATIO {
            let (spent, gas_used) =
                net_token_spend(MorphHardfork::Celadon, gas_limit, calldata_len);
            assert_eq!(
                spent,
                ceil_to_token(gas_used),
                "gas_limit {gas_limit}, calldata_len {calldata_len}, gas_used {gas_used}"
            );
            seen_remainders[(gas_used % PRICE_RATIO) as usize] = true;
        }
    }
    assert!(
        seen_remainders.iter().all(|seen| *seen),
        "the sweep must cover every gas_used remainder modulo {PRICE_RATIO}, \
         otherwise it misses the cases where the credit changes the refund"
    );
}

/// The pre-Celadon rule under-collects, so the fork gate is load-bearing.
///
/// Rounding both halves up independently cancels out whenever the prepaid
/// amount and the refund leave the same remainder, so the shortfall shows on
/// only some transactions: the assertion is that at least one swept
/// transaction is short, and that none over-collects.
#[test]
fn pre_celadon_under_collects_end_to_end() {
    let mut short = 0;
    for calldata_len in 0..PRICE_RATIO as usize {
        for gas_limit in 100_000u64..100_000 + PRICE_RATIO {
            let (spent, gas_used) = net_token_spend(MorphHardfork::Jade, gas_limit, calldata_len);
            let ceiling = ceil_to_token(gas_used);
            assert!(
                spent <= ceiling,
                "pre-Celadon must never collect more than the ceiling of the net fee, \
                 gas_limit {gas_limit}, calldata_len {calldata_len}: spent {spent} > {ceiling}"
            );
            if spent < ceiling {
                short += 1;
            }
        }
    }
    assert!(
        short > 0,
        "pre-Celadon must under-collect on at least one swept transaction, \
         otherwise this test cannot tell the two rules apart"
    );
}

// -------------------------------------------------------------------------
// The refund step in isolation
// -------------------------------------------------------------------------

/// An EVM parked right before the refund, holding the state the deduction phase would
/// have left behind: the fee already in the vault.
fn evm_after_deduction(spec: MorphHardfork) -> MorphEvm<'static> {
    let mut db = InMemoryDB::default();
    db.insert_account_info(&TOKEN, AccountInfo::default());
    register_slot_mode_token(&mut db);
    db.insert_account_storage(&TOKEN, &slot_of(BENEFICIARY), &U256::from(VAULT_BALANCE));
    db.insert_account_storage(&TOKEN, &slot_of(CALLER), &U256::ZERO);

    morph_evm(db, morph_evm_env(spec, 1, 30_000_000, block()))
}

/// Refunds `gas_left` worth of gas at a gas price of 1, so the ETH to refund equals the
/// gas left and the arithmetic reads directly.
fn refund(evm: &mut MorphEvm<'_>, gas_left: u64, rounding_credit: U256) {
    let chain_id = evm.version().chain_id;
    *evm.tx_env_mut() = TxEnvExt {
        origin: CALLER,
        gas_price: U256::from(1),
        chain_id: U256::from(chain_id),
        ..TxEnvExt::default()
    };
    reimburse_token_fee(
        evm,
        CALLER,
        U256::from(1),
        gas_left,
        AppliedTokenFee {
            token_id: FEE_TOKEN_ID,
            info: TokenFeeInfo {
                token_address: TOKEN,
                is_active: true,
                price_ratio: U256::from(PRICE_RATIO),
                scale: U256::from(1u64),
                caller: CALLER,
                balance: U256::ZERO,
                balance_slot: Some(BALANCE_SLOT),
                ..Default::default()
            },
            rounding_credit,
            refund_counter: 0,
        },
    )
    .expect("refund must not fail");
}

/// Refunds `gas_left` worth of gas and reports what reached the caller.
fn refund_with(spec: MorphHardfork, gas_left: u64, rounding_credit: U256) -> U256 {
    let mut evm = evm_after_deduction(spec);
    refund(&mut evm, gas_left, rounding_credit);
    token_balance(&mut evm, CALLER)
}

/// Before Celadon both halves of the fee round up independently. That
/// under-collects, but it is mainnet's history and must not move.
#[test]
fn pre_celadon_refund_rounds_up() {
    // ceil(4 / 3) = 2, whatever credit the deduction recorded.
    assert_eq!(
        refund_with(MorphHardfork::Jade, 4, U256::ZERO),
        U256::from(2u64)
    );
    assert_eq!(
        refund_with(MorphHardfork::Jade, 4, U256::from(2u64)),
        U256::from(2u64)
    );
}

/// From Celadon on the refund adds the prepaid rounding credit and rounds
/// down.
#[test]
fn celadon_refund_rounds_down_with_the_credit() {
    // floor((4 + 0) / 3) = 1 — a whole token unit less than the old rule.
    assert_eq!(
        refund_with(MorphHardfork::Celadon, 4, U256::ZERO),
        U256::from(1u64)
    );
    // floor((4 + 2) / 3) = 2: the credit can bring the refund back up.
    assert_eq!(
        refund_with(MorphHardfork::Celadon, 4, U256::from(2u64)),
        U256::from(2u64)
    );
}

/// Flooring can reach zero, where the ceiling always refunded at least one
/// unit. A zero refund must move no tokens and write no slots, matching
/// go-ethereum's `TransferAltTokenHybrid` early return.
#[test]
fn celadon_zero_refund_touches_nothing() {
    // floor(2 / 3) = 0 while ceil(2 / 3) = 1.
    assert_eq!(
        refund_with(MorphHardfork::Celadon, 2, U256::ZERO),
        U256::ZERO
    );
    assert_eq!(
        refund_with(MorphHardfork::Jade, 2, U256::ZERO),
        U256::from(1u64)
    );

    let mut evm = evm_after_deduction(MorphHardfork::Celadon);
    refund(&mut evm, 2, U256::ZERO);
    assert!(
        evm.logs().is_empty(),
        "a zero refund must emit no Transfer log"
    );
    assert!(
        evm.state()
            .loaded_accounts()
            .all(|(address, mut slots)| *address != TOKEN || slots.next().is_none()),
        "a zero refund must not load or write the token's balance slots"
    );
    assert_eq!(
        token_balance(&mut evm, BENEFICIARY),
        U256::from(VAULT_BALANCE),
        "a zero refund must leave the vault balance alone"
    );
}

/// Regression for M-C01: direct-slot pre-tx fee deduction clears `CALLER`'s balance slot
/// (`X -> 0`) without recording an SSTORE clear refund (`+4800`), and when the main frame
/// credits tokens back (`0 -> Y`), EIP-2200 records `-4800` against the original pre-tx
/// non-zero value. A net-negative signed refund counter must settle to `0` refund, never
/// wrap to the 20% refund cap.
#[test]
fn direct_slot_deduction_clearing_balance_plus_main_frame_credit_gives_zero_refund() {
    let gas_limit = 100_000u64;
    let exact_token_fee = ceil_to_token(gas_limit);

    let mut db = InMemoryDB::default();
    db.insert_account_info(
        &TOKEN,
        AccountInfo::default().with_code(evm2::bytecode::Bytecode::new_legacy({
            // Credit 1 token back to CALLER's balance slot (`0 -> 1` while original was `> 0`):
            // PUSH1 1, PUSH32 slot_of(CALLER), SSTORE, STOP
            let mut code = vec![0x60, 0x01, 0x7f];
            code.extend_from_slice(&slot_of(CALLER).to_be_bytes::<32>());
            code.push(0x55);
            code.push(0x00);
            Bytes::from(code)
        })),
    );
    db.insert_account_info(&CALLER, AccountInfo::default());
    register_slot_mode_token(&mut db);
    db.insert_account_storage(&TOKEN, &slot_of(CALLER), &exact_token_fee);
    db.insert_account_storage(&TOKEN, &slot_of(BENEFICIARY), &U256::ZERO);

    let mut evm = morph_evm(
        db,
        morph_evm_env(MorphHardfork::Celadon, 1, 30_000_000, block()),
    );
    let tx = MorphTxEnv {
        tx_type: MORPH_TX_TYPE_ID,
        kind: TxKind::Call(TOKEN),
        gas_limit,
        gas_price: 1,
        fee_token_id: Some(FEE_TOKEN_ID),
        ..Default::default()
    };

    let result = evm
        .transact(&Recovered::new_unchecked(tx, CALLER))
        .expect("tx must execute")
        .commit();
    assert!(result.status);
    assert_eq!(
        result.refunded, 0,
        "net-negative SSTORE refund counter must clamp to 0, never wrap into a refund"
    );
}

/// Regression for M-H01: `reimburse_token_fee` multiplies `gas_price * unused_gas` in `U256`
/// without intermediate `u128` truncation when `gas_price * unused_gas > u128::MAX`.
#[test]
fn reimburse_token_fee_uses_u256_product_above_u128_max() {
    let mut evm = evm_after_deduction(MorphHardfork::Celadon);
    let gas_price = U256::from(u128::MAX);
    let unused_gas = 2u64;
    let expected_refund = TokenFeeInfo {
        price_ratio: U256::from(PRICE_RATIO),
        scale: U256::from(1u64),
        ..Default::default()
    }
    .eth_to_token_amount_floor(gas_price * U256::from(unused_gas), U256::ZERO);

    // Ensure vault holds enough tokens to cover the huge refund.
    let vault_slot = slot_of(BENEFICIARY);
    evm.state_mut()
        .storage_slot(&TOKEN, vault_slot)
        .unwrap()
        .set(expected_refund);

    let chain_id = evm.version().chain_id;
    *evm.tx_env_mut() = TxEnvExt {
        origin: CALLER,
        gas_price,
        chain_id: U256::from(chain_id),
        ..TxEnvExt::default()
    };
    reimburse_token_fee(
        &mut evm,
        CALLER,
        gas_price,
        unused_gas,
        AppliedTokenFee {
            token_id: FEE_TOKEN_ID,
            info: TokenFeeInfo {
                token_address: TOKEN,
                is_active: true,
                price_ratio: U256::from(PRICE_RATIO),
                scale: U256::from(1u64),
                caller: CALLER,
                balance: U256::ZERO,
                balance_slot: Some(BALANCE_SLOT),
                ..Default::default()
            },
            rounding_credit: U256::ZERO,
            refund_counter: 0,
        },
    )
    .expect("U256 refund must succeed");

    assert_eq!(token_balance(&mut evm, CALLER), expected_refund);
}

/// Post-Curie simulation (`!EvmFeatures::FEE_CHARGE`) must credit 0 ETH to
/// the beneficiary / FeeVault even when L1 oracle fees and gas price are
/// non-zero, and must not touch the beneficiary account in the state diff.
#[test]
fn disable_fee_charge_credits_zero_eth_to_beneficiary_post_curie() {
    use crate::l1block::{
        GPO_BLOB_SCALAR_SLOT, GPO_COMMIT_SCALAR_SLOT, GPO_IS_CURIE_SLOT, GPO_L1_BASE_FEE_SLOT,
        GPO_L1_BLOB_BASE_FEE_SLOT, L1_GAS_PRICE_ORACLE_ADDRESS,
    };

    let caller = address!("1000000000000000000000000000000000000011");
    let recipient = address!("2000000000000000000000000000000000000022");
    let fee_vault = address!("530000000000000000000000000000000000000a");
    let initial_caller_balance = U256::from(10_000_000_000_000_000u128);
    let initial_vault_balance = U256::from(1_000u64);
    let transfer_value = U256::from(123_456u64);
    let gas_price = 2_000_000_000u128; // 2 gwei
    let rlp_bytes = Bytes::from(vec![0xab; 256]);

    let build_db = || {
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &caller,
            AccountInfo::default().with_balance(initial_caller_balance),
        );
        db.insert_account_info(
            &fee_vault,
            AccountInfo::default().with_balance(initial_vault_balance),
        );
        db.insert_account_info(&L1_GAS_PRICE_ORACLE_ADDRESS, AccountInfo::default());
        db.insert_account_storage(
            &L1_GAS_PRICE_ORACLE_ADDRESS,
            &GPO_L1_BASE_FEE_SLOT,
            &U256::from(10_000_000_000u64),
        );
        db.insert_account_storage(
            &L1_GAS_PRICE_ORACLE_ADDRESS,
            &GPO_L1_BLOB_BASE_FEE_SLOT,
            &U256::from(5_000_000_000u64),
        );
        db.insert_account_storage(
            &L1_GAS_PRICE_ORACLE_ADDRESS,
            &GPO_COMMIT_SCALAR_SLOT,
            &U256::from(230_760_020_821u64),
        );
        db.insert_account_storage(
            &L1_GAS_PRICE_ORACLE_ADDRESS,
            &GPO_BLOB_SCALAR_SLOT,
            &U256::from(417_565_260u64),
        );
        db.insert_account_storage(
            &L1_GAS_PRICE_ORACLE_ADDRESS,
            &GPO_IS_CURIE_SLOT,
            &U256::from(1u64),
        );
        db
    };

    let block = MorphBlockEnv {
        beneficiary: fee_vault,
        basefee: U256::from(1_000_000u64),
        gas_limit: U256::from(30_000_000u64),
        ..Default::default()
    };

    let make_tx = || MorphTxEnv {
        tx_type: EIP1559_TX_TYPE,
        chain_id: Some(1),
        kind: TxKind::Call(recipient),
        gas_limit: 50_000,
        gas_price,
        gas_priority_fee: Some(gas_price),
        value: transfer_value,
        data: Bytes::from(vec![0xaa; 64]),
        rlp_bytes: Some(rlp_bytes.clone()),
        ..Default::default()
    };

    // 1. With `FEE_CHARGE` disabled: beneficiary receives 0 ETH (and is not touched),
    //    caller pays only `transfer_value`, and `l1_data_fee` is 0.
    let mut sim_env = morph_evm_env(MorphHardfork::Celadon, 1, 30_000_000, block);
    sim_env.version.features.remove(EvmFeatures::FEE_CHARGE);
    let mut sim_evm = morph_evm(build_db(), sim_env);
    let sim_tx = Recovered::new_unchecked(make_tx(), caller);
    let sim_exec = sim_evm.transact(&sim_tx).expect("sim tx must succeed");
    assert!(sim_exec.result().status);
    assert_eq!(sim_exec.result().ext.l1_data_fee, U256::ZERO);
    let sim_detached = sim_exec.detach();
    assert!(
        sim_detached
            .pending_state
            .account_changes()
            .all(|change| change.address != fee_vault),
        "FeeVault must not be credited or touched when FEE_CHARGE is disabled"
    );
    let caller_balance_after = sim_detached
        .pending_state
        .account_changes()
        .find(|change| change.address == caller)
        .expect("caller must be in state diff")
        .current
        .expect("caller account must exist")
        .balance;
    assert_eq!(
        caller_balance_after,
        initial_caller_balance - transfer_value,
        "caller must only pay tx.value, not L1 or L2 fees"
    );
    let recipient_balance_after = sim_detached
        .pending_state
        .account_changes()
        .find(|change| change.address == recipient)
        .expect("recipient must be in state diff")
        .current
        .expect("recipient account must exist")
        .balance;
    assert_eq!(recipient_balance_after, transfer_value);

    // 2. Sanity contrast: with `FEE_CHARGE` enabled, FeeVault receives exact
    //    `execution_fee + l1_data_fee`.
    let mut real_evm = morph_evm(
        build_db(),
        morph_evm_env(MorphHardfork::Celadon, 1, 30_000_000, block),
    );
    let real_tx = Recovered::new_unchecked(make_tx(), caller);
    let real_exec = real_evm
        .transact(&real_tx)
        .expect("real tx must succeed")
        .detach();
    assert!(real_exec.result.status);
    let expected_l1_fee = real_exec.result.ext.l1_data_fee;
    assert!(expected_l1_fee > U256::ZERO);
    let expected_exec_fee = U256::from(gas_price) * U256::from(real_exec.result.tx_gas_used());
    let vault_after = real_exec
        .pending_state
        .account_changes()
        .find(|change| change.address == fee_vault)
        .expect("FeeVault must be credited when FEE_CHARGE is enabled")
        .current
        .expect("FeeVault account must exist")
        .balance;
    assert_eq!(
        vault_after,
        initial_vault_balance + expected_exec_fee + expected_l1_fee
    );
}

/// Regression for PR #240 (M-H10): MorphTx V2 (even with an empty authorization list)
/// must be rejected before Celadon during real execution (`FEE_CHARGE` enabled), while
/// simulation (`!FEE_CHARGE`) preserves pre-Celadon Prague compatibility.
#[test]
fn validate_env_gates_morph_tx_v2_on_celadon_during_execution_only() {
    let v2_tx = MorphTxEnv {
        tx_type: MORPH_TX_TYPE_ID,
        chain_id: Some(1),
        kind: TxKind::Call(address!("2000000000000000000000000000000000000022")),
        gas_limit: 50_000,
        gas_price: 100,
        gas_priority_fee: Some(10),
        version: Some(MORPH_TX_VERSION_2),
        ..Default::default()
    };

    // Pre-Celadon (Jade) with FEE_CHARGE enabled -> rejected.
    let jade_evm = morph_evm(
        InMemoryDB::default(),
        morph_evm_env(MorphHardfork::Jade, 1, 30_000_000, block()),
    );
    let err =
        validate_env(&jade_evm, &v2_tx).expect_err("pre-Celadon execution must reject MorphTx V2");
    assert_eq!(
        err.external_ref::<MorphInvalidTransaction>(),
        Some(&MorphInvalidTransaction::Eip7702NotSupported)
    );

    // Pre-Celadon (Jade) with FEE_CHARGE disabled (simulation) -> allowed.
    let mut jade_sim_env = morph_evm_env(MorphHardfork::Jade, 1, 30_000_000, block());
    jade_sim_env
        .version
        .features
        .remove(EvmFeatures::FEE_CHARGE);
    let jade_sim_evm = morph_evm(InMemoryDB::default(), jade_sim_env);
    assert!(
        validate_env(&jade_sim_evm, &v2_tx).is_ok(),
        "pre-Celadon simulation should allow MorphTx V2"
    );

    // Celadon with FEE_CHARGE enabled -> allowed.
    let celadon_evm = morph_evm(
        InMemoryDB::default(),
        morph_evm_env(MorphHardfork::Celadon, 1, 30_000_000, block()),
    );
    assert!(validate_env(&celadon_evm, &v2_tx).is_ok());
}

/// Regression for PR #244: `validate_env` for MorphTx enforces `BASE_FEE_CHECK` and
/// `PRIORITY_FEE_CHECK` independently of `FEE_CHARGE`.
#[test]
fn validate_env_morph_tx_honors_base_fee_and_priority_fee_flags() {
    let block_with_basefee = MorphBlockEnv {
        basefee: U256::from(100u64),
        gas_limit: U256::from(30_000_000u64),
        ..Default::default()
    };

    // Case 1: max_fee < base_fee rejected even when FEE_CHARGE is disabled,
    // and accepted only when BASE_FEE_CHECK is disabled.
    let low_max_fee_tx = MorphTxEnv {
        tx_type: MORPH_TX_TYPE_ID,
        chain_id: Some(1),
        kind: TxKind::Call(address!("2000000000000000000000000000000000000022")),
        gas_limit: 50_000,
        gas_price: 50,
        gas_priority_fee: Some(10),
        fee_token_id: Some(FEE_TOKEN_ID),
        ..Default::default()
    };
    let mut sim_env = morph_evm_env(MorphHardfork::Celadon, 1, 30_000_000, block_with_basefee);
    sim_env.version.features.remove(EvmFeatures::FEE_CHARGE);
    let sim_evm = morph_evm(InMemoryDB::default(), sim_env.clone());
    assert!(
        validate_env(&sim_evm, &low_max_fee_tx).is_err(),
        "BASE_FEE_CHECK must still reject low max_fee even when FEE_CHARGE is disabled"
    );
    sim_env.version.features.remove(EvmFeatures::BASE_FEE_CHECK);
    let no_base_fee_evm = morph_evm(InMemoryDB::default(), sim_env);
    assert!(validate_env(&no_base_fee_evm, &low_max_fee_tx).is_ok());

    // Case 2: priority_fee > max_fee rejected even when BASE_FEE_CHECK & FEE_CHARGE are disabled,
    // and accepted only when PRIORITY_FEE_CHECK is disabled.
    let high_tip_tx = MorphTxEnv {
        tx_type: MORPH_TX_TYPE_ID,
        chain_id: Some(1),
        kind: TxKind::Call(address!("2000000000000000000000000000000000000022")),
        gas_limit: 50_000,
        gas_price: 100,
        gas_priority_fee: Some(200),
        fee_token_id: Some(FEE_TOKEN_ID),
        ..Default::default()
    };
    let mut env = morph_evm_env(MorphHardfork::Celadon, 1, 30_000_000, block_with_basefee);
    env.version
        .features
        .remove(EvmFeatures::FEE_CHARGE | EvmFeatures::BASE_FEE_CHECK);
    let evm_with_prio_check = morph_evm(InMemoryDB::default(), env.clone());
    assert!(
        validate_env(&evm_with_prio_check, &high_tip_tx).is_err(),
        "PRIORITY_FEE_CHECK must reject priority_fee > max_fee"
    );
    env.version.features.remove(EvmFeatures::PRIORITY_FEE_CHECK);
    let evm_no_prio_check = morph_evm(InMemoryDB::default(), env);
    assert!(validate_env(&evm_no_prio_check, &high_tip_tx).is_ok());
}

#[test]
fn unencoded_rpc_simulation_charges_zero_l1_fee_only_when_eip3607_disabled() {
    use crate::l1block::{
        GPO_BLOB_SCALAR_SLOT, GPO_COMMIT_SCALAR_SLOT, GPO_IS_CURIE_SLOT, GPO_L1_BASE_FEE_SLOT,
        GPO_L1_BLOB_BASE_FEE_SLOT, L1_GAS_PRICE_ORACLE_ADDRESS,
    };

    let mut db = InMemoryDB::default();
    // The gas price oracle is a predeploy, so it always exists in state.
    db.insert_account_info(
        &L1_GAS_PRICE_ORACLE_ADDRESS,
        AccountInfo::default().with_nonce(1),
    );
    db.insert_account_storage(
        &L1_GAS_PRICE_ORACLE_ADDRESS,
        &GPO_L1_BASE_FEE_SLOT,
        &U256::from(10_000_000_000u64),
    );
    db.insert_account_storage(
        &L1_GAS_PRICE_ORACLE_ADDRESS,
        &GPO_L1_BLOB_BASE_FEE_SLOT,
        &U256::from(5_000_000_000u64),
    );
    db.insert_account_storage(
        &L1_GAS_PRICE_ORACLE_ADDRESS,
        &GPO_COMMIT_SCALAR_SLOT,
        &U256::from(230_760_020_821u64),
    );
    db.insert_account_storage(
        &L1_GAS_PRICE_ORACLE_ADDRESS,
        &GPO_BLOB_SCALAR_SLOT,
        &U256::from(417_565_260u64),
    );
    db.insert_account_storage(
        &L1_GAS_PRICE_ORACLE_ADDRESS,
        &GPO_IS_CURIE_SLOT,
        &U256::from(1u64),
    );

    let unencoded_tx = MorphTxEnv {
        rlp_bytes: Some(Bytes::new()),
        ..Default::default()
    };

    // Consensus (`EIP3607` enabled): even an empty rlp_bytes still charges Curie commit fee.
    let mut consensus_evm = morph_evm(
        db.clone(),
        morph_evm_env(MorphHardfork::Celadon, 1, 30_000_000, block()),
    );
    assert!(l1_data_fee(&mut consensus_evm, &unencoded_tx).unwrap() > U256::ZERO);

    // RPC `validation: false` simulation (`!EIP3607` and empty `rlp_bytes`): zero L1 fee.
    let mut sim_env = morph_evm_env(MorphHardfork::Celadon, 1, 30_000_000, block());
    sim_env.version.features.remove(EvmFeatures::EIP3607);
    let mut sim_evm = morph_evm(db, sim_env);
    assert_eq!(
        l1_data_fee(&mut sim_evm, &unencoded_tx).unwrap(),
        U256::ZERO
    );
}

/// `[MR-03]` When the main transaction frame updates `L2TokenRegistry` for its own
/// `fee_token_id`, `reimburse_token_fee` must reload the live `(token_address, balance_slot)`
/// target while preserving the deduction-time `price_ratio` and `scale` (and skipping
/// reimbursement cleanly if `token_address` was cleared to zero).
#[test]
fn reimburse_token_fee_reloads_live_registry_target_and_keeps_charged_rate() {
    use crate::token_fee::{L2_TOKEN_REGISTRY_ADDRESS, compute_mapping_slot};
    use alloy_consensus::transaction::Recovered;
    use alloy_primitives::bytes;
    use evm2::evm::AccountInfo;

    const TOKEN_ID: u16 = 1;
    let caller = address!("1000000000000000000000000000000000000011");
    let fee_vault = address!("530000000000000000000000000000000000000a");
    let token_a = address!("53000000000000000000000000000000000000a1");
    let token_b = address!("53000000000000000000000000000000000000b2");

    let mut token_key = [0u8; 32];
    token_key[30..32].copy_from_slice(&TOKEN_ID.to_be_bytes());
    let reg_base = compute_mapping_slot(U256::from(151u64), &token_key);
    let price_slot = compute_mapping_slot(U256::from(153u64), &token_key);

    let addr_word = |addr: Address| -> U256 {
        let mut w = [0u8; 32];
        w[12..32].copy_from_slice(addr.as_slice());
        U256::from_be_bytes(w)
    };

    // Registry runtime: writes up to four `(slot, value)` pairs from calldata:
    // loop over 64-byte chunks, `SSTORE(CALLDATALOAD(offset), CALLDATALOAD(offset + 32))`.
    // Simpler fixed 4-write runtime (256 bytes calldata):
    //   0x00: 6020 35 5f 35 55       SSTORE(cd[0],   cd[32])
    //   0x06: 6060 35 6040 35 55     SSTORE(cd[64],  cd[96])
    //   0x0d: 60a0 35 6080 35 55     SSTORE(cd[128], cd[160])
    //   0x14: 60e0 35 60c0 35 55 00  SSTORE(cd[192], cd[224]); STOP
    let registry_writer = bytes!("6020355f35556060356040355560a0356080355560e03560c0355500");

    // Call-mode `token_b` runtime: minimal stateful ERC-20 storing balances directly at slot
    // `uint256(uint160(addr))`, handling `balanceOf(address)` (`0x70a08231`) and
    // `transfer(address,uint256)` (`0xa9059cbb`, updating both balances, emitting `LOG1`
    // `Transfer` with `amount`, and returning `true`).
    let call_token_b_code = bytes!(
        "5f355f1a607014604c57602435803354033355806004355401600435555f527fddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef60205fa160015f5260205ff35b600435545f5260205ff3"
    );

    let build_base_db = || {
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &L2_TOKEN_REGISTRY_ADDRESS,
            AccountInfo::default().with_code(Bytecode::new_legacy(registry_writer.clone())),
        );
        // Initial registry state for TOKEN_ID = 1:
        // - tokenAddress = token_a
        // - balanceSlot raw = 1 (Slot mode at mapping slot 0)
        // - decimals = 18, isActive = true (`0x1201`)
        // - scale = 1, priceRatio = 2 (1 token = 2 wei)
        db.insert_account_storage(&L2_TOKEN_REGISTRY_ADDRESS, &reg_base, &addr_word(token_a));
        db.insert_account_storage(
            &L2_TOKEN_REGISTRY_ADDRESS,
            &(reg_base + U256::from(1u64)),
            &U256::from(1u64),
        );
        db.insert_account_storage(
            &L2_TOKEN_REGISTRY_ADDRESS,
            &(reg_base + U256::from(2u64)),
            &U256::from(0x1201u64),
        );
        db.insert_account_storage(
            &L2_TOKEN_REGISTRY_ADDRESS,
            &(reg_base + U256::from(3u64)),
            &U256::from(1u64),
        );
        db.insert_account_storage(&L2_TOKEN_REGISTRY_ADDRESS, &price_slot, &U256::from(2u64));

        // Fund caller with 1_000_000 units in `token_a` slot-0 mapping.
        db.insert_account_info(&token_a, AccountInfo::default().with_nonce(1));
        let caller_slot_a = compute_mapping_slot_for_address(U256::ZERO, caller);
        db.insert_account_storage(&token_a, &caller_slot_a, &U256::from(1_000_000u64));
        db.insert_account_info(
            &token_b,
            AccountInfo::default().with_code(Bytecode::new_legacy(call_token_b_code.clone())),
        );
        // Seed `fee_vault` on `token_b` so Call-mode reimbursement can transfer from vault -> caller.
        db.insert_account_storage(&token_b, &addr_word(fee_vault), &U256::from(1_000_000u64));
        db
    };

    let make_calldata = |pairs: [(U256, U256); 4]| -> Bytes {
        let mut out = Vec::with_capacity(256);
        for (slot, val) in pairs {
            out.extend_from_slice(&slot.to_be_bytes::<32>());
            out.extend_from_slice(&val.to_be_bytes::<32>());
        }
        Bytes::from(out)
    };

    let mut blk = block();
    blk.beneficiary = fee_vault;
    blk.basefee = U256::from(10u64);

    // 1. Mid-tx switch from Slot-mode `token_a` to Call-mode `token_b`, while ALSO setting
    //    `isActive = false` and `priceRatio = 0` in storage:
    //    - Deduction took `ceil(200_000 * 10 * 1 / 2) = 1_000_000` from `token_a` slot 0.
    //    - Reimbursement must route to Call-mode `token_b` (emitting 1 `Transfer` log on
    //      `token_b` with the exact pre-charged rate `unused_gas * 10 / 2`, NOT touching
    //      `token_a`'s caller slot back above 0), and receipt `ext.token_fee_info` keeps
    //      the deduction-time `price_ratio = 2`.
    let calldata_switch = make_calldata([
        (reg_base, addr_word(token_b)),
        (reg_base + U256::from(1u64), U256::ZERO), // balanceSlot raw = 0 -> Call mode
        (reg_base + U256::from(2u64), U256::from(0x1200u64)), // isActive = false
        (price_slot, U256::ZERO),                  // priceRatio = 0
    ]);
    let tx_switch = Recovered::new_unchecked(
        MorphTxEnv {
            tx_type: MORPH_TX_TYPE_ID,
            chain_id: Some(1),
            kind: TxKind::Call(L2_TOKEN_REGISTRY_ADDRESS),
            gas_limit: 200_000,
            gas_price: 10,
            gas_priority_fee: Some(0),
            data: calldata_switch,
            fee_token_id: Some(TOKEN_ID),
            ..Default::default()
        },
        caller,
    );
    let mut evm = morph_evm(
        build_base_db(),
        morph_evm_env(MorphHardfork::Celadon, 1, 30_000_000, blk),
    );
    let result = evm
        .transact(&tx_switch)
        .expect("switch tx must succeed")
        .commit();
    assert!(result.status);
    let unused_gas = 200_000 - result.tx_gas_used();
    let expected_refund_tokens = U256::from(unused_gas) * U256::from(10u64) / U256::from(2u64);
    assert!(expected_refund_tokens > U256::ZERO);

    // `token_b` emitted the Call-mode refund log with `expected_refund_tokens` and credited caller.
    assert_eq!(result.logs.len(), 1);
    assert_eq!(result.logs[0].address, token_b);
    assert_eq!(
        U256::from_be_slice(result.logs[0].data.data.as_ref()),
        expected_refund_tokens
    );
    assert_eq!(
        evm.state_mut()
            .storage_slot_untracked(&token_b, &addr_word(caller))
            .unwrap(),
        expected_refund_tokens
    );
    // `token_a` caller slot remains 0 (refund did NOT go back to stale `token_a`).
    let caller_slot_a = compute_mapping_slot_for_address(U256::ZERO, caller);
    assert_eq!(
        evm.state_mut()
            .storage_slot_untracked(&token_a, &caller_slot_a)
            .unwrap(),
        U256::ZERO
    );
    assert_eq!(
        result.ext.token_fee_info.unwrap().price_ratio,
        U256::from(2u64)
    );

    // 2. Mid-tx clearing `tokenAddress = Address::ZERO` skips reimbursement cleanly.
    let calldata_clear = make_calldata([
        (reg_base, U256::ZERO),
        (reg_base + U256::from(1u64), U256::ZERO),
        (reg_base + U256::from(2u64), U256::ZERO),
        (price_slot, U256::ZERO),
    ]);
    let tx_clear = Recovered::new_unchecked(
        MorphTxEnv {
            tx_type: MORPH_TX_TYPE_ID,
            chain_id: Some(1),
            kind: TxKind::Call(L2_TOKEN_REGISTRY_ADDRESS),
            gas_limit: 200_000,
            gas_price: 10,
            gas_priority_fee: Some(0),
            data: calldata_clear,
            fee_token_id: Some(TOKEN_ID),
            ..Default::default()
        },
        caller,
    );
    let mut evm_clear = morph_evm(
        build_base_db(),
        morph_evm_env(MorphHardfork::Celadon, 1, 30_000_000, blk),
    );
    let clear_res = evm_clear
        .transact(&tx_clear)
        .expect("clearing tokenAddress mid-tx must not fail tx")
        .commit();
    assert!(clear_res.status);
    assert!(clear_res.logs.is_empty());
    assert_eq!(
        evm_clear
            .state_mut()
            .storage_slot_untracked(&token_a, &caller_slot_a)
            .unwrap(),
        U256::ZERO
    );
}

/// Regression test: if a standard typed `MorphTxEnv` (`0x00`/`0x01`/`0x02`) is constructed
/// with `fee_token_id: Some(> 0)`, `prepare` charges ETH and `execute` must still refund
/// unused ETH to `caller` and pay the ETH fee + L1 data fee to `beneficiary` instead of
/// short-circuiting on `None if tx.uses_token_fee() => {}` and burning the upfront deduction.
#[test]
fn standard_tx_with_stray_fee_token_id_still_refunds_caller_and_pays_beneficiary() {
    let caller = address!("1000000000000000000000000000000000000001");
    let callee = address!("1000000000000000000000000000000000000002");
    let beneficiary = address!("2adc25665018aa1fe0e6bc666dac8fc2697ff9ba");
    let initial_balance = U256::from(1_000_000_000u64);

    for tx_type in [LEGACY_TX_TYPE, EIP2930_TX_TYPE, EIP1559_TX_TYPE] {
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &caller,
            AccountInfo::default().with_balance(initial_balance),
        );

        let blk = MorphBlockEnv {
            number: U256::from(1u64),
            beneficiary,
            timestamp: U256::from(1_000u64),
            gas_limit: U256::from(30_000_000u64),
            basefee: U256::ZERO,
            ..Default::default()
        };
        let mut evm = morph_evm(db, morph_evm_env(MorphHardfork::Jade, 1, 30_000_000, blk));

        let gas_limit = 100_000u64;
        let gas_price = 16u128;
        let tx = Recovered::new_unchecked(
            MorphTxEnv {
                tx_type,
                chain_id: Some(1),
                kind: TxKind::Call(callee),
                gas_limit,
                gas_price,
                gas_priority_fee: (tx_type == EIP1559_TX_TYPE).then_some(1),
                fee_token_id: Some(1),
                fee_limit: Some(U256::from(1_000_000u64)),
                version: Some(0),
                ..Default::default()
            },
            caller,
        );

        let effective_price = U256::from(tx.inner().effective_gas_price_at(0));
        let result = evm
            .transact(&tx)
            .expect("standard tx must execute on ETH path")
            .commit();
        assert!(result.status);
        assert_eq!(result.tx_gas_used(), 21_000);
        assert!(result.ext.token_fee_info.is_none());

        let expected_fee =
            effective_price * U256::from(result.tx_gas_used()) + result.ext.l1_data_fee;
        let caller_after = evm
            .state_mut()
            .account_info_untracked(&caller)
            .unwrap()
            .unwrap()
            .balance;
        let beneficiary_after = evm
            .state_mut()
            .account_info_untracked(&beneficiary)
            .unwrap()
            .unwrap()
            .balance;

        assert_eq!(
            caller_after,
            initial_balance - expected_fee,
            "tx_type {tx_type:#x}: unused gas must be refunded to caller"
        );
        assert_eq!(
            beneficiary_after, expected_fee,
            "tx_type {tx_type:#x}: spent gas + L1 fee must be paid to beneficiary"
        );
    }
}
