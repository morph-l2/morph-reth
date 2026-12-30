//! Block gas pool.

use evm2::{EvmFeatures, Version};
use reth_evm::GasOutput;

/// The gas of a block that its transactions so far made unavailable to later ones.
///
/// EIP-8037 gives execution gas and state gas one block gas limit each, and a transaction has to
/// fit both. Without it, all gas is execution gas.
///
/// The executor and the payload builder both ask this type whether a transaction fits. If they
/// decided on their own, the builder could pack a block that every node rejects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockGasPool {
    execution_used: u64,
    state_used: u64,
}

impl BlockGasPool {
    /// Checks that a transaction fits what is left of `block_gas_limit`.
    ///
    /// Fails with the gas that is left in the dimension the transaction does not fit.
    pub fn check(
        &self,
        version: &Version,
        block_gas_limit: u64,
        tx_gas_limit: u64,
        is_l1_msg: bool,
    ) -> Result<(), u64> {
        let separate = version.feature(EvmFeatures::EIP8037);

        // Gas above the EIP-7825 cap can only become state gas. L1 messages are exempt from it.
        let execution_limit = if separate && !is_l1_msg {
            tx_gas_limit.min(version.tx_gas_limit_cap)
        } else {
            tx_gas_limit
        };
        let execution_left = block_gas_limit.saturating_sub(self.execution_used);
        if execution_limit > execution_left {
            return Err(execution_left);
        }

        let state_left = block_gas_limit.saturating_sub(self.state_used);
        if separate && tx_gas_limit > state_left {
            return Err(state_left);
        }
        Ok(())
    }

    /// Takes the gas of an executed transaction out of the pool.
    ///
    /// L1 messages take their whole gas limit, from both dimensions: Morph geth does not return
    /// the gas they leave unused to the block. Other transactions take what they used.
    pub fn consume(&mut self, tx_gas_limit: u64, is_l1_msg: bool, gas: &GasOutput) {
        let (execution, state) = if is_l1_msg {
            (tx_gas_limit, tx_gas_limit)
        } else {
            (gas.regular_gas_used(), gas.state_gas_used())
        };
        self.execution_used = self.execution_used.saturating_add(execution);
        self.state_used = self.state_used.saturating_add(state);
    }

    /// Returns the gas taken from the fuller dimension.
    ///
    /// Once less than the smallest transaction is left there, no transaction fits the block.
    pub fn max_used(&self) -> u64 {
        self.execution_used.max(self.state_used)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use morph_chainspec::hardfork::MorphHardfork;
    use morph_revm::morph_version;

    const BLOCK_GAS_LIMIT: u64 = 45_000_000;
    const EXECUTION_GAS_CAP: u64 = 16_777_216;

    fn version(spec: MorphHardfork) -> Version {
        morph_version(spec, 2818, BLOCK_GAS_LIMIT)
    }

    /// A pool after one regular transaction.
    fn pool(execution: u64, state: u64) -> BlockGasPool {
        let mut pool = BlockGasPool::default();
        let gas = GasOutput::new_with_regular(execution + state, execution, state);
        pool.consume(BLOCK_GAS_LIMIT, false, &gas);
        pool
    }

    #[test]
    fn before_monteverde_there_is_one_dimension() {
        let version = version(MorphHardfork::Celadon);
        let check = |pool: BlockGasPool, gas_limit| {
            let regular = pool.check(&version, BLOCK_GAS_LIMIT, gas_limit, false);
            let l1_msg = pool.check(&version, BLOCK_GAS_LIMIT, gas_limit, true);
            assert_eq!(regular, l1_msg);
            regular
        };
        assert_eq!(check(BlockGasPool::default(), BLOCK_GAS_LIMIT), Ok(()));
        assert_eq!(
            check(BlockGasPool::default(), BLOCK_GAS_LIMIT + 1),
            Err(BLOCK_GAS_LIMIT)
        );

        // The whole gas limit has to fit, however far above 2^24 it is.
        let pool = pool(5_000_000, 0);
        assert_eq!(check(pool, 40_000_000), Ok(()));
        assert_eq!(check(pool, 40_000_001), Err(40_000_000));
        assert_eq!(check(pool, u64::MAX), Err(40_000_000));
        assert_eq!(pool.max_used(), 5_000_000);
    }

    #[test]
    fn from_monteverde_a_transaction_has_to_fit_both_dimensions() {
        let version = version(MorphHardfork::Monteverde);
        let check = |execution, state, gas_limit| {
            pool(execution, state).check(&version, BLOCK_GAS_LIMIT, gas_limit, false)
        };

        // Execution gas: only the part of the limit up to the cap counts.
        let execution_used = BLOCK_GAS_LIMIT - EXECUTION_GAS_CAP;
        assert_eq!(check(execution_used, 0, BLOCK_GAS_LIMIT), Ok(()));
        assert_eq!(
            check(execution_used + 1, 0, BLOCK_GAS_LIMIT),
            Err(EXECUTION_GAS_CAP - 1)
        );
        assert_eq!(check(BLOCK_GAS_LIMIT - 21_000, 0, 21_000), Ok(()));
        assert_eq!(check(BLOCK_GAS_LIMIT - 21_000, 0, 21_001), Err(21_000));

        // State gas: the whole limit counts, because all of it can become state gas.
        assert_eq!(check(0, 5_000_000, 40_000_000), Ok(()));
        assert_eq!(check(0, 5_000_000, 40_000_001), Err(40_000_000));

        // One full dimension closes the block, whatever is left of the other.
        assert_eq!(check(BLOCK_GAS_LIMIT, 0, 12_000), Err(0));
        assert_eq!(check(0, BLOCK_GAS_LIMIT, 12_000), Err(0));
        assert_eq!(pool(3, 7).max_used(), 7);
        assert_eq!(pool(7, 3).max_used(), 7);
    }

    #[test]
    fn l1_messages_take_their_gas_limit_from_both_dimensions() {
        let version = version(MorphHardfork::Monteverde);
        let mut pool = BlockGasPool::default();
        // Used little of either kind of gas.
        let gas = GasOutput::new_with_regular(15_000, 15_000, 0);
        pool.consume(20_000_000, true, &gas);
        assert_eq!(pool, self::pool(20_000_000, 20_000_000));

        // They may use gas above the cap for execution, so all of it has to fit there too.
        pool.consume(
            0,
            false,
            &GasOutput::new_with_regular(8_000_000, 8_000_000, 0),
        );
        let check = |is_l1_msg| pool.check(&version, BLOCK_GAS_LIMIT, 20_000_000, is_l1_msg);
        assert_eq!(check(false), Ok(()));
        assert_eq!(check(true), Err(17_000_000));
    }
}
