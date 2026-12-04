//! Pool transaction type for Morph L2.

use alloy_consensus::{
    BlobTransactionValidationError, Transaction as _, Typed2718, transaction::Recovered,
    transaction::TxHashRef,
};
use alloy_eips::{
    eip2930::AccessList, eip7594::BlobTransactionSidecarVariant, eip7702::SignedAuthorization,
};
use alloy_primitives::{Address, B256, Bytes, TxHash, TxKind, U256};
use c_kzg::KzgSettings;
use core::fmt::Debug;
use morph_primitives::{MorphTxEnvelope, MorphTxType};
use reth_primitives_traits::InMemorySize;
use reth_transaction_pool::{
    EthBlobTransactionSidecar, EthPoolTransaction, EthPooledTransaction, PoolTransaction,
    PriceBumpConfig,
};
use std::sync::{Arc, OnceLock};

/// Pool transaction for Morph L2.
///
/// This type wraps the actual transaction and caches values that are frequently used by the pool.
/// It provides efficient access to encoded transaction bytes for L1 fee calculation.
#[derive(Debug, Clone, derive_more::Deref)]
pub struct MorphPooledTransaction {
    #[deref]
    inner: EthPooledTransaction<MorphTxEnvelope>,

    /// Maximum amount of **ETH** this transaction can debit from the sender.
    ///
    /// Equal to `inner.cost` for every transaction that pays gas in ETH. For a MorphTx
    /// (`0x7F`) with `fee_token_id > 0` the gas fee is settled in an ERC20 token, so the
    /// only ETH the sender must hold is `value`. See [`PoolTransaction::cost`].
    cost: U256,

    /// Cached EIP-2718 encoded bytes of the transaction, lazily computed.
    encoded_2718: OnceLock<Bytes>,
}

impl MorphPooledTransaction {
    /// Create a new instance of [`MorphPooledTransaction`].
    pub fn new(transaction: Recovered<MorphTxEnvelope>, encoded_length: usize) -> Self {
        let uses_token_fee = transaction.fee_token_id().is_some_and(|id| id > 0);
        let inner = EthPooledTransaction::new(transaction, encoded_length);
        // Gas is paid in an ERC20 token, so the ETH-denominated cost is `value` alone.
        // Mirrors go-ethereum's `executableTxFilter`, which sets `txCost = nil` for
        // `IsMorphTxWithAltFee()` and only requires `costLimit >= value`
        // (core/tx_pool.go:1657-1698).
        let cost = if uses_token_fee {
            inner.transaction().value()
        } else {
            inner.cost
        };

        Self {
            inner,
            cost,
            encoded_2718: Default::default(),
        }
    }

    /// Returns lazily computed EIP-2718 encoded bytes of the transaction.
    pub fn encoded_2718(&self) -> &Bytes {
        self.encoded_2718
            .get_or_init(|| self.inner.transaction().rlp())
    }

    /// Returns true if this is an L1 message transaction.
    pub fn is_l1_message(&self) -> bool {
        self.inner.transaction().is_l1_msg()
    }

    /// Returns the queue index for L1 message transactions.
    pub fn queue_index(&self) -> Option<u64> {
        self.inner.transaction().queue_index()
    }

    /// Returns true if this is a Morph transaction.
    pub fn is_morph_tx(&self) -> bool {
        self.inner.transaction().tx_type() == MorphTxType::Morph
    }
}

impl PoolTransaction for MorphPooledTransaction {
    type TryFromConsensusError = <MorphTxEnvelope as TryFrom<MorphTxEnvelope>>::Error;
    type Consensus = MorphTxEnvelope;
    type Pooled = MorphTxEnvelope;

    fn clone_into_consensus(&self) -> Recovered<Self::Consensus> {
        self.inner.transaction().clone()
    }

    fn consensus_ref(&self) -> Recovered<&Self::Consensus> {
        self.inner.transaction().as_recovered_ref()
    }

    fn into_consensus(self) -> Recovered<Self::Consensus> {
        self.inner.transaction
    }

    fn from_pooled(tx: Recovered<Self::Pooled>) -> Self {
        let encoded_len = alloy_eips::eip2718::Encodable2718::encode_2718_len(&tx);
        Self::new(tx, encoded_len)
    }

    fn hash(&self) -> &TxHash {
        self.inner.transaction.tx_hash()
    }

    fn sender(&self) -> Address {
        self.inner.transaction.signer()
    }

    fn sender_ref(&self) -> &Address {
        self.inner.transaction.signer_ref()
    }

    /// Maximum amount of ETH this transaction can debit from the sender.
    ///
    /// The pool compares this against the sender's **ETH** balance to decide whether a
    /// transaction is spendable (`ENOUGH_BALANCE` in `TxState`), which in turn decides
    /// whether it lands in the pending or the queued sub-pool. Returning the inherited
    /// `gas_limit * max_fee_per_gas + value` for a token-fee MorphTx would strand every
    /// zero-ETH token payer in the queued sub-pool, where `best_transactions()` never
    /// sees them — the exact user morph's ERC20 gas payment exists for. Token
    /// affordability is validated separately by `MorphTransactionValidator`.
    fn cost(&self) -> &U256 {
        &self.cost
    }

    fn encoded_length(&self) -> usize {
        self.inner.encoded_length
    }

    fn is_replacement_underpriced(
        &self,
        replacement: &Self,
        price_bumps: &PriceBumpConfig,
    ) -> bool {
        // Enforce the configured price bump uniformly on `priority_fee_or_price()` (`gas_price`
        // for Legacy/EIP-2930, `max_priority_fee_per_gas` for EIP-1559/EIP-7702/MorphTx),
        // matching `morph-geth`'s `GasTipCapCmp` rule. Upstream `PriceBumpConfig` skips the
        // priority-fee check whenever either side reports `max_priority_fee_per_gas == 0`
        // (including Legacy `None` and dynamic-fee `tip == 0`), which on Morph's low base fee
        // would let a `tip == 0` or low-tip dynamic-fee tx downgrade the effective fee of a
        // `tip > 0` or Legacy tx.
        let price_bump = price_bumps.price_bump(self.ty());
        let required_tip = U256::from(self.priority_fee_or_price())
            .saturating_mul(U256::from(100u64) + U256::from(price_bump))
            .div_ceil(U256::from(100u64));
        if U256::from(replacement.priority_fee_or_price()) < required_tip {
            return true;
        }
        price_bumps.is_replacement_underpriced(self, replacement)
    }
}

impl Typed2718 for MorphPooledTransaction {
    fn ty(&self) -> u8 {
        self.inner.ty()
    }
}

impl InMemorySize for MorphPooledTransaction {
    fn size(&self) -> usize {
        self.inner.size()
    }
}

impl alloy_consensus::Transaction for MorphPooledTransaction {
    fn chain_id(&self) -> Option<u64> {
        self.inner.chain_id()
    }

    fn nonce(&self) -> u64 {
        self.inner.nonce()
    }

    fn gas_limit(&self) -> u64 {
        self.inner.gas_limit()
    }

    fn gas_price(&self) -> Option<u128> {
        self.inner.gas_price()
    }

    fn max_fee_per_gas(&self) -> u128 {
        self.inner.max_fee_per_gas()
    }

    fn max_priority_fee_per_gas(&self) -> Option<u128> {
        self.inner.max_priority_fee_per_gas()
    }

    fn max_fee_per_blob_gas(&self) -> Option<u128> {
        self.inner.max_fee_per_blob_gas()
    }

    fn priority_fee_or_price(&self) -> u128 {
        self.inner.priority_fee_or_price()
    }

    fn effective_gas_price(&self, base_fee: Option<u64>) -> u128 {
        self.inner.effective_gas_price(base_fee)
    }

    fn is_dynamic_fee(&self) -> bool {
        self.inner.is_dynamic_fee()
    }

    fn kind(&self) -> TxKind {
        self.inner.kind()
    }

    fn is_create(&self) -> bool {
        self.inner.is_create()
    }

    fn value(&self) -> U256 {
        self.inner.value()
    }

    fn input(&self) -> &Bytes {
        self.inner.input()
    }

    fn access_list(&self) -> Option<&AccessList> {
        self.inner.access_list()
    }

    fn blob_versioned_hashes(&self) -> Option<&[B256]> {
        self.inner.blob_versioned_hashes()
    }

    fn authorization_list(&self) -> Option<&[SignedAuthorization]> {
        self.inner.authorization_list()
    }
}

impl EthPoolTransaction for MorphPooledTransaction {
    fn take_blob(&mut self) -> EthBlobTransactionSidecar {
        EthBlobTransactionSidecar::None
    }

    fn try_into_pooled_eip4844(
        self,
        _sidecar: Arc<BlobTransactionSidecarVariant>,
    ) -> Option<Recovered<Self::Pooled>> {
        None
    }

    fn try_from_eip4844(
        _tx: Recovered<Self::Consensus>,
        _sidecar: BlobTransactionSidecarVariant,
    ) -> Option<Self> {
        None
    }

    fn validate_blob(
        &self,
        _sidecar: &BlobTransactionSidecarVariant,
        _settings: &KzgSettings,
    ) -> Result<(), BlobTransactionValidationError> {
        Err(BlobTransactionValidationError::NotBlobTransaction(
            self.ty(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{Sealed, Signed, Transaction, TxLegacy};
    use alloy_eips::Encodable2718;
    use alloy_eips::eip4844::BlobTransactionSidecar;
    use alloy_primitives::{Bytes, Signature, U256};
    use morph_primitives::transaction::TxL1Msg;
    use reth_transaction_pool::PoolTransaction;

    fn create_legacy_pooled_tx() -> MorphPooledTransaction {
        let tx = TxLegacy {
            chain_id: Some(1337),
            nonce: 5,
            gas_price: 1_000_000_000,
            gas_limit: 21000,
            to: TxKind::Call(Address::repeat_byte(0x01)),
            value: U256::from(100u64),
            input: Bytes::new(),
        };
        let sig = Signature::test_signature();
        let envelope = MorphTxEnvelope::Legacy(Signed::new_unhashed(tx, sig));
        let recovered = Recovered::new_unchecked(envelope, Address::repeat_byte(0xaa));
        let len = recovered.encode_2718_len();
        MorphPooledTransaction::new(recovered, len)
    }

    fn create_l1_msg_pooled_tx(queue_index: u64) -> MorphPooledTransaction {
        let tx = TxL1Msg {
            queue_index,
            gas_limit: 21000,
            to: Address::ZERO,
            value: U256::ZERO,
            input: Bytes::default(),
            sender: Address::repeat_byte(0xbb),
        };
        let envelope = MorphTxEnvelope::L1Msg(Sealed::new(tx));
        let recovered = Recovered::new_unchecked(envelope, Address::repeat_byte(0xbb));
        let len = recovered.encode_2718_len();
        MorphPooledTransaction::new(recovered, len)
    }

    fn create_morph_pooled_tx() -> MorphPooledTransaction {
        use morph_primitives::TxMorph;
        let tx = TxMorph {
            chain_id: 1337,
            nonce: 0,
            gas_limit: 21000,
            max_fee_per_gas: 2_000_000_000,
            max_priority_fee_per_gas: 1_000_000_000,
            to: TxKind::Call(Address::repeat_byte(0x02)),
            value: U256::ZERO,
            access_list: Default::default(),
            version: 0,
            fee_token_id: 1,
            fee_limit: U256::from(1000u64),
            reference: None,
            memo: None,
            authorization_list: Vec::new(),
            input: Bytes::new(),
        };
        let sig = Signature::test_signature();
        let envelope = MorphTxEnvelope::Morph(Signed::new_unhashed(tx, sig));
        let recovered = Recovered::new_unchecked(envelope, Address::repeat_byte(0xcc));
        let len = recovered.encode_2718_len();
        MorphPooledTransaction::new(recovered, len)
    }

    #[test]
    fn test_is_l1_message() {
        let l1_tx = create_l1_msg_pooled_tx(0);
        assert!(l1_tx.is_l1_message());
        assert_eq!(l1_tx.queue_index(), Some(0));

        let legacy_tx = create_legacy_pooled_tx();
        assert!(!legacy_tx.is_l1_message());
        assert_eq!(legacy_tx.queue_index(), None);
    }

    #[test]
    fn test_is_morph_tx() {
        let morph_tx = create_morph_pooled_tx();
        assert!(morph_tx.is_morph_tx());

        let legacy_tx = create_legacy_pooled_tx();
        assert!(!legacy_tx.is_morph_tx());
    }

    #[test]
    fn test_pool_transaction_sender() {
        let tx = create_legacy_pooled_tx();
        assert_eq!(tx.sender(), Address::repeat_byte(0xaa));
    }

    #[test]
    fn test_pool_transaction_nonce() {
        let tx = create_legacy_pooled_tx();
        assert_eq!(tx.nonce(), 5);
    }

    #[test]
    fn test_pool_transaction_value() {
        let tx = create_legacy_pooled_tx();
        assert_eq!(tx.value(), U256::from(100u64));
    }

    #[test]
    fn test_pool_transaction_gas_limit() {
        let tx = create_legacy_pooled_tx();
        assert_eq!(tx.gas_limit(), 21000);
    }

    #[test]
    fn test_encoded_2718_is_cached() {
        let tx = create_legacy_pooled_tx();
        let bytes1 = tx.encoded_2718().clone();
        let bytes2 = tx.encoded_2718().clone();
        assert_eq!(bytes1, bytes2, "cached encoding should be identical");
        assert!(!bytes1.is_empty());
    }

    #[test]
    fn test_from_pooled_roundtrip() {
        let original = create_legacy_pooled_tx();
        let hash = *original.hash();
        let sender = original.sender();

        let consensus = original.into_consensus();
        assert_eq!(consensus.signer(), sender);

        let recreated = MorphPooledTransaction::from_pooled(consensus);
        assert_eq!(*recreated.hash(), hash);
        assert_eq!(recreated.sender(), sender);
    }

    #[test]
    fn test_take_blob_returns_none() {
        let mut tx = create_legacy_pooled_tx();
        let blob = tx.take_blob();
        assert!(matches!(blob, EthBlobTransactionSidecar::None));
    }

    #[test]
    fn test_try_into_pooled_eip4844_returns_none() {
        let tx = create_legacy_pooled_tx();
        let sidecar = Arc::new(BlobTransactionSidecarVariant::Eip4844(
            BlobTransactionSidecar::default(),
        ));
        let result = tx.try_into_pooled_eip4844(sidecar);
        assert!(result.is_none());
    }

    #[test]
    fn test_try_from_eip4844_returns_none() {
        // Morph doesn't support blob transactions, so try_from_eip4844 always returns None
        let tx = create_legacy_pooled_tx();
        let recovered = tx.into_consensus();
        let sidecar = BlobTransactionSidecar::default();
        let result = MorphPooledTransaction::try_from_eip4844(
            recovered,
            BlobTransactionSidecarVariant::Eip4844(sidecar),
        );
        assert!(result.is_none());
    }

    #[test]
    fn test_encoded_length_matches() {
        let tx = create_legacy_pooled_tx();
        // encoded_length is set during construction
        assert!(tx.encoded_length() > 0);
    }

    fn create_eip1559_pooled_tx(
        max_fee_per_gas: u128,
        max_priority_fee_per_gas: u128,
    ) -> MorphPooledTransaction {
        use alloy_consensus::TxEip1559;
        let tx = TxEip1559 {
            chain_id: 1337,
            nonce: 0,
            gas_limit: 21_000,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            to: TxKind::Call(Address::repeat_byte(0x02)),
            value: U256::ZERO,
            access_list: Default::default(),
            input: Bytes::new(),
        };
        let sig = Signature::test_signature();
        let envelope = MorphTxEnvelope::Eip1559(Signed::new_unhashed(tx, sig));
        let recovered = Recovered::new_unchecked(envelope, Address::repeat_byte(0xaa));
        let len = recovered.encode_2718_len();
        MorphPooledTransaction::new(recovered, len)
    }

    fn create_morph_pooled_tx_with_fees(
        max_fee_per_gas: u128,
        max_priority_fee_per_gas: u128,
    ) -> MorphPooledTransaction {
        use morph_primitives::TxMorph;
        let tx = TxMorph {
            chain_id: 1337,
            nonce: 0,
            gas_limit: 21_000,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            to: TxKind::Call(Address::repeat_byte(0x02)),
            value: U256::ZERO,
            access_list: Default::default(),
            version: 0,
            fee_token_id: 1,
            fee_limit: U256::from(1000u64),
            reference: None,
            memo: None,
            authorization_list: Vec::new(),
            input: Bytes::new(),
        };
        let sig = Signature::test_signature();
        let envelope = MorphTxEnvelope::Morph(Signed::new_unhashed(tx, sig));
        let recovered = Recovered::new_unchecked(envelope, Address::repeat_byte(0xaa));
        let len = recovered.encode_2718_len();
        MorphPooledTransaction::new(recovered, len)
    }

    fn create_eip7702_pooled_tx(
        max_fee_per_gas: u128,
        max_priority_fee_per_gas: u128,
    ) -> MorphPooledTransaction {
        use alloy_consensus::TxEip7702;
        let tx = TxEip7702 {
            chain_id: 1337,
            nonce: 0,
            gas_limit: 21_000,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            to: Address::repeat_byte(0x02),
            value: U256::ZERO,
            access_list: Default::default(),
            authorization_list: Vec::new(),
            input: Bytes::new(),
        };
        let sig = Signature::test_signature();
        let envelope = MorphTxEnvelope::Eip7702(Signed::new_unhashed(tx, sig));
        let recovered = Recovered::new_unchecked(envelope, Address::repeat_byte(0xaa));
        let len = recovered.encode_2718_len();
        MorphPooledTransaction::new(recovered, len)
    }

    fn create_legacy_pooled_tx_with_gas_price(gas_price: u128) -> MorphPooledTransaction {
        let tx = TxLegacy {
            chain_id: Some(1337),
            nonce: 0,
            gas_price,
            gas_limit: 21_000,
            to: TxKind::Call(Address::repeat_byte(0x02)),
            value: U256::ZERO,
            input: Bytes::new(),
        };
        let sig = Signature::test_signature();
        let envelope = MorphTxEnvelope::Legacy(Signed::new_unhashed(tx, sig));
        let recovered = Recovered::new_unchecked(envelope, Address::repeat_byte(0xaa));
        let len = recovered.encode_2718_len();
        MorphPooledTransaction::new(recovered, len)
    }

    fn create_morph_pooled_tx_with(fee_token_id: u16, value: U256) -> MorphPooledTransaction {
        use morph_primitives::TxMorph;
        let tx = TxMorph {
            chain_id: 1337,
            nonce: 0,
            gas_limit: 21000,
            max_fee_per_gas: 2_000_000_000,
            max_priority_fee_per_gas: 1_000_000_000,
            to: TxKind::Call(Address::repeat_byte(0x02)),
            value,
            access_list: Default::default(),
            version: 0,
            fee_token_id,
            fee_limit: U256::from(1000u64),
            reference: None,
            memo: None,
            authorization_list: Vec::new(),
            input: Bytes::new(),
        };
        let sig = Signature::test_signature();
        let envelope = MorphTxEnvelope::Morph(Signed::new_unhashed(tx, sig));
        let recovered = Recovered::new_unchecked(envelope, Address::repeat_byte(0xcc));
        let len = recovered.encode_2718_len();
        MorphPooledTransaction::new(recovered, len)
    }

    #[test]
    fn test_replacement_rejects_zero_tip_downgrade_from_positive_tip() {
        let bumps = PriceBumpConfig::default();

        // EIP-1559 (tip > 0) -> EIP-1559 / MorphTx / EIP-7702 (tip == 0) with bumped maxFee
        let existing_1559 = create_eip1559_pooled_tx(10_000_000_000, 5_000_000_000);
        let zero_tip_1559 = create_eip1559_pooled_tx(20_000_000_000, 0);
        let zero_tip_morph = create_morph_pooled_tx_with_fees(20_000_000_000, 0);
        let zero_tip_7702 = create_eip7702_pooled_tx(20_000_000_000, 0);

        assert!(existing_1559.is_replacement_underpriced(&zero_tip_1559, &bumps));
        assert!(existing_1559.is_replacement_underpriced(&zero_tip_morph, &bumps));
        assert!(existing_1559.is_replacement_underpriced(&zero_tip_7702, &bumps));

        // MorphTx (tip > 0) -> MorphTx / EIP-1559 (tip == 0)
        let existing_morph = create_morph_pooled_tx_with_fees(10_000_000_000, 5_000_000_000);
        assert!(existing_morph.is_replacement_underpriced(&zero_tip_morph, &bumps));
        assert!(existing_morph.is_replacement_underpriced(&zero_tip_1559, &bumps));

        // EIP-7702 (tip > 0) -> EIP-7702 / EIP-1559 (tip == 0)
        let existing_7702 = create_eip7702_pooled_tx(10_000_000_000, 5_000_000_000);
        assert!(existing_7702.is_replacement_underpriced(&zero_tip_7702, &bumps));
        assert!(existing_7702.is_replacement_underpriced(&zero_tip_1559, &bumps));
    }

    #[test]
    fn test_replacement_preserves_valid_bumps_zero_to_zero_and_legacy() {
        let bumps = PriceBumpConfig::default();

        // 0-tip -> 0-tip with >= 10% maxFee bump is still allowed
        let zero_1559 = create_eip1559_pooled_tx(1_000_000, 0);
        let zero_1559_bumped = create_eip1559_pooled_tx(1_100_000, 0);
        let zero_1559_low = create_eip1559_pooled_tx(1_099_999, 0);
        assert!(!zero_1559.is_replacement_underpriced(&zero_1559_bumped, &bumps));
        assert!(zero_1559.is_replacement_underpriced(&zero_1559_low, &bumps));

        let zero_morph = create_morph_pooled_tx_with_fees(1_000_000, 0);
        let zero_morph_bumped = create_morph_pooled_tx_with_fees(1_100_000, 0);
        assert!(!zero_morph.is_replacement_underpriced(&zero_morph_bumped, &bumps));

        // 0-tip -> positive-tip with >= 10% maxFee bump is allowed
        let pos_1559_bumped = create_eip1559_pooled_tx(1_100_000, 100_000);
        assert!(!zero_1559.is_replacement_underpriced(&pos_1559_bumped, &bumps));

        // positive-tip -> positive-tip requires >= 10% bump on both maxFee and tip
        let existing = create_eip1559_pooled_tx(10_000_000, 2_000_000);
        let good_bump = create_eip1559_pooled_tx(11_000_000, 2_200_000);
        let low_tip_bump = create_eip1559_pooled_tx(11_000_000, 2_199_999);
        assert!(!existing.is_replacement_underpriced(&good_bump, &bumps));
        assert!(existing.is_replacement_underpriced(&low_tip_bump, &bumps));

        // EIP-1559 (tip > 0) -> Legacy (gasPrice >= 1.1x maxFee) is allowed
        let legacy_bumped = create_legacy_pooled_tx_with_gas_price(11_000_000);
        assert!(!existing.is_replacement_underpriced(&legacy_bumped, &bumps));

        // Legacy -> EIP-1559 / MorphTx must bump `priority_fee_or_price()` (`gasPrice -> tip`)
        // as well as `maxFeePerGas`, preventing effective-fee downgrades on Morph's low base fee.
        let legacy = create_legacy_pooled_tx_with_gas_price(10_000_000);
        let eip1559_low_tip_from_legacy = create_eip1559_pooled_tx(11_000_000, 2_000_000);
        let morph_low_tip_from_legacy = create_morph_pooled_tx_with_fees(11_000_000, 2_000_000);
        assert!(legacy.is_replacement_underpriced(&eip1559_low_tip_from_legacy, &bumps));
        assert!(legacy.is_replacement_underpriced(&morph_low_tip_from_legacy, &bumps));

        let eip1559_bumped_from_legacy = create_eip1559_pooled_tx(11_000_000, 11_000_000);
        let morph_bumped_from_legacy = create_morph_pooled_tx_with_fees(11_000_000, 11_000_000);
        assert!(!legacy.is_replacement_underpriced(&eip1559_bumped_from_legacy, &bumps));
        assert!(!legacy.is_replacement_underpriced(&morph_bumped_from_legacy, &bumps));

        // Legacy (0 gasPrice) -> EIP-1559 (0 tip, bumped maxFee) is allowed
        let zero_legacy = create_legacy_pooled_tx_with_gas_price(0);
        assert!(!zero_legacy.is_replacement_underpriced(&zero_1559_bumped, &bumps));

        // Astronomical tips near `u128::MAX` do not wrap/saturate down below the existing tip.
        let max_tip = create_morph_pooled_tx_with_fees(u128::MAX, u128::MAX);
        let lower_tip = create_morph_pooled_tx_with_fees(u128::MAX, u128::MAX / 50);
        assert!(max_tip.is_replacement_underpriced(&lower_tip, &bumps));
        assert!(max_tip.is_replacement_underpriced(&max_tip, &bumps));
    }

    /// A MorphTx paying gas in an ERC20 token must report an ETH cost of `value` only.
    ///
    /// The pool compares `cost()` against the sender's ETH balance to set the
    /// `ENOUGH_BALANCE` state bit, which decides pending vs. queued. Charging the
    /// ETH gas budget here would strand every zero-ETH token payer in the queued
    /// sub-pool, where the block builder never sees them.
    #[test]
    fn token_fee_morph_tx_cost_excludes_eth_gas_budget() {
        let value = U256::from(7u64);
        let tx = create_morph_pooled_tx_with(1, value);

        assert_eq!(*tx.cost(), value);

        // The inherited ETH gas budget would have been orders of magnitude larger.
        let eth_gas_budget = U256::from(21_000u64) * U256::from(2_000_000_000u64);
        assert!(*tx.cost() < eth_gas_budget);
    }

    /// `fee_token_id == 0` is the ETH-fee MorphTx path (reference/memo only), so it keeps
    /// the inherited `gas_limit * max_fee_per_gas + value` cost.
    #[test]
    fn eth_fee_morph_tx_keeps_full_cost() {
        let value = U256::from(7u64);
        let tx = create_morph_pooled_tx_with(0, value);

        let expected = U256::from(21_000u64) * U256::from(2_000_000_000u64) + value;
        assert_eq!(*tx.cost(), expected);
    }

    /// Non-MorphTx transactions are untouched by the token-fee carve-out.
    #[test]
    fn legacy_tx_keeps_full_cost() {
        let tx = create_legacy_pooled_tx();
        let expected = U256::from(21_000u64) * U256::from(1_000_000_000u64) + U256::from(100u64);
        assert_eq!(*tx.cost(), expected);
    }
}
