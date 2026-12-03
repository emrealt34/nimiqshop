use std::sync::Arc;

use auth_security::{
    decode_flexible_bytes, hash_password, login_challenge_message, normalize_address,
    validate_address, verify_password_or_dummy, verify_signed_message, verify_totp_sha256,
    ChallengePurpose,
};
use axum::extract::State;
use axum::Json;
use chrono::Utc;
use core_domain::{AdminUser, AppError, AppResult};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::extractors::{AuthedAdmin, AuthedUser};
use crate::state::AppState;

#[derive(Debug, Deserialize)]
pub struct ChallengeReq {
    #[serde(default)]
    pub address: String,
}

pub async fn auth_challenge(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ChallengeReq>,
) -> AppResult<Json<Value>> {
    let target = if req.address.trim().is_empty() {
        None
    } else {
        let norm = normalize_address(&req.address);
        if validate_address(&norm).is_err() {
            return Err(AppError::validation("address", "invalid Nimiq address"));
        }
        Some(norm)
    };

    let issued = state
        .challenges
        .issue(ChallengePurpose::Login, target, None)
        .map_err(|_| AppError::RateLimited {
            message: "challenge capacity reached, retry shortly".into(),
            retry_after_secs: Some(5),
        })?;

    let message = login_challenge_message(&state.config.site_host, &issued.nonce);
    Ok(Json(json!({
        "nonce": issued.nonce,
        "challenge": issued.nonce,
        "message": message,
        "expires_in_secs": 300
    })))
}

#[derive(Debug, Deserialize)]
pub struct HubLoginReq {
    pub address: String,
    pub nonce: String,
    #[serde(default)]
    pub public_key: String,
    #[serde(default)]
    pub signature: String,
}

pub async fn hub_login(
    State(state): State<Arc<AppState>>,
    Json(req): Json<HubLoginReq>,
) -> AppResult<Json<Value>> {
    let address = normalize_address(&req.address);
    if validate_address(&address).is_err() {
        return Err(AppError::validation("address", "invalid Nimiq address"));
    }

    // HIGH-04 remediation: atomic single-use challenge consumption prevents 5-min replay
    let challenge = state
        .challenges
        .consume(&req.nonce, ChallengePurpose::Login, Some(&address))
        .map_err(|_| AppError::Unauthorized("invalid, expired, or already used challenge".into()))?;

    if let Some(ref bound) = challenge.target_user_id {
        if bound != &address {
            return Err(AppError::Unauthorized("challenge bound to different address".into()));
        }
    }

    if !state.config.test_mode || (!req.public_key.is_empty() && !req.signature.is_empty()) {
        let pk_bytes = decode_flexible_bytes(&req.public_key)
            .map_err(|_| AppError::Unauthorized("invalid public key encoding".into()))?;
        let sig_bytes = decode_flexible_bytes(&req.signature)
            .map_err(|_| AppError::Unauthorized("invalid signature encoding".into()))?;
        let message = login_challenge_message(&state.config.site_host, &req.nonce);
        verify_signed_message(&pk_bytes, &sig_bytes, &message, &address)
            .map_err(|_| AppError::Unauthorized("invalid wallet signature".into()))?;
    }

    let user = state.storage.upsert_user(&address)?;
    let (token, claims) = state
        .user_jwt
        .issue_session_token(&user.id, Some("user".into()), None)
        .map_err(|_| AppError::Internal("failed to issue session".into()))?;

    Ok(Json(json!({
        "token": token,
        "expires_at": claims.exp,
        "user": {
            "id": user.id,
            "nimiq_address": user.nimiq_address,
            "created_at": user.created_at,
        }
    })))
}

pub async fn auth_session(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
) -> AppResult<Json<Value>> {
    let record = state.storage.get_user(&user.user_id)?;
    Ok(Json(json!({
        "authenticated": true,
        "user": {
            "id": record.id,
            "nimiq_address": record.nimiq_address,
            "created_at": record.created_at,
        },
        "expires_at": user.exp
    })))
}

pub async fn auth_logout(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
) -> AppResult<Json<Value>> {
    state.user_jwt.revoke_jti(&user.jti, user.exp);
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
pub struct AdminBootstrapReq {
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub totp_secret: String,
}

pub async fn admin_bootstrap(
    State(state): State<Arc<AppState>>,
    Json(req): Json<AdminBootstrapReq>,
) -> AppResult<Json<Value>> {
    let username = req.username.trim().to_string();
    if username.len() < 3 || username.len() > 64 {
        return Err(AppError::validation("username", "username must be 3..64 chars"));
    }
    if req.password.len() < 12 {
        return Err(AppError::validation("password", "password must be at least 12 characters"));
    }

    let hash = hash_password(&req.password)
        .map_err(|_| AppError::Internal("password hashing failed".into()))?;

    let admin = AdminUser {
        id: uuid::Uuid::new_v4().to_string(),
        username: username.clone(),
        password_hash: hash,
        totp_secret: req.totp_secret.trim().to_string(),
        disabled: false,
        created_at: Utc::now(),
    };

    state.storage.bootstrap_admin_once(&admin)?;
    Ok(Json(json!({
        "ok": true,
        "admin": { "id": admin.id, "username": admin.username, "role": "admin" }
    })))
}

#[derive(Debug, Deserialize)]
pub struct AdminLoginReq {
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub totp_code: String,
}

pub async fn admin_login(
    State(state): State<Arc<AppState>>,
    Json(req): Json<AdminLoginReq>,
) -> AppResult<Json<Value>> {
    let username = req.username.trim();
    let found = state.storage.find_admin_by_username(username).ok();
    let stored_hash = found.as_ref().map(|a| a.password_hash.as_str());

    // HIGH-03 & LOW-02 remediation: constant-time Argon2id check even when user does not exist
    let ok = verify_password_or_dummy(stored_hash, &req.password);
    let admin = match (ok, found) {
        (true, Some(a)) if !a.disabled => a,
        _ => return Err(AppError::Unauthorized("invalid credentials".into())),
    };

    if !admin.totp_secret.is_empty() {
        let now_unix = Utc::now().timestamp();
        let step = now_unix / 30;
        // HIGH-05 remediation: prevent TOTP code reuse within the same 30s time step
        if !verify_totp_sha256(&admin.totp_secret, &req.totp_code, now_unix) {
            return Err(AppError::Unauthorized("invalid TOTP code".into()));
        }
        if state.totp_used_steps.len() > 10_000 {
            state.totp_used_steps.retain(|_, v| *v >= step - 10);
        }
        let mut replayed = false;
        state
            .totp_used_steps
            .entry(admin.username.clone())
            .and_modify(|last| {
                if *last >= step {
                    replayed = true;
                } else {
                    *last = step;
                }
            })
            .or_insert(step);
        if replayed {
            return Err(AppError::Unauthorized(
                "TOTP code already used, wait for next window".into(),
            ));
        }
    }

    let (token, claims) = state
        .admin_jwt
        .issue_session_token(&admin.id, Some("admin".into()), None)
        .map_err(|_| AppError::Internal("failed to issue admin session".into()))?;

    Ok(Json(json!({
        "token": token,
        "expires_at": claims.exp,
        "admin": {
            "id": admin.id,
            "username": admin.username,
            "role": "admin"
        }
    })))
}

pub async fn admin_logout(
    State(state): State<Arc<AppState>>,
    admin: AuthedAdmin,
) -> AppResult<Json<Value>> {
    state.admin_jwt.revoke_jti(&admin.jti, admin.exp);
    Ok(Json(json!({ "ok": true })))
}

pub async fn admin_me(admin: AuthedAdmin) -> AppResult<Json<Value>> {
    Ok(Json(json!({
        "id": admin.admin_id,
        "username": admin.username,
        "role": "admin"
    })))
}
