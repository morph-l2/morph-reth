//! The Monteverde hardfork on running nodes: its boundary, block packing, the pool and the RPC.
//!
//! What each rule charges is covered by the unit tests of the crates that implement it. The
//! scenarios here are about the parts of a node agreeing with each other.

use alloy_consensus::{BlockHeader, Sealable, SignableTransaction, TxEip1559, TxReceipt};
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, B256, Bytes, TxKind, U64, U256, address, hex, keccak256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use morph_node::test_utils::{
    L1MessageBuilder, MorphTestNode, MorphTxBuilder, TEST_TOKEN_ADDRESS, TEST_TOKEN_ID,
    TestNodeBuilder, sign_authorization, test_token_balance_slot, wallet_at_index,
};
use morph_payload_types::{AssembleL2BlockParams, ExecutableL2Data};
use morph_primitives::{MorphHeader, MorphReceipt, MorphTxEnvelope};
use reth_payload_primitives::BuiltPayload;
use reth_provider::{BlockReaderIdExt, ReceiptProvider, StateProviderFactory};
use serde_json::{Value, json};

use super::helpers::{
    assemble_l2_block, build_block_no_submit, canonical_block, canonical_snapshot,
    craft_and_try_import_block, import_l2_block, safe_data_from, transaction_hashes,
    wait_until_evicted,
};

/// Uses all the gas it is called with: `JUMPDEST; PUSH0; JUMP`.
const BURNER: Address = address!("00000000000000000000000000000000000b0001");
/// Loops 700,000 times, which takes 18.2 million gas, and stops.
const LONG_LOOP: Address = address!("00000000000000000000000000000000000b0002");
const LONG_LOOP_CODE: &str = "0x620aae605b600190038060045700";
const EXECUTION_GAS_CAP: u64 = 16_777_216;
const NEW_ACCOUNT_STATE_GAS: u64 = 183_600;

/// EIP-7708 logs ETH transfers under this address, with the topic of ERC-20 transfers.
const SYSTEM_ADDRESS: Address = address!("fffffffffffffffffffffffffffffffffffffffe");

/// An address no test has used, so that sending ETH to it creates an account.
fn new_account(index: u64) -> Address {
    Address::from_word(keccak256(index.to_be_bytes()))
}

/// A signed EIP-1559 transaction.
fn transaction(
    signer: &PrivateKeySigner,
    tx_nonce: u64,
    gas_limit: u64,
    to: impl Into<TxKind>,
    value: u64,
    input: Vec<u8>,
) -> Bytes {
    let tx = TxEip1559 {
        chain_id: signer.chain_id().expect("test signers have a chain id"),
        nonce: tx_nonce,
        gas_limit,
        max_fee_per_gas: 20_000_000_000,
        max_priority_fee_per_gas: 20_000_000_000,
        to: to.into(),
        value: U256::from(value),
        access_list: Default::default(),
        input: input.into(),
    };
    let signature = signer.sign_hash_sync(&tx.signature_hash()).unwrap();
    MorphTxEnvelope::Eip1559(tx.into_signed(signature))
        .encoded_2718()
        .into()
}

/// Builds the next block, one second after the last, from `supplied` and the pool. Imports it
/// on the node that built it.
async fn produce(node: &MorphTestNode, supplied: Vec<Bytes>) -> eyre::Result<ExecutableL2Data> {
    let head = node
        .inner
        .provider
        .latest_header()?
        .ok_or_else(|| eyre::eyre!("canonical head is missing"))?;
    let mut params = AssembleL2BlockParams::new(head.number() + 1, supplied);
    params.timestamp = Some(head.timestamp() + 1);
    let block = assemble_l2_block(node, params).await?;
    import_l2_block(node, block.clone()).await?;
    Ok(block)
}

fn receipts(node: &MorphTestNode, number: u64) -> eyre::Result<Vec<MorphReceipt>> {
    node.inner
        .provider
        .receipts_by_block(number.into())?
        .ok_or_else(|| eyre::eyre!("receipts of block {number} are missing"))
}

/// The gas each transaction of a block paid for.
fn gas_paid(node: &MorphTestNode, number: u64) -> eyre::Result<Vec<u64>> {
    let mut before = 0;
    let receipts = receipts(node, number)?;
    Ok(receipts
        .iter()
        .map(|receipt| {
            receipt.cumulative_gas_used()
                - std::mem::replace(&mut before, receipt.cumulative_gas_used())
        })
        .collect())
}

/// The sequencer's block, a follower's import of it, and the block derived from the data on L1
/// have to be the same block, on both sides of the fork.
#[tokio::test(flavor = "multi_thread")]
async fn building_importing_and_deriving_agree_across_the_fork() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    // The genesis timestamp is zero and every block takes a second.
    const FORK: u64 = 3;
    let (nodes, wallet) = TestNodeBuilder::new()
        .with_num_nodes(3)
        .with_monteverde_time(FORK)
        .with_account_code(LONG_LOOP, LONG_LOOP_CODE)
        .build()
        .await?;
    let [sequencer, follower, deriver] = &nodes[..] else {
        panic!("three nodes requested");
    };
    let chain_id = wallet.chain_id;
    let signers: Vec<_> = (0..4)
        .map(|index| wallet_at_index(index, chain_id))
        .collect();
    let heir = address!("00000000000000000000000000000000000000ee");
    let agree = async |block: &ExecutableL2Data| -> eyre::Result<()> {
        import_l2_block(follower, block.clone()).await?;
        assert_eq!(canonical_snapshot(follower)?.hash, block.hash);
        let derived: MorphHeader = deriver
            .auth_server_handle()
            .http_client()
            .request("engine_newSafeL2Block", (safe_data_from(block),))
            .await?;
        assert_eq!(derived.hash_slow(), block.hash);

        // Amsterdam's header fields stay out, and so do those of the forks before it.
        let header = derived.inner;
        assert_eq!(header.withdrawals_root, None);
        assert_eq!(header.parent_beacon_block_root, None);
        assert_eq!(header.requests_hash, None);
        assert_eq!(header.block_access_list_hash, None);
        assert_eq!(header.slot_number, None);
        Ok(())
    };

    for number in 1..=5 {
        let tx_nonce = number - 1;
        // Creates an account.
        let transfer = transaction(
            &signers[0],
            tx_nonce,
            300_000,
            new_account(number),
            1,
            vec![],
        );
        // Pays its fee with a token.
        let token_fee = MorphTxBuilder::new(chain_id, signers[1].clone(), tx_nonce)
            .with_v1_token_fee(TEST_TOKEN_ID)
            .build_signed()?;
        // Writes a slot and destroys itself while it is created: SSTORE(1, 1), then the heir. Pays
        // for the slot, its own account and, the first time, for the one of the heir.
        let initcode = [&hex!("600160015573")[..], heir.as_slice(), &[0xff]].concat();
        let destroyed = transaction(&signers[2], tx_nonce, 800_000, TxKind::Create, 5, initcode);
        // Delegates an account that does not exist yet.
        let authority = PrivateKeySigner::from_bytes(&keccak256(number.to_be_bytes()))?;
        let authorization = sign_authorization(&authority, chain_id, heir, 0)?;
        let delegation = MorphTxBuilder::new(chain_id, signers[3].clone(), tx_nonce)
            .with_v2_eth_fee()
            .with_authorization_list(vec![authorization])
            .with_gas_limit(500_000)
            .build_signed()?;
        for tx in [transfer, token_fee, destroyed, delegation] {
            sequencer.rpc.inject_tx(tx).await?;
        }

        let message = L1MessageBuilder::new(tx_nonce).with_gas_limit(200_000);
        let block = produce(sequencer, vec![message.build_encoded()]).await?;
        assert_eq!(block.transactions.len(), 5, "block {number}");
        agree(&block).await?;

        let created = signers[2].address().create(tx_nonce);
        let is_active = block.timestamp >= FORK;
        let failures = receipts(sequencer, number)?
            .iter()
            .filter(|receipt| !receipt.status())
            .count();
        // SELFDESTRUCT is an invalid opcode until the fork.
        assert_eq!(failures, usize::from(!is_active), "block {number}");
        for node in &nodes {
            let state = node.inner.provider.latest()?;
            let inherited = state.account_balance(&heir)?.unwrap_or_default();
            assert_eq!(inherited, U256::from(5 * (number + 1).saturating_sub(FORK)));
            assert_eq!(state.basic_account(&created)?, None);
            let delegated = state.account_code(&authority.address())?;
            assert!(delegated.is_some(), "block {number}");
        }

        let paid: u64 = gas_paid(sequencer, number)?.iter().sum();
        if is_active {
            // The transactions paid for execution and state gas, the header reports the larger.
            assert!(block.gas_used >= 2 * NEW_ACCOUNT_STATE_GAS);
            assert!(block.gas_used < paid, "block {number}");
        } else {
            assert_eq!(block.gas_used, paid, "block {number}");
        }
    }

    // An L1 message may use more execution gas than the cap for other transactions.
    let message = L1MessageBuilder::new(5)
        .with_target(LONG_LOOP)
        .with_gas_limit(20_000_000);
    let block = produce(sequencer, vec![message.build_encoded()]).await?;
    agree(&block).await?;
    assert!(receipts(sequencer, 6)?[0].status());
    assert!(block.gas_used > EXECUTION_GAS_CAP);
    Ok(())
}

/// Execution and state gas are limited separately. A block that is full of either is valid on
/// other nodes, and what does not fit waits for the next one.
#[tokio::test(flavor = "multi_thread")]
async fn blocks_fill_up_with_state_gas_or_execution_gas() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (nodes, wallet) = TestNodeBuilder::new()
        .with_num_nodes(2)
        .with_monteverde_time(0)
        .with_gas_limit(1_000_000)
        .with_account_code(BURNER, "0x5b5f56")
        .build()
        .await?;
    let [sequencer, follower] = &nodes[..] else {
        panic!("two nodes requested");
    };
    let signers: Vec<_> = (0..4)
        .map(|index| wallet_at_index(index, wallet.chain_id))
        .collect();

    // Eight transfers that create an account each. Five take 918,000 state gas, and the 82,000
    // that are left are too little for another one.
    for index in 0..8 {
        let signer = &signers[index as usize % 4];
        let tx = transaction(signer, index / 4, 204_600, new_account(index), 1, vec![]);
        sequencer.rpc.inject_tx(tx).await?;
    }
    let block = produce(sequencer, vec![]).await?;
    assert_eq!(block.transactions.len(), 5);
    assert_eq!(block.gas_used, 5 * NEW_ACCOUNT_STATE_GAS);
    // The receipts add up to more than the gas limit of the block.
    assert_eq!(gas_paid(sequencer, 1)?, [204_600; 5]);
    import_l2_block(follower, block.clone()).await?;
    assert_eq!(canonical_snapshot(follower)?.hash, block.hash);

    let block = produce(sequencer, vec![]).await?;
    assert_eq!(block.transactions.len(), 3);
    import_l2_block(follower, block).await?;

    // The same with calls that use up all their gas: of 1,000,000 gas, 400,000 is left after two
    // of them, which fits the call with the lowest limit only.
    for (signer, gas_limit) in signers.iter().zip([300_000, 300_000, 400_001, 400_000]) {
        let tx = transaction(signer, 2, gas_limit, BURNER, 0, vec![]);
        sequencer.rpc.inject_tx(tx).await?;
    }
    let block = produce(sequencer, vec![]).await?;
    assert_eq!(gas_paid(sequencer, 3)?, [300_000, 300_000, 400_000]);
    assert_eq!(block.gas_used, 1_000_000);
    import_l2_block(follower, block.clone()).await?;
    assert_eq!(canonical_snapshot(follower)?.hash, block.hash);
    Ok(())
}

/// The sum of the receipts was the gas used of a block until the fork, and is not from then on.
#[tokio::test(flavor = "multi_thread")]
async fn header_with_the_gas_of_the_receipts_is_rejected() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new()
        .with_monteverde_time(0)
        .build()
        .await?;
    let mut node = nodes.pop().expect("one node requested");
    let signer = wallet_at_index(0, wallet.chain_id);
    let tx = transaction(&signer, 0, 204_600, new_account(0), 1, vec![]);
    node.rpc.inject_tx(tx).await?;

    let payload = build_block_no_submit(&mut node, vec![]).await?;
    assert_eq!(payload.block().header().gas_used(), NEW_ACCOUNT_STATE_GAS);
    let is_valid = craft_and_try_import_block(&mut node, &payload, |block| {
        block.header.inner.gas_used = 204_600;
    });
    assert!(!is_valid.await?);
    assert!(craft_and_try_import_block(&mut node, &payload, |_| {}).await?);
    Ok(())
}

/// What the pool holds when the first Monteverde block is built was signed for the old rules.
#[tokio::test(flavor = "multi_thread")]
async fn transactions_from_before_the_fork_are_included_or_dropped() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (nodes, wallet) = TestNodeBuilder::new()
        .with_monteverde_time(2)
        .build()
        .await?;
    let node = &nodes[0];
    let signers: Vec<_> = (0..3)
        .map(|index| wallet_at_index(index, wallet.chain_id))
        .collect();
    produce(node, vec![]).await?;

    let existing = signers[2].address();
    // 25,000 gas pay for this data before the fork, but the floor is 79,000 after it.
    let data = transaction(&signers[0], 0, 25_000, existing, 0, vec![0; 1_000]);
    let transfer = transaction(&signers[1], 0, 21_000, existing, 1, vec![]);
    let transfer_to_new = transaction(&signers[2], 0, 21_000, new_account(0), 1, vec![]);
    let data = node.rpc.inject_tx(data).await?;
    let transfer = node.rpc.inject_tx(transfer).await?;
    let transfer_to_new = node.rpc.inject_tx(transfer_to_new).await?;

    produce(node, vec![]).await?;
    let hashes = transaction_hashes(&canonical_block(node, 2)?);
    let statuses: Vec<_> = receipts(node, 2)?.iter().map(TxReceipt::status).collect();
    let included: Vec<_> = hashes.into_iter().zip(statuses).collect();
    assert_eq!(included.len(), 2);
    assert!(included.contains(&(transfer, true)));
    // Valid, but without the gas for the account it would create.
    assert!(included.contains(&(transfer_to_new, false)));
    let state = node.inner.provider.latest()?;
    assert_eq!(state.basic_account(&new_account(0))?, None);

    // The nonce is free again for a transaction with enough gas.
    wait_until_evicted(node, data).await?;
    let data = transaction(&signers[0], 0, 79_000, existing, 0, vec![0; 1_000]);
    let data = node.rpc.inject_tx(data).await?;
    produce(node, vec![]).await?;
    assert_eq!(transaction_hashes(&canonical_block(node, 3)?), [data]);
    assert_eq!(gas_paid(node, 3)?, [79_000]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn pool_evicts_oversized_initcode_on_reorg_back_to_celadon() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (nodes, wallet) = TestNodeBuilder::new()
        .with_monteverde_time(2)
        .build()
        .await?;
    let node = &nodes[0];
    produce(node, vec![]).await?;
    let post_fork = produce(node, vec![]).await?;
    let tx = transaction(
        &wallet_at_index(0, wallet.chain_id),
        0,
        10_000_000,
        TxKind::Create,
        0,
        vec![0; 64 * 1024],
    );
    let hash = node.rpc.inject_tx(tx).await?;
    let mut pre_fork = safe_data_from(&post_fork);
    pre_fork.timestamp = 1;
    let sibling: MorphHeader = node
        .auth_server_handle()
        .http_client()
        .request("engine_newSafeL2Block", (pre_fork,))
        .await?;
    assert_eq!(canonical_snapshot(node)?.hash, sibling.hash_slow());
    assert_eq!(sibling.timestamp(), 1);
    // Keep the next block on Celadon as well, so maintenance can't skip back
    // to a Monteverde head before the invalid CREATE has been evicted.
    let mut params = AssembleL2BlockParams::empty(3);
    params.timestamp = Some(1);
    let next = assemble_l2_block(node, params).await?;
    assert!(next.transactions.is_empty());
    import_l2_block(node, next).await?;
    wait_until_evicted(node, hash).await?;
    Ok(())
}

/// The RPC applies the rules of the block it is asked about.
#[tokio::test(flavor = "multi_thread")]
async fn rpc_follows_the_fork() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    const BEFORE: &str = "0x1";
    const AFTER: &str = "0x2";
    let (nodes, wallet) = TestNodeBuilder::new()
        .with_monteverde_time(2)
        .with_account_code(LONG_LOOP, LONG_LOOP_CODE)
        .build()
        .await?;
    let node = &nodes[0];
    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;
    let signer = wallet_at_index(0, wallet.chain_id);
    let from = signer.address();
    produce(node, vec![]).await?;

    // The precompiles of a fork can be looked up before it activates.
    let config: Value = client.request("eth_config", [(); 0]).await?;
    let names = ["VERIFY_MLDSA65", "VERIFY_SLHDSA_SHA2_128S"];
    for name in names {
        assert_eq!(config["current"]["precompiles"][name], Value::Null);
        assert_ne!(config["next"]["precompiles"][name], Value::Null);
    }
    produce(node, vec![]).await?;
    let config: Value = client.request("eth_config", [(); 0]).await?;
    for (name, address) in names.into_iter().zip(["0x0113", "0x0115"]) {
        let reported = config["current"]["precompiles"][name].as_str().unwrap();
        assert!(reported.ends_with(address.trim_start_matches("0x")));
    }

    // Gas estimation. A transfer to a new account takes the slow path, whose result may be up to
    // 1.5% too high.
    let estimate = async |request: Value, block: &str| -> Result<u64, String> {
        let gas: Result<U64, _> = client.request("eth_estimateGas", (request, block)).await;
        gas.map(|gas| gas.to()).map_err(|error| error.to_string())
    };
    let to_new = json!({ "from": from, "to": new_account(0), "value": "0x1" });
    assert_eq!(estimate(to_new.clone(), BEFORE).await, Ok(21_000));
    let gas_limit = estimate(to_new, AFTER).await.unwrap();
    assert!((204_600..=207_700).contains(&gas_limit), "{gas_limit}");
    let call = json!({ "from": from, "to": new_account(0) });
    assert_eq!(estimate(call.clone(), BEFORE).await, Ok(21_000));
    assert_eq!(estimate(call, AFTER).await, Ok(15_000));
    let to_self = json!({ "from": from, "to": from, "value": "0x1" });
    assert_eq!(estimate(to_self, AFTER).await, Ok(12_000));

    // More execution gas than a transaction can use after the fork. The estimate must not
    // promise that it works.
    let long_loop = json!({ "from": from, "to": LONG_LOOP });
    assert!(estimate(long_loop.clone(), BEFORE).await.unwrap() > EXECUTION_GAS_CAP);
    let error = estimate(long_loop, AFTER).await.unwrap_err();
    assert!(error.contains("out of gas"), "{error}");

    // An estimate is enough gas for the transaction it was made for.
    let tx = transaction(&signer, 0, gas_limit, new_account(0), 1, vec![]);
    node.rpc.inject_tx(tx).await?;
    produce(node, vec![]).await?;
    assert_eq!(gas_paid(node, 3)?, [204_600]);
    assert!(receipts(node, 3)?[0].status());

    // The transfer is logged by the protocol, for transactions and for simulations. Asking a
    // simulation to trace transfers does not log it twice.
    let filter = json!({ "fromBlock": "0x0", "toBlock": "latest", "address": SYSTEM_ADDRESS });
    let logs: Value = client.request("eth_getLogs", (filter,)).await?;
    assert_eq!(logs.as_array().unwrap().len(), 1);
    assert_eq!(logs[0]["topics"][1], json!(from.into_word()));
    assert_eq!(logs[0]["topics"][2], json!(new_account(0).into_word()));
    for trace_transfers in [false, true] {
        let payload = json!({
            "blockStateCalls": [{
                "calls": [{ "from": from, "to": new_account(1), "value": "0x1" }],
            }],
            "traceTransfers": trace_transfers,
        });
        let blocks: Value = client
            .request("eth_simulateV1", (payload, "latest"))
            .await?;
        let call = &blocks[0]["calls"][0];
        assert_eq!(call["gasUsed"], "0x31f38");
        assert_eq!(call["logs"].as_array().unwrap().len(), 1);
        assert_eq!(call["logs"][0]["address"], json!(SYSTEM_ADDRESS));
        assert_eq!(blocks[0].get("blockAccessListHash"), None);
        assert_eq!(blocks[0].get("slotNumber"), None);
    }

    // No block has an access list, whichever way it is asked for, and the answer says so: a
    // `null` would read as a list that is not there yet.
    let access_list = async |method: &'static str, block: Value| -> Result<Value, (i64, String)> {
        let response: Result<Value, _> = client.request(method, (block,)).await;
        response.map_err(|error| match error {
            alloy_json_rpc::RpcError::ErrorResp(error) => (error.code, error.message.into_owned()),
            error => panic!("{method}: {error}"),
        })
    };
    let not_available = (
        -32001,
        "Block access list is not available on Morph".to_owned(),
    );
    for (number, hash) in [
        (BEFORE, canonical_block(node, 1)?.header.hash_slow()),
        (AFTER, canonical_block(node, 2)?.header.hash_slow()),
    ] {
        for (method, block) in [
            ("eth_getBlockAccessListByBlockNumber", json!(number)),
            ("eth_getBlockAccessListByBlockHash", json!(hash)),
            ("eth_getBlockAccessList", json!(number)),
            ("eth_getBlockAccessList", json!(hash)),
            ("eth_getBlockAccessListRaw", json!(number)),
            ("debug_getRawBlockAccessList", json!(number)),
        ] {
            let response = access_list(method, block).await;
            assert_eq!(response, Err(not_available.clone()), "{method}");
        }
    }

    // A block the node does not have is not found, as for any other request about it.
    let unknown_hash = B256::repeat_byte(0xab);
    for (method, block) in [
        ("eth_getBlockAccessListByBlockNumber", json!("0x64")),
        ("eth_getBlockAccessListByBlockHash", json!(unknown_hash)),
        ("eth_getBlockAccessList", json!("0x64")),
        ("eth_getBlockAccessListRaw", json!("0x64")),
        ("debug_getRawBlockAccessList", json!(unknown_hash)),
    ] {
        let (code, message) = access_list(method, block).await.unwrap_err();
        assert_eq!(code, -32001, "{method}");
        assert!(
            message.starts_with("block not found"),
            "{method}: {message}"
        );
    }

    // The pending block has no access list yet on any chain.
    for method in [
        "eth_getBlockAccessListByBlockNumber",
        "eth_getBlockAccessList",
        "eth_getBlockAccessListRaw",
    ] {
        let response = access_list(method, json!("pending")).await;
        assert_eq!(response, Ok(Value::Null), "{method}");
    }

    // The pending block is built with the rules of the fork.
    let tx = transaction(&signer, 1, 204_600, new_account(1), 1, vec![]);
    node.rpc.inject_tx(tx).await?;
    let pending: Value = client
        .request("eth_getBlockByNumber", ("pending", false))
        .await?;
    assert_eq!(pending["transactions"].as_array().unwrap().len(), 1);
    assert_eq!(pending["gasUsed"], json!(U64::from(NEW_ACCOUNT_STATE_GAS)));
    assert_eq!(pending.get("blockAccessListHash"), None);
    Ok(())
}

/// How a node answers a request for the access list of a block.
#[derive(Debug, PartialEq, Eq)]
enum AccessListAnswer {
    /// The node has the block, and no Morph block has a list.
    NotAvailable,
    BlockNotFound,
    Null,
    InvalidParams,
    Other(String),
}

async fn ask_for_access_list(
    client: &alloy_rpc_client::RpcClient,
    method: &'static str,
    params: Value,
) -> AccessListAnswer {
    let response: Result<Value, _> = client.request(method, params).await;
    match response {
        Ok(Value::Null) => AccessListAnswer::Null,
        Ok(value) => AccessListAnswer::Other(value.to_string()),
        Err(alloy_json_rpc::RpcError::ErrorResp(error)) => {
            match (error.code, error.message.as_ref()) {
                (-32001, "Block access list is not available on Morph") => {
                    AccessListAnswer::NotAvailable
                }
                (-32001, message) if message.starts_with("block not found") => {
                    AccessListAnswer::BlockNotFound
                }
                (-32602, _) => AccessListAnswer::InvalidParams,
                (code, message) => AccessListAnswer::Other(format!("{code}: {message}")),
            }
        }
        Err(error) => AccessListAnswer::Other(error.to_string()),
    }
}

/// However a block is named and whichever server is asked, the answer about its access list
/// depends on one thing: whether the node has the block.
#[tokio::test(flavor = "multi_thread")]
async fn access_list_answer_depends_only_on_the_block() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    const BY_ID: [&str; 3] = [
        "eth_getBlockAccessList",
        "eth_getBlockAccessListRaw",
        "debug_getRawBlockAccessList",
    ];
    const BY_NUMBER: &str = "eth_getBlockAccessListByBlockNumber";
    const BY_HASH: &str = "eth_getBlockAccessListByBlockHash";

    let (nodes, wallet) = TestNodeBuilder::new()
        .with_monteverde_time(2)
        .build()
        .await?;
    let node = &nodes[0];
    let signer = wallet_at_index(0, wallet.chain_id);
    // A block with a transaction before the fork, and two after it.
    for tx_nonce in 0..3 {
        let tx = transaction(&signer, tx_nonce, 300_000, new_account(tx_nonce), 1, vec![]);
        node.rpc.inject_tx(tx).await?;
        assert_eq!(produce(node, vec![]).await?.transactions.len(), 1);
    }
    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    for number in 0..=3 {
        let hash = canonical_block(node, number)?.header.hash_slow();
        let number = json!(U64::from(number));
        let names = [
            number.clone(),
            json!(hash),
            json!({ "blockHash": hash }),
            json!({ "blockHash": hash, "requireCanonical": true }),
            json!({ "blockNumber": number }),
        ];
        let mut requests = vec![(BY_NUMBER, number.clone()), (BY_HASH, json!(hash))];
        for method in BY_ID {
            requests.extend(names.iter().map(|name| (method, name.clone())));
        }
        for (method, name) in requests {
            let answer = ask_for_access_list(&client, method, json!([name])).await;
            assert_eq!(answer, AccessListAnswer::NotAvailable, "{method} {name}");
        }
    }

    // A tag names a block or it does not, as for `eth_getBlockByNumber`.
    for tag in ["latest", "earliest", "safe", "finalized"] {
        let block: Value = client.request("eth_getBlockByNumber", (tag, false)).await?;
        let expected = if block.is_null() {
            AccessListAnswer::BlockNotFound
        } else {
            AccessListAnswer::NotAvailable
        };
        for method in BY_ID.into_iter().chain([BY_NUMBER]) {
            let answer = ask_for_access_list(&client, method, json!([tag])).await;
            assert_eq!(answer, expected, "{method} {tag}");
        }
    }

    let unknown = B256::repeat_byte(0xab);
    let mut missing = vec![(BY_NUMBER, json!("0x64")), (BY_HASH, json!(unknown))];
    for method in BY_ID {
        missing.push((method, json!("0x64")));
        missing.push((method, json!(unknown)));
        missing.push((method, json!({ "blockHash": unknown })));
    }
    for (method, name) in missing {
        let answer = ask_for_access_list(&client, method, json!([name])).await;
        assert_eq!(answer, AccessListAnswer::BlockNotFound, "{method} {name}");
    }

    // The pending block has no list on any chain. The raw `debug` method reports every missing
    // list as a missing block, as it does on Ethereum.
    for (method, expected) in [
        ("eth_getBlockAccessList", AccessListAnswer::Null),
        ("eth_getBlockAccessListRaw", AccessListAnswer::Null),
        (BY_NUMBER, AccessListAnswer::Null),
        (
            "debug_getRawBlockAccessList",
            AccessListAnswer::BlockNotFound,
        ),
        (BY_HASH, AccessListAnswer::InvalidParams),
    ] {
        let answer = ask_for_access_list(&client, method, json!(["pending"])).await;
        assert_eq!(answer, expected, "{method}");
    }

    for method in BY_ID.into_iter().chain([BY_NUMBER, BY_HASH]) {
        for params in [
            json!([]),
            json!(["nonsense"]),
            json!([{ "blockHash": "0x12" }]),
        ] {
            let answer = ask_for_access_list(&client, method, params.clone()).await;
            assert_eq!(answer, AccessListAnswer::InvalidParams, "{method} {params}");
        }
    }

    // The consensus client reads the same answers off the authenticated server.
    let authenticated = node.auth_server_handle().http_client();
    let hash = canonical_block(node, 3)?.header.hash_slow();
    for (method, name, expected) in [
        (
            "eth_getBlockAccessList",
            json!("0x3"),
            AccessListAnswer::NotAvailable,
        ),
        (
            "eth_getBlockAccessListRaw",
            json!(hash),
            AccessListAnswer::NotAvailable,
        ),
        (BY_NUMBER, json!("0x3"), AccessListAnswer::NotAvailable),
        (BY_HASH, json!(hash), AccessListAnswer::NotAvailable),
        (
            "eth_getBlockAccessList",
            json!("0x64"),
            AccessListAnswer::BlockNotFound,
        ),
        (BY_HASH, json!(unknown), AccessListAnswer::BlockNotFound),
        (
            "eth_getBlockAccessList",
            json!("pending"),
            AccessListAnswer::Null,
        ),
    ] {
        let answer = ask_for_access_list(&authenticated, method, json!([name])).await;
        assert_eq!(answer, expected, "{method} {name}");
    }

    Ok(())
}

/// From the fork on, a block whose header commits to an access list or carries a slot number is
/// not imported, whether the fields come alone or with the rest of the header of an Ethereum
/// block of Amsterdam.
#[tokio::test(flavor = "multi_thread")]
async fn block_committing_to_an_access_list_is_rejected() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, _) = TestNodeBuilder::new()
        .with_monteverde_time(0)
        .build()
        .await?;
    let mut node = nodes.pop().expect("one node requested");
    let payload = build_block_no_submit(&mut node, vec![]).await?;
    // What an Ethereum block that accesses no state commits to.
    let empty_list = keccak256([0xc0]);

    let is_valid = craft_and_try_import_block(&mut node, &payload, |block| {
        block.header.inner.block_access_list_hash = Some(empty_list);
    });
    assert!(!is_valid.await?, "list hash");
    let is_valid = craft_and_try_import_block(&mut node, &payload, |block| {
        block.header.inner.slot_number = Some(1);
    });
    assert!(!is_valid.await?, "slot number");
    let is_valid = craft_and_try_import_block(&mut node, &payload, |block| {
        let header = &mut block.header.inner;
        header.withdrawals_root = Some(alloy_consensus::constants::EMPTY_WITHDRAWALS);
        header.blob_gas_used = Some(0);
        header.excess_blob_gas = Some(0);
        header.parent_beacon_block_root = Some(B256::ZERO);
        header.requests_hash = Some(alloy_eips::eip7685::EMPTY_REQUESTS_HASH);
        header.block_access_list_hash = Some(empty_list);
        header.slot_number = Some(1);
    });
    assert!(!is_valid.await?, "Ethereum header");

    assert!(craft_and_try_import_block(&mut node, &payload, |_| {}).await?);
    Ok(())
}

/// A sender that holds only tokens has no account until its first transaction creates it. From the
/// fork on the transaction pays for that. Estimates, the pool and the block have to agree on it.
#[tokio::test(flavor = "multi_thread")]
async fn first_token_fee_transaction_pays_for_the_account_of_its_sender() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let payer = PrivateKeySigner::random();
    let (nodes, wallet) = TestNodeBuilder::new()
        .with_num_nodes(2)
        .with_monteverde_time(2)
        .with_account_storage(
            TEST_TOKEN_ADDRESS,
            test_token_balance_slot(payer.address()),
            U256::from(10u128.pow(19)),
        )
        .build()
        .await?;
    let [node, follower] = &nodes[..] else {
        panic!("two nodes requested");
    };
    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;
    for number in 1..=2 {
        import_l2_block(follower, produce(node, vec![]).await?).await?;
        assert_eq!(canonical_snapshot(follower)?.number, number);
    }

    let request = json!({
        "from": payer.address(),
        "to": Address::with_last_byte(0x42),
        "feeTokenID": U64::from(TEST_TOKEN_ID),
    });
    let estimate = async |block: &str| -> eyre::Result<u64> {
        let gas: U64 = client.request("eth_estimateGas", (&request, block)).await?;
        Ok(gas.to())
    };
    assert_eq!(estimate("0x1").await?, 21_000);
    let required = 15_000 + NEW_ACCOUNT_STATE_GAS;
    let gas_limit = estimate("0x2").await?;
    assert!(
        (required..=required + required / 64).contains(&gas_limit),
        "{gas_limit}"
    );

    let transaction = |tx_nonce, gas_limit| {
        MorphTxBuilder::new(wallet.chain_id, payer.clone(), tx_nonce)
            .with_v0_token_fee(TEST_TOKEN_ID)
            .with_gas_limit(gas_limit)
            .build_signed()
    };
    let error = node.rpc.inject_tx(transaction(0, required - 1)?).await;
    let error = error.unwrap_err().to_string();
    assert!(error.contains("pays for creating the account"), "{error}");

    let first = node.rpc.inject_tx(transaction(0, gas_limit)?).await?;
    let second = node.rpc.inject_tx(transaction(1, 15_000)?).await?;
    let block = produce(node, vec![]).await?;
    assert_eq!(
        transaction_hashes(&canonical_block(node, 3)?),
        [first, second]
    );
    assert_eq!(gas_paid(node, 3)?, [required, 15_000]);
    // The account is the only state the block creates.
    assert_eq!(block.gas_used, NEW_ACCOUNT_STATE_GAS);
    import_l2_block(follower, block.clone()).await?;
    assert_eq!(canonical_snapshot(follower)?.hash, block.hash);

    // The account exists now.
    assert_eq!(estimate("latest").await?, 15_000);
    Ok(())
}

/// Contracts can verify post-quantum signatures from the fork on. Before it, the address is an
/// empty account, whose call succeeds without output.
#[tokio::test(flavor = "multi_thread")]
async fn signature_precompile_answers_from_the_fork_on() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (nodes, _) = TestNodeBuilder::new()
        .with_monteverde_time(2)
        .build()
        .await?;
    let node = &nodes[0];
    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;
    produce(node, vec![]).await?;
    produce(node, vec![]).await?;

    let vectors: Value = serde_json::from_str(include_str!(
        "../../../revm/testdata/pq/eip8538_slh_dsa_sha2_128s.json"
    ))?;
    let group = &vectors["groups"][0];
    for (index, valid) in [true, false].into_iter().enumerate() {
        let vector = &group["tests"][index];
        let input = [
            &group["publicKey"],
            &vector["signature"],
            &vector["message"],
        ]
        .map(|field| field.as_str().unwrap())
        .concat();
        let request = json!({
            "to": "0x0000000000000000000000000000000000000115",
            "input": format!("0x{input}"),
        });
        let call = async |block: &str| -> eyre::Result<Bytes> {
            Ok(client.request("eth_call", (&request, block)).await?)
        };
        assert_eq!(call("0x1").await?, Bytes::new());
        let word = B256::from(U256::from(u8::from(valid)));
        assert_eq!(call("0x2").await?, Bytes::from(word));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn assembly_rejects_supplied_l2_transaction_above_the_da_limit() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (nodes, wallet) = TestNodeBuilder::new()
        .with_genesis_max_tx_payload_bytes(128)
        .with_monteverde_time(1)
        .build()
        .await?;
    let node = &nodes[0];
    let signer = wallet_at_index(0, wallet.chain_id);
    let tx = transaction(&signer, 0, 100_000, new_account(0), 0, vec![1; 256]);
    let mut params = AssembleL2BlockParams::new(1, vec![tx]);
    params.timestamp = Some(1);
    let error = assemble_l2_block(node, params)
        .await
        .expect_err("DA limit must also cover supplied L2 transactions");
    // The payload job may close before the engine can retrieve its detailed builder error.
    let error = error.to_string();
    assert!(
        error.contains("DA limit") || error.contains("failed to get built payload"),
        "{error}"
    );
    assert_eq!(canonical_snapshot(node)?.number, 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn assembly_rejects_supplied_l2_transaction_above_remaining_block_gas() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (nodes, wallet) = TestNodeBuilder::new()
        .with_monteverde_time(0)
        .build()
        .await?;
    let node = &nodes[0];
    let signer = wallet_at_index(0, wallet.chain_id);
    // L1 message reserves 25M of the 30M block gas limit, leaving 5M state gas.
    let message = L1MessageBuilder::new(0)
        .with_target(signer.address())
        .with_gas_limit(25_000_000)
        .build_encoded();
    let oversized_l2 = transaction(&signer, 0, 6_000_000, signer.address(), 0, vec![]);
    let mut params = AssembleL2BlockParams::new(1, vec![message, oversized_l2]);
    params.timestamp = Some(1);
    let error = assemble_l2_block(node, params)
        .await
        .expect_err("supplied L2 transaction exceeding remaining block gas must be rejected");
    let error = error.to_string();
    assert!(
        error.contains("exceeds remaining block gas")
            || error.contains("failed to get built payload"),
        "{error}"
    );
    assert_eq!(canonical_snapshot(node)?.number, 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn supplied_and_pooled_l2_transactions_share_the_da_limit() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (nodes, wallet) = TestNodeBuilder::new()
        .with_num_nodes(2)
        .with_genesis_max_tx_payload_bytes(200)
        .with_monteverde_time(0)
        .build()
        .await?;
    let [sequencer, follower] = &nodes[..] else {
        panic!("two nodes requested");
    };
    let make_tx = |idx| {
        let signer = wallet_at_index(idx, wallet.chain_id);
        transaction(&signer, 0, 12_000, signer.address(), 0, vec![])
    };
    // The L1 message alone is larger than the DA limit and must be exempt.
    let message = L1MessageBuilder::new(0)
        .with_data(vec![1; 256])
        .build_encoded();
    let supplied = make_tx(0);
    let pooled = make_tx(1);
    assert!(supplied.len() + pooled.len() > 200);
    sequencer.rpc.inject_tx(pooled.clone()).await?;
    let block = produce(sequencer, vec![message.clone(), supplied.clone()]).await?;
    assert_eq!(block.transactions, [message, supplied]);
    import_l2_block(follower, block).await?;
    let next = produce(sequencer, vec![]).await?;
    assert_eq!(next.transactions, [pooled]);
    import_l2_block(follower, next).await?;
    Ok(())
}

/// Under Monteverde (EIP-8037 + EIP-8038 + EIP-7623), clearing multiple access-list-warmed slots
/// yields a per-slot refund (`11,616`) exceeding its warm clear execution cost (`10,105`). When
/// `floor_gas` binds (`final_refunded() == 0`) while `floor_gas < intrinsic + initial_state_gas`,
/// the optimistic retry probe falls below the intrinsic requirement; `eth_estimateGas` must treat
/// that rejection as a lower bound and still find an executable gas limit.
#[tokio::test(flavor = "multi_thread")]
async fn estimate_gas_recovers_when_optimistic_probe_falls_below_intrinsic() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let target = Address::with_last_byte(0x99);
    // Runtime bytecode that clears slots 0..6 (`PUSH0 PUSH1 <i> SSTORE` * 6, then `STOP`).
    let mut clear_six_code = Vec::new();
    for slot in 0..6u8 {
        clear_six_code.extend_from_slice(&[0x5f, 0x60, slot, 0x55]);
    }
    clear_six_code.push(0x00);

    let payer = PrivateKeySigner::random();
    let clear_six_hex = hex::encode_prefixed(&clear_six_code);
    let mut builder = TestNodeBuilder::new()
        .with_monteverde_time(0)
        .with_account_code(target, &clear_six_hex)
        .with_account_storage(
            TEST_TOKEN_ADDRESS,
            test_token_balance_slot(payer.address()),
            U256::from(10u128.pow(22)),
        );
    for slot in 0..6u64 {
        builder = builder.with_account_storage(target, U256::from(slot), U256::from(1));
    }
    let (nodes, wallet) = builder.build().await?;
    let node = &nodes[0];
    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let mut access_list = vec![json!({
        "address": target,
        "storageKeys": (0..6u64).map(|s| B256::from(U256::from(s))).collect::<Vec<_>>(),
    })];
    for i in 1..16u8 {
        access_list.push(json!({
            "address": Address::with_last_byte(0xa0 + i),
            "storageKeys": [],
        }));
    }
    let zero_calldata = Bytes::from(vec![0u8; 3_890]);
    let request = json!({
        "from": payer.address(),
        "to": target,
        "input": &zero_calldata,
        "accessList": access_list,
        "feeTokenID": U64::from(TEST_TOKEN_ID),
    });

    let call_out: Bytes = client.request("eth_call", (&request, "latest")).await?;
    assert_eq!(call_out, Bytes::new());

    let estimated: U64 = client
        .request("eth_estimateGas", (&request, "latest"))
        .await?;
    let estimated_gas = estimated.to::<u64>();

    // Verify the estimated gas limit actually passes admission and executes on-chain.
    let mut typed_access_list = vec![alloy_eips::eip2930::AccessListItem {
        address: target,
        storage_keys: (0..6u64).map(|s| B256::from(U256::from(s))).collect(),
    }];
    for i in 1..16u8 {
        typed_access_list.push(alloy_eips::eip2930::AccessListItem {
            address: Address::with_last_byte(0xa0 + i),
            storage_keys: Vec::new(),
        });
    }
    let raw_tx = MorphTxBuilder::new(wallet.chain_id, payer, 0)
        .with_v1_token_fee(TEST_TOKEN_ID)
        .with_to(target)
        .with_data(zero_calldata)
        .with_access_list(typed_access_list.into())
        .with_gas_limit(estimated_gas)
        .build_signed()?;
    let tx_hash = node.rpc.inject_tx(raw_tx).await?;
    produce(node, vec![]).await?;

    let receipt: Value = client
        .request("eth_getTransactionReceipt", (tx_hash,))
        .await?;
    assert_eq!(receipt["status"], "0x1", "{receipt}");
    Ok(())
}

/// `eth_estimateGas` applies `--rpc.evm-memory-limit` so requests that expand EVM memory past the
/// configured simulation ceiling halt with out-of-gas instead of allocating unbounded memory.
#[tokio::test(flavor = "multi_thread")]
async fn estimate_gas_enforces_rpc_evm_memory_limit() -> eyre::Result<()> {
    let within_limit = address!("00000000000000000000000000000000000b0040");
    let over_limit = address!("00000000000000000000000000000000000b0041");

    // `PUSH2 0x0300; MLOAD; STOP` expands memory to 800 bytes (<= 1024).
    // `PUSH2 0x0400; MLOAD; STOP` expands memory to 1056 bytes (> 1024).
    let (nodes, wallet) = TestNodeBuilder::new()
        .with_monteverde_time(0)
        .with_rpc_evm_memory_limit(1024)
        .with_account_code(within_limit, "0x6103005100")
        .with_account_code(over_limit, "0x6104005100")
        .build()
        .await?;
    let node = &nodes[0];
    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;
    let sender = wallet_at_index(0, wallet.chain_id).address();

    let ok_estimate: U64 = client
        .request(
            "eth_estimateGas",
            (
                json!({
                    "from": sender,
                    "to": within_limit,
                }),
                "latest",
            ),
        )
        .await?;
    // Under Monteverde (EIP-2780), base intrinsic tx gas is 4,500 (+ cold target access + MLOAD).
    assert!(ok_estimate.to::<u64>() >= 4_500);

    let err = client
        .request::<_, U64>(
            "eth_estimateGas",
            (
                json!({
                    "from": sender,
                    "to": over_limit,
                }),
                "latest",
            ),
        )
        .await
        .expect_err("memory expansion above --rpc.evm-memory-limit must fail estimation");
    let msg = err.to_string().to_ascii_lowercase();
    assert!(
        msg.contains("memory limit exceeded"),
        "expected memory-limit rejection, got: {err}"
    );
    Ok(())
}
