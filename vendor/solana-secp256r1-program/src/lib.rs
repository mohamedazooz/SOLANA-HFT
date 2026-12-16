//! Instructions for the secp256r1 native program.
//!
//! Derived from `solana-secp256r1-program` 2.2.4 (Apache-2.0, Anza).
//! Host cryptography uses the pure-Rust `p256` crate instead of OpenSSL.
//!
//! Low-S is required: for a valid `(r, s)`, `(r, order - s)` must be rejected
//! so a signature cannot be rewritten into a second valid encoding.

use bytemuck::{Pod, Zeroable};
pub use solana_sdk_ids::secp256r1_program::{check_id, id, ID};

#[derive(Default, Debug, Copy, Clone, Zeroable, Pod, Eq, PartialEq)]
#[repr(C)]
pub struct Secp256r1SignatureOffsets {
    pub signature_offset: u16,
    pub signature_instruction_index: u16,
    pub public_key_offset: u16,
    pub public_key_instruction_index: u16,
    pub message_data_offset: u16,
    pub message_data_size: u16,
    pub message_instruction_index: u16,
}

#[cfg(all(not(target_arch = "wasm32"), not(target_os = "solana")))]
mod target_arch {
    use {
        super::Secp256r1SignatureOffsets,
        bytemuck::bytes_of,
        p256::ecdsa::{
            signature::{Signer, Verifier},
            Signature, SigningKey, VerifyingKey,
        },
        solana_instruction::Instruction,
        solana_precompile_error::PrecompileError,
    };

    pub const COMPRESSED_PUBKEY_SERIALIZED_SIZE: usize = 33;
    pub const SIGNATURE_SERIALIZED_SIZE: usize = 64;
    pub const SIGNATURE_OFFSETS_SERIALIZED_SIZE: usize = 14;
    pub const SIGNATURE_OFFSETS_START: usize = 2;
    pub const DATA_START: usize = SIGNATURE_OFFSETS_SERIALIZED_SIZE + SIGNATURE_OFFSETS_START;
    pub const FIELD_SIZE: usize = 32;

    /// SEC2 2.7.2 order of the secp256r1 base point.
    pub const SECP256R1_ORDER: [u8; FIELD_SIZE] = [
        0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xBC, 0xE6, 0xFA, 0xAD, 0xA7, 0x17, 0x9E, 0x84, 0xF3, 0xB9, 0xCA, 0xC2, 0xFC, 0x63,
        0x25, 0x51,
    ];

    pub const SECP256R1_ORDER_MINUS_ONE: [u8; FIELD_SIZE] = [
        0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xBC, 0xE6, 0xFA, 0xAD, 0xA7, 0x17, 0x9E, 0x84, 0xF3, 0xB9, 0xCA, 0xC2, 0xFC, 0x63,
        0x25, 0x50,
    ];

    pub const SECP256R1_HALF_ORDER: [u8; FIELD_SIZE] = [
        0x7F, 0xFF, 0xFF, 0xFF, 0x80, 0x00, 0x00, 0x00, 0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xDE, 0x73, 0x7D, 0x56, 0xD3, 0x8B, 0xCF, 0x42, 0x79, 0xDC, 0xE5, 0x61, 0x7E, 0x31,
        0x92, 0xA8,
    ];

    const SECP256R1_ONE: [u8; FIELD_SIZE] = {
        let mut one = [0u8; FIELD_SIZE];
        one[FIELD_SIZE - 1] = 1;
        one
    };

    #[deprecated(
        since = "2.2.3",
        note = "Use `new_secp256r1_instruction_with_signature` and `sign_message` instead"
    )]
    pub fn new_secp256r1_instruction(
        message: &[u8],
        priv_key_bytes_der: &[u8],
    ) -> Result<Instruction, Box<dyn std::error::Error>> {
        let signing_key = signing_key_from_sec1_der(priv_key_bytes_der)?;
        let signature = sign_with_key(message, &signing_key)?;
        let pubkey = compressed_pubkey(&signing_key);
        Ok(new_secp256r1_instruction_with_signature(
            message, &signature, &pubkey,
        ))
    }

    pub fn sign_message(
        message: &[u8],
        priv_key_bytes_der: &[u8],
    ) -> Result<[u8; SIGNATURE_SERIALIZED_SIZE], Box<dyn std::error::Error>> {
        let signing_key = signing_key_from_sec1_der(priv_key_bytes_der)?;
        sign_with_key(message, &signing_key)
    }

    pub fn new_secp256r1_instruction_with_signature(
        message: &[u8],
        signature: &[u8; SIGNATURE_SERIALIZED_SIZE],
        pubkey: &[u8; COMPRESSED_PUBKEY_SERIALIZED_SIZE],
    ) -> Instruction {
        let mut instruction_data = Vec::with_capacity(
            DATA_START
                .saturating_add(SIGNATURE_SERIALIZED_SIZE)
                .saturating_add(COMPRESSED_PUBKEY_SERIALIZED_SIZE)
                .saturating_add(message.len()),
        );

        let public_key_offset = DATA_START;
        let signature_offset = public_key_offset.saturating_add(COMPRESSED_PUBKEY_SERIALIZED_SIZE);
        let message_data_offset = signature_offset.saturating_add(SIGNATURE_SERIALIZED_SIZE);

        instruction_data.extend_from_slice(bytes_of(&[1u8, 0u8]));
        instruction_data.extend_from_slice(bytes_of(&Secp256r1SignatureOffsets {
            signature_offset: signature_offset as u16,
            signature_instruction_index: u16::MAX,
            public_key_offset: public_key_offset as u16,
            public_key_instruction_index: u16::MAX,
            message_data_offset: message_data_offset as u16,
            message_data_size: message.len() as u16,
            message_instruction_index: u16::MAX,
        }));
        instruction_data.extend_from_slice(pubkey);
        instruction_data.extend_from_slice(signature);
        instruction_data.extend_from_slice(message);

        Instruction {
            program_id: crate::id(),
            accounts: vec![],
            data: instruction_data,
        }
    }

    #[deprecated(
        since = "2.2.3",
        note = "Use agave_precompiles::secp256r1::verify instead"
    )]
    #[allow(deprecated)]
    pub fn verify(
        data: &[u8],
        instruction_datas: &[&[u8]],
        _feature_set: &solana_feature_set::FeatureSet,
    ) -> Result<(), PrecompileError> {
        if data.len() < SIGNATURE_OFFSETS_START {
            return Err(PrecompileError::InvalidInstructionDataSize);
        }
        let num_signatures = data[0] as usize;
        if num_signatures == 0 || num_signatures > 8 {
            return Err(PrecompileError::InvalidInstructionDataSize);
        }

        let expected_data_size = num_signatures
            .saturating_mul(SIGNATURE_OFFSETS_SERIALIZED_SIZE)
            .saturating_add(SIGNATURE_OFFSETS_START);
        if data.len() < expected_data_size {
            return Err(PrecompileError::InvalidInstructionDataSize);
        }

        for i in 0..num_signatures {
            let start = i
                .saturating_mul(SIGNATURE_OFFSETS_SERIALIZED_SIZE)
                .saturating_add(SIGNATURE_OFFSETS_START);
            let end = start.saturating_add(SIGNATURE_OFFSETS_SERIALIZED_SIZE);
            let offsets: &Secp256r1SignatureOffsets =
                bytemuck::try_from_bytes(&data[start..end])
                    .map_err(|_| PrecompileError::InvalidDataOffsets)?;

            let signature = get_data_slice(
                data,
                instruction_datas,
                offsets.signature_instruction_index,
                offsets.signature_offset,
                SIGNATURE_SERIALIZED_SIZE,
            )?;
            let pubkey = get_data_slice(
                data,
                instruction_datas,
                offsets.public_key_instruction_index,
                offsets.public_key_offset,
                COMPRESSED_PUBKEY_SERIALIZED_SIZE,
            )?;
            let message = get_data_slice(
                data,
                instruction_datas,
                offsets.message_instruction_index,
                offsets.message_data_offset,
                offsets.message_data_size as usize,
            )?;

            let r = &signature[..FIELD_SIZE];
            let s = &signature[FIELD_SIZE..];
            let in_range = r >= SECP256R1_ONE.as_slice()
                && r <= SECP256R1_ORDER_MINUS_ONE.as_slice()
                && s >= SECP256R1_ONE.as_slice()
                && s <= SECP256R1_HALF_ORDER.as_slice();
            if !in_range {
                return Err(PrecompileError::InvalidSignature);
            }

            let verifying_key = VerifyingKey::from_sec1_bytes(pubkey)
                .map_err(|_| PrecompileError::InvalidPublicKey)?;
            let parsed =
                Signature::from_slice(signature).map_err(|_| PrecompileError::InvalidSignature)?;
            verifying_key
                .verify(message, &parsed)
                .map_err(|_| PrecompileError::InvalidSignature)?;
        }
        Ok(())
    }

    fn signing_key_from_sec1_der(der: &[u8]) -> Result<SigningKey, Box<dyn std::error::Error>> {
        let secret = p256::SecretKey::from_sec1_der(der)?;
        Ok(SigningKey::from(secret))
    }

    fn sign_with_key(
        message: &[u8],
        signing_key: &SigningKey,
    ) -> Result<[u8; SIGNATURE_SERIALIZED_SIZE], Box<dyn std::error::Error>> {
        let signature: Signature = signing_key.sign(message);
        let signature = signature.normalize_s();
        let bytes = signature.to_bytes();
        let mut out = [0u8; SIGNATURE_SERIALIZED_SIZE];
        out.copy_from_slice(bytes.as_slice());
        let s = &out[FIELD_SIZE..];
        if s > SECP256R1_HALF_ORDER.as_slice() {
            return Err("p256 produced a high-S signature".into());
        }
        Ok(out)
    }

    fn compressed_pubkey(signing_key: &SigningKey) -> [u8; COMPRESSED_PUBKEY_SERIALIZED_SIZE] {
        let point = signing_key.verifying_key().to_sec1_point(true);
        let mut pubkey = [0u8; COMPRESSED_PUBKEY_SERIALIZED_SIZE];
        pubkey.copy_from_slice(point.as_bytes());
        pubkey
    }

    fn get_data_slice<'a>(
        data: &'a [u8],
        instruction_datas: &'a [&[u8]],
        instruction_index: u16,
        offset_start: u16,
        size: usize,
    ) -> Result<&'a [u8], PrecompileError> {
        let instruction = if instruction_index == u16::MAX {
            data
        } else {
            let signature_index = instruction_index as usize;
            if signature_index >= instruction_datas.len() {
                return Err(PrecompileError::InvalidDataOffsets);
            }
            instruction_datas[signature_index]
        };

        let start = offset_start as usize;
        let end = start.saturating_add(size);
        if end > instruction.len() {
            return Err(PrecompileError::InvalidDataOffsets);
        }
        Ok(&instruction[start..end])
    }

    #[cfg(test)]
    #[allow(deprecated)]
    mod test {
        use super::*;

        fn fixed_secret() -> Result<p256::SecretKey, Box<dyn std::error::Error>> {
            let mut scalar = [0u8; FIELD_SIZE];
            scalar[FIELD_SIZE - 1] = 7;
            Ok(p256::SecretKey::from_slice(&scalar)?)
        }

        fn instruction_for(
            message: &[u8],
        ) -> Result<solana_instruction::Instruction, Box<dyn std::error::Error>> {
            let secret = fixed_secret()?;
            let der = secret.to_sec1_der()?;
            new_secp256r1_instruction(message, der.as_slice())
        }

        fn test_case(
            num_signatures: u16,
            offsets: &Secp256r1SignatureOffsets,
        ) -> Result<(), PrecompileError> {
            let mut instruction_data = vec![0u8; DATA_START];
            instruction_data[0..SIGNATURE_OFFSETS_START].copy_from_slice(bytes_of(&num_signatures));
            instruction_data[SIGNATURE_OFFSETS_START..DATA_START]
                .copy_from_slice(bytes_of(offsets));
            verify(
                &instruction_data,
                &[&[0u8; 100]],
                &solana_feature_set::FeatureSet::all_enabled(),
            )
        }

        #[test]
        fn offsets_and_counts_match_the_precompile_layout() {
            assert_eq!(
                bytemuck::bytes_of(&Secp256r1SignatureOffsets::default()).len(),
                SIGNATURE_OFFSETS_SERIALIZED_SIZE
            );

            let mut instruction_data = vec![0u8; DATA_START];
            instruction_data[0..SIGNATURE_OFFSETS_START].copy_from_slice(bytes_of(&1u16));
            instruction_data[SIGNATURE_OFFSETS_START..DATA_START]
                .copy_from_slice(bytes_of(&Secp256r1SignatureOffsets::default()));
            instruction_data.truncate(instruction_data.len() - 1);
            assert_eq!(
                verify(
                    &instruction_data,
                    &[&[0u8; 100]],
                    &solana_feature_set::FeatureSet::all_enabled()
                ),
                Err(PrecompileError::InvalidInstructionDataSize)
            );

            assert_eq!(
                verify(
                    &[0u8; SIGNATURE_OFFSETS_START - 1],
                    &[&[]],
                    &solana_feature_set::FeatureSet::all_enabled()
                ),
                Err(PrecompileError::InvalidInstructionDataSize)
            );
            let mut too_many = vec![0u8; DATA_START];
            too_many[0] = 9;
            assert_eq!(
                verify(
                    &too_many,
                    &[&[]],
                    &solana_feature_set::FeatureSet::all_enabled()
                ),
                Err(PrecompileError::InvalidInstructionDataSize)
            );

            assert_eq!(
                test_case(
                    1,
                    &Secp256r1SignatureOffsets {
                        signature_instruction_index: 1,
                        ..Secp256r1SignatureOffsets::default()
                    }
                ),
                Err(PrecompileError::InvalidDataOffsets)
            );
        }

        #[test]
        fn message_pubkey_and_signature_offsets_reject_out_of_range() {
            assert_eq!(
                test_case(
                    1,
                    &Secp256r1SignatureOffsets {
                        message_data_offset: 99,
                        message_data_size: 1,
                        ..Secp256r1SignatureOffsets::default()
                    }
                ),
                Err(PrecompileError::InvalidSignature)
            );
            assert_eq!(
                test_case(
                    1,
                    &Secp256r1SignatureOffsets {
                        message_data_offset: 100,
                        message_data_size: 1,
                        ..Secp256r1SignatureOffsets::default()
                    }
                ),
                Err(PrecompileError::InvalidDataOffsets)
            );
            assert_eq!(
                test_case(
                    1,
                    &Secp256r1SignatureOffsets {
                        public_key_offset: u16::MAX,
                        ..Secp256r1SignatureOffsets::default()
                    }
                ),
                Err(PrecompileError::InvalidDataOffsets)
            );
            assert_eq!(
                test_case(
                    1,
                    &Secp256r1SignatureOffsets {
                        signature_offset: u16::MAX,
                        ..Secp256r1SignatureOffsets::default()
                    }
                ),
                Err(PrecompileError::InvalidDataOffsets)
            );
        }

        #[test]
        fn p256_signature_verifies_and_rejects_tamper_high_s_and_foreign_der(
        ) -> Result<(), Box<dyn std::error::Error>> {
            let message = b"hello";
            let mut instruction = instruction_for(message)?;
            let feature_set = solana_feature_set::FeatureSet::all_enabled();
            assert!(verify(&instruction.data, &[&instruction.data], &feature_set).is_ok());

            let message_byte_index = instruction.data.len() - 1;
            instruction.data[message_byte_index] =
                instruction.data[message_byte_index].wrapping_add(12);
            assert_eq!(
                verify(&instruction.data, &[&instruction.data], &feature_set),
                Err(PrecompileError::InvalidSignature)
            );

            let mut instruction = instruction_for(message)?;
            let s_offset = DATA_START + COMPRESSED_PUBKEY_SERIALIZED_SIZE + FIELD_SIZE;
            let mut current_s = [0u8; FIELD_SIZE];
            current_s.copy_from_slice(&instruction.data[s_offset..s_offset + FIELD_SIZE]);
            let high_s = sub_be(&SECP256R1_ORDER, &current_s);
            instruction.data[s_offset..s_offset + FIELD_SIZE].copy_from_slice(&high_s);
            assert_eq!(
                verify(&instruction.data, &[&instruction.data], &feature_set),
                Err(PrecompileError::InvalidSignature)
            );

            assert!(sign_message(message, &[0x30, 0x03, 0x02, 0x01, 0x01]).is_err());
            Ok(())
        }

        #[test]
        fn signer_pads_a_31_byte_component_and_order_identity_holds(
        ) -> Result<(), Box<dyn std::error::Error>> {
            let secret = fixed_secret()?;
            let der = secret.to_sec1_der()?;
            let mut found_short_component = false;
            for i in 0..512u32 {
                let mut message = b"hello".to_vec();
                message.extend_from_slice(&i.to_le_bytes());
                let signature = sign_message(&message, der.as_slice())?;
                let r = &signature[..FIELD_SIZE];
                let s = &signature[FIELD_SIZE..];
                if r[0] == 0 || s[0] == 0 {
                    let instruction = new_secp256r1_instruction_with_signature(
                        &message,
                        &signature,
                        &compressed_pubkey(&SigningKey::from(secret.clone())),
                    );
                    assert!(verify(
                        &instruction.data,
                        &[&instruction.data],
                        &solana_feature_set::FeatureSet::all_enabled()
                    )
                    .is_ok());
                    found_short_component = true;
                    break;
                }
            }
            assert!(
                found_short_component,
                "expected a leading-zero r or s within 512 messages"
            );

            let mut doubled = [0u8; FIELD_SIZE];
            let mut carry = 0u16;
            for i in (0..FIELD_SIZE).rev() {
                let sum = u16::from(SECP256R1_HALF_ORDER[i]) * 2 + carry;
                doubled[i] = sum as u8;
                carry = sum >> 8;
            }
            assert_eq!(carry, 0);
            assert_eq!(doubled, SECP256R1_ORDER_MINUS_ONE);
            Ok(())
        }

        fn sub_be(left: &[u8; FIELD_SIZE], right: &[u8; FIELD_SIZE]) -> [u8; FIELD_SIZE] {
            let mut out = [0u8; FIELD_SIZE];
            let mut borrow = 0i16;
            for i in (0..FIELD_SIZE).rev() {
                let diff = i16::from(left[i]) - i16::from(right[i]) - borrow;
                if diff < 0 {
                    out[i] = (diff + 256) as u8;
                    borrow = 1;
                } else {
                    out[i] = diff as u8;
                    borrow = 0;
                }
            }
            assert_eq!(borrow, 0, "right must be <= left");
            out
        }
    }
}

#[cfg(any(target_arch = "wasm32", target_os = "solana"))]
mod target_arch {
    use solana_precompile_error::PrecompileError;

    #[deprecated(
        since = "2.2.4",
        note = "Use agave_precompiles::secp256r1::verify instead"
    )]
    #[allow(deprecated)]
    pub fn verify(
        _data: &[u8],
        _instruction_datas: &[&[u8]],
        _feature_set: &solana_feature_set::FeatureSet,
    ) -> Result<(), PrecompileError> {
        Err(PrecompileError::InvalidSignature)
    }
}

pub use self::target_arch::*;
