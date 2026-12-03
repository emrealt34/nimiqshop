//! Trusted-proxy-aware client IP extraction (prevents `X-Forwarded-For` spoofing).
//!
//! Mirrors the trust boundary in `internal/clientip/clientip.go`:
//! - Direct / untrusted peers can NEVER spoof their IP via `X-Forwarded-For` or `CF-Connecting-IP`.
//! - When `trust_proxy` is enabled, only peers inside `trusted_proxy_cidrs` (defaulting to
//!   loopback `127.0.0.1/32` and `::1/128`) may supply forwarding headers.
//! - `X-Forwarded-For` chains are peeled RIGHT-TO-LEFT across trusted hops so attacker-injected
//!   leftmost entries are ignored.
//! - Optional `X-Nimshop-Proxy-Secret` is verified in constant time via `subtle`.
//! - Cloudflare mode validates `CF-Connecting-IP`, resolves Pseudo-IPv4 (`240.0.0.0/4`) to
//!   `CF-Connecting-IPv6`, and rejects cross-zone Worker placeholder `2a06:98c0:3600::103`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use http::HeaderMap;
use ipnet::{IpNet, Ipv4Net, Ipv6Net};
use subtle::ConstantTimeEq;
use thiserror::Error;

/// Shared-secret header sent by an authenticated private reverse proxy hop.
pub const PROXY_SECRET_HEADER: &str = "x-nimshop-proxy-secret";

/// Edge-restated country header (only read from an already-trusted proxy hop).
pub const CLIENT_COUNTRY_HEADER: &str = "x-nimshop-client-country";

/// Maximum accepted byte length for `X-Forwarded-For`.
const MAX_XFF_BYTES: usize = 2048;

/// Maximum accepted number of hops in `X-Forwarded-For`.
const MAX_XFF_HOPS: usize = 32;

/// Maximum number of CIDRs allowed in [`ProxyPolicy::trusted_proxy_cidrs`].
const MAX_TRUSTED_CIDRS: usize = 32;

/// Forwarding header interpretation mode when the peer is a trusted proxy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProxyHeaderMode {
    /// Peel `X-Forwarded-For` right-to-left across trusted proxy CIDRs.
    #[default]
    Forwarded,
    /// Require Cloudflare's `CF-Connecting-IP` (and `CF-Connecting-IPv6` behind Pseudo-IPv4).
    Cloudflare,
}

/// Provenance of the resolved client IP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientIpSource {
    Socket,
    TrustedProxy,
    Cloudflare,
}

/// Resolved client IP and optional edge attribution metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientIpInfo {
    pub ip: IpAddr,
    pub cloudflare: bool,
    pub country: Option<String>,
    pub source: ClientIpSource,
}

/// Errors returned by [`ProxyPolicy::validate`] and [`resolve_client_ip`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ClientIpError {
    #[error("invalid TCP peer IP")]
    InvalidPeerIp,
    #[error("untrusted proxy peer")]
    UntrustedProxyPeer,
    #[error("unverified private proxy hop")]
    UnverifiedProxySecret,
    #[error("invalid forwarding header: {0}")]
    InvalidHeader(String),
    #[error("forwarding chain exceeds {MAX_XFF_HOPS} hops")]
    ChainTooLong,
    #[error("cross-zone Cloudflare Worker does not provide original visitor IP")]
    CrossZoneWorker,
    #[error("invalid proxy policy: {0}")]
    InvalidPolicy(String),
}

/// Trust boundary configuration for resolving client IPs.
#[derive(Debug, Clone)]
pub struct ProxyPolicy {
    /// When `false`, all forwarding headers are ignored and the socket peer IP is returned.
    pub trust_proxy: bool,
    /// Immediate TCP peers permitted to supply forwarding headers.
    /// Empty defaults to loopback only (`127.0.0.1/32`, `::1/128`).
    pub trusted_proxy_cidrs: Vec<IpNet>,
    /// Forwarding header mode (`Forwarded` or `Cloudflare`).
    pub header_mode: ProxyHeaderMode,
    /// Optional shared secret required in `X-Nimshop-Proxy-Secret` from trusted proxies.
    pub shared_secret: Option<String>,
}

impl Default for ProxyPolicy {
    fn default() -> Self {
        Self {
            trust_proxy: false,
            trusted_proxy_cidrs: default_loopback_cidrs(),
            header_mode: ProxyHeaderMode::Forwarded,
            shared_secret: None,
        }
    }
}

impl ProxyPolicy {
    /// Returns the effective trusted CIDRs (loopback-only when `trusted_proxy_cidrs` is empty).
    pub fn effective_cidrs(&self) -> Vec<IpNet> {
        if self.trusted_proxy_cidrs.is_empty() {
            default_loopback_cidrs()
        } else {
            self.trusted_proxy_cidrs.clone()
        }
    }

    /// Validates that the policy does not trust `/0` (the entire Internet) or malformed secrets.
    pub fn validate(&self) -> Result<(), ClientIpError> {
        let cidrs = self.effective_cidrs();
        if cidrs.len() > MAX_TRUSTED_CIDRS {
            return Err(ClientIpError::InvalidPolicy(
                "too many trusted proxy CIDRs".into(),
            ));
        }
        for cidr in &cidrs {
            if cidr.prefix_len() == 0 {
                return Err(ClientIpError::InvalidPolicy(format!(
                    "unsafe /0 trusted proxy CIDR: {cidr}"
                )));
            }
        }
        if let Some(secret) = &self.shared_secret {
            if secret.len() < 32
                || secret.len() > 512
                || secret.chars().any(|c| c.is_ascii_whitespace())
            {
                return Err(ClientIpError::InvalidPolicy(
                    "shared_secret must be 32..=512 non-whitespace characters".into(),
                ));
            }
        }
        Ok(())
    }

    /// Returns `true` if `ip` (after IPv4-mapped IPv6 unmapping) is contained in a trusted CIDR.
    pub fn trusts(&self, ip: IpAddr) -> bool {
        let unmapped = unmap_ip(ip);
        self.effective_cidrs()
            .iter()
            .any(|cidr| cidr.prefix_len() > 0 && cidr.contains(&unmapped))
    }
}

/// Default loopback-only trusted proxy CIDRs (`127.0.0.1/32` and `::1/128`).
pub fn default_loopback_cidrs() -> Vec<IpNet> {
    vec![
        IpNet::V4(Ipv4Net::new(Ipv4Addr::LOCALHOST, 32).expect("valid v4 loopback")),
        IpNet::V6(Ipv6Net::new(Ipv6Addr::LOCALHOST, 128).expect("valid v6 loopback")),
    ]
}

/// Unmaps an IPv4-mapped IPv6 address (`::ffff:192.0.2.1`) to its canonical IPv4 form.
pub fn unmap_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

/// Strictly parses a single literal IP address (rejects ports, zones, unspecified, and multicast).
pub fn parse_strict_ip(raw: &str) -> Result<IpAddr, ClientIpError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('%') {
        return Err(ClientIpError::InvalidHeader("malformed IP literal".into()));
    }
    let ip: IpAddr = trimmed
        .parse()
        .map_err(|_| ClientIpError::InvalidHeader("invalid IP literal".into()))?;
    let unmapped = unmap_ip(ip);
    if unmapped.is_unspecified() || unmapped.is_multicast() {
        return Err(ClientIpError::InvalidHeader(
            "unspecified or multicast IP rejected".into(),
        ));
    }
    Ok(unmapped)
}

/// Resolves the authoritative client IP given the TCP `peer_ip`, HTTP `headers`, and `policy`.
pub fn resolve_client_ip(
    peer_ip: IpAddr,
    headers: &HeaderMap,
    policy: &ProxyPolicy,
) -> Result<ClientIpInfo, ClientIpError> {
    let peer = unmap_ip(peer_ip);
    if peer.is_unspecified() || peer.is_multicast() {
        return Err(ClientIpError::InvalidPeerIp);
    }

    if !policy.trust_proxy {
        return Ok(ClientIpInfo {
            ip: peer,
            cloudflare: false,
            country: None,
            source: ClientIpSource::Socket,
        });
    }

    if !policy.trusts(peer) {
        if policy.shared_secret.is_some() || policy.header_mode == ProxyHeaderMode::Cloudflare {
            return Err(ClientIpError::UntrustedProxyPeer);
        }
        // Direct client: ignore any spoofed forwarding headers.
        return Ok(ClientIpInfo {
            ip: peer,
            cloudflare: false,
            country: None,
            source: ClientIpSource::Socket,
        });
    }

    if let Some(expected_secret) = &policy.shared_secret {
        let provided = single_header(headers, PROXY_SECRET_HEADER)
            .map_err(|_| ClientIpError::UnverifiedProxySecret)?;
        let eq = provided.as_bytes().len() == expected_secret.as_bytes().len()
            && bool::from(provided.as_bytes().ct_eq(expected_secret.as_bytes()));
        if !eq {
            return Err(ClientIpError::UnverifiedProxySecret);
        }
    }

    if policy.header_mode == ProxyHeaderMode::Cloudflare {
        let ip = cloudflare_ip(headers)?;
        if ip.to_string() == "2a06:98c0:3600::103" {
            return Err(ClientIpError::CrossZoneWorker);
        }
        return Ok(ClientIpInfo {
            ip,
            cloudflare: true,
            country: parse_country(headers.get("cf-ipcountry").and_then(|v| v.to_str().ok())),
            source: ClientIpSource::Cloudflare,
        });
    }

    // Forwarded mode: parse X-Forwarded-For and peel trusted hops right-to-left.
    let xff_values: Vec<_> = headers.get_all("x-forwarded-for").iter().collect();
    if xff_values.is_empty() {
        if policy.shared_secret.is_some() {
            return Err(ClientIpError::InvalidHeader(
                "normalized visitor IP missing".into(),
            ));
        }
        return Ok(ClientIpInfo {
            ip: peer,
            cloudflare: false,
            country: None,
            source: ClientIpSource::Socket,
        });
    }
    if xff_values.len() != 1 {
        return Err(ClientIpError::InvalidHeader(
            "repeated X-Forwarded-For header".into(),
        ));
    }
    let raw_xff = xff_values[0]
        .to_str()
        .map_err(|_| ClientIpError::InvalidHeader("non-UTF8 X-Forwarded-For".into()))?;
    if raw_xff.len() > MAX_XFF_BYTES {
        return Err(ClientIpError::InvalidHeader(
            "X-Forwarded-For exceeds max length".into(),
        ));
    }

    let parts: Vec<&str> = raw_xff.split(',').collect();
    if parts.len() > MAX_XFF_HOPS {
        return Err(ClientIpError::ChainTooLong);
    }

    let mut chain = Vec::with_capacity(parts.len());
    for part in parts {
        chain.push(parse_strict_ip(part)?);
    }

    // Peel right-to-left while the current hop is a trusted proxy.
    let mut chosen = peer;
    for hop in chain.into_iter().rev() {
        if !policy.trusts(chosen) {
            break;
        }
        chosen = hop;
    }

    let mut info = ClientIpInfo {
        ip: chosen,
        cloudflare: false,
        country: None,
        source: ClientIpSource::TrustedProxy,
    };

    let has_cf_ray = headers
        .get("cf-ray")
        .and_then(|v| v.to_str().ok())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);

    if policy.shared_secret.is_some() && has_cf_ray {
        let cf_ip = cloudflare_ip(headers)?;
        if cf_ip != chosen {
            return Err(ClientIpError::InvalidHeader(
                "inconsistent normalized Cloudflare identity".into(),
            ));
        }
        info.cloudflare = true;
        info.country = parse_country(headers.get("cf-ipcountry").and_then(|v| v.to_str().ok()));
        info.source = ClientIpSource::Cloudflare;
    } else {
        if has_cf_ray {
            info.cloudflare = true;
            info.country =
                parse_country(headers.get("cf-ipcountry").and_then(|v| v.to_str().ok()));
        }
        if info.country.is_none() {
            info.country = parse_country(
                headers
                    .get(CLIENT_COUNTRY_HEADER)
                    .and_then(|v| v.to_str().ok()),
            );
        }
    }

    Ok(info)
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<&'a str, ClientIpError> {
    let mut iter = headers.get_all(name).iter();
    let first = iter
        .next()
        .ok_or_else(|| ClientIpError::InvalidHeader(format!("missing header {name}")))?;
    if iter.next().is_some() {
        return Err(ClientIpError::InvalidHeader(format!(
            "repeated header {name}"
        )));
    }
    first
        .to_str()
        .map(str::trim)
        .map_err(|_| ClientIpError::InvalidHeader(format!("non-UTF8 header {name}")))
}

fn cloudflare_ip(headers: &HeaderMap) -> Result<IpAddr, ClientIpError> {
    let raw = single_header(headers, "cf-connecting-ip")?;
    let ip = parse_strict_ip(raw)?;

    // Cloudflare Pseudo-IPv4 Overwrite uses Class E (240.0.0.0/4); recover real IPv6.
    let pseudo_v4 = IpNet::V4(Ipv4Net::new(Ipv4Addr::new(240, 0, 0, 0), 4).expect("valid 240/4"));
    if pseudo_v4.contains(&ip) {
        let raw_v6 = single_header(headers, "cf-connecting-ipv6")?;
        let real_v6 = parse_strict_ip(raw_v6)?;
        if !real_v6.is_ipv6() {
            return Err(ClientIpError::InvalidHeader(
                "invalid real IPv6 behind Pseudo-IPv4".into(),
            ));
        }
        return Ok(real_v6);
    }

    Ok(ip)
}

fn parse_country(raw: Option<&str>) -> Option<String> {
    let c = raw?.trim().to_ascii_uppercase();
    let bytes = c.as_bytes();
    if bytes.len() != 2
        || c == "XX"
        || !bytes[0].is_ascii_uppercase()
        || !bytes[1].is_ascii_uppercase()
    {
        return None;
    }
    Some(c)
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    #[test]
    fn ignores_xff_when_trust_proxy_is_false() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("1.2.3.4"));
        let policy = ProxyPolicy::default();
        let peer: IpAddr = "198.51.100.7".parse().unwrap();

        let info = resolve_client_ip(peer, &headers, &policy).unwrap();
        assert_eq!(info.ip, peer);
        assert_eq!(info.source, ClientIpSource::Socket);
    }

    #[test]
    fn ignores_spoofed_xff_from_untrusted_direct_peer() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("8.8.8.8"));
        let policy = ProxyPolicy {
            trust_proxy: true,
            ..ProxyPolicy::default()
        };
        let attacker: IpAddr = "203.0.113.42".parse().unwrap();

        let info = resolve_client_ip(attacker, &headers, &policy).unwrap();
        assert_eq!(info.ip, attacker);
        assert_eq!(info.source, ClientIpSource::Socket);
    }

    #[test]
    fn peels_xff_right_to_left_blocking_leftmost_spoofing() {
        let mut headers = HeaderMap::new();
        // Attacker prepended 1.1.1.1; real client is 203.0.113.9; trusted edge proxy is 10.0.0.5.
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("1.1.1.1, 203.0.113.9, 10.0.0.5"),
        );
        let policy = ProxyPolicy {
            trust_proxy: true,
            trusted_proxy_cidrs: vec![
                "127.0.0.1/32".parse().unwrap(),
                "10.0.0.0/24".parse().unwrap(),
            ],
            ..ProxyPolicy::default()
        };

        let info = resolve_client_ip("127.0.0.1".parse().unwrap(), &headers, &policy).unwrap();
        assert_eq!(info.ip, "203.0.113.9".parse::<IpAddr>().unwrap());
        assert_eq!(info.source, ClientIpSource::TrustedProxy);
    }

    #[test]
    fn enforces_proxy_shared_secret_and_cloudflare_pseudo_ipv4() {
        let secret = "a".repeat(40);
        let policy = ProxyPolicy {
            trust_proxy: true,
            trusted_proxy_cidrs: vec!["127.0.0.1/32".parse().unwrap()],
            header_mode: ProxyHeaderMode::Cloudflare,
            shared_secret: Some(secret.clone()),
        };
        assert!(policy.validate().is_ok());

        let mut headers = HeaderMap::new();
        headers.insert("cf-connecting-ip", HeaderValue::from_static("240.0.0.5"));
        headers.insert(
            "cf-connecting-ipv6",
            HeaderValue::from_static("2001:db8::99"),
        );
        headers.insert("cf-ipcountry", HeaderValue::from_static("tr"));

        // Missing secret fails closed.
        assert_eq!(
            resolve_client_ip("127.0.0.1".parse().unwrap(), &headers, &policy),
            Err(ClientIpError::UnverifiedProxySecret)
        );

        headers.insert(PROXY_SECRET_HEADER, HeaderValue::from_str(&secret).unwrap());
        let info = resolve_client_ip("127.0.0.1".parse().unwrap(), &headers, &policy).unwrap();
        assert_eq!(info.ip, "2001:db8::99".parse::<IpAddr>().unwrap());
        assert!(info.cloudflare);
        assert_eq!(info.country.as_deref(), Some("TR"));
    }

    #[test]
    fn rejects_slash_zero_cidr_in_policy_validation() {
        let policy = ProxyPolicy {
            trust_proxy: true,
            trusted_proxy_cidrs: vec!["0.0.0.0/0".parse().unwrap()],
            ..ProxyPolicy::default()
        };
        assert!(matches!(policy.validate(), Err(ClientIpError::InvalidPolicy(_))));
    }
}
