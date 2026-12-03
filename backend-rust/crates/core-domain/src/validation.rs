//! Input validation and HTML/XSS sanitization helpers.

use crate::error::AppError;

/// Nimiq Base32 alphabet (deliberately omits I, O, W, Z).
const NIMIQ_BASE32_ALPHABET: &str = "0123456789ABCDEFGHJKLMNPQRSTUVXY";

/// Strips HTML tags (`<...>`), removes ASCII control characters, escapes HTML entities,
/// collapses/trims surrounding whitespace, and truncates safely at `max_len` Unicode scalar values.
pub fn sanitize_text(input: &str, max_len: usize) -> String {
    let stripped = strip_html_tags(input);
    let mut cleaned = String::with_capacity(stripped.len());
    for ch in stripped.chars() {
        if ch == '\n' || ch == '\t' || ch == ' ' {
            cleaned.push(ch);
        } else if !ch.is_control() {
            cleaned.push(ch);
        }
    }
    let trimmed = cleaned.trim();
    let truncated: String = if max_len > 0 {
        trimmed.chars().take(max_len).collect()
    } else {
        trimmed.to_string()
    };
    escape_html(&truncated)
}

/// Removes angle-bracket HTML tags (`<script>`, `<img ...>`, etc.) from a string.
pub fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

/// Escapes HTML metacharacters to prevent XSS in rendered contexts.
pub fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Validates and normalizes an email address (trimmed, lowercased).
///
/// Rejects header-injection characters, invalid syntax, consecutive dots, and overly long inputs.
pub fn validate_email(raw: &str) -> Result<String, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::validation("email", "email address is required"));
    }
    if trimmed.len() > 254 {
        return Err(AppError::validation(
            "email",
            "email address exceeds maximum length",
        ));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(AppError::validation(
            "email",
            "email address contains invalid whitespace or control characters",
        ));
    }

    let Some((local, domain)) = trimmed.split_once('@') else {
        return Err(AppError::validation(
            "email",
            "email address must contain '@'",
        ));
    };
    if domain.contains('@') {
        return Err(AppError::validation(
            "email",
            "email address must contain a single '@'",
        ));
    }
    if local.is_empty() || local.len() > 64 {
        return Err(AppError::validation("email", "invalid email local part"));
    }
    if local.starts_with('.') || local.ends_with('.') || local.contains("..") {
        return Err(AppError::validation("email", "invalid dots in email local part"));
    }
    if !local.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'.' | b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'/'
                    | b'=' | b'?' | b'^' | b'_' | b'`' | b'{' | b'|' | b'}' | b'~'
            )
    }) {
        return Err(AppError::validation(
            "email",
            "email local part contains invalid characters",
        ));
    }

    if domain.is_empty() || domain.len() > 253 || !domain.contains('.') {
        return Err(AppError::validation("email", "invalid email domain"));
    }
    let labels: Vec<&str> = domain.split('.').collect();
    for label in &labels {
        if label.is_empty() || label.len() > 63 {
            return Err(AppError::validation("email", "invalid email domain label"));
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err(AppError::validation(
                "email",
                "email domain label cannot start or end with '-'",
            ));
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(AppError::validation(
                "email",
                "email domain contains invalid characters",
            ));
        }
    }
    let tld = labels.last().copied().unwrap_or_default();
    if tld.len() < 2 || !tld.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(AppError::validation("email", "invalid email top-level domain"));
    }

    Ok(trimmed.to_ascii_lowercase())
}

/// Strips spaces and uppercases a Nimiq address so `"NQ07 0000..."` and `"nq070000..."` compare equal.
pub fn normalize_nimiq_address(addr: &str) -> String {
    addr.trim()
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// Validates a user-friendly Nimiq address (spaced or compact) using the Nimiq Base32 alphabet
/// and ISO 7064 mod-97-10 check digits. Returns the normalized compact form (`NQ070000...`).
pub fn validate_nimiq_address(addr: &str) -> Result<String, AppError> {
    let norm = normalize_nimiq_address(addr);
    if norm.len() != 36 || !norm.starts_with("NQ") {
        return Err(AppError::validation(
            "nimiq_address",
            "malformed nimiq address",
        ));
    }
    let check = &norm[2..4];
    let body = &norm[4..];
    if !check.bytes().all(|b| b.is_ascii_digit()) {
        return Err(AppError::validation(
            "nimiq_address",
            "invalid nimiq address check digits",
        ));
    }
    if !body
        .chars()
        .all(|c| NIMIQ_BASE32_ALPHABET.contains(c))
    {
        return Err(AppError::validation(
            "nimiq_address",
            "nimiq address contains invalid base32 characters",
        ));
    }
    let expected = iso7064_check(&format!("NQ00{body}"));
    if expected != check {
        return Err(AppError::validation(
            "nimiq_address",
            "invalid nimiq address checksum",
        ));
    }
    Ok(norm)
}

/// Validates a Nimiq address and formats it in canonical 4-char spaced form
/// (`"NQ07 0000 0000 0000 0000 0000 0000 0000 0000"`).
pub fn pretty_nimiq_address(addr: &str) -> Result<String, AppError> {
    let norm = validate_nimiq_address(addr)?;
    let mut out = String::with_capacity(44);
    for (i, ch) in norm.chars().enumerate() {
        if i > 0 && i % 4 == 0 {
            out.push(' ');
        }
        out.push(ch);
    }
    Ok(out)
}

fn iso7064_check(rearranged: &str) -> String {
    // Move first 4 chars ("NQ00") to the end, convert A-Z -> 10..35, compute 98 - mod97.
    let moved = format!("{}{}", &rearranged[4..], &rearranged[..4]);
    let mut remainder: u32 = 0;
    for b in moved.bytes() {
        if b.is_ascii_digit() {
            remainder = (remainder * 10 + (b - b'0') as u32) % 97;
        } else if b.is_ascii_uppercase() {
            let val = (b - b'A' + 10) as u32;
            remainder = (remainder * 10 + val / 10) % 97;
            remainder = (remainder * 10 + val % 10) % 97;
        }
    }
    format!("{:02}", 98 - remainder)
}

/// Validates and normalizes a phone number into strict E.164 format (`+[1-9][0-9]{7,14}`).
///
/// Mirrors Go `internal/phone.Normalize`:
/// - Accepts `+...`, `00...`, or national `0...` when `country_iso` is provided and supported.
/// - Never guesses a country code for bare national numbers without leading `+` or `0`.
pub fn validate_phone(raw: &str, country_iso: Option<&str>) -> Result<String, AppError> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(AppError::validation(
            "phone_number",
            "phone_number is required (E.164, e.g. +905551234567)",
        ));
    }

    let mut digits = String::with_capacity(s.len());
    let mut has_plus = false;
    for (idx, ch) in s.chars().enumerate() {
        if ch == '+' && idx == 0 && !has_plus {
            has_plus = true;
        } else if ch.is_ascii_digit() {
            digits.push(ch);
        } else if matches!(ch, ' ' | '\t' | '\n' | '\r' | '-' | '.' | '(' | ')' | '/') {
            // Customer formatting separator
        } else {
            return Err(AppError::validation(
                "phone_number",
                "phone_number contains invalid characters — only digits, separators, and a leading + are allowed",
            ));
        }
    }

    if digits.is_empty() {
        return Err(AppError::validation(
            "phone_number",
            "phone_number is required (E.164, e.g. +905551234567)",
        ));
    }

    if has_plus {
        if !valid_e164_digits(&digits) {
            return Err(AppError::validation(
                "phone_number",
                "phone_number must be in E.164 format (leading +, country code, 8-15 digits)",
            ));
        }
        return Ok(format!("+{digits}"));
    }

    if let Some(rest) = digits.strip_prefix("00") {
        if !valid_e164_digits(rest) {
            return Err(AppError::validation(
                "phone_number",
                "phone_number must be in E.164 format (leading +, country code, 8-15 digits)",
            ));
        }
        return Ok(format!("+{rest}"));
    }

    if digits.starts_with('0') {
        let country = country_iso
            .map(|c| c.trim().to_ascii_uppercase())
            .unwrap_or_default();
        let Some(dial) = dial_code_for_country(&country) else {
            return Err(AppError::validation(
                "phone_number",
                "phone_number must include the country code — use international format with leading +",
            ));
        };
        let body = if country == "IT" {
            digits.as_str()
        } else {
            digits.strip_prefix('0').unwrap_or(digits.as_str())
        };
        let combined = format!("{dial}{body}");
        if !valid_e164_digits(&combined) {
            return Err(AppError::validation(
                "phone_number",
                "phone_number must be in E.164 format (leading +, country code, 8-15 digits)",
            ));
        }
        return Ok(format!("+{combined}"));
    }

    Err(AppError::validation(
        "phone_number",
        "phone_number must include the country code — use international format with leading +",
    ))
}

fn valid_e164_digits(d: &str) -> bool {
    let bytes = d.as_bytes();
    (8..=15).contains(&bytes.len())
        && bytes[0] != b'0'
        && bytes.iter().all(|b| b.is_ascii_digit())
}

fn dial_code_for_country(iso2: &str) -> Option<&'static str> {
    match iso2 {
        "AL" => Some("355"),
        "AD" => Some("376"),
        "AT" => Some("43"),
        "BY" => Some("375"),
        "BE" => Some("32"),
        "BA" => Some("387"),
        "BG" => Some("359"),
        "HR" => Some("385"),
        "CY" => Some("357"),
        "CZ" => Some("420"),
        "DK" => Some("45"),
        "EE" => Some("372"),
        "FO" => Some("298"),
        "FI" => Some("358"),
        "FR" => Some("33"),
        "GE" => Some("995"),
        "DE" => Some("49"),
        "HU" => Some("36"),
        "IS" => Some("354"),
        "IE" => Some("353"),
        "IM" | "GB" => Some("44"),
        "IT" => Some("39"),
        "LV" => Some("371"),
        "LI" => Some("423"),
        "LT" => Some("370"),
        "LU" => Some("352"),
        "MT" => Some("356"),
        "ME" => Some("382"),
        "MK" => Some("389"),
        "NL" => Some("31"),
        "NO" => Some("47"),
        "PL" => Some("48"),
        "PT" => Some("351"),
        "RO" => Some("40"),
        "SM" => Some("378"),
        "RS" => Some("381"),
        "SK" => Some("421"),
        "SI" => Some("386"),
        "ES" => Some("34"),
        "SE" => Some("46"),
        "CH" => Some("41"),
        "TR" => Some("90"),
        "UA" => Some("380"),
        "MD" => Some("373"),
        "AE" => Some("971"),
        "EG" => Some("20"),
        "IL" => Some("972"),
        "SA" => Some("966"),
        "QA" => Some("974"),
        "KW" => Some("965"),
        "OM" => Some("968"),
        "BH" => Some("973"),
        "JO" => Some("962"),
        "MA" => Some("212"),
        "TN" => Some("216"),
        "ZA" => Some("27"),
        "NG" => Some("234"),
        "KE" => Some("254"),
        "GH" => Some("233"),
        "CN" => Some("86"),
        "IN" => Some("91"),
        "ID" => Some("62"),
        "JP" => Some("81"),
        "KR" => Some("82"),
        "MY" => Some("60"),
        "PH" => Some("63"),
        "PK" => Some("92"),
        "SG" => Some("65"),
        "TH" => Some("66"),
        "VN" => Some("84"),
        "AU" => Some("61"),
        "NZ" => Some("64"),
        "AR" => Some("54"),
        "BR" => Some("55"),
        "CL" => Some("56"),
        "CO" => Some("57"),
        "PE" => Some("51"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_text_strips_tags_and_escapes_xss() {
        let dirty = "  <b>Hello</b> <script>alert('xss')</script> & \"friends\" \x00 ";
        let clean = sanitize_text(dirty, 100);
        assert!(!clean.contains("<script>"));
        assert!(!clean.contains("<b>"));
        assert!(clean.contains("&amp;"));
        assert!(clean.contains("&quot;friends&quot;"));
        assert!(!clean.contains('\x00'));
    }

    #[test]
    fn validate_email_accepts_and_rejects() {
        assert_eq!(
            validate_email("  Alice.Test+1@Example.COM ").unwrap(),
            "alice.test+1@example.com"
        );
        assert!(validate_email("").is_err());
        assert!(validate_email("no-at-sign.com").is_err());
        assert!(validate_email("a..b@example.com").is_err());
        assert!(validate_email("bad@domain").is_err());
        assert!(validate_email("bad@ex\r\nample.com").is_err());
    }

    #[test]
    fn validate_nimiq_address_checks_iso7064() {
        let burn = "NQ07 0000 0000 0000 0000 0000 0000 0000 0000";
        let norm = validate_nimiq_address(burn).unwrap();
        assert_eq!(norm, "NQ0700000000000000000000000000000000");
        assert_eq!(pretty_nimiq_address(&norm).unwrap(), burn);

        // Wrong checksum
        assert!(validate_nimiq_address("NQ08 0000 0000 0000 0000 0000 0000 0000 0000").is_err());
        // Invalid base32 letter 'I'
        assert!(validate_nimiq_address("NQ07 I000 0000 0000 0000 0000 0000 0000 0000").is_err());
    }

    #[test]
    fn validate_phone_e164_and_national() {
        assert_eq!(
            validate_phone("+90 (555) 123-45 67", None).unwrap(),
            "+905551234567"
        );
        assert_eq!(
            validate_phone("0090 555 123 4567", None).unwrap(),
            "+905551234567"
        );
        assert_eq!(
            validate_phone("0555 123 45 67", Some("TR")).unwrap(),
            "+905551234567"
        );
        // Italy keeps leading 0
        assert_eq!(
            validate_phone("06 1234 5678", Some("IT")).unwrap(),
            "+390612345678"
        );
        // Bare national without country code fails closed
        assert!(validate_phone("5551234567", Some("TR")).is_err());
        // Invalid characters fail
        assert!(validate_phone("+90555abc4567", None).is_err());
    }
}
