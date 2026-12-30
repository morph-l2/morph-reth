//! Invalid Engine payload recovery scenarios.

use alloy_consensus::{BlockHeader, Sealable, transaction::TxHashRef};
use alloy_primitives::B256;
use morph_node::test_utils::{TestNodeBuilder, make_transfer_tx};
use morph_payload_types::{AssembleL2BlockParams, AssembleL2BlockV2Params, GenericResponse};
use morph_primitives::MorphHeader;
use reth_payload_primitives::BuiltPayload;
use reth_provider::{AccountReader, BlockIdReader, StateProviderFactory};

use super::helpers::{
    LOCAL_POLL_BUDGET, POLL_INTERVAL, assemble_l2_block, assemble_l2_block_v2,
    build_block_no_submit, canonical_snapshot, head_timestamp, import_l2_block,
    payload_with_receipts_root, wait_until_evicted, wait_until_pooled,
};

/// Behavior contract:
/// - fault: the payload commits to a receipts root that execution cannot produce;
/// - evidence: import rejects it for that specific reason rather than on a cheaper
///   pre-execution check, validation agrees, canonical/account state stay unchanged,
///   and the unmodified payload can still be imported afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn invalid_receipts_root_preserves_canonical_state_then_recovers() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().expect("one node requested");
    let sender = wallet.inner.address();
    let raw_tx = make_transfer_tx(wallet.chain_id, wallet.inner.clone(), wallet.inner_nonce).await;
    node.rpc.inject_tx(raw_tx).await?;

    let base_payload = build_block_no_submit(&mut node, vec![]).await?;
    let tx_hash = *base_payload
        .block()
        .body()
        .transactions
        .first()
        .expect("payload builder should include the pending transfer")
        .tx_hash();

    let before = canonical_snapshot(&node)?;
    let nonce_before = node
        .inner
        .provider
        .latest()?
        .basic_account(&sender)?
        .map_or(0, |account| account.nonce);

    let wrong_root = B256::repeat_byte(0x44);
    assert_ne!(
        wrong_root,
        base_payload.block().header().receipts_root(),
        "test fault must change the receipts root"
    );
    let invalid_data = payload_with_receipts_root(&base_payload, wrong_root);
    let validation_data = payload_with_receipts_root(&base_payload, B256::repeat_byte(0x55));
    assert_eq!(
        invalid_data.parent_hash, before.hash,
        "the payload must be a direct child of the head, so the receipts root is the only fault"
    );
    assert_ne!(
        validation_data.hash, invalid_data.hash,
        "validation must use a distinct payload to avoid the rejected-payload cache"
    );

    let client = node.auth_server_handle().http_client();
    let import_error = client
        .request::<_, MorphHeader>("engine_newL2BlockV2", (invalid_data,))
        .await
        .expect_err("newL2BlockV2 must reject the invalid execution result")
        .to_string();
    assert!(
        import_error.contains("receipt root mismatch"),
        "expected a post-execution receipt-root rejection, got: {import_error}"
    );
    // A payload whose header hash disagrees with its own fields is rejected before
    // execution, so that outcome would leave the execution path untested.
    assert!(
        !import_error.contains("block hash mismatch"),
        "payload was rejected by the pre-execution hash check: {import_error}"
    );
    assert_eq!(
        canonical_snapshot(&node)?,
        before,
        "failed import must leave head, state root, queue index, and safe tag unchanged"
    );
    let nonce_after_rejection = node
        .inner
        .provider
        .latest()?
        .basic_account(&sender)?
        .map_or(0, |account| account.nonce);
    assert_eq!(
        nonce_after_rejection, nonce_before,
        "failed execution must not commit account state"
    );
    wait_until_pooled(&node, tx_hash).await?;

    let validation: GenericResponse = client
        .request("engine_validateL2Block", (validation_data,))
        .await?;
    assert!(
        !validation.success,
        "validation must report the invalid payload as unusable"
    );
    assert_eq!(
        canonical_snapshot(&node)?,
        before,
        "validation must not mutate canonical state"
    );

    let valid_data = base_payload.executable_data().clone();
    let valid_hash = valid_data.hash;
    let imported: MorphHeader = client.request("engine_newL2BlockV2", (valid_data,)).await?;
    assert_eq!(imported.hash_slow(), valid_hash);

    let recovered = canonical_snapshot(&node)?;
    assert_eq!(recovered.number, before.number + 1);
    assert_eq!(recovered.hash, valid_hash);
    let nonce_after_recovery = node
        .inner
        .provider
        .latest()?
        .basic_account(&sender)?
        .map_or(0, |account| account.nonce);
    assert_eq!(nonce_after_recovery, nonce_before + 1);
    wait_until_evicted(&node, tx_hash).await?;

    Ok(())
}

/// Behavior contract:
/// - fault: a peer relays a validly signed block whose `NextL1MsgIndex` was corrupted in
///   transit; the field is not covered by the block hash, so the copy shares its hash with
///   the honest block;
/// - evidence: the follower rejects the corrupted copy for that reason, and the honest
///   block is still accepted afterwards instead of being refused as linking to a
///   previously rejected block until the invalid-header entry is evicted or the node
///   restarts (geth re-derives the field and accepts the honest block as well).
#[tokio::test(flavor = "multi_thread")]
async fn corrupted_next_l1_msg_index_does_not_poison_the_honest_block() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, _wallet) = TestNodeBuilder::new().with_num_nodes(2).build().await?;
    let follower = nodes.pop().expect("two nodes requested");
    let leader = nodes.pop().expect("two nodes requested");

    let mut params = AssembleL2BlockParams::empty(1);
    params.timestamp = Some(head_timestamp(&leader)? + 1);
    let honest = assemble_l2_block(&leader, params).await?;
    import_l2_block(&leader, honest.clone()).await?;
    let before = canonical_snapshot(&follower)?;

    let mut corrupted = honest.clone();
    corrupted.next_l1_message_index += 1;

    let err = import_l2_block(&follower, corrupted)
        .await
        .expect_err("the corrupted copy must be rejected");
    assert!(
        err.to_string().contains("invalid block.NextL1MsgIndex"),
        "rejection should name the corrupted field, got: {err}"
    );
    assert_eq!(
        canonical_snapshot(&follower)?,
        before,
        "a rejected block must leave the canonical chain untouched"
    );

    let header = import_l2_block(&follower, honest.clone()).await?;
    assert_eq!(
        header.hash_slow(),
        honest.hash,
        "the honest block shares the corrupted copy's hash"
    );
    assert_eq!(
        canonical_snapshot(&follower)?.hash,
        honest.hash,
        "the honest block must become the follower's head"
    );

    Ok(())
}

/// Behavior contract:
/// - fault: a follower whose local DA cap is below the sequencer's (as when the cap changes
///   across releases) rejects a committed block on the unsafe import path, by a check that
///   `engine_newSafeL2Block` is exempt from;
/// - evidence: the rejection is not cached under the block hash, so L1 derivation can still
///   import the identical block as a safe block instead of it being refused as linking to a
///   previously rejected payload (geth's `NewSafeL2Block` keeps no such cache).
#[tokio::test(flavor = "multi_thread")]
async fn safe_exempt_rejection_does_not_poison_the_safe_import() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    use alloy_primitives::Address;
    use morph_node::test_utils::MorphTxBuilder;
    use morph_payload_types::SafeL2Data;

    let (mut sequencer_nodes, wallet) = TestNodeBuilder::new().build().await?;
    let sequencer = sequencer_nodes.pop().expect("one node requested");
    let (mut follower_nodes, _wallet) = TestNodeBuilder::new()
        .with_genesis_max_tx_payload_bytes(128)
        .build()
        .await?;
    let follower = follower_nodes.pop().expect("one node requested");
    let before = canonical_snapshot(&follower)?;
    assert_eq!(canonical_snapshot(&sequencer)?.hash, before.hash);

    // 256 bytes of calldata exceed the follower's 128-byte cap but not the sequencer's.
    let oversized_tx = MorphTxBuilder::new(wallet.chain_id, wallet.inner.clone(), 0)
        .with_v1_eth_fee()
        .with_to(Address::with_last_byte(0x42))
        .with_data(vec![0xab; 256])
        .with_fees(25_000_000_000, 1_000_000_000)
        .with_gas_limit(100_000)
        .build_signed()?;
    sequencer.rpc.inject_tx(oversized_tx).await?;
    let mut params = AssembleL2BlockParams::empty(1);
    params.timestamp = Some(head_timestamp(&sequencer)? + 1);
    let block = assemble_l2_block(&sequencer, params).await?;
    assert_eq!(block.transactions.len(), 1);
    import_l2_block(&sequencer, block.clone()).await?;

    let err = import_l2_block(&follower, block.clone())
        .await
        .expect_err("the follower's DA cap must reject the block")
        .to_string();
    assert!(
        err.contains("invalid block payload size"),
        "rejection should name the DA cap, got: {err}"
    );
    assert_eq!(
        canonical_snapshot(&follower)?,
        before,
        "a rejected block must leave the canonical chain untouched"
    );

    let derived = SafeL2Data {
        number: block.number,
        gas_limit: block.gas_limit,
        base_fee_per_gas: block.base_fee_per_gas,
        timestamp: block.timestamp,
        transactions: block.transactions.clone(),
        parent_hash: Some(block.parent_hash),
    };
    let header: MorphHeader = follower
        .auth_server_handle()
        .http_client()
        .request("engine_newSafeL2Block", (derived,))
        .await?;
    assert_eq!(
        header.hash_slow(),
        block.hash,
        "derivation must rebuild the block the sequencer committed"
    );
    let after = canonical_snapshot(&follower)?;
    assert_eq!(after.hash, block.hash);
    assert_eq!(after.safe_hash, Some(block.hash));

    Ok(())
}

/// M-H07: Even when a non-empty block hash is already in `tree_state` (pre-inserted by
/// `assembleL2BlockV2`, so reth's `on_new_payload` would short-circuit on `AlreadySeen`),
/// tampering with the unhashed `next_l1_message_index` must be rejected by
/// `engine_validateL2Block`, `engine_newL2Block`, and `engine_newL2BlockV2` without
/// poisoning `invalid_headers` for the honest block.
#[tokio::test(flavor = "multi_thread")]
async fn tampered_next_l1_msg_index_rejected_when_block_already_seen() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().expect("one node requested");

    let raw_tx = make_transfer_tx(wallet.chain_id, wallet.inner.clone(), wallet.inner_nonce).await;
    let tx_hash = node.rpc.inject_tx(raw_tx).await?;
    wait_until_pooled(&node, tx_hash).await?;

    let before = canonical_snapshot(&node)?;
    let honest = assemble_l2_block_v2(
        &node,
        AssembleL2BlockV2Params {
            parent_hash: before.hash,
            transactions: vec![],
            timestamp: Some(head_timestamp(&node)? + 1),
        },
    )
    .await?;
    assert_eq!(honest.transactions.len(), 1);

    // Wait until the engine tree has pre-inserted the non-empty block so `AlreadySeen`
    // is guaranteed to be armed in `tree_state`.
    let deadline = tokio::time::Instant::now() + LOCAL_POLL_BUDGET;
    loop {
        if node
            .inner
            .provider
            .pending_block_num_hash()?
            .map(|p| p.hash)
            == Some(honest.hash)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "precondition: non-empty candidate was not pre-inserted into tree_state"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }

    let mut tampered = honest.clone();
    tampered.next_l1_message_index += 1;

    let client = node.auth_server_handle().http_client();

    let validation: GenericResponse = client
        .request("engine_validateL2Block", (tampered.clone(),))
        .await?;
    assert!(
        !validation.success,
        "engine_validateL2Block must reject tampered next_l1_message_index on AlreadySeen block"
    );

    let err_v1 = client
        .request::<_, ()>("engine_newL2Block", (tampered.clone(),))
        .await
        .expect_err("engine_newL2Block must reject tampered next_l1_message_index")
        .to_string();
    assert!(
        err_v1.contains("invalid block.NextL1MsgIndex"),
        "unexpected engine_newL2Block error: {err_v1}"
    );

    let err_v2 = import_l2_block(&node, tampered)
        .await
        .expect_err("engine_newL2BlockV2 must reject tampered next_l1_message_index")
        .to_string();
    assert!(
        err_v2.contains("invalid block.NextL1MsgIndex"),
        "unexpected engine_newL2BlockV2 error: {err_v2}"
    );

    assert_eq!(
        canonical_snapshot(&node)?,
        before,
        "rejected tampered requests must leave canonical chain unchanged"
    );

    // The honest copy sharing the same block hash must still import cleanly.
    let imported = import_l2_block(&node, honest.clone()).await?;
    assert_eq!(imported.hash_slow(), honest.hash);
    assert_eq!(canonical_snapshot(&node)?.hash, honest.hash);

    Ok(())
}

/// Structural consensus violations (such as non-empty `extra_data` or `gas_used > gas_limit`)
/// must still be rejected even when `is_safe` (`engine_newSafeL2Block`) is set.
#[tokio::test(flavor = "multi_thread")]
async fn safe_mode_still_rejects_structural_consensus_violations() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    use morph_payload_types::MorphPayloadTypes;
    use reth_node_api::PayloadTypes;
    use reth_primitives_traits::SealedBlock;

    let (mut nodes, _wallet) = TestNodeBuilder::new().build().await?;
    let mut node = nodes.pop().expect("one node requested");

    let base_payload = build_block_no_submit(&mut node, vec![]).await?;

    let mut bad_extra = morph_primitives::Block::new(
        base_payload.block().header().clone(),
        base_payload.block().body().clone(),
    );
    bad_extra.header.inner.extra_data = alloy_primitives::Bytes::from_static(b"invalid");
    let payload_extra =
        MorphPayloadTypes::block_to_payload(SealedBlock::seal_slow(bad_extra), None)
            .with_safe_validation();
    let status = node
        .inner
        .add_ons_handle
        .beacon_engine_handle
        .new_payload(payload_extra)
        .await?;
    assert!(
        status.is_invalid(),
        "non-empty extra_data must be rejected in safe mode: {status:?}"
    );

    let mut bad_gas = morph_primitives::Block::new(
        base_payload.block().header().clone(),
        base_payload.block().body().clone(),
    );
    bad_gas.header.inner.gas_used = bad_gas.header.inner.gas_limit + 1;
    let payload_gas = MorphPayloadTypes::block_to_payload(SealedBlock::seal_slow(bad_gas), None)
        .with_safe_validation();
    let status = node
        .inner
        .add_ons_handle
        .beacon_engine_handle
        .new_payload(payload_gas)
        .await?;
    assert!(
        status.is_invalid(),
        "gas_used > gas_limit must be rejected in safe mode: {status:?}"
    );

    Ok(())
}

/// When a `Safe` payload arrives while its parent is not yet in the engine tree,
/// `EngineApiTreeHandler` converts it via `convert_payload_to_block`, buffers the
/// `SealedBlock`, and later validates it via `MorphTreeEngineValidator::validate_block`
/// once the parent connects (`try_connect_buffered_blocks`). The `Safe` validation
/// mode must survive buffering (and not be clobbered by `validate_block`), otherwise
/// valid L1-derived blocks with future timestamps, >1/1024 gas-limit jumps, high base
/// fees, or oversized DA payloads would be rejected and poison `invalid_headers`.
#[tokio::test(flavor = "multi_thread")]
async fn buffered_safe_payload_preserves_validation_mode_when_parent_connects() -> eyre::Result<()>
{
    reth_tracing::init_test_tracing();
    use alloy_primitives::Address;
    use alloy_rpc_types_engine::ForkchoiceState;
    use morph_node::test_utils::MorphTxBuilder;
    use morph_payload_types::{MorphPayloadTypes, SafeL2Data};
    use morph_primitives::MorphHeader;
    use reth_node_api::PayloadTypes;
    use reth_primitives_traits::SealedBlock;
    use reth_provider::BlockReader;

    let (mut producer_nodes, wallet) = TestNodeBuilder::new()
        .with_genesis_max_tx_payload_bytes(128)
        .build()
        .await?;
    let producer = producer_nodes.pop().unwrap();
    let prod_client = producer.auth_server_handle().http_client();

    let (mut follower_nodes, _) = TestNodeBuilder::new()
        .with_genesis_max_tx_payload_bytes(128)
        .build()
        .await?;
    let follower = follower_nodes.pop().unwrap();

    let genesis = canonical_snapshot(&producer)?;
    assert_eq!(genesis.hash, canonical_snapshot(&follower)?.hash);

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    // Build Block 1 (normal empty block) on `producer`.
    let safe_b1 = SafeL2Data {
        number: 1,
        gas_limit: 30_000_000,
        base_fee_per_gas: Some(1_000_000),
        timestamp: genesis.number + 1,
        transactions: vec![],
        parent_hash: Some(genesis.hash),
    };
    let h1: MorphHeader = prod_client
        .request("engine_newSafeL2Block", (safe_b1,))
        .await?;
    let b1_hash = h1.hash_slow();
    let sealed_b1 = SealedBlock::seal_slow(
        producer
            .inner
            .provider
            .block_by_number(1)?
            .expect("block 1 in producer"),
    );

    // Build Block 2 on `producer` requiring `Safe` exemptions on every axis:
    // - future timestamp (`now + 180`),
    // - 2x gas_limit jump (`60_000_000`, > 1/1024 bound),
    // - base_fee > MORPH_MAXIMUM_BASE_FEE (`15 Gwei`),
    // - 256-byte L2 calldata (`> 128`-byte genesis DA payload limit).
    let oversized_tx = MorphTxBuilder::new(wallet.chain_id, wallet.inner.clone(), 0)
        .with_v1_eth_fee()
        .with_to(Address::with_last_byte(0x42))
        .with_data(vec![0xcd; 256])
        .with_fees(25_000_000_000, 1_000_000_000)
        .with_gas_limit(100_000)
        .build_signed()?;
    let safe_b2 = SafeL2Data {
        number: 2,
        gas_limit: 60_000_000,
        base_fee_per_gas: Some(15_000_000_000),
        timestamp: now + 180,
        transactions: vec![oversized_tx],
        parent_hash: Some(b1_hash),
    };
    let h2: MorphHeader = prod_client
        .request("engine_newSafeL2Block", (safe_b2,))
        .await?;
    let b2_hash = h2.hash_slow();
    let sealed_b2 = SealedBlock::seal_slow(
        producer
            .inner
            .provider
            .block_by_number(2)?
            .expect("block 2 in producer"),
    );

    // 1. Submit Block 2 (`Safe`) to `follower` BEFORE Block 1 so `follower` buffers it via
    //    `convert_payload_to_block` -> `self.state.buffer` (`Syncing`).
    let follower_engine = &follower.inner.add_ons_handle.beacon_engine_handle;
    let b2_safe_payload =
        MorphPayloadTypes::block_to_payload(sealed_b2, None).with_safe_validation();
    let b2_buffered_status = follower_engine.new_payload(b2_safe_payload).await?;
    assert!(
        b2_buffered_status.is_syncing(),
        "disconnected Safe block 2 must buffer as Syncing: {b2_buffered_status:?}"
    );

    // 2. Now submit Block 1 (`Full`) to `follower`: `try_connect_buffered_blocks` immediately
    //    validates buffered Block 2 through `MorphTreeEngineValidator::validate_block`.
    let b1_payload = MorphPayloadTypes::block_to_payload(sealed_b1, None);
    let b1_status = follower_engine.new_payload(b1_payload).await?;
    assert!(
        b1_status.is_valid(),
        "connecting parent block 1 must succeed: {b1_status:?}"
    );

    // 3. Forkchoice update to Block 2 must succeed (`Valid`), proving buffered Block 2
    //    kept its `Safe` exemptions during `validate_block` and did not poison `invalid_headers`.
    let fcu = follower_engine
        .fork_choice_updated(
            ForkchoiceState {
                head_block_hash: b2_hash,
                safe_block_hash: b2_hash,
                finalized_block_hash: alloy_primitives::B256::ZERO,
            },
            None,
        )
        .await?;
    assert!(
        fcu.is_valid(),
        "FCU to connected Safe block 2 must be Valid (not LinksToRejectedPayload): {fcu:?}"
    );
    assert_eq!(canonical_snapshot(&follower)?.hash, b2_hash);

    Ok(())
}
