//! Basic RPC response verification tests.
//!
//! Ensures that the node's JSON-RPC interface returns correct data
//! for common eth_ namespace methods after blocks have been produced.

use alloy_consensus::{BlockHeader, SignableTransaction, TxLegacy, transaction::TxHashRef};
use alloy_eips::Encodable2718;
use alloy_primitives::{Address, B256, Bytes, Sealable, TxKind, U256};
use alloy_signer::SignerSync;
use morph_node::test_utils::{
    HardforkSchedule, MorphTestNode, MorphTxBuilder, TEST_TOKEN_ID, TestNodeBuilder, advance_chain,
    make_transfer_tx, sign_authorization, wallet_at_index,
};
use morph_primitives::MorphTxEnvelope;
use reth_payload_primitives::BuiltPayload;
use reth_provider::{
    AccountReader, BlockReader, BlockReaderIdExt, HeaderProvider, StateProviderFactory,
    TransactionsProvider,
};
use serde_json::Value;

use super::helpers::wallet_to_arc;

/// Block number advances correctly after producing blocks.
#[tokio::test(flavor = "multi_thread")]
async fn block_number_advances_correctly() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();
    let wallet = wallet_to_arc(wallet);

    // Before any blocks: genesis is block 0
    let number_before = node
        .inner
        .provider
        .sealed_header_by_number_or_tag(alloy_rpc_types_eth::BlockNumberOrTag::Latest)?
        .map(|h| h.number())
        .unwrap_or(0);
    assert_eq!(number_before, 0);

    // Advance 3 blocks
    advance_chain(3, &mut node, wallet).await?;

    let number_after = node
        .inner
        .provider
        .sealed_header_by_number_or_tag(alloy_rpc_types_eth::BlockNumberOrTag::Latest)?
        .map(|h| h.number())
        .unwrap_or(0);
    assert_eq!(number_after, 3);

    Ok(())
}

/// Block hash returned by the payload builder matches what's stored in the DB.
#[tokio::test(flavor = "multi_thread")]
async fn block_hash_consistent_with_storage() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();
    let wallet = wallet_to_arc(wallet);

    let payloads = advance_chain(3, &mut node, wallet).await?;

    for (i, payload) in payloads.iter().enumerate() {
        let expected_hash = payload.block().hash();
        let block_num = (i + 1) as u64;

        let header = node
            .inner
            .provider
            .header_by_number(block_num)?
            .expect("header should be stored");

        // Verify the stored header, when hashed, matches what the payload builder returned
        assert_eq!(
            header.hash_slow(),
            expected_hash,
            "block {block_num}: stored hash does not match payload hash"
        );
    }

    Ok(())
}

/// Each produced block contains the expected number of transactions.
#[tokio::test(flavor = "multi_thread")]
async fn block_transaction_count_correct() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();
    let wallet = wallet_to_arc(wallet);

    let payloads = advance_chain(3, &mut node, wallet).await?;

    for (i, payload) in payloads.iter().enumerate() {
        let block_num = (i + 1) as u64;

        let stored_block = node
            .inner
            .provider
            .block_by_number(block_num)?
            .expect("block should be stored");

        // Block from provider must have the same tx count as from payload builder
        assert_eq!(
            stored_block.body.transactions.len(),
            payload.block().body().transactions.len(),
            "block {block_num}: tx count mismatch between payload and stored block"
        );
        assert_eq!(
            stored_block.body.transactions.len(),
            1,
            "each advance_chain block should have 1 tx"
        );
    }

    Ok(())
}

/// Transactions are retrievable by hash after block import.
#[tokio::test(flavor = "multi_thread")]
async fn transaction_retrievable_by_hash() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();
    let wallet = wallet_to_arc(wallet);

    let payloads = advance_chain(1, &mut node, wallet).await?;
    let block = payloads[0].block();

    let tx = block
        .body()
        .transactions
        .first()
        .expect("block should have a tx");
    let tx_hash = *tx.tx_hash();

    // Retrieve via provider
    let fetched = node
        .inner
        .provider
        .transaction_by_hash(tx_hash)?
        .expect("tx should be retrievable by hash");

    assert_eq!(*fetched.tx_hash(), tx_hash);

    Ok(())
}

/// Block gas_used reflects the actual execution cost of transactions.
#[tokio::test(flavor = "multi_thread")]
async fn block_gas_used_reflects_execution() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();
    let wallet = wallet_to_arc(wallet);

    let payloads = advance_chain(1, &mut node, wallet).await?;
    let block = payloads[0].block();

    // A simple EIP-1559 transfer uses exactly 21,000 gas
    assert_eq!(
        block.header().inner.gas_used,
        21_000,
        "simple transfer should use exactly 21,000 gas"
    );

    Ok(())
}

/// ETH balance decreases after a transfer transaction.
#[tokio::test(flavor = "multi_thread")]
async fn balance_decreases_after_eth_transfer() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();
    let wallet = wallet_to_arc(wallet);

    // Get balance before
    let state_before = node.inner.provider.latest()?;
    let sender = alloy_primitives::address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
    let bal_before = state_before
        .basic_account(&sender)?
        .map(|a| a.balance)
        .unwrap_or_default();

    advance_chain(1, &mut node, wallet).await?;

    let state_after = node.inner.provider.latest()?;
    let bal_after = state_after
        .basic_account(&sender)?
        .map(|a| a.balance)
        .unwrap_or_default();

    assert!(
        bal_after < bal_before,
        "balance should decrease after transfer (gas + value spent)"
    );
    Ok(())
}

/// Nonce increments by 1 after a successful transaction.
#[tokio::test(flavor = "multi_thread")]
async fn nonce_increments_after_tx() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();
    let wallet = wallet_to_arc(wallet);

    let sender = alloy_primitives::address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266");

    let state_before = node.inner.provider.latest()?;
    let nonce_before = state_before
        .basic_account(&sender)?
        .map(|a| a.nonce)
        .unwrap_or(0);
    assert_eq!(nonce_before, 0, "nonce should start at 0");

    advance_chain(1, &mut node, wallet).await?;

    let state_after = node.inner.provider.latest()?;
    let nonce_after = state_after
        .basic_account(&sender)?
        .map(|a| a.nonce)
        .unwrap_or(0);
    assert_eq!(nonce_after, 1, "nonce should be 1 after one tx");
    Ok(())
}

/// `eth_getTransactionReceipt` exposes Morph-specific receipt fields over JSON-RPC.
#[tokio::test(flavor = "multi_thread")]
async fn transaction_receipt_exposes_morph_fields_over_rpc() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();

    let reference = B256::with_last_byte(0x44);
    let memo = alloy_primitives::Bytes::from_static(b"invoice-42");
    let expected_reference = reference.to_string();
    let expected_memo = memo.to_string();

    let raw_tx = MorphTxBuilder::new(wallet.chain_id, wallet.inner.clone(), 0)
        .with_v1_token_fee(TEST_TOKEN_ID)
        .with_reference(reference)
        .with_memo(memo)
        .with_data(vec![0xaa; 16])
        .build_signed()?;
    node.rpc.inject_tx(raw_tx).await?;

    let payload = node.advance_block().await?;
    let tx_hash = *payload
        .block()
        .body()
        .transactions
        .first()
        .unwrap()
        .tx_hash();
    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let receipt: Value = client
        .request("eth_getTransactionReceipt", (tx_hash,))
        .await?;

    assert_eq!(receipt["type"].as_str(), Some("0x7f"));
    // version is JSON-RPC quantity-encoded (string "0x1"), not a number.
    assert_eq!(receipt["version"].as_str(), Some("0x1"));
    assert_eq!(receipt["feeTokenID"].as_str(), Some("0x1"));
    assert_eq!(
        receipt["reference"].as_str(),
        Some(expected_reference.as_str())
    );
    assert_eq!(receipt["memo"].as_str(), Some(expected_memo.as_str()));
    assert!(
        receipt["feeRate"].as_str().is_some(),
        "feeRate should be serialized for token-fee MorphTx receipts"
    );
    assert!(
        receipt["tokenScale"].as_str().is_some(),
        "tokenScale should be serialized for token-fee MorphTx receipts"
    );
    assert!(
        receipt["feeLimit"].as_str().is_some(),
        "feeLimit should be serialized for token-fee MorphTx receipts"
    );
    assert!(
        receipt["l1Fee"]
            .as_str()
            .is_some_and(|value| value != "0x0"),
        "l1Fee should be serialized as a non-zero quantity for calldata txs"
    );

    Ok(())
}

/// MorphTx v1 pays directly in ETH when `feeTokenID` is zero, so no token
/// exchange rate or scale applies to its receipt.
#[tokio::test(flavor = "multi_thread")]
async fn morph_tx_v1_eth_receipt_omits_token_exchange_metadata() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();

    let raw_tx = MorphTxBuilder::new(wallet.chain_id, wallet.inner.clone(), 0)
        .with_v1_eth_fee()
        .build_signed()?;
    node.rpc.inject_tx(raw_tx).await?;

    let payload = node.advance_block().await?;
    let tx_hash = *payload
        .block()
        .body()
        .transactions
        .first()
        .unwrap()
        .tx_hash();
    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let receipt: Value = client
        .request("eth_getTransactionReceipt", (tx_hash,))
        .await?;

    assert_eq!(receipt["type"].as_str(), Some("0x7f"));
    assert_eq!(receipt["version"].as_str(), Some("0x1"));
    assert_eq!(receipt["feeTokenID"].as_str(), Some("0x0"));
    assert_eq!(receipt["feeLimit"].as_str(), Some("0x0"));
    assert!(receipt["feeRate"].is_null());
    assert!(receipt["tokenScale"].is_null());

    Ok(())
}

/// Standard (non-MorphTx) receipts must keep Morph fee pointers as JSON null.
///
/// `@morph-network/viem` and indexers treat `feeTokenID != null` as "this is an
/// alt-fee transaction". Filling `"0x0"` would misclassify every EIP-1559 tx.
#[tokio::test(flavor = "multi_thread")]
async fn standard_transaction_receipt_exposes_null_fee_fields_over_rpc() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();

    let raw_tx = make_transfer_tx(wallet.chain_id, wallet.inner.clone(), 0).await;
    node.rpc.inject_tx(raw_tx).await?;

    let payload = node.advance_block().await?;
    let tx_hash = *payload
        .block()
        .body()
        .transactions
        .first()
        .unwrap()
        .tx_hash();
    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let receipt: Value = client
        .request("eth_getTransactionReceipt", (tx_hash,))
        .await?;

    assert_ne!(receipt["type"].as_str(), Some("0x7f"));
    // geth's version field is a value type, so unset receipts still emit "0x0".
    assert_eq!(receipt["version"].as_str(), Some("0x0"));
    for field in ["feeTokenID", "feeRate", "tokenScale", "feeLimit"] {
        assert!(
            receipt[field].is_null(),
            "{field} must be JSON null for non-MorphTx receipts, got {}",
            receipt[field]
        );
    }
    assert!(receipt["reference"].is_null());
    assert!(receipt["memo"].is_null());

    Ok(())
}

/// `eth_getBlockReceipts` uses the same Morph receipt converter as per-tx receipt RPCs.
#[tokio::test(flavor = "multi_thread")]
async fn block_receipts_expose_morph_fields_over_rpc() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();

    let reference = B256::with_last_byte(0x66);
    let memo = alloy_primitives::Bytes::from_static(b"block-receipts");
    let expected_reference = reference.to_string();
    let expected_memo = memo.to_string();

    let raw_tx = MorphTxBuilder::new(wallet.chain_id, wallet.inner.clone(), 0)
        .with_v1_token_fee(TEST_TOKEN_ID)
        .with_reference(reference)
        .with_memo(memo)
        .with_data(vec![0xbb; 16])
        .build_signed()?;
    node.rpc.inject_tx(raw_tx).await?;

    let payload = node.advance_block().await?;
    let block_number = payload.block().number();
    let block_number_param = format!("0x{block_number:x}");
    let tx_hash = *payload
        .block()
        .body()
        .transactions
        .first()
        .unwrap()
        .tx_hash();
    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let tx_receipt: Value = client
        .request("eth_getTransactionReceipt", (tx_hash,))
        .await?;
    let block_receipts: Value = client
        .request("eth_getBlockReceipts", (block_number_param,))
        .await?;
    let block_receipt = block_receipts
        .as_array()
        .and_then(|receipts| receipts.first())
        .ok_or_else(|| eyre::eyre!("expected a block receipt"))?;

    for field in [
        "type",
        "version",
        "feeTokenID",
        "feeRate",
        "tokenScale",
        "feeLimit",
        "reference",
        "memo",
        "l1Fee",
    ] {
        assert_eq!(
            block_receipt[field], tx_receipt[field],
            "block receipt field {field} must match eth_getTransactionReceipt"
        );
    }
    assert_eq!(block_receipt["type"].as_str(), Some("0x7f"));
    assert_eq!(
        block_receipt["reference"].as_str(),
        Some(expected_reference.as_str())
    );
    assert_eq!(block_receipt["memo"].as_str(), Some(expected_memo.as_str()));

    Ok(())
}

/// `eth_getTransactionByHash` exposes MorphTx reference and memo over JSON-RPC.
#[tokio::test(flavor = "multi_thread")]
async fn transaction_by_hash_exposes_morph_fields_over_rpc() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();

    let reference = B256::with_last_byte(0x55);
    let memo = alloy_primitives::Bytes::from_static(b"memo-check");
    let expected_reference = reference.to_string();
    let expected_memo = memo.to_string();

    let raw_tx = MorphTxBuilder::new(wallet.chain_id, wallet.inner.clone(), 0)
        .with_v1_token_fee(TEST_TOKEN_ID)
        .with_reference(reference)
        .with_memo(memo)
        .build_signed()?;
    node.rpc.inject_tx(raw_tx).await?;

    let payload = node.advance_block().await?;
    let tx_hash = *payload
        .block()
        .body()
        .transactions
        .first()
        .unwrap()
        .tx_hash();
    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let tx: Value = client
        .request("eth_getTransactionByHash", (tx_hash,))
        .await?;

    assert_eq!(tx["hash"].as_str(), Some(tx_hash.to_string().as_str()));
    assert_eq!(tx["type"].as_str(), Some("0x7f"));
    // version is JSON-RPC quantity-encoded (string "0x1"), not a number.
    assert_eq!(tx["version"].as_str(), Some("0x1"));
    assert_eq!(tx["feeTokenID"].as_str(), Some("0x1"));
    assert!(tx["feeLimit"].as_str().is_some());
    assert_eq!(tx["reference"].as_str(), Some(expected_reference.as_str()));
    assert_eq!(tx["memo"].as_str(), Some(expected_memo.as_str()));

    Ok(())
}

/// `eth_getTransactionByHash` exposes the MorphTx v2 authorization list with the
/// same tuple shape as an EIP-7702 transaction.
#[tokio::test(flavor = "multi_thread")]
async fn transaction_by_hash_exposes_authorization_list_for_morph_tx_v2() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();
    let chain_id = wallet.chain_id;

    let authority_signer = wallet_at_index(1, chain_id);
    let delegate = Address::with_last_byte(0x42);
    let authorization = sign_authorization(&authority_signer, chain_id, delegate, 0)?;
    let expected_tuple = serde_json::to_value(&authorization)?;

    let raw_tx = MorphTxBuilder::new(chain_id, wallet.inner.clone(), 0)
        .with_v2_token_fee(TEST_TOKEN_ID)
        .with_authorization_list(vec![authorization])
        .with_to(Address::with_last_byte(0x99))
        .build_signed()?;
    node.rpc.inject_tx(raw_tx).await?;

    let payload = node.advance_block().await?;
    let tx_hash = *payload
        .block()
        .body()
        .transactions
        .first()
        .unwrap()
        .tx_hash();
    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let tx: Value = client
        .request("eth_getTransactionByHash", (tx_hash,))
        .await?;

    assert_eq!(tx["type"].as_str(), Some("0x7f"));
    assert_eq!(tx["version"].as_str(), Some("0x2"));
    assert_eq!(tx["feeTokenID"].as_str(), Some("0x1"));
    let list = tx["authorizationList"]
        .as_array()
        .expect("MorphTx v2 must expose authorizationList");
    assert_eq!(list.len(), 1);
    for key in ["chainId", "address", "nonce", "yParity", "r", "s"] {
        assert_eq!(
            list[0][key], expected_tuple[key],
            "authorization tuple `{key}` must match the 0x04 JSON shape"
        );
    }

    // Receipt shape is unchanged: only `version` moves to 0x2.
    let receipt: Value = client
        .request("eth_getTransactionReceipt", (tx_hash,))
        .await?;
    assert_eq!(receipt["type"].as_str(), Some("0x7f"));
    assert_eq!(receipt["version"].as_str(), Some("0x2"));
    assert!(receipt.get("authorizationList").is_none());

    Ok(())
}

/// `eth_estimateGas` for a MorphTx v2 request executes with the authorization
/// list, so the estimate covers the 25 000 gas per authorization on top of the
/// plain-call cost. The version is never part of the request: a memo makes the
/// request a MorphTx (V1), the list raises it to V2, and a legacy `version`
/// key changes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn estimate_gas_for_morph_tx_v2_includes_authorization_gas() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();
    let chain_id = wallet.chain_id;
    let sender = wallet.inner.address();

    // Produce a block so the L1 gas oracle state (genesis alloc) is live.
    advance_chain(1, &mut node, wallet_to_arc(wallet)).await?;

    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let authority_signer = wallet_at_index(1, chain_id);
    let authorization = sign_authorization(
        &authority_signer,
        chain_id,
        Address::with_last_byte(0x42),
        0,
    )?;

    let base_request = serde_json::json!({
        "from": sender,
        "to": Address::with_last_byte(0x99),
        "value": "0x0",
        "maxFeePerGas": "0x4a817c800",
        "maxPriorityFeePerGas": "0x4a817c800",
        "memo": "0x6d",
    });

    let v1_request = base_request.clone();
    let v1_estimate: alloy_primitives::U64 = client
        .request("eth_estimateGas", (v1_request.clone(),))
        .await?;

    // A legacy `version` key is ignored: same request, same estimate.
    let mut legacy_request = v1_request;
    legacy_request["version"] = serde_json::json!("0x1");
    let legacy_estimate: alloy_primitives::U64 =
        client.request("eth_estimateGas", (legacy_request,)).await?;
    assert_eq!(legacy_estimate, v1_estimate);

    let mut v2_request = base_request;
    v2_request["authorizationList"] = serde_json::json!([serde_json::to_value(&authorization)?]);
    let v2_estimate: alloy_primitives::U64 = client
        .request("eth_estimateGas", (v2_request.clone(),))
        .await?;

    assert!(
        v1_estimate.to::<u64>() >= 21_000,
        "v1 estimate: {v1_estimate}"
    );
    assert!(
        v2_estimate.to::<u64>() >= v1_estimate.to::<u64>() + 25_000,
        "v2 estimate {v2_estimate} must add the per-authorization intrinsic gas over v1 {v1_estimate}"
    );

    // `eth_call` takes the same V2 shape (fee charge disabled, list still applied).
    let call_result: Value = client
        .request("eth_call", (v2_request.clone(), "latest"))
        .await?;
    assert_eq!(call_result.as_str(), Some("0x"));

    // Without authorizations (`[]` or no key at all) the request is a v1 again,
    // so it costs exactly what the v1 estimate costs.
    let mut empty_v2_request = v2_request;
    empty_v2_request["authorizationList"] = serde_json::json!([]);
    let empty_v2_estimate: alloy_primitives::U64 = client
        .request("eth_estimateGas", (empty_v2_request.clone(),))
        .await?;
    assert_eq!(
        empty_v2_estimate, v1_estimate,
        "an empty authorization list must cost the same gas as v1"
    );
    empty_v2_request
        .as_object_mut()
        .unwrap()
        .remove("authorizationList");
    let absent_list_estimate: alloy_primitives::U64 = client
        .request("eth_estimateGas", (empty_v2_request.clone(),))
        .await?;
    assert_eq!(absent_list_estimate, v1_estimate);
    let call_result: Value = client
        .request("eth_call", (empty_v2_request, "latest"))
        .await?;
    assert_eq!(call_result.as_str(), Some("0x"));

    Ok(())
}

/// Simulation is not fork-gated, exactly like V1 (geth only gates
/// `setDefaults`, i.e. the send paths): before Celadon `eth_estimateGas` and
/// `eth_call` still simulate a V2 request, while sending the same transaction
/// is rejected by the pool.
#[tokio::test(flavor = "multi_thread")]
async fn simulation_of_morph_tx_v2_is_not_fork_gated_before_celadon() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new()
        .with_schedule(HardforkSchedule::PreCeladon)
        .build()
        .await?;
    let node = nodes.pop().unwrap();
    let chain_id = wallet.chain_id;
    let sender = wallet.inner.address();
    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let authority_signer = wallet_at_index(1, chain_id);
    let authorization = sign_authorization(
        &authority_signer,
        chain_id,
        Address::with_last_byte(0x42),
        0,
    )?;

    let request = serde_json::json!({
        "from": sender,
        "to": Address::with_last_byte(0x99),
        "value": "0x0",
        "maxFeePerGas": "0x4a817c800",
        "maxPriorityFeePerGas": "0x4a817c800",
        "memo": "0x6d",
        "authorizationList": [serde_json::to_value(&authorization)?],
    });
    let estimate: alloy_primitives::U64 = client
        .request("eth_estimateGas", (request.clone(),))
        .await?;
    assert!(
        estimate.to::<u64>() >= 21_000 + 25_000,
        "pre-Celadon estimate must still price the authorization: {estimate}"
    );
    let call_result: Value = client.request("eth_call", (request, "latest")).await?;
    assert_eq!(call_result.as_str(), Some("0x"));

    // Sending the same transaction is where the fork gate lives.
    let raw_tx = MorphTxBuilder::new(chain_id, wallet.inner.clone(), 0)
        .with_v2_eth_fee()
        .with_authorization_list(vec![authorization])
        .with_to(Address::with_last_byte(0x99))
        .build_signed()?;
    let err = node
        .rpc
        .inject_tx(raw_tx)
        .await
        .expect_err("MorphTx v2 must be rejected by the pool before Celadon");
    assert!(
        err.to_string().contains("not yet active"),
        "unexpected error: {err}"
    );

    Ok(())
}

/// `eth_call` applies a self-delegating V2 authorization list before the call,
/// with the same nonce rule as real execution: the sender's nonce is bumped
/// first, so the tuple must carry `state nonce + 1`. Calling the sender itself
/// then executes the delegate's code; a tuple signed with the current state
/// nonce is skipped and the call hits an EOA (empty return).
#[tokio::test(flavor = "multi_thread")]
async fn eth_call_applies_self_delegation_for_morph_tx_v2() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    use super::helpers::{RETURN_WORD_42_RUNTIME, init_code_for};
    use morph_node::test_utils::make_deploy_tx;

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();
    let chain_id = wallet.chain_id;
    let sender = wallet.inner.address();

    // Block 1: deploy the returning delegate; the sender's on-chain nonce is now 1.
    let deploy_tx = make_deploy_tx(
        chain_id,
        wallet.inner.clone(),
        0,
        init_code_for(RETURN_WORD_42_RUNTIME),
    )?;
    node.rpc.inject_tx(deploy_tx).await?;
    node.advance_block().await?;
    let delegate = Address::create(&sender, 0);

    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let call_with_auth_nonce = |auth_nonce: u64| -> eyre::Result<serde_json::Value> {
        let authorization = sign_authorization(&wallet.inner, chain_id, delegate, auth_nonce)?;
        Ok(serde_json::json!({
            "from": sender,
            "to": sender,
            "nonce": "0x1",
            "memo": "0x6d",
            "maxFeePerGas": "0x4a817c800",
            "maxPriorityFeePerGas": "0x4a817c800",
            "authorizationList": [serde_json::to_value(&authorization)?],
        }))
    };

    // state nonce 1 → bumped to 2 before the list is applied → tuple nonce 2 applies.
    let result: Value = client
        .request("eth_call", (call_with_auth_nonce(2)?, "latest"))
        .await?;
    assert_eq!(
        result.as_str(),
        Some(format!("0x{:064x}", 0x42).as_str()),
        "the call must execute the delegate's code via the sender"
    );

    // A tuple signed with the un-bumped nonce is skipped: the sender stays an EOA.
    let result: Value = client
        .request("eth_call", (call_with_auth_nonce(1)?, "latest"))
        .await?;
    assert_eq!(result.as_str(), Some("0x"));

    // Nothing leaked from the simulation into the canonical state.
    let state = node.inner.provider.latest()?;
    assert!(
        state
            .account_code(&sender)?
            .is_none_or(|code| code.is_empty())
    );

    Ok(())
}

/// Produces a simple one-transaction block on the standard Jade profile and returns the
/// node and identifiers needed by the replay-based debug / trace RPCs.
async fn build_standard_jade_block_for_debug_trace() -> eyre::Result<(MorphTestNode, B256, B256)> {
    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();

    let tx = TxLegacy {
        chain_id: Some(wallet.chain_id),
        nonce: 0,
        gas_limit: 21_000,
        gas_price: 20_000_000_000u128,
        to: TxKind::Call(Address::with_last_byte(0x42)),
        value: U256::from(100),
        input: Bytes::new(),
    };
    let sig = wallet
        .inner
        .sign_hash_sync(&tx.signature_hash())
        .map_err(|e| eyre::eyre!("signing failed: {e}"))?;
    let raw_tx: Bytes = MorphTxEnvelope::Legacy(tx.into_signed(sig))
        .encoded_2718()
        .into();
    node.rpc.inject_tx(raw_tx).await?;

    let payload = node.advance_block().await?;
    let tx_hash = *payload
        .block()
        .body()
        .transactions
        .first()
        .expect("produced block should contain the submitted tx")
        .tx_hash();
    let block_hash = payload.block().hash();

    Ok((node, tx_hash, block_hash))
}

/// Comprehensive test: debug + trace replay APIs on a standard Jade block with Cancun active.
///
/// Uses internal APIs (debug_api / trace_api) directly via `node.rpc.inner`.
/// This avoids HTTP serialization overhead
/// and the TaskManager lifetime pitfalls of the HTTP path.
#[tokio::test(flavor = "multi_thread")]
async fn debug_trace_replay_apis_work_for_standard_jade_block() -> eyre::Result<()> {
    use alloy_rpc_types_eth::TransactionRequest;
    use morph_rpc::MorphTransactionRequest;

    reth_tracing::init_test_tracing();

    let (node, tx_hash, block_hash) = build_standard_jade_block_for_debug_trace().await?;

    // Verify parent_beacon_block_root is None (Morph L2 does not use beacon chain)
    let block = node
        .inner
        .provider
        .block_by_hash(block_hash)?
        .expect("block should exist");
    assert!(
        block.header.inner.parent_beacon_block_root.is_none(),
        "Morph L2 blocks must not carry parentBeaconBlockRoot"
    );

    // ----------------------------------------------------------------
    // debug_traceTransaction (default structLogs tracer)
    // ----------------------------------------------------------------
    node.rpc
        .inner
        .debug_api()
        .debug_trace_transaction(tx_hash, Default::default())
        .await?;

    // ----------------------------------------------------------------
    // debug_traceBlock by hash and by number
    // ----------------------------------------------------------------
    let traces_by_hash = node
        .rpc
        .inner
        .debug_api()
        .debug_trace_block(block_hash.into(), Default::default())
        .await?;
    assert_eq!(
        traces_by_hash.len(),
        1,
        "block should contain exactly one tx trace"
    );

    let traces_by_number = node
        .rpc
        .inner
        .debug_api()
        .debug_trace_block(1u64.into(), Default::default())
        .await?;
    assert_eq!(traces_by_number.len(), 1);

    // ----------------------------------------------------------------
    // trace_transaction (parity-style)
    // ----------------------------------------------------------------
    let parity_traces = node
        .rpc
        .inner
        .trace_api()
        .trace_transaction(tx_hash)
        .await?;
    assert!(
        parity_traces.is_some_and(|t| !t.is_empty()),
        "trace_transaction should return non-empty traces"
    );

    // ----------------------------------------------------------------
    // trace_block (parity-style)
    // ----------------------------------------------------------------
    let block_traces = node
        .rpc
        .inner
        .trace_api()
        .trace_block(block_hash.into())
        .await?;
    assert!(
        block_traces.is_some_and(|t| !t.is_empty()),
        "trace_block should return non-empty traces"
    );

    // ----------------------------------------------------------------
    // debug_traceCall
    // ----------------------------------------------------------------
    let call = MorphTransactionRequest::from(TransactionRequest {
        from: Some(Address::with_last_byte(0x01)),
        to: Some(Address::with_last_byte(0x42).into()),
        gas: Some(21_000),
        gas_price: Some(20_000_000_000),
        value: Some(U256::ZERO),
        ..Default::default()
    });
    node.rpc
        .inner
        .debug_api()
        .debug_trace_call(call, Some(block_hash.into()), Default::default())
        .await?;

    Ok(())
}

/// `eth_estimateGas` rejects a request whose sender cannot cover the L1 data fee.
///
/// Exercises the `MorphEthApi::caller_gas_allowance` override. The upstream
/// `estimate_gas_with` removes `EvmFeatures::FEE_CHARGE`, so the EVM handler
/// short-circuits and never checks balance — the L1 fee cap must instead be
/// enforced in the gas-allowance pre-check.
///
/// Setup:
/// - An unfunded random sender (`balance = 0`).
/// - A zero-value transfer with a non-zero `gasPrice` so the request goes
///   through the balance-based allowance cap.
///
/// Expected:
/// - The RPC returns an error whose message contains
///   `"insufficient funds for l1 fee"` (matches go-ethereum's error string
///   for this case).
#[tokio::test(flavor = "multi_thread")]
async fn estimate_gas_reports_insufficient_funds_for_l1_fee() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();

    // Produce a block so the L1 gas oracle state (genesis alloc) is live
    // and `caller_gas_allowance` can read the Curie slots.
    advance_chain(1, &mut node, wallet_to_arc(wallet)).await?;

    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    // Unfunded random sender.
    let poor_sender = Address::random();
    let recipient = Address::random();

    let params = (serde_json::json!({
        "from": poor_sender,
        "to": recipient,
        "value": "0x0",
        "gasPrice": "0x3b9aca00", // 1 Gwei — ensures the balance-based cap runs
    }),);

    let result: Result<Value, _> = client.request("eth_estimateGas", params).await;

    let err =
        result.expect_err("eth_estimateGas must fail for a sender that cannot cover the L1 fee");
    let err_str = err.to_string();
    assert!(
        err_str.contains("insufficient funds for l1 fee"),
        "expected 'insufficient funds for l1 fee', got: {err_str}"
    );

    Ok(())
}

/// `eth_call` does NOT reject an unfunded sender on L1-fee grounds.
///
/// This is the companion to `estimate_gas_reports_insufficient_funds_for_l1_fee`
/// — same caller/scenario, but invoked via `eth_call` instead of
/// `eth_estimateGas`. morph-geth's `DoCall` uses
/// `ApplyMessage(..., Big0)`, so L1 fee is not deducted for this RPC
/// path; our override must stay out of `eth_call`'s way.
///
/// Setup:
/// - An unfunded random sender (`balance = 0`).
/// - `eth_call` with non-zero `gasPrice`, without explicit `gas` — the
///   path that routes through `Call::caller_gas_allowance`.
///
/// Expected:
/// - The call succeeds (empty output is fine; we only check that no
///   `"insufficient funds"` error is returned).
#[tokio::test(flavor = "multi_thread")]
async fn eth_call_does_not_reject_unfunded_sender_on_l1_fee() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();

    advance_chain(1, &mut node, wallet_to_arc(wallet)).await?;

    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let poor_sender = Address::random();
    let recipient = Address::random();

    let params = (
        serde_json::json!({
            "from": poor_sender,
            "to": recipient,
            "value": "0x0",
            "gasPrice": "0x3b9aca00",
        }),
        "latest",
    );

    let result: Result<Value, _> = client.request("eth_call", params).await;

    // eth_call may surface a revert error for other reasons, but it must
    // never bubble up our L1-fee / transfer affordability errors.
    if let Err(err) = &result {
        let err_str = err.to_string();
        assert!(
            !err_str.contains("insufficient funds"),
            "eth_call must not reject on L1-fee grounds: {err_str}"
        );
    }

    Ok(())
}

/// MorphTx token-fee `eth_call` does NOT reject a zero-ETH sender on
/// `(ETH_balance − value) / gas_price` grounds.
///
/// Guards against a regression where the shared
/// `Call::caller_gas_allowance` hook short-circuits to upstream's
/// ETH-based allowance for `eth_call` / `createAccessList`. For a
/// MorphTx paying fees in a token, the caller can legitimately hold
/// zero ETH — gas and L1 fee come out of the fee token. Applying the
/// upstream ETH cap would set the allowance to 0 (or reject outright)
/// and break token-fee `eth_call` / `createAccessList`.
///
/// Setup:
/// - An unfunded random sender (`balance = 0`).
/// - `eth_call` with `feeTokenID = 1`, non-zero `gasPrice`, no explicit
///   `gas` — the path that routes through `caller_gas_allowance`.
///
/// Expected:
/// - The call must not surface our `insufficient funds for transfer`
///   or `insufficient funds for l1 fee` errors (it may return a
///   pass-through EVM/handler error such as "invalid fee token" if the
///   test genesis doesn't have token 1 wired up, which is out of scope).
#[tokio::test(flavor = "multi_thread")]
async fn eth_call_token_fee_does_not_reject_zero_eth_sender() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();

    advance_chain(1, &mut node, wallet_to_arc(wallet)).await?;

    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let poor_sender = Address::random();
    let recipient = Address::random();

    let params = (
        serde_json::json!({
            "from": poor_sender,
            "to": recipient,
            "value": "0x0",
            "gasPrice": "0x3b9aca00",
            "feeTokenID": "0x1",
            "feeLimit": "0xde0b6b3a7640000",   // 1e18 token units
        }),
        "latest",
    );

    let result: Result<Value, _> = client.request("eth_call", params).await;

    if let Err(err) = &result {
        let err_str = err.to_string();
        assert!(
            !err_str.contains("insufficient funds for transfer")
                && !err_str.contains("insufficient funds for l1 fee"),
            "token-fee eth_call must not reject on ETH-balance grounds: {err_str}"
        );
    }

    Ok(())
}

/// `eth_estimateGas` rejects a request whose sender cannot afford `tx.value`.
///
/// Exercises the first balance check in `MorphEthApi::caller_gas_allowance`
/// — the `value` check that fires before the L1 fee is compared to the balance.
///
/// Setup:
/// - An unfunded random sender (`balance = 0`).
/// - A non-zero `value`, which makes `value > balance` trivially true.
///
/// Expected:
/// - The RPC returns an error whose message contains
///   `"insufficient funds for transfer"` (matches go-ethereum's error string
///   for this case).
#[tokio::test(flavor = "multi_thread")]
async fn estimate_gas_reports_insufficient_funds_for_transfer() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();

    advance_chain(1, &mut node, wallet_to_arc(wallet)).await?;

    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let poor_sender = Address::random();
    let recipient = Address::random();

    let params = (serde_json::json!({
        "from": poor_sender,
        "to": recipient,
        "value": "0x64", // 100 wei > 0 balance
        "gasPrice": "0x3b9aca00",
    }),);

    let result: Result<Value, _> = client.request("eth_estimateGas", params).await;

    let err =
        result.expect_err("eth_estimateGas must fail when value exceeds the sender's balance");
    let err_str = err.to_string();
    assert!(
        err_str.contains("insufficient funds for transfer"),
        "expected 'insufficient funds for transfer', got: {err_str}"
    );

    Ok(())
}

/// Simulation RPCs reject requests specifying an unregistered fee token ID.
#[tokio::test(flavor = "multi_thread")]
async fn simulation_rpcs_reject_unregistered_fee_token() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();

    advance_chain(1, &mut node, wallet_to_arc(wallet)).await?;

    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let sender = Address::random();
    let recipient = Address::random();

    let request = serde_json::json!({
        "from": sender,
        "to": recipient,
        "value": "0x0",
        "feeTokenID": "0xffff", // 65535, unregistered
    });

    let result: Result<Value, _> = client.request("eth_estimateGas", (request.clone(),)).await;

    let err = result.expect_err("eth_estimateGas must fail for unregistered fee token");
    let err_str = err.to_string();
    assert!(
        err_str.contains("Token with ID 65535 is not registered"),
        "expected 'Token with ID 65535 is not registered', got: {err_str}"
    );

    let result: Result<Value, _> = client.request("eth_call", (request, "latest")).await;
    let err = result.expect_err("eth_call must fail for unregistered fee token");
    let err_str = err.to_string();
    assert!(
        err_str.contains("Token with ID 65535 is not registered"),
        "expected 'Token with ID 65535 is not registered', got: {err_str}"
    );

    Ok(())
}

/// A legacy `gasPrice` must not strip `feeTokenID` on simulation RPCs.
///
/// geth applies the "legacy gasPrice forces a standard transaction" rule only in
/// `toTransaction` (real transaction construction), never in `ToMessage`, so
/// `eth_call` / `eth_estimateGas` keep the fee token. Dropping it made morph-reth
/// silently price a token-fee request as an ETH transaction: with an unregistered
/// token the request succeeded with `0x5208` instead of being rejected.
#[tokio::test(flavor = "multi_thread")]
async fn simulation_rpcs_keep_fee_token_with_legacy_gas_price() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();

    advance_chain(1, &mut node, wallet_to_arc(wallet)).await?;

    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let sender = Address::random();
    let recipient = Address::random();

    // A non-zero legacy gasPrice previously forced the standard-transaction path.
    let request = serde_json::json!({
        "from": sender,
        "to": recipient,
        "value": "0x0",
        "gasPrice": "0x3b9aca00",
        "feeTokenID": "0xffff", // 65535, unregistered
    });

    let result: Result<Value, _> = client.request("eth_estimateGas", (request.clone(),)).await;
    let err = result
        .expect_err("eth_estimateGas must not drop feeTokenID when gasPrice is set")
        .to_string();
    assert!(
        err.contains("invalid fee token"),
        "expected 'invalid fee token', got: {err}"
    );

    let result: Result<Value, _> = client.request("eth_call", (request, "latest")).await;
    let err = result
        .expect_err("eth_call must not drop feeTokenID when gasPrice is set")
        .to_string();
    assert!(
        err.contains("Token with ID 65535 is not registered"),
        "expected 'Token with ID 65535 is not registered', got: {err}"
    );

    Ok(())
}

/// Native Reth 2.5.2 `eth_getProof` and `eth_getMultiProof` succeed on latest without proof-history.
#[tokio::test(flavor = "multi_thread")]
async fn native_get_proof_and_get_multi_proof_succeed_on_latest() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();
    let sender = wallet.inner.address();

    advance_chain(1, &mut node, wallet_to_arc(wallet)).await?;

    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    // 1. eth_getProof on latest
    let proof: Value = client
        .request("eth_getProof", (sender, Vec::<String>::new(), "latest"))
        .await?;
    assert_eq!(
        proof["address"].as_str().unwrap().to_lowercase(),
        sender.to_string().to_lowercase()
    );
    assert!(proof["accountProof"].is_array());

    // 2. eth_getMultiProof on latest
    let multi_proof: Value = client
        .request(
            "eth_getMultiProof",
            (vec![(sender, Vec::<B256>::new())], "latest"),
        )
        .await?;
    assert!(multi_proof.is_array());
    assert_eq!(multi_proof.as_array().unwrap().len(), 1);
    assert_eq!(
        multi_proof[0]["address"].as_str().unwrap().to_lowercase(),
        sender.to_string().to_lowercase()
    );
    assert!(multi_proof[0]["accountProof"].is_array());

    Ok(())
}

/// `eth_estimateGas` caps caller gas allowance using `maxFeePerGas` (not `effective_gas_price`).
///
/// With Morph's 0.001 Gwei `baseFee`, a request with `maxFeePerGas = 100 Gwei` and
/// `maxPriorityFeePerGas = 0` has `effective_gas_price = 0.001 Gwei` (100,000x smaller).
/// A sender holding 0.0001 ETH can only afford <= 1,000 gas at 100 Gwei (< 21,000), so
/// estimation must reject instead of returning 21,000.
#[tokio::test(flavor = "multi_thread")]
async fn estimate_gas_caps_eip1559_allowance_by_max_fee_per_gas() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();
    advance_chain(1, &mut node, wallet_to_arc(wallet)).await?;

    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let sender = Address::random();
    let recipient = Address::random();
    // 0.0001 ETH = 100_000_000_000_000 wei:
    // - at 100 Gwei maxFeePerGas: affords <= 1,000 gas (< 21,000) -> must fail
    // - at 1 Gwei maxFeePerGas: affords ~100,000 gas (>= 21,000) -> must succeed
    let state_overrides = serde_json::json!({
        sender.to_string(): { "balance": "0x5af3107a4000" }
    });

    let high_max_fee_req = serde_json::json!({
        "from": sender,
        "to": recipient,
        "value": "0x0",
        "maxFeePerGas": "0x174876e800",        // 100 Gwei
        "maxPriorityFeePerGas": "0x0",         // 0 tip -> effective = baseFee (0.001 Gwei)
    });
    let err = client
        .request::<_, Value>(
            "eth_estimateGas",
            (high_max_fee_req, "latest", state_overrides.clone()),
        )
        .await
        .expect_err("allowance must use maxFeePerGas, not effective_gas_price")
        .to_string();
    assert!(
        err.contains("gas required exceeds allowance"),
        "expected gas allowance error, got: {err}"
    );

    let affordable_req = serde_json::json!({
        "from": sender,
        "to": recipient,
        "value": "0x0",
        "maxFeePerGas": "0x3b9aca00",          // 1 Gwei
        "maxPriorityFeePerGas": "0x0",
    });
    let gas: U256 = client
        .request(
            "eth_estimateGas",
            (affordable_req, "latest", state_overrides),
        )
        .await?;
    assert_eq!(gas, U256::from(21_000u64));

    Ok(())
}

/// `eth_estimateGas` must not short-circuit basic transfers to 21,000 gas when either
/// an explicit `gas` limit or the caller's balance allowance is below 21,000.
#[tokio::test(flavor = "multi_thread")]
async fn estimate_gas_basic_transfer_respects_cap_below_21k() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();
    let rich_sender = wallet.inner.address();
    advance_chain(1, &mut node, wallet_to_arc(wallet)).await?;

    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let recipient = Address::random();

    // 1. Explicit gas < 21_000 must fail instead of returning 21_000.
    let explicit_low_gas = serde_json::json!({
        "from": rich_sender,
        "to": recipient,
        "value": "0x0",
        "gas": "0x2710", // 10,000 < 21,000
    });
    let err = client
        .request::<_, Value>("eth_estimateGas", (explicit_low_gas,))
        .await
        .expect_err("explicit gas < 21,000 must not short-circuit to 21,000")
        .to_string();
    assert!(
        err.contains("gas required exceeds allowance (10000)"),
        "expected allowance error for gas 10000, got: {err}"
    );

    // 2. Balance allowance in (0, 21_000) must also fail instead of returning 21,000.
    let limited_sender = Address::random();
    let state_overrides = serde_json::json!({
        limited_sender.to_string(): { "balance": "0x5af3107a4000" } // 0.0001 ETH
    });
    let low_allowance_req = serde_json::json!({
        "from": limited_sender,
        "to": recipient,
        "value": "0x0",
        "gasPrice": "0x2540be400", // 10 Gwei -> allowance <= 10,000 < 21,000
    });
    let err = client
        .request::<_, Value>(
            "eth_estimateGas",
            (low_allowance_req, "latest", state_overrides),
        )
        .await
        .expect_err("balance allowance < 21,000 must not short-circuit to 21,000")
        .to_string();
    assert!(
        err.contains("gas required exceeds allowance"),
        "expected allowance error, got: {err}"
    );

    Ok(())
}

/// EIP-1559 `eth_estimateGas` requests whose execution reverts because balance capping
/// starves the call of gas must report an out-of-gas error rather than `execution reverted`,
/// while genuine unconditional reverts still report `execution reverted`.
#[tokio::test(flavor = "multi_thread")]
async fn estimate_gas_eip1559_inner_oog_revert_reports_out_of_gas() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    use super::helpers::init_code_for;
    use morph_node::test_utils::make_deploy_tx;

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();
    let chain_id = wallet.chain_id;
    let rich_sender = wallet.inner.address();

    // Runtime 1: reverts if remaining `GAS < 65,536`, otherwise `STOP`.
    //   0x00: PUSH3 0x010000 (65536)
    //   0x04: GAS
    //   0x05: LT               (remaining < 65536)
    //   0x06: PUSH1 0x0a
    //   0x08: JUMPI
    //   0x09: STOP
    //   0x0a: JUMPDEST
    //   0x0b: PUSH0 PUSH0 REVERT
    const GAS_GATED_REVERT_RUNTIME: &[u8] = &[
        0x62, 0x01, 0x00, 0x00, 0x5a, 0x10, 0x60, 0x0a, 0x57, 0x00, 0x5b, 0x5f, 0x5f, 0xfd,
    ];
    // Runtime 2: always reverts (`PUSH0 PUSH0 REVERT`).
    const ALWAYS_REVERT_RUNTIME: &[u8] = &[0x5f, 0x5f, 0xfd];

    let deploy_gated = make_deploy_tx(
        chain_id,
        wallet.inner.clone(),
        0,
        init_code_for(GAS_GATED_REVERT_RUNTIME),
    )?;
    let deploy_always = make_deploy_tx(
        chain_id,
        wallet.inner.clone(),
        1,
        init_code_for(ALWAYS_REVERT_RUNTIME),
    )?;
    node.rpc.inject_tx(deploy_gated).await?;
    node.rpc.inject_tx(deploy_always).await?;
    node.advance_block().await?;

    let gas_gated_contract = Address::create(&rich_sender, 0);
    let always_revert_contract = Address::create(&rich_sender, 1);

    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    // Sender with 0.005 ETH (5e15 wei) at maxFeePerGas = 100 Gwei (1e11 wei) ->
    // allowance is ~50,000 gas (>= 21,000 intrinsic, < 86,536 required to pass GAS check).
    let limited_sender = Address::random();
    let state_overrides = serde_json::json!({
        limited_sender.to_string(): { "balance": "0x11c37937e08000" } // 0.005 ETH
    });

    // 1. EIP-1559 request (no legacy `gasPrice`, no explicit `gas`) starved by balance cap
    //    must retry at `max_gas_limit` and report out-of-gas, NOT `execution reverted`.
    let starved_req = serde_json::json!({
        "from": limited_sender,
        "to": gas_gated_contract,
        "data": "0x",
        "maxFeePerGas": "0x174876e800", // 100 Gwei
        "maxPriorityFeePerGas": "0x0",
    });
    let err = client
        .request::<_, Value>(
            "eth_estimateGas",
            (starved_req, "latest", state_overrides.clone()),
        )
        .await
        .expect_err("balance-starved EIP-1559 call must fail")
        .to_string();
    assert!(
        err.contains("out of gas") || err.contains("gas required exceeds"),
        "expected out-of-gas diagnostic instead of execution reverted, got: {err}"
    );
    assert!(
        !err.contains("execution reverted"),
        "gas-starved EIP-1559 call must not be misreported as execution reverted: {err}"
    );

    // 2. Same contract with a well-funded sender succeeds.
    let funded_req = serde_json::json!({
        "from": rich_sender,
        "to": gas_gated_contract,
        "data": "0x",
        "maxFeePerGas": "0x174876e800",
        "maxPriorityFeePerGas": "0x0",
    });
    let gas: U256 = client.request("eth_estimateGas", (funded_req,)).await?;
    assert!(
        gas >= U256::from(86_536u64),
        "funded call must estimate enough gas to clear the 65,536 threshold, got {gas}"
    );

    // 3. Genuine unconditional revert still reports `execution reverted` even when gas-constrained.
    let always_revert_req = serde_json::json!({
        "from": limited_sender,
        "to": always_revert_contract,
        "data": "0x",
        "maxFeePerGas": "0x174876e800",
        "maxPriorityFeePerGas": "0x0",
    });
    let err = client
        .request::<_, Value>(
            "eth_estimateGas",
            (always_revert_req, "latest", state_overrides),
        )
        .await
        .expect_err("unconditional revert must fail")
        .to_string();
    assert!(
        err.contains("execution reverted"),
        "genuine contract revert must still report execution reverted, got: {err}"
    );

    Ok(())
}

/// `eth_sendRawTransactionSync` (EIP-7966) returns error code `4` with `data: "0x<txHash>"`
/// on timeout, and returns the transaction receipt once a block includes the transaction.
#[tokio::test(flavor = "multi_thread")]
async fn send_raw_transaction_sync_timeout_includes_tx_hash_data_and_returns_receipt()
-> eyre::Result<()> {
    use alloy_json_rpc::RpcError;
    use alloy_primitives::TxHash;
    use morph_node::test_utils::make_transfer_tx;
    use reth_transaction_pool::TransactionPool;

    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();

    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    // 1. Submit nonce=0 with a short timeout and no block produced -> EIP-7966 timeout
    //    with error code 4 and `error.data == "0x<txHash>"`.
    let raw_tx0 = make_transfer_tx(wallet.chain_id, wallet.inner.clone(), 0).await;
    let timeout_res = client
        .request::<_, Value>("eth_sendRawTransactionSync", (raw_tx0, 100u64))
        .await;
    let err = timeout_res.expect_err("sync submit without a block must time out");
    let RpcError::ErrorResp(err_obj) = err else {
        panic!("expected JSON-RPC Call error, got: {err:?}");
    };
    assert_eq!(
        err_obj.code, 4,
        "EIP-7966 timeout must return JSON-RPC error code 4, got: {err_obj:?}"
    );
    let data = err_obj
        .data
        .as_ref()
        .expect("EIP-7966 timeout must include tx hash in error.data");
    let timed_out_hash: TxHash =
        serde_json::from_str(data.get()).expect("error.data must be a 32-byte hex tx hash");

    // Advance block to confirm nonce=0 and verify the hash reported in timeout error.data matches.
    let payload0 = node.advance_block().await?;
    assert_eq!(payload0.block().body().transactions.len(), 1);
    let receipt0: Value = client
        .request("eth_getTransactionReceipt", (timed_out_hash,))
        .await?;
    assert_eq!(
        receipt0["transactionHash"].as_str(),
        Some(timed_out_hash.to_string().as_str())
    );

    // 2. Submit nonce=1 via `eth_sendRawTransactionSync` while advancing a block -> returns receipt.
    let raw_tx1 = make_transfer_tx(wallet.chain_id, wallet.inner.clone(), 1).await;
    let sync_client = client.clone();
    let sync_task = tokio::spawn(async move {
        sync_client
            .request::<_, Value>("eth_sendRawTransactionSync", (raw_tx1, 10_000u64))
            .await
    });

    // Wait briefly until tx1 enters the pool, then seal the block.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while node.inner.pool.pool_size().total == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "tx1 did not enter pool in time"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    node.advance_block().await?;

    let receipt1 = sync_task.await??;
    assert_eq!(receipt1["status"].as_str(), Some("0x1"));

    Ok(())
}

/// `eth_maxPriorityFeePerGas` and `eth_gasPrice` must never collapse to zero on
/// empty blocks, and must scale above the median tip when a block reaches capacity.
#[tokio::test(flavor = "multi_thread")]
async fn gas_price_oracle_returns_floor_on_empty_blocks_and_scales_at_capacity() -> eyre::Result<()>
{
    use alloy_consensus::TxEip1559;
    use morph_chainspec::{MORPH_BASE_FEE, MORPH_DEFAULT_PRIORITY_FEE};

    reth_tracing::init_test_tracing();

    // 1. Genesis and consecutive empty blocks must return MORPH_DEFAULT_PRIORITY_FEE,
    //    not 0x0 (which upstream `GasPriceOracle::suggest_tip_cap` produced).
    let (mut nodes, _wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();
    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let expected_tip = U256::from(MORPH_DEFAULT_PRIORITY_FEE);
    let expected_gas_price = U256::from(MORPH_BASE_FEE + MORPH_DEFAULT_PRIORITY_FEE);

    let genesis_tip: U256 = client.request_noparams("eth_maxPriorityFeePerGas").await?;
    let genesis_gas_price: U256 = client.request_noparams("eth_gasPrice").await?;
    assert_eq!(genesis_tip, expected_tip);
    assert_eq!(genesis_gas_price, expected_gas_price);

    for _ in 0..3 {
        let payload = node.advance_block().await?;
        assert!(payload.block().body().transactions.is_empty());
    }

    let empty_tip: U256 = client.request_noparams("eth_maxPriorityFeePerGas").await?;
    let empty_gas_price: U256 = client.request_noparams("eth_gasPrice").await?;
    assert_eq!(empty_tip, expected_tip);
    assert_eq!(empty_gas_price, expected_gas_price);

    // 2. When a block reaches capacity (`gas_used + max_tx_gas_used > gas_limit`),
    //    `eth_maxPriorityFeePerGas` scales up to 110% of the block's median tip.
    let (mut cap_nodes, cap_wallet) = TestNodeBuilder::new()
        .with_gas_limit(30_000)
        .build()
        .await?;
    let mut cap_node = cap_nodes.pop().unwrap();
    let cap_client = cap_node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let high_tip = 10_000_000u128;
    let tx = TxEip1559 {
        chain_id: cap_wallet.chain_id,
        nonce: 0,
        gas_limit: 21_000,
        max_fee_per_gas: 20_000_000,
        max_priority_fee_per_gas: high_tip,
        to: TxKind::Call(Address::with_last_byte(0x42)),
        value: U256::ZERO,
        access_list: Default::default(),
        input: Bytes::new(),
    };
    let sig = cap_wallet
        .inner
        .sign_hash_sync(&tx.signature_hash())
        .map_err(|e| eyre::eyre!("{e}"))?;
    let raw: Bytes = MorphTxEnvelope::Eip1559(tx.into_signed(sig))
        .encoded_2718()
        .into();

    cap_node.rpc.inject_tx(raw).await?;
    let payload = cap_node.advance_block().await?;
    assert_eq!(payload.block().body().transactions.len(), 1);
    assert_eq!(payload.block().header().gas_used(), 21_000);
    assert!(
        payload.block().header().gas_used() + 21_000 > payload.block().header().gas_limit(),
        "test block must be at capacity"
    );

    let congested_tip: U256 = cap_client
        .request_noparams("eth_maxPriorityFeePerGas")
        .await?;
    let congested_gas_price: U256 = cap_client.request_noparams("eth_gasPrice").await?;
    let expected_congested_tip = U256::from(high_tip + high_tip / 10);
    assert_eq!(congested_tip, expected_congested_tip);
    assert_eq!(
        congested_gas_price,
        expected_congested_tip + U256::from(MORPH_BASE_FEE)
    );

    cap_node.advance_block().await?;
    let recovered_tip: U256 = cap_client
        .request_noparams("eth_maxPriorityFeePerGas")
        .await?;
    assert_eq!(recovered_tip, expected_tip);

    Ok(())
}

/// `eth_estimateGas` / `eth_call` with `maxPriorityFeePerGas: 0x0` and omitted
/// `maxFeePerGas` must treat the call as zero-priced (matching `morph-geth`),
/// rather than pricing it at `base_fee` and failing zero-balance senders with
/// `insufficient funds for l1 fee`.
#[tokio::test(flavor = "multi_thread")]
async fn estimate_gas_allows_zero_priority_fee_without_max_fee_for_zero_balance_sender()
-> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();
    advance_chain(1, &mut node, wallet_to_arc(wallet)).await?;

    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let zero_balance_sender = Address::random();
    let recipient = Address::random();

    // 1. Omitted maxFeePerGas + maxPriorityFeePerGas = 0 -> succeeds for 0-balance sender.
    let zero_tip_req = serde_json::json!({
        "from": zero_balance_sender,
        "to": recipient,
        "maxPriorityFeePerGas": "0x0",
    });
    let gas: U256 = client
        .request("eth_estimateGas", (zero_tip_req.clone(),))
        .await?;
    assert_eq!(gas, U256::from(21_000u64));

    let call_res: Bytes = client.request("eth_call", (zero_tip_req, "latest")).await?;
    assert!(call_res.is_empty());

    // 2. Explicit non-zero maxFeePerGas + maxPriorityFeePerGas = 0 -> still checks balance/L1 fee.
    let explicit_max_fee_req = serde_json::json!({
        "from": zero_balance_sender,
        "to": recipient,
        "maxFeePerGas": "0x3b9aca00",
        "maxPriorityFeePerGas": "0x0",
    });
    let err = client
        .request::<_, Value>("eth_estimateGas", (explicit_max_fee_req,))
        .await
        .expect_err("explicit non-zero maxFeePerGas must still enforce L1 fee / balance check")
        .to_string();
    assert!(
        err.contains("insufficient funds for l1 fee"),
        "expected insufficient funds for l1 fee, got: {err}"
    );

    // 3. Unregistered feeTokenID with maxPriorityFeePerGas = 0 -> still rejected.
    let bad_token_req = serde_json::json!({
        "from": zero_balance_sender,
        "to": recipient,
        "feeTokenID": "0xffff",
        "maxPriorityFeePerGas": "0x0",
    });
    let err = client
        .request::<_, Value>("eth_estimateGas", (bad_token_req,))
        .await
        .expect_err("unregistered fee token must still be rejected")
        .to_string();
    assert!(
        err.contains("Token with ID 65535 is not registered"),
        "expected unregistered fee token error, got: {err}"
    );

    Ok(())
}

/// Decodes a 32-byte hex string (with `0x` prefix) returned by EVM calls into a [`U256`].
fn decode_u256_word(hex: &str) -> U256 {
    let bytes =
        alloy_primitives::hex::decode(hex.trim_start_matches("0x")).expect("valid hex return data");
    assert_eq!(bytes.len(), 32, "expected 32-byte ABI word, got {hex}");
    U256::from_be_slice(&bytes)
}

/// Decodes two concatenated 32-byte hex words returned by the 2-address balance reader.
fn decode_two_u256_words(hex: &str) -> (U256, U256) {
    let bytes =
        alloy_primitives::hex::decode(hex.trim_start_matches("0x")).expect("valid hex return data");
    assert_eq!(bytes.len(), 64, "expected 64-byte ABI output, got {hex}");
    (
        U256::from_be_slice(&bytes[..32]),
        U256::from_be_slice(&bytes[32..]),
    )
}

/// ABI-encodes a single address as a 32-byte calldata word.
fn encode_address_word(addr: Address) -> String {
    let mut buf = [0u8; 32];
    buf[12..].copy_from_slice(addr.as_slice());
    format!("0x{}", alloy_primitives::hex::encode(buf))
}

/// ABI-encodes two addresses as 64 bytes of calldata.
fn encode_two_address_words(a: Address, b: Address) -> String {
    let mut buf = [0u8; 64];
    buf[12..32].copy_from_slice(a.as_slice());
    buf[44..64].copy_from_slice(b.as_slice());
    format!("0x{}", alloy_primitives::hex::encode(buf))
}

/// ABI-encodes ERC-20 `balanceOf(address)`.
fn encode_balance_of(addr: Address) -> String {
    let mut buf = [0u8; 36];
    buf[..4].copy_from_slice(&[0x70, 0xa0, 0x82, 0x31]);
    buf[16..].copy_from_slice(addr.as_slice());
    format!("0x{}", alloy_primitives::hex::encode(buf))
}

/// End-to-end `eth_simulateV1` coverage on a single post-Curie node with non-zero L1 oracle fees:
/// 1. `validation: false` runs calls in an empty envelope with no L1 fee: calls without fee fields
///    (ETH & call-mode token MorphTxs, including `traceTransfers: true`) leave FeeVault/caller
///    balances unchanged and move only `value`; an explicit gas price pays the L2 fee only; and,
///    as upstream, `value` or a gas price the caller cannot cover fails with insufficient funds.
/// 2. `validation: true` charges full placeholder-signature Curie `commit + blob` L1 + L2 fees
///    (for both ETH and token-fee MorphTxs) while keeping zero `r`/`s`/`v`/`yParity` on returned txs.
/// 3. `validation: true` with legacy `gasPrice` + `feeTokenID` on a zero-ETH caller executes as
///    a `0x7f` token-fee MorphTx rather than degrading to Legacy ETH.
#[tokio::test(flavor = "multi_thread")]
async fn eth_simulate_v1_morph_l1_fee_and_token_semantics() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    const L1_ORACLE: Address =
        alloy_primitives::address!("530000000000000000000000000000000000000f");
    const FEE_VAULT: Address =
        alloy_primitives::address!("530000000000000000000000000000000000000a");
    const TEST_TOKEN: Address =
        alloy_primitives::address!("5300000000000000000000000000000000000022");
    const L1_BASE_FEE: u64 = 10_000_000_000; // 10 gwei
    const L1_BLOB_BASE_FEE: u64 = 10_000_000_000; // 10 gwei
    // Matches `tests/assets/test-genesis.json` slots 7 & 8.
    const COMMIT_SCALAR: u128 = 0x35ba5d7b55;
    const BLOB_SCALAR: u128 = 0x18e38a4c;
    const L1_FEE_PRECISION: u128 = 1_000_000_000;
    const TRANSFER_TOPIC: &str =
        "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef";
    // Return `BALANCE(calldataload(0))` (32 bytes) / `(BALANCE(0), BALANCE(32))` (64 bytes).
    const BALANCE_READER_CODE: &str = "0x6000353160005260206000f3";
    const DUAL_BALANCE_READER_CODE: &str = "0x600035316000526020353160205260406000f3";

    let (mut nodes, wallet) = TestNodeBuilder::new()
        .with_account_storage(L1_ORACLE, U256::from(1u64), U256::from(L1_BASE_FEE))
        .with_account_storage(L1_ORACLE, U256::from(6u64), U256::from(L1_BLOB_BASE_FEE))
        .build()
        .await?;
    let mut node = nodes.pop().unwrap();
    let chain_id = wallet.chain_id;
    let funded = wallet.inner.address();
    advance_chain(1, &mut node, wallet_to_arc(wallet)).await?;

    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let latest_state = node.inner.provider.latest()?;
    let funded_account = latest_state
        .basic_account(&funded)?
        .expect("funded wallet exists");
    let initial_funded_balance = funded_account.balance;
    let initial_funded_nonce = funded_account.nonce;
    let initial_vault_balance = latest_state
        .basic_account(&FEE_VAULT)?
        .map(|a| a.balance)
        .unwrap_or_default();

    let initial_token_hex: String = client
        .request(
            "eth_call",
            (
                serde_json::json!({ "to": TEST_TOKEN, "input": encode_balance_of(funded) }),
                "latest",
            ),
        )
        .await?;
    let initial_token_balance = decode_u256_word(&initial_token_hex);
    assert!(initial_token_balance > U256::ZERO);

    let has_transfer_log = |call: &Value| {
        call["logs"]
            .as_array()
            .expect("logs array")
            .iter()
            .any(|log| {
                log["topics"]
                    .as_array()
                    .and_then(|t| t.first())
                    .and_then(Value::as_str)
                    == Some(TRANSFER_TOPIC)
            })
    };

    // -------------------------------------------------------------------------
    // 1. `validation: false` charges no L1 fee for ETH & call-mode token MorphTxs
    // -------------------------------------------------------------------------
    {
        let reader_addr = Address::random();
        let unfunded_caller = Address::random();
        let recipient = Address::random();
        let value_recipient = Address::random();
        let transfer_value = U256::from(1_000_000_000_000_000_000u128);
        let calldata = format!("0x{}", alloy_primitives::hex::encode(vec![0xaa; 128]));

        let payload = serde_json::json!({
            "blockStateCalls": [{
                "stateOverrides": {
                    reader_addr.to_string(): { "code": BALANCE_READER_CODE },
                },
                "calls": [
                    // 0: omitted `from`
                    { "to": recipient, "input": calldata },
                    // 1: zero-balance caller; the empty envelope carries no L1 fee
                    { "from": unfunded_caller, "to": recipient, "input": calldata },
                    // 2: funded caller, value = 0
                    { "from": funded, "to": recipient, "input": calldata },
                    // 3-4: check funded caller & FeeVault ETH balances unchanged
                    { "to": reader_addr, "input": encode_address_word(funded) },
                    { "to": reader_addr, "input": encode_address_word(FEE_VAULT) },
                    // 5: funded caller, value = 1 ETH transfer
                    { "from": funded, "to": value_recipient, "value": format!("{transfer_value:#x}") },
                    // 6-8: check funded, recipient, and FeeVault balances
                    { "to": reader_addr, "input": encode_address_word(funded) },
                    { "to": reader_addr, "input": encode_address_word(value_recipient) },
                    { "to": reader_addr, "input": encode_address_word(FEE_VAULT) },
                    // 9-10: unfunded & funded call-mode token-fee MorphTxs
                    { "from": unfunded_caller, "to": recipient, "feeTokenID": format!("{TEST_TOKEN_ID:#x}"), "feeLimit": "0x0", "input": calldata },
                    { "from": funded, "to": recipient, "feeTokenID": format!("{TEST_TOKEN_ID:#x}"), "feeLimit": "0xde0b6b3a7640000", "input": calldata },
                    // 11-12: check funded & FeeVault token balances unchanged
                    { "to": TEST_TOKEN, "input": encode_balance_of(funded) },
                    { "to": TEST_TOKEN, "input": encode_balance_of(FEE_VAULT) },
                ],
            }],
            "validation": false,
            "returnFullTransactions": true,
        });

        let blocks: Value = client
            .request("eth_simulateV1", (payload, "latest"))
            .await?;
        let block = &blocks[0];
        let calls = block["calls"].as_array().expect("calls array");
        assert_eq!(calls.len(), 13);
        for (idx, call) in calls.iter().enumerate() {
            assert_eq!(call["status"].as_str(), Some("0x1"), "call {idx}: {call}");
        }

        assert_eq!(
            decode_u256_word(calls[3]["returnData"].as_str().unwrap()),
            initial_funded_balance
        );
        assert_eq!(
            decode_u256_word(calls[4]["returnData"].as_str().unwrap()),
            initial_vault_balance
        );
        assert_eq!(
            decode_u256_word(calls[6]["returnData"].as_str().unwrap()),
            initial_funded_balance - transfer_value
        );
        assert_eq!(
            decode_u256_word(calls[7]["returnData"].as_str().unwrap()),
            transfer_value
        );
        assert_eq!(
            decode_u256_word(calls[8]["returnData"].as_str().unwrap()),
            initial_vault_balance
        );
        assert!(calls[9]["logs"].as_array().unwrap().is_empty());
        assert!(calls[10]["logs"].as_array().unwrap().is_empty());
        assert_eq!(
            decode_u256_word(calls[11]["returnData"].as_str().unwrap()),
            initial_token_balance
        );
        assert_eq!(
            decode_u256_word(calls[12]["returnData"].as_str().unwrap()),
            U256::ZERO
        );

        let txs = block["transactions"]
            .as_array()
            .expect("transactions array");
        assert_eq!(
            txs[2]["nonce"].as_str(),
            Some(format!("{initial_funded_nonce:#x}").as_str())
        );
        assert_eq!(
            txs[5]["nonce"].as_str(),
            Some(format!("{:#x}", initial_funded_nonce + 1).as_str())
        );
        assert_eq!(
            txs[10]["nonce"].as_str(),
            Some(format!("{:#x}", initial_funded_nonce + 2).as_str())
        );

        // `traceTransfers: true` with `validation: false` records only the value transfer log.
        let trace_blocks: Value = client
            .request(
                "eth_simulateV1",
                (
                    serde_json::json!({
                        "blockStateCalls": [{
                            "calls": [{
                                "from": funded,
                                "to": value_recipient,
                                "value": format!("{transfer_value:#x}"),
                            }],
                        }],
                        "traceTransfers": true,
                        "validation": false,
                    }),
                    "latest",
                ),
            )
            .await?;
        let trace_call = &trace_blocks[0]["calls"][0];
        assert_eq!(trace_call["status"].as_str(), Some("0x1"));
        assert_eq!(trace_call["logs"].as_array().unwrap().len(), 1);

        // An explicit gas price still pays the L2 fee (upstream keeps fee charging on with
        // `validation: false`), but the empty envelope adds no L1 fee: the caller loses and the
        // FeeVault gains exactly `gasUsed * gasPrice`.
        let gas_price = 1_000_000_000u128;
        let charged: Value = client
            .request(
                "eth_simulateV1",
                (
                    serde_json::json!({
                        "blockStateCalls": [{
                            "stateOverrides": {
                                reader_addr.to_string(): { "code": BALANCE_READER_CODE },
                            },
                            "calls": [
                                { "from": funded, "to": recipient, "gasPrice": format!("{gas_price:#x}"), "input": calldata },
                                { "to": reader_addr, "input": encode_address_word(funded) },
                                { "to": reader_addr, "input": encode_address_word(FEE_VAULT) },
                            ],
                        }],
                        "validation": false,
                    }),
                    "latest",
                ),
            )
            .await?;
        let calls = charged[0]["calls"].as_array().expect("calls array");
        for (idx, call) in calls.iter().enumerate() {
            assert_eq!(call["status"].as_str(), Some("0x1"), "call {idx}: {call}");
        }
        let gas_used = u64::from_str_radix(
            calls[0]["gasUsed"]
                .as_str()
                .unwrap()
                .trim_start_matches("0x"),
            16,
        )?;
        let l2_fee = U256::from(gas_used) * U256::from(gas_price);
        assert_eq!(
            decode_u256_word(calls[1]["returnData"].as_str().unwrap()),
            initial_funded_balance - l2_fee
        );
        assert_eq!(
            decode_u256_word(calls[2]["returnData"].as_str().unwrap()),
            initial_vault_balance + l2_fee
        );

        // As upstream, a `value` or gas price the caller cannot cover fails the request.
        for underfunded in [
            serde_json::json!({ "from": unfunded_caller, "to": recipient, "value": "0x3e8" }),
            serde_json::json!({ "from": unfunded_caller, "to": recipient, "gasPrice": format!("{gas_price:#x}"), "input": calldata }),
        ] {
            let err = client
                .request::<_, Value>(
                    "eth_simulateV1",
                    (
                        serde_json::json!({
                            "blockStateCalls": [{ "calls": [underfunded] }],
                            "validation": false,
                        }),
                        "latest",
                    ),
                )
                .await
                .expect_err("an unaffordable value or gas price must fail");
            let err_str = err.to_string();
            assert!(
                err_str.contains("insufficient funds") || err_str.contains("-38014"),
                "unexpected error: {err_str}"
            );
        }

        // `validation: false` disables the base-fee check, so a non-zero `baseFeePerGas` block
        // override must not reject a zero-fee MorphTx either.
        let override_blocks: Value = client
            .request(
                "eth_simulateV1",
                (
                    serde_json::json!({
                        "blockStateCalls": [{
                            "blockOverrides": { "baseFeePerGas": "0x3b9aca00" },
                            "calls": [{
                                "from": unfunded_caller,
                                "to": recipient,
                                "feeTokenID": format!("{TEST_TOKEN_ID:#x}"),
                                "feeLimit": "0x0",
                                "input": calldata,
                            }],
                        }],
                        "validation": false,
                    }),
                    "latest",
                ),
            )
            .await?;
        assert_eq!(
            override_blocks[0]["calls"][0]["status"].as_str(),
            Some("0x1"),
            "baseFeePerGas override must not reject zero-fee MorphTx under validation:false: {override_blocks}"
        );
    }

    // -------------------------------------------------------------------------
    // 2. `validation: true` charges full placeholder-sig Curie L1 + L2 fees
    // -------------------------------------------------------------------------
    {
        let sender = Address::random();
        let recipient = Address::random();
        let reader_addr = Address::random();
        let calldata = Bytes::from(vec![0xab; 1024]);
        let gas_limit = 50_000u64;
        let max_fee_per_gas = 2_000_000_000u128;
        let max_priority_fee_per_gas = 1_000_000_000u128;

        let zero_sig = alloy_primitives::Signature::new(U256::ZERO, U256::ZERO, false);
        let placeholder_sig = alloy_primitives::Signature::new(U256::MAX, U256::MAX, true);
        let tx_inner = alloy_consensus::TxEip1559 {
            chain_id,
            nonce: 0,
            gas_limit,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            to: TxKind::Call(recipient),
            value: U256::ZERO,
            access_list: Default::default(),
            input: calldata.clone(),
        };
        let zero_sig_len = MorphTxEnvelope::Eip1559(tx_inner.clone().into_signed(zero_sig))
            .encoded_2718()
            .len() as u128;
        let encoded_len = MorphTxEnvelope::Eip1559(tx_inner.into_signed(placeholder_sig))
            .encoded_2718()
            .len() as u128;
        assert_eq!(encoded_len, zero_sig_len + 64);

        let commit_only_l1_fee =
            U256::from((COMMIT_SCALAR * u128::from(L1_BASE_FEE)) / L1_FEE_PRECISION);
        let zero_sig_l1_fee = U256::from(
            (COMMIT_SCALAR * u128::from(L1_BASE_FEE)
                + BLOB_SCALAR * zero_sig_len * u128::from(L1_BLOB_BASE_FEE))
                / L1_FEE_PRECISION,
        );
        let full_l1_fee = U256::from(
            (COMMIT_SCALAR * u128::from(L1_BASE_FEE)
                + BLOB_SCALAR * encoded_len * u128::from(L1_BLOB_BASE_FEE))
                / L1_FEE_PRECISION,
        );
        let l2_max_fee = U256::from(gas_limit) * U256::from(max_fee_per_gas);
        let tx_call = serde_json::json!({
            "from": sender,
            "to": recipient,
            "gas": format!("{gas_limit:#x}"),
            "maxFeePerGas": format!("{max_fee_per_gas:#x}"),
            "maxPriorityFeePerGas": format!("{max_priority_fee_per_gas:#x}"),
            "input": calldata.to_string(),
        });

        // Balance omitting the 64B placeholder signature L1 fee must fail.
        let err = client
            .request::<_, Value>(
                "eth_simulateV1",
                (
                    serde_json::json!({
                        "blockStateCalls": [{
                            "stateOverrides": {
                                sender.to_string(): { "balance": format!("{:#x}", l2_max_fee + zero_sig_l1_fee) },
                            },
                            "calls": [tx_call],
                        }],
                        "validation": true,
                    }),
                    "latest",
                ),
            )
            .await
            .expect_err("balance omitting 64B placeholder signature L1 fee must fail");
        let err_str = err.to_string();
        assert!(err_str.contains("insufficient funds") || err_str.contains("-38014"));

        // Exact `l2_max_fee + full_l1_fee` succeeds, debits exact fees, and keeps zero r/s/v.
        let exact_budget = l2_max_fee + full_l1_fee;
        let blocks: Value = client
            .request(
                "eth_simulateV1",
                (
                    serde_json::json!({
                        "blockStateCalls": [{
                            "stateOverrides": {
                                sender.to_string(): { "balance": format!("{exact_budget:#x}") },
                                reader_addr.to_string(): { "code": DUAL_BALANCE_READER_CODE },
                            },
                            "calls": [
                                tx_call,
                                {
                                    "from": funded,
                                    "to": reader_addr,
                                    "gas": "0x186a0",
                                    "maxFeePerGas": format!("{max_fee_per_gas:#x}"),
                                    "maxPriorityFeePerGas": format!("{max_priority_fee_per_gas:#x}"),
                                    "input": encode_two_address_words(sender, FEE_VAULT),
                                },
                            ],
                        }],
                        "validation": true,
                        "returnFullTransactions": true,
                    }),
                    "latest",
                ),
            )
            .await?;
        let block = &blocks[0];
        let calls = block["calls"].as_array().unwrap();
        assert_eq!(calls[0]["status"].as_str(), Some("0x1"));
        assert_eq!(calls[1]["status"].as_str(), Some("0x1"));

        let txs = block["transactions"].as_array().unwrap();
        assert_eq!(txs[0]["r"].as_str(), Some("0x0"));
        assert_eq!(txs[0]["s"].as_str(), Some("0x0"));
        assert_eq!(txs[0]["v"].as_str(), Some("0x0"));
        assert_eq!(txs[0]["yParity"].as_str(), Some("0x0"));

        let block_base_fee = u128::from_str_radix(
            block["baseFeePerGas"]
                .as_str()
                .unwrap()
                .trim_start_matches("0x"),
            16,
        )?;
        let gas_used = u64::from_str_radix(
            calls[0]["gasUsed"]
                .as_str()
                .unwrap()
                .trim_start_matches("0x"),
            16,
        )?;
        let effective_gas_price = max_fee_per_gas.min(block_base_fee + max_priority_fee_per_gas);
        let expected_total_fee =
            U256::from(gas_used) * U256::from(effective_gas_price) + full_l1_fee;

        let (sender_after, vault_after) =
            decode_two_u256_words(calls[1]["returnData"].as_str().unwrap());
        assert_eq!(sender_after, exact_budget - expected_total_fee);
        assert_eq!(vault_after, initial_vault_balance + expected_total_fee);

        // Token-fee MorphTx under `validation: true`: tight `feeLimit` fails, generous succeeds.
        let token_tight_limit = U256::from(gas_limit) * U256::from(effective_gas_price)
            + commit_only_l1_fee
            + (full_l1_fee - commit_only_l1_fee) / U256::from(2u64);
        client
            .request::<_, Value>(
                "eth_simulateV1",
                (
                    serde_json::json!({
                        "blockStateCalls": [{
                            "calls": [{
                                "from": funded,
                                "to": recipient,
                                "gas": format!("{gas_limit:#x}"),
                                "maxFeePerGas": format!("{max_fee_per_gas:#x}"),
                                "maxPriorityFeePerGas": format!("{max_priority_fee_per_gas:#x}"),
                                "feeTokenID": format!("{TEST_TOKEN_ID:#x}"),
                                "feeLimit": format!("{token_tight_limit:#x}"),
                                "input": calldata.to_string(),
                            }],
                        }],
                        "validation": true,
                    }),
                    "latest",
                ),
            )
            .await
            .expect_err("token-fee MorphTx must fail when feeLimit omits Curie blob L1 fee");

        let mut token_fee_request = serde_json::json!({
            "blockStateCalls": [{
                "calls": [{
                    "from": funded,
                    "to": recipient,
                    "gas": format!("{gas_limit:#x}"),
                    "maxFeePerGas": format!("{max_fee_per_gas:#x}"),
                    "maxPriorityFeePerGas": format!("{max_priority_fee_per_gas:#x}"),
                    "feeTokenID": format!("{TEST_TOKEN_ID:#x}"),
                    "feeLimit": format!("{:#x}", l2_max_fee + full_l1_fee * U256::from(2u64)),
                    "input": calldata.to_string(),
                }],
            }],
            "validation": true,
        });
        let morph_blocks: Value = client
            .request("eth_simulateV1", (token_fee_request.clone(), "latest"))
            .await?;
        let morph_call = &morph_blocks[0]["calls"][0];
        assert_eq!(morph_call["status"].as_str(), Some("0x1"));
        assert!(has_transfer_log(morph_call));

        // With `traceTransfers`, upstream replaces the call's logs with the ones its transfer
        // tracer collected. That tracer must still see the fee token's `Transfer` logs: the call
        // moves no ETH, so the traced logs are exactly the untraced ones.
        token_fee_request["traceTransfers"] = Value::Bool(true);
        let traced_blocks: Value = client
            .request("eth_simulateV1", (token_fee_request, "latest"))
            .await?;
        let traced_call = &traced_blocks[0]["calls"][0];
        assert_eq!(traced_call["status"].as_str(), Some("0x1"));
        assert_eq!(
            traced_call["logs"], morph_call["logs"],
            "traceTransfers must keep the fee token's Transfer logs"
        );
    }

    // -------------------------------------------------------------------------
    // 3. `validation: true` with legacy `gasPrice` + `feeTokenID` executes MorphTx
    // -------------------------------------------------------------------------
    {
        let recipient = Address::random();
        let calldata = Bytes::from(vec![0xcd; 128]);
        let blocks: Value = client
            .request(
                "eth_simulateV1",
                (
                    serde_json::json!({
                        "blockStateCalls": [{
                            "stateOverrides": { funded.to_string(): { "balance": "0x0" } },
                            "calls": [
                                {
                                    "from": funded,
                                    "to": recipient,
                                    "gas": "0xc350",
                                    "gasPrice": "0x77359400",
                                    "feeTokenID": format!("{TEST_TOKEN_ID:#x}"),
                                    "input": calldata.to_string(),
                                },
                                {
                                    "from": funded,
                                    "to": TEST_TOKEN,
                                    "gas": "0x186a0",
                                    "gasPrice": "0x77359400",
                                    "feeTokenID": format!("{TEST_TOKEN_ID:#x}"),
                                    "input": encode_balance_of(funded),
                                },
                            ],
                        }],
                        "validation": true,
                        "returnFullTransactions": true,
                    }),
                    "latest",
                ),
            )
            .await?;
        let block = &blocks[0];
        let calls = block["calls"].as_array().unwrap();
        assert_eq!(calls[0]["status"].as_str(), Some("0x1"));
        assert_eq!(calls[1]["status"].as_str(), Some("0x1"));

        let txs = block["transactions"].as_array().unwrap();
        assert_eq!(txs[0]["type"].as_str(), Some("0x7f"));
        assert_eq!(txs[0]["feeTokenID"].as_str(), Some("0x1"));
        assert_eq!(txs[0]["r"].as_str(), Some("0x0"));
        assert_eq!(txs[0]["s"].as_str(), Some("0x0"));
        assert_eq!(txs[0]["v"].as_str(), Some("0x0"));
        assert_eq!(txs[0]["yParity"].as_str(), Some("0x0"));
        assert!(has_transfer_log(&calls[0]));
        assert!(decode_u256_word(calls[1]["returnData"].as_str().unwrap()) < initial_token_balance);
    }

    // -------------------------------------------------------------------------
    // 4. `eth_fillTransaction` keeps geth's `toTransaction` rule: legacy `gasPrice` builds a
    //    legacy transaction even with `feeTokenID`, so the simulate-only normalization above
    //    must not reach it.
    // -------------------------------------------------------------------------
    {
        let filled: Value = client
            .request(
                "eth_fillTransaction",
                (serde_json::json!({
                    "from": funded,
                    "to": Address::random(),
                    "gas": "0x5208",
                    "gasPrice": "0x77359400",
                    "feeTokenID": format!("{TEST_TOKEN_ID:#x}"),
                }),),
            )
            .await?;
        let tx = &filled["tx"];
        assert!(
            matches!(tx["type"].as_str(), Some("0x0") | None),
            "legacy gasPrice must fill a legacy transaction: {filled}"
        );
        assert!(tx.get("feeTokenID").is_none_or(Value::is_null), "{filled}");
    }

    Ok(())
}

/// `eth_call` and `eth_callMany` must respect `--rpc.gascap` even when
/// `blockOverrides.gasLimit = u64::MAX` is combined with an omitted `gas` field
/// and a non-zero `gasPrice` (both Morph token-fee and standard ETH callers).
#[tokio::test(flavor = "multi_thread")]
async fn eth_call_and_call_many_respect_rpc_gas_cap_under_block_gas_limit_override()
-> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    // Default `--rpc.gascap` in reth.
    const DEFAULT_RPC_GAS_CAP: u64 = 50_000_000;
    // `GAS; PUSH1 0; MSTORE; PUSH1 0x20; PUSH1 0; RETURN` — returns remaining EVM gas.
    const GAS_PROBE_CODE: &str = "0x5a60005260206000f3";
    // `JUMPDEST; PUSH1 0; JUMP` — burns all available gas until OutOfGas.
    const INFINITE_LOOP_CODE: &str = "0x5b600056";

    let decode_gas_seen = |output: &Bytes| -> u64 {
        assert_eq!(output.len(), 32, "GAS probe must return 32-byte uint256");
        let val = U256::from_be_slice(output);
        u64::try_from(val).expect("gas_seen must fit in u64")
    };

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();

    advance_chain(1, &mut node, wallet_to_arc(wallet)).await?;

    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let probe_contract = Address::random();
    let loop_contract = Address::random();
    let zero_eth_sender = Address::random();
    let rich_eth_sender = Address::random();
    let fee_token_id = format!("{TEST_TOKEN_ID:#x}");
    let block_override_max_gas = serde_json::json!({
        "gasLimit": "0xffffffffffffffff",
    });

    // (a) Token-fee `eth_call` with omitted `gas`, non-zero `gasPrice`, and
    //     `blockOverrides.gasLimit = u64::MAX`.
    let token_call = serde_json::json!({
        "from": zero_eth_sender,
        "to": probe_contract,
        "gasPrice": "0x1",
        "feeTokenID": fee_token_id,
    });
    let token_state_overrides = serde_json::json!({
        probe_contract.to_string(): {
            "code": GAS_PROBE_CODE,
        },
    });
    let token_out: Bytes = client
        .request(
            "eth_call",
            (
                token_call.clone(),
                "latest",
                token_state_overrides,
                block_override_max_gas.clone(),
            ),
        )
        .await?;
    let token_gas_seen = decode_gas_seen(&token_out);
    assert!(
        token_gas_seen > 0 && token_gas_seen <= DEFAULT_RPC_GAS_CAP,
        "token-fee eth_call gas_seen ({token_gas_seen}) must be within (0, {DEFAULT_RPC_GAS_CAP}]"
    );
    assert!(
        token_gas_seen > 49_000_000,
        "expected gas cap ~{DEFAULT_RPC_GAS_CAP} under max block gas override, got {token_gas_seen}"
    );

    // (b) ETH-mode `eth_call` with huge state-overridden balance, omitted `gas`,
    //     non-zero `gasPrice`, and `blockOverrides.gasLimit = u64::MAX`.
    let eth_call = serde_json::json!({
        "from": rich_eth_sender,
        "to": probe_contract,
        "gasPrice": "0x1",
    });
    let combined_state_overrides = serde_json::json!({
        probe_contract.to_string(): {
            "code": GAS_PROBE_CODE,
        },
        rich_eth_sender.to_string(): {
            "balance": "0xffffffffffffffffffffffff",
        },
    });
    let eth_out: Bytes = client
        .request(
            "eth_call",
            (
                eth_call.clone(),
                "latest",
                combined_state_overrides.clone(),
                block_override_max_gas.clone(),
            ),
        )
        .await?;
    let eth_gas_seen = decode_gas_seen(&eth_out);
    assert!(
        eth_gas_seen > 0 && eth_gas_seen <= DEFAULT_RPC_GAS_CAP,
        "ETH eth_call gas_seen ({eth_gas_seen}) must be within (0, {DEFAULT_RPC_GAS_CAP}]"
    );
    assert!(
        eth_gas_seen > 49_000_000,
        "expected gas cap ~{DEFAULT_RPC_GAS_CAP} under max block gas override, got {eth_gas_seen}"
    );

    // (c) `eth_callMany` with `blockOverride.gasLimit = u64::MAX` covering both
    //     token-fee and ETH calls in a single bundle.
    let bundles = serde_json::json!([{
        "transactions": [token_call, eth_call],
        "blockOverride": block_override_max_gas,
    }]);
    let state_context = serde_json::json!({
        "blockNumber": "latest",
    });
    let call_many_res: Value = client
        .request(
            "eth_callMany",
            (bundles, state_context, combined_state_overrides),
        )
        .await?;
    let bundle_results = call_many_res
        .as_array()
        .and_then(|bundles| bundles.first())
        .and_then(Value::as_array)
        .expect("eth_callMany must return one bundle with two results");
    assert_eq!(bundle_results.len(), 2);
    for (idx, item) in bundle_results.iter().enumerate() {
        assert!(
            item.get("error").is_none() || item["error"].is_null(),
            "eth_callMany tx {idx} unexpectedly failed: {item}"
        );
        let value_hex = item["value"]
            .as_str()
            .unwrap_or_else(|| panic!("eth_callMany tx {idx} missing value: {item}"));
        let output: Bytes = value_hex.parse()?;
        let gas_seen = decode_gas_seen(&output);
        assert!(
            gas_seen > 0 && gas_seen <= DEFAULT_RPC_GAS_CAP,
            "eth_callMany tx {idx} gas_seen ({gas_seen}) must be within (0, {DEFAULT_RPC_GAS_CAP}]"
        );
        assert!(
            gas_seen > 49_000_000,
            "eth_callMany tx {idx} expected gas cap ~{DEFAULT_RPC_GAS_CAP}, got {gas_seen}"
        );
    }

    // (d) Infinite-loop bytecode with token-fee `eth_call` + omitted `gas` +
    //     non-zero `gasPrice` + `blockOverrides.gasLimit = u64::MAX` must hit
    //     OutOfGas promptly instead of running uncapped.
    let loop_call = serde_json::json!({
        "from": zero_eth_sender,
        "to": loop_contract,
        "gasPrice": "0x1",
        "feeTokenID": format!("{TEST_TOKEN_ID:#x}"),
    });
    let loop_state_overrides = serde_json::json!({
        loop_contract.to_string(): {
            "code": INFINITE_LOOP_CODE,
        },
    });
    let loop_res: Result<Bytes, _> = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        client.request(
            "eth_call",
            (
                loop_call,
                "latest",
                loop_state_overrides,
                block_override_max_gas,
            ),
        ),
    )
    .await
    .expect("infinite-loop eth_call must terminate promptly under --rpc.gascap");
    let err_str = loop_res
        .expect_err("infinite-loop eth_call must halt with OutOfGas")
        .to_string()
        .to_lowercase();
    assert!(
        err_str.contains("out of gas"),
        "expected OutOfGas error, got: {err_str}"
    );

    Ok(())
}

/// Builds runtime bytecode that reverts when `GAS < min_gas` and `STOP`s otherwise:
/// `PUSH8 <min_gas>; GAS; LT; PUSH1 0x0f; JUMPI; STOP; JUMPDEST; PUSH1 0; PUSH1 0; REVERT`.
fn gas_threshold_contract_code(min_gas: u64) -> String {
    let mut code = Vec::with_capacity(21);
    code.push(0x67); // PUSH8
    code.extend_from_slice(&min_gas.to_be_bytes());
    code.extend_from_slice(&[
        0x5a, // GAS
        0x10, // LT (gas_remaining < min_gas)
        0x60, 0x0f, // PUSH1 0x0f
        0x57, // JUMPI
        0x00, // STOP
        0x5b, // JUMPDEST (0x0f)
        0x60, 0x00, // PUSH1 0
        0x60, 0x00, // PUSH1 0
        0xfd, // REVERT
    ]);
    format!("0x{}", alloy_primitives::hex::encode(code))
}

/// Builds `stateOverrides` registering an active 1:1 slot-mode fee token (`token_id`)
/// at `token_addr` in `L2TokenRegistry` and funding `holder` with a large balance at slot `0`.
fn slot_mode_token_state_overrides(
    token_id: u16,
    token_addr: Address,
    holder: Address,
) -> (String, Value, String, Value) {
    const L2_TOKEN_REGISTRY: Address =
        alloy_primitives::address!("5300000000000000000000000000000000000021");

    let mapping_slot = |base_slot: u64, key: &[u8; 32]| -> U256 {
        let mut preimage = [0u8; 64];
        preimage[..32].copy_from_slice(key);
        preimage[32..].copy_from_slice(&U256::from(base_slot).to_be_bytes::<32>());
        U256::from_be_bytes(alloy_primitives::keccak256(preimage).0)
    };

    let mut token_key = [0u8; 32];
    token_key[30..32].copy_from_slice(&token_id.to_be_bytes());
    let base = mapping_slot(151, &token_key);
    let price_slot = mapping_slot(153, &token_key);

    let mut addr_word = [0u8; 32];
    addr_word[12..32].copy_from_slice(token_addr.as_slice());

    let mut status_word = [0u8; 32];
    status_word[30] = 18; // decimals
    status_word[31] = 1; // isActive = true

    let mut holder_key = [0u8; 32];
    holder_key[12..32].copy_from_slice(holder.as_slice());
    let holder_balance_slot = mapping_slot(0, &holder_key);
    let b256_hex = |v: U256| B256::from(v.to_be_bytes::<32>()).to_string();

    let registry_override = serde_json::json!({
        "stateDiff": {
            b256_hex(base): B256::from(addr_word).to_string(),
            // `balanceSlot + 1 = 1` -> slot-mode at storage slot 0.
            b256_hex(base + U256::from(1u64)): b256_hex(U256::from(1u64)),
            b256_hex(base + U256::from(2u64)): B256::from(status_word).to_string(),
            b256_hex(base + U256::from(3u64)): b256_hex(U256::from(1u64)),
            b256_hex(price_slot): b256_hex(U256::from(1u64)),
        }
    });
    let token_override = serde_json::json!({
        "stateDiff": {
            b256_hex(holder_balance_slot): b256_hex(U256::from(u128::MAX)),
        }
    });

    (
        L2_TOKEN_REGISTRY.to_string(),
        registry_override,
        token_addr.to_string(),
        token_override,
    )
}

/// Builds the 4 core `eth_estimateGas` caller modes against `target`:
/// zero-priced, ETH-paid, slot-mode fee token, and call-mode fee token.
fn estimate_gas_caller_modes(
    target: Address,
    zero_eth_slot_sender: Address,
    rich_eth_sender: Address,
    call_token_holder: Address,
    slot_token_id: u16,
) -> Vec<(&'static str, Value)> {
    vec![
        (
            "zero-price",
            serde_json::json!({ "from": zero_eth_slot_sender, "to": target }),
        ),
        (
            "eth-paid",
            serde_json::json!({ "from": rich_eth_sender, "to": target, "gasPrice": "0x1" }),
        ),
        (
            "slot-token-paid",
            serde_json::json!({
                "from": zero_eth_slot_sender,
                "to": target,
                "gasPrice": "0x1",
                "feeTokenID": format!("{slot_token_id:#x}"),
            }),
        ),
        (
            "call-token-paid",
            serde_json::json!({
                "from": call_token_holder,
                "to": target,
                "gasPrice": "0x1",
                "feeTokenID": format!("{TEST_TOKEN_ID:#x}"),
                "feeLimit": "0xffffffffffffffffffffffff",
            }),
        ),
    ]
}

/// Launches a single Morph test node with a custom `--rpc.gascap` (`0` = unlimited).
async fn launch_node_with_rpc_gas_cap(
    gas_cap: u64,
) -> eyre::Result<(MorphTestNode, reth_e2e_test_utils::wallet::Wallet)> {
    let genesis: alloy_genesis::Genesis =
        serde_json::from_str(include_str!("../assets/test-genesis.json"))?;
    let chain_spec = std::sync::Arc::new(morph_chainspec::MorphChainSpec::from_genesis(genesis));
    let (mut nodes, wallet) =
        reth_e2e_test_utils::E2ETestSetupBuilder::<morph_node::MorphNode>::new_with_attributes_generator(
            1,
            chain_spec,
            morph_node::test_utils::morph_payload_attributes,
        )
        .with_node_config_modifier(move |mut config| {
            config.txpool.minimal_protocol_basefee = morph_chainspec::MORPH_BASE_FEE;
            config.rpc.rpc_gas_cap = gas_cap;
            config
        })
        .build()
        .await?;
    Ok((nodes.pop().unwrap(), wallet))
}

/// `eth_estimateGas` must:
/// 1. Honor `blockOverrides.gasLimit` values above the current header's `gas_limit`
///    (30M) rather than clamping back to `header.gas_limit()` (`[MR-12]`).
/// 2. Clamp estimation to `--rpc.gascap` (`call_gas_limit`, default 50M) across
///    zero-priced, explicit `gas`, ETH-paid, slot-mode token, and call-mode token paths (`[MR-10]`).
#[tokio::test(flavor = "multi_thread")]
async fn estimate_gas_respects_block_gas_limit_override_above_header_and_rpc_gas_cap()
-> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    const SLOT_TOKEN_ID: u16 = 2;

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();
    let call_token_holder = wallet.inner.address();
    advance_chain(1, &mut node, wallet_to_arc(wallet)).await?;

    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let contract_35m = Address::random();
    let contract_60m = Address::random();
    let slot_token_addr = Address::random();
    let zero_eth_slot_sender = Address::random();
    let rich_eth_sender = Address::random();

    let (reg_key, reg_val, tok_key, tok_val) =
        slot_mode_token_state_overrides(SLOT_TOKEN_ID, slot_token_addr, zero_eth_slot_sender);

    let mut overrides_map = serde_json::Map::new();
    overrides_map.insert(
        contract_35m.to_string(),
        serde_json::json!({ "code": gas_threshold_contract_code(35_000_000) }),
    );
    overrides_map.insert(
        contract_60m.to_string(),
        serde_json::json!({ "code": gas_threshold_contract_code(60_000_000) }),
    );
    overrides_map.insert(
        rich_eth_sender.to_string(),
        serde_json::json!({ "balance": "0xffffffffffffffffffffffff" }),
    );
    overrides_map.insert(reg_key, reg_val);
    overrides_map.insert(tok_key, tok_val);
    let state_overrides = Value::Object(overrides_map);

    // 1. Without `blockOverrides.gasLimit`, the 30M header ceiling rejects a 35M contract.
    client
        .request::<_, U256>(
            "eth_estimateGas",
            (
                serde_json::json!({ "from": zero_eth_slot_sender, "to": contract_35m }),
                "latest",
                state_overrides.clone(),
            ),
        )
        .await
        .expect_err("35M requirement must fail under 30M header gas limit without override");

    // 2. `[MR-12]`: `blockOverrides.gasLimit = 45M` (> 30M header, < 50M `--rpc.gascap`) succeeds
    //    across all caller modes on `"latest"` and `"pending"`, while 20M tightens the ceiling.
    let block_override_45m = serde_json::json!({
        "gasLimit": format!("{:#x}", 45_000_000u64),
    });
    for (label, req) in estimate_gas_caller_modes(
        contract_35m,
        zero_eth_slot_sender,
        rich_eth_sender,
        call_token_holder,
        SLOT_TOKEN_ID,
    ) {
        let est: U256 = client
            .request(
                "eth_estimateGas",
                (
                    req,
                    "latest",
                    state_overrides.clone(),
                    block_override_45m.clone(),
                ),
            )
            .await
            .unwrap_or_else(|e| panic!("{label}: expected 45M blockOverride to succeed, got {e}"));
        let est_u64 = u64::try_from(est)?;
        assert!(
            est_u64 > 35_000_000 && est_u64 <= 45_000_000,
            "{label}: expected estimate in (35M, 45M], got {est_u64}"
        );
    }

    let pending_est: U256 = client
        .request(
            "eth_estimateGas",
            (
                serde_json::json!({ "from": zero_eth_slot_sender, "to": contract_35m }),
                "pending",
                state_overrides.clone(),
                block_override_45m,
            ),
        )
        .await?;
    let pending_est_u64 = u64::try_from(pending_est)?;
    assert!(
        pending_est_u64 > 35_000_000 && pending_est_u64 <= 45_000_000,
        "pending block estimate expected in (35M, 45M], got {pending_est_u64}"
    );

    client
        .request::<_, U256>(
            "eth_estimateGas",
            (
                serde_json::json!({ "from": zero_eth_slot_sender, "to": contract_35m }),
                "latest",
                state_overrides.clone(),
                serde_json::json!({ "gasLimit": format!("{:#x}", 20_000_000u64) }),
            ),
        )
        .await
        .expect_err("lower 20M blockOverrides.gasLimit must still reject 35M requirement");

    // 3. `[MR-10]`: With `blockOverrides.gasLimit = u64::MAX`, `--rpc.gascap` (50M) still
    //    clamps all paths, so a 60M contract fails across every mode (including explicit `gas`
    //    and call-mode token without `feeLimit`).
    let block_override_max = serde_json::json!({ "gasLimit": "0xffffffffffffffff" });
    let mut capped_60m_requests = estimate_gas_caller_modes(
        contract_60m,
        zero_eth_slot_sender,
        rich_eth_sender,
        call_token_holder,
        SLOT_TOKEN_ID,
    );
    capped_60m_requests.push((
        "explicit-gas-80m",
        serde_json::json!({
            "from": zero_eth_slot_sender,
            "to": contract_60m,
            "gas": format!("{:#x}", 80_000_000u64),
        }),
    ));
    capped_60m_requests.push((
        "call-token-without-fee-limit",
        serde_json::json!({
            "from": call_token_holder,
            "to": contract_60m,
            "gasPrice": "0x1",
            "feeTokenID": format!("{TEST_TOKEN_ID:#x}"),
        }),
    ));
    for (label, req) in capped_60m_requests {
        let err = client
            .request::<_, U256>(
                "eth_estimateGas",
                (
                    req,
                    "latest",
                    state_overrides.clone(),
                    block_override_max.clone(),
                ),
            )
            .await
            .expect_err(&format!(
                "{label}: 60M requirement must be rejected by 50M --rpc.gascap"
            ));
        let err_str = err.to_string().to_lowercase();
        assert!(
            err_str.contains("execution reverted") || err_str.contains("gas required exceeds"),
            "{label}: unexpected error: {err_str}"
        );
    }

    Ok(())
}

/// Custom `--rpc.gascap` configurations in `eth_estimateGas`:
/// - `--rpc.gascap = 500_000` (< 30M header) clamps all caller modes and diagnostic retries.
/// - `--rpc.gascap = 10_000` (< 21,000 `MIN_TRANSACTION_GAS`) rejects basic transfers.
/// - `--rpc.gascap = 0` disables the RPC gas cap (`0` = unlimited).
#[tokio::test(flavor = "multi_thread")]
async fn estimate_gas_custom_rpc_gas_cap_clamps_below_header_and_zero_disables_cap()
-> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    const SLOT_TOKEN_ID: u16 = 2;
    const INFINITE_LOOP_CODE: &str = "0x5b600056";

    // (a) `--rpc.gascap = 500_000` (< 30M header gas limit, without any blockOverrides).
    {
        let (mut node, wallet) = launch_node_with_rpc_gas_cap(500_000).await?;
        let call_token_holder = wallet.inner.address();
        advance_chain(1, &mut node, wallet_to_arc(wallet)).await?;
        let client = node
            .rpc_client()
            .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

        let ok_contract = Address::random();
        let loop_contract = Address::random();
        let retry_loop_contract = Address::random();
        let slot_token_addr = Address::random();
        let zero_eth_slot_sender = Address::random();
        let rich_eth_sender = Address::random();

        // Reverts when `GAS < 200_000` (triggering `map_out_of_gas_err` when `gas = 100_000`),
        // and enters an infinite loop when `GAS >= 200_000` so the diagnostic retry would hang if
        // `max_gas_limit` were left at `blockOverrides.gasLimit = u64::MAX` instead of 500k.
        let mut retry_loop_bytes = Vec::with_capacity(24);
        retry_loop_bytes.push(0x67); // PUSH8
        retry_loop_bytes.extend_from_slice(&200_000u64.to_be_bytes());
        retry_loop_bytes.extend_from_slice(&[
            0x5a, 0x10, 0x60, 0x12, 0x57, // GAS < 200k -> jump to revert (0x12)
            0x5b, 0x60, 0x0e, 0x56, // 0x0e: infinite loop
            0x5b, 0x60, 0x00, 0x60, 0x00, 0xfd, // 0x12: revert
        ]);

        let (reg_key, reg_val, tok_key, tok_val) =
            slot_mode_token_state_overrides(SLOT_TOKEN_ID, slot_token_addr, zero_eth_slot_sender);

        let mut overrides_map = serde_json::Map::new();
        overrides_map.insert(
            ok_contract.to_string(),
            serde_json::json!({ "code": gas_threshold_contract_code(300_000) }),
        );
        overrides_map.insert(
            loop_contract.to_string(),
            serde_json::json!({ "code": INFINITE_LOOP_CODE }),
        );
        overrides_map.insert(
            retry_loop_contract.to_string(),
            serde_json::json!({ "code": format!("0x{}", alloy_primitives::hex::encode(retry_loop_bytes)) }),
        );
        overrides_map.insert(
            rich_eth_sender.to_string(),
            serde_json::json!({ "balance": "0xffffffffffffffffffffffff" }),
        );
        overrides_map.insert(reg_key, reg_val);
        overrides_map.insert(tok_key, tok_val);
        let state_overrides = Value::Object(overrides_map);

        let est: U256 = client
            .request(
                "eth_estimateGas",
                (
                    serde_json::json!({ "from": zero_eth_slot_sender, "to": ok_contract }),
                    "latest",
                    state_overrides.clone(),
                ),
            )
            .await?;
        let est_u64 = u64::try_from(est)?;
        assert!(
            est_u64 > 300_000 && est_u64 <= 500_000,
            "expected estimate in (300k, 500k], got {est_u64}"
        );

        let retry_res: Result<U256, _> = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            client.request(
                "eth_estimateGas",
                (
                    serde_json::json!({
                        "from": zero_eth_slot_sender,
                        "to": retry_loop_contract,
                        "gas": format!("{:#x}", 100_000u64),
                    }),
                    "latest",
                    state_overrides.clone(),
                    serde_json::json!({ "gasLimit": "0xffffffffffffffff" }),
                ),
            ),
        )
        .await
        .expect("diagnostic retry must terminate promptly under --rpc.gascap = 500k");
        let retry_err = retry_res
            .expect_err("diagnostic retry loop must fail with OutOfGas")
            .to_string()
            .to_lowercase();
        assert!(
            retry_err.contains("out of gas") || retry_err.contains("100000"),
            "expected OutOfGas error for diagnostic retry, got: {retry_err}"
        );

        for (label, req) in estimate_gas_caller_modes(
            loop_contract,
            zero_eth_slot_sender,
            rich_eth_sender,
            call_token_holder,
            SLOT_TOKEN_ID,
        ) {
            let err_str = client
                .request::<_, U256>("eth_estimateGas", (req, "latest", state_overrides.clone()))
                .await
                .expect_err(&format!("{label}: infinite loop must fail at 500k cap"))
                .to_string();
            assert!(
                err_str.contains("500000"),
                "{label}: expected OutOfGas at exact 500,000 gas cap, got: {err_str}"
            );
        }
    }

    // (b) `--rpc.gascap = 10_000` (< 21,000) must not short-circuit basic transfers to 21,000.
    {
        let (mut node, wallet) = launch_node_with_rpc_gas_cap(10_000).await?;
        let sender = wallet.inner.address();
        advance_chain(1, &mut node, wallet_to_arc(wallet)).await?;
        let client = node
            .rpc_client()
            .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

        let err_str = client
            .request::<_, U256>(
                "eth_estimateGas",
                (serde_json::json!({
                    "from": sender,
                    "to": Address::random(),
                    "value": "0x0",
                }),),
            )
            .await
            .expect_err("basic transfer must fail when --rpc.gascap < 21,000")
            .to_string();
        assert!(
            err_str.contains("gas required exceeds allowance (10000)"),
            "expected allowance error for 10,000 gas cap, got: {err_str}"
        );
    }

    // (c) `rpc_gas_cap = 0` disables the RPC gas cap across all caller modes.
    {
        let (mut node, wallet) = launch_node_with_rpc_gas_cap(0).await?;
        let call_token_holder = wallet.inner.address();
        advance_chain(1, &mut node, wallet_to_arc(wallet)).await?;
        let client = node
            .rpc_client()
            .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

        let contract_60m = Address::random();
        let slot_token_addr = Address::random();
        let zero_eth_slot_sender = Address::random();
        let rich_eth_sender = Address::random();

        let (reg_key, reg_val, tok_key, tok_val) =
            slot_mode_token_state_overrides(SLOT_TOKEN_ID, slot_token_addr, zero_eth_slot_sender);

        let mut overrides_map = serde_json::Map::new();
        overrides_map.insert(
            contract_60m.to_string(),
            serde_json::json!({ "code": gas_threshold_contract_code(60_000_000) }),
        );
        overrides_map.insert(
            rich_eth_sender.to_string(),
            serde_json::json!({ "balance": "0xffffffffffffffffffffffff" }),
        );
        overrides_map.insert(reg_key, reg_val);
        overrides_map.insert(tok_key, tok_val);
        let state_overrides = Value::Object(overrides_map);
        let block_override_100m = serde_json::json!({
            "gasLimit": format!("{:#x}", 100_000_000u64),
        });

        for (label, req) in estimate_gas_caller_modes(
            contract_60m,
            zero_eth_slot_sender,
            rich_eth_sender,
            call_token_holder,
            SLOT_TOKEN_ID,
        ) {
            let est: U256 = client
                .request(
                    "eth_estimateGas",
                    (
                        req,
                        "latest",
                        state_overrides.clone(),
                        block_override_100m.clone(),
                    ),
                )
                .await
                .unwrap_or_else(|e| panic!("{label}: --rpc.gascap=0 must be uncapped, got {e}"));
            let est_u64 = u64::try_from(est)?;
            assert!(
                est_u64 > 60_000_000 && est_u64 <= 100_000_000,
                "{label}: expected estimate in (60M, 100M], got {est_u64}"
            );
        }
    }

    Ok(())
}
