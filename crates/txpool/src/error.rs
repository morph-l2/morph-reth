//! Error types for Morph transaction pool validation.
//!
//! This module defines error types specific to MorphTx (0x7F) validation,
//! which allows users to pay gas fees using ERC20 tokens.

use alloy_primitives::{Address, U256};
use reth_transaction_pool::error::{InvalidPoolTransactionError, PoolTransactionError};
use std::fmt;

/// Errors that can occur during MorphTx validation.
///
/// These errors are specific to transactions that use ERC20 tokens for gas payment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MorphTxError {
    /// Transaction does not contain valid MorphTx fee fields.
    InvalidTokenId,

    /// Token is not registered in the L2TokenRegistry.
    TokenNotFound {
        /// The requested token ID.
        token_id: u16,
    },

    /// Token is registered but not active for gas payment.
    TokenNotActive {
        /// The token ID that is not active.
        token_id: u16,
    },

    /// Token price ratio is zero or invalid.
    InvalidPriceRatio {
        /// The token ID with invalid price.
        token_id: u16,
    },

    /// Token scale is zero or invalid.
    InvalidTokenScale {
        /// The token ID with invalid scale.
        token_id: u16,
    },

    /// Insufficient ERC20 token balance to pay for gas.
    InsufficientTokenBalance {
        /// The token ID.
        token_id: u16,
        /// The token address.
        token_address: Address,
        /// The spendable token amount: the balance, capped by a non-zero `fee_limit`.
        balance: U256,
        /// The required token amount.
        required: U256,
    },

    /// Insufficient ETH balance to pay for transaction value.
    /// MorphTx still requires ETH for the `value` field. On the `fee_token_id == 0`
    /// ETH-fee path this also covers the full cost (gas + L1 data fee + value).
    InsufficientEthForValue {
        /// The ETH balance.
        balance: U256,
        /// The transaction value, or the full ETH cost on the ETH-fee path.
        value: U256,
    },

    /// The gas limit does not cover the account that the transaction creates for its sender.
    ///
    /// Not `IntrinsicGasTooLow`, which penalizes the peer: whether the sender has an account
    /// depends on the state, and the peer can be at another block.
    NewSenderGasTooLow {
        /// The gas limit of the transaction.
        gas_limit: u64,
        /// The gas it needs before it runs, including the account.
        required: u64,
    },

    /// The token's balanceOf call reverted or returned malformed data.
    TokenBalanceQueryFailed {
        /// Token whose balance could not be evaluated.
        token_id: u16,
    },

    /// MorphTx format validation failed (version, memo length, gas fee ordering).
    InvalidFormat {
        /// Reason for the validation failure.
        reason: String,
    },

    /// Transaction type or version requires a hardfork that is not yet active on this node.
    ///
    /// Separated from [`Self::InvalidFormat`] / `TxTypeNotSupported` so peers that are one
    /// block ahead across a hardfork boundary are not penalized or banned for relaying valid
    /// post-fork transactions.
    ForkNotActive {
        /// Human-readable description of the inactive hardfork gate.
        reason: String,
    },
}

impl fmt::Display for MorphTxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTokenId => {
                write!(f, "invalid MorphTx fee fields")
            }
            Self::TokenNotFound { token_id } => {
                write!(
                    f,
                    "token ID {token_id} is not registered in L2TokenRegistry"
                )
            }
            Self::TokenNotActive { token_id } => {
                write!(f, "token ID {token_id} is not active for gas payment")
            }
            Self::InvalidPriceRatio { token_id } => {
                write!(f, "token ID {token_id} has invalid price ratio (zero)")
            }
            Self::InvalidTokenScale { token_id } => {
                write!(f, "token ID {token_id} has invalid scale (zero)")
            }
            Self::InsufficientTokenBalance {
                token_id,
                token_address,
                balance,
                required,
            } => {
                write!(
                    f,
                    "insufficient token balance for token ID {token_id} ({token_address}): \
                     balance {balance}, required {required}"
                )
            }
            Self::InsufficientEthForValue { balance, value } => {
                write!(
                    f,
                    "insufficient ETH balance for transaction value: balance {balance}, value {value}"
                )
            }
            Self::NewSenderGasTooLow {
                gas_limit,
                required,
            } => {
                write!(
                    f,
                    "gas limit {gas_limit} is too low: the first transaction of an account that \
                     holds only tokens also pays for creating the account, {required} gas in all"
                )
            }
            Self::TokenBalanceQueryFailed { token_id } => {
                write!(f, "balanceOf failed for token ID {token_id}")
            }
            Self::InvalidFormat { reason } => {
                write!(f, "invalid MorphTx format: {reason}")
            }
            Self::ForkNotActive { reason } => {
                write!(f, "{reason}")
            }
        }
    }
}

impl std::error::Error for MorphTxError {}

impl PoolTransactionError for MorphTxError {
    fn is_bad_transaction(&self) -> bool {
        // MorphTx validation errors are not necessarily "bad" transactions that warrant
        // peer penalization. They are often just insufficient balance, inactive tokens,
        // or a peer being slightly ahead across a hardfork activation boundary.
        match self {
            // Missing/invalid MorphTx fee fields indicate malformed transaction input.
            Self::InvalidTokenId => true,
            // Format violations (bad version, memo too long, etc.) are malformed input.
            Self::InvalidFormat { .. } => true,
            // Fork not yet active on our local head - peer may simply be 1 block ahead
            Self::ForkNotActive { .. } => false,
            // Token not found or not active - could be due to temporary state, not penalizable
            Self::TokenNotFound { .. } | Self::TokenNotActive { .. } => false,
            // Invalid price ratio, scale, or balanceOf failure - state/config issue, not penalizable
            Self::InvalidPriceRatio { .. }
            | Self::InvalidTokenScale { .. }
            | Self::TokenBalanceQueryFailed { .. } => false,
            // Insufficient balance or fee limit - normal validation failure
            Self::InsufficientTokenBalance { .. } | Self::InsufficientEthForValue { .. } => false,
            // Depends on whether the sender has an account in the state we validate against
            Self::NewSenderGasTooLow { .. } => false,
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl From<MorphTxError> for InvalidPoolTransactionError {
    fn from(err: MorphTxError) -> Self {
        match err {
            MorphTxError::InsufficientEthForValue { balance, value } => Self::Overdraft {
                cost: value,
                balance,
            },
            // Keep `InsufficientTokenBalance` as `Other` rather than `Overdraft` so RPC
            // callers receive the token-denominated message instead of ETH wei wording.
            _ => Self::Other(Box::new(err)),
        }
    }
}

/// Separates a transaction verdict from an unavailable validation state.
/// Only `Invalid` can become an `InvalidPoolTransactionError`.
#[derive(Debug, PartialEq, Eq)]
pub enum MorphTxValidationError<E> {
    /// The state was read successfully and the transaction failed validation.
    Invalid(MorphTxError),
    /// Validation could not read the required state; retry without blaming the transaction.
    State(E),
}

impl<E> From<MorphTxError> for MorphTxValidationError<E> {
    fn from(error: MorphTxError) -> Self {
        Self::Invalid(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::address;

    #[test]
    fn test_error_display() {
        let err = MorphTxError::InvalidTokenId;
        assert!(err.to_string().contains("invalid MorphTx fee fields"));

        let err = MorphTxError::TokenNotFound { token_id: 1 };
        assert!(err.to_string().contains("token ID 1"));
        assert!(err.to_string().contains("not registered"));

        let err = MorphTxError::TokenNotActive { token_id: 2 };
        assert!(err.to_string().contains("token ID 2"));
        assert!(err.to_string().contains("not active"));

        let err = MorphTxError::InsufficientTokenBalance {
            token_id: 1,
            token_address: address!("1234567890123456789012345678901234567890"),
            balance: U256::from(50),
            required: U256::from(100),
        };
        assert!(err.to_string().contains("token ID 1"));
        assert!(err.to_string().contains("50"));
        assert!(err.to_string().contains("100"));
    }

    #[test]
    fn test_error_conversion() {
        let err = MorphTxError::InvalidTokenId;
        let pool_err: InvalidPoolTransactionError = err.into();
        assert!(matches!(pool_err, InvalidPoolTransactionError::Other(_)));
    }

    #[test]
    fn test_error_conversion_insufficient_eth() {
        let err = MorphTxError::InsufficientEthForValue {
            balance: U256::from(50),
            value: U256::from(100),
        };
        let pool_err: InvalidPoolTransactionError = err.into();
        assert!(matches!(
            pool_err,
            InvalidPoolTransactionError::Overdraft { .. }
        ));
    }

    #[test]
    fn test_error_conversion_insufficient_token() {
        use alloy_primitives::TxHash;
        use reth_transaction_pool::error::PoolError;

        let err = MorphTxError::InsufficientTokenBalance {
            token_id: 1,
            token_address: address!("1234567890123456789012345678901234567890"),
            balance: U256::from(30),
            required: U256::from(60),
        };
        let pool_err: InvalidPoolTransactionError = err.into();
        assert!(matches!(pool_err, InvalidPoolTransactionError::Other(_)));
        assert!(
            pool_err.to_string().contains("insufficient token balance"),
            "expected token balance error message, got: {pool_err}"
        );
        assert!(!PoolError::new(TxHash::ZERO, pool_err).is_bad_transaction());
    }

    #[test]
    fn test_is_bad_transaction() {
        use alloy_primitives::TxHash;
        use reth_transaction_pool::error::PoolError;

        // Malformed = bad
        assert!(MorphTxError::InvalidTokenId.is_bad_transaction());
        assert!(
            MorphTxError::InvalidFormat {
                reason: "test".into()
            }
            .is_bad_transaction()
        );

        // Fork not active = not bad (peer may be 1 block ahead across a fork boundary)
        let fork_err = MorphTxError::ForkNotActive {
            reason: "MorphTx version 2 is not yet active (celadon fork not reached)".into(),
        };
        assert!(!fork_err.is_bad_transaction());
        let pool_fork_err: InvalidPoolTransactionError = fork_err.into();
        assert!(!PoolError::new(TxHash::ZERO, pool_fork_err).is_bad_transaction());

        // Insufficient funds = not bad (shouldn't penalize peer)
        assert!(
            !MorphTxError::InsufficientTokenBalance {
                token_id: 1,
                token_address: Address::ZERO,
                balance: U256::ZERO,
                required: U256::from(1u64),
            }
            .is_bad_transaction()
        );

        assert!(
            !MorphTxError::InsufficientEthForValue {
                balance: U256::ZERO,
                value: U256::from(1u64),
            }
            .is_bad_transaction()
        );

        // Token state issues = not bad
        assert!(!MorphTxError::TokenNotFound { token_id: 1 }.is_bad_transaction());
        assert!(!MorphTxError::TokenNotActive { token_id: 1 }.is_bad_transaction());
        assert!(!MorphTxError::InvalidPriceRatio { token_id: 1 }.is_bad_transaction());
        assert!(!MorphTxError::InvalidTokenScale { token_id: 1 }.is_bad_transaction());
        assert!(!MorphTxError::TokenBalanceQueryFailed { token_id: 1 }.is_bad_transaction());

        // The sender may have an account at the block the peer is at = not bad
        assert!(
            !MorphTxError::NewSenderGasTooLow {
                gas_limit: 1,
                required: 2,
            }
            .is_bad_transaction()
        );
    }

    #[test]
    fn test_error_display_all_variants() {
        // Verify all variants produce non-empty display strings
        let variants: Vec<MorphTxError> = vec![
            MorphTxError::InvalidTokenId,
            MorphTxError::TokenNotFound { token_id: 1 },
            MorphTxError::TokenNotActive { token_id: 2 },
            MorphTxError::InvalidPriceRatio { token_id: 3 },
            MorphTxError::InvalidTokenScale { token_id: 3 },
            MorphTxError::InsufficientTokenBalance {
                token_id: 4,
                token_address: Address::ZERO,
                balance: U256::from(10u64),
                required: U256::from(20u64),
            },
            MorphTxError::InsufficientEthForValue {
                balance: U256::from(5u64),
                value: U256::from(10u64),
            },
            MorphTxError::NewSenderGasTooLow {
                gas_limit: 21_000,
                required: 198_600,
            },
            MorphTxError::InvalidFormat {
                reason: "bad version".into(),
            },
        ];

        for err in variants {
            let display = err.to_string();
            assert!(
                !display.is_empty(),
                "Display for {err:?} should not be empty"
            );
        }
    }
}
