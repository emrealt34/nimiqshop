use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use auth_security::{
    ChallengeConfig, ChallengeStore, CloudflareTunnelConfig, JwtConfig, JwtService, ProxyPolicy,
    RateLimiterConfig, TieredRateLimiter,
};
use catalog_market::{CatalogEngine, GeoPolicy, GeoService, MarketEngine};
use commerce_orders::{LimitConfig, LimitGuard, WebhookVerifier};
use community_admin::presence::{PresenceConfig, PresenceTracker};
use core_domain::{AppConfig, Micros};
use dashmap::DashMap;
use storage::Storage;

pub struct CachedPayload {
    pub body: Arc<serde_json::Value>,
    pub expires_at: Instant,
}

pub struct AppState {
    pub config: AppConfig,
    pub storage: Storage,
    pub user_jwt: JwtService,
    pub admin_jwt: JwtService,
    pub challenges: ChallengeStore,
    pub rate_limiter: TieredRateLimiter,
    pub cloudflare_tunnel: CloudflareTunnelConfig,
    pub proxy_policy: ProxyPolicy,
    pub catalog: CatalogEngine,
    pub market: MarketEngine,
    pub geo: GeoService,
    pub limit_guard: LimitGuard,
    pub webhook_verifier: WebhookVerifier,
    pub presence: PresenceTracker,
    /// Tracks last used TOTP time-step per admin username (bounded, atomic).
    pub totp_used_steps: DashMap<String, i64>,
    /// Bounded webhook replay deduplication cache (MED-03).
    pub seen_webhooks: DashMap<String, Instant>,
    /// Bounded lock-free response cache for hot read endpoints.
    pub hot_cache: DashMap<String, CachedPayload>,
    pub margin_pct: ArcSwap<f64>,
    pub cashback_bps: ArcSwap<u32>,
    pub rating_comments_enabled: ArcSwap<bool>,
    pub started_at: Instant,
}

impl AppState {
    pub fn new(config: AppConfig, storage: Storage, catalog_dir: Option<&Path>) -> Arc<Self> {
        let mut user_jwt_cfg = JwtConfig::new(
            config.jwt_secret.clone(),
            "nimiqshop-api",
            "nimiqshop-user",
        );
        user_jwt_cfg.default_ttl =
            Duration::from_secs(config.jwt_expiry_mins.saturating_mul(60).max(300));
        let user_jwt = JwtService::new(user_jwt_cfg).expect("valid user JWT config");

        let admin_secret = config
            .admin_session_secret
            .clone()
            .filter(|s| s.len() >= 32)
            .unwrap_or_else(|| format!("admin-domain-sep::{}", config.jwt_secret));
        let mut admin_jwt_cfg = JwtConfig::new(
            admin_secret,
            "nimiqshop-admin-api",
            "nimiqshop-admin",
        );
        admin_jwt_cfg.default_ttl =
            Duration::from_secs(config.admin_session_mins.saturating_mul(60).max(300));
        let admin_jwt = JwtService::new(admin_jwt_cfg).expect("valid admin JWT config");

        let challenges = ChallengeStore::new(ChallengeConfig {
            default_ttl: Duration::from_secs(300),
            max_entries: 25_000,
            nonce_bytes: 24,
            evict_oldest_when_full: true,
        });

        let rate_limiter = TieredRateLimiter::new(RateLimiterConfig::default());

        let cloudflare_tunnel = CloudflareTunnelConfig::from_env()
            .unwrap_or_else(|_| CloudflareTunnelConfig::default());

        let proxy_policy = ProxyPolicy::default();

        let catalog = match catalog_dir {
            Some(dir) if dir.is_dir() => {
                CatalogEngine::load_from_dir(dir).unwrap_or_else(|_| CatalogEngine::new_with_seed())
            }
            _ => CatalogEngine::new_with_seed(),
        };

        let market = MarketEngine::new_with_seed();
        let geo = GeoService::new(GeoPolicy::default());

        let limit_guard = LimitGuard::new(LimitConfig {
            daily_order_limit: config.daily_order_limit as usize,
            daily_spend_limit: commerce_orders::Micros(config.daily_spend_limit_usd.raw()),
            monthly_spend_limit: commerce_orders::Micros(config.monthly_spend_limit_usd.raw()),
            email_per_order_limit: commerce_orders::Micros::from_usd(150).unwrap(),
            email_daily_limit: commerce_orders::Micros(config.daily_spend_limit_usd.raw()),
            email_monthly_limit: commerce_orders::Micros(config.monthly_spend_limit_usd.raw()),
            max_batch_items: 20,
            max_batch_units: (config.max_order_quantity.max(10)) as usize,
        });

        let webhook_verifier = WebhookVerifier::production(
            config.cr_webhook_key.as_deref().unwrap_or(""),
        );

        let presence = PresenceTracker::with_config(PresenceConfig {
            ttl: Duration::from_secs(90),
            max_capacity: 50_000,
            sweep_interval: Duration::from_secs(30),
        });

        let margin_pct = ArcSwap::from_pointee(config.supplier_order_margin_pct);

        Arc::new(Self {
            config,
            storage,
            user_jwt,
            admin_jwt,
            challenges,
            rate_limiter,
            cloudflare_tunnel,
            proxy_policy,
            catalog,
            market,
            geo,
            limit_guard,
            webhook_verifier,
            presence,
            totp_used_steps: DashMap::new(),
            seen_webhooks: DashMap::new(),
            hot_cache: DashMap::new(),
            margin_pct,
            cashback_bps: ArcSwap::from_pointee(200),
            rating_comments_enabled: ArcSwap::from_pointee(true),
            started_at: Instant::now(),
        })
    }

    pub fn cache_get(&self, key: &str) -> Option<Arc<serde_json::Value>> {
        let now = Instant::now();
        if let Some(entry) = self.hot_cache.get(key) {
            if entry.expires_at > now {
                return Some(Arc::clone(&entry.body));
            }
        }
        None
    }

    pub fn cache_set(&self, key: String, val: serde_json::Value, ttl: Duration) {
        if self.hot_cache.len() > 2_048 {
            let now = Instant::now();
            self.hot_cache.retain(|_, v| v.expires_at > now);
            if self.hot_cache.len() > 2_048 {
                self.hot_cache.clear();
            }
        }
        self.hot_cache.insert(
            key,
            CachedPayload {
                body: Arc::new(val),
                expires_at: Instant::now() + ttl,
            },
        );
    }

    pub fn cache_invalidate_prefix(&self, prefix: &str) {
        self.hot_cache.retain(|k, _| !k.starts_with(prefix));
    }

    pub fn limit_policy(&self) -> storage::LimitPolicy {
        storage::LimitPolicy {
            max_daily_orders: self.config.daily_order_limit,
            max_daily_spend_usd: self.config.daily_spend_limit_usd,
            max_monthly_spend_usd: self.config.monthly_spend_limit_usd,
            max_daily_quote_attempts: self.config.daily_quote_attempt_limit,
        }
    }

    /// LOW-03 & CRIT-02 remediation: strict operational allowlist only (never dumps arbitrary host env vars).
    pub fn safe_env_list(&self) -> Vec<community_admin::admin::EnvVarEntry> {
        const ALLOWLIST: &[&str] = &[
            "LISTEN_ADDR",
            "SITE_HOST",
            "FRONTEND_URL",
            "TEST_MODE",
            "CLOUDFLARE_TUNNEL_ONLY",
            "DAILY_ORDER_LIMIT",
            "DAILY_SPEND_LIMIT_USD",
            "MONTHLY_SPEND_LIMIT_USD",
            "SUPPLIER_ORDER_MARGIN_PCT",
            "CASHBACK_ENABLED",
            "SQLITE_POOL_SIZE",
        ];
        let mut pairs: Vec<(String, String, community_admin::admin::EnvSource)> = Vec::new();
        for key in ALLOWLIST {
            if let Ok(val) = std::env::var(key) {
                pairs.push(((*key).to_string(), val, community_admin::admin::EnvSource::Host));
            }
        }
        community_admin::admin::filter_env_vars(
            pairs.iter().map(|(k, v, s)| (k.as_str(), v.as_str(), *s)),
            &[],
        )
    }

    pub fn peer_ip_fallback(addr: Option<SocketAddr>) -> String {
        addr.map(|a| a.ip().to_string())
            .unwrap_or_else(|| "127.0.0.1".into())
    }

    pub fn default_micros(usd: f64) -> Micros {
        Micros::from_f64_rounded(usd).unwrap_or(Micros::ZERO)
    }
}
