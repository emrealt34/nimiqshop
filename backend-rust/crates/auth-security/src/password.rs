//! Argon2id password hashing, DoS-bounded PHC verification, constant-time comparisons,
//! and RFC 6238 HMAC-SHA-256 TOTP verification for admin authentication.
//!
//! Security guarantees:
//! - Rejects malformed or deliberately expensive PHC strings *before* Argon2 allocates memory.
//! - Uses constant-time equality (`subtle::ConstantTimeEq`) for digest and TOTP verification.
//! - Provides a dummy-hash path (`verify_password_or_dummy`) so unknown usernames still
//!   execute Argon2id and do not leak account existence via response timing.

use argon2::{Algorithm, Argon2, Params, Version};
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use base64::Engine;
use data_encoding::BASE32_NOPAD;
use hmac::{Hmac, Mac};
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::Sha256;
use subtle::ConstantTimeEq;
use thiserror::Error;

type HmacSha256 = Hmac<Sha256>;

/// Valid, deliberately non-matching Argon2id PHC string used to equalize timing when
/// verifying credentials for non-existent admin usernames. Contains no live credential.
pub const DUMMY_ADMIN_PASSWORD_HASH: &str =
    "$argon2id$v=19$m=65536,t=3,p=2$MDEyMzQ1Njc4OWFiY2RlZg$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

/// TOTP algorithm identifier matching `internal/auth/admin.go`.
pub const TOTP_ALGORITHM: &str = "SHA256";
/// TOTP digit length.
pub const TOTP_DIGITS: usize = 6;
/// TOTP time step period in seconds.
pub const TOTP_PERIOD_SECS: i64 = 30;

/// Errors returned by password hashing, PHC validation, or TOTP secret validation.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PasswordError {
    #[error("password cannot be empty")]
    EmptyPassword,
    #[error("password exceeds maximum allowed length of {max} bytes")]
    PasswordTooLong { max: usize },
    #[error("invalid Argon2id PHC format: {0}")]
    InvalidPhcFormat(String),
    #[error("unsafe Argon2id parameters: {0}")]
    UnsafeParameters(String),
    #[error("Argon2id hashing failed: {0}")]
    HashFailed(String),
    #[error("invalid TOTP secret: {0}")]
    InvalidTotpSecret(String),
}

/// Bounds and defaults for Argon2id PHC hashing and verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Argon2Policy {
    pub min_memory_kib: u32,
    pub max_memory_kib: u32,
    pub min_time_cost: u32,
    pub max_time_cost: u32,
    pub min_parallelism: u32,
    pub max_parallelism: u32,
    pub default_memory_kib: u32,
    pub default_time_cost: u32,
    pub default_parallelism: u32,
    pub output_len: usize,
    pub max_password_len: usize,
}

impl Default for Argon2Policy {
    fn default() -> Self {
        // Matches Go's `internal/auth/admin.go` bounds and defaults.
        Self {
            min_memory_kib: 16 * 1024,  // 16 MiB
            max_memory_kib: 512 * 1024, // 512 MiB
            min_time_cost: 1,
            max_time_cost: 10,
            min_parallelism: 1,
            max_parallelism: 16,
            default_memory_kib: 64 * 1024, // 64 MiB
            default_time_cost: 3,
            default_parallelism: 2,
            output_len: 32,
            max_password_len: 1024,
        }
    }
}

/// Parsed and policy-validated Argon2id PHC string components.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedArgon2Phc {
    pub memory_kib: u32,
    pub time_cost: u32,
    pub parallelism: u32,
    pub salt: Vec<u8>,
    pub hash: Vec<u8>,
}

/// Constant-time byte-slice comparison using `subtle::ConstantTimeEq`.
///
/// Returns `false` if slices have different lengths.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    bool::from(a.ct_eq(b))
}

/// Hashes a password with Argon2id using [`Argon2Policy::default()`] (64 MiB, t=3, p=2, 32-byte key).
pub fn hash_password(password: &str) -> Result<String, PasswordError> {
    hash_password_with_policy(password, &Argon2Policy::default())
}

/// Hashes a password with Argon2id using a caller-supplied [`Argon2Policy`].
pub fn hash_password_with_policy(
    password: &str,
    policy: &Argon2Policy,
) -> Result<String, PasswordError> {
    if password.is_empty() {
        return Err(PasswordError::EmptyPassword);
    }
    if password.len() > policy.max_password_len {
        return Err(PasswordError::PasswordTooLong {
            max: policy.max_password_len,
        });
    }

    let mut salt = [0u8; 16];
    OsRng.fill_bytes(&mut salt);

    let params = Params::new(
        policy.default_memory_kib,
        policy.default_time_cost,
        policy.default_parallelism,
        Some(policy.output_len),
    )
    .map_err(|e| PasswordError::UnsafeParameters(e.to_string()))?;

    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut output = vec![0u8; policy.output_len];
    argon2
        .hash_password_into(password.as_bytes(), &salt, &mut output)
        .map_err(|e| PasswordError::HashFailed(e.to_string()))?;

    Ok(format!(
        "$argon2id$v=19$m={},t={},p={}${}${}",
        policy.default_memory_kib,
        policy.default_time_cost,
        policy.default_parallelism,
        STANDARD_NO_PAD.encode(salt),
        STANDARD_NO_PAD.encode(output),
    ))
}

/// Validates an Argon2id PHC string against [`Argon2Policy::default()`] without allocating Argon2 memory.
pub fn validate_argon2id_phc(encoded: &str) -> Result<(), PasswordError> {
    validate_argon2id_phc_with_policy(encoded, &Argon2Policy::default()).map(|_| ())
}

/// Parses and validates an Argon2id PHC string against a custom [`Argon2Policy`].
pub fn validate_argon2id_phc_with_policy(
    encoded: &str,
    policy: &Argon2Policy,
) -> Result<ParsedArgon2Phc, PasswordError> {
    let parts: Vec<&str> = encoded.split('$').collect();
    if parts.len() != 6 || !parts[0].is_empty() || parts[1] != "argon2id" || parts[2] != "v=19" {
        return Err(PasswordError::InvalidPhcFormat(
            "expected $argon2id$v=19$m=...,t=...,p=...$<salt>$<hash>".into(),
        ));
    }

    let mut memory_kib: Option<u32> = None;
    let mut time_cost: Option<u32> = None;
    let mut parallelism: Option<u32> = None;

    for field in parts[3].split(',') {
        let (key, val) = field
            .split_once('=')
            .ok_or_else(|| PasswordError::InvalidPhcFormat("malformed parameter".into()))?;
        let parsed: u32 = val
            .parse()
            .map_err(|_| PasswordError::InvalidPhcFormat("non-numeric parameter".into()))?;
        match key {
            "m" => memory_kib = Some(parsed),
            "t" => time_cost = Some(parsed),
            "p" => parallelism = Some(parsed),
            _ => {
                return Err(PasswordError::InvalidPhcFormat(format!(
                    "unsupported parameter {key}"
                )));
            }
        }
    }

    let m = memory_kib.ok_or_else(|| PasswordError::InvalidPhcFormat("missing m".into()))?;
    let t = time_cost.ok_or_else(|| PasswordError::InvalidPhcFormat("missing t".into()))?;
    let p = parallelism.ok_or_else(|| PasswordError::InvalidPhcFormat("missing p".into()))?;

    if m < policy.min_memory_kib
        || m > policy.max_memory_kib
        || t < policy.min_time_cost
        || t > policy.max_time_cost
        || p < policy.min_parallelism
        || p > policy.max_parallelism
    {
        return Err(PasswordError::UnsafeParameters(format!(
            "m={m}, t={t}, p={p} outside allowed bounds"
        )));
    }

    let decode_b64 = |s: &str| -> Result<Vec<u8>, PasswordError> {
        STANDARD_NO_PAD
            .decode(s)
            .or_else(|_| STANDARD.decode(s))
            .map_err(|_| PasswordError::InvalidPhcFormat("invalid base64 segment".into()))
    };

    let salt = decode_b64(parts[4])?;
    if salt.len() < 16 {
        return Err(PasswordError::InvalidPhcFormat(
            "salt must be at least 16 bytes".into(),
        ));
    }
    let hash = decode_b64(parts[5])?;
    if hash.len() < 16 || hash.len() > 128 {
        return Err(PasswordError::InvalidPhcFormat(
            "hash length must be 16..=128 bytes".into(),
        ));
    }

    Ok(ParsedArgon2Phc {
        memory_kib: m,
        time_cost: t,
        parallelism: p,
        salt,
        hash,
    })
}

/// Verifies a plaintext password against a stored Argon2id PHC hash in constant time.
pub fn verify_password(encoded_phc: &str, password: &str) -> bool {
    verify_password_with_policy(encoded_phc, password, &Argon2Policy::default())
}

/// Verifies a plaintext password against a stored Argon2id PHC hash using a custom policy.
pub fn verify_password_with_policy(
    encoded_phc: &str,
    password: &str,
    policy: &Argon2Policy,
) -> bool {
    if password.is_empty() || password.len() > policy.max_password_len {
        return false;
    }
    let Ok(parsed) = validate_argon2id_phc_with_policy(encoded_phc, policy) else {
        return false;
    };
    let Ok(params) = Params::new(
        parsed.memory_kib,
        parsed.time_cost,
        parsed.parallelism,
        Some(parsed.hash.len()),
    ) else {
        return false;
    };
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut actual = vec![0u8; parsed.hash.len()];
    if argon2
        .hash_password_into(password.as_bytes(), &parsed.salt, &mut actual)
        .is_err()
    {
        return false;
    }
    constant_time_eq(&actual, &parsed.hash)
}

/// Timing-safe password verification when a user lookup may return `None`.
///
/// When `encoded_phc` is `None`, still executes Argon2id against [`DUMMY_ADMIN_PASSWORD_HASH`]
/// and returns `false` so response timing does not reveal whether a username exists.
pub fn verify_password_or_dummy(encoded_phc: Option<&str>, password: &str) -> bool {
    match encoded_phc {
        Some(hash) => verify_password(hash, password),
        None => {
            let _ = verify_password(DUMMY_ADMIN_PASSWORD_HASH, password);
            false
        }
    }
}

/// Validates a base32-encoded TOTP secret (spaces, hyphens, lowercase, and trailing `=` allowed).
pub fn validate_totp_secret(secret: &str) -> Result<(), PasswordError> {
    decode_totp_secret(secret).map(|_| ())
}

/// Renders an `otpauth://totp/...` provisioning URI using HMAC-SHA-256, 6 digits, 30s period.
pub fn totp_provisioning_uri(issuer: &str, account: &str, secret: &str) -> String {
    let normalized = normalize_base32(secret);
    format!(
        "otpauth://totp/{}:{}?secret={}&issuer={}&algorithm={}&digits={}&period={}",
        percent_encode_component(issuer),
        percent_encode_component(account),
        normalized,
        percent_encode_component(issuer),
        TOTP_ALGORITHM,
        TOTP_DIGITS,
        TOTP_PERIOD_SECS,
    )
}

/// Verifies a 6-digit RFC 6238 (HMAC-SHA-256) TOTP code with ±1 30-second clock-drift window
/// in constant time.
pub fn verify_totp_sha256(secret_base32: &str, code: &str, unix_secs: i64) -> bool {
    if code.len() != TOTP_DIGITS || !code.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Ok(key) = decode_totp_secret(secret_base32) else {
        return false;
    };
    let step = unix_secs.div_euclid(TOTP_PERIOD_SECS);
    let mut matched = false;
    for offset in [-1_i64, 0, 1] {
        let candidate = totp_code_sha256(&key, step + offset);
        if constant_time_eq(candidate.as_bytes(), code.as_bytes()) {
            matched = true;
        }
    }
    matched
}

fn normalize_base32(secret: &str) -> String {
    secret
        .trim()
        .replace([' ', '-'], "")
        .to_ascii_uppercase()
        .trim_end_matches('=')
        .to_owned()
}

fn decode_totp_secret(secret: &str) -> Result<Vec<u8>, PasswordError> {
    let normalized = normalize_base32(secret);
    if normalized.len() < 16 {
        return Err(PasswordError::InvalidTotpSecret("TOTP secret too short".into()));
    }
    let key = BASE32_NOPAD
        .decode(normalized.as_bytes())
        .map_err(|_| PasswordError::InvalidTotpSecret("invalid base32 encoding".into()))?;
    if key.len() < 10 {
        return Err(PasswordError::InvalidTotpSecret(
            "decoded key must be at least 10 bytes".into(),
        ));
    }
    Ok(key)
}

fn totp_code_sha256(key: &[u8], counter: i64) -> String {
    let message = (counter as u64).to_be_bytes();
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(&message);
    let sum = mac.finalize().into_bytes();
    let offset = (sum[sum.len() - 1] & 0x0f) as usize;
    let value = ((sum[offset] as u32 & 0x7f) << 24)
        | ((sum[offset + 1] as u32) << 16)
        | ((sum[offset + 2] as u32) << 8)
        | (sum[offset + 3] as u32);
    format!("{:06}", value % 1_000_000)
}

fn percent_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_and_verify_roundtrip() {
        // Use lighter memory for fast unit test while staying inside policy bounds (16 MiB).
        let policy = Argon2Policy {
            default_memory_kib: 16 * 1024,
            default_time_cost: 1,
            default_parallelism: 1,
            ..Argon2Policy::default()
        };
        let phc = hash_password_with_policy("correct-horse-battery-staple", &policy).unwrap();
        assert!(phc.starts_with("$argon2id$v=19$m=16384,t=1,p=1$"));
        assert!(validate_argon2id_phc(&phc).is_ok());
        assert!(verify_password(&phc, "correct-horse-battery-staple"));
        assert!(!verify_password(&phc, "wrong-password"));
    }

    #[test]
    fn rejects_dos_phc_parameters_before_allocation() {
        // 2 GiB memory request must be rejected immediately.
        let dos_hash = "$argon2id$v=19$m=2097152,t=3,p=1$MDEyMzQ1Njc4OWFiY2RlZg$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        assert!(matches!(
            validate_argon2id_phc(dos_hash),
            Err(PasswordError::UnsafeParameters(_))
        ));
        assert!(!verify_password(dos_hash, "anything"));
    }

    #[test]
    fn dummy_hash_is_valid_and_returns_false() {
        let policy = Argon2Policy::default();
        let parsed = validate_argon2id_phc_with_policy(DUMMY_ADMIN_PASSWORD_HASH, &policy).unwrap();
        assert_eq!(parsed.memory_kib, policy.default_memory_kib);
        assert_eq!(parsed.time_cost, policy.default_time_cost);
        assert_eq!(parsed.parallelism, policy.default_parallelism);
        assert!(!verify_password_or_dummy(None, "any-password"));
    }

    #[test]
    fn totp_sha256_verifies_current_and_adjacent_windows() {
        let secret = "JBSWY3DPEHPK3PXP";
        assert!(validate_totp_secret(secret).is_ok());
        let key = decode_totp_secret(secret).unwrap();
        let now = 1_700_000_000_i64;
        let step = now.div_euclid(TOTP_PERIOD_SECS);
        let code_now = totp_code_sha256(&key, step);
        let code_prev = totp_code_sha256(&key, step - 1);
        let code_next = totp_code_sha256(&key, step + 1);
        let code_old = totp_code_sha256(&key, step - 2);

        assert!(verify_totp_sha256(secret, &code_now, now));
        assert!(verify_totp_sha256(secret, &code_prev, now));
        assert!(verify_totp_sha256(secret, &code_next, now));
        assert!(!verify_totp_sha256(secret, &code_old, now));
    }
}
