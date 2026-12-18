//! Morph transaction conversion for `eth_` RPC responses.

use crate::MorphTransactionRequest;
use alloy_consensus::{
    EthereumTxEnvelope, SignableTransaction, TxEip4844, TxType, transaction::Recovered,
};
use alloy_network::TxSigner;
use alloy_primitives::{B256, Signature, TxKind, U64, U256};
use alloy_rpc_types_eth::AccessList;
use reth_rpc_convert::{
    EthTxEnvError, SignTxRequestError, SignableTxRequest, TryIntoSimTx, TryIntoTxEnv,
    normalize_transaction_request,
};
use reth_rpc_eth_types::EthApiError;

use morph_primitives::{MorphTxEnvelope, TxMorph, transaction::morph_transaction::MAX_MEMO_LENGTH};
use morph_revm::{MorphAuthorization, MorphEvmEnv, MorphTxEnv};
use reth_evm::EvmEnv;

/// Converts a [`MorphTransactionRequest`] into a simulated transaction envelope.
///
/// Handles both standard Ethereum transactions and Morph-specific fee token transactions.
/// The MorphTx version is derived from the content, see
/// [`try_build_morph_tx_from_request`].
impl TryIntoSimTx<MorphTxEnvelope> for MorphTransactionRequest {
    fn try_into_sim_tx(self) -> Result<MorphTxEnvelope, alloy_consensus::error::ValueError<Self>> {
        // Try to build a MorphTx; returns None if this should be a standard Ethereum tx
        let morph_tx_result = try_build_morph_tx_from_request(
            &self.inner,
            self.fee_token_id.unwrap_or_default(),
            self.fee_limit.unwrap_or_default(),
            self.reference,
            self.memo.clone(),
        );

        match morph_tx_result {
            Ok(Some(morph_tx)) => {
                let signature = Signature::new(Default::default(), Default::default(), false);
                Ok(MorphTxEnvelope::Morph(morph_tx.into_signed(signature)))
            }
            Ok(None) => {
                // Standard Ethereum transaction
                let inner = self.inner.clone();
                let envelope = inner.build_typed_simulate_transaction().map_err(|err| {
                    err.map(|inner| Self {
                        inner,
                        fee_token_id: self.fee_token_id,
                        fee_limit: self.fee_limit,
                        reference: self.reference,
                        memo: self.memo.clone(),
                    })
                })?;
                morph_envelope_from_ethereum(envelope)
                    .map_err(|err| alloy_consensus::error::ValueError::new(self, err))
            }
            Err(err) => Err(alloy_consensus::error::ValueError::new(self, err)),
        }
    }
}

/// Normalizes one `eth_simulateV1` call before upstream resolves its defaults.
///
/// geth's `ToMessage` keeps the Morph fields (`feeTokenID`, `reference`, `memo`) of a request
/// that uses legacy `gasPrice` and maps `gasPrice` onto both EIP-1559 fee caps, so a simulated
/// call is priced as the same MorphTx `eth_call` would execute. `TryIntoSimTx` cannot do this
/// itself: it also builds the transaction returned by `eth_fillTransaction`, which must keep
/// geth's `toTransaction` rule that legacy `gasPrice` produces a legacy transaction. Running
/// before upstream's `resolve_transaction` also means only fee fields the caller actually set
/// count as a conflict, not the zero defaults it fills in.
pub(crate) fn normalize_simulate_call(
    mut request: MorphTransactionRequest,
) -> Result<MorphTransactionRequest, EthApiError> {
    let Some(gas_price) = request.inner.gas_price else {
        return Ok(request);
    };
    let has_morph_fields = request.fee_token_id.is_some_and(|id| id.to::<u64>() > 0)
        || is_nonzero_reference(normalize_reference(request.reference).as_ref())
        || request.memo.as_ref().is_some_and(|memo| !memo.is_empty());
    if !has_morph_fields {
        return Ok(request);
    }
    if request.inner.max_fee_per_gas.is_some() || request.inner.max_priority_fee_per_gas.is_some() {
        return Err(EthApiError::InvalidParams(
            "both gasPrice and (maxFeePerGas or maxPriorityFeePerGas) specified".to_string(),
        ));
    }
    request.inner.gas_price = None;
    request.inner.max_fee_per_gas = Some(gas_price);
    request.inner.max_priority_fee_per_gas = Some(gas_price);
    Ok(request)
}

/// Builds and signs a transaction from an RPC request.
///
/// Supports both standard Ethereum transactions and Morph fee token transactions.
/// The MorphTx version is derived from the content, see
/// [`try_build_morph_tx_from_request`].
impl SignableTxRequest<MorphTxEnvelope> for MorphTransactionRequest {
    async fn try_build_and_sign(
        self,
        signer: impl TxSigner<Signature> + Send,
    ) -> Result<MorphTxEnvelope, SignTxRequestError> {
        // Try to build a MorphTx; returns None if this should be a standard Ethereum tx
        let morph_tx_result = try_build_morph_tx_from_request(
            &self.inner,
            self.fee_token_id.unwrap_or_default(),
            self.fee_limit.unwrap_or_default(),
            self.reference,
            self.memo,
        );

        match morph_tx_result {
            Ok(Some(mut morph_tx)) => {
                let signature = signer.sign_transaction(&mut morph_tx).await?;
                Ok(MorphTxEnvelope::Morph(morph_tx.into_signed(signature)))
            }
            Ok(None) => {
                // Standard Ethereum transaction
                let mut tx = self
                    .inner
                    .build_typed_tx()
                    .map_err(|_| SignTxRequestError::InvalidTransactionRequest)?;
                let signature = signer.sign_transaction(&mut tx).await?;
                let signed_envelope: EthereumTxEnvelope<TxEip4844> =
                    EthereumTxEnvelope::new_unhashed(tx, signature).into();
                morph_envelope_from_ethereum(signed_envelope)
                    .map_err(|_| SignTxRequestError::InvalidTransactionRequest)
            }
            Err(_) => Err(SignTxRequestError::InvalidTransactionRequest),
        }
    }
}

/// Converts a transaction request into a transaction environment for EVM execution.
///
/// Also encodes the transaction for L1 fee calculation.
/// The MorphTx version is derived from the content, see
/// [`try_build_morph_tx_from_request`].
impl TryIntoTxEnv<Recovered<MorphTxEnv>, MorphEvmEnv> for MorphTransactionRequest {
    type Err = EthApiError;

    fn try_into_tx_env(self, evm_env: &MorphEvmEnv) -> Result<Recovered<MorphTxEnv>, Self::Err> {
        let fee_token_id = self.fee_token_id;
        let fee_limit = self.fee_limit;
        let reference = normalize_reference(self.reference);
        let memo = self.memo;
        let mut inner = self.inner;
        let legacy_gas_price = inner.gas_price;
        let has_authorizations = inner
            .authorization_list
            .as_ref()
            .is_some_and(|list| !list.is_empty());

        // Match geth's `ToMessage`, which keys MorphTx detection off the Morph
        // fields alone (`isMorphTxArgs`) and ignores `gasPrice`. The rule that a
        // legacy `gasPrice` forces a standard transaction lives in geth's
        // `toTransaction`, so it only applies when building a real transaction —
        // see `try_build_morph_tx_from_request`. Honouring it here would make
        // `eth_call` / `eth_estimateGas` silently price a token-fee request as an
        // ETH transaction.
        let is_morph_tx = fee_token_id.is_some_and(|id| id.to::<u64>() > 0)
            || is_nonzero_reference(reference.as_ref())
            || memo.as_ref().is_some_and(|m| !m.is_empty());

        // Match geth's `ToMessage` / `DoEstimateGas`: when `maxFeePerGas` is omitted and
        // `maxPriorityFeePerGas` is explicitly `0` (with no legacy `gasPrice`), treat the
        // request as zero-priced — identical to omitting both or passing `(0, 0)` — rather
        // than letting `normalize_transaction_request` price it at `base_fee + 0` and
        // reject zero-balance callers with `insufficient funds for l1 fee`.
        if inner.gas_price.is_none()
            && inner.max_fee_per_gas.is_none()
            && inner.max_priority_fee_per_gas == Some(0)
        {
            inner.max_fee_per_gas = Some(0);
        }

        let tx_type = inner.minimal_tx_type();
        let fees = normalize_transaction_request(&mut inner, evm_env).map_err(EthApiError::from)?;
        let kind = inner.to.unwrap_or(TxKind::Create);
        if !is_morph_tx && tx_type == TxType::Eip7702 && kind.is_create() {
            return Err(EthTxEnvError::AuthorizationListInvalidFields.into());
        }
        let caller = inner.from.unwrap_or_default();

        // Keep `max_fee_per_gas` in `MorphTxEnv::gas_price` for dynamic-fee requests so
        // `caller_gas_allowance`, `encode_for_l1_fee`, and balance checks enforce the
        // worst-case fee cap, while `MorphTxEnv::effective_gas_price_at(base_fee)` still
        // derives the effective gas price for the GASPRICE opcode and fee settlement.
        let (gas_price, gas_priority_fee) = if matches!(tx_type, TxType::Legacy | TxType::Eip2930) {
            (
                fees.gas_price.saturating_to(),
                fees.max_priority_fee_per_gas.map(|fee| fee.saturating_to()),
            )
        } else {
            (
                inner
                    .max_fee_per_gas
                    .unwrap_or_else(|| fees.gas_price.saturating_to()),
                inner
                    .max_priority_fee_per_gas
                    .or_else(|| fees.max_priority_fee_per_gas.map(|fee| fee.saturating_to())),
            )
        };

        let mut tx_env = MorphTxEnv {
            tx_type: tx_type.into(),
            gas_limit: inner.gas.unwrap_or_default(),
            gas_price,
            gas_priority_fee,
            kind,
            value: inner.value.unwrap_or_default(),
            data: inner.input.into_input().unwrap_or_default(),
            nonce: inner.nonce.unwrap_or_default(),
            chain_id: inner.chain_id,
            access_list: inner.access_list.unwrap_or_default(),
            authorization_list: inner
                .authorization_list
                .unwrap_or_default()
                .into_iter()
                .map(MorphAuthorization::Signed)
                .collect(),
            ..Default::default()
        };
        if is_morph_tx {
            let parsed_fee_token_id = match fee_token_id {
                Some(id) => Some(
                    u16::try_from(id.to::<u64>())
                        .map_err(|_| EthApiError::InvalidParams("invalid token".to_string()))?,
                ),
                None => None,
            };
            if memo.as_ref().is_some_and(|m| m.len() > MAX_MEMO_LENGTH) {
                return Err(EthApiError::InvalidParams(
                    "memo exceeds maximum length of 64 bytes".to_string(),
                ));
            }
            if parsed_fee_token_id.unwrap_or(0) == 0
                && fee_limit.is_some_and(|limit| limit > U256::ZERO)
            {
                return Err(EthApiError::InvalidParams(
                    "MorphTx cannot have FeeLimit when FeeTokenID is 0".to_string(),
                ));
            }
            tx_env.fee_token_id = parsed_fee_token_id;
            tx_env.fee_limit = fee_limit;
            tx_env.reference = reference;
            tx_env.memo = memo;
            tx_env.tx_type = morph_primitives::MORPH_TX_TYPE_ID;
            // geth's `ToMessage` maps legacy `gasPrice` to both EIP-1559 caps.
            // Preserve that shape so fallback MorphTx encoding produces the
            // same L1 data fee.
            if let Some(gas_price) = legacy_gas_price {
                tx_env.gas_priority_fee = Some(gas_price);
            }
            // Same static rule as `TxMorph::validate`, surfaced as a parameter
            // error so simulations fail with a clear message rather than an
            // EVM-level rejection.
            if has_authorizations && tx_env.kind.is_create() {
                return Err(EthApiError::InvalidParams(
                    "MorphTx with an authorization list cannot create a contract".to_string(),
                ));
            }
            tx_env.version = Some(TxMorph::inferred_version(has_authorizations));
        }

        // Required by `MorphEthApi::caller_gas_allowance` (eth/call.rs) to
        // recover the L1 data fee when capping `eth_estimateGas` allowance.
        tx_env.rlp_bytes = Some(tx_env.encode_for_l1_fee(evm_env.chain_id()));

        Ok(Recovered::new_unchecked(tx_env, caller))
    }
}

/// Converts an Ethereum transaction envelope to a Morph envelope.
///
/// EIP-4844 blob transactions are not supported on Morph.
fn morph_envelope_from_ethereum(
    env: EthereumTxEnvelope<TxEip4844>,
) -> Result<MorphTxEnvelope, &'static str> {
    match env {
        EthereumTxEnvelope::Legacy(tx) => Ok(MorphTxEnvelope::Legacy(tx)),
        EthereumTxEnvelope::Eip2930(tx) => Ok(MorphTxEnvelope::Eip2930(tx)),
        EthereumTxEnvelope::Eip1559(tx) => Ok(MorphTxEnvelope::Eip1559(tx)),
        EthereumTxEnvelope::Eip7702(tx) => Ok(MorphTxEnvelope::Eip7702(tx)),
        EthereumTxEnvelope::Eip4844(_) => Err("EIP-4844 transactions are not supported on Morph"),
    }
}

/// Attempts to build a [`TxMorph`] from an RPC transaction request.
///
/// Returns `Ok(Some(tx))` if a MorphTx should be constructed,
/// `Ok(None)` if this should be a standard Ethereum transaction,
/// or `Err(...)` if there's a validation error.
///
/// Unless the request sets legacy `gasPrice` (always a standard transaction),
/// a MorphTx is constructed when any of these Morph fields is set:
/// - `feeTokenID > 0` (ERC20 gas payment)
/// - a non-zero `reference`
/// - a non-empty `memo`
///
/// The version is not part of the request; it is derived from the content
/// ([`TxMorph::inferred_version`]): V1 is the baseline and a non-empty
/// `authorizationList` selects V2. An absent, `null` or empty list are the
/// same thing, and a legacy `version` key is ignored. A list on its own does
/// not select a MorphTx: without any Morph field the request stays a standard
/// EIP-7702 (`0x04`) transaction.
fn try_build_morph_tx_from_request(
    req: &alloy_rpc_types_eth::TransactionRequest,
    fee_token_id: U64,
    fee_limit: U256,
    reference: Option<B256>,
    memo: Option<alloy_primitives::Bytes>,
) -> Result<Option<TxMorph>, &'static str> {
    let reference = normalize_reference(reference);
    if req.gas_price.is_some() {
        return Ok(None);
    }

    let fee_token_id_u16 = u16::try_from(fee_token_id.to::<u64>()).map_err(|_| "invalid token")?;

    // Check if this should be a MorphTx
    let has_fee_token = fee_token_id_u16 > 0;
    let has_reference = is_nonzero_reference(reference.as_ref());
    let has_memo = memo.as_ref().is_some_and(|m| !m.is_empty());
    if !has_fee_token && !has_reference && !has_memo {
        // No Morph-specific fields → standard Ethereum tx
        return Ok(None);
    }

    let authorization_list = req.authorization_list.clone().unwrap_or_default();
    let version = TxMorph::inferred_version(!authorization_list.is_empty());

    // Now build the MorphTx
    let chain_id = req
        .chain_id
        .ok_or("missing chain_id for morph transaction")?;
    let gas_limit = req.gas.unwrap_or_default();
    let nonce = req.nonce.unwrap_or_default();
    let max_fee_per_gas = req.max_fee_per_gas.unwrap_or_default();
    let max_priority_fee_per_gas = req.max_priority_fee_per_gas.unwrap_or_default();
    let access_list: AccessList = req.access_list.clone().unwrap_or_default();
    let input = req
        .input
        .clone()
        .try_into_unique_input()
        .map_err(|_| "data and input fields must match")?
        .unwrap_or_default();
    let to = req.to.unwrap_or(TxKind::Create);
    if matches!(to, TxKind::Create) && input.is_empty() {
        return Err("contract creation requires initcode");
    }

    let morph_tx = TxMorph {
        chain_id,
        nonce,
        gas_limit,
        max_fee_per_gas,
        max_priority_fee_per_gas,
        to,
        value: req.value.unwrap_or_default(),
        access_list,
        input,
        fee_token_id: fee_token_id_u16,
        fee_limit,
        version,
        reference,
        memo,
        authorization_list,
    };

    // Validate all MorphTx constraints: version-specific rules (including the V2
    // authorization-list rules), gas fee ordering, and memo length. This catches
    // invalid combinations early at the RPC layer.
    morph_tx.validate()?;

    Ok(Some(morph_tx))
}

fn is_nonzero_reference(reference: Option<&B256>) -> bool {
    reference.is_some_and(|reference| *reference != B256::ZERO)
}

fn normalize_reference(reference: Option<B256>) -> Option<B256> {
    reference.filter(|reference| *reference != B256::ZERO)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::transaction::MorphRpcTransaction;
    use alloy_eips::eip2718::Decodable2718;
    use alloy_primitives::{Address, B256, Bytes, address};
    use alloy_rpc_types_eth::{TransactionInfo, TransactionInput, TransactionRequest};
    use evm2::EvmFeatures;
    use morph_chainspec::MorphHardfork;
    use morph_primitives::transaction::morph_transaction::{
        MORPH_TX_VERSION_1, MORPH_TX_VERSION_2,
    };
    use morph_revm::{MorphBlockEnv, morph_evm_env};
    use reth_rpc_convert::FromConsensusTx;

    /// Helper function to create a basic TransactionRequest for testing
    fn create_basic_transaction_request() -> TransactionRequest {
        TransactionRequest {
            from: Some(address!("0000000000000000000000000000000000000001")),
            to: Some(address!("0000000000000000000000000000000000000002").into()),
            gas: Some(100000),
            gas_price: Some(1000000000),
            value: Some(U256::from(1000)),
            nonce: Some(1),
            chain_id: Some(2818),
            ..Default::default()
        }
    }

    fn create_morph_transaction_request() -> TransactionRequest {
        TransactionRequest {
            gas_price: None,
            max_fee_per_gas: Some(1_000_000_000),
            max_priority_fee_per_gas: Some(100_000_000),
            ..create_basic_transaction_request()
        }
    }

    /// Helper function to create a basic EvmEnv for testing
    fn create_evm_env(disable_fee_charge: bool) -> MorphEvmEnv {
        let block_env = MorphBlockEnv {
            number: U256::from(1),
            timestamp: U256::from(1234567890),
            gas_limit: U256::from(30_000_000u64),
            basefee: U256::from(1_000_000_000u64),
            ..Default::default()
        };

        let mut evm_env = morph_evm_env(MorphHardfork::default(), 2818, 30_000_000, block_env);
        if disable_fee_charge {
            evm_env.version.features.remove(EvmFeatures::FEE_CHARGE);
        }
        evm_env
    }

    /// RLP bytes are always populated — even on `eth_call` where
    /// `disable_fee_charge = true`. The handler ignores them on both RPC
    /// paths (see comment in `MorphTransactionRequest::try_into_tx_env`),
    /// but `MorphEthApi::caller_gas_allowance` still needs them to derive
    /// the L1 data fee for the `eth_estimateGas` gas-allowance cap.
    #[test]
    fn test_rlp_bytes_always_populated() {
        let request = MorphTransactionRequest {
            inner: create_basic_transaction_request(),
            fee_token_id: None,
            fee_limit: None,
            reference: None,
            memo: None,
        };

        // disable_fee_charge = true (eth_call path)
        let evm_env = create_evm_env(true);
        let tx_env = request
            .try_into_tx_env(&evm_env)
            .expect("conversion should succeed");
        assert!(
            tx_env.rlp_bytes.is_some(),
            "rlp_bytes should be populated even when disable_fee_charge = true"
        );
        assert!(
            !tx_env.rlp_bytes.as_ref().unwrap().is_empty(),
            "RLP bytes should not be empty"
        );
    }

    /// Test that eth_estimateGas generates RLP encoding for L1 fee calculation.
    ///
    /// This ensures that eth_estimateGas correctly calculates L1 data fee, matching go-ethereum
    /// behavior where available balance is reduced by l1DataFee before checking sufficiency.
    #[test]
    fn test_eth_estimate_gas_encodes_for_l1_fee() {
        // Arrange: Create a standard Ethereum transaction request
        let request = MorphTransactionRequest {
            inner: create_basic_transaction_request(),
            fee_token_id: None,
            fee_limit: None,
            reference: None,
            memo: None,
        };

        // reth's eth_estimateGas sets disable_fee_charge = true; the conversion ignores it.
        let evm_env = create_evm_env(false);

        // Act: Convert to TxEnv
        let tx_env = request
            .try_into_tx_env(&evm_env)
            .expect("conversion should succeed");

        // Assert: rlp_bytes should exist and not be empty
        assert!(
            tx_env.rlp_bytes.is_some(),
            "eth_estimateGas should encode RLP bytes for L1 fee calculation"
        );
        assert!(
            !tx_env.rlp_bytes.as_ref().unwrap().is_empty(),
            "RLP bytes should not be empty"
        );
    }

    /// `gasPrice`-only RPC requests are typed Legacy by `minimal_tx_type()`,
    /// but L1 fee sizing must still use an EIP-1559 envelope (geth
    /// `asUnsignedTx` post-London). See #189.
    #[test]
    fn gas_price_only_request_encodes_eip1559_envelope_for_l1_fee() {
        let request = MorphTransactionRequest {
            inner: create_basic_transaction_request(),
            fee_token_id: None,
            fee_limit: None,
            reference: None,
            memo: None,
        };
        let evm_env = create_evm_env(false);
        let tx_env = request
            .try_into_tx_env(&evm_env)
            .expect("conversion should succeed");

        assert_eq!(tx_env.tx_type, 0, "gasPrice-only request is Legacy");
        let encoded = tx_env
            .rlp_bytes
            .as_ref()
            .expect("rlp_bytes must be populated");
        assert_eq!(
            encoded.first().copied(),
            Some(0x02),
            "simulation L1-fee encoding must be EIP-1559"
        );
    }

    /// Test that MorphTx encoding includes all Morph-specific fields when disable_fee_charge is
    /// false.
    ///
    /// This verifies that:
    /// 1. MorphTx transactions are correctly detected based on fee_token_id, reference, or memo
    /// 2. The transaction type is set to MORPH_TX_TYPE_ID (0x7F)
    /// 3. All Morph-specific fields are properly set in the TxEnv
    /// 4. RLP encoding is generated for L1 fee calculation
    #[test]
    fn test_morph_tx_encoding_includes_all_fields() {
        // Arrange: Create a MorphTx with all special fields
        let reference = B256::random();
        let memo = Bytes::from("test memo");

        let request = MorphTransactionRequest {
            inner: create_morph_transaction_request(),
            fee_token_id: Some(U64::from(1)), // Triggers MorphTx (use U64, not U256)
            fee_limit: Some(U256::from(1000000)),
            reference: Some(reference),
            memo: Some(memo.clone()),
        };

        // Should encode for L1 fee
        let evm_env = create_evm_env(false);

        // Act: Convert to TxEnv
        let tx_env = request
            .try_into_tx_env(&evm_env)
            .expect("conversion should succeed");

        // Assert: RLP bytes should be generated
        assert!(
            tx_env.rlp_bytes.is_some(),
            "MorphTx should be encoded for L1 fee calculation"
        );

        // Assert: Transaction type should be MorphTx (0x7F)
        assert_eq!(
            tx_env.tx_type,
            morph_primitives::MORPH_TX_TYPE_ID,
            "Transaction type should be MorphTx (0x7F)"
        );

        // Assert: MorphTx-specific fields should be correctly set
        assert_eq!(
            tx_env.fee_token_id,
            Some(1),
            "fee_token_id should be set correctly"
        );
        assert_eq!(
            tx_env.fee_limit,
            Some(U256::from(1000000)),
            "fee_limit should be set correctly"
        );
        assert_eq!(
            tx_env.reference,
            Some(reference),
            "reference should be set correctly"
        );
        assert_eq!(tx_env.memo, Some(memo), "memo should be set correctly");

        // Assert: Version should be set to MORPH_TX_VERSION_1
        assert_eq!(
            tx_env.version,
            Some(morph_primitives::transaction::morph_transaction::MORPH_TX_VERSION_1),
            "version should be set to MORPH_TX_VERSION_1"
        );
    }

    /// Token fee alone is a MorphTx and, like everything without an
    /// authorization list, gets the V1 baseline (V0 is never produced).
    #[test]
    fn test_fee_token_only_tx_env_uses_morph_tx_version_1() {
        let request = MorphTransactionRequest {
            inner: create_morph_transaction_request(),
            fee_token_id: Some(U64::from(1)),
            fee_limit: Some(U256::from(1000000)),
            reference: None,
            memo: None,
        };

        let evm_env = create_evm_env(false);
        let tx_env = request
            .try_into_tx_env(&evm_env)
            .expect("conversion should succeed");

        assert_eq!(tx_env.version, Some(MORPH_TX_VERSION_1));
    }

    fn json_request(extra: serde_json::Value) -> MorphTransactionRequest {
        let mut value = serde_json::json!({
            "from": "0x0000000000000000000000000000000000000001",
            "to": "0x0000000000000000000000000000000000000002",
            "gas": "0x186a0",
            "maxFeePerGas": "0x3b9aca00",
            "maxPriorityFeePerGas": "0x5f5e100",
            "value": "0x0",
            "nonce": "0x1",
            "chainId": "0xb02"
        });
        value
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(value).expect("request should deserialize")
    }

    /// A legacy `version` key is not a Morph field: on its own it does not
    /// make the request a MorphTx, and it never overrides the derived version.
    #[test]
    fn test_legacy_version_key_does_not_trigger_or_select_morph_tx() {
        let tx_env = json_request(serde_json::json!({ "version": "0x1" }))
            .try_into_tx_env(&create_evm_env(false))
            .expect("a legacy version key alone is a standard request");
        assert_ne!(tx_env.tx_type, morph_primitives::MORPH_TX_TYPE_ID);
        assert!(tx_env.version.is_none());

        let tx_env = json_request(serde_json::json!({ "feeTokenID": "0x1", "version": "0x2" }))
            .try_into_tx_env(&create_evm_env(false))
            .expect("token fee request");
        assert_eq!(tx_env.tx_type, morph_primitives::MORPH_TX_TYPE_ID);
        assert_eq!(
            tx_env.version,
            Some(MORPH_TX_VERSION_1),
            "version key is ignored"
        );
    }

    #[test]
    fn try_into_sim_tx_ignores_legacy_version_key() {
        // Alone: standard EIP-1559, and an out-of-range value is not an error.
        for version in ["0x1", "0x9"] {
            let envelope = json_request(serde_json::json!({ "version": version }))
                .try_into_sim_tx()
                .expect("a legacy version key alone builds a standard transaction");
            assert!(
                matches!(envelope, MorphTxEnvelope::Eip1559(_)),
                "got {envelope:?}"
            );
        }

        // With a Morph field: the version comes from the content only.
        let envelope = json_request(serde_json::json!({ "feeTokenID": "0x1", "version": "0x2" }))
            .try_into_sim_tx()
            .expect("token fee request builds a MorphTx");
        let MorphTxEnvelope::Morph(signed) = envelope else {
            panic!("expected Morph variant");
        };
        assert_eq!(signed.tx().version, MORPH_TX_VERSION_1);
        assert!(signed.tx().authorization_list.is_empty());

        let envelope = json_request(serde_json::json!({
            "feeTokenID": "0x1",
            "version": "0x1",
            "authorizationList": [{
                "chainId": "0xb02",
                "address": "0x2222222222222222222222222222222222222222",
                "nonce": "0x1b",
                "yParity": "0x1",
                "r": "0x1",
                "s": "0x2"
            }]
        }))
        .try_into_sim_tx()
        .expect("a list makes the request V2 whatever the legacy key says");
        let MorphTxEnvelope::Morph(signed) = envelope else {
            panic!("expected Morph variant");
        };
        assert_eq!(signed.tx().version, MORPH_TX_VERSION_2);
        assert_eq!(signed.tx().authorization_list.len(), 1);
    }

    /// Simulation paths keep the Morph fields even when the request carries a
    /// legacy `gasPrice`, matching geth's `ToMessage`. The inverse rule applies to
    /// real transaction construction, covered by
    /// `try_build_morph_tx_treats_gas_price_with_morph_fields_as_standard_tx`.
    #[test]
    fn test_morph_tx_env_keeps_morph_fields_with_legacy_gas_price() {
        let request = MorphTransactionRequest {
            inner: create_basic_transaction_request(),
            fee_token_id: Some(U64::from(1)),
            fee_limit: Some(U256::from(1000000)),
            reference: None,
            memo: None,
        };

        let evm_env = create_evm_env(false);
        let tx_env = request
            .try_into_tx_env(&evm_env)
            .expect("conversion should succeed");

        assert_eq!(tx_env.tx_type, morph_primitives::MORPH_TX_TYPE_ID);
        assert_eq!(tx_env.fee_token_id, Some(1));
        assert_eq!(tx_env.fee_limit, Some(U256::from(1000000)));
        // The legacy gas price is still what the EVM prices the call with.
        assert_eq!(tx_env.gas_price, 1_000_000_000);
        assert_eq!(tx_env.gas_priority_fee, Some(1_000_000_000));

        let encoded = tx_env
            .rlp_bytes
            .as_ref()
            .expect("Morph simulation should carry L1 fee bytes");
        let envelope =
            MorphTxEnvelope::decode_2718(&mut encoded.as_ref()).expect("RLP should decode");
        let MorphTxEnvelope::Morph(signed) = envelope else {
            panic!("expected Morph envelope");
        };
        assert_eq!(signed.tx().max_fee_per_gas, 1_000_000_000);
        assert_eq!(signed.tx().max_priority_fee_per_gas, 1_000_000_000);
    }

    #[test]
    fn eip1559_and_morph_tx_env_preserve_max_fee_per_gas() {
        let block_env = MorphBlockEnv {
            number: U256::from(1),
            timestamp: U256::from(1234567890),
            gas_limit: U256::from(30_000_000u64),
            basefee: U256::from(1_000_000u64), // 0.001 Gwei
            ..Default::default()
        };
        let evm_env = morph_evm_env(MorphHardfork::default(), 2818, 30_000_000, block_env);

        for (priority_fee, fee_token_id) in [
            (Some(0u128), None),
            (None, None),
            (Some(5_000_000u128), None),
            (Some(0u128), Some(U64::from(1))),
        ] {
            let req = MorphTransactionRequest {
                inner: TransactionRequest {
                    gas_price: None,
                    max_fee_per_gas: Some(100_000_000_000), // 100 Gwei >> baseFee
                    max_priority_fee_per_gas: priority_fee,
                    ..create_basic_transaction_request()
                },
                fee_token_id,
                ..Default::default()
            };

            let recovered = req.try_into_tx_env(&evm_env).unwrap();
            let tx_env = recovered.inner();
            assert_eq!(
                tx_env.gas_price, 100_000_000_000,
                "MorphTxEnv::gas_price must preserve max_fee_per_gas"
            );
            assert_eq!(
                tx_env.gas_priority_fee,
                Some(priority_fee.unwrap_or(0)),
                "dynamic-fee priority fee must be preserved (or default to 0)"
            );
            assert_eq!(
                tx_env.effective_gas_price_at(1_000_000),
                1_000_000 + priority_fee.unwrap_or(0),
                "effective_gas_price_at must still compute min(max_fee, base_fee + tip)"
            );
        }
    }

    #[test]
    fn test_morph_tx_env_defaults_missing_chain_id_from_evm_env() {
        let mut inner = create_morph_transaction_request();
        inner.chain_id = None;
        let request = MorphTransactionRequest {
            inner,
            fee_token_id: Some(U64::from(1)),
            fee_limit: Some(U256::from(1000000)),
            reference: None,
            memo: None,
        };

        let evm_env = create_evm_env(false);
        let tx_env = request
            .try_into_tx_env(&evm_env)
            .expect("conversion should default missing chain_id from EVM env");

        assert_eq!(tx_env.chain_id, Some(2818));
    }

    /// MorphTx converted on the `eth_call` path still carries RLP bytes.
    ///
    /// Before reth v2.0.0 this test asserted `rlp_bytes.is_none()` on the
    /// assumption that `eth_call` fell through to the EVM handler, which
    /// read `rlp_bytes` for L1 fee deduction. reth v2.0.0 turned fee
    /// charging off on `eth_call`, causing the handler to
    /// short-circuit before reading `rlp_bytes`, and the RLP
    /// is instead needed by `MorphEthApi::caller_gas_allowance` to
    /// compute the L1 fee cap on `eth_estimateGas`. We now populate it
    /// unconditionally.
    #[test]
    fn test_eth_call_with_morph_tx_keeps_rlp_and_morph_fields() {
        let request = MorphTransactionRequest {
            inner: create_morph_transaction_request(),
            fee_token_id: Some(U64::from(1)),
            fee_limit: Some(U256::from(1000000)),
            reference: Some(B256::random()),
            memo: Some(Bytes::from("test")),
        };

        // eth_call scenario: disable_fee_charge = true
        let evm_env = create_evm_env(true);

        let tx_env = request
            .try_into_tx_env(&evm_env)
            .expect("conversion should succeed");

        assert!(
            tx_env.rlp_bytes.is_some(),
            "rlp_bytes should be populated even when disable_fee_charge = true"
        );
        assert!(
            !tx_env.rlp_bytes.as_ref().unwrap().is_empty(),
            "RLP bytes should not be empty"
        );

        // Transaction type should still be MorphTx
        assert_eq!(
            tx_env.tx_type,
            morph_primitives::MORPH_TX_TYPE_ID,
            "Transaction type should still be MorphTx"
        );
    }

    /// Test that standard Ethereum transactions (non-MorphTx) are handled correctly.
    ///
    /// This verifies that when no Morph-specific fields are present, the transaction
    /// is treated as a standard Ethereum transaction.
    #[test]
    fn test_standard_ethereum_tx_encoding() {
        // Arrange: Create a standard Ethereum transaction (no Morph fields)
        let request = MorphTransactionRequest {
            inner: create_basic_transaction_request(),
            fee_token_id: None,
            fee_limit: None,
            reference: None,
            memo: None,
        };

        let evm_env = create_evm_env(false);

        // Act: Convert to TxEnv
        let tx_env = request
            .try_into_tx_env(&evm_env)
            .expect("conversion should succeed");

        // Assert: RLP bytes should be generated
        assert!(tx_env.rlp_bytes.is_some(), "Standard tx should be encoded");

        // Assert: Transaction type should NOT be MorphTx
        assert_ne!(
            tx_env.tx_type,
            morph_primitives::MORPH_TX_TYPE_ID,
            "Transaction type should not be MorphTx for standard Ethereum tx"
        );

        // Assert: Morph-specific fields should be None
        assert!(tx_env.fee_token_id.is_none());
        assert!(tx_env.fee_limit.is_none());
        assert!(tx_env.reference.is_none());
        assert!(tx_env.memo.is_none());
        assert!(tx_env.version.is_none());
    }

    // =========================================================================
    // morph_envelope_from_ethereum tests
    // =========================================================================

    #[test]
    fn morph_envelope_from_ethereum_legacy() {
        use alloy_consensus::{Signed, TxLegacy};
        let signed = Signed::new_unchecked(
            TxLegacy {
                gas_limit: 21_000,
                ..Default::default()
            },
            Signature::new(U256::ZERO, U256::ZERO, false),
            Default::default(),
        );
        let eth = EthereumTxEnvelope::Legacy(signed);
        let result = morph_envelope_from_ethereum(eth);
        assert!(result.is_ok());
        assert!(matches!(result.unwrap(), MorphTxEnvelope::Legacy(_)));
    }

    #[test]
    fn morph_envelope_from_ethereum_eip2930() {
        use alloy_consensus::{Signed, TxEip2930};
        let signed = Signed::new_unchecked(
            TxEip2930 {
                gas_limit: 21_000,
                ..Default::default()
            },
            Signature::new(U256::ZERO, U256::ZERO, false),
            Default::default(),
        );
        let eth = EthereumTxEnvelope::Eip2930(signed);
        let result = morph_envelope_from_ethereum(eth);
        assert!(result.is_ok());
        assert!(matches!(result.unwrap(), MorphTxEnvelope::Eip2930(_)));
    }

    #[test]
    fn morph_envelope_from_ethereum_eip1559() {
        use alloy_consensus::{Signed, TxEip1559};
        let signed = Signed::new_unchecked(
            TxEip1559 {
                gas_limit: 21_000,
                ..Default::default()
            },
            Signature::new(U256::ZERO, U256::ZERO, false),
            Default::default(),
        );
        let eth = EthereumTxEnvelope::Eip1559(signed);
        let result = morph_envelope_from_ethereum(eth);
        assert!(result.is_ok());
        assert!(matches!(result.unwrap(), MorphTxEnvelope::Eip1559(_)));
    }

    #[test]
    fn morph_envelope_from_ethereum_eip7702() {
        use alloy_consensus::{Signed, TxEip7702};
        let signed = Signed::new_unchecked(
            TxEip7702 {
                gas_limit: 21_000,
                ..Default::default()
            },
            Signature::new(U256::ZERO, U256::ZERO, false),
            Default::default(),
        );
        let eth = EthereumTxEnvelope::Eip7702(signed);
        let result = morph_envelope_from_ethereum(eth);
        assert!(result.is_ok());
        assert!(matches!(result.unwrap(), MorphTxEnvelope::Eip7702(_)));
    }

    #[test]
    fn morph_envelope_from_ethereum_rejects_eip4844() {
        use alloy_consensus::Signed;
        let signed = Signed::new_unchecked(
            TxEip4844 {
                gas_limit: 21_000,
                ..Default::default()
            },
            Signature::new(U256::ZERO, U256::ZERO, false),
            Default::default(),
        );
        let eth = EthereumTxEnvelope::Eip4844(signed);
        let result = morph_envelope_from_ethereum(eth);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("EIP-4844"));
    }

    // =========================================================================
    // try_build_morph_tx_from_request tests
    // =========================================================================

    #[test]
    fn try_build_morph_tx_returns_none_for_standard_tx() {
        let req = create_basic_transaction_request();
        let result = try_build_morph_tx_from_request(&req, U64::ZERO, U256::ZERO, None, None);
        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    #[test]
    fn try_build_morph_tx_with_fee_token_id() {
        let req = create_morph_transaction_request();
        let result =
            try_build_morph_tx_from_request(&req, U64::from(1), U256::from(1_000_000), None, None);
        assert!(result.is_ok());
        let tx = result.unwrap().unwrap();
        assert_eq!(tx.fee_token_id, 1);
        assert_eq!(tx.fee_limit, U256::from(1_000_000));
        assert_eq!(tx.version, MORPH_TX_VERSION_1, "V1 is the baseline");
    }

    #[test]
    fn try_build_morph_tx_treats_gas_price_with_morph_fields_as_standard_tx() {
        let req = create_basic_transaction_request();
        let result =
            try_build_morph_tx_from_request(&req, U64::from(1), U256::from(1_000_000), None, None);

        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    #[test]
    fn try_build_morph_tx_with_reference_only() {
        let req = create_morph_transaction_request();
        let reference = B256::random();
        let result =
            try_build_morph_tx_from_request(&req, U64::ZERO, U256::ZERO, Some(reference), None);
        assert!(result.is_ok());
        let tx = result.unwrap().unwrap();
        assert_eq!(tx.reference, Some(reference));
        assert_eq!(tx.fee_token_id, 0);
    }

    #[test]
    fn try_build_morph_tx_treats_zero_reference_as_absent() {
        let req = create_morph_transaction_request();
        let result =
            try_build_morph_tx_from_request(&req, U64::from(1), U256::ZERO, Some(B256::ZERO), None);

        assert!(result.is_ok());
        let tx = result.unwrap().unwrap();
        assert_eq!(tx.version, MORPH_TX_VERSION_1);
        assert_eq!(tx.reference, None);
    }

    #[test]
    fn try_build_morph_tx_with_memo_only() {
        let req = create_morph_transaction_request();
        let memo = Bytes::from("hello world");
        let result =
            try_build_morph_tx_from_request(&req, U64::ZERO, U256::ZERO, None, Some(memo.clone()));
        assert!(result.is_ok());
        let tx = result.unwrap().unwrap();
        assert_eq!(tx.memo, Some(memo));
    }

    #[test]
    fn try_build_morph_tx_empty_memo_is_not_trigger() {
        let req = create_morph_transaction_request();
        let result =
            try_build_morph_tx_from_request(&req, U64::ZERO, U256::ZERO, None, Some(Bytes::new()));
        assert!(result.is_ok());
        // Empty memo should NOT trigger MorphTx creation
        assert!(result.unwrap().is_none());
    }

    // =========================================================================
    // MorphTx V2 (EIP-7702 authorization list) request handling
    // =========================================================================

    fn sample_signed_authorization() -> alloy_eips::eip7702::SignedAuthorization {
        alloy_eips::eip7702::Authorization {
            chain_id: U256::from(2818),
            address: address!("0000000000000000000000000000000000000042"),
            nonce: 7,
        }
        .into_signed(Signature::new(U256::from(1), U256::from(2), true))
    }

    fn create_v2_transaction_request() -> TransactionRequest {
        TransactionRequest {
            authorization_list: Some(vec![sample_signed_authorization()]),
            ..create_morph_transaction_request()
        }
    }

    #[test]
    fn try_build_morph_tx_with_authorization_list_selects_v2() {
        let req = create_v2_transaction_request();
        let tx =
            try_build_morph_tx_from_request(&req, U64::from(1), U256::from(1_000_000), None, None)
                .unwrap()
                .expect("fee token + authorization list builds a MorphTx");

        assert_eq!(tx.version, MORPH_TX_VERSION_2);
        assert_eq!(tx.fee_token_id, 1);
        assert_eq!(tx.authorization_list, vec![sample_signed_authorization()]);
        assert!(tx.validate().is_ok());
    }

    #[test]
    fn try_build_morph_tx_authorization_list_without_morph_fields_is_standard_tx() {
        // No Morph field → stays a standard (EIP-7702) transaction.
        let req = create_v2_transaction_request();
        let result = try_build_morph_tx_from_request(&req, U64::ZERO, U256::ZERO, None, None);
        assert!(result.unwrap().is_none());
    }

    #[test]
    fn try_build_morph_tx_memo_with_authorization_list_selects_v2() {
        let req = create_v2_transaction_request();
        let tx = try_build_morph_tx_from_request(
            &req,
            U64::ZERO,
            U256::ZERO,
            None,
            Some(Bytes::from("memo")),
        )
        .unwrap()
        .expect("memo + authorization list builds a MorphTx");

        assert_eq!(tx.version, MORPH_TX_VERSION_2);
        assert_eq!(tx.fee_token_id, 0);
        assert_eq!(tx.memo, Some(Bytes::from("memo")));
    }

    /// Without authorizations the request is a V1, whether the list key is
    /// absent or `[]`: an empty-list V2 cannot come out of the request layer.
    #[test]
    fn try_build_morph_tx_without_authorizations_is_v1_never_empty_v2() {
        for authorization_list in [None, Some(vec![])] {
            let req = TransactionRequest {
                authorization_list,
                ..create_morph_transaction_request()
            };
            let tx = try_build_morph_tx_from_request(
                &req,
                U64::ZERO,
                U256::ZERO,
                None,
                Some(Bytes::from("memo")),
            )
            .unwrap()
            .expect("memo builds a MorphTx");
            assert_eq!(tx.version, MORPH_TX_VERSION_1);
            assert!(tx.authorization_list.is_empty());
            assert!(tx.validate().is_ok());
        }
    }

    /// Without authorizations a MorphTx may create a contract.
    #[test]
    fn try_build_morph_tx_create_without_authorizations_is_v1() {
        let mut req = create_morph_transaction_request();
        req.to = None;
        req.input = TransactionInput::new(Bytes::from_static(&[0x60, 0x80]));

        let tx = try_build_morph_tx_from_request(&req, U64::from(1), U256::from(100), None, None)
            .unwrap()
            .expect("token fee builds a MorphTx");
        assert_eq!(tx.version, MORPH_TX_VERSION_1);
        assert!(tx.to.is_create());
        assert!(tx.validate().is_ok());
    }

    #[test]
    fn try_build_morph_tx_empty_authorization_list_is_not_v2_trigger() {
        let req = TransactionRequest {
            authorization_list: Some(vec![]),
            ..create_morph_transaction_request()
        };
        let tx = try_build_morph_tx_from_request(&req, U64::from(1), U256::from(100), None, None)
            .unwrap()
            .unwrap();
        assert_eq!(tx.version, MORPH_TX_VERSION_1);
        assert!(tx.authorization_list.is_empty());
    }

    #[test]
    fn try_build_morph_tx_v2_rejects_create() {
        let mut req = create_v2_transaction_request();
        req.to = None;
        req.input = TransactionInput::new(Bytes::from_static(&[0x60, 0x80]));

        let result =
            try_build_morph_tx_from_request(&req, U64::from(1), U256::from(100), None, None);
        assert_eq!(
            result.unwrap_err(),
            "MorphTx with an authorization list cannot create a contract"
        );
    }

    /// `eth_estimateGas` / `eth_call` for a V2 request must execute with the
    /// authorization list and size the L1 data fee with it.
    #[test]
    fn try_into_tx_env_v2_request_carries_authorization_list_and_sizes_l1_fee() {
        let request = MorphTransactionRequest {
            inner: create_v2_transaction_request(),
            fee_token_id: Some(U64::from(1)),
            fee_limit: Some(U256::from(1000000)),
            reference: None,
            memo: None,
        };

        let evm_env = create_evm_env(false);
        let tx_env = request
            .try_into_tx_env(&evm_env)
            .expect("conversion should succeed");

        assert_eq!(tx_env.tx_type, morph_primitives::MORPH_TX_TYPE_ID);
        assert_eq!(tx_env.version, Some(MORPH_TX_VERSION_2));
        assert_eq!(
            tx_env.authorization_list.len(),
            1,
            "EVM env must carry the authorization list"
        );

        let encoded = tx_env
            .rlp_bytes
            .as_ref()
            .expect("rlp_bytes must be populated");
        let envelope =
            MorphTxEnvelope::decode_2718(&mut encoded.as_ref()).expect("RLP should decode");
        let MorphTxEnvelope::Morph(signed) = envelope else {
            panic!("expected Morph envelope");
        };
        assert_eq!(signed.tx().version, MORPH_TX_VERSION_2);
        assert_eq!(
            signed.tx().authorization_list.len(),
            1,
            "L1 fee sizing must include the authorization list"
        );
    }

    /// An ETH-fee request with a memo and a list simulates as a V2 (vector 2).
    #[test]
    fn try_into_tx_env_memo_with_authorization_list_is_v2_env() {
        let request = MorphTransactionRequest {
            inner: create_v2_transaction_request(),
            fee_token_id: None,
            fee_limit: None,
            reference: None,
            memo: Some(Bytes::from("memo")),
        };

        let tx_env = request
            .try_into_tx_env(&create_evm_env(false))
            .expect("memo + list is a valid V2 request");
        assert_eq!(tx_env.tx_type, morph_primitives::MORPH_TX_TYPE_ID);
        assert_eq!(tx_env.version, Some(MORPH_TX_VERSION_2));
        assert_eq!(tx_env.fee_token_id, None);
        assert_eq!(tx_env.authorization_list.len(), 1);
    }

    /// `eth_call` / `eth_estimateGas` without authorizations (absent key or
    /// `[]`) simulate a V1 and size the L1 fee as such: no empty-list V2.
    #[test]
    fn try_into_tx_env_empty_authorization_list_builds_v1_env() {
        for authorization_list in [None, Some(vec![])] {
            let request = MorphTransactionRequest {
                inner: TransactionRequest {
                    authorization_list,
                    ..create_morph_transaction_request()
                },
                fee_token_id: None,
                fee_limit: None,
                reference: None,
                memo: Some(Bytes::from("memo")),
            };

            let tx_env = request
                .try_into_tx_env(&create_evm_env(false))
                .expect("memo without a list is a valid V1 request");
            assert_eq!(tx_env.tx_type, morph_primitives::MORPH_TX_TYPE_ID);
            assert_eq!(tx_env.version, Some(MORPH_TX_VERSION_1));
            assert!(tx_env.authorization_list.is_empty());

            let encoded = tx_env
                .rlp_bytes
                .as_ref()
                .expect("rlp_bytes must be populated");
            let envelope =
                MorphTxEnvelope::decode_2718(&mut encoded.as_ref()).expect("RLP should decode");
            let MorphTxEnvelope::Morph(signed) = envelope else {
                panic!("expected Morph envelope");
            };
            assert_eq!(signed.tx().version, MORPH_TX_VERSION_1);
            assert!(signed.tx().authorization_list.is_empty());
        }
    }

    /// Without authorizations a simulated MorphTx may create a contract.
    #[test]
    fn try_into_tx_env_create_without_authorizations_is_v1() {
        let mut inner = create_morph_transaction_request();
        inner.to = None;
        inner.input = TransactionInput::new(Bytes::from_static(&[0x60, 0x80]));
        let request = MorphTransactionRequest {
            inner,
            fee_token_id: Some(U64::from(1)),
            fee_limit: Some(U256::from(1000)),
            reference: None,
            memo: None,
        };

        let tx_env = request
            .try_into_tx_env(&create_evm_env(false))
            .expect("CREATE without authorizations is valid");
        assert_eq!(tx_env.version, Some(MORPH_TX_VERSION_1));
        assert!(tx_env.kind.is_create());
    }

    #[test]
    fn try_into_tx_env_v2_create_is_invalid_params() {
        let mut inner = create_v2_transaction_request();
        inner.to = None;
        inner.input = TransactionInput::new(Bytes::from_static(&[0x60, 0x80]));
        let request = MorphTransactionRequest {
            inner,
            fee_token_id: Some(U64::from(1)),
            fee_limit: Some(U256::from(1000)),
            reference: None,
            memo: None,
        };

        let err = request.try_into_tx_env(&create_evm_env(false)).unwrap_err();
        assert!(
            err.to_string()
                .contains("MorphTx with an authorization list cannot create a contract"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn try_into_tx_env_authorization_list_without_morph_fields_stays_eip7702() {
        let request = MorphTransactionRequest {
            inner: create_v2_transaction_request(),
            fee_token_id: None,
            fee_limit: None,
            reference: None,
            memo: None,
        };

        let tx_env = request
            .try_into_tx_env(&create_evm_env(false))
            .expect("conversion should succeed");
        assert_eq!(tx_env.tx_type, 4, "plain SetCode request");
        assert!(tx_env.version.is_none());
        assert_eq!(
            tx_env.rlp_bytes.as_ref().and_then(|b| b.first().copied()),
            Some(0x04)
        );
    }

    #[test]
    fn try_into_sim_tx_v2_from_json() {
        let request: MorphTransactionRequest = serde_json::from_value(serde_json::json!({
            "from": "0x0000000000000000000000000000000000000001",
            "to": "0x0000000000000000000000000000000000000002",
            "gas": "0x186a0",
            "maxFeePerGas": "0x3b9aca00",
            "maxPriorityFeePerGas": "0x5f5e100",
            "value": "0x0",
            "nonce": "0x1",
            "chainId": "0xb02",
            "feeTokenID": "0x1",
            "feeLimit": "0xde0b6b3a7640000",
            "authorizationList": [{
                "chainId": "0xb02",
                "address": "0x2222222222222222222222222222222222222222",
                "nonce": "0x1b",
                "yParity": "0x1",
                "r": "0x1",
                "s": "0x2"
            }]
        }))
        .expect("request should deserialize");

        let envelope = request
            .try_into_sim_tx()
            .expect("V2 request should build a MorphTx");
        let MorphTxEnvelope::Morph(signed) = envelope else {
            panic!("expected Morph variant");
        };
        assert_eq!(signed.tx().version, MORPH_TX_VERSION_2);
        assert_eq!(signed.tx().fee_token_id, 1);
        let list = &signed.tx().authorization_list;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].nonce, 0x1b);
    }

    #[test]
    fn from_consensus_tx_morph_tx_v2_outputs_authorization_list() {
        use alloy_consensus::Signed;

        let morph_tx = TxMorph {
            chain_id: 2818,
            nonce: 5,
            gas_limit: 50_000,
            max_fee_per_gas: 2_000_000_000,
            max_priority_fee_per_gas: 1_000_000,
            to: TxKind::Call(address!("0000000000000000000000000000000000000002")),
            fee_token_id: 3,
            fee_limit: U256::from(100_000),
            version: MORPH_TX_VERSION_2,
            authorization_list: vec![sample_signed_authorization()],
            ..Default::default()
        };
        let tx = MorphTxEnvelope::Morph(Signed::new_unchecked(
            morph_tx,
            Signature::new(U256::ZERO, U256::ZERO, false),
            Default::default(),
        ));
        let tx_info = TransactionInfo {
            hash: Some(B256::ZERO),
            block_hash: Some(B256::random()),
            block_number: Some(100),
            block_timestamp: None,
            index: Some(5),
            base_fee: Some(1_000_000_000),
        };

        let rpc_tx = MorphRpcTransaction::from_consensus_tx(tx, Address::ZERO, tx_info).unwrap();
        let json = serde_json::to_string(&rpc_tx).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(value["type"], "0x7f");
        assert_eq!(value["version"], "0x2");
        assert_eq!(json.matches("\"authorizationList\"").count(), 1);
        let list = value["authorizationList"].as_array().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(
            list[0]["address"],
            "0x0000000000000000000000000000000000000042"
        );
        assert_eq!(list[0]["nonce"], "0x7");
        assert_eq!(list[0]["yParity"], "0x1");
    }

    #[test]
    fn try_build_morph_tx_requires_chain_id() {
        let mut req = create_morph_transaction_request();
        req.chain_id = None;
        let result =
            try_build_morph_tx_from_request(&req, U64::from(1), U256::from(100), None, None);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("chain_id"));
    }

    #[test]
    fn try_build_morph_tx_rejects_conflicting_data_and_input() {
        let mut req = create_morph_transaction_request();
        req.input = TransactionInput {
            input: Some(Bytes::from_static(&[0x01])),
            data: Some(Bytes::from_static(&[0x02])),
        };

        let result =
            try_build_morph_tx_from_request(&req, U64::from(1), U256::from(100), None, None);

        assert_eq!(result.unwrap_err(), "data and input fields must match");
    }

    #[test]
    fn try_build_morph_tx_rejects_empty_contract_creation() {
        let mut req = create_morph_transaction_request();
        req.to = None;

        let result =
            try_build_morph_tx_from_request(&req, U64::from(1), U256::from(100), None, None);

        assert_eq!(result.unwrap_err(), "contract creation requires initcode");
    }

    #[test]
    fn try_build_morph_tx_sets_correct_tx_fields() {
        let req = create_morph_transaction_request();
        let result = try_build_morph_tx_from_request(
            &req,
            U64::from(2),
            U256::from(500_000),
            Some(B256::random()),
            Some(Bytes::from("memo")),
        );
        let tx = result.unwrap().unwrap();
        assert_eq!(tx.chain_id, 2818);
        assert_eq!(tx.gas_limit, 100000);
        assert_eq!(tx.nonce, 1);
        assert_eq!(tx.max_fee_per_gas, 1_000_000_000);
        assert_eq!(tx.value, U256::from(1000));
    }

    // =========================================================================
    // FromConsensusTx tests
    // =========================================================================

    #[test]
    fn from_consensus_tx_l1_message() {
        use alloy_primitives::Sealed;
        use morph_primitives::TxL1Msg;

        let l1_msg = TxL1Msg {
            queue_index: 42,
            gas_limit: 100_000,
            sender: address!("000000000000000000000000000000000000dead"),
            ..Default::default()
        };
        let tx = MorphTxEnvelope::L1Msg(Sealed::new_unchecked(l1_msg, B256::default()));
        let signer = Address::ZERO;
        let tx_info = TransactionInfo {
            hash: Some(B256::ZERO),
            block_hash: Some(B256::random()),
            block_number: Some(10),
            block_timestamp: None,
            index: Some(0),
            base_fee: Some(1000),
        };

        let rpc_tx = MorphRpcTransaction::from_consensus_tx(tx, signer, tx_info).unwrap();
        match rpc_tx.inner.inner() {
            MorphTxEnvelope::L1Msg(msg) => {
                assert_eq!(
                    msg.sender,
                    address!("000000000000000000000000000000000000dead")
                );
                assert_eq!(msg.queue_index, 42);
            }
            other => panic!("expected L1Msg variant, got {other:?}"),
        }

        let json = serde_json::to_string(&rpc_tx).unwrap();
        assert_eq!(json.matches("\"sender\"").count(), 1);
        assert_eq!(json.matches("\"queueIndex\"").count(), 1);

        // L1 messages must surface a single `"gasPrice":"0x0"` even though the
        // outer block carries a non-zero baseFee — the alloy generic path would
        // otherwise propagate baseFee into `gasPrice` and break fee indexers.
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["gasPrice"], "0x0");
        assert_eq!(json.matches("\"gasPrice\"").count(), 1);
    }

    #[test]
    fn from_consensus_tx_morph_tx() {
        use alloy_consensus::Signed;

        let morph_tx = TxMorph {
            chain_id: 2818,
            nonce: 5,
            gas_limit: 50_000,
            max_fee_per_gas: 2_000_000_000,
            max_priority_fee_per_gas: 1_000_000,
            fee_token_id: 3,
            fee_limit: U256::from(100_000),
            version: morph_primitives::transaction::morph_transaction::MORPH_TX_VERSION_1,
            reference: Some(B256::random()),
            memo: Some(Bytes::from("hello")),
            ..Default::default()
        };
        let tx = MorphTxEnvelope::Morph(Signed::new_unchecked(
            morph_tx,
            Signature::new(U256::ZERO, U256::ZERO, false),
            Default::default(),
        ));
        let signer = address!("0000000000000000000000000000000000000099");
        let tx_info = TransactionInfo {
            hash: Some(B256::ZERO),
            block_hash: Some(B256::random()),
            block_number: Some(100),
            block_timestamp: None,
            index: Some(5),
            base_fee: Some(1_000_000_000),
        };

        let rpc_tx = MorphRpcTransaction::from_consensus_tx(tx, signer, tx_info).unwrap();
        match rpc_tx.inner.inner() {
            MorphTxEnvelope::Morph(signed) => {
                assert_eq!(
                    signed.tx().version,
                    morph_primitives::transaction::morph_transaction::MORPH_TX_VERSION_1
                );
                assert_eq!(signed.tx().fee_token_id, 3);
                assert_eq!(signed.tx().fee_limit, U256::from(100_000));
                assert!(signed.tx().reference.is_some());
                assert_eq!(signed.tx().memo, Some(Bytes::from("hello")));
            }
            other => panic!("expected Morph variant, got {other:?}"),
        }

        let json = serde_json::to_string(&rpc_tx).unwrap();
        assert_eq!(json.matches("\"gas\"").count(), 1);
        assert_eq!(json.matches("\"gasLimit\"").count(), 0);
        assert_eq!(json.matches("\"version\"").count(), 1);
        assert_eq!(json.matches("\"feeTokenID\"").count(), 1);
        assert_eq!(json.matches("\"feeTokenId\"").count(), 0);
        assert_eq!(json.matches("\"feeLimit\"").count(), 1);
        assert_eq!(json.matches("\"reference\"").count(), 1);
        assert_eq!(json.matches("\"memo\"").count(), 1);
        assert!(
            !json.contains("\"authorizationList\""),
            "V1 transactions never emit authorizationList"
        );
    }

    #[test]
    fn from_consensus_tx_morph_tx_v0_omits_v1_fields() {
        use alloy_consensus::Signed;

        let morph_tx = TxMorph {
            chain_id: 2818,
            nonce: 756,
            gas_limit: 100_000,
            max_fee_per_gas: 85_000_000,
            max_priority_fee_per_gas: 83_000_000,
            fee_token_id: 2,
            fee_limit: U256::from(10_000_000),
            ..Default::default()
        };
        let tx = MorphTxEnvelope::Morph(Signed::new_unchecked(
            morph_tx,
            Signature::new(U256::ZERO, U256::ZERO, false),
            Default::default(),
        ));
        let tx_info = TransactionInfo {
            hash: Some(B256::ZERO),
            block_hash: Some(B256::random()),
            block_number: Some(19720219),
            block_timestamp: None,
            index: Some(0),
            base_fee: Some(1_000_000),
        };

        let rpc_tx = MorphRpcTransaction::from_consensus_tx(tx, Address::ZERO, tx_info).unwrap();
        let json = serde_json::to_string(&rpc_tx).unwrap();

        assert_eq!(json.matches("\"gas\"").count(), 1);
        assert_eq!(json.matches("\"feeTokenID\"").count(), 1);
        assert_eq!(json.matches("\"feeLimit\"").count(), 1);
        assert!(!json.contains("\"version\""));
        assert!(!json.contains("\"reference\""));
        assert!(!json.contains("\"memo\""));
    }

    #[test]
    fn from_consensus_tx_standard_eip1559() {
        use alloy_consensus::{Signed, TxEip1559};

        let tx = MorphTxEnvelope::Eip1559(Signed::new_unchecked(
            TxEip1559 {
                chain_id: 2818,
                nonce: 0,
                gas_limit: 21_000,
                max_fee_per_gas: 2_000_000_000,
                max_priority_fee_per_gas: 1_000_000,
                ..Default::default()
            },
            Signature::new(U256::ZERO, U256::ZERO, false),
            Default::default(),
        ));
        let signer = address!("0000000000000000000000000000000000000001");
        let tx_info = TransactionInfo {
            hash: Some(B256::ZERO),
            block_hash: None,
            block_number: None,
            block_timestamp: None,
            index: None,
            base_fee: Some(1_000_000_000),
        };

        let rpc_tx = MorphRpcTransaction::from_consensus_tx(tx, signer, tx_info).unwrap();
        assert!(matches!(rpc_tx.inner.inner(), MorphTxEnvelope::Eip1559(_)));

        let json = serde_json::to_string(&rpc_tx).unwrap();
        assert!(!json.contains("\"sender\""));
        assert!(!json.contains("\"queueIndex\""));
        assert!(!json.contains("\"version\""));
        assert!(!json.contains("\"feeTokenID\""));
        assert!(!json.contains("\"feeTokenId\""));
        assert!(!json.contains("\"feeLimit\""));
        assert!(!json.contains("\"reference\""));
        assert!(!json.contains("\"memo\""));
    }

    #[test]
    fn from_consensus_tx_effective_gas_price_calculated() {
        use alloy_consensus::{Signed, TxEip1559};

        let tx = MorphTxEnvelope::Eip1559(Signed::new_unchecked(
            TxEip1559 {
                chain_id: 2818,
                gas_limit: 21_000,
                max_fee_per_gas: 3_000_000_000,
                max_priority_fee_per_gas: 500_000_000,
                ..Default::default()
            },
            Signature::new(U256::ZERO, U256::ZERO, false),
            Default::default(),
        ));
        let base_fee = 1_000_000_000u64;
        let tx_info = TransactionInfo {
            hash: Some(B256::ZERO),
            block_hash: Some(B256::random()),
            block_number: Some(1),
            block_timestamp: None,
            index: Some(0),
            base_fee: Some(base_fee),
        };

        let rpc_tx = MorphRpcTransaction::from_consensus_tx(tx, Address::ZERO, tx_info).unwrap();
        // effective_gas_price = min(max_priority_fee, max_fee - base_fee) + base_fee
        // = min(500_000_000, 3_000_000_000 - 1_000_000_000) + 1_000_000_000
        // = 500_000_000 + 1_000_000_000 = 1_500_000_000
        assert_eq!(rpc_tx.effective_gas_price, Some(1_500_000_000));
    }

    #[test]
    fn try_into_tx_env_zero_tip_without_max_fee_is_zero_priced() {
        let evm_env = create_evm_env(true);

        // Omitting `maxFeePerGas` while passing `maxPriorityFeePerGas: 0` must produce
        // a zero-priced EIP-1559 TxEnv (matching geth's `ToMessage` / `DoEstimateGas`).
        let req = MorphTransactionRequest {
            inner: TransactionRequest {
                from: Some(address!("0000000000000000000000000000000000000001")),
                to: Some(address!("0000000000000000000000000000000000000002").into()),
                max_priority_fee_per_gas: Some(0),
                ..Default::default()
            },
            ..Default::default()
        };
        let tx_env = req.try_into_tx_env(&evm_env).unwrap();
        assert_eq!(tx_env.gas_price, 0);
        assert_eq!(tx_env.gas_priority_fee, Some(0));

        // Explicit positive `maxFeePerGas` with `maxPriorityFeePerGas: 0` must keep the cap.
        let req_with_cap = MorphTransactionRequest {
            inner: TransactionRequest {
                from: Some(address!("0000000000000000000000000000000000000001")),
                to: Some(address!("0000000000000000000000000000000000000002").into()),
                max_fee_per_gas: Some(2_000_000_000),
                max_priority_fee_per_gas: Some(0),
                ..Default::default()
            },
            ..Default::default()
        };
        let tx_env_with_cap = req_with_cap.try_into_tx_env(&evm_env).unwrap();
        assert_eq!(tx_env_with_cap.gas_price, 2_000_000_000);
        assert_eq!(tx_env_with_cap.gas_priority_fee, Some(0));

        // Non-zero `maxPriorityFeePerGas` without `maxFeePerGas` must remain priced at
        // `base_fee + tip`.
        let nonzero_tip = MorphTransactionRequest {
            inner: TransactionRequest {
                from: Some(address!("0000000000000000000000000000000000000001")),
                to: Some(address!("0000000000000000000000000000000000000002").into()),
                max_priority_fee_per_gas: Some(5),
                ..Default::default()
            },
            ..Default::default()
        };
        let tx_env_nonzero_tip = nonzero_tip.try_into_tx_env(&evm_env).unwrap();
        assert_eq!(tx_env_nonzero_tip.gas_price, 1_000_000_005);
        assert_eq!(tx_env_nonzero_tip.gas_priority_fee, Some(5));

        // Conflicting legacy `gasPrice` + `maxPriorityFeePerGas: 0` must still error.
        let conflicting = MorphTransactionRequest {
            inner: TransactionRequest {
                from: Some(address!("0000000000000000000000000000000000000001")),
                to: Some(address!("0000000000000000000000000000000000000002").into()),
                gas_price: Some(1_000_000_000),
                max_priority_fee_per_gas: Some(0),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(
            conflicting.try_into_tx_env(&evm_env).is_err(),
            "conflicting gasPrice and maxPriorityFeePerGas must still be rejected"
        );
    }

    #[test]
    fn try_into_tx_env_rejects_oversized_morph_tx_memo() {
        let evm_env = create_evm_env(true);

        // Exactly MAX_MEMO_LENGTH (64) bytes is accepted.
        let ok_req = MorphTransactionRequest {
            inner: create_morph_transaction_request(),
            fee_token_id: None,
            fee_limit: None,
            reference: None,
            memo: Some(Bytes::from(vec![0xaa; MAX_MEMO_LENGTH])),
        };
        assert!(ok_req.try_into_tx_env(&evm_env).is_ok());

        // MAX_MEMO_LENGTH + 1 (65) bytes is rejected.
        let bad_req = MorphTransactionRequest {
            inner: create_morph_transaction_request(),
            fee_token_id: None,
            fee_limit: None,
            reference: None,
            memo: Some(Bytes::from(vec![0xaa; MAX_MEMO_LENGTH + 1])),
        };
        let err = bad_req.try_into_tx_env(&evm_env).unwrap_err();
        match err {
            EthApiError::InvalidParams(msg) => {
                assert!(msg.contains("64 bytes"), "unexpected error: {msg}");
            }
            other => panic!("expected InvalidParams, got {other:?}"),
        }
    }

    #[test]
    fn try_into_tx_env_rejects_fee_limit_with_zero_fee_token_id() {
        let evm_env = create_evm_env(true);

        for fee_token_id in [None, Some(U64::ZERO)] {
            let bad_req = MorphTransactionRequest {
                inner: create_morph_transaction_request(),
                fee_token_id,
                fee_limit: Some(U256::from(100)),
                reference: Some(B256::repeat_byte(0x11)),
                memo: None,
            };
            let err = bad_req.try_into_tx_env(&evm_env).unwrap_err();
            match err {
                EthApiError::InvalidParams(msg) => {
                    assert!(
                        msg.contains("FeeLimit") && msg.contains("FeeTokenID"),
                        "unexpected error: {msg}"
                    );
                }
                other => panic!("expected InvalidParams, got {other:?}"),
            }
        }

        // Zero fee_limit with fee_token_id == 0 is permitted.
        let ok_req = MorphTransactionRequest {
            inner: create_morph_transaction_request(),
            fee_token_id: Some(U64::ZERO),
            fee_limit: Some(U256::ZERO),
            reference: Some(B256::repeat_byte(0x11)),
            memo: None,
        };
        assert!(ok_req.try_into_tx_env(&evm_env).is_ok());
    }

    #[test]
    fn simulate_call_normalization_keeps_morph_fields_with_legacy_gas_price() {
        let base_inner = || TransactionRequest {
            chain_id: Some(2818),
            nonce: Some(3),
            gas: Some(50_000),
            gas_price: Some(2_000_000_000),
            to: Some(TxKind::Call(address!(
                "0000000000000000000000000000000000000002"
            ))),
            ..Default::default()
        };
        let morph_req = || MorphTransactionRequest {
            inner: base_inner(),
            fee_token_id: Some(U64::from(1)),
            fee_limit: Some(U256::from(1234)),
            reference: Some(B256::repeat_byte(0xab)),
            memo: Some(Bytes::from_static(b"sim")),
        };

        // `eth_simulateV1`: `feeTokenID`, `reference`, or `memo` with legacy `gasPrice` builds
        // TxMorph with `max_fee_per_gas == max_priority_fee_per_gas == gasPrice`.
        let normalized = normalize_simulate_call(morph_req()).expect("no fee conflict");
        assert_eq!(normalized.inner.gas_price, None);
        match normalized
            .try_into_sim_tx()
            .expect("normalized call must build TxMorph")
        {
            MorphTxEnvelope::Morph(signed) => {
                assert_eq!(signed.tx().fee_token_id, 1);
                assert_eq!(signed.tx().fee_limit, U256::from(1234));
                assert_eq!(signed.tx().reference, Some(B256::repeat_byte(0xab)));
                assert_eq!(signed.tx().memo, Some(Bytes::from_static(b"sim")));
                assert_eq!(signed.tx().max_fee_per_gas, 2_000_000_000);
                assert_eq!(signed.tx().max_priority_fee_per_gas, 2_000_000_000);
            }
            other => panic!("expected MorphTx, got {other:?}"),
        }

        // `eth_fillTransaction` converts the raw request: legacy `gasPrice` keeps building a
        // legacy transaction, as geth's `toTransaction` does.
        assert!(matches!(
            morph_req().try_into_sim_tx().unwrap(),
            MorphTxEnvelope::Legacy(_)
        ));

        // Without Morph fields, normalization leaves legacy `gasPrice` untouched.
        let legacy_req = MorphTransactionRequest {
            inner: base_inner(),
            fee_token_id: None,
            fee_limit: None,
            reference: None,
            memo: None,
        };
        let legacy_req = normalize_simulate_call(legacy_req).unwrap();
        assert_eq!(legacy_req.inner.gas_price, Some(2_000_000_000));
        assert!(matches!(
            legacy_req.try_into_sim_tx().unwrap(),
            MorphTxEnvelope::Legacy(_)
        ));

        // `gasPrice` plus an explicit EIP-1559 fee field on a MorphTx is a conflict.
        let mut conflicting = morph_req();
        conflicting.inner.max_fee_per_gas = Some(3_000_000_000);
        assert!(matches!(
            normalize_simulate_call(conflicting),
            Err(EthApiError::InvalidParams(_))
        ));
    }

    #[test]
    fn simulate_call_normalization_accepts_legacy_gas_price_with_authorization_list() {
        // Upstream `resolve_transaction` later fills unset EIP-1559 fields with zero for a
        // 7702-shaped request; normalizing first must not mistake those for caller input.
        let request = MorphTransactionRequest {
            inner: TransactionRequest {
                chain_id: Some(2818),
                nonce: Some(0),
                gas: Some(100_000),
                gas_price: Some(1_000_000),
                to: Some(TxKind::Call(address!(
                    "0000000000000000000000000000000000000002"
                ))),
                authorization_list: Some(vec![sample_signed_authorization()]),
                ..Default::default()
            },
            fee_token_id: Some(U64::from(1)),
            fee_limit: None,
            reference: None,
            memo: None,
        };
        let normalized = normalize_simulate_call(request).expect("only gasPrice was set");
        assert_eq!(normalized.inner.max_fee_per_gas, Some(1_000_000));
        assert_eq!(normalized.inner.max_priority_fee_per_gas, Some(1_000_000));
        match normalized.try_into_sim_tx().expect("must build a MorphTx") {
            MorphTxEnvelope::Morph(signed) => {
                assert_eq!(signed.tx().version, MORPH_TX_VERSION_2);
                assert_eq!(signed.tx().authorization_list.len(), 1);
            }
            other => panic!("expected MorphTx, got {other:?}"),
        }
    }
}
