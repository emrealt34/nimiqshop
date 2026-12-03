//! Environment-driven application configuration with secure defaults and strict bounds.
//!
//! No production secrets are ever hardcoded; secret fields are redacted in [`std::fmt::Debug`].

use std::collections::HashMap;
use std::env;
use std::fmt;

use thiserror::Error;

use crate::models::BURN_NIM_ADDRESS;
use crate::money::Micros;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ConfigError {
    #[error("missing required secret environment variable: {0}")]
    MissingSecret(&'static str),
    #[error("secret {0} is too short (minimum {1} bytes)")]
    WeakSecret(&'static str, usize),
    #[error("invalid value for {0}: {1}")]
    InvalidValue(&'static str, String),
    #[error("insecure configuration: {0}")]
    Insecure(String),
}

/// Runtime configuration for the `nimiqshop` Rust backend.
#[derive(Clone)]
pub struct AppConfig {
    pub listen_addr: String,
    pub static_dir: Option<String>,
    pub sqlite_path: String,
    pub sqlite_pool_size: u32,

    pub jwt_secret: String,
    pub jwt_expiry_mins: u64,
    pub allowed_origins: Vec<String>,
    pub frontend_url: String,
    pub site_host: String,

    pub max_request_body_bytes: usize,
    pub max_order_quantity: u32,

    pub daily_order_limit: u32,
    pub daily_spend_limit_usd: Micros,
    pub monthly_spend_limit_usd: Micros,
    pub daily_quote_attempt_limit: u32,

    pub supplier_order_limit_eur: f64,
    pub supplier_order_margin_pct: f64,
    pub supplier_daily_limit_eur: f64,
    pub supplier_monthly_limit_eur: f64,

    pub cr_base_url: String,
    pub cr_partner_id: String,
    pub cr_partner_key: Option<String>,
    pub cr_partner_key_backup: Option<String>,
    pub cr_webhook_key: Option<String>,
    pub public_webhook_base_url: Option<String>,
    pub cr_poll_secs: u64,
    pub cr_stale_secs: u64,

    pub test_mode: bool,
    pub allow_http_local: bool,
    pub allow_tunnel_origins: bool,

    pub admin_username: Option<String>,
    pub admin_password_hash: Option<String>,
    pub admin_totp_secret: Option<String>,
    pub admin_session_secret: Option<String>,
    pub admin_session_mins: u64,
    pub admin_cookie_secure: bool,

    pub session_cookie_secure: bool,
    pub session_cookie_same_site: String,
    pub session_cookie_domain: Option<String>,

    pub rate_limit_per_minute: u32,
    pub rate_limit_burst: u32,

    pub trust_proxy: bool,
    pub trusted_proxy_cidrs: Vec<String>,

    pub nimiq_rpc_url: Option<String>,
    pub nimiq_rpc_url2: Option<String>,
    pub cashback_enabled: bool,
    pub cashback_network: String,
    pub cashback_fee_luna: u64,
    pub burn_nim_address: String,

    pub pool_api_url: Option<String>,
    pub pool_validator_address: Option<String>,
    pub pool_stake_cache_ttl_secs: u64,
    pub pool_stake_timeout_secs: u64,
    pub pool_feed_poll_secs: u64,

    pub hsts: bool,
    pub hsts_preload: bool,
}

impl fmt::Debug for AppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppConfig")
            .field("listen_addr", &self.listen_addr)
            .field("sqlite_path", &self.sqlite_path)
            .field("sqlite_pool_size", &self.sqlite_pool_size)
            .field("jwt_secret", &"<redacted>")
            .field("jwt_expiry_mins", &self.jwt_expiry_mins)
            .field("site_host", &self.site_host)
            .field("test_mode", &self.test_mode)
            .field("allow_http_local", &self.allow_http_local)
            .field("cr_base_url", &self.cr_base_url)
            .field("cr_partner_key", &self.cr_partner_key.as_ref().map(|_| "<redacted>"))
            .field("admin_session_secret", &self.admin_session_secret.as_ref().map(|_| "<redacted>"))
            .field("cashback_enabled", &self.cashback_enabled)
            .finish_non_exhaustive()
    }
}

impl AppConfig {
    /// Loads and validates configuration from the current process environment.
    pub fn from_env() -> Result<Self, ConfigError> {
        let vars: HashMap<String, String> = env::vars().collect();
        Self::from_map(&vars)
    }

    /// Loads and validates configuration from an explicit key-value map (ideal for testing).
    pub fn from_map(vars: &HashMap<String, String>) -> Result<Self, ConfigError> {
        let get = |k: &str| -> Option<String> {
            vars.get(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };

        let test_mode = parse_bool(get("TEST_MODE"), false)?;
        let allow_http_local = parse_bool(get("ALLOW_HTTP_LOCAL"), false)?;
        let allow_tunnel_origins =
            parse_bool(get("ALLOW_TUNNEL_ORIGINS"), test_mode || allow_http_local)?;

        let jwt_secret = match get("JWT_SECRET") {
            Some(s) => s,
            None if test_mode => generate_ephemeral_test_secret(),
            None => return Err(ConfigError::MissingSecret("JWT_SECRET")),
        };

        let raw_listen = get("LISTEN_ADDR")
            .or_else(|| get("PORT").map(|p| format!("0.0.0.0:{p}")))
            .unwrap_or_else(|| "127.0.0.1:8080".to_string());
        let listen_addr = if raw_listen.starts_with(':') {
            format!("0.0.0.0{raw_listen}")
        } else {
            raw_listen
        };
        let static_dir = get("STATIC_DIR");
        let sqlite_path = get("SQLITE_PATH")
            .or_else(|| get("DB_PATH"))
            .or_else(|| {
                get("BADGER_DIR").map(|b| {
                    std::path::Path::new(&b)
                        .parent()
                        .unwrap_or_else(|| std::path::Path::new("/data"))
                        .join("nimiqshop.db")
                        .to_string_lossy()
                        .into_owned()
                })
            })
            .unwrap_or_else(|| "./data/nimiqshop.db".to_string());
        let sqlite_pool_size = parse_u32_bounded(
            "SQLITE_POOL_SIZE",
            get("SQLITE_POOL_SIZE"),
            8,
            1,
            64,
        )?;

        let jwt_expiry_mins = parse_u64_bounded(
            "JWT_EXPIRY_MINS",
            get("JWT_EXPIRY_MINS"),
            1440,
            5,
            43_200,
        )?;

        let frontend_url = get("FRONTEND_URL").unwrap_or_default();
        let allowed_origins = match get("ALLOWED_ORIGINS") {
            Some(raw) => raw
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            None if !frontend_url.is_empty() => vec![frontend_url.clone()],
            None => Vec::new(),
        };

        let site_host = get("SITE_HOST").unwrap_or_else(|| "shop.nimiqbase.com".to_string());

        let max_request_body_bytes = parse_usize_bounded(
            "MAX_REQUEST_BODY_BYTES",
            get("MAX_REQUEST_BODY_BYTES"),
            1_048_576,
            16_384,
            16_777_216,
        )?;
        let max_order_quantity = parse_u32_bounded(
            "MAX_ORDER_QUANTITY",
            get("MAX_ORDER_QUANTITY"),
            10,
            1,
            100,
        )?;

        let daily_order_limit = parse_u32_bounded(
            "DAILY_ORDER_LIMIT",
            get("DAILY_ORDER_LIMIT"),
            20,
            0,
            1_000,
        )?;
        let daily_spend_limit_usd = parse_usd_micros(
            "DAILY_SPEND_LIMIT_USD",
            get("DAILY_SPEND_LIMIT_USD"),
            Micros(500_000_000),
        )?;
        let monthly_spend_limit_usd = parse_usd_micros(
            "MONTHLY_SPEND_LIMIT_USD",
            get("MONTHLY_SPEND_LIMIT_USD"),
            Micros(1_000_000_000),
        )?;
        let daily_quote_attempt_limit = parse_u32_bounded(
            "DAILY_QUOTE_ATTEMPT_LIMIT",
            get("DAILY_QUOTE_ATTEMPT_LIMIT"),
            50,
            0,
            10_000,
        )?;

        let supplier_order_limit_eur = parse_f64_non_neg(
            "SUPPLIER_ORDER_LIMIT_EUR",
            get("SUPPLIER_ORDER_LIMIT_EUR"),
            100.0,
        )?;
        let supplier_order_margin_pct = parse_f64_non_neg(
            "SUPPLIER_ORDER_MARGIN_PCT",
            get("SUPPLIER_ORDER_MARGIN_PCT"),
            5.0,
        )?;
        let supplier_daily_limit_eur = parse_f64_non_neg(
            "SUPPLIER_DAILY_LIMIT_EUR",
            get("SUPPLIER_DAILY_LIMIT_EUR"),
            100.0,
        )?;
        let supplier_monthly_limit_eur = parse_f64_non_neg(
            "SUPPLIER_MONTHLY_LIMIT_EUR",
            get("SUPPLIER_MONTHLY_LIMIT_EUR"),
            300.0,
        )?;

        let cr_base_url = get("CRYPTOREFILLS_BASE_URL")
            .unwrap_or_else(|| "https://api.cryptorefills.com".to_string());
        let cr_partner_id = get("CRYPTOREFILLS_PARTNER_ID").unwrap_or_default();
        let cr_partner_key = get("CRYPTOREFILLS_PARTNER_KEY");
        let cr_partner_key_backup = get("CRYPTOREFILLS_PARTNER_KEY_BACKUP");
        let cr_webhook_key = get("CRYPTOREFILLS_WEBHOOK_KEY");
        let public_webhook_base_url = get("PUBLIC_WEBHOOK_BASE_URL");
        let cr_poll_secs = parse_u64_bounded("CR_POLL_SECS", get("CR_POLL_SECS"), 15, 5, 300)?;
        let cr_stale_secs = parse_u64_bounded("CR_STALE_SECS", get("CR_STALE_SECS"), 90, 30, 3600)?;

        let admin_username = get("ADMIN_USERNAME");
        let admin_password_hash = get("ADMIN_PASSWORD_HASH");
        let admin_totp_secret = get("ADMIN_TOTP_SECRET");
        let admin_session_secret = get("ADMIN_SESSION_SECRET");
        let admin_session_mins = parse_u64_bounded(
            "ADMIN_SESSION_MINS",
            get("ADMIN_SESSION_MINS"),
            480,
            15,
            10_080,
        )?;
        let admin_cookie_secure = parse_bool(get("ADMIN_COOKIE_SECURE"), !allow_http_local)?;

        let session_cookie_secure = parse_bool(get("SESSION_COOKIE_SECURE"), !allow_http_local)?;
        let session_cookie_same_site = get("SESSION_COOKIE_SAME_SITE")
            .unwrap_or_else(|| "lax".to_string())
            .to_ascii_lowercase();
        let session_cookie_domain = get("SESSION_COOKIE_DOMAIN");

        let rate_limit_per_minute = parse_u32_bounded(
            "RATE_LIMIT_PER_MINUTE",
            get("RATE_LIMIT_PER_MINUTE"),
            120,
            1,
            100_000,
        )?;
        let rate_limit_burst = parse_u32_bounded(
            "RATE_LIMIT_BURST",
            get("RATE_LIMIT_BURST"),
            40,
            1,
            100_000,
        )?;

        let trust_proxy = parse_bool(get("TRUST_PROXY"), false)?;
        let trusted_proxy_cidrs = get("TRUSTED_PROXY_CIDRS")
            .map(|raw| {
                raw.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let nimiq_rpc_url = get("NIMIQ_RPC_URL");
        let nimiq_rpc_url2 = get("NIMIQ_RPC_URL2");
        let cashback_enabled = parse_bool(get("CASHBACK_ENABLED"), false)?;
        let cashback_network = get("CASHBACK_NETWORK").unwrap_or_else(|| "main".to_string());
        let cashback_fee_luna =
            parse_u64_bounded("CASHBACK_FEE_LUNA", get("CASHBACK_FEE_LUNA"), 0, 0, 100_000)?;
        let burn_nim_address =
            get("BURN_NIM_ADDRESS").unwrap_or_else(|| BURN_NIM_ADDRESS.to_string());

        let pool_api_url = get("POOL_API_URL");
        let pool_validator_address = get("POOL_VALIDATOR_ADDRESS");
        let pool_stake_cache_ttl_secs = parse_u64_bounded(
            "POOL_STAKE_CACHE_TTL",
            get("POOL_STAKE_CACHE_TTL"),
            60,
            5,
            3600,
        )?;
        let pool_stake_timeout_secs = parse_u64_bounded(
            "POOL_STAKE_TIMEOUT",
            get("POOL_STAKE_TIMEOUT"),
            5,
            1,
            60,
        )?;
        let pool_feed_poll_secs = parse_u64_bounded(
            "POOL_FEED_POLL_SECONDS",
            get("POOL_FEED_POLL_SECONDS"),
            30,
            5,
            3600,
        )?;

        let hsts = parse_bool(get("HSTS"), !allow_http_local)?;
        let hsts_preload = parse_bool(get("HSTS_PRELOAD"), false)?;

        let cfg = Self {
            listen_addr,
            static_dir,
            sqlite_path,
            sqlite_pool_size,
            jwt_secret,
            jwt_expiry_mins,
            allowed_origins,
            frontend_url,
            site_host,
            max_request_body_bytes,
            max_order_quantity,
            daily_order_limit,
            daily_spend_limit_usd,
            monthly_spend_limit_usd,
            daily_quote_attempt_limit,
            supplier_order_limit_eur,
            supplier_order_margin_pct,
            supplier_daily_limit_eur,
            supplier_monthly_limit_eur,
            cr_base_url,
            cr_partner_id,
            cr_partner_key,
            cr_partner_key_backup,
            cr_webhook_key,
            public_webhook_base_url,
            cr_poll_secs,
            cr_stale_secs,
            test_mode,
            allow_http_local,
            allow_tunnel_origins,
            admin_username,
            admin_password_hash,
            admin_totp_secret,
            admin_session_secret,
            admin_session_mins,
            admin_cookie_secure,
            session_cookie_secure,
            session_cookie_same_site,
            session_cookie_domain,
            rate_limit_per_minute,
            rate_limit_burst,
            trust_proxy,
            trusted_proxy_cidrs,
            nimiq_rpc_url,
            nimiq_rpc_url2,
            cashback_enabled,
            cashback_network,
            cashback_fee_luna,
            burn_nim_address,
            pool_api_url,
            pool_validator_address,
            pool_stake_cache_ttl_secs,
            pool_stake_timeout_secs,
            pool_feed_poll_secs,
            hsts,
            hsts_preload,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validates security invariants and parameter bounds.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.jwt_secret.len() < 32 {
            return Err(ConfigError::WeakSecret("JWT_SECRET", 32));
        }
        if let Some(ref s) = self.admin_session_secret {
            if s.len() < 32 {
                return Err(ConfigError::WeakSecret("ADMIN_SESSION_SECRET", 32));
            }
        }
        if !matches!(
            self.session_cookie_same_site.as_str(),
            "lax" | "strict" | "none"
        ) {
            return Err(ConfigError::InvalidValue(
                "SESSION_COOKIE_SAME_SITE",
                "must be lax, strict, or none".to_string(),
            ));
        }
        if self.session_cookie_same_site == "none" && !self.session_cookie_secure {
            return Err(ConfigError::Insecure(
                "SESSION_COOKIE_SAME_SITE=none requires SESSION_COOKIE_SECURE=true".to_string(),
            ));
        }
        validate_url_scheme("CRYPTOREFILLS_BASE_URL", &self.cr_base_url, self.allow_http_local)?;
        if let Some(ref u) = self.nimiq_rpc_url {
            validate_url_scheme("NIMIQ_RPC_URL", u, self.allow_http_local)?;
        }
        if let Some(ref u) = self.pool_api_url {
            validate_url_scheme("POOL_API_URL", u, self.allow_http_local)?;
        }
        if !self.test_mode && !self.allow_http_local && self.allow_tunnel_origins {
            return Err(ConfigError::Insecure(
                "ALLOW_TUNNEL_ORIGINS cannot be enabled in production".to_string(),
            ));
        }
        Ok(())
    }
}

fn generate_ephemeral_test_secret() -> String {
    use std::collections::hash_map::RandomState;
    use std::fmt::Write as _;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(1);

    let mut bytes = [0u8; 32];
    #[cfg(unix)]
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes))
        .is_ok();
    #[cfg(not(unix))]
    let filled = false;

    if !filled {
        let now_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        for (chunk_idx, chunk) in bytes.chunks_exact_mut(8).enumerate() {
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let mut hasher = RandomState::new().build_hasher();
            hasher.write_u128(now_nanos);
            hasher.write_u32(pid);
            hasher.write_u64(seq);
            hasher.write_usize(chunk_idx);
            chunk.copy_from_slice(&hasher.finish().to_le_bytes());
        }
    }

    let mut hex = String::with_capacity(64);
    for b in bytes {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn validate_url_scheme(
    name: &'static str,
    url: &str,
    allow_http_local: bool,
) -> Result<(), ConfigError> {
    if url.starts_with("https://") {
        return Ok(());
    }
    if allow_http_local
        && (url.starts_with("http://127.0.0.1")
            || url.starts_with("http://localhost")
            || url.starts_with("http://[::1]"))
    {
        return Ok(());
    }
    Err(ConfigError::InvalidValue(
        name,
        "must use https:// (plain http:// is only allowed on loopback with ALLOW_HTTP_LOCAL=true)"
            .to_string(),
    ))
}

fn parse_bool(raw: Option<String>, default: bool) -> Result<bool, ConfigError> {
    match raw {
        None => Ok(default),
        Some(v) => match v.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            _ => Err(ConfigError::InvalidValue("BOOL", v)),
        },
    }
}

fn parse_u32_bounded(
    name: &'static str,
    raw: Option<String>,
    default: u32,
    min: u32,
    max: u32,
) -> Result<u32, ConfigError> {
    let val = match raw {
        None => default,
        Some(v) => v
            .parse::<u32>()
            .map_err(|_| ConfigError::InvalidValue(name, v))?,
    };
    if val < min || val > max {
        return Err(ConfigError::InvalidValue(
            name,
            format!("must be within {min}..={max}, got {val}"),
        ));
    }
    Ok(val)
}

fn parse_u64_bounded(
    name: &'static str,
    raw: Option<String>,
    default: u64,
    min: u64,
    max: u64,
) -> Result<u64, ConfigError> {
    let val = match raw {
        None => default,
        Some(v) => v
            .parse::<u64>()
            .map_err(|_| ConfigError::InvalidValue(name, v))?,
    };
    if val < min || val > max {
        return Err(ConfigError::InvalidValue(
            name,
            format!("must be within {min}..={max}, got {val}"),
        ));
    }
    Ok(val)
}

fn parse_usize_bounded(
    name: &'static str,
    raw: Option<String>,
    default: usize,
    min: usize,
    max: usize,
) -> Result<usize, ConfigError> {
    let val = match raw {
        None => default,
        Some(v) => v
            .parse::<usize>()
            .map_err(|_| ConfigError::InvalidValue(name, v))?,
    };
    if val < min || val > max {
        return Err(ConfigError::InvalidValue(
            name,
            format!("must be within {min}..={max}, got {val}"),
        ));
    }
    Ok(val)
}

fn parse_usd_micros(
    name: &'static str,
    raw: Option<String>,
    default: Micros,
) -> Result<Micros, ConfigError> {
    match raw {
        None => Ok(default),
        Some(v) => {
            let m = Micros::parse(&v)
                .map_err(|e| ConfigError::InvalidValue(name, e.to_string()))?;
            if m.is_negative() {
                return Err(ConfigError::InvalidValue(name, "must be >= 0".to_string()));
            }
            Ok(m)
        }
    }
}

fn parse_f64_non_neg(
    name: &'static str,
    raw: Option<String>,
    default: f64,
) -> Result<f64, ConfigError> {
    match raw {
        None => Ok(default),
        Some(v) => {
            let parsed = v
                .parse::<f64>()
                .map_err(|_| ConfigError::InvalidValue(name, v.clone()))?;
            if !parsed.is_finite() || parsed < 0.0 {
                return Err(ConfigError::InvalidValue(name, v));
            }
            Ok(parsed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_jwt_secret_rejected_in_prod() {
        let vars = HashMap::new();
        assert_eq!(
            AppConfig::from_map(&vars).unwrap_err(),
            ConfigError::MissingSecret("JWT_SECRET")
        );
    }

    #[test]
    fn weak_jwt_secret_rejected() {
        let mut vars = HashMap::new();
        vars.insert("JWT_SECRET".to_string(), "short".to_string());
        assert_eq!(
            AppConfig::from_map(&vars).unwrap_err(),
            ConfigError::WeakSecret("JWT_SECRET", 32)
        );
    }

    #[test]
    fn valid_prod_config_and_debug_redaction() {
        let mut vars = HashMap::new();
        vars.insert(
            "JWT_SECRET".to_string(),
            "0123456789abcdef0123456789abcdef_secret".to_string(),
        );
        vars.insert("DAILY_SPEND_LIMIT_USD".to_string(), "500.00".to_string());
        let cfg = AppConfig::from_map(&vars).unwrap();
        assert_eq!(cfg.daily_spend_limit_usd, Micros(500_000_000));
        assert!(cfg.session_cookie_secure);
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("0123456789abcdef_secret"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn test_mode_generates_distinct_ephemeral_jwt_secrets() {
        let mut vars = HashMap::new();
        vars.insert("TEST_MODE".to_string(), "true".to_string());
        let cfg1 = AppConfig::from_map(&vars).unwrap();
        let cfg2 = AppConfig::from_map(&vars).unwrap();
        assert!(cfg1.jwt_secret.len() >= 32);
        assert!(cfg2.jwt_secret.len() >= 32);
        assert_ne!(cfg1.jwt_secret, cfg2.jwt_secret);
    }

    #[test]
    fn samesite_none_without_secure_rejected() {
        let mut vars = HashMap::new();
        vars.insert("TEST_MODE".to_string(), "true".to_string());
        vars.insert("SESSION_COOKIE_SAME_SITE".to_string(), "none".to_string());
        vars.insert("SESSION_COOKIE_SECURE".to_string(), "false".to_string());
        assert!(matches!(
            AppConfig::from_map(&vars),
            Err(ConfigError::Insecure(_))
        ));
    }
}
