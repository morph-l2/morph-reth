//! Fixtures for tests that run transactions, in particular ones that pay their fee with a token.
//!
//! The unit tests of this crate and the integration tests in `tests/it` share them. Outside of
//! unit tests they need the `test-utils` feature.

use crate::{
    L2_TOKEN_REGISTRY_ADDRESS, MorphAuthorization, MorphBlockEnv, MorphEvm, MorphEvmEnv,
    MorphEvmTypes, MorphTxEnv, compute_mapping_slot, compute_mapping_slot_for_address, morph_evm,
    morph_evm_env,
};
use alloy_consensus::transaction::Recovered;
use alloy_eips::eip7702::{Authorization, RecoveredAuthority, RecoveredAuthorization};
use alloy_primitives::{Address, Bytes, Log, TxKind, U256, address};
use evm2::{
    TxResult,
    bytecode::Bytecode,
    evm::{AccountInfo, DynDatabase, InMemoryDB},
    registry::HandlerResult,
};
use morph_chainspec::hardfork::MorphHardfork;
use morph_primitives::MORPH_TX_TYPE_ID;

/// The environment most tests run under: a block with room for any test transaction.
pub fn test_env(spec: MorphHardfork, block: MorphBlockEnv) -> MorphEvmEnv {
    morph_evm_env(spec, 1, 30_000_000, block)
}

/// An EVM over `database`, in the environment of [`test_env`].
pub fn evm_on<'a>(
    database: impl DynDatabase + 'a,
    spec: MorphHardfork,
    block: MorphBlockEnv,
) -> MorphEvm<'a> {
    morph_evm(database, test_env(spec, block))
}

/// Installs `code` at `address`.
pub fn insert_contract(db: &mut InMemoryDB, address: Address, code: Bytes) {
    db.insert_account_info(
        &address,
        AccountInfo::default().with_code(Bytecode::new_legacy(code)),
    );
}

/// Gives `address` an account with `balance` wei and nothing else.
pub fn fund(db: &mut InMemoryDB, address: Address, balance: u64) {
    db.insert_account_info(
        &address,
        AccountInfo::default().with_balance(U256::from(balance)),
    );
}

/// Executes `tx` from `caller` and commits it.
pub fn transact(
    evm: &mut MorphEvm<'_>,
    tx: MorphTxEnv,
    caller: Address,
) -> HandlerResult<TxResult<MorphEvmTypes>> {
    let tx = Recovered::new_unchecked(tx, caller);
    evm.transact(&tx).map(|executed| executed.commit())
}

/// Reads a storage slot without warming it.
pub fn storage_of(evm: &mut MorphEvm<'_>, address: Address, key: U256) -> U256 {
    evm.state_mut()
        .storage_slot_untracked(&address, &key)
        .unwrap()
}

/// Reads the nonce and the code of an account.
pub fn account_nonce_and_code(evm: &mut MorphEvm<'_>, address: Address) -> (u64, Bytecode) {
    let mut account = evm.state_mut().account(&address).unwrap();
    (account.nonce(), account.load_code().unwrap())
}

/// An authorization of `authority` to run the code of `delegate`.
pub fn recovered_authorization(
    authority: Address,
    delegate: Address,
    chain_id: u64,
    auth_nonce: u64,
) -> MorphAuthorization {
    MorphAuthorization::Recovered(RecoveredAuthorization::new_unchecked(
        Authorization {
            chain_id: U256::from(chain_id),
            address: delegate,
            nonce: auth_nonce,
        },
        RecoveredAuthority::Valid(authority),
    ))
}

/// Puts the token registry in state, as it is on every Morph network, unless the test
/// already installed its own registry account.
pub fn insert_token_registry(db: &mut InMemoryDB) {
    if !db.cache.accounts.contains_key(&L2_TOKEN_REGISTRY_ADDRESS) {
        db.insert_account_info(
            &L2_TOKEN_REGISTRY_ADDRESS,
            AccountInfo::default().with_nonce(1),
        );
    }
}

/// Same as [`insert_test_fee_token_config`], with one unit of the token paying for one wei.
pub fn insert_test_fee_token(db: &mut InMemoryDB, token_id: u16, token: Address, is_active: bool) {
    insert_test_fee_token_config(db, token_id, token, is_active, U256::from(1), U256::from(1));
}

/// Registers a fee token without a balance slot, which puts it in call mode.
pub fn insert_test_fee_token_config(
    db: &mut InMemoryDB,
    token_id: u16,
    token: Address,
    is_active: bool,
    price_ratio: U256,
    scale: U256,
) {
    insert_token_registry(db);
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
    status[31] = u8::from(is_active);
    db.insert_account_storage(
        &L2_TOKEN_REGISTRY_ADDRESS,
        &(base + U256::from(2)),
        &U256::from_be_bytes(status),
    );
    db.insert_account_storage(&L2_TOKEN_REGISTRY_ADDRESS, &(base + U256::from(3)), &scale);
    db.insert_account_storage(
        &L2_TOKEN_REGISTRY_ADDRESS,
        &compute_mapping_slot(U256::from(153), &token_id_bytes),
        &price_ratio,
    );
}

/// Id of [`FEE_REFUND_TOKEN`] in the registry.
pub const FEE_REFUND_TOKEN_ID: u16 = 1;
/// Gas limit of [`fee_refund_tx`].
pub const FEE_REFUND_GAS_LIMIT: u64 = 100_000;
/// Gas price of [`fee_refund_tx`].
pub const FEE_REFUND_GAS_PRICE: u128 = 10;
/// `gas_limit * effective_gas_price` (the L1 data fee is zero with an empty
/// gas-price oracle), converted at scale 1 / price_ratio 1.
pub const FEE_REFUND_TOKEN_FEE: u64 = 1_000_000;
/// Pays its fees with [`FEE_REFUND_TOKEN`].
pub const FEE_REFUND_CALLER: Address = address!("1000000000000000000000000000000000000001");
/// The fee token.
pub const FEE_REFUND_TOKEN: Address = address!("3000000000000000000000000000000000000003");
/// Receives the fees.
pub const FEE_REFUND_BENEFICIARY: Address = address!("530000000000000000000000000000000000000a");
/// Plain EOA target: the main frame does nothing beyond intrinsic gas.
pub const FEE_REFUND_TARGET: Address = address!("4200000000000000000000000000000000000042");

/// Minimal call-mode ERC20: `balance[addr]` lives at slot `uint256(addr)` (no
/// keccak), so `CALLER`, `calldataload(4)` and `balanceOf`'s argument all name the
/// same slot. Dispatch is on `CALLDATASIZE`:
/// - 68 bytes => `transfer(address,uint256)`: SSTORE(caller, SLOAD(caller) - amount),
///   SSTORE(to, SLOAD(to) + amount), return `true`.
/// - anything else => `balanceOf(address)`: return SLOAD(calldataload(4)).
pub fn fee_refund_slotless_erc20_code() -> Bytes {
    Bytes::from(vec![
        0x36, // CALLDATASIZE
        0x60, 0x44, // PUSH1 68
        0x14, // EQ
        0x60, 0x13, // PUSH1 19 (transfer JUMPDEST)
        0x57, // JUMPI
        // balanceOf(address)
        0x60, 0x04, // PUSH1 4
        0x35, // CALLDATALOAD
        0x54, // SLOAD
        0x60, 0x00, // PUSH1 0
        0x52, // MSTORE
        0x60, 0x20, // PUSH1 32
        0x60, 0x00, // PUSH1 0
        0xf3, // RETURN
        // transfer(address,uint256)
        0x5b, // JUMPDEST (pc 19)
        0x60, 0x24, // PUSH1 36
        0x35, // CALLDATALOAD  -> amount
        0x80, // DUP1          -> amount amount
        0x33, // CALLER        -> caller amount amount
        0x54, // SLOAD         -> bal_from amount amount
        0x03, // SUB           -> bal_from-amount amount
        0x33, // CALLER        -> caller new_from amount
        0x55, // SSTORE        -> amount
        0x60, 0x04, // PUSH1 4
        0x35, // CALLDATALOAD  -> to amount
        0x80, // DUP1          -> to to amount
        0x54, // SLOAD         -> bal_to to amount
        0x82, // DUP3          -> amount bal_to to amount
        0x01, // ADD           -> new_to to amount
        0x90, // SWAP1         -> to new_to amount
        0x55, // SSTORE        -> amount
        0x50, // POP
        0x60, 0x01, // PUSH1 1
        0x60, 0x00, // PUSH1 0
        0x52, // MSTORE
        0x60, 0x20, // PUSH1 32
        0x60, 0x00, // PUSH1 0
        0xf3, // RETURN
    ])
}

/// Where [`fee_refund_slotless_erc20_code`] keeps the balance of `account`.
pub fn fee_refund_balance_slot(account: Address) -> U256 {
    U256::from_be_bytes(account.into_word().0)
}

/// A state in which [`FEE_REFUND_CALLER`] has tokens but no ETH. [`FEE_REFUND_TOKEN`] is
/// registered in call mode.
pub fn fee_refund_db(payer_token_balance: U256) -> InMemoryDB {
    let mut db = InMemoryDB::default();
    db.insert_account_info(&FEE_REFUND_CALLER, AccountInfo::default());
    insert_contract(&mut db, FEE_REFUND_TOKEN, fee_refund_slotless_erc20_code());
    db.insert_account_storage(
        &FEE_REFUND_TOKEN,
        &fee_refund_balance_slot(FEE_REFUND_CALLER),
        &payer_token_balance,
    );
    // `balanceSlot` word left at zero => call mode (`balance_slot == None`).
    insert_test_fee_token(&mut db, FEE_REFUND_TOKEN_ID, FEE_REFUND_TOKEN, true);
    db
}

/// Registers [`FEE_REFUND_TOKEN`] in slot mode, with its balances in a mapping at slot 0.
pub fn slot_mode_token_db(payer_token_balance: U256) -> InMemoryDB {
    let mut db = InMemoryDB::default();
    db.insert_account_info(&FEE_REFUND_CALLER, AccountInfo::default());
    insert_contract(&mut db, FEE_REFUND_TOKEN, fee_refund_slotless_erc20_code());
    insert_test_fee_token(&mut db, FEE_REFUND_TOKEN_ID, FEE_REFUND_TOKEN, true);

    // The registry stores the balance mapping's slot plus one; zero means call mode.
    let mut token_id = [0u8; 32];
    token_id[30..].copy_from_slice(&FEE_REFUND_TOKEN_ID.to_be_bytes());
    let base = compute_mapping_slot(U256::from(151), &token_id);
    db.insert_account_storage(
        &L2_TOKEN_REGISTRY_ADDRESS,
        &(base + U256::from(1)),
        &U256::from(1),
    );
    db.insert_account_storage(
        &FEE_REFUND_TOKEN,
        &compute_mapping_slot_for_address(U256::ZERO, FEE_REFUND_CALLER),
        &payer_token_balance,
    );
    db
}

/// A block whose fees go to [`FEE_REFUND_BENEFICIARY`].
pub fn fee_refund_block() -> MorphBlockEnv {
    MorphBlockEnv {
        basefee: U256::from(1),
        beneficiary: FEE_REFUND_BENEFICIARY,
        gas_limit: U256::from(30_000_000),
        ..Default::default()
    }
}

/// A MorphTx that calls [`FEE_REFUND_TARGET`] and pays for it with [`FEE_REFUND_TOKEN`].
pub fn fee_refund_tx() -> MorphTxEnv {
    MorphTxEnv {
        tx_type: MORPH_TX_TYPE_ID,
        gas_limit: FEE_REFUND_GAS_LIMIT,
        gas_price: FEE_REFUND_GAS_PRICE,
        kind: TxKind::Call(FEE_REFUND_TARGET),
        fee_token_id: Some(FEE_REFUND_TOKEN_ID),
        ..Default::default()
    }
}

/// Minimal proxy: copies its calldata into memory and `DELEGATECALL`s
/// `implementation`, the way mainnet's call-mode fee tokens reach theirs.
pub fn delegating_proxy_code(implementation: Address) -> Bytes {
    Bytes::from(delegate_body(implementation))
}

/// Body of [`delegating_proxy_code`], for contracts that do something else before it.
pub fn delegate_body(implementation: Address) -> Vec<u8> {
    let mut code = vec![
        0x36, // CALLDATASIZE      (size)
        0x5f, // PUSH0             (offset)
        0x5f, // PUSH0             (destOffset)
        0x37, // CALLDATACOPY
        0x5f, // PUSH0             (retSize)
        0x5f, // PUSH0             (retOffset)
        0x36, // CALLDATASIZE      (argsSize)
        0x5f, // PUSH0             (argsOffset)
        0x73, // PUSH20 implementation
    ];
    code.extend_from_slice(implementation.as_slice());
    code.extend_from_slice(&[
        0x5a, // GAS
        0xf4, // DELEGATECALL
        0x3d, // RETURNDATASIZE    (size)
        0x5f, // PUSH0             (offset)
        0x5f, // PUSH0             (destOffset)
        0x3e, // RETURNDATACOPY
        0x50, // POP               (DELEGATECALL success flag)
        0x3d, // RETURNDATASIZE    (size)
        0x5f, // PUSH0             (offset)
        0xf3, // RETURN
    ]);
    code
}

/// Forwards to `implementation`, emitting `LOG1(topic)` first when called with `transfer`
/// calldata. `balanceOf` runs in a static frame, where a log would halt it.
pub fn logging_token_code(implementation: Address, topic: u8) -> Bytes {
    const DELEGATE: u8 = 13;
    let mut code = vec![
        0x36, // CALLDATASIZE
        0x60, 0x44, // PUSH1 68
        0x14, // EQ
        0x15, // ISZERO
        0x60, DELEGATE, // PUSH1 <delegate>
        0x57,     // JUMPI
        0x60, topic, // PUSH1 topic
        0x5f,  // PUSH0
        0x5f,  // PUSH0
        0xa1,  // LOG1
        0x5b,  // JUMPDEST <delegate>
    ];
    assert_eq!(code.len(), DELEGATE as usize + 1);
    code.extend_from_slice(&delegate_body(implementation));
    Bytes::from(code)
}

/// `LOG1(topic)`, then `REVERT` when `reverts`.
pub fn logging_target_code(topic: u8, reverts: bool) -> Bytes {
    let mut code = vec![
        0x60, topic, // PUSH1 topic
        0x5f,  // PUSH0
        0x5f,  // PUSH0
        0xa1,  // LOG1
    ];
    if reverts {
        code.extend_from_slice(&[0x5f, 0x5f, 0xfd]); // PUSH0; PUSH0; REVERT
    } else {
        code.push(0x00); // STOP
    }
    Bytes::from(code)
}

/// The topic given to [`logging_token_code`] or [`logging_target_code`].
pub fn logged_topic(log: &Log) -> u8 {
    log.topics()[0].0[31]
}

/// Runs a token-fee transaction whose token logs `0xaa` and whose target logs `0xbb`.
pub fn run_logging_token_fee_tx(spec: MorphHardfork, value: u64, reverts: bool) -> Vec<Log> {
    const IMPLEMENTATION: Address = address!("3000000000000000000000000000000000000004");
    let fee = U256::from(FEE_REFUND_TOKEN_FEE);
    let mut db = fee_refund_db(fee);
    fund(&mut db, FEE_REFUND_CALLER, value);
    insert_contract(&mut db, IMPLEMENTATION, fee_refund_slotless_erc20_code());
    insert_contract(
        &mut db,
        FEE_REFUND_TOKEN,
        logging_token_code(IMPLEMENTATION, 0xaa),
    );
    insert_contract(
        &mut db,
        FEE_REFUND_TARGET,
        logging_target_code(0xbb, reverts),
    );

    let tx = MorphTxEnv {
        value: U256::from(value),
        ..fee_refund_tx()
    };
    let mut evm = evm_on(db, spec, fee_refund_block());
    let result = transact(&mut evm, tx, FEE_REFUND_CALLER).expect("token-fee MorphTx must execute");
    assert_eq!(result.status, !reverts);
    result.logs
}
