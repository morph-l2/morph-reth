//! P2P network E2E tests.

use alloy_rlp::Encodable;
use futures::{SinkExt, StreamExt};
use morph_node::test_utils::{MorphTestNode, TestNodeBuilder, make_transfer_tx, wallet_at_index};
use reth_chainspec::{EthChainSpec, Hardforks, Head};
use reth_ecies::stream::ECIESStream;
use reth_eth_wire::{
    EthMessage, EthMessageID, EthNetworkPrimitives, GetBlockAccessLists, HelloMessageWithProtocols,
    P2PStream, ProtocolMessage, UnauthedEthStream, UnauthedP2PStream, UnifiedStatus,
    message::RequestPair,
};
use reth_network::{NetworkInfo, Peers, config::rng_secret_key, types::EthVersion};
use reth_network_peers::pk2id;
use reth_provider::BlockNumReader;
use reth_transaction_pool::TransactionPool;
use tokio::net::TcpStream;

use super::helpers::{NETWORK_POLL_BUDGET, POLL_INTERVAL, assemble_l2_block, import_l2_block};
use morph_payload_types::AssembleL2BlockParams;

/// A transaction a peer already holds when the session opens reaches a node that has not
/// imported a block yet.
///
/// Peers announce their pool only once, when the session opens. If the node dropped that
/// announcement until its first block, a sequencer restarting while RPC nodes hold pending
/// transactions would never receive them.
#[tokio::test(flavor = "multi_thread")]
async fn peer_pool_reaches_node_before_first_block() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    // Built separately so they are not connected until the transaction is pending.
    // Match production CLI defaults (`startup_sync_state_idle = false`) so the test
    // exercises `MorphNetworkBuilder`'s start-up sync toggle rather than the E2E
    // harness's `startup_sync_state_idle = true` shortcut.
    let (mut sequencers, wallet) = TestNodeBuilder::new()
        .with_startup_sync_state_idle(false)
        .build()
        .await?;
    let (mut rpcs, _) = TestNodeBuilder::new().build().await?;
    let mut sequencer = sequencers.pop().unwrap();
    let mut rpc = rpcs.pop().unwrap();

    let tx = make_transfer_tx(wallet.chain_id, wallet_at_index(1, wallet.chain_id), 0).await;
    let tx_hash = rpc.rpc.inject_tx(tx).await?;

    assert!(
        sequencer.inner.network.is_syncing(),
        "the node must still be in its start-up sync state"
    );
    sequencer.connect(&mut rpc).await;

    let deadline = tokio::time::Instant::now() + NETWORK_POLL_BUDGET;
    while !sequencer.inner.pool.contains(&tx_hash) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the peer's pending transaction never reached the node"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    assert_eq!(sequencer.inner.provider.best_block_number()?, 0);

    Ok(())
}

/// Nodes do not offer `eth/71` to each other, the version that only adds the exchange of block
/// access lists, and settle on `eth/70`.
#[tokio::test(flavor = "multi_thread")]
async fn peers_do_not_exchange_block_access_lists() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (nodes, _) = TestNodeBuilder::new().with_num_nodes(2).build().await?;

    for node in &nodes {
        let deadline = tokio::time::Instant::now() + NETWORK_POLL_BUDGET;
        let peers = loop {
            let peers = node.inner.network.get_all_peers().await?;
            if !peers.is_empty() {
                break peers;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the nodes never connected"
            );
            tokio::time::sleep(POLL_INTERVAL).await;
        };

        for peer in peers {
            assert_eq!(peer.eth_version, EthVersion::Eth70);
            let offered: Vec<_> = peer
                .capabilities
                .capabilities()
                .iter()
                .map(ToString::to_string)
                .collect();
            assert!(offered.contains(&"eth/70".to_owned()), "{offered:?}");
            assert!(!offered.contains(&"eth/71".to_owned()), "{offered:?}");
        }
    }

    Ok(())
}

/// Opens a session with `node` as a client that speaks `eth/71` as well, up to and including
/// the `eth` handshake. Returns what the node offered, the version the two settled on, and the
/// stream of `eth` messages.
async fn raw_session(
    node: &MorphTestNode,
) -> eyre::Result<(Vec<String>, EthVersion, P2PStream<ECIESStream<TcpStream>>)> {
    let key = rng_secret_key();
    let tcp = TcpStream::connect(node.inner.network.local_addr()).await?;
    let ecies = ECIESStream::connect(tcp, key, *node.inner.network.peer_id()).await?;
    let hello = HelloMessageWithProtocols::builder(pk2id(&key.public_key()))
        .protocols([EthVersion::Eth71, EthVersion::Eth70, EthVersion::Eth69].map(Into::into))
        .build();
    let (p2p, their_hello) = UnauthedP2PStream::new(ecies).handshake(hello).await?;
    let offered = their_hello
        .capabilities
        .iter()
        .map(ToString::to_string)
        .collect();
    let version = p2p.shared_capabilities().eth_version()?;

    let spec = node.inner.chain_spec();
    let head = Head {
        hash: spec.genesis_hash(),
        timestamp: spec.genesis().timestamp,
        ..Default::default()
    };
    let mut status = UnifiedStatus::spec_builder(&*spec, &head);
    status.set_eth_version(version);
    let (eth, _) = UnauthedEthStream::new(p2p)
        .handshake::<EthNetworkPrimitives>(status, spec.fork_filter(head))
        .await?;
    Ok((offered, version, eth.into_inner()))
}

/// A peer that speaks `eth/71` is given `eth/70`. If it asks for a block access list all the
/// same, the node ends the session instead of answering: the request is not a message of the
/// version the session runs.
#[tokio::test(flavor = "multi_thread")]
async fn peer_asking_for_a_block_access_list_is_dropped() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (nodes, _) = TestNodeBuilder::new().build().await?;
    let node = &nodes[0];

    let (offered, version, mut stream) = raw_session(node).await?;
    assert_eq!(offered, ["eth/70", "eth/69", "eth/68", "eth/67", "eth/66"]);
    assert_eq!(version, EthVersion::Eth70);

    // The node has the session, and knows the peer would have spoken `eth/71`.
    let deadline = tokio::time::Instant::now() + NETWORK_POLL_BUDGET;
    let peer = loop {
        if let Some(peer) = node.inner.network.get_all_peers().await?.pop() {
            break peer;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the node never opened the session"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    };
    assert_eq!(peer.eth_version, EthVersion::Eth70);
    assert!(
        peer.capabilities
            .capabilities()
            .iter()
            .any(|capability| capability.to_string() == "eth/71")
    );

    let request: ProtocolMessage<EthNetworkPrimitives> =
        EthMessage::GetBlockAccessLists(RequestPair {
            request_id: 1,
            message: GetBlockAccessLists(vec![node.inner.chain_spec().genesis_hash()]),
        })
        .into();
    let mut encoded = Vec::new();
    request.encode(&mut encoded);
    assert_eq!(encoded[0], EthMessageID::GetBlockAccessLists.to_u8());
    stream.send(encoded.into()).await?;

    let session = async {
        while let Some(Ok(message)) = stream.next().await {
            assert_ne!(
                message[0],
                EthMessageID::BlockAccessLists.to_u8(),
                "the node answered the request"
            );
        }
    };
    assert!(
        tokio::time::timeout(NETWORK_POLL_BUDGET, session)
            .await
            .is_ok(),
        "the node kept the session open"
    );
    assert!(node.inner.network.get_all_peers().await?.is_empty());

    Ok(())
}

/// A node starting pipeline backfill can still receive a peer's pending pool
/// announcement while its chain is catching up.
#[tokio::test(flavor = "multi_thread")]
async fn peer_pool_reaches_node_during_initial_backfill() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut sources, wallet) = TestNodeBuilder::new().build().await?;
    let source = sources.pop().unwrap();
    let mut tip = None;
    for number in 1..=5 {
        let mut params = AssembleL2BlockParams::empty(number);
        params.timestamp = Some(number);
        let block = assemble_l2_block(&source, params).await?;
        import_l2_block(&source, block.clone()).await?;
        tip = Some(block.hash);
    }
    let tip = tip.expect("five blocks were imported");

    let tx = make_transfer_tx(wallet.chain_id, wallet_at_index(1, wallet.chain_id), 0).await;
    let tx_hash = source.rpc.inject_tx(tx).await?;

    // Launch must be able to dial the source during backfill: the upstream
    // launcher can wait for that initial backfill before returning the handle.
    let enode = source.network.record().to_string();
    let (mut followers, _) = tokio::time::timeout(
        NETWORK_POLL_BUDGET,
        TestNodeBuilder::new()
            .with_debug_tip(tip)
            .with_trusted_peer(enode)
            .build(),
    )
    .await??;
    let follower = followers.pop().unwrap();
    let deadline = tokio::time::Instant::now() + NETWORK_POLL_BUDGET;
    while !follower.inner.pool.contains(&tx_hash)
        || follower.inner.provider.best_block_number()? < 5
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "backfill did not finish with the peer's pending transaction in the pool"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }

    Ok(())
}
