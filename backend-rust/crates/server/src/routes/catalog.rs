use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::Json;
use catalog_market::GeoRequestHeaders;
use core_domain::{AppError, AppResult};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::state::AppState;

#[derive(Debug, Deserialize, Default)]
pub struct CountryKindQuery {
    pub country: Option<String>,
    pub kind: Option<String>,
}

pub async fn list_brands(
    State(state): State<Arc<AppState>>,
    Query(q): Query<CountryKindQuery>,
) -> AppResult<Json<Value>> {
    if let Some(ref kind) = q.kind {
        let res = state
            .catalog
            .list_brands_by_kind(q.country.as_deref(), kind, &state.market)
            .map_err(|e| AppError::BadRequest(e.to_string()))?;
        Ok(Json(serde_json::to_value(res).unwrap_or_else(|_| json!({}))))
    } else {
        let res = state
            .catalog
            .list_brands(q.country.as_deref(), &state.market)
            .map_err(|e| AppError::BadRequest(e.to_string()))?;
        Ok(Json(serde_json::to_value(res).unwrap_or_else(|_| json!({}))))
    }
}

pub async fn catalog_limits(State(state): State<Arc<AppState>>) -> AppResult<Json<Value>> {
    let res = state.catalog.catalog_limits(&state.market);
    Ok(Json(serde_json::to_value(res).unwrap_or_else(|_| json!({}))))
}

pub async fn unavailable_families(
    State(state): State<Arc<AppState>>,
    Query(q): Query<CountryKindQuery>,
) -> AppResult<Json<Value>> {
    let cc = q.country.as_deref().unwrap_or("US");
    let res = state
        .catalog
        .unavailable_families(cc)
        .map_err(|e| AppError::BadRequest(e.to_string()))?;
    Ok(Json(serde_json::to_value(res).unwrap_or_else(|_| json!({}))))
}

#[derive(Debug, Deserialize, Default)]
pub struct FamilyQuery {
    pub family: Option<String>,
    pub product: Option<String>,
    pub country: Option<String>,
}

pub async fn get_family(
    State(state): State<Arc<AppState>>,
    Query(q): Query<FamilyQuery>,
) -> AppResult<Json<Value>> {
    let name = q
        .family
        .as_deref()
        .or(q.product.as_deref())
        .unwrap_or("Amazon");
    let cc = q.country.as_deref().unwrap_or("US");
    let res = state
        .catalog
        .get_products(name, cc, &state.market)
        .map_err(|e| AppError::NotFound(e.to_string()))?;
    Ok(Json(serde_json::to_value(res).unwrap_or_else(|_| json!([]))))
}

pub async fn get_product(
    State(state): State<Arc<AppState>>,
    Path(product_id): Path<String>,
    Query(q): Query<FamilyQuery>,
) -> AppResult<Json<Value>> {
    let cc = q.country.as_deref().unwrap_or("US");
    let res = state
        .catalog
        .get_products(&product_id, cc, &state.market)
        .map_err(|e| AppError::NotFound(e.to_string()))?;
    Ok(Json(serde_json::to_value(res).unwrap_or_else(|_| json!([]))))
}

#[derive(Debug, Deserialize)]
pub struct PriceQuery {
    #[serde(default = "default_product")]
    pub product: String,
    #[serde(default = "default_country")]
    pub country: String,
    #[serde(default = "default_value")]
    pub value: f64,
    #[serde(default = "default_currency")]
    pub currency: String,
}

fn default_product() -> String {
    "Steam".into()
}
fn default_country() -> String {
    "US".into()
}
fn default_value() -> f64 {
    25.0
}
fn default_currency() -> String {
    "USD".into()
}

pub async fn product_price(
    State(state): State<Arc<AppState>>,
    Query(q): Query<PriceQuery>,
) -> AppResult<Json<Value>> {
    let margin = **state.margin_pct.load();
    let calc = state
        .market
        .compute_quote_price(
            &q.product,
            &q.country,
            q.value,
            &q.currency,
            Some(margin),
            state.config.test_mode,
        )
        .map_err(|e| AppError::BadRequest(e.to_string()))?;
    Ok(Json(serde_json::to_value(calc).unwrap_or_else(|_| json!({}))))
}

pub async fn payment_vias() -> AppResult<Json<Value>> {
    Ok(Json(json!({
        "vias": [
            { "id": "nim", "coin": "NIM", "network": "NIM", "enabled": true },
            { "id": "btc_lightning", "coin": "BTC", "network": "LN", "enabled": true }
        ]
    })))
}

#[derive(Debug, Deserialize, Default)]
pub struct SearchQuery {
    pub q: Option<String>,
    pub country: Option<String>,
}

pub async fn search_products(
    State(state): State<Arc<AppState>>,
    Query(q): Query<SearchQuery>,
) -> AppResult<Json<Value>> {
    let term = q.q.as_deref().unwrap_or("");
    let hits = state
        .catalog
        .search(term, q.country.as_deref())
        .map_err(|e| AppError::BadRequest(e.to_string()))?;
    Ok(Json(json!({
        "query": term,
        "count": hits.len(),
        "results": hits
    })))
}

#[derive(Debug, Deserialize)]
pub struct CheckPhoneQuery {
    pub phone: String,
    pub country: Option<String>,
}

pub async fn check_phone(
    State(state): State<Arc<AppState>>,
    Query(q): Query<CheckPhoneQuery>,
) -> AppResult<Json<Value>> {
    let res = state
        .catalog
        .check_phone(&q.phone, q.country.as_deref(), &state.market)
        .map_err(|e| AppError::BadRequest(e.to_string()))?;
    Ok(Json(serde_json::to_value(res).unwrap_or_else(|_| json!({}))))
}

pub async fn nim_rate(State(state): State<Arc<AppState>>) -> AppResult<Json<Value>> {
    let res = state
        .market
        .nim_rate_response()
        .map_err(|e| AppError::ServiceUnavailable(e.to_string()))?;
    Ok(Json(serde_json::to_value(res).unwrap_or_else(|_| json!({}))))
}

pub async fn fx_rates(State(state): State<Arc<AppState>>) -> AppResult<Json<Value>> {
    let res = state.market.fx_rates_response();
    Ok(Json(serde_json::to_value(res).unwrap_or_else(|_| json!({}))))
}

pub async fn geo_info(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    let cf_country = headers.get("cf-ipcountry").and_then(|v| v.to_str().ok());
    let cf_ray = headers.get("cf-ray").and_then(|v| v.to_str().ok());
    let req_hdrs = GeoRequestHeaders {
        cf_ipcountry: cf_country,
        cf_ray,
        ..Default::default()
    };
    let res = state
        .geo
        .resolve(IpAddr::V4(Ipv4Addr::LOCALHOST), &req_hdrs)
        .map_err(|e| AppError::BadRequest(e.to_string()))?;
    Ok(Json(serde_json::to_value(res).unwrap_or_else(|_| json!({}))))
}

pub async fn public_site(State(state): State<Arc<AppState>>) -> AppResult<Json<Value>> {
    let res = state.catalog.site();
    Ok(Json(serde_json::to_value(res).unwrap_or_else(|_| json!({}))))
}

pub async fn site_config(State(state): State<Arc<AppState>>) -> AppResult<Json<Value>> {
    let res = state.catalog.site_config();
    Ok(Json(serde_json::to_value(res).unwrap_or_else(|_| json!({}))))
}

/// MED-01 remediation: ultra-fast, zero-STW health endpoint that does not leak internal memory posture.
pub async fn health(State(state): State<Arc<AppState>>) -> Json<Value> {
    let commit = std::env::var("RAILWAY_GIT_COMMIT_SHA")
        .ok()
        .map(|s| s.chars().take(12).collect::<String>())
        .unwrap_or_default();
    Json(json!({
        "ok": true,
        "status": "ok",
        "engine": "rust-axum",
        "uptime_secs": state.started_at.elapsed().as_secs(),
        "runtime": {
            "commit": commit
        }
    }))
}
