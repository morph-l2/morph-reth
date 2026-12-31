//! Morph network builder.

use reth_chainspec::Hardforks;
use reth_network::{
    HelloMessageWithProtocols, NetworkHandle, NetworkManager, NetworkSyncUpdater, PeersInfo,
    SyncState, primitives::BasicNetworkPrimitives, types::EthVersion,
};
use reth_node_api::{FullNodeTypes, NodeTypes, PrimitivesTy, TxTy};
use reth_node_builder::{BuilderContext, components::NetworkBuilder};
use reth_transaction_pool::{PoolPooledTx, PoolTransaction, TransactionPool};
use tracing::info;

/// The newest `eth` protocol version a Morph node speaks.
///
/// `eth/71` only adds the exchange of block access lists (EIP-8159), which no Morph block has.
/// A node that does not offer the version is never asked for one and never sent one.
const MAX_ETH_VERSION: EthVersion = EthVersion::Eth70;

/// Builder for the P2P network.
///
/// Builds the standard reth network, with two differences: it offers `eth` versions up to
/// [`MAX_ETH_VERSION`] only, and it accepts transaction gossip from start-up instead of from the
/// first block the consensus client imports.
#[derive(Debug, Default, Clone, Copy)]
#[non_exhaustive]
pub struct MorphNetworkBuilder;

impl<Node, Pool> NetworkBuilder<Node, Pool> for MorphNetworkBuilder
where
    Node: FullNodeTypes<Types: NodeTypes<ChainSpec: Hardforks>>,
    Pool: TransactionPool<Transaction: PoolTransaction<Consensus = TxTy<Node::Types>>>
        + Unpin
        + 'static,
{
    type Network =
        NetworkHandle<BasicNetworkPrimitives<PrimitivesTy<Node::Types>, PoolPooledTx<Pool>>>;

    async fn build_network(
        self,
        ctx: &BuilderContext<Node>,
        pool: Pool,
    ) -> eyre::Result<Self::Network> {
        let mut config = ctx.network_config()?;
        limit_eth_versions(&mut config.hello_message);
        let network = NetworkManager::builder(config).await?;
        let network = ctx.start_network(network, pool);
        info!(target: "reth::cli", enode=%network.local_node_record(), "P2P networking initialized");

        // reth ignores peer transactions while the network is initially syncing: from the
        // `Syncing` state the launcher sets on every start until the first switch to `Idle`,
        // which otherwise waits for the first block the consensus client imports. That window
        // drops the pool each peer announces only once, when its session opens, so a restarted
        // sequencer would never see what RPC nodes held while it was down. Blocks arrive through
        // the engine API only, so there is no p2p sync to wait for: switching once here, before
        // any session can open, marks the initial sync done for the life of the process.
        network.update_sync_state(SyncState::Syncing);
        network.update_sync_state(SyncState::Idle);

        Ok(network)
    }
}

/// Removes the `eth` versions above [`MAX_ETH_VERSION`] from what the node offers its peers.
///
/// Keeps the order of the versions and every other capability.
fn limit_eth_versions(hello: &mut HelloMessageWithProtocols) {
    let versions: Vec<_> = hello
        .protocols
        .iter()
        .filter(|protocol| protocol.cap.name == "eth")
        .filter_map(|protocol| u8::try_from(protocol.cap.version).ok()?.try_into().ok())
        .filter(|version| *version <= MAX_ETH_VERSION)
        .collect();
    hello.set_eth_versions(versions);
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::B512;

    #[test]
    fn block_access_lists_are_not_offered_to_peers() {
        let mut hello = HelloMessageWithProtocols::builder(B512::ZERO)
            .build()
            .with_snap(true);
        let offered = |hello: &HelloMessageWithProtocols| -> Vec<String> {
            hello
                .protocols
                .iter()
                .map(|protocol| protocol.cap.to_string())
                .collect()
        };
        assert!(offered(&hello).contains(&"eth/71".to_owned()));

        limit_eth_versions(&mut hello);
        assert_eq!(
            offered(&hello),
            ["eth/70", "eth/69", "eth/68", "eth/67", "eth/66", "snap/2"]
        );
    }
}
