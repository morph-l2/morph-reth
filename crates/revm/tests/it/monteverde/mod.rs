//! Transaction rules of the Monteverde hardfork, observed through whole transactions.
//!
//! - [`rules`] pins every rule next to the behavior it replaces.
//! - [`ethereum`] runs random standard transactions through evm2's own Ethereum handler and through
//!   Morph's, which must agree on everything but where the fee goes.
//! - [`token_fee`] covers what is particular to fees paid with a token.

mod ethereum;
mod rules;
mod token_fee;

use alloy_consensus::transaction::Recovered;
use alloy_eips::eip7702::{Authorization, RecoveredAuthority, RecoveredAuthorization};
use alloy_primitives::{Address, Bytes, TxKind, U256, address};
use evm2::{
    TxResult,
    bytecode::Bytecode,
    evm::{AccountInfo, InMemoryDB},
    interpreter::op,
    registry::HandlerResult,
};
use morph_chainspec::hardfork::MorphHardfork;
use morph_primitives::L1_TX_TYPE_ID;
use morph_revm::{
    MorphAuthorization, MorphBlockEnv, MorphEvm, MorphEvmTypes, MorphTxEnv, morph_evm,
    morph_evm_env,
};

/// The last fork with the old rules.
const BEFORE: MorphHardfork = MorphHardfork::Celadon;
/// The first fork with the new rules.
const AFTER: MorphHardfork = MorphHardfork::Monteverde;

const CHAIN_ID: u64 = 2818;
/// Morph mainnet's block gas limit.
const BLOCK_GAS_LIMIT: u64 = 45_000_000;
/// EIP-7825: the most execution gas one transaction can use.
const EXECUTION_GAS_CAP: u64 = 16_777_216;
/// Base fee of the block and price of every transaction, so that `gas used * GAS_PRICE` is the fee.
const GAS_PRICE: u64 = 1_000_000;

/// EIP-8037 state gas.
const NEW_ACCOUNT_STATE_GAS: u64 = 183_600;
const NEW_SLOT_STATE_GAS: u64 = 97_920;
const DELEGATION_STATE_GAS: u64 = 35_190;

const SENDER: Address = address!("00000000000000000000000000000000000000aa");
const FEE_VAULT: Address = address!("00000000000000000000000000000000000000fe");
/// Holds 1 wei and has no code.
const EXISTING: Address = address!("00000000000000000000000000000000000000bb");
/// Absent from the state.
const ABSENT: Address = address!("00000000000000000000000000000000000000cc");
/// Where tests put the contract they call.
const CONTRACT: Address = address!("00000000000000000000000000000000000000dd");

const SENDER_BALANCE: u128 = 10u128.pow(18);

/// Accounts every test starts with.
fn state() -> InMemoryDB {
    let mut db = InMemoryDB::default();
    db.insert_account_info(
        &SENDER,
        AccountInfo::default().with_balance(U256::from(SENDER_BALANCE)),
    );
    db.insert_account_info(&EXISTING, AccountInfo::default().with_balance(U256::ONE));
    db.insert_account_info(&FEE_VAULT, AccountInfo::default().with_nonce(1));
    db
}

/// [`state`] with a contract at [`CONTRACT`].
fn state_with_contract(code: impl Into<Bytes>) -> InMemoryDB {
    let mut db = state();
    insert_contract(&mut db, CONTRACT, 0, code);
    db
}

fn insert_contract(db: &mut InMemoryDB, address: Address, balance: u64, code: impl Into<Bytes>) {
    db.insert_account_info(
        &address,
        AccountInfo::default()
            .with_balance(U256::from(balance))
            .with_nonce(1)
            .with_code(Bytecode::new_legacy(code.into())),
    );
}

/// A legacy transaction that calls `to`.
fn call(to: Address, gas_limit: u64) -> MorphTxEnv {
    MorphTxEnv {
        gas_limit,
        gas_price: u128::from(GAS_PRICE),
        kind: TxKind::Call(to),
        chain_id: Some(CHAIN_ID),
        ..Default::default()
    }
}

/// A legacy transaction that deploys a contract.
fn create(initcode: impl Into<Bytes>, gas_limit: u64) -> MorphTxEnv {
    MorphTxEnv {
        kind: TxKind::Create,
        data: initcode.into(),
        ..call(Address::ZERO, gas_limit)
    }
}

/// An L1 message that calls `to`.
fn l1_message(to: Address, gas_limit: u64) -> MorphTxEnv {
    MorphTxEnv {
        tx_type: L1_TX_TYPE_ID,
        gas_price: 0,
        ..call(to, gas_limit)
    }
}

/// An authorization of `authority` to run the code of `delegate`.
fn authorization(authority: Address, delegate: Address, auth_nonce: u64) -> MorphAuthorization {
    MorphAuthorization::Recovered(RecoveredAuthorization::new_unchecked(
        Authorization {
            chain_id: U256::from(CHAIN_ID),
            address: delegate,
            nonce: auth_nonce,
        },
        RecoveredAuthority::Valid(authority),
    ))
}

/// The result of a transaction together with the state it left behind.
struct Outcome {
    result: TxResult<MorphEvmTypes>,
    evm: MorphEvm<'static>,
}

impl Outcome {
    fn gas_used(&self) -> u64 {
        self.result.tx_gas_used()
    }

    /// `(execution gas, state gas)`, the transaction's share of the two block gas counters.
    fn block_gas(&self) -> (u64, u64) {
        (
            self.result.execution_gas_spent(),
            self.result.state_gas_spent(),
        )
    }

    fn account(&mut self, address: Address) -> Option<AccountInfo> {
        self.evm
            .state_mut()
            .account_info_untracked(&address)
            .unwrap()
    }

    fn balance(&mut self, address: Address) -> u128 {
        self.account(address)
            .map_or(0, |account| account.balance.to())
    }

    fn nonce(&mut self, address: Address) -> u64 {
        self.account(address).map_or(0, |account| account.nonce)
    }

    fn code(&mut self, address: Address) -> Bytecode {
        self.evm.state_mut().code_untracked(&address).unwrap()
    }

    fn storage(&mut self, address: Address, slot: u64) -> U256 {
        self.evm
            .state_mut()
            .storage_slot_untracked(&address, &U256::from(slot))
            .unwrap()
    }

    /// What the sender paid for gas, given that it also sent `value` away.
    fn fee(&mut self, value: u128) -> u64 {
        let spent = SENDER_BALANCE - value - self.balance(SENDER);
        u64::try_from(spent).unwrap() / GAS_PRICE
    }

    /// The output of a contract that returns one word.
    fn word(&self) -> u64 {
        assert_eq!(self.result.output.len(), 32);
        U256::from_be_slice(&self.result.output).to()
    }
}

/// Runs `tx` in a block with room for `block_gas_limit` gas.
fn try_run(
    spec: MorphHardfork,
    block_gas_limit: u64,
    db: InMemoryDB,
    tx: MorphTxEnv,
) -> HandlerResult<Outcome> {
    let block = MorphBlockEnv {
        number: U256::ONE,
        beneficiary: FEE_VAULT,
        gas_limit: U256::from(block_gas_limit),
        basefee: U256::from(GAS_PRICE),
        ..Default::default()
    };
    let mut evm = morph_evm(db, morph_evm_env(spec, CHAIN_ID, block_gas_limit, block));
    let result = evm
        .transact(&Recovered::new_unchecked(tx, SENDER))
        .map(|executed| executed.commit())?;
    Ok(Outcome { result, evm })
}

fn run(spec: MorphHardfork, db: InMemoryDB, tx: MorphTxEnv) -> Outcome {
    try_run(spec, BLOCK_GAS_LIMIT, db, tx).unwrap()
}

/// `PUSH` of `value` in as few bytes as possible.
fn push(value: impl TryInto<U256, Error: std::fmt::Debug>) -> Vec<u8> {
    let bytes = value.try_into().unwrap().to_be_bytes_trimmed_vec();
    [vec![op::PUSH0 + bytes.len() as u8], bytes].concat()
}

/// `PUSH20` of `address`.
fn push_address(address: Address) -> Vec<u8> {
    [&[op::PUSH20], address.as_slice()].concat()
}

/// Stores `value` in `slot`.
fn sstore(slot: u64, value: u64) -> Vec<u8> {
    [push(value), push(slot), vec![op::SSTORE]].concat()
}

/// Returns the top of the stack.
fn return_word() -> Vec<u8> {
    [
        push(0u64),
        vec![op::MSTORE],
        push(32u64),
        push(0u64),
        vec![op::RETURN],
    ]
    .concat()
}

/// Calls `to` with `value`, all gas and no input, and leaves whether it succeeded on the stack.
fn call_with_value(to: Address, value: u64) -> Vec<u8> {
    [
        [push(0u64), push(0u64), push(0u64), push(0u64)].concat(),
        push(value),
        push_address(to),
        vec![op::GAS, op::CALL],
    ]
    .concat()
}
