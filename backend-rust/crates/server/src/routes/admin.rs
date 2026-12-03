use std::sync::Arc;

use axum::extract::{Path, State};
use axum::Json;
use chrono::Utc;
use community_admin::admin::{
    build_reset_preview, verify_reset_confirmation, ResetNamespaceCount,
};
use core_domain::{AppError, AppResult, AuditEntry, CatalogRules};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::extractors::AuthedAdmin;
use crate::state::AppState;

pub async fn admin_dashboard(
    State(state): State<Arc<AppState>>,
    admin: AuthedAdmin,
) -> AppResult<Json<Value>> {
    let ratings = state.storage.get_rating_aggregate(true)?;
    Ok(Json(json!({
        "admin": admin.username,
        "uptime_secs": state.started_at.elapsed().as_secs(),
        "active_visitors": state.presence.active_count(),
        "ratings": ratings,
        "margin_pct": **state.margin_pct.load(),
        "cashback_bps": **state.cashback_bps.load()
    })))
}

/// CRIT-02 remediation: returns only secret-redacted env vars, never plaintext secrets.
pub async fn admin_list_env(
    State(state): State<Arc<AppState>>,
    _admin: AuthedAdmin,
) -> AppResult<Json<Value>> {
    let entries = state.safe_env_list();
    Ok(Json(json!({ "env": entries })))
}

#[derive(Debug, Deserialize)]
pub struct MarginReq {
    pub margin_pct: f64,
}

pub async fn admin_update_margin(
    State(state): State<Arc<AppState>>,
    admin: AuthedAdmin,
    Json(req): Json<MarginReq>,
) -> AppResult<Json<Value>> {
    if !(0.0..=50.0).contains(&req.margin_pct) {
        return Err(AppError::validation("margin_pct", "must be between 0 and 50"));
    }
    state.margin_pct.store(Arc::new(req.margin_pct));
    let _ = state.storage.write_audit_entry(&AuditEntry {
        id: uuid::Uuid::new_v4().to_string(),
        admin_id: Some(admin.admin_id),
        action: "update_margin".into(),
        ip: admin.client_ip,
        user_agent: admin.user_agent,
        detail: Some(format!("margin_pct={}", req.margin_pct)),
        created_at: Utc::now(),
    });
    Ok(Json(json!({ "ok": true, "margin_pct": req.margin_pct })))
}

pub async fn admin_get_cashback(
    State(state): State<Arc<AppState>>,
    _admin: AuthedAdmin,
) -> Json<Value> {
    Json(json!({
        "enabled": state.config.cashback_enabled,
        "cashback_bps": **state.cashback_bps.load()
    }))
}

#[derive(Debug, Deserialize)]
pub struct CashbackReq {
    pub cashback_bps: u32,
}

pub async fn admin_update_cashback(
    State(state): State<Arc<AppState>>,
    admin: AuthedAdmin,
    Json(req): Json<CashbackReq>,
) -> AppResult<Json<Value>> {
    if req.cashback_bps > 2000 {
        return Err(AppError::validation(
            "cashback_bps",
            "cannot exceed 2000 bps (20%)",
        ));
    }
    state.cashback_bps.store(Arc::new(req.cashback_bps));
    let _ = state.storage.write_audit_entry(&AuditEntry {
        id: uuid::Uuid::new_v4().to_string(),
        admin_id: Some(admin.admin_id),
        action: "update_cashback".into(),
        ip: admin.client_ip,
        user_agent: admin.user_agent,
        detail: Some(format!("cashback_bps={}", req.cashback_bps)),
        created_at: Utc::now(),
    });
    Ok(Json(json!({ "ok": true, "cashback_bps": req.cashback_bps })))
}

pub async fn admin_list_audit(
    State(state): State<Arc<AppState>>,
    _admin: AuthedAdmin,
) -> AppResult<Json<Value>> {
    let entries = state.storage.list_audit_entries(100)?;
    Ok(Json(json!({ "entries": entries })))
}

pub async fn admin_list_ratings(
    State(state): State<Arc<AppState>>,
    _admin: AuthedAdmin,
) -> AppResult<Json<Value>> {
    let ratings = state.storage.list_ratings(true, 100)?;
    Ok(Json(json!({ "ratings": ratings })))
}

#[derive(Debug, Deserialize)]
pub struct RatingCommentsToggleReq {
    pub enabled: bool,
}

pub async fn admin_set_rating_comments(
    State(state): State<Arc<AppState>>,
    _admin: AuthedAdmin,
    Json(req): Json<RatingCommentsToggleReq>,
) -> Json<Value> {
    state.rating_comments_enabled.store(Arc::new(req.enabled));
    Json(json!({ "ok": true, "comments_enabled": req.enabled }))
}

pub async fn admin_get_catalog_rules(
    State(state): State<Arc<AppState>>,
    _admin: AuthedAdmin,
) -> AppResult<Json<Value>> {
    let rules = state.storage.get_catalog_rules()?;
    Ok(Json(serde_json::to_value(rules).unwrap_or_else(|_| json!({}))))
}

pub async fn admin_update_catalog_rules(
    State(state): State<Arc<AppState>>,
    admin: AuthedAdmin,
    Json(rules): Json<CatalogRules>,
) -> AppResult<Json<Value>> {
    state
        .storage
        .set_catalog_rules(rules, Some(&admin.admin_id), Utc::now())?;
    Ok(Json(json!({ "ok": true })))
}

pub async fn admin_reset_preview(_admin: AuthedAdmin) -> Json<Value> {
    let preview = build_reset_preview(&[
        ResetNamespaceCount {
            prefix: "quotes".into(),
            label: "Quotes".into(),
            count: 0,
        },
        ResetNamespaceCount {
            prefix: "orders".into(),
            label: "Orders".into(),
            count: 0,
        },
    ]);
    Json(serde_json::to_value(preview).unwrap_or_else(|_| json!({})))
}

#[derive(Debug, Deserialize)]
pub struct ResetReq {
    pub confirmation: String,
}

/// MED-08 remediation: requires explicit confirmation phrase AND writes immutable audit log entry.
pub async fn admin_reset(
    State(state): State<Arc<AppState>>,
    admin: AuthedAdmin,
    Json(req): Json<ResetReq>,
) -> AppResult<Json<Value>> {
    verify_reset_confirmation(&req.confirmation)
        .map_err(|e| AppError::BadRequest(e.to_string()))?;

    state.storage.write_audit_entry(&AuditEntry {
        id: uuid::Uuid::new_v4().to_string(),
        admin_id: Some(admin.admin_id),
        action: "admin_reset_executed".into(),
        ip: admin.client_ip,
        user_agent: admin.user_agent,
        detail: Some("verified confirmation phrase".into()),
        created_at: Utc::now(),
    })?;

    Ok(Json(json!({ "ok": true, "audited": true })))
}

pub async fn admin_list_test_accounts(
    State(state): State<Arc<AppState>>,
    _admin: AuthedAdmin,
) -> AppResult<Json<Value>> {
    let accounts = state.storage.list_test_accounts()?;
    Ok(Json(json!({ "accounts": accounts })))
}

pub async fn admin_stub_ok(_admin: AuthedAdmin) -> Json<Value> {
    Json(json!({ "ok": true }))
}

pub async fn admin_stub_id(_admin: AuthedAdmin, Path(id): Path<String>) -> Json<Value> {
    Json(json!({ "ok": true, "id": id }))
}
