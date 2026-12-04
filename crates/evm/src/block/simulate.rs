//! L1 data fee encoding for `eth_simulateV1` calls executed by [`super::MorphBlockExecutor`].

use alloy_primitives::Bytes;
use evm2::{EvmFeatures, Version};

/// Whether a simulated transaction must be priced with a placeholder-signature encoding.
///
/// Upstream `eth_simulateV1` (`simulate::execute_transactions`) wraps resolved calls in an empty
/// `WithEncoded` envelope with a zero signature on the recovered transaction. A
/// `validation: true` simulation (EIP-3607 disabled, nonce checks and fee charging on) is
/// priced like a real signed transaction, so the executor encodes a copy with a full-size
/// placeholder signature for Morph's L1 data fee without touching the recovered transaction.
/// A `validation: false` simulation keeps the empty envelope, which the handler prices at zero
/// L1 fee as upstream does for L2s. Consensus execution never disables EIP-3607, so a real
/// transaction is never given a fabricated encoding.
pub(super) fn needs_simulated_l1_encoding(version: &Version, rlp_bytes: Option<&Bytes>) -> bool {
    !version.feature(EvmFeatures::EIP3607)
        && version.feature(EvmFeatures::NONCE_CHECK)
        && version.feature(EvmFeatures::FEE_CHARGE)
        && rlp_bytes.is_none_or(|bytes| bytes.is_empty())
}

#[cfg(test)]
mod tests {
    use super::needs_simulated_l1_encoding;
    use alloy_primitives::Bytes;
    use evm2::{EvmFeatures, Version};
    use morph_chainspec::MorphHardfork;
    use morph_revm::morph_version;

    fn version_with(
        eip3607_disabled: bool,
        nonce_check_disabled: bool,
        fee_charge_disabled: bool,
    ) -> Version {
        let mut version = morph_version(MorphHardfork::Celadon, 2818, 30_000_000);
        if eip3607_disabled {
            version.features.remove(EvmFeatures::EIP3607);
        }
        if nonce_check_disabled {
            version.features.remove(EvmFeatures::NONCE_CHECK);
        }
        if fee_charge_disabled {
            version.features.remove(EvmFeatures::FEE_CHARGE);
        }
        version
    }

    #[test]
    fn consensus_execution_never_gets_a_placeholder_encoding() {
        let consensus = version_with(false, false, false);
        assert!(!needs_simulated_l1_encoding(&consensus, None));
        assert!(!needs_simulated_l1_encoding(
            &consensus,
            Some(&Bytes::new())
        ));
    }

    #[test]
    fn only_validating_simulations_get_a_placeholder_encoding() {
        // `eth_simulateV1` with `validation: true`.
        assert!(needs_simulated_l1_encoding(
            &version_with(true, false, false),
            Some(&Bytes::new())
        ));
        assert!(needs_simulated_l1_encoding(
            &version_with(true, false, false),
            None
        ));
        // `validation: false` keeps the empty envelope, priced at zero L1 fee by the handler.
        assert!(!needs_simulated_l1_encoding(
            &version_with(true, true, false),
            Some(&Bytes::new())
        ));
        // Fee charging disabled (`eth_call`-style) never computes an L1 fee.
        assert!(!needs_simulated_l1_encoding(
            &version_with(true, false, true),
            Some(&Bytes::new())
        ));
    }

    #[test]
    fn real_encoding_is_never_replaced() {
        let encoded = Bytes::from_static(&[0x02, 0xc0]);
        assert!(!needs_simulated_l1_encoding(
            &version_with(true, false, false),
            Some(&encoded)
        ));
    }
}
