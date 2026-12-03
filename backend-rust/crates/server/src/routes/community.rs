use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::Json;
use chrono::Utc;
use community_admin::ratings::{sanitize_comment, validate_stars};
use core_domain::{AppError, AppResult, NotificationPrefs, RatingIntent, SupportTicket};
use serde::Deserialize;
use serde_json::{json, Value};
use storage::RatingSubmission;

use crate::extractors::{AuthedUser, OptionalUser};
use crate::state::AppState;

#[derive(Debug, Deserialize)]
pub struct RateReq {
    pub stars: u8,
    #[serde(default)]
    pub comment: String,
    #[serde(default)]
    pub tx_hash: String,
}

async fn submit_rating_common(
    state: Arc<AppState>,
    user: AuthedUser,
    kind: &str,
    target_id: String,
    req: RateReq,
) -> AppResult<Json<Value>> {
    let stars =
        validate_stars(req.stars).map_err(|e| AppError::validation("stars", e.to_string()))?;
    let clean_comment = if req.comment.trim().is_empty() {
        None
    } else {
        if !**state.rating_comments_enabled.load() {
            return Err(AppError::Forbidden(
                "rating comments are currently disabled".into(),
            ));
        }
        let c = sanitize_comment(&req.comment, 280)
            .map_err(|e| AppError::validation("comment", e.to_string()))?;
        if c.is_empty() {
            None
        } else {
            Some(c)
        }
    };

    if kind == "order" {
        let _ = state.storage.get_order_for_user(&target_id, &user.user_id)?;
    } else {
        let _ = state.storage.get_quote_for_user(&target_id, &user.user_id)?;
    }

    let tx_hash = if req.tx_hash.trim().is_empty() {
        format!("tx-{}", uuid::Uuid::new_v4())
    } else {
        req.tx_hash.trim().to_string()
    };

    let agg = state.storage.apply_rating(&RatingSubmission {
        intent_key: None,
        kind: kind.into(),
        target_id,
        user_id: user.user_id,
        stars,
        comment: clean_comment,
        tx_hash,
        max_ratings: 100_000,
        buyer_address: None,
        now: Utc::now(),
    })?;

    state.cache_invalidate_prefix("ratings:");

    Ok(Json(json!({
        "ok": true,
        "summary": agg
    })))
}

pub async fn rate_order(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
    Path(id): Path<String>,
    Json(req): Json<RateReq>,
) -> AppResult<Json<Value>> {
    submit_rating_common(state, user, "order", id, req).await
}

pub async fn rate_quote(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
    Path(id): Path<String>,
    Json(req): Json<RateReq>,
) -> AppResult<Json<Value>> {
    submit_rating_common(state, user, "quote", id, req).await
}

pub async fn rating_intent_order(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
    Path(id): Path<String>,
    Json(req): Json<RateReq>,
) -> AppResult<Json<Value>> {
    let _stars =
        validate_stars(req.stars).map_err(|e| AppError::validation("stars", e.to_string()))?;
    let _ = state.storage.get_order_for_user(&id, &user.user_id)?;
    let intent = RatingIntent {
        intent_key: format!("order:{id}"),
        kind: "order".into(),
        target_id: id,
        user_id: user.user_id.clone(),
        buyer: user.user_id,
        recipient: state.config.burn_nim_address.clone(),
        created_at: Utc::now(),
    };
    state.storage.save_rating_intent(&intent)?;
    Ok(Json(json!({ "ok": true, "intent": intent })))
}

pub async fn cancel_rating_intent_order(
    user: AuthedUser,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    Ok(Json(json!({ "ok": true, "user_id": user.user_id, "order_id": id })))
}

pub async fn rating_intent_quote(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
    Path(id): Path<String>,
    Json(req): Json<RateReq>,
) -> AppResult<Json<Value>> {
    let _stars =
        validate_stars(req.stars).map_err(|e| AppError::validation("stars", e.to_string()))?;
    let _ = state.storage.get_quote_for_user(&id, &user.user_id)?;
    let intent = RatingIntent {
        intent_key: format!("quote:{id}"),
        kind: "quote".into(),
        target_id: id,
        user_id: user.user_id.clone(),
        buyer: user.user_id,
        recipient: state.config.burn_nim_address.clone(),
        created_at: Utc::now(),
    };
    state.storage.save_rating_intent(&intent)?;
    Ok(Json(json!({ "ok": true, "intent": intent })))
}

pub async fn cancel_rating_intent_quote(
    user: AuthedUser,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    Ok(Json(json!({ "ok": true, "user_id": user.user_id, "quote_id": id })))
}

pub async fn rating_summary(State(state): State<Arc<AppState>>) -> AppResult<Json<Value>> {
    if let Some(cached) = state.cache_get("ratings:summary") {
        return Ok(Json((*cached).clone()));
    }
    let agg = state.storage.get_rating_aggregate(state.config.test_mode)?;
    let val = serde_json::to_value(&agg).unwrap_or_else(|_| json!({}));
    state.cache_set("ratings:summary".into(), val.clone(), Duration::from_secs(10));
    Ok(Json(val))
}

pub async fn rating_config(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({
        "enabled": true,
        "comments_enabled": **state.rating_comments_enabled.load(),
        "max_comment_len": 280
    }))
}

pub async fn rating_comments(State(state): State<Arc<AppState>>) -> AppResult<Json<Value>> {
    if let Some(cached) = state.cache_get("ratings:comments") {
        return Ok(Json((*cached).clone()));
    }
    let ratings = state.storage.list_ratings(state.config.test_mode, 50)?;
    let comments: Vec<Value> = ratings
        .into_iter()
        .filter(|r| !r.hidden && r.comment.as_deref().map(|c| !c.is_empty()).unwrap_or(false))
        .map(|r| {
            json!({
                "id": r.id,
                "stars": r.stars,
                "comment": r.comment,
                "created_at": r.created_at
            })
        })
        .collect();
    let val = json!({ "comments": comments, "count": comments.len() });
    state.cache_set("ratings:comments".into(), val.clone(), Duration::from_secs(10));
    Ok(Json(val))
}

pub async fn list_activity(State(state): State<Arc<AppState>>) -> AppResult<Json<Value>> {
    if let Some(cached) = state.cache_get("activity:public") {
        return Ok(Json((*cached).clone()));
    }
    let raw_items = state
        .storage
        .list_public_activity(state.config.test_mode, 50)?;
    // HIGH-07 remediation: never expose internal user_id, ref_id, or anonymous buyer address publicly
    let items: Vec<Value> = raw_items
        .into_iter()
        .map(|it| {
            json!({
                "id": it.id,
                "kind": it.kind,
                "product_id": it.product_id,
                "amount_usd": it.amount_usd,
                "estimated_nim": it.estimated_nim,
                "status": it.status,
                "created_at": it.created_at
            })
        })
        .collect();
    let val = json!({
        "items": items,
        "active_visitors": state.presence.active_count()
    });
    state.cache_set("activity:public".into(), val.clone(), Duration::from_secs(5));
    Ok(Json(val))
}

pub async fn public_cashback_rate(State(state): State<Arc<AppState>>) -> Json<Value> {
    let bps = **state.cashback_bps.load();
    Json(json!({
        "enabled": state.config.cashback_enabled,
        "rate_bps": bps,
        "rate_pct": (bps as f64) / 100.0
    }))
}

pub async fn cashback_leaderboard(State(state): State<Arc<AppState>>) -> AppResult<Json<Value>> {
    if let Some(cached) = state.cache_get("cashback:leaderboard") {
        return Ok(Json((*cached).clone()));
    }
    let val = json!({
        "leaderboard": [],
        "updated_at": Utc::now()
    });
    state.cache_set(
        "cashback:leaderboard".into(),
        val.clone(),
        Duration::from_secs(30),
    );
    Ok(Json(val))
}

#[derive(Debug, Deserialize)]
pub struct CodeQuery {
    pub code: Option<String>,
}

pub async fn public_cashback_code(
    State(state): State<Arc<AppState>>,
    OptionalUser(_user): OptionalUser,
    Query(q): Query<CodeQuery>,
) -> AppResult<Json<Value>> {
    let code_str = q.code.as_deref().unwrap_or("").trim().to_uppercase();
    if code_str.is_empty() {
        return Err(AppError::BadRequest("code is required".into()));
    }
    let code = state
        .storage
        .get_cashback_code(&code_str)
        .map_err(|_| AppError::NotFound("invalid or expired code".into()))?;
    if !code.enabled || code.expires_at.map(|e| e <= Utc::now()).unwrap_or(false) {
        return Err(AppError::NotFound("invalid or expired code".into()));
    }
    Ok(Json(json!({
        "valid": true,
        "code": code.code,
        "cashback_bps": code.cashback_bps
    })))
}

pub async fn cashback_me(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
) -> AppResult<Json<Value>> {
    let records = state.storage.list_cashback_for_user(&user.user_id, 50)?;
    Ok(Json(json!({ "records": records })))
}

pub async fn poolstake_me(user: AuthedUser) -> Json<Value> {
    Json(json!({
        "user_id": user.user_id,
        "staking_active": false,
        "linked_addresses": []
    }))
}

pub async fn stake_position(user: AuthedUser) -> Json<Value> {
    Json(json!({
        "user_id": user.user_id,
        "staked_luna": 0,
        "tier": "standard"
    }))
}

pub async fn validator_info() -> Json<Value> {
    Json(json!({
        "validator": "Nimiq Base Staking",
        "fee_pct": 5.0,
        "active": true
    }))
}

pub async fn presence_heartbeat(
    State(state): State<Arc<AppState>>,
    OptionalUser(user): OptionalUser,
) -> Json<Value> {
    let id = user
        .map(|u| u.user_id)
        .unwrap_or_else(|| format!("anon-{}", uuid::Uuid::new_v4()));
    state.presence.ping(&id);
    Json(json!({
        "ok": true,
        "active_visitors": state.presence.active_count()
    }))
}

pub async fn wallet_balance(user: AuthedUser) -> Json<Value> {
    Json(json!({
        "user_id": user.user_id,
        "balance_luna": 0,
        "cached": true
    }))
}

pub async fn public_wallet_stake() -> Json<Value> {
    Json(json!({ "staked_luna": 0, "active": false }))
}

pub async fn list_quizzes(_user: AuthedUser) -> Json<Value> {
    Json(json!({ "quizzes": [] }))
}

pub async fn get_quiz(
    State(state): State<Arc<AppState>>,
    _user: AuthedUser,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    let quiz = state.storage.get_quiz(&id)?;
    Ok(Json(json!({
        "id": quiz.id,
        "status": quiz.status,
        "starts_at": quiz.starts_at,
        "ends_at": quiz.ends_at
    })))
}

#[derive(Debug, Deserialize)]
pub struct CreateTicketReq {
    pub subject: String,
    pub message: String,
    #[serde(default)]
    pub order_id: Option<String>,
}

pub async fn create_support_ticket(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
    Json(req): Json<CreateTicketReq>,
) -> AppResult<Json<Value>> {
    let open = state
        .storage
        .count_open_support_tickets_for_user(&user.user_id)?;
    if open >= 5 {
        return Err(AppError::RateLimited {
            message: "maximum open support tickets reached".into(),
            retry_after_secs: Some(60),
        });
    }

    let subject = core_domain::sanitize_text(&req.subject, 160);
    let message = core_domain::sanitize_text(&req.message, 2000);
    if subject.is_empty() || message.is_empty() {
        return Err(AppError::BadRequest("subject and message are required".into()));
    }

    if let Some(ref oid) = req.order_id {
        if !oid.trim().is_empty() {
            let _ = state.storage.get_order_for_user(oid.trim(), &user.user_id)?;
        }
    }
    let now = Utc::now();
    let snippet: String = message.chars().take(120).collect();
    let ticket = SupportTicket {
        id: uuid::Uuid::new_v4().to_string(),
        user_id: user.user_id.clone(),
        user_address: user.user_id,
        order_id: req.order_id,
        order_kind: Some("order".into()),
        product_id: None,
        subject,
        status: "open".into(),
        last_message_snippet: snippet,
        last_message_by: "user".into(),
        message_count: 1,
        created_at: now,
        updated_at: now,
    };

    let (created, first_msg) = state.storage.create_support_ticket(ticket, &message)?;
    Ok(Json(json!({ "ticket": created, "message": first_msg })))
}

pub async fn list_support_tickets(user: AuthedUser) -> Json<Value> {
    Json(json!({ "user_id": user.user_id, "tickets": [] }))
}

pub async fn get_support_ticket(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    let ticket = state.storage.get_support_ticket(&id)?;
    if ticket.user_id != user.user_id {
        return Err(AppError::Forbidden("access denied".into()));
    }
    let messages = state.storage.get_ticket_messages(&id, false)?;
    Ok(Json(json!({ "ticket": ticket, "messages": messages })))
}

#[derive(Debug, Deserialize)]
pub struct AddSupportMsgReq {
    pub message: String,
}

pub async fn add_support_message(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
    Path(id): Path<String>,
    Json(req): Json<AddSupportMsgReq>,
) -> AppResult<Json<Value>> {
    let ticket = state.storage.get_support_ticket(&id)?;
    if ticket.user_id != user.user_id {
        return Err(AppError::Forbidden("access denied".into()));
    }
    if ticket.status == "closed" {
        return Err(AppError::Forbidden("ticket is closed by support".into()));
    }
    let clean = core_domain::sanitize_text(&req.message, 2000);
    if clean.is_empty() {
        return Err(AppError::validation("message", "message cannot be empty"));
    }
    let msg = state
        .storage
        .add_support_message(&id, "user", &user.user_id, &clean, None)?;
    Ok(Json(json!({ "message": msg })))
}

pub async fn get_notification_prefs(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
) -> AppResult<Json<Value>> {
    let prefs = state.storage.get_notification_prefs(&user.user_id)?;
    Ok(Json(serde_json::to_value(prefs).unwrap_or_else(|_| json!({}))))
}

pub async fn set_notification_prefs(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
    Json(mut prefs): Json<NotificationPrefs>,
) -> AppResult<Json<Value>> {
    prefs.user_id = user.user_id;
    state.storage.set_notification_prefs(&prefs)?;
    Ok(Json(json!({ "ok": true, "prefs": prefs })))
}
