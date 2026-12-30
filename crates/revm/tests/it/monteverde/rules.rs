//! Every rule Monteverde changes, next to the behavior it replaces.

use super::*;
use alloy_eips::eip2930::{AccessList, AccessListItem};
use alloy_primitives::{B256, Log, address, b256, keccak256};
use evm2::{interpreter::InstrStop, registry::HandlerError};
use morph_primitives::{MORPH_TX_TYPE_ID, transaction::morph_transaction::MORPH_TX_VERSION_2};

/// Code that uses exactly `gas` execution gas and stops.
fn burn(gas: usize) -> Vec<u8> {
    vec![op::JUMPDEST; gas]
}

/// Code that never stops by itself.
const LOOP_FOREVER: [u8; 3] = [op::JUMPDEST, op::PUSH0, op::JUMP];

/// Initcode that deploys `code`, which it carries at its end.
fn deploy(code: &[u8]) -> Vec<u8> {
    let len = push(code.len());
    let header = |offset: usize| {
        [
            len.clone(),
            push(offset),
            vec![op::PUSH0, op::CODECOPY],
            len.clone(),
            vec![op::PUSH0, op::RETURN],
        ]
        .concat()
    };
    [&header(header(1).len()), code].concat()
}

// EIP-2780: intrinsic gas

#[test]
fn base_gas_follows_what_the_transaction_does() {
    let value = |to, value: u64| MorphTxEnv {
        value: U256::from(value),
        ..call(to, 1_000_000)
    };
    for (name, tx, before, after) in [
        (
            "transfer to an account",
            value(EXISTING, 1),
            21_000,
            (21_000, 0),
        ),
        (
            "transfer to a new account",
            value(ABSENT, 1),
            21_000,
            (21_000, NEW_ACCOUNT_STATE_GAS),
        ),
        (
            "call of an account",
            value(EXISTING, 0),
            21_000,
            (15_000, 0),
        ),
        (
            "call of a new account",
            value(ABSENT, 0),
            21_000,
            (15_000, 0),
        ),
        ("transfer to oneself", value(SENDER, 1), 21_000, (12_000, 0)),
        (
            "creation",
            create(vec![], 1_000_000),
            53_000,
            (24_000, NEW_ACCOUNT_STATE_GAS),
        ),
    ] {
        let sent = if tx.kind.to() == Some(&SENDER) {
            0
        } else {
            tx.value.to()
        };

        let mut old = run(BEFORE, state(), tx.clone());
        assert!(old.result.status, "{name}");
        assert_eq!(old.block_gas(), (before, 0), "{name}");
        assert_eq!(old.gas_used(), before, "{name}");
        assert_eq!(old.fee(sent), before, "{name}");

        let mut new = run(AFTER, state(), tx);
        assert!(new.result.status, "{name}");
        assert_eq!(new.block_gas(), after, "{name}");
        assert_eq!(new.gas_used(), after.0 + after.1, "{name}");
        assert_eq!(new.fee(sent), after.0 + after.1, "{name}");
    }
}

/// The new account is paid for while the transaction runs, so its gas limit is still valid. It is
/// included, fails, and costs everything it offered, but the ETH stays.
#[test]
fn transfer_to_a_new_account_with_21000_gas_fails() {
    let tx = MorphTxEnv {
        value: U256::from(7),
        ..call(ABSENT, 21_000)
    };

    let mut old = run(BEFORE, state(), tx.clone());
    assert!(old.result.status);
    assert_eq!(old.balance(ABSENT), 7);

    let mut new = run(AFTER, state(), tx);
    assert!(!new.result.status);
    assert_eq!(new.result.stop, InstrStop::OutOfGas);
    assert_eq!(new.block_gas(), (21_000, 0));
    assert_eq!(new.fee(0), 21_000);
    assert_eq!(new.nonce(SENDER), 1);
    assert_eq!(new.account(ABSENT), None);
    assert!(new.result.logs.is_empty());
}

// EIP-7623 and EIP-7976: calldata floor

/// Checks what the user pays, which the block's own gas counters would not reveal.
#[test]
fn data_heavy_transactions_pay_the_calldata_floor() {
    let tx = |gas_limit| MorphTxEnv {
        data: vec![0; 1_000].into(),
        ..call(EXISTING, gas_limit)
    };

    assert_eq!(run(BEFORE, state(), tx(25_000)).fee(0), 25_000);

    let mut new = run(AFTER, state(), tx(79_000));
    assert!(new.result.status);
    assert_eq!(new.gas_used(), 79_000);
    assert_eq!(new.fee(0), 79_000);
    assert_eq!(new.block_gas(), (79_000, 0));

    // Everything above the floor is returned.
    assert_eq!(run(AFTER, state(), tx(200_000)).fee(0), 79_000);

    let too_low = try_run(AFTER, BLOCK_GAS_LIMIT, state(), tx(78_999)).err();
    assert!(matches!(
        too_low,
        Some(HandlerError::GasLimitBelowFloor {
            required: 79_000,
            got: 78_999
        })
    ));
}

#[test]
fn calldata_floor_does_not_reach_ordinary_calls() {
    let tx = MorphTxEnv {
        data: vec![1; 100].into(),
        ..call(CONTRACT, 1_000_000)
    };
    let db = state_with_contract(burn(500_000));
    assert_eq!(run(BEFORE, db.clone(), tx.clone()).fee(0), 522_600);
    assert_eq!(run(AFTER, db, tx).fee(0), 516_600);
}

/// State gas does not count towards the floor in the block's execution gas, or data could be
/// packed below its price next to new state.
#[test]
fn calldata_floor_binds_the_execution_gas_of_the_block() {
    let tx = MorphTxEnv {
        data: vec![0; 1_000].into(),
        value: U256::ONE,
        ..call(ABSENT, 1_000_000)
    };
    let new = run(AFTER, state(), tx);
    // Base 21,000 and 4,000 of calldata, below the floor of 21,000 + 64,000.
    assert_eq!(new.gas_used(), 25_000 + NEW_ACCOUNT_STATE_GAS);
    assert_eq!(new.block_gas(), (85_000, NEW_ACCOUNT_STATE_GAS));
}

// EIP-7981 and EIP-8038: access lists

/// The surcharge is for the size of the list, so it is due however much gas execution uses.
#[test]
fn access_list_entries_always_pay_for_their_size() {
    let used = |spec, code: Vec<u8>, addresses: usize, keys: usize| {
        let tx = MorphTxEnv {
            tx_type: 1,
            access_list: AccessList(
                (0..addresses)
                    .map(|i| AccessListItem {
                        address: Address::with_last_byte(i as u8 + 1).create(0),
                        storage_keys: if i == 0 {
                            (0..keys).map(|key| B256::from(U256::from(key))).collect()
                        } else {
                            vec![]
                        },
                    })
                    .collect(),
            ),
            ..call(CONTRACT, 5_000_000)
        };
        run(spec, state_with_contract(code), tx).gas_used()
    };

    for execution in [0, 1_700_000] {
        for (spec, address_gas, key_gas) in [(BEFORE, 2_400, 1_900), (AFTER, 4_180, 4_048)] {
            let none = used(spec, burn(execution), 0, 0);
            let addresses = used(spec, burn(execution), 100, 0);
            let keys = used(spec, burn(execution), 100, 50);
            assert_eq!(addresses - none, 100 * address_gas);
            assert_eq!(keys - addresses, 50 * key_gas);
        }
    }
}

// EIP-7825 and EIP-8037: gas limits

#[test]
fn execution_gas_is_capped_except_for_l1_messages() {
    let db = state_with_contract(LOOP_FOREVER);

    for spec in [BEFORE, AFTER] {
        let message = run(spec, db.clone(), l1_message(CONTRACT, 20_000_000));
        assert!(!message.result.status);
        assert_eq!(message.gas_used(), 20_000_000);
    }

    let tx = call(CONTRACT, 20_000_000);
    assert_eq!(run(BEFORE, db.clone(), tx.clone()).fee(0), 20_000_000);
    let mut new = run(AFTER, db, tx);
    assert!(!new.result.status);
    assert_eq!(new.gas_used(), EXECUTION_GAS_CAP);
    assert_eq!(new.fee(0), EXECUTION_GAS_CAP);
}

/// An L1 message that needs more than the cap keeps working.
#[test]
fn l1_messages_can_use_their_whole_gas_limit() {
    let db = state_with_contract(burn(18_000_000));
    assert!(
        run(AFTER, db.clone(), l1_message(CONTRACT, 20_000_000))
            .result
            .status
    );
    assert!(
        run(BEFORE, db.clone(), call(CONTRACT, 20_000_000))
            .result
            .status
    );
    assert!(!run(AFTER, db, call(CONTRACT, 20_000_000)).result.status);
}

/// Gas above the cap is invisible to contracts and pays for new state only.
#[test]
fn gas_above_the_cap_pays_for_state() {
    const SLOTS: u64 = 60;
    let gas_left = |tx| {
        let code = [
            (0..SLOTS).flat_map(|slot| sstore(slot, 1)).collect(),
            vec![op::GAS],
            return_word(),
        ]
        .concat();
        let new = run(AFTER, state_with_contract(code), tx);
        assert!(new.result.status);
        assert_eq!(new.result.state_gas_spent(), SLOTS * NEW_SLOT_STATE_GAS);
        new.word()
    };

    let at_cap = gas_left(call(CONTRACT, EXECUTION_GAS_CAP));
    // Half of the state gas comes from the reservoir, then all of it.
    let state_gas = SLOTS * NEW_SLOT_STATE_GAS;
    assert_eq!(
        gas_left(call(CONTRACT, EXECUTION_GAS_CAP + state_gas / 2)),
        at_cap + state_gas / 2
    );
    for excess in [state_gas, 2 * state_gas] {
        assert_eq!(
            gas_left(call(CONTRACT, EXECUTION_GAS_CAP + excess)),
            at_cap + state_gas
        );
    }

    // An L1 message has no reservoir: `GAS` sees its whole limit, and state gas comes out of it.
    assert_eq!(
        gas_left(l1_message(CONTRACT, EXECUTION_GAS_CAP + state_gas)),
        at_cap + state_gas
    );
    assert_eq!(
        gas_left(l1_message(CONTRACT, EXECUTION_GAS_CAP + 2 * state_gas)),
        at_cap + 2 * state_gas
    );
}

/// Unused gas is returned from both parts of the gas limit.
#[test]
fn unused_reservoir_is_not_charged() {
    let mut new = run(AFTER, state(), call(EXISTING, 40_000_000));
    assert_eq!(new.gas_used(), 15_000);
    assert_eq!(new.fee(0), 15_000);
}

/// What a transaction has to pay before it runs is execution gas, so it cannot exceed the cap
/// however high the gas limit is.
#[test]
fn intrinsic_gas_and_floor_are_capped() {
    // 4,100 addresses cost 17.1 million gas after the fork and 9.8 million before.
    let access_list = AccessList(
        (0..4_100u64)
            .map(|i| AccessListItem {
                address: Address::from_word(keccak256(i.to_be_bytes())),
                storage_keys: vec![],
            })
            .collect(),
    );
    let intrinsic = MorphTxEnv {
        tx_type: 1,
        access_list,
        ..call(EXISTING, 40_000_000)
    };
    // The floor of 270,000 bytes is 17.3 million gas, their ordinary price 1 million.
    let floor = MorphTxEnv {
        data: vec![0; 270_000].into(),
        ..call(EXISTING, 40_000_000)
    };
    for (tx, required) in [
        (intrinsic, 15_000 + 4_100 * 4_180),
        (floor, 15_000 + 270_000 * 64),
    ] {
        assert!(run(BEFORE, state(), tx.clone()).result.status);
        match try_run(AFTER, BLOCK_GAS_LIMIT, state(), tx).err() {
            Some(HandlerError::IntrinsicGasGreaterThanCap { required: got, cap }) => {
                assert_eq!((got, cap), (required, EXECUTION_GAS_CAP));
            }
            other => panic!("{other:?}"),
        }
    }
}

// EIP-8037 and EIP-8038: state

#[test]
fn storage_writes_are_priced_by_what_they_leave_behind() {
    let used = |spec, code: Vec<u8>| {
        let mut db = state_with_contract(code);
        db.insert_account_storage(&CONTRACT, &U256::from(9), &U256::ONE);
        let outcome = run(spec, db, call(CONTRACT, 1_000_000));
        assert!(outcome.result.status);
        (outcome.block_gas(), outcome.result.refunded)
    };
    let (before, after) = (21_000, 15_000);

    // Cold access 2,100. A new slot costs 20,000 before, and 10,000 plus state gas after.
    let new_slot = sstore(1, 2);
    assert_eq!(used(BEFORE, new_slot.clone()), ((before + 22_106, 0), 0));
    assert_eq!(
        used(AFTER, new_slot),
        ((after + 12_106, NEW_SLOT_STATE_GAS), 0)
    );

    // Changing a slot.
    let change = sstore(9, 2);
    assert_eq!(used(BEFORE, change.clone()), ((before + 5_006, 0), 0));
    assert_eq!(used(AFTER, change), ((after + 12_106, 0), 0));

    // Clearing a slot. Block gas is not reduced by the refund, which is capped at a fifth.
    let clear = sstore(9, 0);
    assert_eq!(used(BEFORE, clear.clone()), ((before + 5_005, 0), 4_800));
    assert_eq!(
        used(AFTER, clear),
        ((after + 12_105, 0), (after + 12_105) / 5)
    );

    // A slot that is empty again when the transaction ends costs no state gas.
    let undone = [sstore(1, 2), sstore(1, 0)].concat();
    assert_eq!(used(AFTER, undone).0.1, 0);
}

/// The gas a user pays and the gas a block counts part ways with refunds.
#[test]
fn refunds_lower_the_fee_but_not_the_gas_of_the_block() {
    let mut db = state_with_contract(sstore(9, 0));
    db.insert_account_storage(&CONTRACT, &U256::from(9), &U256::ONE);
    let mut new = run(AFTER, db, call(CONTRACT, 100_000));
    assert_eq!(new.block_gas(), (27_105, 0));
    assert_eq!(new.gas_used(), 27_105 - 27_105 / 5);
    assert_eq!(new.fee(0), 27_105 - 27_105 / 5);
}

#[test]
fn reverted_state_costs_no_state_gas() {
    let code = [sstore(1, 1), push(0u64), push(0u64), vec![op::REVERT]].concat();
    let new = run(AFTER, state_with_contract(code), call(CONTRACT, 1_000_000));
    assert!(new.result.is_revert());
    assert_eq!(new.block_gas(), (15_000 + 12_106 + 4, 0));
}

// L1 messages

#[test]
fn l1_messages_pay_state_gas_from_their_gas_limit() {
    let db = state_with_contract(sstore(1, 1));
    // Enough before the fork, but not for the new slot after it.
    let message = |gas_limit| l1_message(CONTRACT, gas_limit);
    assert!(run(BEFORE, db.clone(), message(100_000)).result.status);

    let mut failed = run(AFTER, db.clone(), message(100_000));
    assert!(!failed.result.status);
    assert_eq!(failed.block_gas(), (100_000, 0));
    assert_eq!(failed.storage(CONTRACT, 1), U256::ZERO);
    assert_eq!(failed.nonce(SENDER), 1);

    let new = run(AFTER, db, message(200_000));
    assert!(new.result.status);
    assert_eq!(new.block_gas(), (27_106, NEW_SLOT_STATE_GAS));
}

/// Their data was paid for on L1, and a message cannot be rejected for its gas limit.
#[test]
fn l1_messages_have_no_calldata_floor() {
    let message = |gas_limit| MorphTxEnv {
        data: vec![0; 1_000].into(),
        ..l1_message(EXISTING, gas_limit)
    };
    let new = run(AFTER, state(), message(50_000));
    assert!(new.result.status);
    assert_eq!(new.block_gas(), (19_000, 0));
    assert_eq!(new.gas_used(), 19_000);

    // Even a limit below the intrinsic gas is included, and runs without any gas.
    let mut new = run(AFTER, state(), message(18_999));
    assert_eq!(new.gas_used(), 18_999);
    assert_eq!(new.nonce(SENDER), 1);
}

#[test]
fn l1_messages_get_no_refund() {
    for (spec, gas) in [(BEFORE, 26_005), (AFTER, 27_105)] {
        let mut db = state_with_contract(sstore(9, 0));
        db.insert_account_storage(&CONTRACT, &U256::from(9), &U256::ONE);
        let message = run(spec, db, l1_message(CONTRACT, 100_000));
        assert_eq!(message.gas_used(), gas);
        assert_eq!(message.result.refunded, 0);
    }
}

/// A deposit to a new account is the case most likely to run out of gas after the fork.
#[test]
fn l1_message_to_a_new_account_pays_for_the_account() {
    let deposit = |gas_limit| MorphTxEnv {
        value: U256::from(5),
        ..l1_message(ABSENT, gas_limit)
    };
    assert!(run(BEFORE, state(), deposit(21_000)).result.status);

    let mut failed = run(AFTER, state(), deposit(204_599));
    assert!(!failed.result.status);
    assert_eq!(failed.gas_used(), 204_599);
    assert_eq!(failed.balance(SENDER), SENDER_BALANCE);
    assert_eq!(failed.account(ABSENT), None);

    let mut new = run(AFTER, state(), deposit(204_600));
    assert!(new.result.status);
    assert_eq!(new.block_gas(), (21_000, NEW_ACCOUNT_STATE_GAS));
    assert_eq!(new.balance(ABSENT), 5);
}

/// A message can come from an L1 account that was never used on L2. Its nonce creates the account
/// here, which the message does not pay for: it has to be included in any case.
#[test]
fn l1_messages_do_not_pay_for_the_account_of_their_sender() {
    for (spec, block_gas) in [(BEFORE, (43_106, 0)), (AFTER, (27_106, NEW_SLOT_STATE_GAS))] {
        let mut db = InMemoryDB::default();
        insert_contract(&mut db, CONTRACT, 0, sstore(1, 1));
        let mut message = run(spec, db, l1_message(CONTRACT, 200_000));
        assert!(message.result.status);
        assert_eq!(message.block_gas(), block_gas);
        assert_eq!(message.nonce(SENDER), 1);
    }
}

// EIP-7702

const DELEGATE: Address = address!("0000000000000000000000000000000000000d1e");
const AUTHORITY: Address = address!("0000000000000000000000000000000000000a01");
const OTHER_AUTHORITY: Address = address!("0000000000000000000000000000000000000a02");

/// The two transaction types that carry authorizations.
fn with_authorizations(
    to: Address,
    gas_limit: u64,
    authorization_list: Vec<MorphAuthorization>,
) -> [MorphTxEnv; 2] {
    let set_code = MorphTxEnv {
        tx_type: 4,
        gas_priority_fee: Some(0),
        authorization_list,
        ..call(to, gas_limit)
    };
    let morph = MorphTxEnv {
        tx_type: MORPH_TX_TYPE_ID,
        version: Some(MORPH_TX_VERSION_2),
        fee_token_id: Some(0),
        ..set_code.clone()
    };
    [set_code, morph]
}

#[test]
fn authorizations_pay_for_what_they_change() {
    for (exists, before, after_execution, after_state) in [
        // 15,000 + 7,816, then 9,000 to write the account.
        (true, 36_800, 31_816, DELEGATION_STATE_GAS),
        (
            false,
            46_000,
            31_816,
            NEW_ACCOUNT_STATE_GAS + DELEGATION_STATE_GAS,
        ),
    ] {
        let mut db = state();
        if exists {
            db.insert_account_info(&AUTHORITY, AccountInfo::default().with_balance(U256::ONE));
        }
        let list = vec![authorization(AUTHORITY, DELEGATE, 0)];
        for tx in with_authorizations(EXISTING, 1_000_000, list) {
            assert_eq!(run(BEFORE, db.clone(), tx.clone()).fee(0), before);

            let mut new = run(AFTER, db.clone(), tx);
            assert!(new.result.status);
            assert_eq!(new.block_gas(), (after_execution, after_state));
            assert_eq!(new.fee(0), after_execution + after_state);
            assert_eq!(new.code(AUTHORITY).eip7702_address(), Some(DELEGATE));
            assert_eq!(new.nonce(AUTHORITY), 1);
        }
    }
}

/// Gas that runs out before the first frame starts undoes every delegation of the transaction.
#[test]
fn authorizations_are_undone_when_they_cannot_be_paid() {
    const INTRINSIC: u64 = 15_000 + 2 * 7_816;
    const PER_NEW_AUTHORITY: u64 = NEW_ACCOUNT_STATE_GAS + 9_000 + DELEGATION_STATE_GAS;
    let list = || {
        vec![
            authorization(AUTHORITY, DELEGATE, 0),
            authorization(OTHER_AUTHORITY, DELEGATE, 0),
        ]
    };

    // One gas short of paying for the second authorization.
    let short = INTRINSIC + 2 * PER_NEW_AUTHORITY - 1;
    for tx in with_authorizations(EXISTING, short, list()) {
        let mut new = run(AFTER, state(), tx);
        assert!(!new.result.status);
        assert_eq!(new.result.stop, InstrStop::OutOfGas);
        assert_eq!(new.block_gas(), (short, 0));
        assert_eq!(new.fee(0), short);
        assert_eq!(new.nonce(SENDER), 1);
        assert_eq!(new.account(AUTHORITY), None);
        assert_eq!(new.account(OTHER_AUTHORITY), None);
    }
    for tx in with_authorizations(EXISTING, short + 1, list()) {
        let mut new = run(AFTER, state(), tx);
        assert!(new.result.status);
        assert_eq!(new.code(OTHER_AUTHORITY).eip7702_address(), Some(DELEGATE));
    }

    // Both authorizations are paid for, but not the account the value would create.
    let short = INTRINSIC + 6_000 + 2 * PER_NEW_AUTHORITY + NEW_ACCOUNT_STATE_GAS - 1;
    for tx in with_authorizations(ABSENT, short, list()) {
        let tx = MorphTxEnv {
            value: U256::ONE,
            ..tx
        };
        let mut new = run(AFTER, state(), tx);
        assert!(!new.result.status);
        assert_eq!(new.block_gas(), (short, 0));
        assert_eq!(new.fee(0), short);
        assert_eq!(new.account(AUTHORITY), None);
        assert_eq!(new.account(ABSENT), None);
    }
}

/// Once the first frame runs, its failure leaves the delegations and what was paid for them.
#[test]
fn authorizations_survive_a_failed_call() {
    let list = vec![authorization(AUTHORITY, DELEGATE, 0)];
    for tx in with_authorizations(CONTRACT, 1_000_000, list) {
        let mut new = run(AFTER, state_with_contract(LOOP_FOREVER), tx);
        assert!(!new.result.status);
        assert_eq!(new.gas_used(), 1_000_000);
        assert_eq!(
            new.result.state_gas_spent(),
            NEW_ACCOUNT_STATE_GAS + DELEGATION_STATE_GAS
        );
        assert_eq!(new.code(AUTHORITY).eip7702_address(), Some(DELEGATE));
        assert_eq!(new.nonce(AUTHORITY), 1);
    }
}

// EIP-6780 and EIP-8246: SELFDESTRUCT

/// Sends the contract's balance to `heir`, or to itself, and writes a slot before that.
fn destruct(heir: Option<Address>) -> Vec<u8> {
    let heir = heir.map_or(vec![op::ADDRESS], push_address);
    [sstore(1, 1), heir, vec![op::SELFDESTRUCT]].concat()
}

/// Creates a contract that runs `code` with the value of the call, and calls it once.
fn create_and_call(code: &[u8]) -> Vec<u8> {
    let initcode = deploy(code);
    let tail = |offset: usize| {
        [
            push(initcode.len()),
            push(offset),
            push(0u64),
            vec![op::CODECOPY],
            push(initcode.len()),
            vec![op::PUSH0, op::CALLVALUE, op::CREATE],
            [op::PUSH0; 5].to_vec(),
            vec![op::DUP6, op::GAS, op::CALL, op::STOP],
        ]
        .concat()
    };
    [tail(tail(1).len()), initcode].concat()
}

#[test]
fn selfdestruct_of_an_older_contract_only_moves_its_balance() {
    for heir in [Some(EXISTING), None] {
        let mut db = state();
        insert_contract(&mut db, CONTRACT, 5, destruct(heir));
        db.insert_account_storage(&CONTRACT, &U256::from(9), &U256::from(3));
        let tx = call(CONTRACT, 500_000);

        let mut old = run(BEFORE, db.clone(), tx.clone());
        assert!(!old.result.status);
        assert_eq!(old.gas_used(), 500_000);
        assert_eq!(old.balance(CONTRACT), 5);

        let mut new = run(AFTER, db, tx);
        assert!(new.result.status);
        assert_eq!(new.balance(CONTRACT), if heir.is_some() { 0 } else { 5 });
        assert_eq!(new.balance(EXISTING), if heir.is_some() { 6 } else { 1 });
        assert_eq!(new.nonce(CONTRACT), 1);
        assert_eq!(new.code(CONTRACT).original_bytes(), destruct(heir));
        assert_eq!(new.storage(CONTRACT, 1), U256::ONE);
        assert_eq!(new.storage(CONTRACT, 9), U256::from(3));
    }
}

#[test]
fn selfdestruct_deletes_a_contract_of_the_same_transaction() {
    let created = CONTRACT.create(1);
    for heir in [Some(EXISTING), None] {
        let db = state_with_contract(create_and_call(&destruct(heir)));
        let tx = MorphTxEnv {
            value: U256::from(5),
            ..call(CONTRACT, 2_000_000)
        };

        // The contract stays, because the call that would have destroyed it fails.
        let mut old = run(BEFORE, db.clone(), tx.clone());
        assert!(old.result.status);
        assert_eq!(old.balance(created), 5);
        assert_eq!(old.code(created).original_bytes(), destruct(heir));

        let mut new = run(AFTER, db, tx);
        assert!(new.result.status);
        assert_eq!(new.storage(created, 1), U256::ZERO);
        assert!(new.code(created).is_empty());
        assert_eq!(new.nonce(created), 0);
        if heir.is_some() {
            assert_eq!(new.account(created), None);
            assert_eq!(new.balance(EXISTING), 6);
        } else {
            // Nothing is burned: the balance outlives the contract.
            assert_eq!(new.balance(created), 5);
        }
    }
}

// EIP-7708: ETH transfer logs

const SYSTEM_ADDRESS: Address = address!("fffffffffffffffffffffffffffffffffffffffe");
const TRANSFER_TOPIC: B256 =
    b256!("ddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef");

fn transfer_log(from: Address, to: Address, value: u64) -> Log {
    Log::new_unchecked(
        SYSTEM_ADDRESS,
        vec![TRANSFER_TOPIC, from.into_word(), to.into_word()],
        U256::from(value).to_be_bytes_vec().into(),
    )
}

/// An empty log of the contract under test.
fn contract_log() -> Log {
    Log::new_unchecked(CONTRACT, vec![], Bytes::new())
}

const EMIT_LOG: [u8; 3] = [op::PUSH0, op::PUSH0, op::LOG0];

/// Runs `code` at [`CONTRACT`] with a call that carries `value`.
fn logs(spec: MorphHardfork, code: Vec<u8>, value: u64) -> Vec<Log> {
    let tx = MorphTxEnv {
        value: U256::from(value),
        ..call(CONTRACT, 2_000_000)
    };
    run(spec, state_with_contract(code), tx).result.logs
}

#[test]
fn eth_transfers_are_logged_in_the_order_they_happen() {
    let code = [EMIT_LOG.to_vec(), call_with_value(EXISTING, 3)].concat();
    assert_eq!(logs(BEFORE, code.clone(), 10), [contract_log()]);
    assert_eq!(
        logs(AFTER, code, 10),
        [
            transfer_log(SENDER, CONTRACT, 10),
            contract_log(),
            transfer_log(CONTRACT, EXISTING, 3),
        ]
    );
}

#[test]
fn creations_and_selfdestructs_log_their_transfers() {
    let created = CONTRACT.create(1);
    assert_eq!(
        logs(AFTER, create_and_call(&destruct(Some(EXISTING))), 5),
        [
            transfer_log(SENDER, CONTRACT, 5),
            transfer_log(CONTRACT, created, 5),
            transfer_log(created, EXISTING, 5),
        ]
    );
    // Keeping the balance is not a transfer.
    assert_eq!(
        logs(AFTER, create_and_call(&destruct(None)), 5),
        [
            transfer_log(SENDER, CONTRACT, 5),
            transfer_log(CONTRACT, created, 5),
        ]
    );

    let tx = MorphTxEnv {
        value: U256::from(5),
        ..create(vec![], 1_000_000)
    };
    assert_eq!(
        run(AFTER, state(), tx).result.logs,
        [transfer_log(SENDER, SENDER.create(0), 5)]
    );
}

/// The transactions here pay fees, which are never logged either.
#[test]
fn nothing_is_logged_without_a_transfer() {
    // No value.
    assert_eq!(logs(AFTER, call_with_value(EXISTING, 0), 0), []);

    // To oneself, from a contract and from the sender.
    assert_eq!(
        logs(AFTER, call_with_value(CONTRACT, 0), 1),
        [transfer_log(SENDER, CONTRACT, 1)]
    );
    let to_self = MorphTxEnv {
        value: U256::ONE,
        ..call(SENDER, 100_000)
    };
    assert_eq!(run(AFTER, state(), to_self).result.logs, []);

    // Undone by a revert, of the transaction and of an inner call only.
    let revert = [op::PUSH0, op::PUSH0, op::REVERT];
    let all = [&call_with_value(EXISTING, 1)[..], &EMIT_LOG, &revert].concat();
    assert_eq!(logs(AFTER, all, 5), []);

    let mut db = state_with_contract(call_with_value(DELEGATE, 2));
    insert_contract(
        &mut db,
        DELEGATE,
        0,
        [&call_with_value(EXISTING, 1)[..], &revert].concat(),
    );
    let tx = MorphTxEnv {
        value: U256::from(5),
        ..call(CONTRACT, 2_000_000)
    };
    assert_eq!(
        run(AFTER, db, tx).result.logs,
        [transfer_log(SENDER, CONTRACT, 5)]
    );
}

/// ETH that arrives with an L1 deposit is logged like any other.
#[test]
fn l1_messages_log_their_transfer() {
    let deposit = MorphTxEnv {
        value: U256::from(5),
        ..l1_message(EXISTING, 100_000)
    };
    assert_eq!(run(BEFORE, state(), deposit.clone()).result.logs, []);
    assert_eq!(
        run(AFTER, state(), deposit).result.logs,
        [transfer_log(SENDER, EXISTING, 5)]
    );
}

// EIP-7843 and EIP-8024: opcodes

#[test]
fn only_the_stack_opcodes_are_new() {
    let items: Vec<u8> = (1u64..=18).flat_map(push).collect();
    for (name, code, before, after) in [
        (
            "DUPN",
            [&items[..], &[op::DUPN, 0x80]].concat(),
            false,
            true,
        ),
        (
            "SWAPN",
            [&items[..], &[op::SWAPN, 0x80]].concat(),
            false,
            true,
        ),
        (
            "EXCHANGE",
            [&items[..], &[op::EXCHANGE, 0x8e]].concat(),
            false,
            true,
        ),
        // Morph has no beacon chain and no blobs to report on.
        ("SLOTNUM", vec![op::SLOTNUM], false, false),
        ("BLOBHASH", vec![op::PUSH0, op::BLOBHASH], false, false),
        ("BLOBBASEFEE", vec![op::BLOBBASEFEE], false, false),
        // From Osaka, for comparison.
        ("CLZ", vec![op::PUSH0, op::CLZ], true, true),
    ] {
        for (spec, works) in [(BEFORE, before), (AFTER, after)] {
            let db = state_with_contract(code.clone());
            let outcome = run(spec, db, call(CONTRACT, 100_000));
            assert_eq!(outcome.result.status, works, "{name} in {spec:?}");
            // An invalid opcode takes all the gas.
            assert_eq!(outcome.gas_used() == 100_000, !works, "{name} in {spec:?}");
        }
    }
}

// EIP-7954: code size

/// Whether a contract of `size` bytes can be deployed with all the gas of a block.
fn deployable(spec: MorphHardfork, block_gas_limit: u64, size: usize) -> bool {
    // Not a zero byte, so that the calldata costs what that of a real contract does.
    let code = vec![op::JUMPDEST; size];
    let tx = create(deploy(&code), block_gas_limit);
    let mut outcome = try_run(spec, block_gas_limit, state(), tx).unwrap();
    let deployed = outcome.code(SENDER.create(0)).original_bytes().len();
    assert_eq!(deployed, if outcome.result.status { size } else { 0 });
    outcome.result.status
}

#[test]
fn contracts_can_be_64_kib() {
    // Deploying 64 KiB takes more gas than a mainnet block has.
    const BLOCK_GAS_LIMIT: u64 = 102_000_000;
    for (spec, limit) in [(BEFORE, 24 * 1024), (AFTER, 64 * 1024)] {
        assert!(deployable(spec, BLOCK_GAS_LIMIT, limit));
        assert!(!deployable(spec, BLOCK_GAS_LIMIT, limit + 1));
    }
}

/// On mainnet the gas of a block limits contracts well before their size does.
#[test]
fn a_mainnet_block_fits_a_contract_of_28_kib() {
    assert!(deployable(AFTER, BLOCK_GAS_LIMIT, 28_963));
    assert!(!deployable(AFTER, BLOCK_GAS_LIMIT, 28_964));
}

#[test]
fn initcode_can_be_128_kib() {
    for (spec, limit) in [(BEFORE, 48 * 1024), (AFTER, 128 * 1024)] {
        let run = |size| {
            let tx = create(vec![0; size], 30_000_000);
            try_run(spec, BLOCK_GAS_LIMIT, state(), tx)
        };
        assert!(run(limit).is_ok());
        assert!(matches!(
            run(limit + 1).err(),
            Some(HandlerError::CreateInitCodeSizeLimit { limit: got, .. }) if got == limit
        ));
    }
}

// Post-quantum precompiles

/// Before the fork the addresses are ordinary empty accounts: a call succeeds and returns
/// nothing, so a contract has to check the returned word.
#[test]
fn signature_precompiles_answer_from_the_fork_on() {
    #[derive(serde::Deserialize)]
    struct Suite {
        groups: Vec<Group>,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Group {
        public_key: Bytes,
        tests: Vec<Vector>,
    }
    #[derive(serde::Deserialize)]
    struct Vector {
        message: Bytes,
        signature: Bytes,
    }
    let suite: Suite = serde_json::from_str(include_str!(
        "../../../testdata/pq/eip8538_slh_dsa_sha2_128s.json"
    ))
    .unwrap();
    let Group { public_key, tests } = &suite.groups[0];
    let slh_dsa = address!("0000000000000000000000000000000000000115");
    let ml_dsa = address!("0000000000000000000000000000000000000113");

    let verify = |spec, to, input: Vec<u8>| {
        let tx = MorphTxEnv {
            data: input.into(),
            ..call(to, 1_000_000)
        };
        let outcome = run(spec, state(), tx);
        assert!(outcome.result.status);
        outcome
    };
    for (vector, valid) in tests.iter().zip([1, 0]) {
        let input = [&public_key[..], &vector.signature, &vector.message].concat();
        assert!(
            verify(BEFORE, slh_dsa, input.clone())
                .result
                .output
                .is_empty()
        );
        let new = verify(AFTER, slh_dsa, input.clone());
        assert_eq!(new.word(), valid);
        // The data costs more than the verification, so the price of the precompile is hidden.
        assert_eq!(new.gas_used(), 15_000 + 64 * input.len() as u64);
    }

    assert!(verify(BEFORE, ml_dsa, vec![]).result.output.is_empty());
    let new = verify(AFTER, ml_dsa, vec![]);
    assert_eq!(new.word(), 0);
    assert_eq!(new.gas_used(), 15_000 + 17_000);
}
