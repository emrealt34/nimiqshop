pub mod admin;
pub mod auth;
pub mod catalog;
pub mod commerce;
pub mod community;

use std::net::SocketAddr;
use std::sync::Arc;

use auth_security::{
    cloudflare_tunnel_middleware, private_no_store_middleware, security_headers_middleware,
    RateLimitTier, SecurityHeadersConfig, VerifiedTunnelClient,
};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderValue, Method};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::Router;
use core_domain::AppError;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::limit::RequestBodyLimitLayer;

use crate::state::AppState;

/// HIGH-01 remediation: lock-free DashMap tiered rate-limiter middleware wired on all routes.
async fn rate_limit_middleware(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path();
    let tier = if path.starts_with("/api/auth/") || path.starts_with("/api/admin/auth/") {
        RateLimitTier::Login
    } else if path.starts_with("/api/quotes") || path.starts_with("/api/test/buy") {
        RateLimitTier::Checkout
    } else if path.starts_with("/api/webhooks/") {
        RateLimitTier::Webhook
    } else if path.starts_with("/api/support/") {
        RateLimitTier::Support
    } else if path.starts_with("/api/presence") {
        RateLimitTier::Presence
    } else if path.starts_with("/api/poolstake/") {
        RateLimitTier::Pool
    } else if matches!(*req.method(), Method::POST | Method::PUT | Method::DELETE) {
        RateLimitTier::Write
    } else {
        RateLimitTier::Refresh
    };

    let client_ip = req
        .extensions()
        .get::<VerifiedTunnelClient>()
        .map(|c| c.ip)
        .or_else(|| {
            req.extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ci| ci.0.ip())
        })
        .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));

    // Skip rate-limiting on localhost in explicit TEST_MODE stress runs when disabled via env
    let bypass_for_bench = state.config.test_mode
        && std::env::var("DISABLE_RATE_LIMIT_FOR_BENCH")
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false);

    if !bypass_for_bench {
        if let auth_security::RateLimitDecision::Limited { retry_after_secs, .. } =
            state.rate_limiter.check_tier(tier, &client_ip.to_string())
        {
            return AppError::RateLimited {
                message: "too many requests, please slow down".into(),
                retry_after_secs: Some(retry_after_secs.max(1)),
            }
            .into_response();
        }
    }

    next.run(req).await
}

pub fn build_router(state: Arc<AppState>) -> Router {
    let max_body = state.config.max_request_body_bytes.clamp(16_384, 1_048_576);

    let mut allowed: Vec<HeaderValue> = state
        .config
        .allowed_origins
        .iter()
        .filter_map(|o| HeaderValue::from_str(o).ok())
        .collect();
    if let Ok(front) = HeaderValue::from_str(&state.config.frontend_url) {
        allowed.push(front);
    }
    if state.config.allow_http_local {
        for local in [
            "http://localhost:4321",
            "http://127.0.0.1:4321",
            "http://localhost:3000",
        ] {
            if let Ok(hv) = HeaderValue::from_str(local) {
                allowed.push(hv);
            }
        }
    }

    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::list(allowed))
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            axum::http::header::CONTENT_TYPE,
            axum::http::header::AUTHORIZATION,
            axum::http::header::HeaderName::from_static("x-idempotency-key"),
        ])
        .allow_credentials(true);

    let sec_cfg = SecurityHeadersConfig::default();
    let cf_cfg = state.cloudflare_tunnel.clone();

    let private_routes = Router::new()
        .route("/api/auth/session", get(auth::auth_session))
        .route("/api/auth/logout", post(auth::auth_logout))
        .route("/api/admin/auth/logout", post(auth::admin_logout))
        .route("/api/admin/auth/me", get(auth::admin_me))
        .route("/api/quotes", post(commerce::create_quote).get(commerce::list_user_quotes))
        .route("/api/quotes/batch", post(commerce::create_quote_batch))
        .route("/api/quotes/{id}", get(commerce::get_user_quote))
        .route("/api/quotes/{id}/refresh", post(commerce::refresh_quote))
        .route("/api/quotes/{id}/payment-launch", post(commerce::payment_launch))
        .route("/api/quotes/{id}/lightning-proof", post(commerce::lightning_proof))
        .route("/api/quotes/{id}/test-pay", post(commerce::user_test_pay))
        .route(
            "/api/quotes/{id}/rating/intent",
            post(community::rating_intent_quote).delete(community::cancel_rating_intent_quote),
        )
        .route("/api/quotes/{id}/rate", post(community::rate_quote))
        .route("/api/orders", get(commerce::list_orders))
        .route("/api/orders/{id}", get(commerce::get_order))
        .route("/api/orders/{id}/refresh", post(commerce::refresh_order))
        .route("/api/orders/{id}/support", get(commerce::get_order_support))
        .route(
            "/api/orders/{id}/rating/intent",
            post(community::rating_intent_order).delete(community::cancel_rating_intent_order),
        )
        .route("/api/orders/{id}/rate", post(community::rate_order))
        .route("/api/test/buy", post(commerce::test_buy))
        .route("/api/account/limits", get(commerce::get_account_limits))
        .route("/api/cashback/me", get(community::cashback_me))
        .route("/api/poolstake/me", get(community::poolstake_me))
        .route("/api/poolstake/position", get(community::stake_position))
        .route("/api/poolstake/position/refresh", post(community::stake_position))
        .route("/api/wallet/balance", get(community::wallet_balance))
        .route("/api/quiz", get(community::list_quizzes))
        .route("/api/quiz/{id}", get(community::get_quiz))
        .route(
            "/api/support/tickets",
            post(community::create_support_ticket).get(community::list_support_tickets),
        )
        .route("/api/support/tickets/{id}", get(community::get_support_ticket))
        .route(
            "/api/support/tickets/{id}/messages",
            post(community::add_support_message),
        )
        .route(
            "/api/account/notifications",
            get(community::get_notification_prefs).put(community::set_notification_prefs),
        )
        // Admin Console
        .route("/api/admin/dashboard", get(admin::admin_dashboard))
        .route("/api/admin/env", get(admin::admin_list_env))
        .route("/api/admin/settings/margin", post(admin::admin_update_margin))
        .route(
            "/api/admin/settings/cashback",
            get(admin::admin_get_cashback).post(admin::admin_update_cashback),
        )
        .route("/api/admin/audit", get(admin::admin_list_audit))
        .route("/api/admin/ratings", get(admin::admin_list_ratings))
        .route("/api/admin/ratings/comments", post(admin::admin_set_rating_comments))
        .route(
            "/api/admin/catalog-rules",
            get(admin::admin_get_catalog_rules).put(admin::admin_update_catalog_rules),
        )
        .route("/api/admin/reset/preview", get(admin::admin_reset_preview))
        .route("/api/admin/reset", post(admin::admin_reset))
        .route("/api/admin/test-accounts", get(admin::admin_list_test_accounts))
        .route("/api/admin/test-accounts/{address}", delete(admin::admin_stub_id))
        .layer(middleware::from_fn(private_no_store_middleware));

    Router::new()
        .route("/api/health", get(catalog::health))
        .route("/api/auth/challenge", post(auth::auth_challenge))
        .route("/api/auth/hub-login", post(auth::hub_login))
        .route("/api/admin/auth/bootstrap", post(auth::admin_bootstrap))
        .route("/api/admin/auth/login", post(auth::admin_login))
        // Public Catalog & Market
        .route("/api/catalog/brands", get(catalog::list_brands))
        .route("/api/catalog/limits", get(catalog::catalog_limits))
        .route("/api/catalog/unavailable", get(catalog::unavailable_families))
        .route("/api/catalog/products", get(catalog::get_family))
        .route("/api/catalog/products/{productId}", get(catalog::get_product))
        .route("/api/catalog/price", get(catalog::product_price))
        .route("/api/catalog/payment-vias", get(catalog::payment_vias))
        .route("/api/catalog/search", get(catalog::search_products))
        .route("/api/catalog/check-phone", get(catalog::check_phone))
        .route("/api/market/nim-rate", get(catalog::nim_rate))
        .route("/api/market/fx", get(catalog::fx_rates))
        .route("/api/geo", get(catalog::geo_info))
        .route("/api/site", get(catalog::public_site))
        .route("/api/site-config", get(catalog::site_config))
        .route("/api/track/{id}", get(commerce::track_status))
        .route("/api/webhooks/cryptorefills", post(commerce::cryptorefills_webhook))
        .route("/api/activity", get(community::list_activity))
        .route("/api/ratings/summary", get(community::rating_summary))
        .route("/api/ratings/config", get(community::rating_config))
        .route("/api/ratings/comments", get(community::rating_comments))
        .route("/api/cashback/rate", get(community::public_cashback_rate))
        .route("/api/cashback/leaderboard", get(community::cashback_leaderboard))
        .route("/api/cashback/code", get(community::public_cashback_code))
        .route("/api/poolstake/validator", get(community::validator_info))
        .route("/api/presence", post(community::presence_heartbeat))
        .route("/api/wallet/stake", get(community::public_wallet_stake))
        .merge(private_routes)
        .layer(middleware::from_fn_with_state(state.clone(), rate_limit_middleware))
        .layer(middleware::from_fn_with_state(cf_cfg, cloudflare_tunnel_middleware))
        .layer(middleware::from_fn_with_state(sec_cfg, security_headers_middleware))
        .layer(RequestBodyLimitLayer::new(max_body))
        .layer(CompressionLayer::new())
        .layer(cors)
        .with_state(state)
}
