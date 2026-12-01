//! Morph transaction environment.
//!
//! This module defines the Morph-specific transaction environment with token fee support.

use alloy_consensus::{
    EthereumTxEnvelope, SignableTransaction, Signed, Transaction as AlloyTransaction, TxEip4844,
};
use alloy_eips::eip2718::Encodable2718;
use alloy_eips::eip2930::AccessList;
use alloy_eips::eip7702::RecoveredAuthority;
use alloy_primitives::{Address, B256, Bytes, Signature, TxKind, U256};
use morph_primitives::{
    L1_TX_TYPE_ID, MORPH_TX_TYPE_ID, MorphTxEnvelope, TxMorph,
    transaction::morph_transaction::{MORPH_TX_VERSION_1, MORPH_TX_VERSION_2},
};
use reth_evm::{FromRecoveredTx, FromTxWithEncoded, ToTxEnv, TransactionEnvMut};
use revm::context::{Transaction, TxEnv};
use revm::context_interface::transaction::{
    AccessListItem, RecoveredAuthorization, SignedAuthorization,
};
use std::ops::{Deref, DerefMut};

/// Re-export Either for authorization list
use alloy_consensus::transaction::Either;

/// Encodes a simulated transaction with a full-size placeholder signature for L1
/// data fee sizing, without mutating the transaction itself.
///
/// `TryIntoSimTx` attaches `Signature::new(U256::ZERO, U256::ZERO, false)` (3 RLP
/// bytes instead of 67 bytes) so `returnFullTransactions: true` exposes zero
/// `r`/`s`/`v` per the Ethereum `eth_simulateV1` spec. Using the same 64-byte
/// `0xff` + `yParity = 1` placeholder as [`MorphTxEnv::encode_for_l1_fee`] sizes the
/// L1 fee like a real signed transaction while keeping `tx`'s zero signature intact.
///
/// The envelope type is kept as simulated, so a legacy or EIP-2930 call is priced as
/// that type. `eth_estimateGas` instead always sizes an EIP-1559, EIP-7702 or MorphTx
/// envelope (as geth does once a base fee exists), so for those two types the L1 fees
/// differ by the few bytes between the encodings.
pub fn encode_simulated_tx_for_l1_fee(tx: &MorphTxEnvelope) -> Bytes {
    let placeholder_sig = Signature::new(U256::MAX, U256::MAX, true);
    let envelope = match tx {
        MorphTxEnvelope::Legacy(s) => MorphTxEnvelope::Legacy(Signed::new_unchecked(
            s.tx().clone(),
            placeholder_sig,
            B256::ZERO,
        )),
        MorphTxEnvelope::Eip2930(s) => MorphTxEnvelope::Eip2930(Signed::new_unchecked(
            s.tx().clone(),
            placeholder_sig,
            B256::ZERO,
        )),
        MorphTxEnvelope::Eip1559(s) => MorphTxEnvelope::Eip1559(Signed::new_unchecked(
            s.tx().clone(),
            placeholder_sig,
            B256::ZERO,
        )),
        MorphTxEnvelope::Eip7702(s) => MorphTxEnvelope::Eip7702(Signed::new_unchecked(
            s.tx().clone(),
            placeholder_sig,
            B256::ZERO,
        )),
        MorphTxEnvelope::Morph(s) => MorphTxEnvelope::Morph(Signed::new_unchecked(
            s.tx().clone(),
            placeholder_sig,
            B256::ZERO,
        )),
        MorphTxEnvelope::L1Msg(_) => return tx.encoded_2718().into(),
    };
    envelope.encoded_2718().into()
}

/// Morph transaction environment with token fee support.
///
/// This wraps the standard [`TxEnv`] and adds Morph-specific fields for:
/// - L1 message detection (tx_type 0x7E)
/// - TxMorph with token-based gas payment (tx_type 0x7F)
/// - RLP encoded transaction bytes for L1 data fee calculation
/// - Version, reference, and memo fields for extended MorphTx functionality
///
/// Reference: <https://github.com/morph-l2/go-ethereum/pull/282>
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MorphTxEnv {
    /// Inner transaction environment.
    pub inner: TxEnv,
    /// RLP encoded transaction bytes.
    /// Used only for L1 data fee calculation.
    pub rlp_bytes: Option<Bytes>,
    /// Version of the Morph transaction format.
    pub version: Option<u8>,
    /// Token ID for fee payment (only for TxMorph type 0x7F).
    /// 0 means ETH payment, > 0 means ERC20 token payment.
    pub fee_token_id: Option<u16>,
    /// Maximum amount of tokens the sender is willing to pay as fee.
    pub fee_limit: Option<U256>,
    /// Reference key for the transaction.
    /// Used for indexing and looking up transactions by external systems.
    pub reference: Option<alloy_primitives::B256>,
    /// Memo field for arbitrary data.
    pub memo: Option<Bytes>,
}

impl MorphTxEnv {
    /// Create a new Morph transaction environment from a standard TxEnv.
    pub fn new(inner: TxEnv) -> Self {
        Self {
            inner,
            rlp_bytes: None,
            version: None,
            fee_token_id: None,
            fee_limit: None,
            reference: None,
            memo: None,
        }
    }

    /// Create a new Morph transaction environment with RLP bytes.
    pub fn with_rlp_bytes(mut self, rlp_bytes: Bytes) -> Self {
        self.rlp_bytes = Some(rlp_bytes);
        self
    }

    /// Set the version.
    pub fn with_version(mut self, version: u8) -> Self {
        self.version = Some(version);
        self
    }

    /// Set the fee token ID.
    pub fn with_fee_token_id(mut self, fee_token_id: u16) -> Self {
        self.fee_token_id = Some(fee_token_id);
        self
    }

    /// Set the fee limit.
    pub fn with_fee_limit(mut self, fee_limit: U256) -> Self {
        self.fee_limit = Some(fee_limit);
        self
    }

    /// Set the reference.
    pub fn with_reference(mut self, reference: alloy_primitives::B256) -> Self {
        self.reference = Some(reference);
        self
    }

    /// Set the memo.
    pub fn with_memo(mut self, memo: Bytes) -> Self {
        self.memo = Some(memo);
        self
    }

    /// Encodes this tx env into EIP-2718 bytes for L1 fee accounting.
    ///
    /// Used by simulation paths (`eth_call`, `eth_estimateGas`) that have env
    /// fields but no signed transaction. The envelope is **not** reconstructed
    /// from `tx_type`: alloy's `minimal_tx_type()` would pick Legacy / EIP-2930
    /// for the common `gasPrice` request shapes, which under-sizes the fee
    /// versus go-ethereum. Match `asUnsignedTx` (post-London): MorphTx,
    /// EIP-7702 when the authorization list is executable, otherwise EIP-1559.
    pub fn encode_for_l1_fee(&self, fallback_chain_id: u64) -> Bytes {
        // Signature validity is irrelevant for fee sizing, but encoded zero/non-zero
        // bytes matter for the pre-Curie calldata-gas formula. Match
        // go-ethereum's EstimateL1DataFeeForMessage placeholder:
        // 64 bytes of 0xff followed by yParity=1.
        let placeholder_signature = Signature::new(U256::MAX, U256::MAX, true);

        match self.build_morph_tx_for_l1_fee(fallback_chain_id, placeholder_signature) {
            Some(morph_tx) => {
                let signed = morph_tx.into_signed(placeholder_signature);
                MorphTxEnvelope::Morph(signed).rlp()
            }
            None => self
                .build_ethereum_envelope_for_l1_fee(fallback_chain_id, placeholder_signature)
                .rlp(),
        }
    }

    fn build_morph_tx_for_l1_fee(
        &self,
        fallback_chain_id: u64,
        placeholder_signature: Signature,
    ) -> Option<TxMorph> {
        if !self.is_morph_tx() {
            return None;
        }

        let version = self.version.unwrap_or_else(|| {
            // If version is missing (e.g. from an older transaction type), fall back to
            // the smallest version that can represent the request so the L1 fee is not
            // underpriced: V2 when an authorization list is present, otherwise V1.
            let fallback = if self.inner.authorization_list.is_empty() {
                MORPH_TX_VERSION_1
            } else {
                MORPH_TX_VERSION_2
            };
            tracing::debug!(
                target: "morph::evm",
                fallback,
                "MorphTx version not set, falling back for L1 fee calculation to safely overestimate"
            );
            fallback
        });

        // V2 carries the authorization list in its RLP payload (an empty list
        // still encodes as `0xc0`); leaving it out would under-size the L1 data
        // fee by the whole list (geth's `asUnsignedMorphTx` sizes it too).
        // Recovered authorizations no longer carry their signature and reuse
        // the fee-sizing placeholder.
        let authorization_list = if version == MORPH_TX_VERSION_2 {
            self.signed_authorizations_for_l1_fee(placeholder_signature)
        } else {
            Vec::new()
        };

        Some(TxMorph {
            chain_id: self.chain_id().unwrap_or(fallback_chain_id),
            nonce: self.inner.nonce,
            gas_limit: self.gas_limit(),
            max_fee_per_gas: self.max_fee_per_gas(),
            max_priority_fee_per_gas: self.max_priority_fee_per_gas().unwrap_or_default(),
            to: self.kind(),
            value: self.value(),
            access_list: self.access_list.clone(),
            input: self.input().clone(),
            fee_token_id: self.fee_token_id.unwrap_or_default(),
            fee_limit: self.fee_limit.unwrap_or_default(),
            version,
            reference: self.reference,
            memo: self.memo.clone(),
            authorization_list,
        })
    }

    /// Rebuilds the envelope go-ethereum uses to size the simulated L1 fee.
    ///
    /// Post-London `asUnsignedTx` never emits Legacy or EIP-2930: those types
    /// only exist when `baseFee == nil`, which Morph never has. Dispatching on
    /// `tx_type` here was the #189 bug — RPC conversion sets that byte from
    /// `minimal_tx_type()`, so a `gasPrice`-only `eth_estimateGas` was sized
    /// as Legacy while geth always used DynamicFeeTx.
    fn build_ethereum_envelope_for_l1_fee(
        &self,
        fallback_chain_id: u64,
        signature: Signature,
    ) -> MorphTxEnvelope {
        debug_assert!(
            !self.is_l1_msg() && self.inner.blob_hashes.is_empty(),
            "L1 messages and blob transactions should not use fallback L1 fee calculation"
        );

        let chain_id = self.chain_id().unwrap_or(fallback_chain_id);
        // geth maps a legacy `gasPrice` onto both EIP-1559 caps (`ToMessage`).
        let max_priority_fee_per_gas = self.max_priority_fee_per_gas().unwrap_or(self.gas_price());

        // SetCodeTx cannot be a create (`ErrSetCodeTxCreate`); geth falls
        // through to DynamicFeeTx when `to` is missing or the auth list is empty.
        if !self.inner.authorization_list.is_empty()
            && let Some(to) = self.kind().to().copied()
        {
            return MorphTxEnvelope::Eip7702(
                alloy_consensus::TxEip7702 {
                    chain_id,
                    nonce: self.inner.nonce,
                    gas_limit: self.gas_limit(),
                    max_fee_per_gas: self.max_fee_per_gas(),
                    max_priority_fee_per_gas,
                    to,
                    value: self.value(),
                    access_list: self.access_list.clone(),
                    authorization_list: self.signed_authorizations_for_l1_fee(signature),
                    input: self.input().clone(),
                }
                .into_signed(signature),
            );
        }

        MorphTxEnvelope::Eip1559(
            alloy_consensus::TxEip1559 {
                chain_id,
                nonce: self.inner.nonce,
                gas_limit: self.gas_limit(),
                max_fee_per_gas: self.max_fee_per_gas(),
                max_priority_fee_per_gas,
                to: self.kind(),
                value: self.value(),
                access_list: self.access_list.clone(),
                input: self.input().clone(),
            }
            .into_signed(signature),
        )
    }

    fn signed_authorizations_for_l1_fee(&self, placeholder: Signature) -> Vec<SignedAuthorization> {
        self.inner
            .authorization_list
            .iter()
            .map(|auth| match auth {
                Either::Left(signed) => signed.clone(),
                // Recovered authorizations no longer carry their original
                // signature, so reuse the fee-sizing placeholder.
                Either::Right(recovered) => {
                    recovered.clone().into_parts().0.into_signed(placeholder)
                }
            })
            .collect()
    }

    /// Create a new Morph transaction environment from a recovered transaction.
    ///
    /// This method:
    /// - Converts the transaction to `TxEnv`
    /// - Extracts the RLP-encoded transaction bytes for L1 data fee calculation
    /// - Extracts fee_token_id for TxMorph (type 0x7F)
    pub fn from_recovered_tx(tx: &MorphTxEnvelope, signer: Address) -> Self {
        // Encode the transaction to RLP bytes for L1 data fee calculation
        let rlp_bytes = tx.encoded_2718();
        Self::from_tx_with_rlp_bytes(tx, signer, Bytes::from(rlp_bytes))
    }

    /// Create a new Morph transaction environment from a transaction with pre-encoded RLP bytes.
    ///
    /// This is the core implementation used by both `from_recovered_tx` and `FromTxWithEncoded`.
    fn from_tx_with_rlp_bytes(tx: &MorphTxEnvelope, signer: Address, rlp_bytes: Bytes) -> Self {
        let tx_type: u8 = tx.tx_type().into();

        // Extract MorphTx fields directly from the typed envelope — avoids an
        // unnecessary encode→decode RLP roundtrip that the old helper performed.
        let morph_tx_info = match tx {
            MorphTxEnvelope::Morph(signed) => {
                let morph = signed.tx();
                Some(DecodedMorphTxFields {
                    version: morph.version,
                    fee_token_id: morph.fee_token_id,
                    fee_limit: morph.fee_limit,
                    reference: morph.reference,
                    memo: morph.memo.clone(),
                })
            }
            _ => None,
        };

        // Build TxEnv from the transaction
        let inner = TxEnv {
            tx_type,
            caller: signer,
            gas_limit: AlloyTransaction::gas_limit(tx),
            gas_price: tx.effective_gas_price(None),
            kind: AlloyTransaction::kind(tx),
            value: AlloyTransaction::value(tx),
            data: AlloyTransaction::input(tx).clone(),
            nonce: AlloyTransaction::nonce(tx),
            chain_id: AlloyTransaction::chain_id(tx),
            access_list: tx.access_list().cloned().unwrap_or_default(),
            gas_priority_fee: AlloyTransaction::max_priority_fee_per_gas(tx),
            blob_hashes: tx
                .blob_versioned_hashes()
                .map(|h| h.to_vec())
                .unwrap_or_default(),
            max_fee_per_blob_gas: AlloyTransaction::max_fee_per_blob_gas(tx).unwrap_or(0),
            authorization_list: tx
                .authorization_list()
                .unwrap_or_default()
                .iter()
                .map(|auth| {
                    let authority = auth
                        .recover_authority()
                        .map_or(RecoveredAuthority::Invalid, RecoveredAuthority::Valid);
                    Either::Right(RecoveredAuthorization::new_unchecked(
                        auth.inner().clone(),
                        authority,
                    ))
                })
                .collect(),
        };

        // Use builder pattern to set Morph-specific fields
        let mut env = Self::new(inner).with_rlp_bytes(rlp_bytes);
        if let Some(info) = morph_tx_info {
            env = env.with_version(info.version);
            env = env.with_fee_token_id(info.fee_token_id);
            env = env.with_fee_limit(info.fee_limit);
            if let Some(reference) = info.reference {
                env = env.with_reference(reference);
            }
            if let Some(memo) = info.memo
                && !memo.is_empty()
            {
                env = env.with_memo(memo);
            }
        }
        env
    }
}

/// MorphTx fields extracted from the typed envelope.
struct DecodedMorphTxFields {
    version: u8,
    fee_token_id: u16,
    fee_limit: U256,
    reference: Option<alloy_primitives::B256>,
    memo: Option<Bytes>,
}

impl Deref for MorphTxEnv {
    type Target = TxEnv;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for MorphTxEnv {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl From<TxEnv> for MorphTxEnv {
    fn from(inner: TxEnv) -> Self {
        Self::new(inner)
    }
}

impl From<MorphTxEnv> for TxEnv {
    fn from(morph_tx: MorphTxEnv) -> Self {
        morph_tx.inner
    }
}

// Implement ToTxEnv for MorphTxEnv (identity conversion)
impl ToTxEnv<Self> for MorphTxEnv {
    fn to_tx_env(&self) -> Self {
        self.clone()
    }
}

// Implement FromRecoveredTx for MorphTxEnv
impl FromRecoveredTx<MorphTxEnvelope> for MorphTxEnv {
    fn from_recovered_tx(tx: &MorphTxEnvelope, sender: Address) -> Self {
        Self::from_recovered_tx(tx, sender)
    }
}

impl FromRecoveredTx<EthereumTxEnvelope<TxEip4844>> for MorphTxEnv {
    fn from_recovered_tx(tx: &EthereumTxEnvelope<TxEip4844>, sender: Address) -> Self {
        TxEnv::from_recovered_tx(tx, sender).into()
    }
}

impl FromTxWithEncoded<EthereumTxEnvelope<TxEip4844>> for MorphTxEnv {
    fn from_encoded_tx(
        tx: &EthereumTxEnvelope<TxEip4844>,
        sender: Address,
        _encoded: Bytes,
    ) -> Self {
        <Self as FromRecoveredTx<EthereumTxEnvelope<TxEip4844>>>::from_recovered_tx(tx, sender)
    }
}

// Implement FromTxWithEncoded for MorphTxEnv
impl FromTxWithEncoded<MorphTxEnvelope> for MorphTxEnv {
    fn from_encoded_tx(tx: &MorphTxEnvelope, sender: Address, encoded: Bytes) -> Self {
        Self::from_tx_with_rlp_bytes(tx, sender, encoded)
    }
}

impl TransactionEnvMut for MorphTxEnv {
    fn set_gas_limit(&mut self, gas_limit: u64) {
        self.inner.gas_limit = gas_limit;
    }

    fn set_nonce(&mut self, nonce: u64) {
        self.inner.nonce = nonce;
    }

    fn set_access_list(&mut self, access_list: AccessList) {
        // Delegate so the upstream Legacy → Eip2930 tx_type upgrade applies.
        // L1 fee encoding does not read that type byte; the access list still
        // lands on the EIP-1559 envelope used for simulation fee sizing.
        self.inner.set_access_list(access_list);
    }
}

// Implement the Transaction trait for MorphTxEnv by delegating to inner TxEnv
impl Transaction for MorphTxEnv {
    type AccessListItem<'a>
        = &'a AccessListItem
    where
        Self: 'a;
    type Authorization<'a>
        = &'a Either<SignedAuthorization, RecoveredAuthorization>
    where
        Self: 'a;

    #[inline]
    fn tx_type(&self) -> u8 {
        self.inner.tx_type
    }

    #[inline]
    fn kind(&self) -> TxKind {
        self.inner.kind
    }

    #[inline]
    fn caller(&self) -> Address {
        self.inner.caller
    }

    #[inline]
    fn gas_limit(&self) -> u64 {
        self.inner.gas_limit
    }

    #[inline]
    fn gas_price(&self) -> u128 {
        self.inner.gas_price
    }

    #[inline]
    fn value(&self) -> U256 {
        self.inner.value
    }

    #[inline]
    fn nonce(&self) -> u64 {
        self.inner.nonce
    }

    #[inline]
    fn chain_id(&self) -> Option<u64> {
        self.inner.chain_id
    }

    #[inline]
    fn access_list(&self) -> Option<impl Iterator<Item = Self::AccessListItem<'_>>> {
        Some(self.inner.access_list.0.iter())
    }

    #[inline]
    fn max_fee_per_gas(&self) -> u128 {
        self.inner.gas_price
    }

    #[inline]
    fn max_fee_per_blob_gas(&self) -> u128 {
        self.inner.max_fee_per_blob_gas
    }

    #[inline]
    fn authorization_list_len(&self) -> usize {
        self.inner.authorization_list.len()
    }

    #[inline]
    fn authorization_list(&self) -> impl Iterator<Item = Self::Authorization<'_>> {
        self.inner.authorization_list.iter()
    }

    #[inline]
    fn input(&self) -> &Bytes {
        &self.inner.data
    }

    #[inline]
    fn blob_versioned_hashes(&self) -> &[B256] {
        &self.inner.blob_hashes
    }

    #[inline]
    fn max_priority_fee_per_gas(&self) -> Option<u128> {
        self.inner.gas_priority_fee
    }
}

/// Extension trait for transaction types to support Morph-specific functionality.
pub trait MorphTxExt {
    /// Returns whether this transaction is an L1 message transaction (type 0x7E).
    fn is_l1_msg(&self) -> bool;

    /// Returns whether this transaction is a TxMorph (type 0x7F).
    /// TxMorph supports ERC20 token-based gas payment.
    fn is_morph_tx(&self) -> bool;

    /// Returns whether this transaction uses token-based gas payment.
    fn uses_token_fee(&self) -> bool {
        false
    }

    /// Returns whether this transaction has a reference.
    fn has_reference(&self) -> bool {
        false
    }
}

impl MorphTxExt for MorphTxEnv {
    #[inline]
    fn is_l1_msg(&self) -> bool {
        self.inner.tx_type == L1_TX_TYPE_ID
    }

    #[inline]
    fn is_morph_tx(&self) -> bool {
        self.inner.tx_type == MORPH_TX_TYPE_ID
    }

    #[inline]
    fn uses_token_fee(&self) -> bool {
        self.fee_token_id.is_some_and(|id| id > 0)
    }

    #[inline]
    fn has_reference(&self) -> bool {
        self.reference.is_some()
    }
}

impl MorphTxExt for TxEnv {
    #[inline]
    fn is_l1_msg(&self) -> bool {
        self.tx_type == L1_TX_TYPE_ID
    }

    #[inline]
    fn is_morph_tx(&self) -> bool {
        self.tx_type == MORPH_TX_TYPE_ID
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_eips::eip2718::Decodable2718;
    use revm::context_interface::transaction::TransactionType;

    #[test]
    fn test_l1_msg_detection() {
        let mut tx = MorphTxEnv::default();
        tx.inner.tx_type = L1_TX_TYPE_ID;
        assert!(tx.is_l1_msg());
        assert!(!tx.is_morph_tx());

        let regular_tx = MorphTxEnv::default();
        assert!(!regular_tx.is_l1_msg());
    }

    #[test]
    fn test_morph_tx_detection() {
        let mut tx = MorphTxEnv::default();
        tx.inner.tx_type = MORPH_TX_TYPE_ID;
        assert!(tx.is_morph_tx());
        assert!(!tx.is_l1_msg());
    }

    #[test]
    fn test_txenv_morph_tx_detection() {
        let tx = TxEnv {
            tx_type: MORPH_TX_TYPE_ID,
            ..Default::default()
        };
        assert!(tx.is_morph_tx());

        let regular_tx = TxEnv::default();
        assert!(!regular_tx.is_morph_tx());
    }

    #[test]
    fn test_deref() {
        let tx = MorphTxEnv {
            inner: TxEnv {
                gas_limit: 21000,
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(tx.gas_limit, 21000);
        assert_eq!(tx.inner.gas_limit, 21000);
    }

    #[test]
    fn test_transaction_trait() {
        let tx = MorphTxEnv::default();
        // Test that Transaction trait methods work
        assert_eq!(Transaction::gas_limit(&tx), tx.inner.gas_limit);
        assert_eq!(Transaction::caller(&tx), tx.inner.caller);
        assert_eq!(Transaction::value(&tx), tx.inner.value);
    }

    #[test]
    fn test_rlp_bytes() {
        let tx = MorphTxEnv::default();
        assert!(tx.rlp_bytes.is_none());

        let tx_with_rlp = MorphTxEnv::default().with_rlp_bytes(Bytes::from(vec![1, 2, 3]));
        assert_eq!(tx_with_rlp.rlp_bytes, Some(Bytes::from(vec![1, 2, 3])));
    }

    #[test]
    fn test_encode_for_l1_fee_legacy() {
        let tx = MorphTxEnv {
            inner: TxEnv {
                chain_id: Some(53077),
                gas_limit: 21_000,
                gas_price: 1,
                nonce: 1,
                kind: TxKind::Call(Address::ZERO),
                ..Default::default()
            },
            ..Default::default()
        };
        let encoded = tx.encode_for_l1_fee(53077);
        assert_eq!(
            encoded.first(),
            Some(&0x02),
            "post-London simulation L1 fee encoding is always EIP-1559"
        );
    }

    #[test]
    fn encode_for_l1_fee_uses_go_ethereum_placeholder_signature_shape() {
        let tx = MorphTxEnv {
            inner: TxEnv {
                chain_id: Some(53077),
                gas_limit: 21_000,
                gas_price: 1,
                nonce: 1,
                kind: TxKind::Call(Address::ZERO),
                ..Default::default()
            },
            ..Default::default()
        };
        let encoded = tx.encode_for_l1_fee(53077);
        let full_ff_words = encoded
            .windows(32)
            .filter(|window| window.iter().all(|byte| *byte == 0xff))
            .count();

        assert_eq!(
            full_ff_words, 2,
            "fallback L1 fee encoding must use go-ethereum's 0xff...ff placeholder r/s words"
        );
    }

    #[test]
    fn encode_for_l1_fee_dynamic_matches_go_ethereum_bytes() {
        let tx = MorphTxEnv {
            inner: TxEnv {
                tx_type: TransactionType::Eip1559.into(),
                chain_id: Some(1),
                gas_limit: 8_000_000,
                gas_price: 16,
                gas_priority_fee: Some(16),
                nonce: 0,
                kind: TxKind::Call(Address::with_last_byte(0xf1)),
                data: Bytes::from_static(&[
                    0x22, 0xcf, 0xae, 0xfc, 0x92, 0xe4, 0xed, 0xb9, 0xb0, 0xae, 0x01, 0xa6, 0x3a,
                    0x95, 0xdf, 0x11, 0xf1, 0x27, 0x9b, 0x7b, 0x6b, 0xdd, 0xe4, 0xe0, 0x48, 0xf6,
                    0xec, 0xe8, 0xf8, 0xc8, 0xf2, 0xc2, 0xde, 0x97, 0x54, 0x4a, 0x16, 0x3f, 0x7d,
                    0x30, 0x23, 0x15, 0xee, 0x0f, 0x78, 0x69, 0xfb, 0xdc, 0xfd, 0x86,
                ]),
                ..Default::default()
            },
            ..Default::default()
        };

        assert_eq!(
            alloy_primitives::hex::encode_prefixed(tx.encode_for_l1_fee(1)),
            "0x02f89501801010837a12009400000000000000000000000000000000000000f180b222cfaefc92e4edb9b0ae01a63a95df11f1279b7b6bdde4e048f6ece8f8c8f2c2de97544a163f7d302315ee0f7869fbdcfd86c001a0ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffa0ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
        );
    }

    #[test]
    fn encode_for_l1_fee_sizes_eip2930_request_as_eip1559_like_geth() {
        let tx = MorphTxEnv {
            inner: TxEnv {
                tx_type: TransactionType::Eip2930.into(),
                chain_id: Some(53077),
                gas_limit: 21_000,
                gas_price: 1,
                nonce: 1,
                kind: TxKind::Call(Address::ZERO),
                ..Default::default()
            },
            ..Default::default()
        };

        let encoded = tx.encode_for_l1_fee(53077);
        assert_eq!(encoded.first(), Some(&0x02));

        let decoded = MorphTxEnvelope::decode_2718(&mut encoded.as_ref()).unwrap();
        let MorphTxEnvelope::Eip1559(decoded) = decoded else {
            panic!("geth sizes access-list simulation as DynamicFeeTx, not EIP-2930");
        };
        assert!(decoded.tx().access_list.is_empty());
        assert_eq!(decoded.tx().max_priority_fee_per_gas, 1);
        assert_eq!(decoded.tx().max_fee_per_gas, 1);
    }

    #[test]
    fn encode_for_l1_fee_maps_legacy_gas_price_onto_both_eip1559_caps() {
        let cases: [(&str, MorphTxEnv, usize); 3] = [
            (
                "no fee fields",
                MorphTxEnv {
                    inner: TxEnv {
                        chain_id: Some(2818),
                        gas_limit: 21_000,
                        kind: TxKind::Call(Address::ZERO),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                103,
            ),
            (
                "gasPrice only",
                MorphTxEnv {
                    inner: TxEnv {
                        chain_id: Some(2818),
                        gas_limit: 21_000,
                        gas_price: 1_000_000_000,
                        kind: TxKind::Call(Address::ZERO),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                111,
            ),
            (
                "gasPrice + empty access list",
                MorphTxEnv {
                    inner: TxEnv {
                        tx_type: TransactionType::Eip2930.into(),
                        chain_id: Some(2818),
                        gas_limit: 21_000,
                        gas_price: 1_000_000_000,
                        kind: TxKind::Call(Address::ZERO),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                111,
            ),
        ];

        for (name, tx, geth_len) in cases {
            let encoded = tx.encode_for_l1_fee(2818);
            assert_eq!(
                encoded.first().copied(),
                Some(0x02),
                "{name}: EIP-1559 prefix"
            );
            assert_eq!(
                encoded.len(),
                geth_len,
                "{name}: geth DynamicFee byte length"
            );
        }
    }

    #[test]
    fn encode_for_l1_fee_empty_authorization_list_stays_eip1559() {
        let tx = MorphTxEnv {
            inner: TxEnv {
                tx_type: TransactionType::Eip7702.into(),
                chain_id: Some(53077),
                gas_limit: 100_000,
                gas_price: 20_000_000_000,
                gas_priority_fee: Some(1_000_000_000),
                nonce: 1,
                kind: TxKind::Call(Address::with_last_byte(0xf1)),
                authorization_list: vec![],
                ..Default::default()
            },
            ..Default::default()
        };

        let encoded = tx.encode_for_l1_fee(53077);
        assert_eq!(
            encoded.first(),
            Some(&0x02),
            "empty auth list cannot execute as SetCodeTx; geth sizes it as DynamicFeeTx"
        );
    }

    #[test]
    fn encode_for_l1_fee_authorization_list_without_to_stays_eip1559() {
        let authorization = alloy_eips::eip7702::Authorization {
            chain_id: U256::from(53077),
            address: Address::with_last_byte(0x42),
            nonce: 7,
        };
        let signed_authorization =
            authorization.into_signed(Signature::new(U256::from(1), U256::from(2), true));
        let tx = MorphTxEnv {
            inner: TxEnv {
                tx_type: TransactionType::Eip7702.into(),
                chain_id: Some(53077),
                gas_limit: 100_000,
                gas_price: 20_000_000_000,
                gas_priority_fee: Some(1_000_000_000),
                nonce: 1,
                kind: TxKind::Create,
                authorization_list: vec![Either::Left(signed_authorization)],
                ..Default::default()
            },
            ..Default::default()
        };

        let encoded = tx.encode_for_l1_fee(53077);
        assert_eq!(
            encoded.first(),
            Some(&0x02),
            "SetCodeTx create is invalid; geth falls through to DynamicFeeTx"
        );
    }

    #[test]
    fn encode_for_l1_fee_preserves_eip7702_authorization_list() {
        let authorization = alloy_eips::eip7702::Authorization {
            chain_id: U256::from(53077),
            address: Address::with_last_byte(0x42),
            nonce: 7,
        };
        let signed_authorization =
            authorization.into_signed(Signature::new(U256::from(1), U256::from(2), true));
        let tx = MorphTxEnv {
            inner: TxEnv {
                tx_type: TransactionType::Eip7702.into(),
                chain_id: Some(53077),
                gas_limit: 100_000,
                gas_price: 20_000_000_000,
                gas_priority_fee: Some(1_000_000_000),
                nonce: 1,
                kind: TxKind::Call(Address::with_last_byte(0xf1)),
                authorization_list: vec![Either::Left(signed_authorization.clone())],
                ..Default::default()
            },
            ..Default::default()
        };

        let encoded = tx.encode_for_l1_fee(53077);
        assert_eq!(encoded.first(), Some(&0x04));

        let decoded = MorphTxEnvelope::decode_2718(&mut encoded.as_ref()).unwrap();
        let MorphTxEnvelope::Eip7702(decoded) = decoded else {
            panic!("expected EIP-7702 fallback envelope");
        };
        assert_eq!(decoded.tx().authorization_list, vec![signed_authorization]);
    }

    #[test]
    fn set_access_list_upgrades_legacy_tx_type_like_upstream() {
        let mut tx = MorphTxEnv::default();
        tx.set_access_list(AccessList::default());
        assert_eq!(tx.inner.tx_type, u8::from(TransactionType::Eip2930));
    }

    #[test]
    fn test_encode_for_l1_fee_morph_tx() {
        let tx = MorphTxEnv {
            inner: TxEnv {
                tx_type: MORPH_TX_TYPE_ID,
                chain_id: Some(53077),
                gas_limit: 21_000,
                gas_price: 1,
                nonce: 1,
                kind: TxKind::Call(Address::ZERO),
                ..Default::default()
            },
            fee_token_id: Some(1),
            fee_limit: Some(U256::from(1000)),
            ..Default::default()
        };
        assert!(!tx.encode_for_l1_fee(53077).is_empty());
    }

    fn sample_signed_authorization() -> SignedAuthorization {
        alloy_eips::eip7702::Authorization {
            chain_id: U256::from(53077),
            address: Address::with_last_byte(0x42),
            nonce: 7,
        }
        .into_signed(Signature::new(U256::from(1), U256::from(2), true))
    }

    fn morph_v2_tx_env(
        version: Option<u8>,
        authorization: Either<SignedAuthorization, RecoveredAuthorization>,
    ) -> MorphTxEnv {
        MorphTxEnv {
            inner: TxEnv {
                tx_type: MORPH_TX_TYPE_ID,
                chain_id: Some(53077),
                gas_limit: 100_000,
                gas_price: 20_000_000_000,
                gas_priority_fee: Some(1_000_000_000),
                nonce: 1,
                kind: TxKind::Call(Address::with_last_byte(0xf1)),
                authorization_list: vec![authorization],
                ..Default::default()
            },
            version,
            fee_token_id: Some(1),
            fee_limit: Some(U256::from(1000)),
            ..Default::default()
        }
    }

    /// The simulated MorphTx V2 envelope must carry the authorization list so
    /// `eth_estimateGas` / `eth_call` size the L1 data fee like geth's
    /// `asUnsignedMorphTx`; dropping it would under-price the transaction.
    #[test]
    fn encode_for_l1_fee_morph_tx_v2_includes_authorization_list() {
        let signed_authorization = sample_signed_authorization();
        let tx = morph_v2_tx_env(
            Some(MORPH_TX_VERSION_2),
            Either::Left(signed_authorization.clone()),
        );

        let encoded = tx.encode_for_l1_fee(53077);
        assert_eq!(encoded[0], MORPH_TX_TYPE_ID);
        assert_eq!(encoded[1], MORPH_TX_VERSION_2);

        let decoded = MorphTxEnvelope::decode_2718(&mut encoded.as_ref()).unwrap();
        let MorphTxEnvelope::Morph(decoded) = decoded else {
            panic!("expected MorphTx envelope");
        };
        assert_eq!(decoded.tx().version, MORPH_TX_VERSION_2);
        assert_eq!(decoded.tx().fee_token_id, 1);
        assert_eq!(decoded.tx().authorization_list, vec![signed_authorization]);

        // Sanity: the list actually contributes bytes versus the V1 shape.
        let v1 = MorphTxEnv {
            version: Some(MORPH_TX_VERSION_1),
            inner: TxEnv {
                authorization_list: vec![],
                ..tx.inner.clone()
            },
            ..tx
        };
        assert!(encoded.len() > v1.encode_for_l1_fee(53077).len());
    }

    #[test]
    fn encode_for_l1_fee_morph_tx_version_fallback_picks_v2_with_authorizations() {
        let tx = morph_v2_tx_env(None, Either::Left(sample_signed_authorization()));

        let encoded = tx.encode_for_l1_fee(53077);
        let decoded = MorphTxEnvelope::decode_2718(&mut encoded.as_ref()).unwrap();
        let MorphTxEnvelope::Morph(decoded) = decoded else {
            panic!("expected MorphTx envelope");
        };
        assert_eq!(decoded.tx().version, MORPH_TX_VERSION_2);
        assert_eq!(decoded.tx().authorization_list.len(), 1);

        // Without a list the fallback stays V1.
        let no_list = MorphTxEnv {
            inner: TxEnv {
                authorization_list: vec![],
                ..tx.inner.clone()
            },
            ..tx
        };
        let encoded = no_list.encode_for_l1_fee(53077);
        assert_eq!(encoded[1], MORPH_TX_VERSION_1);
    }

    #[test]
    fn encode_for_l1_fee_morph_tx_v2_recovered_authorization_uses_placeholder_signature() {
        let recovered = RecoveredAuthorization::new_unchecked(
            alloy_eips::eip7702::Authorization {
                chain_id: U256::from(53077),
                address: Address::with_last_byte(0x42),
                nonce: 7,
            },
            RecoveredAuthority::Valid(Address::with_last_byte(0x99)),
        );
        let tx = morph_v2_tx_env(Some(MORPH_TX_VERSION_2), Either::Right(recovered));

        let encoded = tx.encode_for_l1_fee(53077);
        let decoded = MorphTxEnvelope::decode_2718(&mut encoded.as_ref()).unwrap();
        let MorphTxEnvelope::Morph(decoded) = decoded else {
            panic!("expected MorphTx envelope");
        };
        let list = decoded.tx().authorization_list.clone();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].nonce, 7);
        // go-ethereum's placeholder: r = s = 0xff..ff, yParity = 1
        assert_eq!(list[0].r(), U256::MAX);
        assert_eq!(list[0].s(), U256::MAX);
    }

    #[test]
    fn from_recovered_tx_morph_v2_populates_authorization_list_and_version() {
        use alloy_consensus::Signed;

        let signed_authorization = sample_signed_authorization();
        let morph_tx = TxMorph {
            chain_id: 53077,
            nonce: 1,
            gas_limit: 100_000,
            max_fee_per_gas: 20_000_000_000,
            max_priority_fee_per_gas: 1_000_000_000,
            to: TxKind::Call(Address::with_last_byte(0xf1)),
            value: U256::ZERO,
            access_list: AccessList::default(),
            input: Bytes::new(),
            version: MORPH_TX_VERSION_2,
            fee_token_id: 0,
            fee_limit: U256::ZERO,
            reference: None,
            memo: None,
            authorization_list: vec![signed_authorization.clone()],
        };
        let envelope = MorphTxEnvelope::Morph(Signed::new_unchecked(
            morph_tx,
            Signature::new(U256::from(1), U256::from(2), false),
            B256::ZERO,
        ));

        let env = MorphTxEnv::from_recovered_tx(&envelope, Address::with_last_byte(0x01));
        assert_eq!(env.version, Some(MORPH_TX_VERSION_2));
        assert_eq!(env.inner.tx_type, MORPH_TX_TYPE_ID);
        assert_eq!(env.inner.authorization_list.len(), 1);
        match &env.inner.authorization_list[0] {
            Either::Right(recovered) => {
                let (authorization, _authority) = recovered.clone().into_parts();
                assert_eq!(&authorization, signed_authorization.inner());
            }
            other => panic!("expected a recovered authorization, got {other:?}"),
        }
    }

    #[test]
    fn encode_simulated_tx_for_l1_fee_uses_full_placeholder_sig_without_mutating_tx() {
        use alloy_consensus::{TxEip1559, TxEip2930, TxEip7702, TxLegacy};
        use alloy_eips::{
            eip2718::Decodable2718,
            eip7702::{Authorization, SignedAuthorization},
        };
        use alloy_primitives::{Sealed, address};
        use morph_primitives::TxL1Msg;

        let chain_id = 2818u64;
        let signer = address!("0000000000000000000000000000000000000001");
        let to = address!("0000000000000000000000000000000000000002");
        let input = Bytes::from(vec![0xab; 64]);
        let zero_sig = Signature::new(U256::ZERO, U256::ZERO, false);
        let placeholder_sig = Signature::new(U256::MAX, U256::MAX, true);
        let auth: SignedAuthorization = Authorization {
            chain_id: U256::from(chain_id),
            address: address!("0000000000000000000000000000000000000042"),
            nonce: 1,
        }
        .into_signed(Signature::new(U256::from(1u64), U256::from(2u64), true));
        let sig_of = |env: &MorphTxEnvelope| match env {
            MorphTxEnvelope::Legacy(s) => Some(*s.signature()),
            MorphTxEnvelope::Eip2930(s) => Some(*s.signature()),
            MorphTxEnvelope::Eip1559(s) => Some(*s.signature()),
            MorphTxEnvelope::Eip7702(s) => Some(*s.signature()),
            MorphTxEnvelope::Morph(s) => Some(*s.signature()),
            MorphTxEnvelope::L1Msg(_) => None,
        };

        let cases = [
            (
                "legacy",
                MorphTxEnvelope::Legacy(Signed::new_unchecked(
                    TxLegacy {
                        chain_id: Some(chain_id),
                        gas_price: 2_000_000_000,
                        gas_limit: 50_000,
                        to: TxKind::Call(to),
                        input: input.clone(),
                        ..Default::default()
                    },
                    zero_sig,
                    B256::ZERO,
                )),
                false,
            ),
            (
                "eip2930",
                MorphTxEnvelope::Eip2930(Signed::new_unchecked(
                    TxEip2930 {
                        chain_id,
                        gas_price: 2_000_000_000,
                        gas_limit: 50_000,
                        to: TxKind::Call(to),
                        input: input.clone(),
                        ..Default::default()
                    },
                    zero_sig,
                    B256::ZERO,
                )),
                false,
            ),
            (
                "eip1559",
                MorphTxEnvelope::Eip1559(Signed::new_unchecked(
                    TxEip1559 {
                        chain_id,
                        gas_limit: 50_000,
                        max_fee_per_gas: 2_000_000_000,
                        max_priority_fee_per_gas: 1_000_000_000,
                        to: TxKind::Call(to),
                        input: input.clone(),
                        ..Default::default()
                    },
                    zero_sig,
                    B256::ZERO,
                )),
                true,
            ),
            (
                "eip7702",
                MorphTxEnvelope::Eip7702(Signed::new_unchecked(
                    TxEip7702 {
                        chain_id,
                        gas_limit: 80_000,
                        max_fee_per_gas: 2_000_000_000,
                        max_priority_fee_per_gas: 1_000_000_000,
                        to,
                        authorization_list: vec![auth.clone()],
                        input: input.clone(),
                        ..Default::default()
                    },
                    zero_sig,
                    B256::ZERO,
                )),
                false,
            ),
            (
                "morph_v1",
                MorphTxEnvelope::Morph(Signed::new_unchecked(
                    TxMorph {
                        chain_id,
                        gas_limit: 50_000,
                        max_fee_per_gas: 2_000_000_000,
                        max_priority_fee_per_gas: 1_000_000_000,
                        to: TxKind::Call(to),
                        input: input.clone(),
                        fee_token_id: 1,
                        fee_limit: U256::from(10_000u64),
                        version: MORPH_TX_VERSION_1,
                        ..Default::default()
                    },
                    zero_sig,
                    B256::ZERO,
                )),
                true,
            ),
            (
                "morph_v2",
                MorphTxEnvelope::Morph(Signed::new_unchecked(
                    TxMorph {
                        chain_id,
                        gas_limit: 80_000,
                        max_fee_per_gas: 2_000_000_000,
                        max_priority_fee_per_gas: 1_000_000_000,
                        to: TxKind::Call(to),
                        input: input.clone(),
                        fee_token_id: 1,
                        version: MORPH_TX_VERSION_2,
                        authorization_list: vec![auth],
                        ..Default::default()
                    },
                    zero_sig,
                    B256::ZERO,
                )),
                false,
            ),
        ];

        for (label, tx, compare_tx_env) in cases {
            let sized = encode_simulated_tx_for_l1_fee(&tx);
            assert_eq!(sized.len(), tx.encoded_2718().len() + 64, "{label}");
            let decoded = MorphTxEnvelope::decode_2718(&mut sized.as_ref()).unwrap();
            assert_eq!(sig_of(&decoded), Some(placeholder_sig), "{label}");
            assert_eq!(sig_of(&tx), Some(zero_sig), "{label}");
            if compare_tx_env {
                let env_encoded =
                    MorphTxEnv::from_recovered_tx(&tx, signer).encode_for_l1_fee(chain_id);
                assert_eq!(sized, env_encoded, "{label}");
            }
        }

        let l1_msg = MorphTxEnvelope::L1Msg(Sealed::new_unchecked(
            TxL1Msg {
                queue_index: 1,
                gas_limit: 50_000,
                to,
                input,
                ..Default::default()
            },
            B256::ZERO,
        ));
        assert_eq!(
            encode_simulated_tx_for_l1_fee(&l1_msg),
            Bytes::from(l1_msg.encoded_2718())
        );
    }
}
