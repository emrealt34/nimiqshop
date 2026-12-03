//! Nimiq address validation (NQxx IBAN ISO 7064 mod 97-10 checksum) and
//! Ed25519 signature verification for Nimiq Hub / Keyguard login challenges.
//!
//! Protocol fidelity:
//! - Address derivation: `Blake2b-256(ed25519_pubkey)[..20]` encoded with Nimiq's
//!   32-symbol alphabet (`0123456789ABCDEFGHJKLMNPQRSTUVXY`), prefixed with `NQ`
//!   and ISO 7064 mod-97-10 check digits.
//! - Message signing: Nimiq Hub's `signMessage()` signs
//!   `SHA-256("\x16Nimiq Signed Message:\n" + message.len() + message)` with Ed25519.
//! - Uses `VerifyingKey::verify_strict` to reject malleable and small-order signatures.

use base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine;
use blake2::digest::consts::U32;
use blake2::{Blake2b, Digest};
use data_encoding::{Encoding, Specification};
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::Sha256;
use std::sync::OnceLock;
use thiserror::Error;

type Blake2b256 = Blake2b<U32>;

/// Nimiq Hub / Keyguard signed-message domain separator prefix.
pub const NIMIQ_SIGNED_MESSAGE_PREFIX: &str = "\x16Nimiq Signed Message:\n";

/// Nimiq's base32 alphabet (deliberately omits I, O, W, and Z to prevent visual ambiguity).
const NIMIQ_ALPHABET: &str = "0123456789ABCDEFGHJKLMNPQRSTUVXY";

/// Errors returned by Nimiq address and signature verification helpers.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum NimiqSigError {
    #[error("public key must be 32 bytes, got {0}")]
    InvalidPublicKeyLength(usize),
    #[error("signature must be 64 bytes, got {0}")]
    InvalidSignatureLength(usize),
    #[error("invalid Ed25519 public key")]
    InvalidPublicKey,
    #[error("malformed nimiq address")]
    MalformedAddress,
    #[error("invalid nimiq address checksum")]
    InvalidAddressChecksum,
    #[error("signature verification failed")]
    SignatureVerificationFailed,
    #[error("public key does not match claimed address")]
    AddressMismatch,
    #[error("invalid hex or base64 encoding")]
    InvalidEncoding,
}

fn nimiq_base32() -> &'static Encoding {
    static ENC: OnceLock<Encoding> = OnceLock::new();
    ENC.get_or_init(|| {
        let mut spec = Specification::new();
        spec.symbols.push_str(NIMIQ_ALPHABET);
        spec.padding = None;
        spec.encoding().expect("valid 32-symbol Nimiq alphabet")
    })
}

/// Computes the 20-byte Nimiq account identifier: `Blake2b-256(pub_key)[..20]`.
pub fn hash_public_key(pub_key: &[u8; 32]) -> [u8; 20] {
    let digest = Blake2b256::digest(pub_key);
    let mut out = [0u8; 20];
    out.copy_from_slice(&digest[..20]);
    out
}

/// Derives the canonical spaced Nimiq user-friendly address (`"NQxx XXXX ..."`)
/// from a raw 32-byte Ed25519 public key.
pub fn address_from_public_key(pub_key: &[u8]) -> Result<String, NimiqSigError> {
    let key_arr: &[u8; 32] = pub_key
        .try_into()
        .map_err(|_| NimiqSigError::InvalidPublicKeyLength(pub_key.len()))?;
    let hash = hash_public_key(key_arr);
    let body = nimiq_base32().encode(&hash);
    let check = iso7064_check(&format!("NQ00{body}"));
    Ok(format!("NQ{check} {}", spaced_4(&body)))
}

/// Strips whitespace and uppercases a Nimiq address for canonical comparison.
pub fn normalize_address(addr: &str) -> String {
    addr.trim()
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// Validates a Nimiq user-friendly address (format, alphabet, and ISO 7064 mod-97-10 checksum).
pub fn validate_address(addr: &str) -> Result<(), NimiqSigError> {
    let norm = normalize_address(addr);
    if norm.len() != 36 || !norm.starts_with("NQ") {
        return Err(NimiqSigError::MalformedAddress);
    }
    let check = &norm[2..4];
    let body = &norm[4..];
    if !check.bytes().all(|b| b.is_ascii_digit()) {
        return Err(NimiqSigError::MalformedAddress);
    }
    if !body.bytes().all(|b| NIMIQ_ALPHABET.as_bytes().contains(&b)) {
        return Err(NimiqSigError::MalformedAddress);
    }
    let expected = iso7064_check(&format!("NQ00{body}"));
    if expected != check {
        return Err(NimiqSigError::InvalidAddressChecksum);
    }
    Ok(())
}

/// Validates and formats a Nimiq address in canonical spaced form `"NQxx XXXX ..."`.
pub fn pretty_address(addr: &str) -> Result<String, NimiqSigError> {
    validate_address(addr)?;
    let norm = normalize_address(addr);
    Ok(format!("NQ{} {}", &norm[2..4], spaced_4(&norm[4..])))
}

/// Formats the canonical Nimiq Hub login challenge message (`"{site_name} login: {nonce}"`).
pub fn login_challenge_message(site_name: &str, nonce: &str) -> String {
    format!("{site_name} login: {nonce}")
}

/// Computes the Nimiq Hub signed-message SHA-256 digest:
/// `SHA-256("\x16Nimiq Signed Message:\n" + message.len() + message)`.
pub fn signed_message_digest(message: &str) -> [u8; 32] {
    let prefixed = format!(
        "{NIMIQ_SIGNED_MESSAGE_PREFIX}{}{message}",
        message.len()
    );
    let digest = Sha256::digest(prefixed.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Verifies a Nimiq Hub Ed25519 signature over `message` and confirms that `public_key`
/// derives `claimed_address`.
pub fn verify_signed_message(
    public_key: &[u8],
    signature: &[u8],
    message: &str,
    claimed_address: &str,
) -> Result<(), NimiqSigError> {
    let pk_bytes: &[u8; 32] = public_key
        .try_into()
        .map_err(|_| NimiqSigError::InvalidPublicKeyLength(public_key.len()))?;
    let sig_bytes: &[u8; 64] = signature
        .try_into()
        .map_err(|_| NimiqSigError::InvalidSignatureLength(signature.len()))?;

    validate_address(claimed_address)?;

    let verifying_key =
        VerifyingKey::from_bytes(pk_bytes).map_err(|_| NimiqSigError::InvalidPublicKey)?;
    let sig = Signature::from_bytes(sig_bytes);

    let digest = signed_message_digest(message);
    verifying_key
        .verify_strict(&digest, &sig)
        .map_err(|_| NimiqSigError::SignatureVerificationFailed)?;

    let derived = address_from_public_key(public_key)?;
    if normalize_address(&derived) != normalize_address(claimed_address) {
        return Err(NimiqSigError::AddressMismatch);
    }

    Ok(())
}

/// Decodes a public key or signature encoded as hex, standard base64, URL-safe base64,
/// or unpadded URL-safe base64 (matching Go's `decodeFlexible`).
pub fn decode_flexible_bytes(encoded: &str) -> Result<Vec<u8>, NimiqSigError> {
    let s = encoded.trim();
    if s.is_empty() {
        return Err(NimiqSigError::InvalidEncoding);
    }
    if let Ok(b) = hex::decode(s) {
        return Ok(b);
    }
    if let Ok(b) = STANDARD.decode(s) {
        return Ok(b);
    }
    if let Ok(b) = URL_SAFE.decode(s) {
        return Ok(b);
    }
    URL_SAFE_NO_PAD
        .decode(s)
        .map_err(|_| NimiqSigError::InvalidEncoding)
}

fn spaced_4(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + s.len() / 4);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && i % 4 == 0 {
            out.push(' ');
        }
        out.push(ch);
    }
    out
}

/// ISO 7064 mod 97-10 check digits over `"NQ00" + base32_body`.
fn iso7064_check(rearranged: &str) -> String {
    let moved = format!("{}{}", &rearranged[4..], &rearranged[..4]);
    let mut remainder: u32 = 0;
    for b in moved.bytes() {
        match b {
            b'0'..=b'9' => {
                remainder = (remainder * 10 + (b - b'0') as u32) % 97;
            }
            b'A'..=b'Z' => {
                let val = (b - b'A' + 10) as u32;
                // val is always 2 digits (10..=35)
                remainder = (remainder * 100 + val) % 97;
            }
            _ => {}
        }
    }
    format!("{:02}", 98 - remainder)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn validates_well_known_burn_address() {
        let burn = "NQ07 0000 0000 0000 0000 0000 0000 0000 0000";
        assert!(validate_address(burn).is_ok());
        assert_eq!(pretty_address("nq0700000000000000000000000000000000").unwrap(), burn);

        // Wrong checksum must fail.
        let bad_check = "NQ08 0000 0000 0000 0000 0000 0000 0000 0000";
        assert_eq!(validate_address(bad_check), Err(NimiqSigError::InvalidAddressChecksum));

        // Invalid alphabet char ('O' is excluded in Nimiq base32) must fail.
        let bad_alpha = "NQ07 O000 0000 0000 0000 0000 0000 0000 0000";
        assert_eq!(validate_address(bad_alpha), Err(NimiqSigError::MalformedAddress));
    }

    #[test]
    fn derives_address_and_verifies_hub_signed_message() {
        let signing_key = SigningKey::from_bytes(&[42u8; 32]);
        let pub_bytes = signing_key.verifying_key().to_bytes();
        let addr = address_from_public_key(&pub_bytes).unwrap();
        assert!(validate_address(&addr).is_ok());

        let msg = login_challenge_message("NimiqShop", "deadbeef01234567");
        let digest = signed_message_digest(&msg);
        let sig = signing_key.sign(&digest).to_bytes();

        assert!(verify_signed_message(&pub_bytes, &sig, &msg, &addr).is_ok());

        // Tampered message fails.
        assert_eq!(
            verify_signed_message(&pub_bytes, &sig, "wrong message", &addr),
            Err(NimiqSigError::SignatureVerificationFailed)
        );

        // Different claimed address fails even with valid signature.
        let burn = "NQ07 0000 0000 0000 0000 0000 0000 0000 0000";
        assert_eq!(
            verify_signed_message(&pub_bytes, &sig, &msg, burn),
            Err(NimiqSigError::AddressMismatch)
        );
    }

    #[test]
    fn decode_flexible_supports_hex_and_base64() {
        let raw = vec![0xde, 0xad, 0xbe, 0xef, 0x01, 0x02];
        assert_eq!(decode_flexible_bytes(&hex::encode(&raw)).unwrap(), raw);
        assert_eq!(decode_flexible_bytes(&STANDARD.encode(&raw)).unwrap(), raw);
        assert_eq!(decode_flexible_bytes(&URL_SAFE_NO_PAD.encode(&raw)).unwrap(), raw);
    }
}
