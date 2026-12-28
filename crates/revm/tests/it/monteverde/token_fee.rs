//! Transactions that pay their fee with a token.

use super::NEW_ACCOUNT_STATE_GAS;
use alloy_primitives::{Address, Bytes, TxKind, U256, address};
use evm2::{EvmFeatures, TxResult, evm::InMemoryDB, registry::HandlerError};
use morph_chainspec::hardfork::MorphHardfork;
use morph_primitives::transaction::morph_transaction::MORPH_TX_VERSION_2;
use morph_revm::{
    MorphEvm, MorphEvmTypes, MorphTxEnv, compute_mapping_slot_for_address, morph_evm, test_utils::*,
};

/// The log of the ETH the transaction carries comes before the logs of its main frame, but
/// after that of the fee: the token transfer that pays it happens first.
#[test]
fn monteverde_eth_transfer_log_follows_the_fee_deduction_log() {
    const LAST_BYTE_OF_TRANSFER_TOPIC: u8 = 0xef;
    for (spec, expected) in [
        (MorphHardfork::Celadon, vec![0xaa, 0xbb, 0xaa]),
        (
            MorphHardfork::Monteverde,
            vec![0xaa, LAST_BYTE_OF_TRANSFER_TOPIC, 0xbb, 0xaa],
        ),
    ] {
        let logs = run_logging_token_fee_tx(spec, 1, false);
        assert_eq!(
            logs.iter().map(logged_topic).collect::<Vec<_>>(),
            expected,
            "{spec:?}"
        );
    }
    // A main frame that reverts takes the ETH transfer and its log with it.
    let logs = run_logging_token_fee_tx(MorphHardfork::Monteverde, 1, true);
    assert_eq!(
        logs.iter().map(logged_topic).collect::<Vec<_>>(),
        vec![0xaa, 0xaa]
    );
}

/// The fee frames are the protocol's work: they add neither execution nor state gas to the
/// transaction, not even when the first fee ever creates the recipient's balance slot.
#[test]
fn monteverde_does_not_meter_fee_frames() {
    type SlotOf = fn(Address) -> U256;
    let call_mode: (fn(U256) -> InMemoryDB, SlotOf) = (fee_refund_db, fee_refund_balance_slot);
    let slot_mode: (fn(U256) -> InMemoryDB, SlotOf) = (slot_mode_token_db, |account| {
        compute_mapping_slot_for_address(U256::ZERO, account)
    });
    for (db, slot_of) in [call_mode, slot_mode] {
        // The second gas limit is above the execution gas cap.
        for gas_limit in [FEE_REFUND_GAS_LIMIT, 20_000_000] {
            let balance = U256::from(u128::from(gas_limit) * FEE_REFUND_GAS_PRICE + 1);
            let mut db = db(balance);
            fund(&mut db, FEE_REFUND_CALLER, 1);
            let mut evm = evm_on(db, MorphHardfork::Monteverde, fee_refund_block());
            let tx = MorphTxEnv {
                gas_limit,
                ..fee_refund_tx()
            };
            let result = transact(&mut evm, tx, FEE_REFUND_CALLER).unwrap();
            assert!(result.status);
            assert_eq!(result.tx_gas_used(), 15_000);
            assert_eq!(result.execution_gas_spent(), 15_000);
            assert_eq!(result.state_gas_spent(), 0);

            let fee = U256::from(15_000 * FEE_REFUND_GAS_PRICE);
            let mut token_balance =
                |account| storage_of(&mut evm, FEE_REFUND_TOKEN, slot_of(account));
            assert_eq!(token_balance(FEE_REFUND_CALLER), balance - fee);
            assert_eq!(token_balance(FEE_REFUND_BENEFICIARY), fee);
        }
    }
}

/// The calldata floor raises what the user pays in tokens as it does for ETH.
#[test]
fn monteverde_calldata_floor_applies_to_token_fees() {
    for (spec, gas) in [
        (MorphHardfork::Celadon, 25_000),
        (MorphHardfork::Monteverde, 79_000),
    ] {
        let balance = U256::from(FEE_REFUND_TOKEN_FEE + 1);
        let mut db = fee_refund_db(balance);
        fund(&mut db, FEE_REFUND_CALLER, 1);
        let mut evm = evm_on(db, spec, fee_refund_block());
        let tx = MorphTxEnv {
            data: vec![0; 1_000].into(),
            ..fee_refund_tx()
        };
        let result = transact(&mut evm, tx, FEE_REFUND_CALLER).unwrap();
        assert_eq!(result.tx_gas_used(), gas, "{spec:?}");
        let slot = fee_refund_balance_slot(FEE_REFUND_CALLER);
        let paid = balance - storage_of(&mut evm, FEE_REFUND_TOKEN, slot);
        assert_eq!(paid, U256::from(u128::from(gas) * FEE_REFUND_GAS_PRICE));
    }
}

/// A deduction that empties the payer's balance slot still earns the user the storage refund,
/// at the new price. The block counts the gas before it.
#[test]
fn monteverde_deduction_refund_does_not_lower_block_gas() {
    let mut db = fee_refund_db(U256::from(FEE_REFUND_TOKEN_FEE));
    fund(&mut db, FEE_REFUND_CALLER, 1);
    // Uses 10,000 gas: the calldata floor would absorb the refund of a transaction that
    // executes nothing.
    insert_contract(&mut db, FEE_REFUND_TARGET, vec![0x5b; 10_000].into());
    let mut evm = evm_on(db, MorphHardfork::Monteverde, fee_refund_block());
    let result = transact(&mut evm, fee_refund_tx(), FEE_REFUND_CALLER).unwrap();
    assert_eq!((result.tx_gas_used(), result.refunded), (20_000, 5_000));
    assert_eq!(result.execution_gas_spent(), 25_000);
}

/// Runs `tx` for a sender that holds tokens and nothing else, so that it has no account yet.
/// Returns the result, or the gas that would have been required, and the EVM.
fn transact_without_account(
    spec: MorphHardfork,
    db: fn(U256) -> InMemoryDB,
    code: &[u8],
    tx: MorphTxEnv,
) -> (Result<TxResult<MorphEvmTypes>, u64>, MorphEvm<'static>) {
    let mut db = db(U256::from(u64::MAX));
    insert_contract(&mut db, FEE_REFUND_TARGET, Bytes::copy_from_slice(code));
    let mut evm = evm_on(db, spec, fee_refund_block());
    let result = match transact(&mut evm, tx, FEE_REFUND_CALLER) {
        Ok(result) => Ok(result),
        Err(HandlerError::IntrinsicGasTooLow { required, .. }) => Err(required),
        Err(error) => panic!("{error:?}"),
    };
    (result, evm)
}

/// The first transaction of a sender that holds only tokens creates the sender's account,
/// which costs what any new account costs. The second one finds it.
#[test]
fn monteverde_first_token_fee_transaction_pays_for_the_account_of_the_sender() {
    for (db, slot) in [
        (
            fee_refund_db as fn(U256) -> InMemoryDB,
            fee_refund_balance_slot(FEE_REFUND_CALLER),
        ),
        (
            slot_mode_token_db,
            compute_mapping_slot_for_address(U256::ZERO, FEE_REFUND_CALLER),
        ),
    ] {
        let tx = |nonce, gas_limit| MorphTxEnv {
            nonce,
            gas_limit,
            ..fee_refund_tx()
        };
        let (before, _) = transact_without_account(MorphHardfork::Celadon, db, &[], tx(0, 21_000));
        assert_eq!(before.unwrap().tx_gas_used(), 21_000);

        // Not a failed transaction: that would create the account without paying for it.
        let required = 15_000 + NEW_ACCOUNT_STATE_GAS;
        let spec = MorphHardfork::Monteverde;
        let (short, mut evm) = transact_without_account(spec, db, &[], tx(0, required - 1));
        assert_eq!(short.unwrap_err(), required);
        let tokens = |evm: &mut MorphEvm<'_>| storage_of(evm, FEE_REFUND_TOKEN, slot);
        assert_eq!(tokens(&mut evm), U256::from(u64::MAX));
        assert_eq!(account_nonce_and_code(&mut evm, FEE_REFUND_CALLER).0, 0);

        let (first, mut evm) = transact_without_account(spec, db, &[], tx(0, required));
        let first = first.unwrap();
        assert!(first.status);
        assert_eq!(first.execution_gas_spent(), 15_000);
        assert_eq!(first.state_gas_spent(), NEW_ACCOUNT_STATE_GAS);
        assert_eq!(first.tx_gas_used(), required);
        let fee = U256::from(u128::from(required) * FEE_REFUND_GAS_PRICE);
        assert_eq!(tokens(&mut evm), U256::from(u64::MAX) - fee);

        let second = transact(&mut evm, tx(1, 15_000), FEE_REFUND_CALLER).unwrap();
        assert!(second.status);
        assert_eq!(second.tx_gas_used(), 15_000);
        assert_eq!(second.state_gas_spent(), 0);
    }
}

/// The account stays when the transaction fails, and so does what it cost.
#[test]
fn monteverde_failed_transactions_pay_for_the_account_of_the_sender() {
    let run = |code: &[u8], gas_limit| {
        let tx = MorphTxEnv {
            gas_limit,
            ..fee_refund_tx()
        };
        let spec = MorphHardfork::Monteverde;
        let (result, mut evm) = transact_without_account(spec, fee_refund_db, code, tx);
        assert_eq!(account_nonce_and_code(&mut evm, FEE_REFUND_CALLER).0, 1);
        let result = result.unwrap();
        assert!(!result.status);
        result
    };
    // PUSH0; PUSH0; REVERT
    let reverted = run(&[0x5f, 0x5f, 0xfd], 1_000_000);
    assert_eq!(reverted.execution_gas_spent(), 15_004);
    assert_eq!(reverted.state_gas_spent(), NEW_ACCOUNT_STATE_GAS);
    assert_eq!(reverted.tx_gas_used(), 15_004 + NEW_ACCOUNT_STATE_GAS);

    // An invalid opcode uses all the gas that is left. Below the execution cap that is what
    // the account did not take; above the cap the reservoir pays for the account.
    const CAP: u64 = 16_777_216;
    for (gas_limit, execution_gas, gas_used) in [
        (1_000_000, 1_000_000 - NEW_ACCOUNT_STATE_GAS, 1_000_000),
        (CAP, CAP - NEW_ACCOUNT_STATE_GAS, CAP),
        (
            CAP + NEW_ACCOUNT_STATE_GAS + 5,
            CAP,
            CAP + NEW_ACCOUNT_STATE_GAS,
        ),
    ] {
        let halted = run(&[0xfe], gas_limit);
        assert_eq!(halted.execution_gas_spent(), execution_gas);
        assert_eq!(halted.state_gas_spent(), NEW_ACCOUNT_STATE_GAS);
        assert_eq!(halted.tx_gas_used(), gas_used);
    }
}

/// A sender that also delegates its account pays for the account once.
#[test]
fn monteverde_account_of_a_delegating_sender_is_charged_once() {
    const DELEGATION_STATE_GAS: u64 = 35_190;
    const REQUIRED: u64 = 15_000 + 7_816 + NEW_ACCOUNT_STATE_GAS;
    let delegate = Address::with_last_byte(0x42);
    let run = |gas_limit| {
        let tx = MorphTxEnv {
            version: Some(MORPH_TX_VERSION_2),
            authorization_list: vec![recovered_authorization(FEE_REFUND_CALLER, delegate, 1, 1)],
            gas_limit,
            ..fee_refund_tx()
        };
        let spec = MorphHardfork::Monteverde;
        let (result, mut evm) = transact_without_account(spec, fee_refund_db, &[], tx);
        let (_, code) = account_nonce_and_code(&mut evm, FEE_REFUND_CALLER);
        (result, code.eip7702_address())
    };
    assert_eq!(run(REQUIRED - 1).0.unwrap_err(), REQUIRED);

    // The delegation is undone when it cannot be paid, unlike the account.
    let (short, delegated_to) = run(REQUIRED + DELEGATION_STATE_GAS - 1);
    let short = short.unwrap();
    assert!(!short.status);
    assert_eq!(delegated_to, None);
    assert_eq!(short.state_gas_spent(), NEW_ACCOUNT_STATE_GAS);
    assert_eq!(short.tx_gas_used(), REQUIRED + DELEGATION_STATE_GAS - 1);

    let (enough, delegated_to) = run(REQUIRED + DELEGATION_STATE_GAS);
    let enough = enough.unwrap();
    assert!(enough.status);
    assert_eq!(delegated_to, Some(delegate));
    assert_eq!(enough.execution_gas_spent(), 15_000 + 7_816);
    let state_gas = NEW_ACCOUNT_STATE_GAS + DELEGATION_STATE_GAS;
    assert_eq!(enough.state_gas_spent(), state_gas);
}

/// Simulations report the charge where a transaction would pay it. They can also run a
/// transaction that pays in ETH for a sender that has none; there is no charge to report then.
#[test]
fn monteverde_simulations_charge_for_the_account_of_the_sender() {
    for (fee_token_id, gas) in [
        (Some(FEE_REFUND_TOKEN_ID), 15_000 + NEW_ACCOUNT_STATE_GAS),
        (Some(0), 15_000),
        (None, 15_000),
    ] {
        let mut env = test_env(MorphHardfork::Monteverde, fee_refund_block());
        env.version
            .features
            .remove(EvmFeatures::FEE_CHARGE | EvmFeatures::BALANCE_CHECK);
        let mut evm = morph_evm(fee_refund_db(U256::from(1)), env);
        let tx = MorphTxEnv {
            gas_limit: 1_000_000,
            fee_token_id,
            ..fee_refund_tx()
        };
        let result = transact(&mut evm, tx, FEE_REFUND_CALLER).unwrap();
        assert_eq!(result.tx_gas_used(), gas, "{fee_token_id:?}");
    }
}

/// Verifies two journaled transient-marker invariants for unmetered `0 -> X` fee slots:
/// 1. A reverting child `CALL` that clears `X -> 0` rolls back the marker consumption, so a
///    subsequent clear in the parent frame still gets no phantom reservoir refill.
/// 2. Once cleared (`X -> 0`), a subsequent `0 -> Y` write in the main frame pays full
///    `SstoreSet` + state gas, and clearing `Y -> 0` again legitimately refills that paid
///    state gas.
#[test]
fn unmetered_fee_created_slot_marker_survives_subcall_revert_and_allows_paid_recreation() {
    let beneficiary_slot = compute_mapping_slot_for_address(U256::ZERO, FEE_REFUND_BENEFICIARY);
    let slot_bytes = beneficiary_slot.to_be_bytes::<32>();

    // 1. The parent calls itself with empty input. The child clears `beneficiary_slot` and
    //    reverts. The parent ignores the revert, burns ~145k gas, then clears the same slot.
    let mut subcall_revert_code = Vec::new();
    // JUMPI to parent path (0x2a) if CALLDATASIZE != 0
    subcall_revert_code.extend_from_slice(&[0x36, 0x60, 0x2a, 0x57]);
    // Child path (offset 4..42, 38 bytes): PUSH0, PUSH32 slot, SSTORE, PUSH0, PUSH0, REVERT
    subcall_revert_code.push(0x5f);
    subcall_revert_code.push(0x7f);
    subcall_revert_code.extend_from_slice(&slot_bytes);
    subcall_revert_code.extend_from_slice(&[0x55, 0x5f, 0x5f, 0xfd]);
    assert_eq!(subcall_revert_code.len(), 0x2a);
    // Parent path (offset 0x2a): JUMPDEST, self-CALL(gas, ADDRESS, 0, 0, 0, 0, 0), POP,
    // 5000-iter loop (JUMPDEST at 0x37), PUSH0, PUSH32 slot, SSTORE, STOP
    subcall_revert_code.extend_from_slice(&[
        0x5b, 0x5f, 0x5f, 0x5f, 0x5f, 0x5f, 0x30, 0x5a, 0xf1, 0x50, 0x61, 0x13, 0x88, 0x5b, 0x60,
        0x01, 0x90, 0x03, 0x80, 0x60, 0x37, 0x57, 0x50, 0x5f, 0x7f,
    ]);
    subcall_revert_code.extend_from_slice(&slot_bytes);
    subcall_revert_code.extend_from_slice(&[0x55, 0x00]);

    let mut db1 = slot_mode_token_db(U256::from(10_000_000u64));
    fund(&mut db1, FEE_REFUND_CALLER, 1);
    insert_contract(&mut db1, FEE_REFUND_TOKEN, Bytes::from(subcall_revert_code));
    let mut evm1 = evm_on(db1, MorphHardfork::Monteverde, fee_refund_block());
    let res1 = transact(
        &mut evm1,
        MorphTxEnv {
            kind: TxKind::Call(FEE_REFUND_TOKEN),
            gas_limit: 400_000,
            gas_price: 10,
            data: Bytes::from_static(&[0x01]),
            ..fee_refund_tx()
        },
        FEE_REFUND_CALLER,
    )
    .expect("subcall-revert tx");
    assert!(res1.status);
    assert!(
        res1.execution_gas_spent() > 140_000,
        "reverting subcall must not allow parent clear to discount execution gas: {}",
        res1.execution_gas_spent()
    );
    assert_eq!(res1.state_gas_spent(), 0);
    assert_eq!(res1.refunded, 0);

    // 2. Paid recreation cycle in one frame: `X -> 0` (unpaid clear), then `0 -> 7` (paid new
    //    slot creation: 10,000 set + 97,920 state gas), then `7 -> 0` (legitimate refill of
    //    97,920 state gas + 10,000 SstoreSetRefund).
    let mut cycle_code = Vec::new();
    // Step 1: SSTORE(slot, 0)
    cycle_code.push(0x5f);
    cycle_code.push(0x7f);
    cycle_code.extend_from_slice(&slot_bytes);
    cycle_code.push(0x55);
    // Step 2: SSTORE(slot, 7)
    cycle_code.extend_from_slice(&[0x60, 0x07, 0x7f]);
    cycle_code.extend_from_slice(&slot_bytes);
    cycle_code.push(0x55);
    // Step 3: SSTORE(slot, 0)
    cycle_code.push(0x5f);
    cycle_code.push(0x7f);
    cycle_code.extend_from_slice(&slot_bytes);
    cycle_code.extend_from_slice(&[0x55, 0x00]);

    let mut db2 = slot_mode_token_db(U256::from(10_000_000u64));
    fund(&mut db2, FEE_REFUND_CALLER, 1);
    insert_contract(&mut db2, FEE_REFUND_TOKEN, Bytes::from(cycle_code));
    let mut evm2_inst = evm_on(db2, MorphHardfork::Monteverde, fee_refund_block());
    let res2 = transact(
        &mut evm2_inst,
        MorphTxEnv {
            kind: TxKind::Call(FEE_REFUND_TOKEN),
            gas_limit: 400_000,
            gas_price: 10,
            ..fee_refund_tx()
        },
        FEE_REFUND_CALLER,
    )
    .expect("recreation-cycle tx");
    assert!(res2.status);
    assert_eq!(
        res2.state_gas_spent(),
        0,
        "state gas paid in 0 -> 7 must be refilled on 7 -> 0"
    );
    assert!(
        res2.refunded > 0,
        "SstoreSetRefund paid in 0 -> 7 must be refunded on 7 -> 0"
    );
}

/// Under Monteverde (`EIP-8037`), a call-mode fee token whose `transfer` initializes multiple
/// fresh (`original == 0`) storage slots during `reimburse_token_fee` must succeed via the
/// internal state-gas reservoir rather than running out of gas and dropping the user's refund.
#[test]
fn call_mode_reimbursement_with_multiple_fresh_storage_writes_succeeds_on_monteverde() {
    // Minimal ERC-20 bytecode (balance slot = `uint256(uint160(account))`) that additionally
    // initializes two fresh checkpoint slots (`0x9001` and `0x9002`) when `CALLER` is
    // `FEE_REFUND_BENEFICIARY` (post-execution reimbursement):
    //   selector = calldataload(0) >> 224
    //   if selector == 0x70a08231 (balanceOf): return sload(calldataload(4))
    //   else (transfer(to, amount)):
    //     sstore(caller, sload(caller) - amount)
    //     sstore(to, sload(to) + amount)
    //     if caller == FEE_REFUND_BENEFICIARY:
    //       sstore(0x9001, 1); sstore(0x9002, 1)
    //     return 1
    let mut code = Vec::new();
    code.extend_from_slice(&[
        0x5f, 0x35, 0x60, 0xe0, 0x1c, // selector
        0x63, 0x70, 0xa0, 0x82, 0x31, 0x14, 0x60, 0x52, 0x57, // JUMPI balanceOf (0x52)
        // transfer(to = calldataload(4), amount = calldataload(36)):
        0x60, 0x24, 0x35, // [amount]
        0x33, 0x54, // [sload(caller), amount]
        0x81, 0x90, 0x03, // [sload(caller) - amount, amount]
        0x33, 0x55, // sstore(caller, new_from); stack: [amount]
        0x60, 0x04, 0x35, // [to, amount]
        0x80, 0x54, // [sload(to), to, amount]
        0x90, 0x91, 0x01, // [amount + sload(to), to]
        0x90, 0x55, // sstore(to, new_to); stack: []
        // if caller != FEE_REFUND_BENEFICIARY jump to return_true (0x49)
        0x33, 0x73,
    ]);
    code.extend_from_slice(FEE_REFUND_BENEFICIARY.as_slice());
    code.extend_from_slice(&[
        0x14, 0x15, 0x60, 0x49, 0x57, // JUMPI 0x49
        0x60, 0x01, 0x61, 0x90, 0x01, 0x55, // sstore(0x9001, 1)
        0x60, 0x01, 0x61, 0x90, 0x02, 0x55, // sstore(0x9002, 1)
    ]);
    assert_eq!(code.len(), 0x49);
    // 0x49: return_true
    code.extend_from_slice(&[0x5b, 0x60, 0x01, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]);
    assert_eq!(code.len(), 0x52);
    // 0x52: balanceOf
    code.extend_from_slice(&[
        0x5b, 0x60, 0x04, 0x35, 0x54, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3,
    ]);

    let initial_tokens = U256::from(100_000_000u64);
    let mut db = fee_refund_db(initial_tokens);
    fund(&mut db, FEE_REFUND_CALLER, 1);
    insert_contract(&mut db, FEE_REFUND_TOKEN, Bytes::from(code));
    // Seed caller balance at `uint256(uint160(FEE_REFUND_CALLER))` matching the contract layout.
    let caller_key = U256::from_be_slice(FEE_REFUND_CALLER.as_slice());
    let beneficiary_key = U256::from_be_slice(FEE_REFUND_BENEFICIARY.as_slice());
    db.insert_account_storage(&FEE_REFUND_TOKEN, &caller_key, &initial_tokens);

    let mut evm = evm_on(db, MorphHardfork::Monteverde, fee_refund_block());
    let gas_limit = 5_000_000u64;
    let gas_price = 10u128;
    let result = transact(
        &mut evm,
        MorphTxEnv {
            gas_limit,
            gas_price,
            ..fee_refund_tx()
        },
        FEE_REFUND_CALLER,
    )
    .expect("call-mode Monteverde tx");
    assert!(result.status);
    assert_eq!(result.tx_gas_used(), 15_000);

    let net_fee = U256::from(result.tx_gas_used()) * U256::from(gas_price);
    let caller_after = evm
        .state_mut()
        .storage_slot_untracked(&FEE_REFUND_TOKEN, &caller_key)
        .unwrap();
    let beneficiary_after = evm
        .state_mut()
        .storage_slot_untracked(&FEE_REFUND_TOKEN, &beneficiary_key)
        .unwrap();
    assert_eq!(
        caller_after,
        initial_tokens - net_fee,
        "unused upfront tokens must be reimbursed to caller"
    );
    assert_eq!(beneficiary_after, net_fee);
}

/// Clearing a checkpoint created by fee deduction must refill the reimbursement's
/// state-gas reservoir even when the fee token uses `DELEGATECALL`.
#[test]
fn monteverde_fee_reimbursement_through_a_proxy_matches_direct_execution() {
    const IMPLEMENTATION: Address = address!("3000000000000000000000000000000000000004");
    const FIRST_NEW_SLOT: u8 = 0xa0;

    fn token_code(fresh: u8) -> Bytes {
        // Insert checkpoint writes just after the ERC20 fixture's transfer JUMPDEST.
        let mut code = fee_refund_slotless_erc20_code().to_vec();
        assert_eq!(code[19], 0x5b);
        let transfer = code.split_off(20);
        code.extend_from_slice(&[
            0x33, 0x41, 0x14, 0x15, // CALLER != COINBASE (deduction)
            0x80, 0x60, 0x90, 0x55, // SSTORE(0x90, is_deduction)
            0x60, 0, 0x57, // skip the new checkpoints on deduction
        ]);
        let jump_target = code.len() - 2;
        for i in 0..fresh {
            code.extend_from_slice(&[0x60, 1, 0x60, FIRST_NEW_SLOT + i, 0x55]);
        }
        code[jump_target] = u8::try_from(code.len()).unwrap();
        code.push(0x5b); // JUMPDEST
        code.extend_from_slice(&transfer);
        code.into()
    }

    let run = |fresh, proxy| {
        let balance = U256::from(100_000_000u64);
        let mut db = fee_refund_db(balance);
        fund(&mut db, FEE_REFUND_CALLER, 1);
        // Only the checkpoint should go from zero to non-zero during deduction.
        db.insert_account_storage(
            &FEE_REFUND_TOKEN,
            &fee_refund_balance_slot(FEE_REFUND_BENEFICIARY),
            &U256::from(1_000),
        );
        let code = token_code(fresh);
        if proxy {
            insert_contract(&mut db, IMPLEMENTATION, code);
            insert_contract(
                &mut db,
                FEE_REFUND_TOKEN,
                delegating_proxy_code(IMPLEMENTATION),
            );
        } else {
            insert_contract(&mut db, FEE_REFUND_TOKEN, code);
        }
        let mut evm = evm_on(db, MorphHardfork::Monteverde, fee_refund_block());
        let tx = MorphTxEnv {
            gas_limit: 5_000_000,
            ..fee_refund_tx()
        };
        let result = transact(&mut evm, tx, FEE_REFUND_CALLER).unwrap();
        assert!(result.status);
        assert_eq!(result.tx_gas_used(), 15_000);

        let caller_slot = fee_refund_balance_slot(FEE_REFUND_CALLER);
        let charged = balance - storage_of(&mut evm, FEE_REFUND_TOKEN, caller_slot);
        let last_slot = U256::from(FIRST_NEW_SLOT + fresh - 1);
        (charged, storage_of(&mut evm, FEE_REFUND_TOKEN, last_slot))
    };

    // Six writes fit without the refill. The seventh needs the cleared slot's 97,920 gas.
    for fresh in [6, 7] {
        let direct = run(fresh, false);
        assert_eq!(
            direct,
            (U256::from(150_000), U256::ONE),
            "direct with {fresh} slots"
        );
        assert_eq!(run(fresh, true), direct, "proxy with {fresh} slots");
    }
}
