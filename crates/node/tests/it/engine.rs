//! Engine API behavior integration tests.
//!
//! Verifies engine-level semantics that are distinct from consensus rule
//! enforcement — in particular the state-root validation gating introduced
//! by the Jade hardfork.

use alloy_consensus::transaction::TxHashRef;
use alloy_consensus::{BlockHeader, Sealable};
use alloy_eips::eip2718::Decodable2718;
use alloy_primitives::{Address, B256};
use alloy_rpc_types_engine::PayloadAttributes;
use jsonrpsee::core::client::ClientT;
use morph_node::test_utils::{
    HardforkSchedule, L1MessageBuilder, MorphTxBuilder, TEST_TOKEN_ID, TestNodeBuilder,
    make_transfer_tx,
};
use morph_payload_types::{
    AssembleL2BlockParams, AssembleL2BlockV2Params, ExecutableL2Data, GenericResponse,
    MorphPayloadAttributes, MorphPayloadTypes, SafeL2Data,
};
use morph_primitives::MorphHeader;
use reth_node_api::PayloadTypes;
use reth_payload_builder::BuildNewPayload;
use reth_payload_primitives::BuiltPayload;
use reth_provider::{
    BlockIdReader, BlockReaderIdExt, ChainStateBlockReader, DatabaseProviderFactory,
};

use super::helpers::{
    LOCAL_POLL_BUDGET, POLL_INTERVAL, assemble_l2_block, assemble_l2_block_v2,
    build_block_no_submit, canonical_block, canonical_snapshot, craft_and_try_import_block,
    head_timestamp, import_l2_block, transaction_hashes, wait_until_pooled,
};

/// Pre-Jade: a block with a wrong state root is still accepted.
///
/// Before Jade, morph-reth computes an MPT state root but the canonical
/// chain uses ZK-trie roots. Rather than implementing ZK-trie, morph-reth
/// skips state root validation entirely in pre-Jade mode. A tampered state
/// root must therefore not cause rejection.
///
/// This is the mirror image of `post_jade_state_root_mismatch_is_rejected`
/// in `consensus.rs` — together they prove the Jade hardfork boundary.
#[tokio::test(flavor = "multi_thread")]
async fn state_root_validation_skipped_pre_jade() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, _wallet) = TestNodeBuilder::new()
        .with_schedule(HardforkSchedule::PreJade)
        .build()
        .await?;
    let mut node = nodes.pop().unwrap();

    // Build a valid block without submitting it.
    let base_payload = build_block_no_submit(&mut node, vec![]).await?;

    // Replace the state root with a bogus value and try to import.
    let accepted = craft_and_try_import_block(&mut node, &base_payload, |block| {
        block.header.inner.state_root = B256::from([0xFF; 32]);
    })
    .await?;

    assert!(
        accepted,
        "pre-Jade block with wrong state root must be accepted (state root validation skipped)"
    );

    Ok(())
}

/// P2P-downloaded blocks enter through the block-input path, where no
/// Engine-API withdraw-root expectation has been registered locally.
#[tokio::test(flavor = "multi_thread")]
async fn p2p_downloaded_block_imports_without_registered_expectation() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, _wallet) = TestNodeBuilder::new()
        .with_schedule(HardforkSchedule::AllActive)
        .with_num_nodes(2)
        .build()
        .await?;
    let node1 = nodes.pop().expect("two nodes requested");
    let mut node0 = nodes.pop().expect("two nodes requested");

    let payload = build_block_no_submit(&mut node0, vec![]).await?;
    let head_hash = payload.block().hash();
    let execution_data = MorphPayloadTypes::block_to_payload(payload.block().clone(), None);
    let status = node0
        .inner
        .add_ons_handle
        .beacon_engine_handle
        .new_payload(execution_data)
        .await?;
    assert!(
        status.is_valid(),
        "source node rejected its block: {status:?}"
    );
    node0.update_forkchoice(head_hash, head_hash).await?;

    node1.sync_to(head_hash).await?;
    Ok(())
}

/// `engine_newL2Block` can import consecutive blocks assembled over the authenticated RPC.
#[tokio::test(flavor = "multi_thread")]
async fn new_l2_block_imports_consecutive_assembled_blocks_over_rpc() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, _wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();

    let auth = node.auth_server_handle();
    let client = auth.http_client();
    let mut params = AssembleL2BlockParams::empty(1);
    params.timestamp = Some(1);

    let data: ExecutableL2Data = client.request("engine_assembleL2Block", (params,)).await?;
    let expected_hash = data.hash;

    let _: () = client.request("engine_newL2Block", (data,)).await?;

    let latest = node
        .inner
        .provider
        .sealed_header_by_number_or_tag(alloy_rpc_types_eth::BlockNumberOrTag::Latest)?
        .expect("latest header must exist after importing the block");

    assert_eq!(
        latest.number(),
        1,
        "engine_newL2Block should advance the head"
    );
    assert_eq!(
        latest.hash(),
        expected_hash,
        "imported canonical head should match the assembled block hash"
    );

    let mut params = AssembleL2BlockParams::empty(2);
    params.timestamp = Some(latest.timestamp() + 1);

    let data: ExecutableL2Data = client.request("engine_assembleL2Block", (params,)).await?;
    let expected_hash = data.hash;

    let _: () = client.request("engine_newL2Block", (data,)).await?;

    let latest = node
        .inner
        .provider
        .sealed_header_by_number_or_tag(alloy_rpc_types_eth::BlockNumberOrTag::Latest)?
        .expect("latest header must exist after importing the second block");

    assert_eq!(
        latest.number(),
        2,
        "engine_newL2Block should expose the first imported block as the parent immediately"
    );
    assert_eq!(
        latest.hash(),
        expected_hash,
        "second imported canonical head should match the assembled block hash"
    );

    Ok(())
}

/// Unsafe `engine_newL2Block` imports must not advance the safe tag.
///
/// The FCU sent by the import path should keep `safe` as zero unless the caller explicitly
/// updates safe through `engine_setBlockTags` / `engine_newSafeL2Block`. Otherwise each
/// unsafe block would mark its parent safe, which is not Morph's L1-derived safe semantics.
#[tokio::test(flavor = "multi_thread")]
async fn new_l2_block_does_not_advance_safe_tag() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, _wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();
    let auth = node.auth_server_handle();
    let client = auth.http_client();

    let initial_safe = node.inner.provider.safe_block_hash()?;

    let mut params = AssembleL2BlockParams::empty(1);
    params.timestamp = Some(1);
    let block1: ExecutableL2Data = client.request("engine_assembleL2Block", (params,)).await?;
    let block1_hash = block1.hash;
    let _: () = client.request("engine_newL2Block", (block1,)).await?;

    let mut params = AssembleL2BlockParams::empty(2);
    params.timestamp = Some(2);
    let block2: ExecutableL2Data = client.request("engine_assembleL2Block", (params,)).await?;
    let _: () = client.request("engine_newL2Block", (block2,)).await?;

    let safe_after_unsafe_imports = node.inner.provider.safe_block_hash()?;

    assert_eq!(
        safe_after_unsafe_imports, initial_safe,
        "unsafe imports must not advance the RPC-visible safe tag"
    );
    assert_ne!(
        safe_after_unsafe_imports,
        Some(block1_hash),
        "unsafe import must not mark the previous unsafe block as safe"
    );

    Ok(())
}

/// `engine_newL2BlockV2` imports a block built on the current head and returns its header.
///
/// V2 selects the parent via `data.parent_hash` (rather than requiring it to equal the
/// current head as V1 does). For a block extending the head the two behave identically;
/// this pins the additive happy path before the reorg behavior is exercised separately.
#[tokio::test(flavor = "multi_thread")]
async fn new_l2_block_v2_imports_block_on_current_head() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, _wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();

    let auth = node.auth_server_handle();
    let client = auth.http_client();
    let mut params = AssembleL2BlockParams::empty(1);
    params.timestamp = Some(1);

    let data: ExecutableL2Data = client.request("engine_assembleL2Block", (params,)).await?;
    let expected_hash = data.hash;

    let header: MorphHeader = client.request("engine_newL2BlockV2", (data,)).await?;

    assert_eq!(header.number(), 1, "returned header should be block 1");
    assert_eq!(
        header.hash_slow(),
        expected_hash,
        "returned header hash should match the assembled block"
    );

    let latest = node
        .inner
        .provider
        .sealed_header_by_number_or_tag(alloy_rpc_types_eth::BlockNumberOrTag::Latest)?
        .expect("latest header must exist after importing the block");
    assert_eq!(
        latest.number(),
        1,
        "engine_newL2BlockV2 should advance the head"
    );
    assert_eq!(
        latest.hash(),
        expected_hash,
        "imported canonical head should match the assembled block hash"
    );

    Ok(())
}

/// `engine_newL2BlockV2` reorganizes the canonical chain onto a sibling block.
///
/// Two distinct blocks are assembled at height 2 on the same parent (block 1) while the
/// head still points at block 1. Importing the first makes it canonical; importing the
/// second — which builds on the same parent, not on the new head — must reorg the head
/// onto it. This is the core capability the centralized sequencer relies on
/// (`NewL2BlockV2` + `SetCanonical`); the V1 path would reject the sibling with a
/// wrong-parent-hash error.
#[tokio::test(flavor = "multi_thread")]
async fn new_l2_block_v2_reorgs_onto_sibling_block() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, _wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();
    let auth = node.auth_server_handle();
    let client = auth.http_client();

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();

    // Block 1 on genesis. Timestamps sit a few seconds in the past, not in the future
    // (which header validation would reject).
    let mut params = AssembleL2BlockParams::empty(1);
    params.timestamp = Some(now - 6);
    let block1: ExecutableL2Data = client.request("engine_assembleL2Block", (params,)).await?;
    let block1_hash = block1.hash;
    let _: MorphHeader = client.request("engine_newL2BlockV2", (block1,)).await?;

    // Assemble two distinct siblings at height 2 on block 1. The head stays at block 1
    // until we import, so both build on it. They differ only by timestamp, hence by hash.
    let mut params_a = AssembleL2BlockParams::empty(2);
    params_a.timestamp = Some(now - 4);
    let block2a: ExecutableL2Data = client
        .request("engine_assembleL2Block", (params_a,))
        .await?;

    let mut params_b = AssembleL2BlockParams::empty(2);
    params_b.timestamp = Some(now - 2);
    let block2b: ExecutableL2Data = client
        .request("engine_assembleL2Block", (params_b,))
        .await?;

    assert_eq!(block2a.parent_hash, block1_hash, "2a must build on block 1");
    assert_eq!(block2b.parent_hash, block1_hash, "2b must build on block 1");
    assert_ne!(
        block2a.hash, block2b.hash,
        "siblings must have distinct hashes"
    );
    let block2b_hash = block2b.hash;

    // Import sibling A → canonical head = 2a.
    let _: MorphHeader = client.request("engine_newL2BlockV2", (block2a,)).await?;
    let head = node
        .inner
        .provider
        .sealed_header_by_number_or_tag(alloy_rpc_types_eth::BlockNumberOrTag::Latest)?
        .expect("head after importing sibling A");
    assert_eq!(head.number(), 2, "sibling A should be at height 2");

    // Import sibling B (builds on block 1, not on 2a) → must reorg the head onto it.
    let _: MorphHeader = client.request("engine_newL2BlockV2", (block2b,)).await?;
    let head = node
        .inner
        .provider
        .sealed_header_by_number_or_tag(alloy_rpc_types_eth::BlockNumberOrTag::Latest)?
        .expect("head after importing sibling B");
    assert_eq!(head.number(), 2, "head stays at height 2 after the reorg");
    assert_eq!(head.hash(), block2b_hash, "head must reorg onto sibling B");

    Ok(())
}

/// `engine_newSafeL2Block` with `parentHash` reorganizes onto a non-head parent.
///
/// Mirrors derivation's `deriveForce`: after the local chain already has block 2A
/// (imported live), the derivation pipeline re-derives block 2 from L1 batch data and
/// pins its parent to block 1. The safe path executes the block on that pinned parent
/// and the engine reorgs the head onto the L1-canonical block 2B. Without `parentHash`
/// the safe path requires `number == head + 1` and would reject this.
#[tokio::test(flavor = "multi_thread")]
async fn new_safe_l2_block_with_parent_hash_reorgs_onto_non_head_parent() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, _wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();
    let auth = node.auth_server_handle();
    let client = auth.http_client();

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();

    // Block 1 on genesis (live import). Past timestamps avoid tripping the
    // future-timestamp header check.
    let mut p1 = AssembleL2BlockParams::empty(1);
    p1.timestamp = Some(now - 6);
    let block1: ExecutableL2Data = client.request("engine_assembleL2Block", (p1,)).await?;
    let block1_hash = block1.hash;
    let _: MorphHeader = client.request("engine_newL2BlockV2", (block1,)).await?;

    // Block 2A on block 1 (live import) → canonical head = 2A.
    let mut p2 = AssembleL2BlockParams::empty(2);
    p2.timestamp = Some(now - 4);
    let block2a: ExecutableL2Data = client.request("engine_assembleL2Block", (p2,)).await?;
    let block2a_hash = block2a.hash;
    let gas_limit = block2a.gas_limit;
    let base_fee = block2a.base_fee_per_gas;
    let _: MorphHeader = client.request("engine_newL2BlockV2", (block2a,)).await?;

    // Re-derive block 2 from L1 data, parent pinned to block 1. A different timestamp
    // gives it a distinct hash from 2A, forcing a real reorg.
    let safe = SafeL2Data {
        number: 2,
        gas_limit,
        base_fee_per_gas: base_fee,
        timestamp: now - 2,
        transactions: vec![],
        parent_hash: Some(block1_hash),
    };

    let header: MorphHeader = client.request("engine_newSafeL2Block", (safe,)).await?;
    assert_eq!(header.number(), 2, "returned safe header is at height 2");

    let head = node
        .inner
        .provider
        .sealed_header_by_number_or_tag(alloy_rpc_types_eth::BlockNumberOrTag::Latest)?
        .expect("head after safe reorg");
    assert_eq!(
        head.number(),
        2,
        "head stays at height 2 after the safe reorg"
    );
    assert_ne!(
        head.hash(),
        block2a_hash,
        "head must have reorged off block 2A"
    );
    assert_eq!(
        head.hash(),
        header.hash_slow(),
        "canonical head must match the returned safe header"
    );

    Ok(())
}

/// A safe block reorged away by a later `engine_newSafeL2Block(parentHash)` must not leave a
/// stale `safe` tag that fails the next forkchoice.
///
/// Regression for the FCU carrying a cached/stale safe hash: block 2A is imported via the
/// *safe* path (which sets it as the canonical safe block), then re-derivation pins block 2B
/// onto block 1, reorging 2A away. The import forkchoice must not carry the now-non-canonical
/// 2A as `safe` — reth rejects a non-canonical safe with `invalid_state`, failing the import.
/// Unlike `new_safe_l2_block_with_parent_hash_reorgs_onto_non_head_parent`, here 2A is
/// imported via the safe path, so it IS recorded as the safe block before the reorg.
#[tokio::test(flavor = "multi_thread")]
async fn safe_block_reorg_does_not_carry_stale_safe_into_forkchoice() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, _wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();
    let auth = node.auth_server_handle();
    let client = auth.http_client();

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();

    // Block 1 on genesis.
    let mut p1 = AssembleL2BlockParams::empty(1);
    p1.timestamp = Some(now - 6);
    let block1: ExecutableL2Data = client.request("engine_assembleL2Block", (p1,)).await?;
    let block1_hash = block1.hash;
    let gas_limit = block1.gas_limit;
    let base_fee = block1.base_fee_per_gas;
    let _: MorphHeader = client.request("engine_newL2BlockV2", (block1,)).await?;

    // Block 2A imported via the SAFE path (parent = head = block 1) → 2A becomes the
    // canonical safe block.
    let safe_2a = SafeL2Data {
        number: 2,
        gas_limit,
        base_fee_per_gas: base_fee,
        timestamp: now - 4,
        transactions: vec![],
        parent_hash: Some(block1_hash),
    };
    let header_2a: MorphHeader = client.request("engine_newSafeL2Block", (safe_2a,)).await?;
    let block2a_hash = header_2a.hash_slow();
    let safe_after_2a = node.inner.provider.safe_block_hash()?;
    assert_eq!(
        safe_after_2a,
        Some(block2a_hash),
        "precondition: 2A must be recorded as safe before reorg test"
    );

    // Re-derive block 2B pinned to block 1, reorging 2A away. The forkchoice must not carry
    // the stale safe (2A): it is no longer canonical, so reth would return invalid_state.
    let safe_2b = SafeL2Data {
        number: 2,
        gas_limit,
        base_fee_per_gas: base_fee,
        timestamp: now - 2,
        transactions: vec![],
        parent_hash: Some(block1_hash),
    };
    let header_2b: MorphHeader = client.request("engine_newSafeL2Block", (safe_2b,)).await?;
    assert_ne!(
        header_2b.hash_slow(),
        block2a_hash,
        "2B must differ from 2A"
    );

    let head = node
        .inner
        .provider
        .sealed_header_by_number_or_tag(alloy_rpc_types_eth::BlockNumberOrTag::Latest)?
        .expect("head after safe reorg");
    assert_eq!(
        head.number(),
        2,
        "head stays at height 2 after the safe reorg"
    );
    assert_eq!(head.hash(), header_2b.hash_slow(), "head reorged onto 2B");
    assert_ne!(head.hash(), block2a_hash, "head reorged off 2A");

    Ok(())
}

/// `engine_assembleL2BlockV2` builds on an explicitly given parent hash (not the head).
///
/// V2 keys assembly on a parent hash rather than a block number, so the sequencer can
/// build on any parent — including one that is no longer the canonical head. Here a
/// second block 1' is assembled on genesis after block 1 is already canonical, then
/// imported as a reorg. V2 uses a single params object, matching the V1
/// `engine_assembleL2Block` style.
#[tokio::test(flavor = "multi_thread")]
async fn assemble_l2_block_v2_builds_on_explicit_parent() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, _wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();
    let auth = node.auth_server_handle();
    let client = auth.http_client();

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();

    let genesis = node
        .inner
        .provider
        .sealed_header_by_number_or_tag(alloy_rpc_types_eth::BlockNumberOrTag::Latest)?
        .expect("genesis header");
    let genesis_hash = genesis.hash();

    // Assemble + import block 1 on genesis.
    let block1: ExecutableL2Data = client
        .request(
            "engine_assembleL2BlockV2",
            (serde_json::json!({
                "parentHash": genesis_hash,
                "timestamp": format!("{:#x}", now - 6),
                "transactions": [],
            }),),
        )
        .await?;
    assert_eq!(block1.number, 1, "assembled block is at height 1");
    assert_eq!(
        block1.parent_hash, genesis_hash,
        "assembled block must build on the given parent"
    );
    let block1_hash = block1.hash;
    let _: MorphHeader = client.request("engine_newL2BlockV2", (block1,)).await?;

    // Assemble a sibling 1' on genesis (still a valid parent though no longer the head),
    // distinguished by timestamp, and import it as a reorg.
    let block1_prime: ExecutableL2Data = client
        .request(
            "engine_assembleL2BlockV2",
            (serde_json::json!({
                "parentHash": genesis_hash,
                "timestamp": format!("{:#x}", now - 3),
                "transactions": [],
            }),),
        )
        .await?;
    assert_eq!(block1_prime.parent_hash, genesis_hash);
    assert_eq!(block1_prime.number, 1);
    assert_ne!(
        block1_prime.hash, block1_hash,
        "sibling must differ from block 1"
    );
    let block1_prime_hash = block1_prime.hash;

    let _: MorphHeader = client
        .request("engine_newL2BlockV2", (block1_prime,))
        .await?;
    let head = node
        .inner
        .provider
        .sealed_header_by_number_or_tag(alloy_rpc_types_eth::BlockNumberOrTag::Latest)?
        .expect("head after sibling import");
    assert_eq!(head.number(), 1, "head stays at height 1 after reorg");
    assert_eq!(
        head.hash(),
        block1_prime_hash,
        "head must reorg onto the sibling assembled via V2"
    );

    Ok(())
}

/// `engine_assembleL2BlockV2` raises a timestamp behind the parent's, so the block imports on
/// every node.
///
/// The CL passes its wall-clock second, which falls behind the parent's timestamp when the
/// sequencer's clock steps back or HA leadership moves to a node whose clock is behind.
/// Unclamped, the sequencer would make such a block its head (it imports the payload it built
/// without re-validating the header) while followers reject it as `TimestampIsInPast`. From
/// Emerald on the block takes its parent's timestamp.
#[tokio::test(flavor = "multi_thread")]
async fn assemble_l2_block_v2_raises_timestamp_behind_parent() -> eyre::Result<()> {
    assert_assembled_timestamp_raised(HardforkSchedule::AllActive, 0).await
}

/// Before Emerald a block must be strictly later than its parent, so the timestamp is raised
/// to one second past the parent's.
#[tokio::test(flavor = "multi_thread")]
async fn assemble_l2_block_v2_raises_timestamp_past_parent_before_emerald() -> eyre::Result<()> {
    assert_assembled_timestamp_raised(HardforkSchedule::PreViridian, 1).await
}

/// Assembles block 2 with a timestamp five seconds behind block 1, then checks that it comes
/// back `min_gap` seconds after block 1 and becomes canonical on both the sequencer and a
/// follower.
async fn assert_assembled_timestamp_raised(
    schedule: HardforkSchedule,
    min_gap: u64,
) -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, _wallet) = TestNodeBuilder::new()
        .with_schedule(schedule)
        .with_num_nodes(2)
        .build()
        .await?;
    let follower = nodes.pop().expect("two nodes requested");
    let sequencer = nodes.pop().expect("two nodes requested");
    let client = sequencer.auth_server_handle().http_client();

    let genesis_hash = sequencer
        .inner
        .provider
        .sealed_header_by_number_or_tag(alloy_rpc_types_eth::BlockNumberOrTag::Latest)?
        .expect("genesis header")
        .hash();
    let block1_ts = head_timestamp(&sequencer)? + 10;
    let block1: ExecutableL2Data = client
        .request(
            "engine_assembleL2BlockV2",
            (serde_json::json!({
                "parentHash": genesis_hash,
                "timestamp": format!("{block1_ts:#x}"),
                "transactions": [],
            }),),
        )
        .await?;
    assert_eq!(
        block1.timestamp, block1_ts,
        "a timestamp after the parent's is kept"
    );
    import_l2_block(&sequencer, block1.clone()).await?;
    import_l2_block(&follower, block1.clone()).await?;

    // The sequencer's clock stepped back five seconds.
    let block2: ExecutableL2Data = client
        .request(
            "engine_assembleL2BlockV2",
            (serde_json::json!({
                "parentHash": block1.hash,
                "timestamp": format!("{:#x}", block1_ts - 5),
                "transactions": [],
            }),),
        )
        .await?;
    assert_eq!(block2.timestamp, block1_ts + min_gap);

    import_l2_block(&sequencer, block2.clone()).await?;
    import_l2_block(&follower, block2.clone()).await?;
    for node in [&sequencer, &follower] {
        let head = node
            .inner
            .provider
            .sealed_header_by_number_or_tag(alloy_rpc_types_eth::BlockNumberOrTag::Latest)?
            .expect("head header");
        assert_eq!(
            head.hash(),
            block2.hash,
            "block 2 is canonical on every node"
        );
    }

    Ok(())
}

/// `engine_validateL2Block` rejects a tampered block hash over authenticated RPC.
#[tokio::test(flavor = "multi_thread")]
async fn validate_l2_block_rejects_tampered_hash_over_rpc() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, _wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();

    let auth = node.auth_server_handle();
    let client = auth.http_client();
    let mut params = AssembleL2BlockParams::empty(1);
    params.timestamp = Some(1);

    let mut data: ExecutableL2Data = client.request("engine_assembleL2Block", (params,)).await?;
    data.hash = B256::from([0xFF; 32]);

    let response: GenericResponse = client.request("engine_validateL2Block", (data,)).await?;

    assert!(
        !response.success,
        "engine_validateL2Block should reject tampered block hashes"
    );

    Ok(())
}

/// A non-zero `prev_randao` must not change the built block hash on Morph L2.
#[tokio::test(flavor = "multi_thread")]
async fn payload_builder_hash_matches_block_hash_with_nonzero_prev_randao() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, _wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();

    let head = node
        .inner
        .provider
        .sealed_header_by_number_or_tag(alloy_rpc_types_eth::BlockNumberOrTag::Latest)?;
    let (head_hash, head_ts) = head
        .map(|h| (h.hash(), h.timestamp()))
        .unwrap_or((B256::ZERO, 0));

    let rpc_attrs = MorphPayloadAttributes {
        inner: PayloadAttributes {
            timestamp: head_ts + 1,
            prev_randao: B256::repeat_byte(0xAA),
            suggested_fee_recipient: Address::ZERO,
            withdrawals: Some(vec![]),
            parent_beacon_block_root: Some(B256::ZERO),
            slot_number: None,
            target_gas_limit: None,
        },
        transactions: Some(vec![]),
        no_tx_pool: false,
        gas_limit: None,
        base_fee_per_gas: None,
    };

    let payload_id = node
        .inner
        .payload_builder_handle
        .send_new_payload(BuildNewPayload {
            attributes: rpc_attrs,
            parent_hash: head_hash,
            resources: Default::default(),
        })
        .await?
        .map_err(|e| eyre::eyre!("payload build failed: {e}"))?;

    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let payload = loop {
        if tokio::time::Instant::now() > deadline {
            return Err(eyre::eyre!("timeout waiting for payload {payload_id:?}"));
        }
        match node
            .inner
            .payload_builder_handle
            .best_payload(payload_id)
            .await
        {
            Some(Ok(p)) => break p,
            Some(Err(e)) => return Err(eyre::eyre!("payload build error: {e}")),
            None => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
        }
    };

    assert_eq!(
        payload.block().header().mix_hash(),
        Some(B256::ZERO),
        "Morph blocks should always use a zero mix_hash"
    );
    assert_eq!(
        payload.block().hash(),
        payload.executable_data.hash,
        "ExecutableL2Data hash should match the built block hash"
    );

    Ok(())
}

/// Recast a sequencer-assembled block as the `SafeL2Data` that derivation would reconstruct
/// from an L1 batch: the same inputs, minus every execution output.
///
/// `parent_hash` is pinned so the follower reconstructs the block on the intended parent
/// rather than on whatever its current head happens to be.
fn safe_data_from(block: &ExecutableL2Data) -> SafeL2Data {
    SafeL2Data {
        number: block.number,
        gas_limit: block.gas_limit,
        base_fee_per_gas: block.base_fee_per_gas,
        timestamp: block.timestamp,
        transactions: block.transactions.clone(),
        parent_hash: Some(block.parent_hash),
    }
}

/// Hash of a raw encoded transaction.
fn tx_hash_of(raw: &alloy_primitives::Bytes) -> B256 {
    let mut raw = raw.as_ref();
    *morph_primitives::MorphTxEnvelope::decode_2718(&mut raw)
        .expect("raw transaction is decodable")
        .tx_hash()
}

/// Transaction hashes of an assembled block, in block order.
fn transaction_hashes_of(block: &ExecutableL2Data) -> Vec<B256> {
    block.transactions.iter().map(tx_hash_of).collect()
}

/// Regression test for #179: `engine_newSafeL2Block` must never pull from the local txpool.
///
/// A derivation follower's pool holds gossiped transactions that the sequencer committed to
/// *later* blocks. Before the fix, the safe path reused the sequencer assembly builder, which
/// unconditionally appended the best pool transactions, so an empty committed block absorbed
/// future transactions. The follower forked off the sequencer at that height and then stalled
/// when those transactions were supplied again at their real heights ("nonce too low").
///
/// `SafeL2Data` carries no expected block hash, so nothing downstream catches the divergence —
/// which is why the original failure surfaced 114 blocks past its cause.
///
/// Behavior contract:
/// - fault: the follower derives block 1 (empty) while its pool already holds the transactions
///   the sequencer committed to blocks 2 and 3;
/// - evidence: derived block 1 stays empty, blocks 2 and 3 accept their committed transactions
///   without a nonce error, and all three follower block hashes equal the sequencer's.
#[tokio::test(flavor = "multi_thread")]
async fn new_safe_l2_block_ignores_txpool() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().with_num_nodes(2).build().await?;
    let follower = nodes.pop().expect("two nodes requested");
    let sequencer = nodes.pop().expect("two nodes requested");

    let genesis_timestamp = head_timestamp(&sequencer)?;

    // Sequencer block 1: empty. This is the block the follower will later derive while its
    // pool is already primed with the transactions of blocks 2 and 3.
    let mut params = AssembleL2BlockParams::empty(1);
    params.timestamp = Some(genesis_timestamp + 1);
    let block1 = assemble_l2_block(&sequencer, params).await?;
    assert!(
        block1.transactions.is_empty(),
        "sequencer block 1 must be empty for this scenario"
    );
    import_l2_block(&sequencer, block1.clone()).await?;

    // Two transactions from the same sender, committed one per block. Sequential nonces are
    // what make a premature inclusion fatal later: replaying nonce 0 at its real height fails
    // with "nonce too low" once the follower has already consumed it.
    let tx_nonce0 = MorphTxBuilder::new(wallet.chain_id, wallet.inner.clone(), 0)
        .with_v1_token_fee(TEST_TOKEN_ID)
        .build_signed()?;
    let tx_nonce1 = MorphTxBuilder::new(wallet.chain_id, wallet.inner.clone(), 1)
        .with_v1_token_fee(TEST_TOKEN_ID)
        .build_signed()?;
    let tx_nonce0_hash = tx_hash_of(&tx_nonce0);
    let tx_nonce1_hash = tx_hash_of(&tx_nonce1);

    // Sequencer block 2 commits nonce 0. Each transaction is injected only when its own block
    // is about to be built, so block 2 cannot take both.
    sequencer.rpc.inject_tx(tx_nonce0.clone()).await?;
    let mut params = AssembleL2BlockParams::empty(2);
    params.timestamp = Some(genesis_timestamp + 2);
    let block2 = assemble_l2_block(&sequencer, params).await?;
    assert_eq!(
        transaction_hashes_of(&block2),
        vec![tx_nonce0_hash],
        "sequencer block 2 must contain exactly nonce 0"
    );
    import_l2_block(&sequencer, block2.clone()).await?;

    // Sequencer block 3 commits nonce 1.
    sequencer.rpc.inject_tx(tx_nonce1.clone()).await?;
    let mut params = AssembleL2BlockParams::empty(3);
    params.timestamp = Some(genesis_timestamp + 3);
    let block3 = assemble_l2_block(&sequencer, params).await?;
    assert_eq!(
        transaction_hashes_of(&block3),
        vec![tx_nonce1_hash],
        "sequencer block 3 must contain exactly nonce 1"
    );
    import_l2_block(&sequencer, block3.clone()).await?;

    // Preload the follower's pool with both committed transactions, standing in for the gossip
    // a real follower receives from the sequencer. Submitting directly keeps the precondition
    // deterministic instead of depending on P2P timing; gossip may already have delivered
    // them, so a duplicate rejection here is not a failure — `wait_until_pooled` is the
    // assertion that matters. The follower never imported blocks 1-3, so nothing has evicted
    // either transaction. This is the precondition that made the original bug fire.
    let _ = follower.rpc.inject_tx(tx_nonce0).await;
    let _ = follower.rpc.inject_tx(tx_nonce1).await;
    wait_until_pooled(&follower, tx_nonce0_hash).await?;
    wait_until_pooled(&follower, tx_nonce1_hash).await?;

    // Derive block 1 on the follower. The pool holds nonce 0 and nonce 1; a builder that reads
    // the pool would pack both here.
    let derived1: MorphHeader = follower
        .auth_server_handle()
        .http_client()
        .request("engine_newSafeL2Block", (safe_data_from(&block1),))
        .await?;

    assert!(
        canonical_block(&follower, 1)?.body.transactions.is_empty(),
        "derived block 1 must stay empty: the follower pool must not leak into a committed block"
    );
    assert_eq!(
        derived1.hash_slow(),
        block1.hash,
        "derived block 1 hash must match the sequencer's"
    );

    // Both transactions must still be replayable at their committed heights. Before the fix
    // this failed here with "nonce 0 too low", because block 1 had already consumed them.
    let derived2: MorphHeader = follower
        .auth_server_handle()
        .http_client()
        .request("engine_newSafeL2Block", (safe_data_from(&block2),))
        .await?;
    assert_eq!(
        derived2.hash_slow(),
        block2.hash,
        "derived block 2 hash must match the sequencer's"
    );
    assert_eq!(
        transaction_hashes(&canonical_block(&follower, 2)?),
        vec![tx_nonce0_hash],
        "derived block 2 must contain exactly the committed nonce 0"
    );

    let derived3: MorphHeader = follower
        .auth_server_handle()
        .http_client()
        .request("engine_newSafeL2Block", (safe_data_from(&block3),))
        .await?;
    assert_eq!(
        derived3.hash_slow(),
        block3.hash,
        "derived block 3 hash must match the sequencer's"
    );
    assert_eq!(
        transaction_hashes(&canonical_block(&follower, 3)?),
        vec![tx_nonce1_hash],
        "derived block 3 must contain exactly the committed nonce 1"
    );

    Ok(())
}

/// A derived block reproduces a mixed L1-message + L2 transaction list exactly.
///
/// This pins the `SafeL2Data.transactions` contract: it is the *complete ordered* transaction
/// list of the committed block, not an L1-message-only list. Before the txpool fix the two
/// readings were conflated — the field was documented as L1-messages-only while the pool
/// silently supplied the L2 half — so a mixed list was never exercised end to end.
///
/// It also guards the L1-before-L2 ordering check in `execute_supplied_transactions` against
/// inverting:
/// a check that rejected this legal ordering would break every derived block that carries both
/// kinds, which is the common case on a chain with bridge traffic.
#[tokio::test(flavor = "multi_thread")]
async fn new_safe_l2_block_executes_l1_messages_then_l2_transactions() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();

    let genesis_timestamp = head_timestamp(&node)?;

    let mut params = AssembleL2BlockParams::empty(1);
    params.timestamp = Some(genesis_timestamp + 1);
    let block1 = assemble_l2_block(&node, params).await?;
    let gas_limit = block1.gas_limit;
    import_l2_block(&node, block1).await?;

    // Block 1 was empty, so the next expected queue index is 0.
    let l1_msg = L1MessageBuilder::new(0).build_encoded();
    let l2_tx = MorphTxBuilder::new(wallet.chain_id, wallet.inner.clone(), 0)
        .with_v1_token_fee(TEST_TOKEN_ID)
        .build_signed()?;
    let l1_msg_hash = tx_hash_of(&l1_msg);
    let l2_tx_hash = tx_hash_of(&l2_tx);

    let safe = SafeL2Data {
        number: 2,
        gas_limit,
        base_fee_per_gas: None,
        timestamp: genesis_timestamp + 2,
        transactions: vec![l1_msg, l2_tx],
        parent_hash: None,
    };

    let header: MorphHeader = node
        .auth_server_handle()
        .http_client()
        .request("engine_newSafeL2Block", (safe,))
        .await?;
    assert_eq!(header.number(), 2);

    assert_eq!(
        transaction_hashes(&canonical_block(&node, 2)?),
        vec![l1_msg_hash, l2_tx_hash],
        "the derived block must contain exactly the supplied transactions, in the supplied order"
    );
    assert_eq!(
        header.next_l1_msg_index, 1,
        "the L1 message must advance next_l1_msg_index"
    );

    Ok(())
}

/// L1 messages reserve their full gas limit from the block gas pool.
///
/// Morph geth deducts an L1 message's full gas limit and deliberately does not return unused gas
/// to `GasPool`, even though the receipt and block header report only the gas actually consumed.
/// Accounting only the actual gas here would let a follower accept an L2 transaction that geth
/// rejects with `ErrGasLimitReached`.
#[tokio::test(flavor = "multi_thread")]
async fn new_safe_l2_block_applies_l1_message_gas_pool_semantics() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();

    let genesis_timestamp = head_timestamp(&node)?;
    let mut params = AssembleL2BlockParams::empty(1);
    params.timestamp = Some(genesis_timestamp + 1);
    let block1 = assemble_l2_block(&node, params).await?;
    let block_gas_limit = block1.gas_limit;
    import_l2_block(&node, block1).await?;
    let head_before = canonical_snapshot(&node)?;

    // The simple L1 call consumes far less than its limit, but geth leaves only 1,000,000 gas
    // available to later transactions. The L2 transaction therefore cannot fit despite the sum
    // of both transactions' actual execution gas being well below the block limit.
    let l1_msg = L1MessageBuilder::new(0)
        .with_gas_limit(
            block_gas_limit
                .checked_sub(1_000_000)
                .expect("test block gas limit exceeds reserved remainder"),
        )
        .build_encoded();
    let l2_tx = MorphTxBuilder::new(wallet.chain_id, wallet.inner.clone(), 0)
        .with_v1_token_fee(TEST_TOKEN_ID)
        .with_gas_limit(2_000_000)
        .build_signed()?;

    let safe = SafeL2Data {
        number: 2,
        gas_limit: block_gas_limit,
        base_fee_per_gas: None,
        timestamp: genesis_timestamp + 2,
        transactions: vec![l1_msg, l2_tx],
        parent_hash: None,
    };

    let result: Result<MorphHeader, _> = node
        .auth_server_handle()
        .http_client()
        .request("engine_newSafeL2Block", (safe,))
        .await;
    assert!(
        result.is_err(),
        "the L2 transaction must not use gas reserved by the preceding L1 message"
    );
    assert_eq!(
        canonical_snapshot(&node)?,
        head_before,
        "a gas-pool violation must leave the canonical chain untouched"
    );

    Ok(())
}

/// A derived block whose transactions exceed its gas limit must be rejected, not truncated.
///
/// Sequencer assembly stops packing when the next transaction does not fit and seals the block
/// with what already fits — correct when the builder chooses the contents. Derivation does not
/// choose: the transaction list is fixed by what was committed to L1. Truncating it there would
/// seal a *different* block, and since `SafeL2Data` carries no expected hash, nothing
/// downstream would notice. go-ethereum reaches the same outcome structurally, because
/// `NewSafeL2Block` executes the block via `BlockChain.ProcessBlock`, whose gas pool returns
/// `ErrGasLimitReached` and fails the whole block.
///
/// Behavior contract:
/// - fault: a `SafeL2Data` whose second transaction cannot fit the block gas limit;
/// - evidence: the call fails and the canonical head does not advance.
#[tokio::test(flavor = "multi_thread")]
async fn new_safe_l2_block_rejects_transactions_over_gas_limit() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();

    let genesis_timestamp = head_timestamp(&node)?;

    let mut params = AssembleL2BlockParams::empty(1);
    params.timestamp = Some(genesis_timestamp + 1);
    let block1 = assemble_l2_block(&node, params).await?;
    let block_gas_limit = block1.gas_limit;
    import_l2_block(&node, block1).await?;
    let head_before = canonical_snapshot(&node)?;

    // First transaction fits; the second one's limit equals the whole block gas limit, so the
    // pair cannot be executed under it.
    let fits = MorphTxBuilder::new(wallet.chain_id, wallet.inner.clone(), 0)
        .with_v1_token_fee(TEST_TOKEN_ID)
        .with_gas_limit(100_000)
        .build_signed()?;
    let overflows = MorphTxBuilder::new(wallet.chain_id, wallet.inner.clone(), 1)
        .with_v1_token_fee(TEST_TOKEN_ID)
        .with_gas_limit(block_gas_limit)
        .build_signed()?;

    let safe = SafeL2Data {
        number: 2,
        gas_limit: block_gas_limit,
        base_fee_per_gas: None,
        timestamp: genesis_timestamp + 2,
        transactions: vec![fits, overflows],
        parent_hash: None,
    };

    let result: Result<MorphHeader, _> = node
        .auth_server_handle()
        .http_client()
        .request("engine_newSafeL2Block", (safe,))
        .await;
    assert!(
        result.is_err(),
        "a derived block that cannot fit its committed transactions must be rejected, \
         not silently truncated"
    );

    assert_eq!(
        canonical_snapshot(&node)?,
        head_before,
        "a rejected safe block must leave the canonical chain untouched"
    );

    Ok(())
}

/// An assembled empty candidate leaves nothing behind in the engine tree.
///
/// The CL's fast tick assembles a candidate on the head and discards it when it carries
/// no transactions, without telling the EL. reth pre-inserts resolved payloads into the
/// engine tree (surfacing them as the pending block) and only prunes non-canonical tree
/// blocks below a finalized block, which a sequencer never receives. Empty candidates are
/// therefore not pre-inserted at all, while a candidate with a transaction still is, so
/// that its import stays a no-op.
#[tokio::test(flavor = "multi_thread")]
async fn empty_candidate_is_not_pre_inserted_into_engine_tree() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();

    let head = canonical_snapshot(&node)?;
    let timestamp = head_timestamp(&node)? + 1;

    // The discarded-candidate shape: assemble on the head and never import.
    let empty = assemble_l2_block_v2(
        &node,
        AssembleL2BlockV2Params {
            parent_hash: head.hash,
            transactions: vec![],
            timestamp: Some(timestamp),
        },
    )
    .await?;
    assert!(
        empty.transactions.is_empty(),
        "precondition: the candidate must be empty"
    );

    // The built-payload event reaches the tree asynchronously; give it ample time.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(
        node.inner.provider.pending_block_num_hash()?,
        None,
        "an empty candidate must not be pre-inserted as the pending block"
    );

    // A candidate with a transaction is still pre-inserted.
    let raw_tx = make_transfer_tx(wallet.chain_id, wallet.inner.clone(), 0).await;
    let tx_hash = node.rpc.inject_tx(raw_tx).await?;
    wait_until_pooled(&node, tx_hash).await?;
    let candidate = assemble_l2_block_v2(
        &node,
        AssembleL2BlockV2Params {
            parent_hash: head.hash,
            transactions: vec![],
            timestamp: Some(timestamp),
        },
    )
    .await?;
    assert_eq!(
        candidate.transactions.len(),
        1,
        "precondition: the candidate must carry the transfer"
    );

    let deadline = tokio::time::Instant::now() + LOCAL_POLL_BUDGET;
    loop {
        let pending = node.inner.provider.pending_block_num_hash()?;
        if pending.map(|p| p.hash) == Some(candidate.hash) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "a candidate with a transaction should be pre-inserted as the pending block, got {pending:?}"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }

    let header = import_l2_block(&node, candidate.clone()).await?;
    assert_eq!(header.hash_slow(), candidate.hash);
    assert_eq!(
        canonical_snapshot(&node)?.hash,
        candidate.hash,
        "the pre-inserted candidate should become the canonical head"
    );

    Ok(())
}

/// A committed empty block is executed on import after being omitted from the
/// tree's pre-inserted payloads.
#[tokio::test(flavor = "multi_thread")]
async fn empty_block_is_imported_without_execution_artifacts() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, _wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();

    let mut params = AssembleL2BlockParams::empty(1);
    params.timestamp = Some(10);
    let block1 = assemble_l2_block(&node, params).await?;
    import_l2_block(&node, block1.clone()).await?;
    let empty = assemble_l2_block_v2(
        &node,
        AssembleL2BlockV2Params {
            parent_hash: block1.hash,
            transactions: vec![],
            timestamp: Some(11),
        },
    )
    .await?;
    assert!(empty.transactions.is_empty());

    // The built-payload event is asynchronous. An empty payload must remain absent
    // from the pending tree before import, then take the normal import path.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(node.inner.provider.pending_block_num_hash()?, None);

    let imported = import_l2_block(&node, empty.clone()).await?;
    assert_eq!(imported.hash_slow(), empty.hash);
    assert_eq!(
        canonical_snapshot(&node)?.hash,
        empty.hash,
        "the empty block must become canonical through normal import"
    );

    Ok(())
}

/// M-M10: `engine_setBlockTags` must:
/// 1. Reject non-canonical (orphaned) block hashes;
/// 2. Enforce `effective_finalized <= effective_safe <= canonical_head` across partial updates;
/// 3. Preserve the cached L1 finalized hash when `finalized_block_hash == B256::ZERO`;
/// 4. Persist updated `safe` and `finalized` tags to MDBX via the engine FCU pipeline.
#[tokio::test(flavor = "multi_thread")]
async fn set_block_tags_persists_to_mdbx_enforces_ordering_canonicality_and_preserves_zero_hash()
-> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, _wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();
    let client = node.auth_server_handle().http_client();

    let base_ts = head_timestamp(&node)?;

    // Block 1 (canonical ancestor).
    let b1 = assemble_l2_block(
        &node,
        AssembleL2BlockParams {
            number: 1,
            transactions: vec![],
            timestamp: Some(base_ts + 1),
        },
    )
    .await?;
    import_l2_block(&node, b1.clone()).await?;

    // Import an orphaned sibling block at height 2, then reorg onto the canonical branch.
    let orphan_2 = assemble_l2_block_v2(
        &node,
        AssembleL2BlockV2Params {
            parent_hash: b1.hash,
            transactions: vec![],
            timestamp: Some(base_ts + 2),
        },
    )
    .await?;
    import_l2_block(&node, orphan_2.clone()).await?;

    let canon_2 = assemble_l2_block_v2(
        &node,
        AssembleL2BlockV2Params {
            parent_hash: b1.hash,
            transactions: vec![],
            timestamp: Some(base_ts + 3),
        },
    )
    .await?;
    assert_ne!(canon_2.hash, orphan_2.hash);
    import_l2_block(&node, canon_2.clone()).await?;

    let canon_3 = assemble_l2_block_v2(
        &node,
        AssembleL2BlockV2Params {
            parent_hash: canon_2.hash,
            transactions: vec![],
            timestamp: Some(base_ts + 4),
        },
    )
    .await?;
    import_l2_block(&node, canon_3.clone()).await?;

    let canon_4 = assemble_l2_block_v2(
        &node,
        AssembleL2BlockV2Params {
            parent_hash: canon_3.hash,
            transactions: vec![],
            timestamp: Some(base_ts + 5),
        },
    )
    .await?;
    import_l2_block(&node, canon_4.clone()).await?;

    // 1. Orphaned hash must be rejected as non-canonical (or not found).
    let orphan_err = client
        .request::<(), _>("engine_setBlockTags", (orphan_2.hash, B256::ZERO))
        .await
        .expect_err("orphaned block hash must be rejected by engine_setBlockTags")
        .to_string();
    assert!(
        orphan_err.contains("not canonical") || orphan_err.contains("not found"),
        "unexpected orphan rejection error: {orphan_err}"
    );

    // 2. Set safe = 2, finalized = 1.
    client
        .request::<(), _>("engine_setBlockTags", (canon_2.hash, b1.hash))
        .await?;
    assert_eq!(node.inner.provider.safe_block_hash()?, Some(canon_2.hash));
    assert_eq!(node.inner.provider.finalized_block_hash()?, Some(b1.hash));

    // Partial update: finalized = 3 > existing safe = 2 must fail.
    let fin_gt_safe = client
        .request::<(), _>("engine_setBlockTags", (B256::ZERO, canon_3.hash))
        .await
        .expect_err("finalized > existing safe must fail")
        .to_string();
    assert!(
        fin_gt_safe.contains("finalized block number 3 exceeds safe block number 2"),
        "unexpected partial finalized > safe error: {fin_gt_safe}"
    );

    // Advance safe = 3, finalized = 2.
    client
        .request::<(), _>("engine_setBlockTags", (canon_3.hash, canon_2.hash))
        .await?;
    assert_eq!(node.inner.provider.safe_block_hash()?, Some(canon_3.hash));
    assert_eq!(
        node.inner.provider.finalized_block_hash()?,
        Some(canon_2.hash)
    );

    // Partial update: safe = 1 < existing finalized = 2 must fail.
    let safe_lt_fin = client
        .request::<(), _>("engine_setBlockTags", (b1.hash, B256::ZERO))
        .await
        .expect_err("safe < existing finalized must fail")
        .to_string();
    assert!(
        safe_lt_fin.contains("finalized block number 2 exceeds safe block number 1"),
        "unexpected partial safe < finalized error: {safe_lt_fin}"
    );

    // 3. Safe-only update (finalized == B256::ZERO) must advance safe to 4 while
    //    preserving finalized = 2 in both provider state and cached L1 finalized tracker.
    client
        .request::<(), _>("engine_setBlockTags", (canon_4.hash, B256::ZERO))
        .await?;
    assert_eq!(node.inner.provider.safe_block_hash()?, Some(canon_4.hash));
    assert_eq!(
        node.inner.provider.finalized_block_hash()?,
        Some(canon_2.hash)
    );

    // 4. Advance additional blocks past reth's default persistence threshold (50) and
    //    memory buffer target (5) so block 4 is flushed to disk together with the queued
    //    safe=4 and finalized=2 MDBX checkpoints.
    let mut parent_hash = canon_4.hash;
    for offset in 6..=56u64 {
        let next = assemble_l2_block_v2(
            &node,
            AssembleL2BlockV2Params {
                parent_hash,
                transactions: vec![],
                timestamp: Some(base_ts + offset),
            },
        )
        .await?;
        parent_hash = next.hash;
        import_l2_block(&node, next).await?;
    }

    assert_eq!(
        node.inner.provider.finalized_block_hash()?,
        Some(canon_2.hash),
        "cached L1 finalized hash must be preserved across subsequent imports"
    );

    let deadline = tokio::time::Instant::now() + LOCAL_POLL_BUDGET;
    loop {
        let db = node.inner.provider.database_provider_ro()?;
        let db_finalized = db.last_finalized_block_number()?;
        let db_safe = db.last_safe_block_number()?;
        if db_finalized == Some(2) && db_safe == Some(4) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected MDBX safe=Some(4) and finalized=Some(2), got safe={db_safe:?} finalized={db_finalized:?}"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }

    Ok(())
}

/// M-M11: Concurrent `engine_assembleL2BlockV2` calls with identical inputs must serialize
/// cleanly instead of colliding on deterministic `PayloadId` in `PayloadBuilderService`.
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_identical_assemble_l2_block_v2_calls_do_not_collide() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();

    let raw_tx = make_transfer_tx(wallet.chain_id, wallet.inner.clone(), wallet.inner_nonce).await;
    let tx_hash = node.rpc.inject_tx(raw_tx).await?;
    wait_until_pooled(&node, tx_hash).await?;

    let head = canonical_snapshot(&node)?;
    let ts = head_timestamp(&node)? + 1;

    let calls = (0..8).map(|_| {
        assemble_l2_block_v2(
            &node,
            AssembleL2BlockV2Params {
                parent_hash: head.hash,
                transactions: vec![],
                timestamp: Some(ts),
            },
        )
    });

    let results = futures::future::try_join_all(calls).await?;
    assert_eq!(results.len(), 8);
    for block in results {
        assert_eq!(block.parent_hash, head.hash);
        assert_eq!(block.number, head.number + 1);
        assert_eq!(block.transactions.len(), 1);
    }

    Ok(())
}

/// M-H10: `engine_newSafeL2Block` must reject a supplied MorphTx V2 before Celadon
/// activates, even when Prague is active (Jade) and the authorization list is empty.
#[tokio::test(flavor = "multi_thread")]
async fn new_safe_l2_block_rejects_v2_morph_tx_before_celadon() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = TestNodeBuilder::new()
        .with_schedule(HardforkSchedule::PreCeladon)
        .build()
        .await?;
    let node = nodes.pop().unwrap();

    let v2_tx = MorphTxBuilder::new(wallet.chain_id, wallet.inner.clone(), wallet.inner_nonce)
        .with_v2_eth_fee()
        .build_signed()?;

    let head = canonical_snapshot(&node)?;
    let safe_data = SafeL2Data {
        number: 1,
        gas_limit: 30_000_000,
        base_fee_per_gas: Some(1_000_000),
        timestamp: head_timestamp(&node)? + 1,
        transactions: vec![v2_tx],
        parent_hash: Some(head.hash),
    };

    let client = node.auth_server_handle().http_client();
    let err = client
        .request::<MorphHeader, _>("engine_newSafeL2Block", (safe_data,))
        .await
        .expect_err("pre-Celadon newSafeL2Block must reject supplied MorphTx V2")
        .to_string();
    assert!(
        err.contains("celadon") || err.contains("failed to get built payload"),
        "unexpected pre-Celadon MorphTx V2 error: {err}"
    );
    assert_eq!(canonical_snapshot(&node)?, head);

    Ok(())
}

/// `engine_newSafeL2Block` must exempt `VerifyHeader` rules (`TimestampIsInFuture`,
/// `TimestampIsInPast`, 1/1024 `GasLimit` bound, and `BaseFeeOverLimit`) and the local
/// per-block DA byte cap (`max_tx_payload_bytes_per_block`) across empty, non-empty, and
/// derivation-reorg blocks, matching morph-geth's `NewSafeL2Block` (`safe = true`).
#[tokio::test(flavor = "multi_thread")]
async fn new_safe_l2_block_exempts_header_bounds_and_da_size_limit() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    // Set a tiny 128-byte consensus payload cap so any 256-byte L2 calldata tx would fail
    // `MorphConsensus::validate_block_pre_execution` unless `Safe` mode exempts it.
    let (mut nodes, wallet) = TestNodeBuilder::new()
        .with_genesis_max_tx_payload_bytes(128)
        .build()
        .await?;
    let node = nodes.pop().unwrap();
    let client = node.auth_server_handle().http_client();

    let genesis = canonical_snapshot(&node)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    // 1. Empty safe block (skips `InsertExecutedBlock`, goes through `new_payload -> validate_payload`):
    //    - timestamp 120s in the future,
    //    - gas_limit = 60_000_000 (2x genesis 30_000_000, > 1/1024 bound),
    //    - base_fee = 15 Gwei (> 10 Gwei `MORPH_MAXIMUM_BASE_FEE`).
    let high_base_fee = 15_000_000_000u128;
    let safe_block1 = SafeL2Data {
        number: 1,
        gas_limit: 60_000_000,
        base_fee_per_gas: Some(high_base_fee),
        timestamp: now + 120,
        transactions: vec![],
        parent_hash: Some(genesis.hash),
    };
    let h1: MorphHeader = client
        .request("engine_newSafeL2Block", (safe_block1,))
        .await?;
    let h1_hash = h1.hash_slow();
    assert_eq!(canonical_snapshot(&node)?.hash, h1_hash);
    assert_eq!(canonical_snapshot(&node)?.safe_hash, Some(h1_hash));

    // 2. Non-empty safe block (goes through `on_inserted_executed_block`) with oversized L2 calldata
    //    (> 128-byte genesis DA limit), another 2x gas_limit jump, high base_fee, and future timestamp.
    let oversized_tx0 = MorphTxBuilder::new(wallet.chain_id, wallet.inner.clone(), 0)
        .with_v1_eth_fee()
        .with_to(Address::with_last_byte(0x42))
        .with_data(vec![0xab; 256])
        .with_fees(25_000_000_000, 1_000_000_000)
        .with_gas_limit(100_000)
        .build_signed()?;
    let safe_block2 = SafeL2Data {
        number: 2,
        gas_limit: 120_000_000,
        base_fee_per_gas: Some(high_base_fee),
        timestamp: now + 240,
        transactions: vec![oversized_tx0.clone()],
        parent_hash: Some(h1_hash),
    };
    let h2: MorphHeader = client
        .request("engine_newSafeL2Block", (safe_block2,))
        .await?;
    assert_eq!(canonical_snapshot(&node)?.hash, h2.hash_slow());

    // 3. Safe derivation reorg at `number <= canonical_head` (skips `InsertExecutedBlock` even
    //    though non-empty!) with `timestamp < parent.timestamp`, sharp gas_limit drop, and
    //    oversized L2 payload.
    let safe_block2_reorg = SafeL2Data {
        number: 2,
        gas_limit: 20_000_000,
        base_fee_per_gas: Some(high_base_fee),
        timestamp: now + 115,
        transactions: vec![oversized_tx0],
        parent_hash: Some(h1_hash),
    };
    let h2_reorg: MorphHeader = client
        .request("engine_newSafeL2Block", (safe_block2_reorg,))
        .await?;
    let h2_reorg_hash = h2_reorg.hash_slow();
    assert_ne!(h2_reorg_hash, h2.hash_slow());
    assert_eq!(canonical_snapshot(&node)?.hash, h2_reorg_hash);
    assert_eq!(canonical_snapshot(&node)?.safe_hash, Some(h2_reorg_hash));

    Ok(())
}

/// Verifies both fixes to `validate_next_l1_message_index`:
/// 1. Pre-Jade blocks with NO L1 messages and `next_l1_message_index < parent.next_l1_msg_index`
///    are accepted (live and `AlreadySeen`), while Pre-Jade blocks WITH L1 messages still reject
///    `next_l1_message_index < last_queue_index + 1`.
/// 2. Unpersisted in-memory `tree_state` parents (`provider.sealed_header_by_hash(parent) == None`)
///    are resolved via `TreeHeaderCache` so tampered `next_l1_message_index` on an `AlreadySeen`
///    child is rejected.
#[tokio::test(flavor = "multi_thread")]
async fn validate_next_l1_msg_index_pre_jade_empty_l1_and_unpersisted_tree_parent()
-> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    use reth_provider::HeaderProvider;

    // --- Part 1: Pre-Jade empty-L1-message block with decreased `next_l1_message_index` ---
    let (mut pre_jade_nodes, _wallet) = TestNodeBuilder::new()
        .with_schedule(HardforkSchedule::PreJade)
        .build()
        .await?;
    let pre_jade = pre_jade_nodes.pop().unwrap();
    let pre_client = pre_jade.auth_server_handle().http_client();

    let genesis = canonical_snapshot(&pre_jade)?;
    let b1 = assemble_l2_block_v2(
        &pre_jade,
        AssembleL2BlockV2Params {
            parent_hash: genesis.hash,
            transactions: L1MessageBuilder::build_sequential(0, 2),
            timestamp: Some(1),
        },
    )
    .await?;
    assert_eq!(b1.next_l1_message_index, 2);
    import_l2_block(&pre_jade, b1.clone()).await?;

    // Build Block 2 with NO L1 messages, then set `next_l1_message_index = 0` (< parent's 2).
    let mut b2_no_l1 = assemble_l2_block_v2(
        &pre_jade,
        AssembleL2BlockV2Params {
            parent_hash: b1.hash,
            transactions: vec![],
            timestamp: Some(2),
        },
    )
    .await?;
    b2_no_l1.next_l1_message_index = 0;

    let v_res: GenericResponse = pre_client
        .request("engine_validateL2Block", (b2_no_l1.clone(),))
        .await?;
    assert!(
        v_res.success,
        "pre-Jade block without L1 messages must allow next_l1_message_index < parent"
    );
    // AlreadySeen re-validation of the same Pre-Jade block (before FCU advances head) must also succeed.
    let v_seen: GenericResponse = pre_client
        .request("engine_validateL2Block", (b2_no_l1.clone(),))
        .await?;
    assert!(v_seen.success);

    // Pre-Jade block on `b1` WITH L1 messages `[2, 3]` (`expected >= 4`) and `actual = 1` MUST
    // fail both `validateL2Block` and `newL2BlockV2`.
    let mut b2_with_l1 = assemble_l2_block_v2(
        &pre_jade,
        AssembleL2BlockV2Params {
            parent_hash: b1.hash,
            transactions: L1MessageBuilder::build_sequential(2, 2),
            timestamp: Some(3),
        },
    )
    .await?;
    b2_with_l1.next_l1_message_index = 1;
    let bad_with_l1: GenericResponse = pre_client
        .request("engine_validateL2Block", (b2_with_l1.clone(),))
        .await?;
    assert!(!bad_with_l1.success);
    assert!(import_l2_block(&pre_jade, b2_with_l1).await.is_err());

    let imported_b2 = import_l2_block(&pre_jade, b2_no_l1).await?;
    assert_eq!(imported_b2.next_l1_msg_index, 0);

    // --- Part 2: Post-Jade unpersisted `tree_state` parent lookup via `TreeHeaderCache` ---
    let (mut nodes, wallet) = TestNodeBuilder::new().with_num_nodes(2).build().await?;
    let follower = nodes.pop().expect("two nodes requested");
    let sequencer = nodes.pop().expect("two nodes requested");

    let seq_genesis = canonical_snapshot(&sequencer)?;
    // Advance `follower` onto canonical chain `Genesis -> a1 -> a2` so side-branch `parent_p`
    // (height 1) will stay non-canonical in `tree_state` (`provider.sealed_header_by_hash == None`).
    let a1 = assemble_l2_block_v2(
        &follower,
        AssembleL2BlockV2Params {
            parent_hash: seq_genesis.hash,
            transactions: vec![],
            timestamp: Some(10),
        },
    )
    .await?;
    import_l2_block(&follower, a1.clone()).await?;
    let a2 = assemble_l2_block_v2(
        &follower,
        AssembleL2BlockV2Params {
            parent_hash: a1.hash,
            transactions: vec![],
            timestamp: Some(11),
        },
    )
    .await?;
    import_l2_block(&follower, a2).await?;

    // Build side branch `Genesis -> parent_p (L1 msgs [0, 1]) -> child_c (tx0, non-empty)` on `sequencer`.
    let parent_p = assemble_l2_block_v2(
        &sequencer,
        AssembleL2BlockV2Params {
            parent_hash: seq_genesis.hash,
            transactions: L1MessageBuilder::build_sequential(0, 2),
            timestamp: Some(1),
        },
    )
    .await?;
    assert_eq!(parent_p.next_l1_message_index, 2);
    import_l2_block(&sequencer, parent_p.clone()).await?;

    let raw_tx0 = make_transfer_tx(wallet.chain_id, wallet.inner.clone(), 0).await;
    let tx0_hash = sequencer.rpc.inject_tx(raw_tx0).await?;
    wait_until_pooled(&sequencer, tx0_hash).await?;
    let child_c = assemble_l2_block_v2(
        &sequencer,
        AssembleL2BlockV2Params {
            parent_hash: parent_p.hash,
            transactions: vec![],
            timestamp: Some(2),
        },
    )
    .await?;
    assert_eq!(child_c.next_l1_message_index, 2);

    // Insert `parent_p` and `child_c` into `follower`'s `tree_state` via `beacon_engine_handle.new_payload`
    // WITHOUT FCU, so `parent_p` resides ONLY in `tree_state` (not in `CanonicalInMemoryState` or MDBX)
    // and `child_c` is armed as `AlreadySeen` in `follower`'s `tree_state`.
    let decode_sealed =
        |data: &ExecutableL2Data| -> eyre::Result<morph_payload_types::MorphExecutionData> {
            use alloy_consensus::proofs;
            use reth_primitives_traits::SealedBlock;
            let txs = data
                .transactions
                .iter()
                .map(|raw| {
                    let mut slice = raw.as_ref();
                    Ok(morph_primitives::MorphTxEnvelope::decode_2718(&mut slice)?)
                })
                .collect::<eyre::Result<Vec<_>>>()?;
            let header = MorphHeader {
                inner: alloy_consensus::Header {
                    parent_hash: data.parent_hash,
                    beneficiary: data.miner,
                    state_root: data.state_root,
                    transactions_root: proofs::calculate_transaction_root(&txs),
                    receipts_root: data.receipts_root,
                    logs_bloom: alloy_primitives::Bloom::from_slice(&data.logs_bloom),
                    number: data.number,
                    gas_limit: data.gas_limit,
                    gas_used: data.gas_used,
                    timestamp: data.timestamp,
                    base_fee_per_gas: data.base_fee_per_gas.map(|f| f as u64),
                    ..Default::default()
                },
                next_l1_msg_index: data.next_l1_message_index,
            };
            let sealed = SealedBlock::seal_slow(morph_primitives::Block::new(
                header,
                morph_primitives::BlockBody {
                    transactions: txs,
                    ommers: vec![],
                    withdrawals: None,
                },
            ));
            assert_eq!(sealed.hash(), data.hash);
            Ok(MorphPayloadTypes::block_to_payload(sealed, None))
        };

    let p_status = follower
        .inner
        .add_ons_handle
        .beacon_engine_handle
        .new_payload(decode_sealed(&parent_p)?)
        .await?;
    assert!(p_status.is_valid());
    assert!(
        follower
            .inner
            .provider
            .sealed_header_by_hash(parent_p.hash)?
            .is_none(),
        "precondition: parent_p must reside only in tree_state, not in provider/MDBX"
    );

    let c_status = follower
        .inner
        .add_ons_handle
        .beacon_engine_handle
        .new_payload(decode_sealed(&child_c)?)
        .await?;
    assert!(c_status.is_valid());

    // `child_c` is now `AlreadySeen` in `follower`'s `tree_state`, and its parent `parent_p`
    // is only in `tree_state`: tampering `next_l1_message_index` on `new_payload` MUST fail
    // via `convert_payload_to_block` without poisoning `invalid_headers`!
    let mut child_c_tampered = child_c.clone();
    child_c_tampered.next_l1_message_index = 99;
    let tampered_status = follower
        .inner
        .add_ons_handle
        .beacon_engine_handle
        .new_payload(decode_sealed(&child_c_tampered)?)
        .await?;
    assert!(
        tampered_status.is_invalid(),
        "new_payload must reject tampered next_l1_message_index with tree_state parent: {tampered_status:?}"
    );
    assert!(
        format!("{tampered_status:?}").contains("invalid block.NextL1MsgIndex"),
        "unexpected validation error: {tampered_status:?}"
    );

    // Honest `child_c` must still be valid (`invalid_headers` not poisoned).
    let honest_status = follower
        .inner
        .add_ons_handle
        .beacon_engine_handle
        .new_payload(decode_sealed(&child_c)?)
        .await?;
    assert!(
        honest_status.is_valid(),
        "honest AlreadySeen child_c must remain valid: {honest_status:?}"
    );

    Ok(())
}

/// `[MR-14]` When `engine_newL2BlockV2` reorganizes past an existing `safe` block so that
/// the old `safe` block is no longer on the canonical chain, the orphaned `safe` tag must be
/// rewound to the current `finalized` block (or genesis when no block is finalized yet) rather
/// than pointing `"safe"` RPC queries at the abandoned fork.
#[tokio::test(flavor = "multi_thread")]
async fn new_l2_block_v2_reorg_rewinds_orphaned_safe_tag() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, _wallet) = TestNodeBuilder::new().build().await?;
    let node = nodes.pop().unwrap();
    let auth = node.auth_server_handle().http_client();
    let rpc = node
        .rpc_client()
        .ok_or_else(|| eyre::eyre!("HTTP RPC client not available"))?;

    let genesis = canonical_snapshot(&node)?;

    // 1. Before any finalized block exists: build Genesis -> a1 (safe) -> a2 (safe), then
    //    reorg onto Genesis -> b1 via `engine_newL2BlockV2`. `safe` must rewind to Genesis.
    let a1 = assemble_l2_block_v2(
        &node,
        AssembleL2BlockV2Params {
            parent_hash: genesis.hash,
            transactions: vec![],
            timestamp: Some(10),
        },
    )
    .await?;
    import_l2_block(&node, a1.clone()).await?;
    let a2 = assemble_l2_block_v2(
        &node,
        AssembleL2BlockV2Params {
            parent_hash: a1.hash,
            transactions: vec![],
            timestamp: Some(11),
        },
    )
    .await?;
    import_l2_block(&node, a2.clone()).await?;
    auth.request::<(), _>("engine_setBlockTags", (a2.hash, B256::ZERO))
        .await?;
    assert_eq!(canonical_snapshot(&node)?.safe_hash, Some(a2.hash));

    let b1 = assemble_l2_block_v2(
        &node,
        AssembleL2BlockV2Params {
            parent_hash: genesis.hash,
            transactions: vec![],
            timestamp: Some(20),
        },
    )
    .await?;
    let imported_b1: MorphHeader = auth.request("engine_newL2BlockV2", (b1.clone(),)).await?;
    assert_eq!(imported_b1.hash_slow(), b1.hash);
    assert_eq!(
        canonical_snapshot(&node)?.safe_hash,
        Some(genesis.hash),
        "orphaned safe tag without finalized block must rewind to genesis"
    );
    let safe_rpc_block: serde_json::Value =
        rpc.request("eth_getBlockByNumber", ("safe", false)).await?;
    assert_eq!(
        safe_rpc_block["hash"].as_str(),
        Some(genesis.hash.to_string().as_str())
    );

    // 2. With finalized = b1: advance b1 -> b2 (safe), then reorg onto b1 -> c2 via
    //    `engine_newL2BlockV2`. `safe` must rewind to finalized `b1` (never stay on `b2`).
    let b2 = assemble_l2_block_v2(
        &node,
        AssembleL2BlockV2Params {
            parent_hash: b1.hash,
            transactions: vec![],
            timestamp: Some(21),
        },
    )
    .await?;
    import_l2_block(&node, b2.clone()).await?;
    auth.request::<(), _>("engine_setBlockTags", (b2.hash, b1.hash))
        .await?;
    assert_eq!(canonical_snapshot(&node)?.safe_hash, Some(b2.hash));
    assert_eq!(node.inner.provider.finalized_block_hash()?, Some(b1.hash));

    let c2 = assemble_l2_block_v2(
        &node,
        AssembleL2BlockV2Params {
            parent_hash: b1.hash,
            transactions: vec![],
            timestamp: Some(30),
        },
    )
    .await?;
    let imported_c2: MorphHeader = auth.request("engine_newL2BlockV2", (c2.clone(),)).await?;
    assert_eq!(imported_c2.hash_slow(), c2.hash);
    assert_eq!(
        canonical_snapshot(&node)?.safe_hash,
        Some(b1.hash),
        "orphaned safe tag must rewind to finalized block b1"
    );
    let safe_rpc_block2: serde_json::Value =
        rpc.request("eth_getBlockByNumber", ("safe", false)).await?;
    assert_eq!(
        safe_rpc_block2["hash"].as_str(),
        Some(b1.hash.to_string().as_str())
    );

    Ok(())
}
