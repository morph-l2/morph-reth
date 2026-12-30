//! Morph-specific hardfork definitions and traits.
//!
//! This module provides the infrastructure for managing hardfork transitions in Morph.
//!
//! ## Adding a New Hardfork
//!
//! When a new hardfork is needed (e.g., `Vivace`):
//!
//! ### In `hardfork.rs`:
//! 1. Add a new variant to `MorphHardfork` enum
//! 2. Add `is_vivace()` method to `MorphHardfork` impl
//! 3. Add `is_vivace_active_at_timestamp()` to `MorphHardforks` trait
//! 4. Update `morph_hardfork_at()` to check for the new hardfork first (latest hardfork is checked first)
//! 5. Add `MorphHardfork::Vivace => Self::OSAKA` (or appropriate SpecId) in `From<MorphHardfork> for SpecId`
//! 6. Update `From<SpecId> for MorphHardfork` to check for the new hardfork first
//! 7. Add the new variant to the `SpecId` mapping tests and to the fork list in
//!    `test_amsterdam_state_gas_starts_at_monteverde`
//!
//! ### In `genesis.rs`:
//! 8. Add `vivace_time: Option<u64>` field to `MorphHardforkInfo`, named so its camelCase key
//!    matches morph-geth's genesis JSON key (e.g. `jade_fork_time` for `jadeForkTime`)
//!
//! ### In `spec.rs`:
//! 9. Add `(MorphHardfork::Vivace, hardfork_info.vivace_time)` to `time_forks` in
//!    `build_hardforks`
//! 10. Update tests to include `"vivaceTime": <timestamp>` in genesis JSON
//!
//! ### In genesis files:
//! 11. Add the activation key to `res/genesis/{mainnet,hoodi}.json` when the fork is scheduled
//!
//! ## Current State
//!
//! Bernoulli and Curie use block-based activation, while Morph203, Viridian,
//! Emerald, Jade, Celadon, and Monteverde use timestamp-based activation.

use alloy_hardforks::hardfork;
use evm2::SpecId;
use reth_chainspec::{EthereumHardforks, ForkCondition};

hardfork!(
    /// Morph-specific hardforks for network upgrades.
    ///
    /// Note: Bernoulli and Curie use block-based activation, while Morph203, Viridian,
    /// Emerald, Jade, Celadon, and Monteverde use timestamp-based activation. The forks through
    /// Celadon match go-ethereum; Monteverde exists only in morph-reth.
    #[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
    #[derive(Default)]
    MorphHardfork {
        /// Bernoulli hardfork (block-based).
        Bernoulli,
        /// Curie hardfork (block-based).
        Curie,
        /// Morph203 hardfork (timestamp-based).
        Morph203,
        /// Viridian hardfork (timestamp-based).
        Viridian,
        /// Emerald hardfork (timestamp-based).
        Emerald,
        /// Jade hardfork (timestamp-based).
        #[default]
        Jade,
        /// Celadon hardfork (timestamp-based).
        ///
        /// Activates MorphTx version 2, which carries an EIP-7702 authorization list.
        Celadon,
        /// Monteverde hardfork (timestamp-based).
        ///
        /// Aligns the EVM with Ethereum's Amsterdam: gas schedule, two-dimensional block gas,
        /// `SELFDESTRUCT`, ETH transfer logs and contract size. Also adds the post-quantum
        /// signature precompiles. Amsterdam's block access lists (EIP-7928) are not part of it,
        /// so [`EthereumHardfork::Amsterdam`](alloy_hardforks::EthereumHardfork::Amsterdam) must
        /// stay inactive.
        Monteverde,
    }
);

impl MorphHardfork {
    /// Returns `true` if this hardfork is Bernoulli or later.
    #[inline]
    pub fn is_bernoulli(self) -> bool {
        self >= Self::Bernoulli
    }

    /// Returns `true` if this hardfork is Curie or later.
    #[inline]
    pub fn is_curie(self) -> bool {
        self >= Self::Curie
    }

    /// Returns `true` if this hardfork is Morph203 or later.
    #[inline]
    pub fn is_morph203(self) -> bool {
        self >= Self::Morph203
    }

    /// Returns `true` if this hardfork is Viridian or later.
    #[inline]
    pub fn is_viridian(self) -> bool {
        self >= Self::Viridian
    }

    /// Returns `true` if this hardfork is Emerald or later.
    #[inline]
    pub fn is_emerald(self) -> bool {
        self >= Self::Emerald
    }

    /// Returns `true` if this hardfork is Jade or later.
    #[inline]
    pub fn is_jade(self) -> bool {
        self >= Self::Jade
    }

    /// Returns `true` if this hardfork is Celadon or later.
    #[inline]
    pub fn is_celadon(self) -> bool {
        self >= Self::Celadon
    }

    /// Returns `true` if this hardfork is Monteverde or later.
    #[inline]
    pub fn is_monteverde(self) -> bool {
        self >= Self::Monteverde
    }
}

/// Trait for querying Morph-specific hardfork activations.
#[auto_impl::auto_impl(&, Arc)]
pub trait MorphHardforks: EthereumHardforks {
    /// Retrieves activation condition for a Morph-specific hardfork
    fn morph_fork_activation(&self, fork: MorphHardfork) -> ForkCondition;

    /// Convenience method to check if Bernoulli hardfork is active at a given block number.
    /// Note: Bernoulli uses block-based activation.
    fn is_bernoulli_active_at_block(&self, block_number: u64) -> bool {
        self.morph_fork_activation(MorphHardfork::Bernoulli)
            .active_at_block(block_number)
    }

    /// Convenience method to check if Curie hardfork is active at a given block number.
    /// Note: Curie uses block-based activation.
    fn is_curie_active_at_block(&self, block_number: u64) -> bool {
        self.morph_fork_activation(MorphHardfork::Curie)
            .active_at_block(block_number)
    }

    /// Convenience method to check if Morph203 hardfork is active at a given timestamp.
    fn is_morph203_active_at_timestamp(&self, timestamp: u64) -> bool {
        self.morph_fork_activation(MorphHardfork::Morph203)
            .active_at_timestamp(timestamp)
    }

    /// Convenience method to check if Viridian hardfork is active at a given timestamp.
    fn is_viridian_active_at_timestamp(&self, timestamp: u64) -> bool {
        self.morph_fork_activation(MorphHardfork::Viridian)
            .active_at_timestamp(timestamp)
    }

    /// Convenience method to check if Emerald hardfork is active at a given timestamp.
    fn is_emerald_active_at_timestamp(&self, timestamp: u64) -> bool {
        self.morph_fork_activation(MorphHardfork::Emerald)
            .active_at_timestamp(timestamp)
    }

    /// Convenience method to check if Jade hardfork is active at a given timestamp.
    fn is_jade_active_at_timestamp(&self, timestamp: u64) -> bool {
        self.morph_fork_activation(MorphHardfork::Jade)
            .active_at_timestamp(timestamp)
    }

    /// Convenience method to check if Celadon hardfork is active at a given timestamp.
    fn is_celadon_active_at_timestamp(&self, timestamp: u64) -> bool {
        self.morph_fork_activation(MorphHardfork::Celadon)
            .active_at_timestamp(timestamp)
    }

    /// Convenience method to check if Monteverde hardfork is active at a given timestamp.
    fn is_monteverde_active_at_timestamp(&self, timestamp: u64) -> bool {
        self.morph_fork_activation(MorphHardfork::Monteverde)
            .active_at_timestamp(timestamp)
    }

    /// Retrieves the latest Morph hardfork active at a given block and timestamp.
    ///
    /// Note: This method checks both block-based (Bernoulli, Curie) and
    /// timestamp-based (Morph203, Viridian, Emerald, Jade, Celadon, Monteverde) hardforks.
    fn morph_hardfork_at(&self, block_number: u64, timestamp: u64) -> MorphHardfork {
        if self.is_monteverde_active_at_timestamp(timestamp) {
            MorphHardfork::Monteverde
        } else if self.is_celadon_active_at_timestamp(timestamp) {
            MorphHardfork::Celadon
        } else if self.is_jade_active_at_timestamp(timestamp) {
            MorphHardfork::Jade
        } else if self.is_emerald_active_at_timestamp(timestamp) {
            MorphHardfork::Emerald
        } else if self.is_viridian_active_at_timestamp(timestamp) {
            MorphHardfork::Viridian
        } else if self.is_morph203_active_at_timestamp(timestamp) {
            MorphHardfork::Morph203
        } else if self.is_curie_active_at_block(block_number) {
            MorphHardfork::Curie
        } else {
            // Default to Bernoulli (baseline)
            MorphHardfork::Bernoulli
        }
    }
}

impl From<MorphHardfork> for SpecId {
    /// Maps a [`MorphHardfork`] to the closest standard [`SpecId`].
    ///
    /// Through Celadon the mapping must match go-ethereum Morph's EVM instruction sets:
    /// - Bernoulli/Curie/Morph203 = CANCUN gas tables (MCOPY, TSTORE/TLOAD, transient storage)
    /// - Viridian = PRAGUE (adds EIP-7702 delegation designator)
    /// - Emerald/Jade/Celadon = OSAKA (adds EIP-7939 CLZ opcode)
    ///
    /// Monteverde = AMSTERDAM, which only selects the EVM rules. Reth reads the Amsterdam header
    /// and Engine API changes from the chain spec's `EthereumHardfork::Amsterdam` instead.
    fn from(value: MorphHardfork) -> Self {
        match value {
            MorphHardfork::Bernoulli | MorphHardfork::Curie | MorphHardfork::Morph203 => {
                Self::CANCUN
            }
            MorphHardfork::Viridian => Self::PRAGUE,
            MorphHardfork::Emerald | MorphHardfork::Jade | MorphHardfork::Celadon => Self::OSAKA,
            MorphHardfork::Monteverde => Self::AMSTERDAM,
        }
    }
}

impl From<SpecId> for MorphHardfork {
    /// Maps a [`SpecId`] to the *latest compatible* [`MorphHardfork`].
    ///
    /// Since multiple Morph hardforks share the same SpecId (e.g.
    /// Bernoulli/Curie/Morph203 all map to CANCUN), this returns the
    /// latest hardfork for the given spec level.
    fn from(spec: SpecId) -> Self {
        if spec.enables(SpecId::AMSTERDAM) {
            Self::Monteverde
        } else if spec.enables(SpecId::OSAKA) {
            Self::Celadon
        } else if spec.enables(SpecId::PRAGUE) {
            Self::Viridian
        } else {
            // CANCUN or below → Morph203 (latest CANCUN-level hardfork)
            Self::Morph203
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use evm2::{
        EvmFeatures, Version,
        interpreter::gas::{EIP7702_PER_AUTH_BASE_COST, EIP7702_PER_EMPTY_ACCOUNT_COST},
        version::GasId,
    };

    #[test]
    fn test_morph_hardfork_to_specid_mapping() {
        assert_eq!(SpecId::from(MorphHardfork::Bernoulli), SpecId::CANCUN);
        assert_eq!(SpecId::from(MorphHardfork::Curie), SpecId::CANCUN);
        assert_eq!(SpecId::from(MorphHardfork::Morph203), SpecId::CANCUN);
        assert_eq!(SpecId::from(MorphHardfork::Viridian), SpecId::PRAGUE);
        assert_eq!(SpecId::from(MorphHardfork::Emerald), SpecId::OSAKA);
        assert_eq!(SpecId::from(MorphHardfork::Jade), SpecId::OSAKA);
        assert_eq!(SpecId::from(MorphHardfork::Celadon), SpecId::OSAKA);
        assert_eq!(SpecId::from(MorphHardfork::Monteverde), SpecId::AMSTERDAM);
    }

    #[test]
    fn test_amsterdam_state_gas_starts_at_monteverde() {
        let forks = [
            (MorphHardfork::Bernoulli, false),
            (MorphHardfork::Curie, false),
            (MorphHardfork::Morph203, false),
            (MorphHardfork::Viridian, false),
            (MorphHardfork::Emerald, false),
            (MorphHardfork::Jade, false),
            (MorphHardfork::Celadon, false),
            (MorphHardfork::Monteverde, true),
        ];

        for (fork, amsterdam) in forks {
            let spec = SpecId::from(fork);
            assert_eq!(
                spec.enables(SpecId::AMSTERDAM),
                amsterdam,
                "MorphHardfork {fork:?} maps to SpecId {spec:?}"
            );

            // The Morph EVM version starts from the base version of the mapped spec, so the
            // Amsterdam gas models are switched there and nowhere else.
            let version = Version::base(spec);
            assert_eq!(
                version.feature(EvmFeatures::EIP8037),
                amsterdam,
                "MorphHardfork {fork:?}: EIP-8037 state gas"
            );
            assert_eq!(
                version.feature(EvmFeatures::EIP2780),
                amsterdam,
                "MorphHardfork {fork:?}: EIP-2780 intrinsic gas"
            );
        }
    }

    /// The whole EIP-7702 per-authorization refund must be the execution-gas refund, i.e.
    /// `PER_EMPTY_ACCOUNT_COST - PER_AUTH_BASE_COST` with nothing diverted to state gas.
    #[test]
    fn test_eip7702_refund_stays_regular_for_morph_specs() {
        for spec in [SpecId::CANCUN, SpecId::PRAGUE, SpecId::OSAKA] {
            let expected_auth_refund = if spec.enables(SpecId::PRAGUE) {
                u64::from(EIP7702_PER_EMPTY_ACCOUNT_COST - EIP7702_PER_AUTH_BASE_COST)
            } else {
                0
            };
            assert_eq!(
                Version::base(spec)
                    .gas_params
                    .get(GasId::TxEip7702AuthRefund),
                expected_auth_refund,
                "spec={spec:?}: the full EIP-7702 per-auth refund must stay in the regular refund"
            );
        }
    }

    #[test]
    fn test_specid_to_morph_hardfork_mapping() {
        assert_eq!(MorphHardfork::from(SpecId::CANCUN), MorphHardfork::Morph203);
        assert_eq!(MorphHardfork::from(SpecId::PRAGUE), MorphHardfork::Viridian);
        assert_eq!(MorphHardfork::from(SpecId::OSAKA), MorphHardfork::Celadon);
        assert_eq!(
            MorphHardfork::from(SpecId::AMSTERDAM),
            MorphHardfork::Monteverde
        );
    }

    #[test]
    fn test_is_monteverde() {
        assert!(MorphHardfork::Monteverde.is_monteverde());
        assert!(MorphHardfork::Monteverde.is_celadon());
        assert!(!MorphHardfork::Celadon.is_monteverde());
    }

    #[test]
    fn test_is_celadon() {
        assert!(MorphHardfork::Celadon.is_celadon());
        assert!(MorphHardfork::Celadon.is_jade());
        assert!(!MorphHardfork::Jade.is_celadon());
        assert!(!MorphHardfork::Emerald.is_celadon());
    }

    /// SpecIds below CANCUN should map to Morph203 (the latest CANCUN-level hardfork).
    #[test]
    fn test_specid_below_cancun_maps_to_morph203() {
        assert_eq!(
            MorphHardfork::from(SpecId::SHANGHAI),
            MorphHardfork::Morph203
        );
        assert_eq!(
            MorphHardfork::from(SpecId::HOMESTEAD),
            MorphHardfork::Morph203
        );
    }

    /// Verify bidirectional mapping consistency: Hardfork -> SpecId -> Hardfork
    /// always returns the latest hardfork sharing that SpecId.
    #[test]
    fn test_specid_roundtrip_returns_latest_for_spec() {
        // Bernoulli -> CANCUN -> Morph203 (latest CANCUN hardfork)
        let spec = SpecId::from(MorphHardfork::Bernoulli);
        assert_eq!(MorphHardfork::from(spec), MorphHardfork::Morph203);

        // Emerald -> OSAKA -> Celadon (latest OSAKA hardfork)
        let spec = SpecId::from(MorphHardfork::Emerald);
        assert_eq!(MorphHardfork::from(spec), MorphHardfork::Celadon);

        // Jade -> OSAKA -> Celadon (latest OSAKA hardfork)
        let spec = SpecId::from(MorphHardfork::Jade);
        assert_eq!(MorphHardfork::from(spec), MorphHardfork::Celadon);
    }
}
