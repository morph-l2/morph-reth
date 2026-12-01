//! L1 data fee encoding for `eth_simulateV1` calls executed by [`super::MorphBlockExecutor`].

use alloy_primitives::Bytes;
use revm::context::Cfg;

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
pub(super) fn needs_simulated_l1_encoding(cfg: &impl Cfg, rlp_bytes: Option<&Bytes>) -> bool {
    cfg.is_eip3607_disabled()
        && !cfg.is_nonce_check_disabled()
        && !cfg.is_fee_charge_disabled()
        && rlp_bytes.is_none_or(|bytes| bytes.is_empty())
}

#[cfg(test)]
mod tests {
    use super::needs_simulated_l1_encoding;
    use alloy_primitives::Bytes;
    use morph_chainspec::MorphHardfork;
    use revm::context::CfgEnv;

    fn cfg(
        eip3607_disabled: bool,
        nonce_check_disabled: bool,
        fee_charge_disabled: bool,
    ) -> CfgEnv<MorphHardfork> {
        let mut cfg = CfgEnv::new_with_spec(MorphHardfork::Celadon);
        cfg.disable_eip3607 = eip3607_disabled;
        cfg.disable_nonce_check = nonce_check_disabled;
        cfg.disable_fee_charge = fee_charge_disabled;
        cfg
    }

    #[test]
    fn consensus_execution_never_gets_a_placeholder_encoding() {
        let consensus = cfg(false, false, false);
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
            &cfg(true, false, false),
            Some(&Bytes::new())
        ));
        assert!(needs_simulated_l1_encoding(&cfg(true, false, false), None));
        // `validation: false` keeps the empty envelope, priced at zero L1 fee by the handler.
        assert!(!needs_simulated_l1_encoding(
            &cfg(true, true, false),
            Some(&Bytes::new())
        ));
        // Fee charging disabled (`eth_call`-style) never computes an L1 fee.
        assert!(!needs_simulated_l1_encoding(
            &cfg(true, false, true),
            Some(&Bytes::new())
        ));
    }

    #[test]
    fn real_encoding_is_never_replaced() {
        let encoded = Bytes::from_static(&[0x02, 0xc0]);
        assert!(!needs_simulated_l1_encoding(
            &cfg(true, false, false),
            Some(&encoded)
        ));
    }
}
