//! Geo IP/country resolution (`GET /api/geo`) and regex-free E.164 phone validation (`GET /api/catalog/check-phone`).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::models::{GeoError, GeoResponse, PhoneError};

/// Header mode matching `internal/clientip/clientip.go`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProxyHeaderMode {
    /// Normalized `X-Forwarded-For` from an upstream proxy (Node/nginx/Pages).
    #[default]
    Forwarded,
    /// Direct Cloudflare tunnel / connector supplying `CF-Connecting-IP` and `CF-IPCountry`.
    Cloudflare,
}

/// Minimal IPv4/IPv6 CIDR prefix for zero-dependency trusted-proxy checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpCidr {
    network: IpAddr,
    prefix_len: u8,
}

impl IpCidr {
    /// Parses a CIDR string such as `"127.0.0.0/8"` or `"::1/128"`. Rejects `/0`.
    pub fn parse(raw: &str) -> Result<Self, GeoError> {
        let s = raw.trim();
        let (ip_str, len_str) = s.split_once('/').ok_or(GeoError::InvalidIpHeader)?;
        let ip: IpAddr = ip_str.trim().parse().map_err(|_| GeoError::InvalidIpHeader)?;
        let prefix_len: u8 = len_str.trim().parse().map_err(|_| GeoError::InvalidIpHeader)?;
        let max_bits = match ip {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        if prefix_len == 0 || prefix_len > max_bits {
            return Err(GeoError::InvalidIpHeader);
        }
        Ok(Self {
            network: unmap_ip(ip),
            prefix_len,
        })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = unmap_ip(ip);
        match (self.network, ip) {
            (IpAddr::V4(net), IpAddr::V4(addr)) => {
                let mask = if self.prefix_len == 32 {
                    u32::MAX
                } else {
                    !((1u32 << (32 - self.prefix_len)) - 1)
                };
                (u32::from(net) & mask) == (u32::from(addr) & mask)
            }
            (IpAddr::V6(net), IpAddr::V6(addr)) => {
                let mask = if self.prefix_len == 128 {
                    u128::MAX
                } else {
                    !((1u128 << (128 - self.prefix_len)) - 1)
                };
                (u128::from(net) & mask) == (u128::from(addr) & mask)
            }
            _ => false,
        }
    }
}

/// Trust boundary configuration for `GeoService`.
#[derive(Debug, Clone)]
pub struct GeoPolicy {
    pub trust_proxy: bool,
    pub trusted_proxy_cidrs: Vec<IpCidr>,
    pub header_mode: ProxyHeaderMode,
    pub shared_secret: Option<String>,
}

impl Default for GeoPolicy {
    fn default() -> Self {
        Self {
            trust_proxy: false,
            trusted_proxy_cidrs: default_loopback_cidrs(),
            header_mode: ProxyHeaderMode::Forwarded,
            shared_secret: None,
        }
    }
}

impl GeoPolicy {
    pub fn trusts(&self, ip: IpAddr) -> bool {
        let ip = unmap_ip(ip);
        if self.trusted_proxy_cidrs.is_empty() {
            return default_loopback_cidrs().iter().any(|c| c.contains(ip));
        }
        self.trusted_proxy_cidrs.iter().any(|c| c.contains(ip))
    }
}

/// Extracted HTTP headers needed by `GeoService::resolve`.
#[derive(Debug, Clone, Default)]
pub struct GeoRequestHeaders<'a> {
    pub x_forwarded_for: Vec<&'a str>,
    pub cf_connecting_ip: Vec<&'a str>,
    pub cf_connecting_ipv6: Vec<&'a str>,
    pub cf_ipcountry: Option<&'a str>,
    pub cf_ray: Option<&'a str>,
    pub proxy_secret: Vec<&'a str>,
    pub client_country_header: Option<&'a str>,
    pub country_hint_header: Option<&'a str>,
    pub client_ip_hint_header: Option<&'a str>,
}

/// Resolves visitor IP, Cloudflare status, and country without external network calls.
#[derive(Debug, Clone, Default)]
pub struct GeoService {
    policy: GeoPolicy,
}

impl GeoService {
    pub fn new(policy: GeoPolicy) -> Self {
        Self { policy }
    }

    pub fn policy(&self) -> &GeoPolicy {
        &self.policy
    }

    /// Resolves `GET /api/geo` payload from the TCP peer IP and request headers.
    pub fn resolve(
        &self,
        remote_ip: IpAddr,
        headers: &GeoRequestHeaders<'_>,
    ) -> Result<GeoResponse, GeoError> {
        let peer = unmap_ip(remote_ip);
        if is_unspecified_or_multicast(peer) {
            return Err(GeoError::InvalidPeer);
        }

        let country_hint = Self::country_hint(headers.country_hint_header);
        let ip_hint = Self::ip_hint(headers.client_ip_hint_header);

        if !self.policy.trust_proxy {
            return Ok(GeoResponse {
                ip: peer.to_string(),
                country: String::new(),
                cloudflare: false,
                country_hint,
                ip_hint,
            });
        }

        if !self.policy.trusts(peer) {
            if self.policy.shared_secret.is_some()
                || self.policy.header_mode == ProxyHeaderMode::Cloudflare
            {
                return Err(GeoError::UntrustedProxy);
            }
            return Ok(GeoResponse {
                ip: peer.to_string(),
                country: String::new(),
                cloudflare: false,
                country_hint,
                ip_hint,
            });
        }

        if let Some(ref expected) = self.policy.shared_secret {
            let provided = single_header(&headers.proxy_secret)?;
            if !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
                return Err(GeoError::UnverifiedProxyHop);
            }
        }

        if self.policy.header_mode == ProxyHeaderMode::Cloudflare {
            let ip = resolve_cloudflare_ip(headers)?;
            if ip.to_string() == "2a06:98c0:3600::103" {
                return Err(GeoError::CrossZoneWorker);
            }
            return Ok(GeoResponse {
                ip: ip.to_string(),
                country: sanitize_country(headers.cf_ipcountry),
                cloudflare: true,
                country_hint,
                ip_hint,
            });
        }

        // Forwarded mode: peel trusted hops right-to-left from X-Forwarded-For.
        if headers.x_forwarded_for.is_empty() {
            if self.policy.shared_secret.is_some() {
                return Err(GeoError::InvalidForwardingChain);
            }
            return Ok(GeoResponse {
                ip: peer.to_string(),
                country: String::new(),
                cloudflare: false,
                country_hint,
                ip_hint,
            });
        }
        if headers.x_forwarded_for.len() != 1 || headers.x_forwarded_for[0].len() > 2048 {
            return Err(GeoError::InvalidForwardingChain);
        }
        let parts: Vec<&str> = headers.x_forwarded_for[0].split(',').collect();
        if parts.len() > 32 {
            return Err(GeoError::ForwardingChainTooLong);
        }
        let mut chain = Vec::with_capacity(parts.len());
        for part in parts {
            chain.push(parse_literal_ip(part)?);
        }

        let mut chosen = peer;
        for &hop in chain.iter().rev() {
            if !self.policy.trusts(chosen) {
                break;
            }
            chosen = hop;
        }

        let has_cf_ray = headers
            .cf_ray
            .map(|r| !r.trim().is_empty())
            .unwrap_or(false);
        let mut cloudflare = false;
        let mut country = String::new();

        if self.policy.shared_secret.is_some() && has_cf_ray {
            let cip = resolve_cloudflare_ip(headers)?;
            if cip != chosen {
                return Err(GeoError::InconsistentCloudflareIdentity);
            }
            cloudflare = true;
            country = sanitize_country(headers.cf_ipcountry);
        } else {
            if has_cf_ray {
                cloudflare = true;
                country = sanitize_country(headers.cf_ipcountry);
            }
            if country.is_empty() {
                country = sanitize_country(headers.client_country_header);
            }
        }

        Ok(GeoResponse {
            ip: chosen.to_string(),
            country,
            cloudflare,
            country_hint,
            ip_hint,
        })
    }

    /// Validates `X-Nimshop-Country-Hint` (display metadata only).
    pub fn country_hint(raw: Option<&str>) -> String {
        sanitize_country(raw)
    }

    /// Validates `X-Nimshop-Client-IP` hint: rejects private, loopback, link-local,
    /// unspecified, multicast, and Cloudflare Pseudo IPv4 (`240.0.0.0/4`).
    pub fn ip_hint(raw: Option<&str>) -> String {
        let Some(raw) = raw else {
            return String::new();
        };
        let Ok(ip) = parse_literal_ip(raw) else {
            return String::new();
        };
        if !is_global_public_ip(ip) {
            return String::new();
        }
        ip.to_string()
    }

    /// ISO-3166 -> ISO-4217 display currency fallback (matches `internal/catalog/fx.go`).
    pub fn currency_for_country(country: &str) -> Option<&'static str> {
        match country.trim().to_ascii_uppercase().as_str() {
            "US" => Some("USD"),
            "TR" => Some("TRY"),
            "GB" => Some("GBP"),
            "CA" => Some("CAD"),
            "AU" => Some("AUD"),
            "JP" => Some("JPY"),
            "KR" => Some("KRW"),
            "IN" => Some("INR"),
            "BR" => Some("BRL"),
            "MX" => Some("MXN"),
            "PL" => Some("PLN"),
            "SE" => Some("SEK"),
            "NO" => Some("NOK"),
            "DK" => Some("DKK"),
            "CH" => Some("CHF"),
            "RU" => Some("RUB"),
            "ID" => Some("IDR"),
            "PH" => Some("PHP"),
            "TH" => Some("THB"),
            "VN" => Some("VND"),
            "MY" => Some("MYR"),
            "SG" => Some("SGD"),
            "ZA" => Some("ZAR"),
            "AE" => Some("AED"),
            "SA" => Some("SAR"),
            "NG" => Some("NGN"),
            "EG" => Some("EGP"),
            "AR" => Some("ARS"),
            "CL" => Some("CLP"),
            "CO" => Some("COP"),
            "NZ" => Some("NZD"),
            "CZ" => Some("CZK"),
            "HU" => Some("HUF"),
            "RO" => Some("RON"),
            "UA" => Some("UAH"),
            "DE" | "FR" | "ES" | "IT" | "NL" | "BE" | "AT" | "PT" | "IE" | "FI" | "GR" | "SK"
            | "SI" | "EE" | "LV" | "LT" | "LU" | "MT" | "CY" | "HR" => Some("EUR"),
            _ => None,
        }
    }
}

fn default_loopback_cidrs() -> Vec<IpCidr> {
    vec![
        IpCidr {
            network: IpAddr::V4(Ipv4Addr::new(127, 0, 0, 0)),
            prefix_len: 8,
        },
        IpCidr {
            network: IpAddr::V6(Ipv6Addr::LOCALHOST),
            prefix_len: 128,
        },
    ]
}

fn unmap_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    }
}

fn is_unspecified_or_multicast(ip: IpAddr) -> bool {
    ip.is_unspecified() || ip.is_multicast()
}

fn is_pseudo_ipv4(ip: IpAddr) -> bool {
    match unmap_ip(ip) {
        IpAddr::V4(v4) => (v4.octets()[0] & 0xF0) == 240, // 240.0.0.0/4
        IpAddr::V6(_) => false,
    }
}

fn is_global_public_ip(ip: IpAddr) -> bool {
    match unmap_ip(ip) {
        IpAddr::V4(v4) => {
            !v4.is_private()
                && !v4.is_loopback()
                && !v4.is_link_local()
                && !v4.is_broadcast()
                && !v4.is_documentation()
                && !v4.is_unspecified()
                && !v4.is_multicast()
                && !is_pseudo_ipv4(IpAddr::V4(v4))
        }
        IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            let is_unique_local = (seg0 & 0xFE00) == 0xFC00;
            let is_link_local = (seg0 & 0xFFC0) == 0xFE80;
            !v6.is_loopback()
                && !v6.is_unspecified()
                && !v6.is_multicast()
                && !is_unique_local
                && !is_link_local
        }
    }
}

fn parse_literal_ip(raw: &str) -> Result<IpAddr, GeoError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('%') {
        return Err(GeoError::InvalidIpHeader);
    }
    let ip: IpAddr = trimmed.parse().map_err(|_| GeoError::InvalidIpHeader)?;
    let ip = unmap_ip(ip);
    if is_unspecified_or_multicast(ip) {
        return Err(GeoError::InvalidIpHeader);
    }
    Ok(ip)
}

fn single_header<'a>(vals: &'a [&'a str]) -> Result<&'a str, GeoError> {
    if vals.len() != 1 {
        return Err(GeoError::MissingOrRepeatedHeader);
    }
    Ok(vals[0].trim())
}

fn resolve_cloudflare_ip(headers: &GeoRequestHeaders<'_>) -> Result<IpAddr, GeoError> {
    let raw = single_header(&headers.cf_connecting_ip)?;
    let ip = parse_literal_ip(raw)?;
    if is_pseudo_ipv4(ip) {
        let v6_raw = single_header(&headers.cf_connecting_ipv6)
            .map_err(|_| GeoError::MissingRealIpv6)?;
        let real = parse_literal_ip(v6_raw)?;
        if !real.is_ipv6() {
            return Err(GeoError::InvalidIpHeader);
        }
        return Ok(real);
    }
    Ok(ip)
}

fn sanitize_country(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return String::new();
    };
    let c = raw.trim().to_ascii_uppercase();
    let bytes = c.as_bytes();
    if bytes.len() != 2 || c == "XX" || !bytes[0].is_ascii_uppercase() || !bytes[1].is_ascii_uppercase() {
        return String::new();
    }
    c
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/* =========================== PhoneValidator ============================== */

/// Maximum raw input length accepted before scanning (prevents pathological allocations).
const MAX_RAW_PHONE_LEN: usize = 64;

/// Strict, zero-regex E.164 phone number validator and normalizer (`internal/phone/phone.go`).
///
/// Uses a linear single-pass byte/char scanner — immune to ReDoS by construction.
#[derive(Debug, Clone, Copy, Default)]
pub struct PhoneValidator;

impl PhoneValidator {
    /// Strictly validates an already-normalized E.164 string (`+[1-9][0-9]{7,14}`).
    pub fn validate(s: &str) -> Result<(), PhoneError> {
        let bytes = s.as_bytes();
        if bytes.len() < 9 || bytes.len() > 16 || bytes[0] != b'+' {
            return Err(PhoneError::InvalidE164);
        }
        if !valid_e164_digits(&bytes[1..]) {
            return Err(PhoneError::InvalidE164);
        }
        Ok(())
    }

    /// Normalizes a customer-typed phone number to strict E.164 (`+...`).
    ///
    /// - Strips customer formatting separators: space, `\t`, `\n`, `\r`, `-`, `.`, `(`, `)`, `/`.
    /// - Accepts leading `+` (international), leading `00` (international access prefix),
    ///   or national leading `0` when `country_iso` is a supported country in the dial-code table
    ///   (preserving the leading `0` for Italy `"IT"`).
    /// - Fails closed on bare national numbers without `+` or `0`.
    pub fn normalize(raw: &str, country_iso: Option<&str>) -> Result<String, PhoneError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(PhoneError::Required);
        }
        if trimmed.len() > MAX_RAW_PHONE_LEN {
            return Err(PhoneError::InvalidE164);
        }

        let mut digits = String::with_capacity(16);
        let mut has_plus = false;

        for (idx, ch) in trimmed.chars().enumerate() {
            match ch {
                '+' if idx == 0 && !has_plus => has_plus = true,
                '0'..='9' => {
                    if digits.len() < 20 {
                        digits.push(ch);
                    } else {
                        return Err(PhoneError::InvalidE164);
                    }
                }
                ' ' | '\t' | '\n' | '\r' | '-' | '.' | '(' | ')' | '/' => {}
                _ => return Err(PhoneError::InvalidChars),
            }
        }

        if digits.is_empty() {
            return Err(PhoneError::Required);
        }

        if has_plus {
            if !valid_e164_digits(digits.as_bytes()) {
                return Err(PhoneError::InvalidE164);
            }
            return Ok(format!("+{digits}"));
        }

        if let Some(rest) = digits.strip_prefix("00") {
            if !valid_e164_digits(rest.as_bytes()) {
                return Err(PhoneError::InvalidE164);
            }
            return Ok(format!("+{rest}"));
        }

        if digits.starts_with('0') {
            let country = country_iso
                .map(|c| c.trim().to_ascii_uppercase())
                .unwrap_or_default();
            let dial = dial_code_for_country(&country).ok_or(PhoneError::NeedCountryCode)?;
            let national = if keep_leading_zero(&country) {
                digits.as_str()
            } else {
                digits.strip_prefix('0').unwrap_or(digits.as_str())
            };
            let combined = format!("{dial}{national}");
            if !valid_e164_digits(combined.as_bytes()) {
                return Err(PhoneError::InvalidE164);
            }
            return Ok(format!("+{combined}"));
        }

        Err(PhoneError::NeedCountryCode)
    }
}

#[inline]
fn valid_e164_digits(bytes: &[u8]) -> bool {
    if bytes.len() < 8 || bytes.len() > 15 || bytes[0] == b'0' {
        return false;
    }
    bytes.iter().all(|b| b.is_ascii_digit())
}

#[inline]
fn keep_leading_zero(country: &str) -> bool {
    country == "IT"
}

/// Conservative ISO-3166 alpha-2 -> international dial code lookup matching `internal/phone/phone.go`.
pub fn dial_code_for_country(country: &str) -> Option<&'static str> {
    match country {
        // Europe
        "AL" => Some("355"), "AD" => Some("376"), "AT" => Some("43"), "BY" => Some("375"),
        "BE" => Some("32"), "BA" => Some("387"), "BG" => Some("359"), "HR" => Some("385"),
        "CY" => Some("357"), "CZ" => Some("420"), "DK" => Some("45"), "EE" => Some("372"),
        "FO" => Some("298"), "FI" => Some("358"), "FR" => Some("33"), "GE" => Some("995"),
        "DE" => Some("49"), "HU" => Some("36"), "IS" => Some("354"), "IE" => Some("353"),
        "IM" => Some("44"), "IT" => Some("39"), "LV" => Some("371"), "LI" => Some("423"),
        "LT" => Some("370"), "LU" => Some("352"), "MT" => Some("356"), "ME" => Some("382"),
        "MK" => Some("389"), "NL" => Some("31"), "NO" => Some("47"), "PL" => Some("48"),
        "PT" => Some("351"), "RO" => Some("40"), "RU" => Some("7"), "SM" => Some("378"),
        "RS" => Some("381"), "SK" => Some("421"), "SI" => Some("386"), "ES" => Some("34"),
        "SE" => Some("46"), "CH" => Some("41"), "TR" => Some("90"), "UA" => Some("380"),
        "GB" => Some("44"), "MD" => Some("373"),
        // Middle East & North Africa
        "AE" => Some("971"), "AF" => Some("93"), "AZ" => Some("994"), "BH" => Some("973"),
        "DJ" => Some("253"), "EG" => Some("20"), "IL" => Some("972"), "IQ" => Some("964"),
        "IR" => Some("98"), "JO" => Some("962"), "KW" => Some("965"), "LB" => Some("961"),
        "LY" => Some("218"), "MA" => Some("212"), "MR" => Some("222"), "OM" => Some("968"),
        "PS" => Some("970"), "QA" => Some("974"), "SA" => Some("966"), "SD" => Some("249"),
        "SY" => Some("963"), "TN" => Some("216"), "YE" => Some("967"), "DZ" => Some("213"),
        // Africa
        "AO" => Some("244"), "BF" => Some("226"), "BI" => Some("257"), "BJ" => Some("229"),
        "BW" => Some("267"), "CD" => Some("243"), "CF" => Some("236"), "CG" => Some("242"),
        "CI" => Some("225"), "CM" => Some("237"), "CV" => Some("238"), "ER" => Some("291"),
        "ET" => Some("251"), "GA" => Some("241"), "GH" => Some("233"), "GM" => Some("220"),
        "GN" => Some("224"), "GQ" => Some("240"), "GW" => Some("245"), "KE" => Some("254"),
        "LS" => Some("266"), "LR" => Some("231"), "MG" => Some("261"), "ML" => Some("223"),
        "MN" => Some("976"), "MU" => Some("230"), "MW" => Some("265"), "MZ" => Some("258"),
        "NA" => Some("264"), "NE" => Some("227"), "NG" => Some("234"), "RW" => Some("250"),
        "SC" => Some("248"), "SL" => Some("232"), "SN" => Some("221"), "SO" => Some("252"),
        "SS" => Some("211"), "ST" => Some("239"), "SZ" => Some("268"), "TD" => Some("235"),
        "TG" => Some("228"), "TZ" => Some("255"), "UG" => Some("256"), "ZA" => Some("27"),
        "ZM" => Some("260"), "ZW" => Some("263"),
        // Asia
        "AM" => Some("374"), "BT" => Some("975"), "BD" => Some("880"), "BN" => Some("673"),
        "KH" => Some("855"), "CN" => Some("86"), "IN" => Some("91"), "ID" => Some("62"),
        "JP" => Some("81"), "KZ" => Some("7"), "KP" => Some("850"), "KG" => Some("996"),
        "LA" => Some("856"), "LK" => Some("94"), "MM" => Some("95"), "MY" => Some("60"),
        "MV" => Some("960"), "NP" => Some("977"), "PH" => Some("63"), "PK" => Some("92"),
        "SG" => Some("65"), "KR" => Some("82"), "TH" => Some("66"), "TJ" => Some("992"),
        "TL" => Some("670"), "UZ" => Some("998"), "VN" => Some("84"),
        // Oceania
        "AU" => Some("61"), "FJ" => Some("679"), "NZ" => Some("64"), "PG" => Some("675"),
        "WS" => Some("685"),
        // Latin America
        "AR" => Some("54"), "BO" => Some("591"), "BR" => Some("55"), "CL" => Some("56"),
        "CO" => Some("57"), "CR" => Some("506"), "CU" => Some("53"), "EC" => Some("593"),
        "GT" => Some("502"), "HN" => Some("504"), "NI" => Some("505"), "PA" => Some("507"),
        "PE" => Some("51"), "PY" => Some("595"), "SV" => Some("503"), "UY" => Some("598"),
        "VE" => Some("58"),
        _ => None,
    }
}
