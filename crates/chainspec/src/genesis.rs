//! Morph types for genesis data.

use crate::MORPH_MAX_TX_PAYLOAD_BYTES_PER_BLOCK;
use alloy_primitives::Address;
use alloy_serde::OtherFields;
use serde::{Deserialize, Serialize, de::Error as _};

/// Container type for all Morph-specific fields in a genesis file.
#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MorphGenesisInfo {
    /// Information about hard forks specific to the Morph chain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hard_fork_info: Option<MorphHardforkInfo>,
    /// Morph chain-specific configuration details.
    pub morph_chain_info: MorphChainConfig,
}

impl MorphGenesisInfo {
    /// Extracts the Morph specific fields from a genesis file.
    pub fn extract_from(others: &OtherFields) -> Option<Self> {
        Self::try_from(others).ok()
    }
}

impl TryFrom<&OtherFields> for MorphGenesisInfo {
    type Error = serde_json::Error;

    fn try_from(others: &OtherFields) -> Result<Self, Self::Error> {
        let hard_fork_info = Some(MorphHardforkInfo::try_from(others)?);
        let morph_chain_info = MorphChainConfig::try_from(others)?;

        Ok(Self {
            hard_fork_info,
            morph_chain_info,
        })
    }
}

/// Morph hardfork info specifies the block numbers and timestamps at which
/// the Morph hardforks were activated.
///
/// Note: Bernoulli and Curie use block-based activation, while Morph203, Viridian,
/// Emerald, Jade, Celadon, and Monteverde use timestamp-based activation. The forks through
/// Celadon match go-ethereum; Monteverde exists only in morph-reth.
#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MorphHardforkInfo {
    /// Bernoulli hardfork block number.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bernoulli_block: Option<u64>,
    /// Curie hardfork block number.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub curie_block: Option<u64>,
    /// Morph203 hardfork timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub morph203_time: Option<u64>,
    /// Viridian hardfork timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub viridian_time: Option<u64>,
    /// Emerald hardfork timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emerald_time: Option<u64>,
    /// Jade hardfork timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jade_fork_time: Option<u64>,
    /// Celadon hardfork timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub celadon_time: Option<u64>,
    /// Monteverde hardfork timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monteverde_time: Option<u64>,
}

impl MorphHardforkInfo {
    /// Extract the Morph-specific genesis info from a genesis file.
    pub fn extract_from(others: &OtherFields) -> Option<Self> {
        Self::try_from(others).ok()
    }
}

impl TryFrom<&OtherFields> for MorphHardforkInfo {
    type Error = serde_json::Error;

    fn try_from(others: &OtherFields) -> Result<Self, Self::Error> {
        others.deserialize_as()
    }
}

/// The configuration for the Morph chain.
///
/// `maxTxPayloadBytesPerBlock` is a consensus rule shared with morph-geth:
/// import validation reads it from the genesis chain configuration, while the
/// sequencer CLI may choose a lower local packing limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MorphChainConfig {
    /// The address of the L2 transaction fee vault.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fee_vault_address: Option<Address>,

    /// Maximum EIP-2718 encoded L2 transaction bytes accepted in one block.
    #[serde(default = "default_max_tx_payload_bytes_per_block")]
    pub max_tx_payload_bytes_per_block: u64,
}

const fn default_max_tx_payload_bytes_per_block() -> u64 {
    MORPH_MAX_TX_PAYLOAD_BYTES_PER_BLOCK
}

impl Default for MorphChainConfig {
    fn default() -> Self {
        Self {
            fee_vault_address: None,
            max_tx_payload_bytes_per_block: default_max_tx_payload_bytes_per_block(),
        }
    }
}

impl MorphChainConfig {
    /// Extracts the morph config by looking for the `morph` key in genesis.
    pub fn extract_from(others: &OtherFields) -> Option<Self> {
        Self::try_from(others).ok()
    }

    /// Returns whether the fee vault is enabled.
    pub const fn is_fee_vault_enabled(&self) -> bool {
        self.fee_vault_address.is_some()
    }

    /// Returns the maximum accepted L2 transaction payload bytes per block.
    pub const fn max_tx_payload_bytes_per_block(&self) -> u64 {
        self.max_tx_payload_bytes_per_block
    }
}

impl TryFrom<&OtherFields> for MorphChainConfig {
    type Error = serde_json::Error;

    fn try_from(others: &OtherFields) -> Result<Self, Self::Error> {
        match others.get_deserialized::<Self>("morph") {
            Some(res) => res,
            None => Err(serde_json::Error::missing_field("morph")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::address;

    #[test]
    fn test_extract_morph_hardfork_info() {
        let genesis_info = r#"
        {
          "bernoulliBlock": 0,
          "curieBlock": 100,
          "morph203Time": 3000,
          "viridianTime": 4000,
          "emeraldTime": 5000,
          "jadeForkTime": 6000,
          "celadonTime": 7000,
          "monteverdeTime": 8000
        }
        "#;

        let others: OtherFields = serde_json::from_str(genesis_info).unwrap();
        let hardfork_info = MorphHardforkInfo::extract_from(&others).unwrap();

        assert_eq!(
            hardfork_info,
            MorphHardforkInfo {
                bernoulli_block: Some(0),
                curie_block: Some(100),
                morph203_time: Some(3000),
                viridian_time: Some(4000),
                emerald_time: Some(5000),
                jade_fork_time: Some(6000),
                celadon_time: Some(7000),
                monteverde_time: Some(8000),
            }
        );
    }

    #[test]
    fn test_extract_morph_hardfork_info_without_celadon() {
        // Pre-Celadon genesis files (without celadonTime) must keep parsing.
        let genesis_info = r#"
        {
          "bernoulliBlock": 0,
          "curieBlock": 100,
          "morph203Time": 3000,
          "viridianTime": 4000,
          "emeraldTime": 5000,
          "jadeForkTime": 6000
        }
        "#;

        let others: OtherFields = serde_json::from_str(genesis_info).unwrap();
        let hardfork_info = MorphHardforkInfo::extract_from(&others).unwrap();

        assert_eq!(hardfork_info.jade_fork_time, Some(6000));
        assert_eq!(hardfork_info.celadon_time, None);
        assert_eq!(hardfork_info.monteverde_time, None);
    }

    #[test]
    fn test_extract_morph_chain_config() {
        let config_str = r#"
        {
          "morph": {
            "feeVaultAddress": "0x530000000000000000000000000000000000000a",
            "maxTxPayloadBytesPerBlock": 122880
          }
        }
        "#;

        let others: OtherFields = serde_json::from_str(config_str).unwrap();
        let config = MorphChainConfig::extract_from(&others).unwrap();

        assert_eq!(
            config.fee_vault_address,
            Some(address!("530000000000000000000000000000000000000a"))
        );
        assert_eq!(config.max_tx_payload_bytes_per_block, 122_880);
        assert!(config.is_fee_vault_enabled());
    }

    #[test]
    fn test_default_config() {
        let config = MorphChainConfig::default();
        assert!(!config.is_fee_vault_enabled());
        assert_eq!(config.fee_vault_address, None);
        assert_eq!(
            config.max_tx_payload_bytes_per_block,
            MORPH_MAX_TX_PAYLOAD_BYTES_PER_BLOCK
        );
    }

    #[test]
    fn test_missing_payload_limit_uses_default() {
        let others: OtherFields = serde_json::from_str(r#"{"morph": {}}"#).unwrap();
        let config = MorphChainConfig::extract_from(&others).unwrap();

        assert_eq!(
            config.max_tx_payload_bytes_per_block,
            MORPH_MAX_TX_PAYLOAD_BYTES_PER_BLOCK
        );
    }

    #[test]
    fn test_ignores_unused_tx_count_field() {
        let config_str = r#"
        {
          "morph": {
            "feeVaultAddress": "0x530000000000000000000000000000000000000a",
            "maxTxPayloadBytesPerBlock": 122880,
            "maxTxPerBlock": 100
          }
        }
        "#;

        let others: OtherFields = serde_json::from_str(config_str).unwrap();
        let config = MorphChainConfig::extract_from(&others).unwrap();

        assert_eq!(
            config.fee_vault_address,
            Some(address!("530000000000000000000000000000000000000a"))
        );
        assert_eq!(config.max_tx_payload_bytes_per_block, 122_880);
    }

    #[test]
    fn test_morph_genesis_info_rejects_malformed_hardfork_field() {
        for raw in [
            r#"{"celadonTime": "1750000000", "morph": {}}"#,
            r#"{"bernoulliBlock": -1, "morph": {}}"#,
            r#"{"viridianTime": true, "morph": {}}"#,
        ] {
            let others: OtherFields = serde_json::from_str(raw).unwrap();
            let err = MorphGenesisInfo::try_from(&others)
                .expect_err("malformed Morph hardfork field must fail deserialization");
            let msg = err.to_string();
            assert!(
                !msg.contains("missing field `morph`"),
                "expected hardfork deserialization error, got: {msg}"
            );
            assert!(
                MorphGenesisInfo::extract_from(&others).is_none(),
                "extract_from must not silently drop malformed hardforks"
            );
        }
    }

    #[test]
    fn test_morph_genesis_info_allows_empty_hardfork_fields() {
        let others: OtherFields = serde_json::from_str(r#"{"morph": {}}"#).unwrap();
        let info = MorphGenesisInfo::try_from(&others).expect("empty hardforks must succeed");

        assert_eq!(info.hard_fork_info, Some(MorphHardforkInfo::default()));
        assert_eq!(info.morph_chain_info, MorphChainConfig::default());
    }

    #[test]
    fn test_morph_chain_config_preserves_inner_serde_error() {
        // Missing `morph` key reports missing field `morph`.
        let missing: OtherFields = serde_json::from_str(r#"{}"#).unwrap();
        let err = MorphChainConfig::try_from(&missing).unwrap_err();
        assert!(
            err.to_string().contains("missing field `morph`"),
            "expected missing field error, got: {err}"
        );

        // Malformed subfields or wrong type for `morph` preserve the real serde error.
        for raw in [
            r#"{"morph": {"feeVaultAddress": "not-an-address"}}"#,
            r#"{"morph": {"maxTxPayloadBytesPerBlock": "122880"}}"#,
            r#"{"morph": "not-an-object"}"#,
        ] {
            let others: OtherFields = serde_json::from_str(raw).unwrap();
            let err = MorphChainConfig::try_from(&others)
                .expect_err("malformed morph config must fail deserialization");
            let msg = err.to_string();
            assert!(
                !msg.contains("missing field `morph`"),
                "inner serde error for `{raw}` must not be replaced by missing field: {msg}"
            );
            let genesis_err = MorphGenesisInfo::try_from(&others)
                .expect_err("MorphGenesisInfo::try_from must propagate inner morph error");
            assert!(
                !genesis_err.to_string().contains("missing field `morph`"),
                "MorphGenesisInfo error for `{raw}` must preserve inner error: {genesis_err}"
            );
        }
    }
}
