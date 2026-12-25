//! Morph-specific precompile provider.
//!
//! This module provides Morph-specific precompile sets. Through Celadon they match the Go
//! implementation at <https://github.com/morph-l2/go-ethereum/blob/main/core/vm/contracts.go>;
//! Monteverde exists only in morph-reth.
//!
//! ## Precompile Sets by Hardfork (Incremental Evolution)
//!
//! ```text
//! Berlin (base)
//!   └── Bernoulli/Curie = Berlin with ripemd160/blake2f replaced by disabled stubs
//!         └── Morph203/Viridian = Bernoulli with ripemd160/blake2f re-enabled (working)
//!               └── Emerald/Jade/Celadon = Morph203 + Osaka precompiles
//!                     └── Monteverde = Emerald without the pairing limit
//!                                      + post-quantum signature verification
//! ```
//!
//! | Hardfork         | Base      | Changes                                                   | Notes                         |
//! |------------------|-----------|----------------------------------------------------------|-------------------------------|
//! | Bernoulli/Curie  | Berlin    | ripemd160/blake2f as disabled stubs; modexp 32B limit    | -                             |
//! | Morph203/Viridian| Bernoulli | blake2f/ripemd160 re-enabled; BN256 pairing 4-pair limit | -                             |
//! | Emerald          | Morph203  | BLS12-381, P256verify; modexp EIP-7823/7883 upgrade      | NO KZG (0x0a)                 |
//! | Monteverde       | Emerald   | no pairing limit; ML-DSA-65 (0x0113), SLH-DSA (0x0115)   | NO KZG (0x0a)                 |
//!
//! ## Why Disabled Stubs?
//!
//! go-ethereum's `PrecompiledContractsBernoulli` includes 0x03 (ripemd160) and 0x09 (blake2f)
//! as disabled stubs (`ripemd160hashDisabled`, `blake2FDisabled`). This has two effects:
//!
//! 1. Both addresses are included in `PrecompiledAddressesBernoulli`, so they get **warmed**
//!    via `StateDB.Prepare` (EIP-2929). CALL costs 100 gas (warm) instead of 2600 (cold).
//!
//! 2. When called, go-eth's CALL handler sets `gas = 0` for any non-revert error, consuming
//!    all forwarded gas. A `PrecompileHalt` also consumes all forwarded gas (the parent does
//!    not reclaim gas when the sub-call neither succeeds nor reverts).
//!
//! Omitting these stubs causes morph-reth to treat 0x03/0x09 as cold empty accounts (2600
//! base cost, forwarded gas returned), creating a gas mismatch vs go-ethereum.

use crate::{
    evm::{MorphEvm, MorphEvmTypes},
    pq,
};
use alloy_primitives::Address;
use evm2::{
    SpecId,
    interpreter::{GasTracker, Message},
    precompiles::{
        BLS12_381_G1_ADD, BLS12_381_G1_MSM, BLS12_381_G2_ADD, BLS12_381_G2_MSM,
        BLS12_381_MAP_FP_TO_G1, BLS12_381_MAP_FP2_TO_G2, BLS12_381_PAIRING, BN254_PAIR_ISTANBUL,
        MODEXP_OSAKA, P256VERIFY_OSAKA, Precompile, PrecompileError, PrecompileHalt, PrecompileId,
        PrecompileMap, PrecompileResult, Precompiles, bn254, modexp,
    },
    utils::u64_to_address,
};
use morph_chainspec::hardfork::MorphHardfork;
use std::{borrow::Cow, sync::OnceLock};

/// Standard precompile addresses
pub mod addresses {
    use super::{Address, u64_to_address};

    /// ecrecover precompile address (1)
    pub const ECRECOVER: Address = u64_to_address(1);
    /// sha256 precompile address (2)
    pub const SHA256: Address = u64_to_address(2);
    /// ripemd160 precompile address (3)
    pub const RIPEMD160: Address = u64_to_address(3);
    /// identity/datacopy precompile address (4)
    pub const IDENTITY: Address = u64_to_address(4);
    /// modexp precompile address (5)
    pub const MODEXP: Address = u64_to_address(5);
    /// bn256Add precompile address (6)
    pub const BN256_ADD: Address = u64_to_address(6);
    /// bn256ScalarMul precompile address (7)
    pub const BN256_MUL: Address = u64_to_address(7);
    /// bn256Pairing precompile address (8)
    pub const BN256_PAIRING: Address = u64_to_address(8);
    /// blake2f precompile address (9)
    pub const BLAKE2F: Address = u64_to_address(9);
    /// point evaluation precompile address (10) - EIP-4844
    pub const POINT_EVALUATION: Address = u64_to_address(10);
    /// BLS12-381 G1 Add precompile address (0x0b)
    pub const BLS12_G1ADD: Address = u64_to_address(0x0b);
    /// BLS12-381 G1 MultiExp precompile address (0x0c)
    pub const BLS12_G1MULTIEXP: Address = u64_to_address(0x0c);
    /// BLS12-381 G2 Add precompile address (0x0d)
    pub const BLS12_G2ADD: Address = u64_to_address(0x0d);
    /// BLS12-381 G2 MultiExp precompile address (0x0e)
    pub const BLS12_G2MULTIEXP: Address = u64_to_address(0x0e);
    /// BLS12-381 Pairing precompile address (0x0f)
    pub const BLS12_PAIRING: Address = u64_to_address(0x0f);
    /// BLS12-381 Map FP to G1 precompile address (0x10)
    pub const BLS12_MAP_FP_TO_G1: Address = u64_to_address(0x10);
    /// BLS12-381 Map FP2 to G2 precompile address (0x11)
    pub const BLS12_MAP_FP2_TO_G2: Address = u64_to_address(0x11);
    /// P256verify precompile address (256) - RIP-7212
    pub const P256_VERIFY: Address = u64_to_address(256);
    /// ML-DSA-65 signature verification precompile address (0x0113)
    pub const ML_DSA_65_VERIFY: Address = u64_to_address(0x0113);
    /// SLH-DSA-SHA2-128s signature verification precompile address (0x0115)
    pub const SLH_DSA_SHA2_128S_VERIFY: Address = u64_to_address(0x0115);
}

/// Precompile table of a Morph hardfork.
type MorphPrecompileMap = PrecompileMap<MorphEvmTypes>;

/// Returns the precompile provider of a Morph hardfork.
///
/// Through Celadon, hardforks map to their precompile sets as in the Go implementation:
/// <https://github.com/morph-l2/go-ethereum/blob/main/core/vm/contracts.go>
pub fn morph_precompiles(spec: MorphHardfork) -> Precompiles<MorphEvmTypes> {
    Precompiles::new(Cow::Borrowed(precompiles_for(spec)))
}

/// Returns the precompile table of a Morph hardfork.
fn precompiles_for(spec: MorphHardfork) -> &'static MorphPrecompileMap {
    match spec {
        // Bernoulli and Curie share the same precompile set
        // Go implementation has no PrecompiledContractsCurie
        MorphHardfork::Bernoulli | MorphHardfork::Curie => bernoulli(),
        // Morph203 and Viridian share the same precompile set
        MorphHardfork::Morph203 | MorphHardfork::Viridian => morph203(),
        // Emerald, Jade and Celadon share the same precompile set.
        MorphHardfork::Emerald | MorphHardfork::Jade | MorphHardfork::Celadon => emerald(),
        MorphHardfork::Monteverde => monteverde(),
        hardfork => unreachable!("unsupported Morph hardfork: {hardfork:?}"),
    }
}

/// The Berlin precompiles Morph's sets derive from.
fn berlin() -> Precompiles<MorphEvmTypes> {
    Precompiles::base(SpecId::BERLIN)
}

/// A non-fatal failure: the CALL fails and burns its forwarded gas, as go-ethereum's CALL
/// handler does for any non-revert precompile error.
fn halt(reason: &'static str) -> PrecompileResult {
    Err(PrecompileError::Halt(PrecompileHalt::Other(Cow::Borrowed(
        reason,
    ))))
}

/// Disabled stub for ripemd160 (0x03) in Bernoulli/Curie hardfork.
///
/// Returns a `PrecompileHalt` so the CALL handler treats the call as failure and
/// burns all forwarded gas, matching go-ethereum's behavior where a disabled
/// precompile error causes the CALL handler to consume all remaining gas.
fn ripemd160_disabled(
    _evm: &mut MorphEvm<'_>,
    _message: &Message<MorphEvmTypes>,
    _gas: &mut GasTracker,
) -> PrecompileResult {
    halt("ripemd160 precompile disabled in Bernoulli/Curie hardfork")
}

/// Disabled stub for blake2f (0x09) in Bernoulli/Curie hardfork.
///
/// Returns a `PrecompileHalt` so the CALL handler treats the call as failure and
/// burns all forwarded gas, matching go-ethereum's behavior where a disabled
/// precompile error causes the CALL handler to consume all remaining gas.
fn blake2f_disabled(
    _evm: &mut MorphEvm<'_>,
    _message: &Message<MorphEvmTypes>,
    _gas: &mut GasTracker,
) -> PrecompileResult {
    halt("blake2f precompile disabled in Bernoulli/Curie hardfork")
}

/// Checks if a 32-byte big-endian length field at `offset` in `data` exceeds 32.
///
/// Right-pads with zeros if `data` is shorter than `offset + 32`, matching
/// go-ethereum's `getData` semantics.
fn modexp_len_exceeds_32(data: &[u8], offset: usize) -> bool {
    let mut buf = [0u8; 32];
    let start = offset.min(data.len());
    let end = (offset + 32).min(data.len());
    let n = end.saturating_sub(start);
    if n > 0 {
        buf[..n].copy_from_slice(&data[start..end]);
    }
    // A big-endian 256-bit value > 32 iff any of the high 31 bytes is non-zero,
    // or the lowest byte exceeds 32.
    buf[..31].iter().any(|&b| b != 0) || buf[31] > 32
}

/// Wraps Berlin modexp with go-ethereum's 32-byte input length limit.
///
/// go-ethereum enforces `base_len, exp_len, mod_len <= 32` when `eip2565=true`
/// and neither `eip7823` nor `eip7883` is active (Bernoulli through Viridian).
/// Without this limit, morph-reth would accept arbitrarily large modexp inputs
/// that go-ethereum rejects, causing a consensus split.
///
/// Ref: <https://github.com/morph-l2/go-ethereum/blob/main/core/vm/contracts.go#L643-L648>
fn modexp_with_32byte_limit(
    evm: &mut MorphEvm<'_>,
    message: &Message<MorphEvmTypes>,
    gas: &mut GasTracker,
) -> PrecompileResult {
    let input = evm.message_input(message);
    // The first 96 bytes of modexp input are three 32-byte big-endian length fields:
    // [0..32] = base_len, [32..64] = exp_len, [64..96] = mod_len
    if modexp_len_exceeds_32(input, 0)
        || modexp_len_exceeds_32(input, 32)
        || modexp_len_exceeds_32(input, 64)
    {
        return halt("modexp temporarily only accepts inputs of 32 bytes (256 bits) or less");
    }

    modexp::run_berlin(input, gas)
}

/// Wraps BN256 pairing with go-ethereum's 4-pair input length limit.
///
/// go-ethereum limits BN256 pairing to at most 4 pairs (768 bytes) from Morph203
/// onwards via `limitInputLength: true`; Monteverde lifts the limit again. Without
/// this limit, morph-reth would accept larger pairing inputs, which can cause a
/// consensus split if gas accounting differs (the underlying computation is the
/// same, but block gas limits and metering become inconsistent).
///
/// Ref: <https://github.com/morph-l2/go-ethereum/blob/main/core/vm/contracts.go#L860-L865>
fn bn256_pairing_with_4pair_limit(
    evm: &mut MorphEvm<'_>,
    message: &Message<MorphEvmTypes>,
    gas: &mut GasTracker,
) -> PrecompileResult {
    let input = evm.message_input(message);
    if input.len() > 4 * 192 {
        return halt("bad elliptic curve pairing size");
    }

    bn254::pair::run_istanbul(input, gas)
}

/// Returns precompiles for Bernoulli hardfork.
///
/// Based on Berlin with ripemd160 (0x03) and blake2f (0x09) replaced by disabled stubs.
/// All 9 Berlin addresses are present (so they get warmed via EIP-2929), but 0x03/0x09
/// consume all forwarded gas and return failure when called.
///
/// Matches: <https://github.com/morph-l2/go-ethereum/blob/main/core/vm/contracts.go#L124-L134>
pub fn bernoulli() -> &'static MorphPrecompileMap {
    static INSTANCE: OnceLock<MorphPrecompileMap> = OnceLock::new();
    INSTANCE.get_or_init(|| {
        // Start from Berlin (9 precompiles including 0x03 and 0x09).
        let mut precompiles = berlin().as_map().clone();

        // Replace ripemd160 (0x03) and blake2f (0x09) with disabled stubs.
        // This keeps them warmed by EIP-2929 (100 gas instead of 2600 cold),
        // matching go-ethereum's PrecompiledContractsBernoulli behavior.
        precompiles.extend([
            Precompile::new(
                addresses::RIPEMD160,
                PrecompileId::Ripemd160,
                ripemd160_disabled,
            ),
            Precompile::new(addresses::BLAKE2F, PrecompileId::Blake2F, blake2f_disabled),
        ]);

        // Replace modexp (0x05) with 32-byte input limit wrapper.
        // go-ethereum's Bernoulli modexp has eip2565=true but neither eip7823 nor eip7883,
        // which enforces base/exp/mod <= 32 bytes. Berlin modexp has no such limit.
        precompiles.extend([Precompile::new(
            addresses::MODEXP,
            PrecompileId::ModExp,
            modexp_with_32byte_limit,
        )]);

        precompiles
    })
}

/// Returns precompiles for Morph203 hardfork.
///
/// Based on Bernoulli with blake2f and ripemd160 re-enabled.
/// Enabled: ecrecover, sha256, ripemd160, identity, modexp, bn256 ops, blake2f
///
/// Matches: PrecompiledContractsMorph203 in Go
pub fn morph203() -> &'static MorphPrecompileMap {
    static INSTANCE: OnceLock<MorphPrecompileMap> = OnceLock::new();
    INSTANCE.get_or_init(|| {
        // Start from Bernoulli and re-enable blake2f + ripemd160
        let mut precompiles = bernoulli().clone();

        let berlin = berlin();
        // Re-enable blake2f (0x09) — was disabled stub in Bernoulli
        if let Some(blake2f) = berlin.as_map().get(&addresses::BLAKE2F) {
            precompiles.extend([blake2f]);
        }
        // Re-enable ripemd160 (0x03) — was disabled stub in Bernoulli
        if let Some(ripemd) = berlin.as_map().get(&addresses::RIPEMD160) {
            precompiles.extend([ripemd]);
        }

        // Replace BN256 pairing (0x08) with 4-pair limited version.
        // go-ethereum's Morph203 uses `limitInputLength: true` which caps
        // pairing input to 4 pairs (768 bytes).
        precompiles.extend([Precompile::new(
            addresses::BN256_PAIRING,
            PrecompileId::Bn254Pairing,
            bn256_pairing_with_4pair_limit,
        )]);

        precompiles
    })
}

/// Returns precompiles for Emerald hardfork.
///
/// Based on Morph203/Viridian with explicit additions matching go-ethereum's
/// `PrecompiledContractsEmerald`:
///
/// - Upgrades modexp (0x05) to EIP-7823 (1024-byte input cap) + EIP-7883 (new gas formula)
/// - Adds BLS12-381 precompiles (0x0b-0x11) from EIP-2537
/// - Adds P256verify (0x100) from RIP-7212
/// - Does **NOT** include KZG Point Evaluation (0x0a) — go-ethereum omits it
///
/// Ref: <https://github.com/morph-l2/go-ethereum/blob/main/core/vm/contracts.go#L152-L171>
pub fn emerald() -> &'static MorphPrecompileMap {
    static INSTANCE: OnceLock<MorphPrecompileMap> = OnceLock::new();
    INSTANCE.get_or_init(|| {
        let mut precompiles = morph203().clone();

        precompiles.extend([
            // Upgrade modexp (0x05) from the 32-byte-limited wrapper to the Osaka version.
            // Emerald uses eip7823=true (1024-byte input cap) + eip7883=true (new gas formula),
            // which replaces the Bernoulli~Viridian 32-byte restriction.
            MODEXP_OSAKA::<MorphEvmTypes>(),
            // Add BLS12-381 precompiles (EIP-2537): 0x0b through 0x11
            BLS12_381_G1_ADD::<MorphEvmTypes>(),
            BLS12_381_G1_MSM::<MorphEvmTypes>(),
            BLS12_381_G2_ADD::<MorphEvmTypes>(),
            BLS12_381_G2_MSM::<MorphEvmTypes>(),
            BLS12_381_PAIRING::<MorphEvmTypes>(),
            BLS12_381_MAP_FP_TO_G1::<MorphEvmTypes>(),
            BLS12_381_MAP_FP2_TO_G2::<MorphEvmTypes>(),
            // Add P256verify (RIP-7212) at 0x100
            P256VERIFY_OSAKA::<MorphEvmTypes>(),
        ]);

        // NOTE: KZG Point Evaluation (0x0a) is intentionally NOT included.
        // go-ethereum's PrecompiledContractsEmerald skips 0x0a entirely.

        precompiles
    })
}

/// Returns precompiles for Monteverde hardfork.
///
/// The precompiles of Ethereum's Amsterdam, except for KZG point evaluation, plus the two
/// post-quantum signature verifiers of [`crate::pq`]. Those are Morph's own; their addresses are in
/// the range EIP-7587 reserves for L2s.
pub fn monteverde() -> &'static MorphPrecompileMap {
    static INSTANCE: OnceLock<MorphPrecompileMap> = OnceLock::new();
    INSTANCE.get_or_init(|| {
        let mut precompiles = emerald().clone();

        // The standard pairing. The limit of 4 pairs is no Ethereum rule: it came from Scroll,
        // which has lifted it as well (Feynman).
        precompiles.extend([BN254_PAIR_ISTANBUL::<MorphEvmTypes>()]);

        // `eth_config` reports these names, so they follow the EIP-8355 and EIP-8538 drafts.
        precompiles.extend([
            Precompile::new(
                addresses::ML_DSA_65_VERIFY,
                PrecompileId::custom("VERIFY_MLDSA65"),
                pq::ml_dsa_65_verify,
            ),
            Precompile::new(
                addresses::SLH_DSA_SHA2_128S_VERIFY,
                PrecompileId::custom("VERIFY_SLHDSA_SHA2_128S"),
                pq::slh_dsa_sha2_128s_verify,
            ),
        ]);

        precompiles
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MorphBlockEnv, evm::morph_evm_env};
    use alloy_primitives::Bytes;
    use evm2::evm::InMemoryDB;

    /// Runs `precompile` on `input` with `gas_limit` gas.
    fn execute(
        precompile: &Precompile<MorphEvmTypes>,
        input: &[u8],
        gas_limit: u64,
    ) -> PrecompileResult {
        let env = morph_evm_env(
            MorphHardfork::Celadon,
            1,
            u64::MAX,
            MorphBlockEnv::default(),
        );
        let mut evm = crate::evm::morph_evm(InMemoryDB::default(), env);
        let message = Message::<MorphEvmTypes> {
            input: Bytes::copy_from_slice(input).into(),
            gas_limit,
            ..Default::default()
        };
        precompile.run()(&mut evm, &message, &mut GasTracker::new(gas_limit))
    }

    /// Returns true if the precompile execution result should be considered a failed CALL.
    fn is_call_failure(result: &PrecompileResult) -> bool {
        result.is_err()
    }

    /// Extracts the halt reason from a result that is expected to be a halt.
    fn halt_reason(result: PrecompileResult) -> PrecompileHalt {
        match result {
            Err(PrecompileError::Halt(reason)) => reason,
            other => panic!("expected a halt, got: {other:?}"),
        }
    }

    #[test]
    fn test_bernoulli_precompiles() {
        let precompiles = bernoulli();

        // Should have all 9 Berlin addresses (ecrecover, sha256, ripemd160, identity,
        // modexp, bn256 add/mul/pairing, blake2f)
        assert!(precompiles.contains(&addresses::ECRECOVER));
        assert!(precompiles.contains(&addresses::SHA256));
        assert!(precompiles.contains(&addresses::IDENTITY));
        assert!(precompiles.contains(&addresses::MODEXP));
        assert!(precompiles.contains(&addresses::BN256_ADD));
        assert!(precompiles.contains(&addresses::BN256_MUL));
        assert!(precompiles.contains(&addresses::BN256_PAIRING));

        // ripemd160 (0x03) and blake2f (0x09) ARE present as disabled stubs.
        assert!(precompiles.contains(&addresses::RIPEMD160));
        assert!(precompiles.contains(&addresses::BLAKE2F));

        // Exact count: 9 precompiles (matching go-eth PrecompiledContractsBernoulli)
        assert_eq!(precompiles.len(), 9);
    }

    #[test]
    fn test_bernoulli_modexp_rejects_large_input() {
        let precompiles = bernoulli();
        let modexp = precompiles.get(&addresses::MODEXP).unwrap();

        // base_len=33 (exceeds 32-byte limit) — should be rejected
        let mut input = vec![0u8; 96];
        input[31] = 33; // base_len = 33
        input[63] = 32; // exp_len = 32
        input[95] = 32; // mod_len = 32
        let result = execute(&modexp, &input, 100_000);
        assert!(
            is_call_failure(&result),
            "modexp with base_len=33 should be rejected"
        );

        // base_len=32, exp_len=32, mod_len=32 — should succeed
        input[31] = 32;
        let result = execute(&modexp, &input, 100_000);
        assert!(
            !is_call_failure(&result),
            "modexp with all lens=32 should succeed"
        );
    }

    #[test]
    fn test_curie_uses_bernoulli_precompiles() {
        let bernoulli_p = precompiles_for(MorphHardfork::Bernoulli);
        let curie_p = precompiles_for(MorphHardfork::Curie);

        assert_eq!(bernoulli_p.len(), curie_p.len());
        assert!(curie_p.contains(&addresses::SHA256));
        assert!(curie_p.contains(&addresses::RIPEMD160));
        assert!(curie_p.contains(&addresses::BLAKE2F));
    }

    #[test]
    fn test_morph203_precompiles() {
        let precompiles = morph203();

        // blake2f and ripemd160 re-enabled (working, not disabled stubs)
        assert!(precompiles.contains(&addresses::BLAKE2F));
        assert!(precompiles.contains(&addresses::RIPEMD160));
        assert!(precompiles.contains(&addresses::ECRECOVER));
        assert!(precompiles.contains(&addresses::SHA256));

        // No Osaka-era precompiles yet
        assert!(!precompiles.contains(&addresses::P256_VERIFY));
        assert!(!precompiles.contains(&addresses::POINT_EVALUATION));

        // Same count as Bernoulli (9 addresses, different implementations)
        assert_eq!(precompiles.len(), 9);
    }

    #[test]
    fn test_morph203_pairing_rejects_large_input() {
        let precompiles = morph203();
        let pairing = precompiles.get(&addresses::BN256_PAIRING).unwrap();

        // 5 pairs (960 bytes) — exceeds 4-pair limit, should be rejected
        let input = vec![0u8; 5 * 192];
        let result = execute(&pairing, &input, 1_000_000);
        assert!(
            is_call_failure(&result),
            "pairing with 5 pairs should be rejected"
        );

        // 4 pairs (768 bytes) — within limit, should not be rejected for size
        // (may still fail due to invalid curve points, but not for size)
        let input = vec![0u8; 4 * 192];
        let result = execute(&pairing, &input, 1_000_000);
        // Zero-input pairing is valid and returns true
        assert!(
            !is_call_failure(&result),
            "pairing with 4 pairs should not be rejected for size"
        );
    }

    #[test]
    fn test_emerald_precompiles() {
        let precompiles = emerald();

        // All standard precompiles (0x01-0x09)
        assert!(precompiles.contains(&addresses::ECRECOVER));
        assert!(precompiles.contains(&addresses::SHA256));
        assert!(precompiles.contains(&addresses::RIPEMD160));
        assert!(precompiles.contains(&addresses::IDENTITY));
        assert!(precompiles.contains(&addresses::MODEXP));
        assert!(precompiles.contains(&addresses::BN256_ADD));
        assert!(precompiles.contains(&addresses::BN256_MUL));
        assert!(precompiles.contains(&addresses::BN256_PAIRING));
        assert!(precompiles.contains(&addresses::BLAKE2F));

        // BLS12-381 precompiles (0x0b-0x11)
        assert!(precompiles.contains(&addresses::BLS12_G1ADD));
        assert!(precompiles.contains(&addresses::BLS12_G1MULTIEXP));
        assert!(precompiles.contains(&addresses::BLS12_G2ADD));
        assert!(precompiles.contains(&addresses::BLS12_G2MULTIEXP));
        assert!(precompiles.contains(&addresses::BLS12_PAIRING));
        assert!(precompiles.contains(&addresses::BLS12_MAP_FP_TO_G1));
        assert!(precompiles.contains(&addresses::BLS12_MAP_FP2_TO_G2));

        // P256verify (0x100)
        assert!(precompiles.contains(&addresses::P256_VERIFY));

        // KZG Point Evaluation (0x0a) must NOT be included
        assert!(
            !precompiles.contains(&addresses::POINT_EVALUATION),
            "Emerald must NOT include KZG Point Evaluation (0x0a)"
        );

        // Exact count: 9 (standard) + 7 (BLS12-381) + 1 (P256verify) = 17
        // Matching go-eth PrecompiledContractsEmerald which has 17 entries
        assert_eq!(precompiles.len(), 17);
    }

    #[test]
    fn test_emerald_modexp_accepts_large_input() {
        let precompiles = emerald();
        let modexp = precompiles.get(&addresses::MODEXP).unwrap();

        // base_len=64 — should succeed in Emerald (32-byte limit lifted)
        let mut input = vec![0u8; 96 + 64 + 32 + 64]; // base_len + exp_len + mod_len + data
        input[31] = 64; // base_len = 64
        input[63] = 32; // exp_len = 32
        input[95] = 64; // mod_len = 64
        let result = execute(&modexp, &input, 1_000_000);
        assert!(
            !is_call_failure(&result),
            "Emerald modexp should accept base_len=64"
        );
    }

    #[test]
    fn test_precompile_counts() {
        assert_eq!(bernoulli().len(), 9);
        assert_eq!(morph203().len(), 9);
        assert_eq!(emerald().len(), 17);
    }

    #[test]
    fn test_hardfork_specific_precompiles() {
        let bernoulli_p = precompiles_for(MorphHardfork::Bernoulli);
        let curie_p = precompiles_for(MorphHardfork::Curie);
        let morph203_p = precompiles_for(MorphHardfork::Morph203);
        let viridian_p = precompiles_for(MorphHardfork::Viridian);
        let emerald_p = precompiles_for(MorphHardfork::Emerald);

        // Bernoulli/Curie: disabled stubs present, same set
        assert!(bernoulli_p.contains(&addresses::RIPEMD160));
        assert!(bernoulli_p.contains(&addresses::BLAKE2F));
        assert_eq!(bernoulli_p.len(), curie_p.len());

        // Morph203/Viridian: re-enabled, no P256verify, same set
        assert!(morph203_p.contains(&addresses::RIPEMD160));
        assert!(morph203_p.contains(&addresses::BLAKE2F));
        assert!(!morph203_p.contains(&addresses::P256_VERIFY));
        assert_eq!(morph203_p.len(), viridian_p.len());

        // Emerald: full set with BLS12-381 + P256verify, no KZG
        assert!(emerald_p.contains(&addresses::P256_VERIFY));
        assert!(emerald_p.contains(&addresses::BLS12_G1ADD));
        assert!(!emerald_p.contains(&addresses::POINT_EVALUATION));
    }

    #[test]
    fn test_bernoulli_disabled_ripemd160_returns_error() {
        let precompiles = bernoulli();
        let ripemd = precompiles.get(&addresses::RIPEMD160).unwrap();

        // Calling the disabled stub should halt (consuming all forwarded gas at the
        // caller, since the CALL frame treats `Halt` as failure).
        let result = execute(&ripemd, b"hello", 100_000);
        assert!(
            is_call_failure(&result),
            "disabled ripemd160 should halt the call"
        );
        match halt_reason(result) {
            PrecompileHalt::Other(msg) => {
                assert!(
                    msg.contains("ripemd160"),
                    "error message should mention ripemd160"
                );
            }
            other => panic!("expected PrecompileHalt::Other, got: {other:?}"),
        }
    }

    #[test]
    fn test_bernoulli_disabled_blake2f_returns_error() {
        let precompiles = bernoulli();
        let blake2f = precompiles.get(&addresses::BLAKE2F).unwrap();

        // Calling the disabled stub should halt (consuming all forwarded gas at the
        // caller, since the CALL frame treats `Halt` as failure).
        let result = execute(&blake2f, b"hello", 100_000);
        assert!(
            is_call_failure(&result),
            "disabled blake2f should halt the call"
        );
        match halt_reason(result) {
            PrecompileHalt::Other(msg) => {
                assert!(
                    msg.contains("blake2f"),
                    "error message should mention blake2f"
                );
            }
            other => panic!("expected PrecompileHalt::Other, got: {other:?}"),
        }
    }

    #[test]
    fn test_morph203_ripemd160_works() {
        let precompiles = morph203();
        let ripemd = precompiles.get(&addresses::RIPEMD160).unwrap();

        // In Morph203, ripemd160 is re-enabled and should work (not return disabled halt)
        let result = execute(&ripemd, b"hello", 100_000);
        assert!(
            !is_call_failure(&result),
            "morph203 ripemd160 should be functional: {result:?}"
        );
    }

    #[test]
    fn test_morph203_blake2f_works() {
        let precompiles = morph203();
        let blake2f = precompiles.get(&addresses::BLAKE2F).unwrap();

        // blake2f requires specific input format (213 bytes), but the point is it should
        // NOT return the "disabled" halt. An invalid-input halt is acceptable.
        let result = execute(&blake2f, b"hello", 100_000);
        if let Err(PrecompileError::Halt(PrecompileHalt::Other(msg))) = &result {
            assert!(
                !msg.contains("disabled"),
                "morph203 blake2f should NOT be disabled: {msg}"
            );
        }
    }

    #[test]
    fn test_bernoulli_pairing_has_no_pair_limit() {
        let precompiles = bernoulli();
        let pairing = precompiles.get(&addresses::BN256_PAIRING).unwrap();

        // 5 pairs (960 bytes) — Bernoulli uses Berlin pairing with no 4-pair limit
        let input = vec![0u8; 5 * 192];
        let result = execute(&pairing, &input, 1_000_000);
        // Should succeed (zero-padded valid points), NOT rejected for size
        assert!(
            !is_call_failure(&result),
            "Bernoulli pairing should accept 5 pairs (no limit)"
        );
    }

    #[test]
    fn test_morph203_pairing_exact_boundary() {
        let precompiles = morph203();
        let pairing = precompiles.get(&addresses::BN256_PAIRING).unwrap();

        // Exactly 4 pairs (768 bytes) — should succeed
        let input = vec![0u8; 4 * 192];
        let result = execute(&pairing, &input, 1_000_000);
        assert!(
            !is_call_failure(&result),
            "pairing with exactly 4 pairs should succeed"
        );

        // 4 pairs + 1 byte (769 bytes) — should be rejected
        let input = vec![0u8; 4 * 192 + 1];
        let result = execute(&pairing, &input, 1_000_000);
        assert!(
            is_call_failure(&result),
            "pairing with 769 bytes should be rejected"
        );
    }

    #[test]
    fn test_jade_uses_emerald_precompiles() {
        let emerald_p = precompiles_for(MorphHardfork::Emerald);
        let jade_p = precompiles_for(MorphHardfork::Jade);

        assert_eq!(
            emerald_p.len(),
            jade_p.len(),
            "Jade should use same precompile set as Emerald"
        );
        assert!(jade_p.contains(&addresses::P256_VERIFY));
        assert!(jade_p.contains(&addresses::BLS12_G1ADD));
        assert!(!jade_p.contains(&addresses::POINT_EVALUATION));
    }

    #[test]
    fn test_default_precompiles_use_jade() {
        let default_p = precompiles_for(MorphHardfork::default());
        let jade_p = precompiles_for(MorphHardfork::Jade);

        assert_eq!(
            default_p.len(),
            jade_p.len(),
            "Default precompiles should match Jade"
        );
    }

    /// ECRECOVER (0x01) recovers the correct signer address from a known valid signature.
    ///
    /// Test vector from go-ethereum ecrecover tests (ethereum/tests suite).
    /// Input: hash || v || r || s (128 bytes total)
    /// Expected output: zero-padded 32-byte address
    #[test]
    fn test_ecrecover_valid_signature() {
        let precompiles = bernoulli();
        let ecrecover = precompiles.get(&addresses::ECRECOVER).unwrap();

        // Known valid ECDSA signature over secp256k1 (from ethereum/tests ecRecover suite)
        // hash: 0x18c547e4...3d1c
        // v=28, r=0x73b16938...75f, s=0xeeb940b1...4549
        // recovered: 0xa94f5374...bf0b
        let mut input = [0u8; 128];
        input[..32].copy_from_slice(&[
            0x18, 0xc5, 0x47, 0xe4, 0xf7, 0xb0, 0xf3, 0x25, 0xad, 0x1e, 0x56, 0xf5, 0x7e, 0x26,
            0xc7, 0x45, 0xb0, 0x9a, 0x3e, 0x50, 0x3d, 0x86, 0xe0, 0x0e, 0x52, 0x55, 0xff, 0x7f,
            0x71, 0x5d, 0x3d, 0x1c,
        ]);
        input[63] = 0x1c; // v = 28
        input[64..96].copy_from_slice(&[
            0x73, 0xb1, 0x69, 0x38, 0x92, 0x21, 0x9d, 0x73, 0x6c, 0xab, 0xa5, 0x5b, 0xdb, 0x67,
            0x21, 0x6e, 0x48, 0x55, 0x57, 0xea, 0x6b, 0x6a, 0xf7, 0x5f, 0x37, 0x09, 0x6c, 0x9a,
            0xa6, 0xa5, 0xa7, 0x5f,
        ]);
        input[96..].copy_from_slice(&[
            0xee, 0xb9, 0x40, 0xb1, 0xd0, 0x3b, 0x21, 0xe3, 0x6b, 0x0e, 0x47, 0xe7, 0x97, 0x69,
            0xf0, 0x95, 0xfe, 0x2a, 0xb8, 0x55, 0xbd, 0x91, 0xe3, 0xa3, 0x87, 0x56, 0xb7, 0xd7,
            0x5a, 0x9c, 0x45, 0x49,
        ]);

        let result = execute(&ecrecover, &input, 10_000);
        assert!(
            !is_call_failure(&result),
            "valid ecrecover should succeed: {result:?}"
        );

        let output = result.unwrap().into_bytes();
        assert_eq!(output.len(), 32, "ecrecover output must be 32 bytes");

        // First 12 bytes must be zero (address is right-aligned in 32 bytes)
        assert_eq!(&output[..12], &[0u8; 12], "first 12 bytes must be zero");

        // Recovered address: 0xa94f5374fce5edbc8e2a8697c15331677e6ebf0b
        let expected_addr: [u8; 20] = [
            0xa9, 0x4f, 0x53, 0x74, 0xfc, 0xe5, 0xed, 0xbc, 0x8e, 0x2a, 0x86, 0x97, 0xc1, 0x53,
            0x31, 0x67, 0x7e, 0x6e, 0xbf, 0x0b,
        ];
        assert_eq!(&output[12..], &expected_addr, "recovered address mismatch");
    }

    /// SHA256 (0x02) produces the correct digest for empty input.
    ///
    /// SHA256("") = e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
    #[test]
    fn test_sha256_known_output() {
        let precompiles = bernoulli();
        let sha256 = precompiles.get(&addresses::SHA256).unwrap();

        let result = execute(&sha256, &[], 100_000);
        assert!(
            !is_call_failure(&result),
            "sha256 of empty input should succeed"
        );

        // SHA256("") = e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
        let expected: [u8; 32] = [
            0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f,
            0xb9, 0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b,
            0x78, 0x52, 0xb8, 0x55,
        ];
        assert_eq!(result.unwrap().bytes(), &expected, "sha256(\"\") mismatch");
    }

    /// Identity (0x04) passes through its input unchanged.
    #[test]
    fn test_identity_passthrough() {
        let precompiles = bernoulli();
        let identity = precompiles.get(&addresses::IDENTITY).unwrap();

        let input: &[u8] = &[0x12, 0x34, 0xab, 0xcd];
        let result = execute(&identity, input, 100_000);
        assert!(!is_call_failure(&result), "identity should succeed");
        assert_eq!(
            result.unwrap().bytes(),
            input,
            "identity must return input unchanged"
        );
    }

    /// KZG Point Evaluation (0x0a) must be absent from all Morph precompile sets.
    ///
    /// go-ethereum's Morph never includes KZG in any hardfork precompile set.
    #[test]
    fn test_kzg_0x0a_absent_all_profiles() {
        assert!(
            !bernoulli().contains(&addresses::POINT_EVALUATION),
            "bernoulli must not include KZG (0x0a)"
        );
        assert!(
            !morph203().contains(&addresses::POINT_EVALUATION),
            "morph203 must not include KZG (0x0a)"
        );
        assert!(
            !emerald().contains(&addresses::POINT_EVALUATION),
            "emerald must not include KZG (0x0a)"
        );
        assert!(
            !monteverde().contains(&addresses::POINT_EVALUATION),
            "monteverde must not include KZG (0x0a)"
        );
    }

    #[test]
    fn test_monteverde_adds_only_the_signature_verifiers() {
        let monteverde = precompiles_for(MorphHardfork::Monteverde);
        let celadon = precompiles_for(MorphHardfork::Celadon);

        for (address, name) in [
            (addresses::ML_DSA_65_VERIFY, "VERIFY_MLDSA65"),
            (
                addresses::SLH_DSA_SHA2_128S_VERIFY,
                "VERIFY_SLHDSA_SHA2_128S",
            ),
        ] {
            assert_eq!(monteverde.get(&address).unwrap().id().name(), name);
            assert!(!celadon.contains(&address), "{name} before Monteverde");
        }
        assert_eq!(monteverde.len(), celadon.len() + 2);
        assert!(
            celadon
                .addresses()
                .all(|address| monteverde.contains(&address))
        );
    }

    #[test]
    fn test_monteverde_lifts_the_pairing_limit() {
        // The largest input that the execution gas cap of a transaction pays for.
        const PAIRS: usize = (16_777_216 - 45_000) / 34_000;
        for (pairs, before) in [(4, true), (5, false), (PAIRS, false)] {
            let gas = 45_000 + 34_000 * pairs as u64;
            for (precompiles, succeeds) in [(emerald(), before), (monteverde(), true)] {
                let pairing = precompiles.get(&addresses::BN256_PAIRING).unwrap();
                let result = execute(&pairing, &vec![0; pairs * 192], gas);
                assert_eq!(!is_call_failure(&result), succeeds, "{pairs} pairs");
                let result = execute(&pairing, &vec![0; pairs * 192], gas - 1);
                assert!(is_call_failure(&result), "{pairs} pairs");
            }
        }
    }

    /// Apart from KZG point evaluation, which needs blobs, every precompile of Amsterdam is there
    /// and answers alike.
    #[test]
    fn test_monteverde_has_the_precompiles_of_amsterdam() {
        let amsterdam = Precompiles::<MorphEvmTypes>::base(SpecId::AMSTERDAM);
        let amsterdam = amsterdam.as_map();
        assert_eq!(amsterdam.len() + 1, monteverde().len());

        let inputs = [
            0, 1, 32, 64, 96, 128, 160, 192, 213, 256, 288, 384, 960, 1_152,
        ]
        .map(|len| (0..len).map(|i| (i * 37 % 251) as u8).collect::<Vec<_>>());
        for address in amsterdam.addresses() {
            if address == addresses::POINT_EVALUATION {
                continue;
            }
            let ethereum = amsterdam.get(&address).unwrap();
            let morph = monteverde().get(&address).unwrap();
            assert_eq!(morph.id(), ethereum.id());
            for zeros in [false, true] {
                for input in &inputs {
                    let input = if zeros { &vec![0; input.len()] } else { input };
                    let run = |precompile| format!("{:?}", execute(precompile, input, 1_000_000));
                    assert_eq!(run(&morph), run(&ethereum), "{address}, {}", input.len());
                }
            }
        }
    }

    #[test]
    fn test_modexp_len_check() {
        // Value = 0 (all zeros) — should NOT exceed 32
        assert!(!modexp_len_exceeds_32(&[0u8; 32], 0));

        // Value = 32 — should NOT exceed 32
        let mut data = [0u8; 32];
        data[31] = 32;
        assert!(!modexp_len_exceeds_32(&data, 0));

        // Value = 33 — should exceed 32
        data[31] = 33;
        assert!(modexp_len_exceeds_32(&data, 0));

        // Value has non-zero high byte — definitely exceeds 32
        data[0] = 1;
        data[31] = 0;
        assert!(modexp_len_exceeds_32(&data, 0));

        // Empty input (right-padded to all zeros) — value = 0, should NOT exceed
        assert!(!modexp_len_exceeds_32(&[], 0));
    }
}
