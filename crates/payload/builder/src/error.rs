//! Morph payload builder error types.

/// Errors that can occur during Morph payload building.
#[derive(Debug, thiserror::Error)]
pub enum MorphPayloadBuilderError {
    /// Blob transactions are not supported on Morph L2.
    #[error("blob transactions are not supported")]
    BlobTransactionRejected,

    /// Failed to recover transaction signer.
    #[error("failed to recover transaction signer")]
    TransactionEcRecoverFailed,

    /// Invalid transaction in the caller-supplied transaction list.
    #[error("invalid supplied transaction: {error}")]
    InvalidSuppliedTransaction {
        /// Human-readable validation error.
        error: String,
    },

    /// Failed to decode transaction from payload attributes.
    #[error("failed to decode transaction: {0}")]
    TransactionDecodeError(#[from] alloy_rlp::Error),

    /// L1 message appears after regular transaction.
    #[error("L1 message appears after regular transaction")]
    L1MessageAfterRegularTx,

    /// A supplied transaction did not fit the block gas limit during a deterministic build.
    ///
    /// Only raised when `no_tx_pool` is set. During sequencer assembly (`!no_tx_pool`), L1
    /// messages that do not fit stop L1 packing and roll over to the next block, whereas
    /// caller-supplied L2 transactions that do not fit raise [`Self::InvalidSuppliedTransaction`].
    #[error(
        "transaction {tx_index} exceeds block gas limit during deterministic build: \
         tx_gas={tx_gas}, block_available_gas={block_available_gas}, \
         block_gas_limit={block_gas_limit}"
    )]
    BlockGasLimitExceeded {
        /// Index of the offending transaction in the supplied list.
        tx_index: usize,
        /// Gas limit of the offending transaction.
        tx_gas: u64,
        /// Gas the block had left for the transaction, in the dimension that was too small.
        block_available_gas: u64,
        /// Gas limit of the block being built.
        block_gas_limit: u64,
    },

    /// Generic storage error (e.g. an EVM database error or a `ProviderError`).
    #[error("storage error: {0}")]
    Storage(String),
}
