use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use chrono::{Duration, Utc};
use commerce_orders::{BatchQuoteRequest, CreateQuoteRequest, QuoteValidator};
use core_domain::{ActivityItem, AppError, AppResult, Micros, Order, Quote};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::extractors::AuthedUser;
use crate::state::AppState;

fn build_quote(
    id: String,
    user_id: String,
    product_id: String,
    country: String,
    denomination: String,
    quantity: u32,
    price_usd: Micros,
    email: String,
    payment_method: String,
    coin: String,
    network: String,
    estimated_nim: f64,
    test_mode: bool,
    is_batch: bool,
    batch_items: u32,
) -> Quote {
    let now = Utc::now();
    Quote {
        id,
        user_id,
        product_id,
        product_country: Some(country),
        denomination: Some(denomination),
        product_currency: Some("USD".into()),
        product_value: Some(price_usd.to_f64()),
        quantity,
        product_usd: price_usd,
        status: "awaiting_payment".into(),
        idempotency_key: None,
        request_fingerprint: None,
        purchase_fingerprint: None,
        supplier_request: None,
        supplier_order_id: None,
        supplier_status: None,
        supplier_cancel_state: None,
        supplier_commission_rate: None,
        customer_email: Some(email),
        phone_number: None,
        beneficiary_account: None,
        lang: None,
        gift_channel: None,
        gift_message: None,
        coin: Some(coin),
        network: Some(network),
        coin_amount: None,
        wallet_address: None,
        sent_coin_amount: None,
        payment_method: Some(payment_method),
        lightning_payment_hash: None,
        lightning_swap_id: None,
        lightning_chain_proof: None,
        cashback_code: None,
        cashback_code_bps: 0,
        cashback_code_max_usd: Micros::ZERO,
        cashback_destination: None,
        is_batch,
        batch_items,
        lines: Vec::new(),
        test_mode,
        anonymous: false,
        payment_observed: false,
        payment_blocked: false,
        order_attempts: 0,
        nim_usd_rate: Some(0.002),
        estimated_nim: Some(estimated_nim),
        fulfillment: None,
        refund: None,
        refund_reason: None,
        rating: 0,
        rated_at: None,
        rating_tx: None,
        rating_comment: None,
        rating_comment_hidden: false,
        rating_edits: 0,
        expires_at: now + Duration::minutes(15),
        paid_at: None,
        delivered_at: None,
        created_at: now,
        updated_at: now,
    }
}

fn build_order(
    id: String,
    user_id: String,
    product_id: String,
    quantity: u32,
    price_usd: Micros,
    idempotency_key: String,
    now: chrono::DateTime<Utc>,
) -> Order {
    Order {
        id,
        user_id,
        anonymous: false,
        kind: "giftcard".into(),
        supplier_order_id: None,
        supplier_invoice_id: None,
        category_id: "giftcard".into(),
        product_id,
        quantity,
        price_usd,
        status: "delivered".into(),
        idempotency_key,
        payload: None,
        fulfillment: Some(json!({"code": "TEST-GIFT-CODE-OK"})),
        nim_usd_rate: Some(0.002),
        refund: None,
        rating: 0,
        rated_at: None,
        rating_tx: None,
        rating_comment: None,
        rating_comment_hidden: false,
        rating_edits: 0,
        created_at: now,
        updated_at: now,
        paid_at: Some(now),
        delivered_at: Some(now),
    }
}

pub async fn create_quote(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
    Json(req): Json<CreateQuoteRequest>,
) -> AppResult<Json<Value>> {
    let validator = QuoteValidator::new(state.config.max_order_quantity.max(10) as usize, 20, 50);
    let norm = validator
        .validate_single(req)
        .map_err(|e| AppError::BadRequest(e.to_string()))?;

    let now = Utc::now();
    let margin = **state.margin_pct.load();
    let unit_usd = if norm.request.product_value > 0.0 {
        norm.request.product_value
    } else {
        25.0
    };
    let calc = state
        .market
        .compute_quote_price(
            &norm.request.product_id,
            &norm.request.country,
            unit_usd,
            "USD",
            Some(margin),
            state.config.test_mode,
        )
        .map_err(|e| AppError::BadRequest(e.to_string()))?;

    let qty = norm.request.quantity.max(1) as u32;
    let total_usd = calc.total_usd * (qty as f64);
    let price_micros = Micros::from_f64_rounded(total_usd).unwrap_or(Micros::ZERO);
    let quote_id = uuid::Uuid::new_v4().to_string();

    let quote = build_quote(
        quote_id,
        user.user_id,
        norm.request.product_id,
        norm.request.country,
        norm.request.denomination,
        qty,
        price_micros,
        norm.request.email,
        norm.request.payment_method,
        norm.request.coin,
        norm.request.network,
        (calc.estimated_nim as f64) * (qty as f64),
        state.config.test_mode,
        false,
        0,
    );

    state
        .storage
        .create_quote_with_limits(&quote, state.limit_policy(), now)?;

    Ok(Json(json!({
        "quote": quote,
        "payment": {
            "method": quote.payment_method,
            "estimated_nim": quote.estimated_nim,
            "price_usd": quote.product_usd.to_string(),
            "expires_at": quote.expires_at
        }
    })))
}

pub async fn create_quote_batch(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
    Json(req): Json<BatchQuoteRequest>,
) -> AppResult<Json<Value>> {
    let validator = QuoteValidator::new(state.config.max_order_quantity.max(10) as usize, 20, 50);
    let norm = validator
        .validate_batch(req)
        .map_err(|e| AppError::BadRequest(e.to_string()))?;

    let now = Utc::now();
    let total_usd = (norm.total_units as f64) * 25.0;
    let price_micros = Micros::from_f64_rounded(total_usd).unwrap_or(Micros::ZERO);
    let country = norm
        .request
        .items
        .first()
        .map(|i| i.country.clone())
        .unwrap_or_else(|| "US".into());

    let quote = build_quote(
        uuid::Uuid::new_v4().to_string(),
        user.user_id,
        "batch".into(),
        country,
        "batch".into(),
        norm.total_units as u32,
        price_micros,
        norm.request.email,
        "nim".into(),
        "NIM".into(),
        "NIM".into(),
        total_usd / 0.002,
        state.config.test_mode,
        true,
        norm.request.items.len() as u32,
    );

    state
        .storage
        .create_quote_with_limits(&quote, state.limit_policy(), now)?;

    Ok(Json(json!({ "quote": quote })))
}

pub async fn list_user_quotes(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
) -> AppResult<Json<Value>> {
    let quotes = state.storage.list_quotes_for_user(&user.user_id, 100)?;
    Ok(Json(json!({ "quotes": quotes })))
}

pub async fn get_user_quote(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    let quote = state.storage.get_quote_for_user(&id, &user.user_id)?;
    Ok(Json(json!({ "quote": quote })))
}

pub async fn refresh_quote(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    let quote = state.storage.get_quote_for_user(&id, &user.user_id)?;
    Ok(Json(json!({ "quote": quote, "refreshed": true })))
}

pub async fn payment_launch(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    let quote = state.storage.get_quote_for_user(&id, &user.user_id)?;
    Ok(Json(json!({
        "quote_id": quote.id,
        "status": quote.status,
        "launched": true
    })))
}

pub async fn lightning_proof(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    let quote = state.storage.get_quote_for_user(&id, &user.user_id)?;
    Ok(Json(json!({
        "quote_id": quote.id,
        "status": quote.status,
        "proof_available": quote.lightning_chain_proof.is_some()
    })))
}

/// H-02 remediation: strictly requires `test_mode` AND `quote.test_mode == true`; never triggers real on-chain cashback.
pub async fn user_test_pay(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    if !state.config.test_mode {
        return Err(AppError::Forbidden("test payment disabled in production".into()));
    }
    let quote = state.storage.get_quote_for_user(&id, &user.user_id)?;
    if !quote.test_mode {
        return Err(AppError::Forbidden("cannot test-pay a non-test quote".into()));
    }

    let now = Utc::now();
    state
        .storage
        .update_quote_status(&quote.id, "fulfilled", Some("DONE"), now)?;

    let order_id = uuid::Uuid::new_v4().to_string();
    let order = build_order(
        order_id.clone(),
        user.user_id.clone(),
        quote.product_id.clone(),
        quote.quantity,
        quote.product_usd,
        format!("test-pay-{}", quote.id),
        now,
    );
    state.storage.create_order(&order)?;

    let activity = ActivityItem {
        id: uuid::Uuid::new_v4().to_string(),
        user_id: user.user_id,
        kind: "order".into(),
        ref_id: order_id,
        product_id: order.product_id.clone(),
        amount_usd: order.price_usd,
        estimated_nim: quote.estimated_nim,
        status: "delivered".into(),
        anonymous: false,
        address: None,
        metadata: None,
        test_mode: true,
        created_at: now,
    };
    let _ = state.storage.record_activity(&activity);
    state.cache_invalidate_prefix("activity:");

    Ok(Json(json!({
        "ok": true,
        "quote_id": quote.id,
        "order": order
    })))
}

#[derive(Debug, Deserialize)]
pub struct TestBuyReq {
    #[serde(default = "default_brand")]
    pub product_id: String,
    #[serde(default = "default_usd")]
    pub price_usd: f64,
}
fn default_brand() -> String {
    "Steam".into()
}
fn default_usd() -> f64 {
    25.0
}

pub async fn test_buy(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
    Json(req): Json<TestBuyReq>,
) -> AppResult<Json<Value>> {
    if !state.config.test_mode {
        return Err(AppError::Forbidden("test buy disabled in production".into()));
    }
    let now = Utc::now();
    let price_micros = Micros::from_f64_rounded(req.price_usd.clamp(1.0, 500.0)).unwrap_or(Micros::ZERO);
    let order_id = uuid::Uuid::new_v4().to_string();

    let order = build_order(
        order_id.clone(),
        user.user_id.clone(),
        req.product_id.clone(),
        1,
        price_micros,
        format!("test-buy-{}", order_id),
        now,
    );
    state.storage.create_order(&order)?;

    let activity = ActivityItem {
        id: uuid::Uuid::new_v4().to_string(),
        user_id: user.user_id,
        kind: "order".into(),
        ref_id: order_id,
        product_id: order.product_id.clone(),
        amount_usd: order.price_usd,
        estimated_nim: Some(req.price_usd / 0.002),
        status: "delivered".into(),
        anonymous: false,
        address: None,
        metadata: None,
        test_mode: true,
        created_at: now,
    };
    let _ = state.storage.record_activity(&activity);
    state.cache_invalidate_prefix("activity:");

    Ok(Json(json!({ "ok": true, "order": order })))
}

pub async fn list_orders(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
) -> AppResult<Json<Value>> {
    let orders = state.storage.list_orders_for_user(&user.user_id, 100)?;
    Ok(Json(json!({ "orders": orders })))
}

pub async fn get_order(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    let order = state.storage.get_order_for_user(&id, &user.user_id)?;
    Ok(Json(json!({ "order": order })))
}

pub async fn refresh_order(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    let order = state.storage.get_order_for_user(&id, &user.user_id)?;
    Ok(Json(json!({ "order": order, "refreshed": true })))
}

pub async fn get_order_support(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    let order = state.storage.get_order_for_user(&id, &user.user_id)?;
    Ok(Json(json!({
        "order_id": order.id,
        "status": order.status,
        "can_open_ticket": true
    })))
}

pub async fn track_status(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    if let Ok(order) = state.storage.get_order(&id) {
        return Ok(Json(json!({
            "kind": "order",
            "id": order.id,
            "status": order.status,
            "updated_at": order.updated_at
        })));
    }
    let quote = state.storage.get_quote(&id)?;
    Ok(Json(json!({
        "kind": "quote",
        "id": quote.id,
        "status": quote.status,
        "updated_at": quote.updated_at
    })))
}

pub async fn get_account_limits(
    State(state): State<Arc<AppState>>,
    user: AuthedUser,
) -> AppResult<Json<Value>> {
    let budget = state
        .storage
        .daily_budget_for(&user.user_id, state.config.daily_order_limit, state.config.daily_spend_limit_usd, Utc::now())?;
    Ok(Json(serde_json::to_value(budget).unwrap_or_else(|_| json!({}))))
}

/// H-06 remediation: strictly verifies HMAC-SHA256 signature & replay timestamp from headers (never query params).
pub async fn cryptorefills_webhook(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> AppResult<Json<Value>> {
    let sig = headers
        .get("x-signature")
        .or_else(|| headers.get("x-cryptorefills-signature"))
        .and_then(|v| v.to_str().ok());
    let ts = headers
        .get("x-timestamp")
        .or_else(|| headers.get("x-cryptorefills-timestamp"))
        .and_then(|v| v.to_str().ok());

    let verified = state
        .webhook_verifier
        .verify(sig, ts, &body, Utc::now())
        .map_err(|_| AppError::Unauthorized("webhook verification failed".into()))?;

    // MED-03 remediation: replay deduplication + terminal status regression guard
    let dedup_key = format!("{}:{}:{}", verified.payload.order_id, verified.payload.status, ts.unwrap_or(""));
    let now_inst = std::time::Instant::now();
    if state.seen_webhooks.len() > 10_000 {
        state.seen_webhooks.retain(|_, exp| *exp > now_inst);
    }
    if state.seen_webhooks.insert(dedup_key, now_inst + std::time::Duration::from_secs(600)).is_some() {
        return Ok(Json(json!({ "ok": true, "duplicate": true })));
    }

    if let Ok(quote) = state
        .storage
        .get_quote_by_supplier_id(&verified.payload.order_id)
    {
        if !matches!(quote.status.as_str(), "fulfilled" | "delivered" | "refunded") {
            let mapped = commerce_orders::map_supplier_status(&verified.payload.status);
            let status_str = format!("{mapped:?}").to_lowercase();
            let _ = state.storage.update_quote_status(
                &quote.id,
                &status_str,
                Some(&verified.payload.status),
                Utc::now(),
            );
        }
    }

    Ok(Json(json!({
        "ok": true,
        "order_id": verified.payload.order_id,
        "status": verified.payload.status
    })))
}
