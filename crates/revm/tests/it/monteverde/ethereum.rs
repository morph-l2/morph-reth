//! Random standard transactions, executed by evm2's own Ethereum handler and by Morph's.
//!
//! Morph runs every transaction type through its own handler, so each Ethereum rule it takes over
//! has to be wired in by hand. Both handlers must agree on the result, the gas split and the
//! state. The one difference allowed is where the fee goes: Ethereum burns the base fee, Morph
//! pays all of it to the fee vault.

use super::*;
use alloy_consensus::{TxEip1559, TxEip2930, TxEip7702, TxLegacy};
use alloy_eips::eip2930::{AccessList, AccessListItem};
use alloy_primitives::{B256, Log, Signature};
use evm2::{
    BaseEvmTypes, Evm, EvmTypesHost, ExecutionConfig, Precompiles, SpecId, TxResultExt, Version,
    env::BlockEnv,
    ethereum::{LazyTxEip7702, TxEnvelope, ethereum_tx_registry},
    evm::ExecutedTx,
    interpreter::InstrStop,
};
use morph_primitives::{MORPH_TX_TYPE_ID, transaction::morph_transaction::MORPH_TX_VERSION_2};
use std::collections::BTreeMap;

/// Takes seconds in an unoptimized build. Raise it, and use `--release`, after changing the
/// handler or upgrading evm2.
const CASES: u64 = 2_500;

/// Reproducible random numbers (splitmix64).
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number in `0..end`.
    fn below(&mut self, end: u64) -> u64 {
        self.next() % end
    }

    fn between(&mut self, start: u64, end: u64) -> u64 {
        start + self.below(end - start)
    }

    /// True once in `n`.
    fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }

    fn pick<T: Clone>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u64) as usize].clone()
    }
}

const fn numbered(prefix: u8, number: u8) -> Address {
    let mut address = [0; 20];
    address[18] = prefix;
    address[19] = number;
    Address::new(address)
}

const PROGRAMS: [Address; 4] = [
    numbered(0xc0, 1),
    numbered(0xc0, 2),
    numbered(0xc0, 3),
    numbered(0xc0, 4),
];
const NEW_AUTHORITY: Address = numbered(0xa0, 1);
const FUNDED_AUTHORITY: Address = numbered(0xa0, 2);
/// Delegated before the transaction, with nonce 3.
const DELEGATED_AUTHORITY: Address = numbered(0xa0, 3);
const IDENTITY_PRECOMPILE: Address = numbered(0, 4);

/// Accounts for transactions and programs to interact with.
const TARGETS: [Address; 13] = [
    PROGRAMS[0],
    PROGRAMS[1],
    PROGRAMS[2],
    PROGRAMS[3],
    SENDER,
    FEE_VAULT,
    EXISTING,
    ABSENT,
    numbered(0xab, 1),
    NEW_AUTHORITY,
    FUNDED_AUTHORITY,
    DELEGATED_AUTHORITY,
    IDENTITY_PRECOMPILE,
];

/// Random code made of the operations the new gas rules apply to.
fn program(random: &mut Random) -> Vec<u8> {
    let mut code = Vec::new();
    for _ in 0..random.below(7) {
        let target = random.pick(&TARGETS);
        let slot = random.below(3);
        code.extend(match random.below(14) {
            0..=2 => sstore(slot, random.below(3)),
            // Makes the gas left at this point part of the state that is compared.
            3 | 4 => [vec![op::GAS], push(slot + 10), vec![op::SSTORE]].concat(),
            5 => [push(slot), vec![op::SLOAD, op::POP]].concat(),
            6 => {
                let opcode = random.pick(&[op::BALANCE, op::EXTCODESIZE, op::EXTCODEHASH]);
                [push_address(target), vec![opcode, op::POP]].concat()
            }
            7 | 8 => [call_with_value(target, random.below(3)), vec![op::POP]].concat(),
            9 => {
                let gas = random.pick(&[0, 2_300, 30_000, 200_000]);
                [
                    [op::PUSH0; 4].to_vec(),
                    push(random.below(2)),
                    push_address(target),
                    push(gas),
                    vec![op::CALL, op::POP],
                ]
                .concat()
            }
            10 => {
                let opcode = random.pick(&[op::DELEGATECALL, op::STATICCALL]);
                [
                    [op::PUSH0; 4].to_vec(),
                    push_address(random.pick(&PROGRAMS)),
                    vec![op::GAS, opcode, op::POP],
                ]
                .concat()
            }
            11 | 12 => {
                let initcode = random.pick(&[
                    vec![],
                    // Deploys 100 bytes.
                    [push(100u64), vec![op::PUSH0, op::RETURN]].concat(),
                    sstore(slot, 1),
                    [sstore(slot, 1), vec![op::PUSH0, op::PUSH0, op::REVERT]].concat(),
                    [sstore(slot, 1), vec![op::ADDRESS, op::SELFDESTRUCT]].concat(),
                    [push_address(EXISTING), vec![op::SELFDESTRUCT]].concat(),
                    vec![op::INVALID],
                ]);
                let mut word = [0; 32];
                word[..initcode.len()].copy_from_slice(&initcode);
                [
                    vec![op::PUSH32],
                    word.to_vec(),
                    vec![op::PUSH0, op::MSTORE],
                    push(initcode.len()),
                    vec![op::PUSH0],
                    push(random.below(3)),
                    vec![op::CREATE, op::POP],
                ]
                .concat()
            }
            _ => vec![op::PUSH0, op::PUSH0, op::LOG0],
        });
    }
    code.extend(match random.below(40) {
        0..=3 => vec![op::PUSH0, op::PUSH0, op::REVERT],
        4 | 5 => vec![op::INVALID],
        6..=8 => [push_address(random.pick(&TARGETS)), vec![op::SELFDESTRUCT]].concat(),
        9 => {
            let start = code.len() as u64;
            [vec![op::JUMPDEST], push(start), vec![op::JUMP]].concat()
        }
        10..=20 => [vec![op::GAS], return_word()].concat(),
        _ => vec![op::STOP],
    });
    code
}

/// A state with random contracts.
fn random_state(random: &mut Random) -> InMemoryDB {
    let mut db = state();
    for address in PROGRAMS {
        let balance = random.below(8);
        insert_contract(&mut db, address, balance, program(random));
        for slot in 0..3u64 {
            db.insert_account_storage(&address, &U256::from(slot), &U256::from(random.below(3)));
        }
    }
    db.insert_account_info(
        &FUNDED_AUTHORITY,
        AccountInfo::default().with_balance(U256::from(3)),
    );
    db.insert_account_info(
        &DELEGATED_AUTHORITY,
        AccountInfo::default()
            .with_balance(U256::from(3))
            .with_nonce(3)
            .with_code(Bytecode::new_eip7702(PROGRAMS[0])),
    );
    db
}

/// An authorization together with the account its signature recovers to.
#[derive(Clone, Debug)]
struct RandomAuthorization {
    authorization: Authorization,
    authority: Option<Address>,
}

fn random_authorizations(random: &mut Random) -> Vec<RandomAuthorization> {
    let mut nonces = BTreeMap::from([(SENDER, 1), (DELEGATED_AUTHORITY, 3)]);
    (0..random.between(1, 6))
        .map(|_| {
            let authority = random.pick(&[
                Some(NEW_AUTHORITY),
                Some(NEW_AUTHORITY),
                Some(FUNDED_AUTHORITY),
                Some(DELEGATED_AUTHORITY),
                Some(SENDER),
                Some(EXISTING),
                Some(ABSENT),
                // Rejected: it has code of its own.
                Some(PROGRAMS[1]),
                // Rejected: the signature is invalid.
                None,
            ]);
            let nonce = authority.map_or(0, |authority| {
                let next = nonces.entry(authority).or_insert(0);
                let nonce = *next;
                *next += 1;
                nonce
            });
            RandomAuthorization {
                authorization: Authorization {
                    chain_id: U256::from(random.pick(&[CHAIN_ID, CHAIN_ID, CHAIN_ID, 0, 1])),
                    address: random.pick(&[
                        PROGRAMS[0],
                        PROGRAMS[1],
                        PROGRAMS[2],
                        ABSENT,
                        Address::ZERO,
                    ]),
                    nonce: if random.one_in(10) { nonce + 1 } else { nonce },
                },
                authority,
            }
        })
        .collect()
}

/// A transaction that can be built for both handlers.
#[derive(Clone, Debug)]
struct Case {
    tx_type: u8,
    nonce: u64,
    gas_limit: u64,
    max_fee: u128,
    max_priority_fee: u128,
    to: TxKind,
    value: U256,
    input: Bytes,
    access_list: AccessList,
    authorizations: Vec<RandomAuthorization>,
}

impl Case {
    fn random(random: &mut Random) -> Self {
        let tx_type = random.pick(&[0, 1, 2, 4, 4]);
        let to = if tx_type != 4 && random.one_in(5) {
            TxKind::Create
        } else {
            TxKind::Call(random.pick(&TARGETS))
        };
        let input = if to.is_create() {
            program(random)
        } else {
            let byte = random.pick(&[0, 1]);
            vec![byte; random.pick(&[0, 0, 0, 4, 68, 1_000, 5_000])]
        };
        let gas_limit = match random.below(20) {
            0..=4 => random.between(12_000, 60_000),
            5..=11 => random.between(60_000, 700_000),
            12..=15 => random.between(700_000, 5_000_000),
            16..=18 => EXECUTION_GAS_CAP + random.between(0, 2_000_000),
            _ => random.pick(&[BLOCK_GAS_LIMIT, BLOCK_GAS_LIMIT + 1, 1 << 32]),
        };
        let max_fee = u128::from(GAS_PRICE + random.below(5)) - u128::from(random.one_in(40));
        Self {
            tx_type,
            nonce: u64::from(random.one_in(40)),
            gas_limit,
            max_fee,
            max_priority_fee: u128::from(random.below(4)),
            to,
            value: U256::from(if random.one_in(60) {
                SENDER_BALANCE
            } else {
                u128::from(random.below(4))
            }),
            input: input.into(),
            access_list: if tx_type == 0 || random.one_in(2) {
                AccessList::default()
            } else {
                AccessList(
                    (0..random.between(1, 5))
                        .map(|_| AccessListItem {
                            address: random.pick(&TARGETS),
                            storage_keys: (0..random.below(4))
                                .map(|_| B256::from(U256::from(random.below(12))))
                                .collect(),
                        })
                        .collect(),
                )
            },
            authorizations: if tx_type == 4 {
                random_authorizations(random)
            } else {
                vec![]
            },
        }
    }

    fn ethereum(&self) -> TxEnvelope {
        let Self {
            nonce,
            gas_limit,
            max_fee,
            max_priority_fee,
            to,
            value,
            ..
        } = *self;
        let input = self.input.clone();
        let access_list = self.access_list.clone();
        match self.tx_type {
            0 => TxEnvelope::Legacy(TxLegacy {
                chain_id: Some(CHAIN_ID),
                nonce,
                gas_price: max_fee,
                gas_limit,
                to,
                value,
                input,
            }),
            1 => TxEnvelope::Eip2930(TxEip2930 {
                chain_id: CHAIN_ID,
                nonce,
                gas_price: max_fee,
                gas_limit,
                to,
                value,
                access_list,
                input,
            }),
            2 => TxEnvelope::Eip1559(TxEip1559 {
                chain_id: CHAIN_ID,
                nonce,
                gas_limit,
                max_fee_per_gas: max_fee,
                max_priority_fee_per_gas: max_priority_fee,
                to,
                value,
                access_list,
                input,
            }),
            4 => {
                let tx = TxEip7702 {
                    chain_id: CHAIN_ID,
                    nonce,
                    gas_limit,
                    max_fee_per_gas: max_fee,
                    max_priority_fee_per_gas: max_priority_fee,
                    to: *to.to().unwrap(),
                    value,
                    access_list,
                    authorization_list: self
                        .authorizations
                        .iter()
                        .map(|auth| {
                            let signature = Signature::test_signature();
                            auth.authorization.clone().into_signed(signature)
                        })
                        .collect(),
                    input,
                };
                let authorities = self.authorizations.iter().map(|auth| auth.authority);
                TxEnvelope::Eip7702(LazyTxEip7702::from_cached_recovered_authorizations(
                    tx,
                    authorities.collect(),
                ))
            }
            _ => unreachable!("not a transaction type of the generator"),
        }
    }

    fn morph(&self) -> MorphTxEnv {
        MorphTxEnv {
            tx_type: self.tx_type,
            nonce: self.nonce,
            gas_limit: self.gas_limit,
            gas_price: self.max_fee,
            gas_priority_fee: (self.tx_type >= 2).then_some(self.max_priority_fee),
            value: self.value,
            data: self.input.clone(),
            access_list: self.access_list.clone(),
            authorization_list: self
                .authorizations
                .iter()
                .map(|auth| {
                    MorphAuthorization::Recovered(RecoveredAuthorization::new_unchecked(
                        auth.authorization.clone(),
                        auth.authority
                            .map_or(RecoveredAuthority::Invalid, RecoveredAuthority::Valid),
                    ))
                })
                .collect(),
            kind: self.to,
            chain_id: Some(CHAIN_ID),
            ..Default::default()
        }
    }

    /// The same transaction as a MorphTx that pays its fee in ETH.
    fn morph_tx(&self) -> MorphTxEnv {
        MorphTxEnv {
            tx_type: MORPH_TX_TYPE_ID,
            version: Some(MORPH_TX_VERSION_2),
            fee_token_id: Some(0),
            ..self.morph()
        }
    }
}

/// Balance, nonce and code hash of an account, and the slots that changed.
type AccountState = (Option<(U256, u64, B256)>, BTreeMap<U256, U256>);

/// All a transaction did that both handlers have to agree on.
#[derive(Debug, PartialEq, Eq)]
struct Effects {
    status: bool,
    stop: InstrStop,
    output: Bytes,
    created_address: Option<Address>,
    logs: Vec<Log>,
    gas_used: u64,
    execution_gas: u64,
    state_gas: u64,
    refunded: u64,
    /// The changed accounts, except the fee vault.
    accounts: BTreeMap<Address, AccountState>,
}

/// Returns the effects of a transaction and the resulting balance of the fee vault.
fn effects<T, E>(executed: ExecutedTx<'_, '_, T>) -> (Effects, U256)
where
    T: EvmTypesHost<TxResultExt = E>,
{
    let mut fee_vault = U256::ZERO;
    let mut accounts = BTreeMap::new();
    for account in executed.account_changes() {
        if account.address == FEE_VAULT {
            fee_vault = account.current.unwrap().balance;
        } else if account.is_changed() {
            let info = account
                .current
                .map(|info| (info.balance, info.nonce, info.code_hash));
            let slots = account.storage.changed_slots();
            let slots = slots.map(|(slot, value)| (*slot, value.current)).collect();
            accounts.insert(account.address, (info, slots));
        }
    }
    let result: TxResultExt<E> = executed.discard();
    let effects = Effects {
        status: result.status,
        stop: result.stop,
        gas_used: result.tx_gas_used(),
        execution_gas: result.execution_gas_spent(),
        state_gas: result.state_gas_spent(),
        refunded: result.refunded,
        output: result.output,
        created_address: result.created_address,
        logs: result.logs,
        accounts,
    };
    (effects, fee_vault)
}

fn run_on_ethereum(db: InMemoryDB, tx: TxEnvelope) -> HandlerResult<(Effects, U256)> {
    let spec = SpecId::AMSTERDAM;
    let mut version = Version::new(spec);
    version.chain_id = CHAIN_ID;
    let block = BlockEnv::<BaseEvmTypes> {
        number: U256::ONE,
        beneficiary: FEE_VAULT,
        gas_limit: U256::from(BLOCK_GAS_LIMIT),
        basefee: U256::from(GAS_PRICE),
        ..Default::default()
    };
    let mut evm = Evm::<BaseEvmTypes>::new_with_execution_config(
        ExecutionConfig::for_spec_and_version(spec, version),
        spec,
        block,
        ethereum_tx_registry(spec),
        db,
        Precompiles::base(spec),
    );
    let tx = Recovered::new_unchecked(tx, SENDER);
    evm.transact(&tx).map(effects)
}

fn run_on_morph(db: InMemoryDB, tx: MorphTxEnv) -> HandlerResult<(Effects, U256)> {
    let block = MorphBlockEnv {
        number: U256::ONE,
        beneficiary: FEE_VAULT,
        gas_limit: U256::from(BLOCK_GAS_LIMIT),
        basefee: U256::from(GAS_PRICE),
        ..Default::default()
    };
    let env = morph_evm_env(AFTER, CHAIN_ID, BLOCK_GAS_LIMIT, block);
    let mut evm = morph_evm(db, env);
    let tx = Recovered::new_unchecked(tx, SENDER);
    evm.transact(&tx).map(effects)
}

#[test]
fn standard_transactions_match_the_ethereum_handler() {
    // The programs call each other up to the depth limit, which unoptimized builds have no room
    // for on the stack of a test thread.
    std::thread::Builder::new()
        .stack_size(1 << 28)
        .spawn(compare_random_transactions)
        .unwrap()
        .join()
        .unwrap();
}

fn compare_random_transactions() {
    // How often each interesting situation came up, so that the test cannot silently stop
    // covering one.
    let mut seen = BTreeMap::<&str, u64>::new();
    let mut count = |name, happened: bool| *seen.entry(name).or_default() += u64::from(happened);

    for seed in 0..CASES {
        let mut random = Random(seed);
        let db = random_state(&mut random);
        let case = Case::random(&mut random);

        let ethereum = run_on_ethereum(db.clone(), case.ethereum());
        let mut candidates = vec![case.morph()];
        if case.tx_type >= 2 {
            candidates.push(case.morph_tx());
        }
        for tx in candidates {
            let tx_type = tx.tx_type;
            let morph = run_on_morph(db.clone(), tx);
            match (&ethereum, morph) {
                (Ok((expected, ethereum_vault)), Ok((effects, morph_vault))) => {
                    assert_eq!(&effects, expected, "seed {seed}, type {tx_type}: {case:#?}");
                    assert_eq!(
                        morph_vault - ethereum_vault,
                        U256::from(expected.gas_used) * U256::from(GAS_PRICE),
                        "seed {seed}, type {tx_type}: {case:#?}"
                    );
                }
                (Err(_), Err(_)) => {}
                (ethereum, morph) => panic!(
                    "seed {seed}, type {tx_type}: Ethereum {ethereum:?}, Morph {morph:?}, {case:#?}"
                ),
            }
        }

        let Ok((effects, _)) = ethereum else {
            count("invalid", true);
            continue;
        };
        let has_authorizations = !case.authorizations.is_empty();
        count("success", effects.status);
        count("revert", effects.stop == InstrStop::Revert);
        count("state gas", effects.state_gas > 0);
        count("refund", effects.refunded > 0);
        count("creation", effects.created_address.is_some());
        count("reservoir", case.gas_limit > EXECUTION_GAS_CAP);
        count(
            "execution gas cap",
            effects.execution_gas == EXECUTION_GAS_CAP,
        );
        // All the gas of the transaction is gone, and no authorization was applied.
        count(
            "authorizations undone",
            has_authorizations
                && effects.stop == InstrStop::OutOfGas
                && effects.state_gas == 0
                && effects.accounts.keys().eq([&SENDER]),
        );
        count(
            "authorizations kept by a failure",
            has_authorizations && !effects.status && effects.accounts.len() > 1,
        );
        count(
            "calldata floor",
            effects.gas_used == effects.execution_gas && case.input.len() >= 1_000,
        );
    }

    let rare: Vec<_> = seen.iter().filter(|(_, count)| **count < 5).collect();
    assert!(rare.is_empty(), "barely covered: {rare:?} of {seen:?}");
}
