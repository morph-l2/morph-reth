//! Post-quantum signature verification precompiles, active from Monteverde.
//!
//! | Address  | Scheme                       | Base gas |
//! |----------|------------------------------|----------|
//! | `0x0113` | ML-DSA-65 (FIPS 204)         | 17,000   |
//! | `0x0115` | SLH-DSA-SHA2-128s (FIPS 205) | 230,000  |
//!
//! The input is `public_key || signature || message`, the layout of the EIP-8355 and EIP-8538
//! drafts. The message has any length and costs 6 gas per 32-byte word: passkeys sign at least 69
//! bytes with ML-DSA, so a 32-byte digest would not be enough.
//!
//! Both verify the pure variant of the scheme with an empty context. The output is always one
//! 32-byte word, `1` for a valid signature and `0` for anything else, including an input too short
//! to hold the key and the signature. Running out of gas is the only failure.
//!
//! The result is consensus relevant, so the versions of `ml-dsa` and `slh-dsa` are pinned:
//! upgrading either is a consensus change. The prover must run the same versions.

use crate::evm::{MorphEvm, MorphEvmTypes};
use evm2::{
    evm::precompile::PrecompileOutput,
    interpreter::{GasTracker, Message},
    precompiles::PrecompileResult,
    utils::bool_to_bytes32,
};

/// Gas per 32-byte word of the signed message.
const GAS_PER_MESSAGE_WORD: u64 = 6;

/// ML-DSA-65.
///
/// A verification takes as long as about 8,500 gas of `ecrecover`; the price doubles that.
const ML_DSA_65: SignatureScheme = SignatureScheme {
    base_gas: 17_000,
    public_key_len: 1952,
    signature_len: 3309,
    verify: verify_ml_dsa_65,
};

/// SLH-DSA-SHA2-128s.
///
/// Priced for the most hash calls a crafted signature can force, on a CPU without SHA
/// instructions. Such a verification takes almost four times as long as that of an honest
/// signature on a CPU that has them.
const SLH_DSA_SHA2_128S: SignatureScheme = SignatureScheme {
    base_gas: 230_000,
    public_key_len: 32,
    signature_len: 7856,
    verify: verify_slh_dsa_sha2_128s,
};

/// Runs the ML-DSA-65 precompile.
pub(crate) fn ml_dsa_65_verify(
    evm: &mut MorphEvm<'_>,
    message: &Message<MorphEvmTypes>,
    gas: &mut GasTracker,
) -> PrecompileResult {
    ML_DSA_65.run(evm.message_input(message), gas)
}

/// Runs the SLH-DSA-SHA2-128s precompile.
pub(crate) fn slh_dsa_sha2_128s_verify(
    evm: &mut MorphEvm<'_>,
    message: &Message<MorphEvmTypes>,
    gas: &mut GasTracker,
) -> PrecompileResult {
    SLH_DSA_SHA2_128S.run(evm.message_input(message), gas)
}

/// Returns whether a signature is valid.
type Verify = fn(public_key: &[u8], signature: &[u8], message: &[u8], context: &[u8]) -> bool;

/// Price, input layout and verification function of one signature scheme.
struct SignatureScheme {
    /// Gas of one verification, without the message.
    base_gas: u64,
    public_key_len: usize,
    signature_len: usize,
    verify: Verify,
}

impl SignatureScheme {
    /// Charges gas from the input length alone, then verifies.
    fn run(&self, input: &[u8], gas: &mut GasTracker) -> PrecompileResult {
        let message_offset = self.public_key_len + self.signature_len;
        let message_words = input.len().saturating_sub(message_offset).div_ceil(32) as u64;
        let cost = self
            .base_gas
            .saturating_add(GAS_PER_MESSAGE_WORD.saturating_mul(message_words));
        gas.spend(cost)?;

        let valid = input
            .split_at_checked(message_offset)
            .is_some_and(|(fixed, message)| {
                let (public_key, signature) = fixed.split_at(self.public_key_len);
                (self.verify)(public_key, signature, message, &[])
            });
        Ok(PrecompileOutput::new(bool_to_bytes32(valid)))
    }
}

/// `ML-DSA.Verify` (FIPS 204, algorithm 3).
fn verify_ml_dsa_65(public_key: &[u8], signature: &[u8], message: &[u8], context: &[u8]) -> bool {
    use ml_dsa::{EncodedVerifyingKey, MlDsa65, Signature, VerifyingKey};

    let (Ok(public_key), Ok(signature)) = (
        EncodedVerifyingKey::<MlDsa65>::try_from(public_key),
        Signature::<MlDsa65>::try_from(signature),
    ) else {
        return false;
    };
    VerifyingKey::<MlDsa65>::decode(&public_key).verify_with_context(message, context, &signature)
}

/// `slh_verify` (FIPS 205, algorithm 24).
fn verify_slh_dsa_sha2_128s(
    public_key: &[u8],
    signature: &[u8],
    message: &[u8],
    context: &[u8],
) -> bool {
    use slh_dsa::{Sha2_128s, Signature, VerifyingKey};

    let (Ok(public_key), Ok(signature)) = (
        VerifyingKey::<Sha2_128s>::try_from(public_key),
        Signature::<Sha2_128s>::try_from(signature),
    ) else {
        return false;
    };
    public_key
        .try_verify_with_context(message, context, &signature)
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MorphBlockEnv, evm::morph_evm_env, precompiles};
    use alloy_primitives::{Address, Bytes, hex, keccak256};
    use aws_lc_rs::signature::{
        KeyPair, ML_DSA_65 as AWS_ML_DSA_65, ML_DSA_65_SIGNING, PqdsaKeyPair, UnparsedPublicKey,
    };
    use evm2::{
        evm::InMemoryDB,
        precompiles::{PrecompileError, PrecompileHalt},
    };
    use morph_chainspec::hardfork::MorphHardfork;
    use precompiles::addresses::{ML_DSA_65_VERIFY, SLH_DSA_SHA2_128S_VERIFY};

    /// Published test vectors of one parameter set.
    #[derive(serde::Deserialize)]
    struct Suite {
        groups: Vec<Group>,
    }

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Group {
        #[serde(with = "hex::serde")]
        public_key: Vec<u8>,
        tests: Vec<Vector>,
    }

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Vector {
        id: u64,
        comment: String,
        /// Whether the signature is of the pre-hash variant, which signs a digest of the message.
        pre_hash: bool,
        #[serde(with = "hex::serde")]
        context: Vec<u8>,
        #[serde(with = "hex::serde")]
        message: Vec<u8>,
        #[serde(with = "hex::serde")]
        signature: Vec<u8>,
        /// The verdict of the suite, given the vector's variant and context.
        valid: bool,
    }

    /// Outcome of a suite. Compared in full, so that a fixture cannot shrink unnoticed.
    #[derive(Debug, Default, PartialEq, Eq)]
    struct Tally {
        /// Valid signatures without a context, which the precompile accepts.
        accepted: usize,
        /// Valid signatures with a context, which the scheme accepts and the precompile rejects.
        with_context: usize,
        /// Valid signatures of the pre-hash variant, which the precompile rejects.
        pre_hash: usize,
        /// Signatures that are invalid by themselves.
        invalid: usize,
    }

    fn scheme(address: Address) -> SignatureScheme {
        if address == ML_DSA_65_VERIFY {
            ML_DSA_65
        } else {
            SLH_DSA_SHA2_128S
        }
    }

    /// Calls a Monteverde precompile with `gas_limit` gas. Returns its output and the gas it used.
    fn call(
        address: Address,
        input: &[u8],
        gas_limit: u64,
    ) -> Result<(Vec<u8>, u64), PrecompileError> {
        let env = morph_evm_env(
            MorphHardfork::Monteverde,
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
        let mut gas = GasTracker::new(gas_limit);
        let precompile = precompiles::monteverde().get(&address).unwrap();
        let output = precompile.run()(&mut evm, &message, &mut gas)?;
        Ok((output.bytes().to_vec(), gas_limit - gas.remaining()))
    }

    /// Returns whether the precompile accepts `input`, checking the format of its output.
    fn accepts(address: Address, input: &[u8]) -> bool {
        let (output, _) = call(address, input, 1_000_000).unwrap();
        assert_eq!(output.len(), 32);
        assert_eq!(output[..31], [0; 31]);
        assert!(output[31] <= 1);
        output[31] == 1
    }

    fn run_suite(address: Address, json: &str) -> Tally {
        let suite: Suite = serde_json::from_str(json).unwrap();
        let mut tally = Tally::default();
        for group in &suite.groups {
            for vector in &group.tests {
                let name = format!("vector {}: {}", vector.id, vector.comment);
                if !vector.pre_hash {
                    let verdict = (scheme(address).verify)(
                        &group.public_key,
                        &vector.signature,
                        &vector.message,
                        &vector.context,
                    );
                    assert_eq!(verdict, vector.valid, "{name}");
                }

                let accepted = vector.valid && !vector.pre_hash && vector.context.is_empty();
                let input = [&*group.public_key, &*vector.signature, &*vector.message].concat();
                assert_eq!(accepts(address, &input), accepted, "{name}");

                *match vector {
                    Vector { valid: false, .. } => &mut tally.invalid,
                    Vector { pre_hash: true, .. } => &mut tally.pre_hash,
                    _ if accepted => &mut tally.accepted,
                    _ => &mut tally.with_context,
                } += 1;
            }
        }
        tally
    }

    /// Reproducible pseudo-random bytes, a different sequence for every `seed`.
    fn random_bytes(seed: &str, len: usize) -> Vec<u8> {
        (0u64..)
            .flat_map(|block| keccak256(format!("{seed}/{block}")).0)
            .take(len)
            .collect()
    }

    #[test]
    fn ml_dsa_65_agrees_with_nist_acvp() {
        assert_eq!(
            run_suite(
                ML_DSA_65_VERIFY,
                include_str!("../testdata/pq/acvp_ml_dsa_65.json")
            ),
            Tally {
                with_context: 3,
                pre_hash: 3,
                invalid: 24,
                ..Default::default()
            }
        );
    }

    #[test]
    fn ml_dsa_65_agrees_with_wycheproof() {
        assert_eq!(
            run_suite(
                ML_DSA_65_VERIFY,
                include_str!("../testdata/pq/wycheproof_ml_dsa_65.json")
            ),
            Tally {
                accepted: 77,
                with_context: 2,
                invalid: 131,
                ..Default::default()
            }
        );
    }

    #[test]
    fn slh_dsa_sha2_128s_agrees_with_nist_acvp() {
        assert_eq!(
            run_suite(
                SLH_DSA_SHA2_128S_VERIFY,
                include_str!("../testdata/pq/acvp_slh_dsa_sha2_128s.json")
            ),
            Tally {
                with_context: 2,
                pre_hash: 2,
                invalid: 24,
                ..Default::default()
            }
        );
    }

    #[test]
    fn slh_dsa_sha2_128s_agrees_with_eip8538() {
        assert_eq!(
            run_suite(
                SLH_DSA_SHA2_128S_VERIFY,
                include_str!("../testdata/pq/eip8538_slh_dsa_sha2_128s.json")
            ),
            Tally {
                accepted: 1,
                invalid: 1,
                ..Default::default()
            }
        );
    }

    #[test]
    fn slh_dsa_sha2_128s_accepts_any_message_length() {
        assert_eq!(
            run_suite(
                SLH_DSA_SHA2_128S_VERIFY,
                include_str!("../testdata/pq/message_lengths_slh_dsa_sha2_128s.json")
            ),
            Tally {
                accepted: 2,
                ..Default::default()
            }
        );
    }

    /// AWS-LC is an independent implementation, so an error both share is unlikely.
    #[test]
    fn ml_dsa_65_agrees_with_aws_lc() {
        let mut rejected = 0;
        for case in 0..40 {
            let seed = random_bytes(&format!("key {case}"), 32);
            let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &seed).unwrap();
            let public_key = key.public_key().as_ref();
            // Covers the empty message and lengths on both sides of a word boundary.
            let message = random_bytes(&format!("message {case}"), case);
            let mut signature = vec![0; ML_DSA_65.signature_len];
            key.sign(&message, &mut signature).unwrap();

            let input = [public_key, &signature, &message].concat();
            assert!(accepts(ML_DSA_65_VERIFY, &input), "case {case}");

            // One flipped bit, at a different place of the key, signature or message every time.
            for flip in 0..8 {
                let random = random_bytes(&format!("flip {case}/{flip}"), 8);
                let bit = u64::from_be_bytes(random.try_into().unwrap()) as usize;
                let mut input = input.clone();
                let bit = bit % (input.len() * 8);
                input[bit / 8] ^= 1 << (bit % 8);

                let (public_key, rest) = input.split_at(ML_DSA_65.public_key_len);
                let (signature, message) = rest.split_at(ML_DSA_65.signature_len);
                let expected = UnparsedPublicKey::new(&AWS_ML_DSA_65, public_key)
                    .verify(message, signature)
                    .is_ok();
                assert_eq!(
                    accepts(ML_DSA_65_VERIFY, &input),
                    expected,
                    "case {case}, bit {bit}"
                );
                rejected += usize::from(!expected);
            }
        }
        assert_eq!(rejected, 40 * 8);
    }

    #[test]
    fn slh_dsa_sha2_128s_rejects_any_flipped_bit() {
        let suite: Suite = serde_json::from_str(include_str!(
            "../testdata/pq/eip8538_slh_dsa_sha2_128s.json"
        ))
        .unwrap();
        let group = &suite.groups[0];
        let vector = &group.tests[0];
        let input = [&*group.public_key, &*vector.signature, &*vector.message].concat();
        assert!(accepts(SLH_DSA_SHA2_128S_VERIFY, &input));

        for flip in 0..40 {
            let random = random_bytes(&format!("flip {flip}"), 8);
            let bit = u64::from_be_bytes(random.try_into().unwrap()) as usize % (input.len() * 8);
            let mut input = input.clone();
            input[bit / 8] ^= 1 << (bit % 8);
            assert!(!accepts(SLH_DSA_SHA2_128S_VERIFY, &input), "bit {bit}");
        }
    }

    /// The layout has no length fields, so a missing or an extra byte changes the message.
    #[test]
    fn input_length_is_part_of_what_is_signed() {
        let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[7; 32]).unwrap();
        for message in [&b""[..], b"message"] {
            let mut signature = vec![0; ML_DSA_65.signature_len];
            key.sign(message, &mut signature).unwrap();
            let input = [key.public_key().as_ref(), &signature, message].concat();

            assert!(accepts(ML_DSA_65_VERIFY, &input));
            assert!(!accepts(ML_DSA_65_VERIFY, &input[..input.len() - 1]));
            assert!(!accepts(ML_DSA_65_VERIFY, &[&*input, &[0]].concat()));
        }
    }

    /// The price depends on the input length only, never on whether the signature is valid.
    #[test]
    fn gas_is_a_base_price_plus_six_per_message_word() {
        for (address, base_gas, message_offset) in [
            (ML_DSA_65_VERIFY, 17_000, 5261),
            (SLH_DSA_SHA2_128S_VERIFY, 230_000, 7888),
        ] {
            for (input_len, message_gas) in [
                (0, 0),
                (message_offset - 1, 0),
                (message_offset, 0),
                (message_offset + 1, 6),
                (message_offset + 32, 6),
                (message_offset + 33, 12),
                (message_offset + 69, 18),
            ] {
                let input = vec![0; input_len];
                let cost = base_gas + message_gas;
                assert_eq!(
                    call(address, &input, cost).unwrap(),
                    (vec![0; 32], cost),
                    "{address}, {input_len} bytes"
                );
                assert!(
                    matches!(
                        call(address, &input, cost - 1),
                        Err(PrecompileError::Halt(PrecompileHalt::OutOfGas))
                    ),
                    "{address}, {input_len} bytes"
                );
            }
        }
    }

    #[test]
    fn gas_cost_saturates_on_extreme_base_or_input_size() {
        let huge_base = SignatureScheme {
            base_gas: u64::MAX - 2,
            ..ML_DSA_65
        };
        let input = vec![0u8; ML_DSA_65.public_key_len + ML_DSA_65.signature_len + 32];
        let mut gas = GasTracker::new(u64::MAX - 1);
        assert!(huge_base.run(&input, &mut gas).is_err());
    }
}
