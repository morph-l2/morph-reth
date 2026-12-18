//! Transaction pool E2E tests.
//!
//! Verifies transaction pool acceptance and rejection behavior:
//! - L1 messages must NOT enter the pool
//! - Nonce-too-low transactions are rejected
//! - Insufficient balance transactions are rejected
//! - Legacy (type 0x00) transactions are accepted

use alloy_consensus::TxLegacy;
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, Bytes, TxKind, U256};
use morph_node::test_utils::{
    L1MessageBuilder, TestNodeBuilder, advance_chain, make_eip4844_tx, make_transfer_tx,
};
use morph_primitives::MorphTxEnvelope;
use reth_e2e_test_utils::wallet::Wallet;
use reth_payload_primitives::BuiltPayload;

use super::helpers::wallet_to_arc;

/// L1 message transactions must be rejected by the pool.
///
/// L1 messages are injected via payload attributes, never through the
/// transaction pool. The pool MUST reject them to prevent unauthorized
/// L1→L2 deposits.
#[tokio::test(flavor = "multi_thread")]
async fn l1_message_rejected_by_pool() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, _wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();

    let l1_msg = L1MessageBuilder::new(0)
        .with_target(Address::with_last_byte(0x01))
        .with_gas_limit(21_000)
        .build_encoded();

    let result = node.rpc.inject_tx(l1_msg).await;
    assert!(
        result.is_err(),
        "L1 messages must be rejected by the transaction pool"
    );

    Ok(())
}

/// A legacy (type 0x00) transaction is accepted by the pool and included in a block.
#[tokio::test(flavor = "multi_thread")]
async fn legacy_tx_accepted() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();

    // Build a legacy transaction (type 0x00)
    use alloy_signer::SignerSync;
    let legacy_tx = TxLegacy {
        chain_id: Some(wallet.chain_id),
        nonce: 0,
        gas_limit: 21_000,
        gas_price: 20_000_000_000u128,
        to: TxKind::Call(Address::with_last_byte(0x42)),
        value: U256::from(100),
        input: Bytes::new(),
    };

    use alloy_consensus::SignableTransaction;
    let sig = wallet
        .inner
        .sign_hash_sync(&legacy_tx.signature_hash())
        .map_err(|e| eyre::eyre!("signing failed: {e}"))?;
    let signed = legacy_tx.into_signed(sig);
    let envelope = MorphTxEnvelope::Legacy(signed);
    let encoded: Bytes = envelope.encoded_2718().into();

    node.rpc.inject_tx(encoded).await?;
    let payload = node.advance_block().await?;

    assert_eq!(
        payload.block().body().transactions.len(),
        1,
        "legacy transaction should be included"
    );

    Ok(())
}

/// A transaction with nonce too low is rejected by the pool.
///
/// After advancing 1 block (nonce 0 used), submitting another tx
/// with nonce 0 should fail.
#[tokio::test(flavor = "multi_thread")]
async fn nonce_too_low_rejected() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();
    let wallet = wallet_to_arc(wallet);

    // Advance 1 block (uses nonce 0)
    advance_chain(1, &mut node, wallet.clone()).await?;

    // Try to submit another tx with nonce 0 (already used)
    let w = wallet.lock().await;
    let stale_tx = make_transfer_tx(w.chain_id, w.inner.clone(), 0).await;
    drop(w);

    let result = node.rpc.inject_tx(stale_tx).await;
    assert!(
        result.is_err(),
        "transaction with nonce=0 (already used) should be rejected"
    );

    Ok(())
}

/// A transaction with higher-than-expected nonce is accepted by pool (queued).
///
/// The pool should accept future-nonce transactions for queuing, even
/// though they can't be executed immediately.
#[tokio::test(flavor = "multi_thread")]
async fn future_nonce_queued() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();

    // Submit tx with nonce=5 (account nonce is 0, so this is "future")
    let future_tx = make_transfer_tx(wallet.chain_id, wallet.inner.clone(), 5).await;
    let result = node.rpc.inject_tx(future_tx).await;

    // Pool should accept the transaction for queuing (not reject it)
    assert!(
        result.is_ok(),
        "future nonce tx should be accepted for queuing"
    );

    Ok(())
}

/// A future-nonce transaction queued in the pool is promoted and included once
/// the gap transactions are submitted.
///
/// Sequence:
/// 1. Submit nonce=2 → queued (gap: nonces 0 and 1 are missing)
/// 2. Build an empty block → nonce=2 cannot execute, block is empty
/// 3. Submit nonce=0 and nonce=1 → all three are now pending
/// 4. Build another block → all three transactions should be included
#[tokio::test(flavor = "multi_thread")]
async fn future_nonce_queued_then_promoted_after_gap_filled() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();

    // Submit nonce=2 — this is a future nonce; nonces 0 and 1 are missing
    let future_tx = make_transfer_tx(wallet.chain_id, wallet.inner.clone(), 2).await;
    node.rpc.inject_tx(future_tx).await?;

    // Build an empty block: nonce=2 is queued but cannot be executed yet.
    // We must use advance_empty_block to avoid hanging (advance_block waits for ≥1 tx).
    let empty_payload = morph_node::test_utils::advance_empty_block(&mut node).await?;
    assert_eq!(
        empty_payload.block().body().transactions.len(),
        0,
        "block should be empty when only a queued (future-nonce) tx is in the pool"
    );

    // Submit nonce=0 and nonce=1 to fill the gap
    let tx0 = make_transfer_tx(wallet.chain_id, wallet.inner.clone(), 0).await;
    node.rpc.inject_tx(tx0).await?;
    let tx1 = make_transfer_tx(wallet.chain_id, wallet.inner.clone(), 1).await;
    node.rpc.inject_tx(tx1).await?;

    // Build blocks until all 3 transactions are included.
    // Typically one block suffices (nonces 0, 1, 2 are all pending after promotion),
    // but we allow up to two blocks in case the queued tx isn't promoted until after
    // the first block is sealed.
    // Use advance_empty_block (bypasses event stream) — it still picks up pool txs.
    let payload_a = morph_node::test_utils::advance_empty_block(&mut node).await?;
    let count_a = payload_a.block().body().transactions.len();

    let total = if count_a < 3 {
        let payload_b = morph_node::test_utils::advance_empty_block(&mut node).await?;
        count_a + payload_b.block().body().transactions.len()
    } else {
        count_a
    };

    assert_eq!(
        total, 3,
        "all 3 transactions (nonces 0, 1, 2) should eventually be included"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn eip2930_accepted_by_pool() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();

    let raw_tx = morph_node::test_utils::make_eip2930_tx(wallet.chain_id, wallet.inner.clone(), 0)?;
    node.rpc.inject_tx(raw_tx).await?;
    let payload = node.advance_block().await?;
    assert_eq!(payload.block().body().transactions.len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn eip4844_tx_rejected_by_pool() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();

    let blob_tx = make_eip4844_tx(wallet.chain_id, wallet.inner.clone(), 0)?;
    let result = node.rpc.inject_tx(blob_tx).await;
    assert!(
        result.is_err(),
        "EIP-4844 blob transactions (type 0x03) must be rejected"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn duplicate_tx_rejected_by_pool() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();

    let raw_tx = make_transfer_tx(wallet.chain_id, wallet.inner.clone(), 0).await;
    node.rpc.inject_tx(raw_tx.clone()).await?;
    let result = node.rpc.inject_tx(raw_tx).await;
    assert!(result.is_err(), "duplicate transaction must be rejected");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn tx_gas_limit_exceeds_block_limit_rejected() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();

    use alloy_consensus::{SignableTransaction, TxEip1559};
    use alloy_signer::SignerSync;
    let tx = TxEip1559 {
        chain_id: wallet.chain_id,
        nonce: 0,
        gas_limit: 30_000_001, // exceeds 30M block gas limit
        max_fee_per_gas: 20_000_000_000u128,
        max_priority_fee_per_gas: 20_000_000_000u128,
        to: alloy_primitives::TxKind::Call(alloy_primitives::Address::with_last_byte(0x42)),
        value: alloy_primitives::U256::from(100),
        access_list: Default::default(),
        input: alloy_primitives::Bytes::new(),
    };
    let sig = wallet
        .inner
        .sign_hash_sync(&tx.signature_hash())
        .map_err(|e| eyre::eyre!("{e}"))?;
    let envelope = morph_primitives::MorphTxEnvelope::Eip1559(tx.into_signed(sig));
    use alloy_eips::eip2718::Encodable2718;
    let raw: alloy_primitives::Bytes = envelope.encoded_2718().into();

    let result = node.rpc.inject_tx(raw).await;
    assert!(
        result.is_err(),
        "tx with gas_limit > block gas limit must be rejected"
    );
    Ok(())
}

/// Signs an EIP-1559 call to an account without code.
fn signed_call(wallet: &Wallet, gas_limit: u64, input: Bytes) -> eyre::Result<Bytes> {
    use alloy_consensus::{SignableTransaction, TxEip1559};
    use alloy_signer::SignerSync;

    let tx = TxEip1559 {
        chain_id: wallet.chain_id,
        nonce: 0,
        gas_limit,
        max_fee_per_gas: 20_000_000_000u128,
        max_priority_fee_per_gas: 20_000_000_000u128,
        to: TxKind::Call(Address::with_last_byte(0x42)),
        value: U256::ZERO,
        access_list: Default::default(),
        input,
    };
    let sig = wallet
        .inner
        .sign_hash_sync(&tx.signature_hash())
        .map_err(|e| eyre::eyre!("{e}"))?;
    Ok(MorphTxEnvelope::Eip1559(tx.into_signed(sig))
        .encoded_2718()
        .into())
}

/// A transaction above the EIP-7825 gas cap is admitted and mined.
///
/// Morph caps a transaction at the block gas limit only, while the upstream default for a recent
/// spec is 2^24. Historical transactions exceed that, so losing the override would reject blocks
/// as well as pool transactions.
#[tokio::test(flavor = "multi_thread")]
async fn tx_gas_limit_above_eip7825_cap_is_mined() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();

    node.rpc
        .inject_tx(signed_call(&wallet, (1 << 24) + 1, Bytes::new())?)
        .await?;
    let payload = node.advance_block().await?;

    assert_eq!(payload.block().body().transactions.len(), 1);
    Ok(())
}

/// A transaction with a gas limit below the EIP-7623 calldata floor is admitted and mined.
///
/// Morph does not adopt EIP-7623, so regular intrinsic gas is the only lower bound.
#[tokio::test(flavor = "multi_thread")]
async fn tx_gas_limit_below_eip7623_floor_is_mined() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();

    // 1000 non-zero bytes: intrinsic gas is 37_000, the EIP-7623 floor would be 61_000.
    node.rpc
        .inject_tx(signed_call(
            &wallet,
            40_000,
            Bytes::from(vec![0xff; 1_000]),
        )?)
        .await?;
    let payload = node.advance_block().await?;

    assert_eq!(payload.block().body().transactions.len(), 1);
    Ok(())
}

/// Helper to sign and 2718-encode a simple EIP-1559 transfer with custom fees.
fn sign_eip1559_transfer(
    chain_id: u64,
    signer: &alloy_signer_local::PrivateKeySigner,
    tx_seq: u64,
    max_fee_per_gas: u128,
    max_priority_fee_per_gas: u128,
) -> eyre::Result<Bytes> {
    use alloy_consensus::{SignableTransaction, TxEip1559};
    use alloy_signer::SignerSync;

    let tx = TxEip1559 {
        chain_id,
        nonce: tx_seq,
        gas_limit: 21_000,
        max_fee_per_gas,
        max_priority_fee_per_gas,
        to: TxKind::Call(Address::with_last_byte(0x42)),
        value: U256::from(100),
        access_list: Default::default(),
        input: Bytes::new(),
    };
    let sig = signer
        .sign_hash_sync(&tx.signature_hash())
        .map_err(|e| eyre::eyre!("{e}"))?;
    let envelope = MorphTxEnvelope::Eip1559(tx.into_signed(sig));
    Ok(envelope.encoded_2718().into())
}

#[tokio::test(flavor = "multi_thread")]
async fn tx_max_fee_below_morph_base_fee_rejected_by_default() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();

    let below_floor = sign_eip1559_transfer(
        wallet.chain_id,
        &wallet.inner,
        0,
        morph_chainspec::MORPH_BASE_FEE as u128 - 1,
        0,
    )?;

    // Morph fixes L2 baseFee at MORPH_BASE_FEE (1_000_000 wei), so transactions
    // below it can never be mined and must be rejected outright rather than
    // parked in basefee_pool (where they would also inflate pending nonces).
    let err = node
        .rpc
        .inject_tx(below_floor)
        .await
        .expect_err("tx with maxFeePerGas < MORPH_BASE_FEE must be rejected by default");
    let err_msg = err.to_string().to_lowercase();
    assert!(
        err_msg.contains("underpriced") || err_msg.contains("below chain minimum"),
        "expected underpriced/below-minimum error, got: {err}"
    );

    // Pending nonce must remain clean (0) after the rejection.
    let client = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;
    let pending_nonce: U256 = client
        .request(
            "eth_getTransactionCount",
            (wallet.inner.address(), "pending"),
        )
        .await?;
    assert_eq!(
        pending_nonce,
        U256::ZERO,
        "rejected sub-basefee tx must not inflate eth_getTransactionCount(\"pending\")"
    );

    // Exact MORPH_BASE_FEE with zero priority fee must still be accepted and mined.
    let at_floor = sign_eip1559_transfer(
        wallet.chain_id,
        &wallet.inner,
        0,
        morph_chainspec::MORPH_BASE_FEE as u128,
        0,
    )?;
    node.rpc.inject_tx(at_floor).await?;
    let payload = node.advance_block().await?;
    assert_eq!(
        payload.block().body().transactions.len(),
        1,
        "tx with maxFeePerGas == MORPH_BASE_FEE should be included"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn tx_max_fee_below_base_fee_accepted_when_minimal_protocol_fee_lowered() -> eyre::Result<()>
{
    reth_tracing::init_test_tracing();
    // Simulates operators passing `--txpool.minimal-protocol-fee 7`.
    let (mut nodes, wallet) = TestNodeBuilder::new()
        .with_minimal_protocol_basefee(7)
        .build()
        .await?;
    let node = nodes.pop().unwrap();

    let raw = sign_eip1559_transfer(wallet.chain_id, &wallet.inner, 0, 500_000, 500_000)?;
    let result = node.rpc.inject_tx(raw).await;
    assert!(
        result.is_ok(),
        "tx with maxFeePerGas < baseFee should be accepted when minimal_protocol_basefee is lowered"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn morph_tx_v1_zero_eth_balance_rejected() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();

    use morph_node::test_utils::MorphTxBuilder;
    let poor_signer = alloy_signer_local::PrivateKeySigner::random();
    let raw_tx = MorphTxBuilder::new(wallet.chain_id, poor_signer, 0)
        .with_v1_eth_fee()
        .build_signed()?;
    let result = node.rpc.inject_tx(raw_tx).await;
    assert!(
        result.is_err(),
        "MorphTx from zero-balance account must be rejected"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn txpool_replacement_enforces_priority_fee_or_price_bump() -> eyre::Result<()> {
    use alloy_consensus::{SignableTransaction, TxLegacy};
    use alloy_signer::SignerSync;
    use morph_node::test_utils::MorphTxBuilder;

    reth_tracing::init_test_tracing();
    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();

    // 1. Seed nonce 0 with a Legacy tx at gasPrice = 10_000_000 wei.
    let legacy_tx = TxLegacy {
        chain_id: Some(wallet.chain_id),
        nonce: 0,
        gas_price: 10_000_000,
        gas_limit: 21_000,
        to: TxKind::Call(Address::with_last_byte(0x42)),
        value: U256::from(100),
        input: Bytes::new(),
    };
    let legacy_sig = wallet
        .inner
        .sign_hash_sync(&legacy_tx.signature_hash())
        .map_err(|e| eyre::eyre!("{e}"))?;
    let legacy_raw: Bytes = MorphTxEnvelope::Legacy(legacy_tx.into_signed(legacy_sig))
        .encoded_2718()
        .into();
    node.rpc.inject_tx(legacy_raw).await?;

    // Replacing Legacy(10M) with EIP-1559(maxFee = 12M, tip = 2M) must be rejected as underpriced
    // because `priority_fee_or_price()` (2M) < 1.1 * 10M (11M).
    let low_tip_1559 =
        sign_eip1559_transfer(wallet.chain_id, &wallet.inner, 0, 12_000_000, 2_000_000)?;
    let err = node
        .rpc
        .inject_tx(low_tip_1559)
        .await
        .expect_err("Legacy -> EIP-1559 without >=10% priority fee bump must be rejected");
    assert!(
        err.to_string().to_lowercase().contains("underpriced"),
        "expected replacement transaction underpriced error, got: {err}"
    );

    // Replacing Legacy(10M) with EIP-1559(maxFee = 12M, tip = 11M) succeeds.
    let bumped_1559 =
        sign_eip1559_transfer(wallet.chain_id, &wallet.inner, 0, 12_000_000, 11_000_000)?;
    node.rpc.inject_tx(bumped_1559).await?;

    // Replacing EIP-1559(maxFee = 12M, tip = 11M) with MorphTx(maxFee = 20M, tip = 0) is rejected.
    let zero_tip_morph = MorphTxBuilder::new(wallet.chain_id, wallet.inner.clone(), 0)
        .with_v1_eth_fee()
        .with_fees(20_000_000, 0)
        .build_signed()?;
    let err = node
        .rpc
        .inject_tx(zero_tip_morph)
        .await
        .expect_err("positive-tip EIP-1559 -> zero-tip MorphTx must be rejected");
    assert!(
        err.to_string().to_lowercase().contains("underpriced"),
        "expected replacement transaction underpriced error, got: {err}"
    );

    let payload = node.advance_block().await?;
    assert_eq!(payload.block().body().transactions.len(), 1);
    Ok(())
}
/// M-H02: A post-Viridian calldata-heavy transaction whose gas limit covers Morph's
/// standard intrinsic gas (EIP-7623 disabled) but is below the EIP-7623 floor gas
/// must be accepted by the node's txpool and mined into a block.
#[tokio::test(flavor = "multi_thread")]
async fn calldata_heavy_tx_below_eip7623_floor_accepted_and_mined() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().unwrap();

    // 1,024 non-zero calldata bytes:
    // - standard intrinsic gas: 21_000 + 16 * 1_024 = 37_384
    // - EIP-7623 floor gas:     21_000 + 40 * 1_024 = 61_960
    use alloy_consensus::{SignableTransaction, TxEip1559};
    use alloy_signer::SignerSync;
    let tx = TxEip1559 {
        chain_id: wallet.chain_id,
        nonce: 0,
        gas_limit: 40_000,
        max_fee_per_gas: 20_000_000_000u128,
        max_priority_fee_per_gas: 1_000_000_000u128,
        to: TxKind::Call(Address::with_last_byte(0x42)),
        value: U256::ZERO,
        access_list: Default::default(),
        input: Bytes::from(vec![0xab; 1_024]),
    };
    let sig = wallet
        .inner
        .sign_hash_sync(&tx.signature_hash())
        .map_err(|e| eyre::eyre!("{e}"))?;
    let envelope = MorphTxEnvelope::Eip1559(tx.into_signed(sig));
    let raw: Bytes = envelope.encoded_2718().into();

    node.rpc.inject_tx(raw).await?;
    let payload = node.advance_block().await?;
    assert_eq!(
        payload.block().body().transactions.len(),
        1,
        "calldata-heavy tx below EIP-7623 floor must be accepted and mined"
    );
    Ok(())
}
/// M-M08: When the initial canonical block gas limit exceeds upstream `PoolConfig::default()`'s
/// hardcoded 30M (e.g. 60M), both the validator and `AllTransactions` (`pool_config.gas_limit`)
/// must initialize to 60M so a 45M-gas transaction is admitted and mined before the first new
/// block arrives, while a >60M-gas transaction is still rejected.
#[tokio::test(flavor = "multi_thread")]
async fn startup_pool_accepts_tx_above_30m_before_first_block_and_mines_it() -> eyre::Result<()> {
    use alloy_consensus::{SignableTransaction, TxEip1559};
    use alloy_signer::SignerSync;
    use reth_transaction_pool::TransactionPool;

    reth_tracing::init_test_tracing();
    let (mut nodes, wallet) = TestNodeBuilder::new()
        .with_gas_limit(60_000_000)
        .with_desired_gas_limit(60_000_000)
        .build()
        .await?;
    let mut node = nodes.pop().unwrap();

    assert_eq!(node.inner.pool.block_info().block_gas_limit, 60_000_000);

    let sign_tx = |gas_limit: u64| -> eyre::Result<Bytes> {
        let tx = TxEip1559 {
            chain_id: wallet.chain_id,
            nonce: 0,
            gas_limit,
            max_fee_per_gas: 20_000_000_000u128,
            max_priority_fee_per_gas: 1_000_000_000u128,
            to: TxKind::Call(Address::with_last_byte(0x42)),
            value: U256::from(100),
            access_list: Default::default(),
            input: Bytes::new(),
        };
        let sig = wallet
            .inner
            .sign_hash_sync(&tx.signature_hash())
            .map_err(|e| eyre::eyre!("{e}"))?;
        Ok(MorphTxEnvelope::Eip1559(tx.into_signed(sig))
            .encoded_2718()
            .into())
    };

    // Above 60M -> must be rejected.
    assert!(
        node.rpc.inject_tx(sign_tx(60_000_001)?).await.is_err(),
        "tx exceeding 60M block gas limit must be rejected"
    );

    // 45M (above default 30M, within 60M) -> must be admitted immediately before block 1.
    node.rpc.inject_tx(sign_tx(45_000_000)?).await?;
    let payload = node.advance_block().await?;
    assert_eq!(
        payload.block().body().transactions.len(),
        1,
        "45M-gas tx must be admitted before first block and mined"
    );

    Ok(())
}
