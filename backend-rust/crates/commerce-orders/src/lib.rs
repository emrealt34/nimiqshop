//! `commerce-orders` — Modular Rust crate for `nimiqshop` quotes, orders,
//! spending limits, webhook HMAC verification, and settlement tracking.
//!
//! Designed to match the Go backend API (`internal/handlers/*` and
//! `internal/settlement/track.go`) with exact JSON DTO compatibility,
//! fixed-point integer money accounting, atomic spending-limit guards,
//! strict order state transitions, and constant-time HMAC webhook verification.

pub mod limits;
pub mod models;
pub mod orders;
pub mod quotes;
pub mod settlement;
pub mod webhook;

pub use limits::{
    EmailLimitPeriod, LimitConfig, LimitError, LimitGuard, LimitReservationOutcome,
    LimitReservationRequest, ReservationRecord, lightning_limit_period,
};
pub use models::*;
pub use orders::{
    OrderStateMachine, OrderStateRecord, OrderStatus, OrderTransition, OrderTransitionError,
    build_order_stages,
};
pub use quotes::{
    GiftNote, NormalizedBatchQuote, NormalizedSingleQuote, QuoteValidationError, QuoteValidator,
    batch_face_totals, batch_fingerprints, batch_line_key, merge_batch_items,
    normalize_gift_note_shape, normalize_quote_selection, single_fingerprints,
    validate_idempotency_key,
};
pub use settlement::{
    CircuitBreaker, MAX_POLLS_PER_TICK, PollErrorClass, QuoteStatus, backoff_schedule,
    classify_http_status, is_supplier_paid_or_beyond, is_supplier_terminal, map_supplier_status,
    poll_interval_for, poll_rank, sort_and_cap_poll_pass,
};
pub use webhook::{
    VerifiedWebhook, WebhookConfig, WebhookError, WebhookVerifier, parse_webhook_payload,
};

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone, Utc};
    use std::collections::HashMap;

    fn sample_time() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 3, 12, 0, 0).unwrap()
    }

    // -----------------------------------------------------------------------
    // 1. Money (Micros / MicroCents) — exact integer arithmetic, no float drift
    // -----------------------------------------------------------------------

    #[test]
    fn micros_parse_format_and_zero_float_drift() {
        let a = Micros::parse_usd("0.10").unwrap();
        let b = Micros::parse_usd("0.20").unwrap();
        let c = Micros::parse_usd("0.30").unwrap();
        assert_eq!(a + b, c);
        assert_eq!(c.to_usd_string(), "0.300000");
        assert_eq!(c.to_short_usd(), "0.3");
        assert_eq!(Micros::from_usd(50).unwrap().to_short_usd(), "50");
        assert_eq!(Micros::from_cents(1234).unwrap().to_usd_string(), "12.340000");
        assert!(Micros::parse_usd("1.1234567").is_err());
        assert!(Micros::parse_usd("1.-2").is_err());
    }

    // -----------------------------------------------------------------------
    // 2. Quote creation, normalization, batch merging & batch limits
    // -----------------------------------------------------------------------

    #[test]
    fn quote_single_validation_and_fingerprints() {
        let validator = QuoteValidator::default();
        let req = CreateQuoteRequest {
            ack_active_checkout: true,
            product_id: " Airbnb ".into(),
            country: "us".into(),
            denomination: "100 USD".into(),
            product_value: 999.0, // fixed denom must discard product_value
            quantity: 2,
            email: "buyer@example.com".into(),
            cashback_destination: "burn".into(),
            gift_channel: "EMAIL".into(),
            gift_message: "  Happy birthday!  ".into(),
            cashback_code: " promo10 ".into(),
            ..Default::default()
        };

        let norm = validator.validate_single(req).expect("valid single quote");
        assert_eq!(norm.request.product_id, "Airbnb");
        assert_eq!(norm.request.country, "US");
        assert_eq!(norm.request.product_value, 0.0);
        assert_eq!(norm.request.payment_method, PAYMENT_METHOD_NIM);
        assert_eq!(norm.request.coin, PAYMENT_COIN_NIM);
        assert_eq!(norm.request.network, PAYMENT_NETWORK_NIM);
        assert_eq!(norm.request.cashback_destination, CASHBACK_DEST_BURN);
        assert_eq!(norm.request.gift_channel, "email");
        assert_eq!(norm.request.gift_message, "Happy birthday!");
        assert_eq!(norm.request.cashback_code, "PROMO10");

        // Changing ack_active_checkout must not alter either fingerprint.
        let mut req_no_ack = norm.request.clone();
        req_no_ack.ack_active_checkout = false;
        let (rfp2, pfp2) = single_fingerprints(&req_no_ack);
        assert_eq!(norm.request_fingerprint, rfp2);
        assert_eq!(norm.purchase_fingerprint, pfp2);

        // Changing promo/gift changes request_fingerprint but NOT purchase_fingerprint.
        let mut req_other_promo = norm.request.clone();
        req_other_promo.cashback_code = "OTHER".into();
        let (rfp3, pfp3) = single_fingerprints(&req_other_promo);
        assert_ne!(norm.request_fingerprint, rfp3);
        assert_eq!(norm.purchase_fingerprint, pfp3);
    }

    #[test]
    fn quote_rejects_invalid_payment_method_and_gift_channel() {
        let validator = QuoteValidator::default();
        let bad_method = CreateQuoteRequest {
            product_id: "Airbnb".into(),
            country: "US".into(),
            denomination: "50 USD".into(),
            quantity: 1,
            email: "buyer@example.com".into(),
            payment_method: "usdt_polygon".into(),
            ..Default::default()
        };
        assert_eq!(
            validator.validate_single(bad_method),
            Err(QuoteValidationError::UnsupportedPaymentMethod)
        );

        let bad_gift = CreateQuoteRequest {
            product_id: "Airbnb".into(),
            country: "US".into(),
            denomination: "50 USD".into(),
            quantity: 1,
            email: "buyer@example.com".into(),
            gift_channel: "sms".into(),
            gift_message: "hi".into(),
            ..Default::default()
        };
        assert_eq!(
            validator.validate_single(bad_gift),
            Err(QuoteValidationError::UnsupportedGiftChannel)
        );
    }

    #[test]
    fn batch_quote_merges_duplicates_and_enforces_bounds() {
        let validator = QuoteValidator::new(5, 3, 10);

        // Merge identical items and hoist gift note.
        let batch = BatchQuoteRequest {
            email: "buyer@example.com".into(),
            items: vec![
                BatchQuoteItem {
                    product_id: "Steam".into(),
                    country: "us".into(),
                    denomination: "20 USD".into(),
                    quantity: 2,
                    gift_channel: "email".into(),
                    gift_message: "Enjoy!".into(),
                    ..Default::default()
                },
                BatchQuoteItem {
                    product_id: "steam".into(),
                    country: "US".into(),
                    denomination: "20 USD".into(),
                    quantity: 1,
                    ..Default::default()
                },
                BatchQuoteItem {
                    product_id: "Netflix".into(),
                    country: "US".into(),
                    denomination: "range".into(),
                    product_value: 25.0,
                    quantity: 2,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let norm = validator.validate_batch(batch).expect("valid batch");
        assert_eq!(norm.request.items.len(), 2);
        assert_eq!(norm.request.items[0].quantity, 3);
        assert_eq!(norm.total_units, 5);
        assert_eq!(norm.request.gift_channel, "email");
        assert_eq!(norm.request.gift_message, "Enjoy!");

        // Exceeding max distinct items (DoS guard).
        let too_many_items = BatchQuoteRequest {
            email: "buyer@example.com".into(),
            items: (0..4)
                .map(|i| BatchQuoteItem {
                    product_id: format!("Brand{i}"),
                    country: "US".into(),
                    denomination: "10 USD".into(),
                    quantity: 1,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        assert_eq!(
            validator.validate_batch(too_many_items),
            Err(QuoteValidationError::BatchTooManyItems { max: 3 })
        );

        // Exceeding total unit bound.
        let too_many_units = BatchQuoteRequest {
            email: "buyer@example.com".into(),
            items: vec![
                BatchQuoteItem {
                    product_id: "BrandA".into(),
                    country: "US".into(),
                    denomination: "10 USD".into(),
                    quantity: 5,
                    ..Default::default()
                },
                BatchQuoteItem {
                    product_id: "BrandB".into(),
                    country: "US".into(),
                    denomination: "10 USD".into(),
                    quantity: 5,
                    ..Default::default()
                },
                BatchQuoteItem {
                    product_id: "BrandC".into(),
                    country: "US".into(),
                    denomination: "10 USD".into(),
                    quantity: 1,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            validator.validate_batch(too_many_units),
            Err(QuoteValidationError::BatchTooManyUnits { max: 10 })
        );

        // Face totals formatting.
        let mut faces = HashMap::new();
        faces.insert("USD".to_string(), 106.95);
        faces.insert("TRY".to_string(), 250.0);
        assert_eq!(batch_face_totals(&faces), vec!["250 TRY", "106.95 USD"]);
    }

    // -----------------------------------------------------------------------
    // 3. LimitGuard — daily, monthly, per-email, idempotency, batch DoS
    // -----------------------------------------------------------------------

    #[test]
    fn limit_guard_enforces_daily_monthly_email_and_idempotency() {
        let cfg = LimitConfig {
            daily_order_limit: 2,
            daily_spend_limit: Micros::from_usd(100).unwrap(),
            monthly_spend_limit: Micros::from_usd(150).unwrap(),
            email_per_order_limit: Micros::from_usd(90).unwrap(),
            email_daily_limit: Micros::from_usd(100).unwrap(),
            email_monthly_limit: Micros::from_usd(150).unwrap(),
            max_batch_items: 5,
            max_batch_units: 10,
        };
        let guard = LimitGuard::new(cfg);
        let t0 = sample_time();

        // First reservation: $60
        let req1 = LimitReservationRequest {
            quote_id: "q-1".into(),
            user_id: "u-1".into(),
            email: "alice@example.com".into(),
            idempotency_key: "idem-key-00000001".into(),
            request_fingerprint: "fp-1".into(),
            amount: Micros::from_usd(60).unwrap(),
            batch_items: 1,
            total_units: 1,
            is_test_mode: false,
            subject: "price".into(),
            now: t0,
        };
        let r1 = guard.check_and_reserve(req1.clone()).expect("first reserve ok");
        assert!(matches!(r1, LimitReservationOutcome::Reserved(_)));

        // Exact idempotent retry returns IdempotentReplay without consuming budget twice.
        let replay = guard.check_and_reserve(req1).expect("replay ok");
        assert!(matches!(replay, LimitReservationOutcome::IdempotentReplay(_)));
        assert_eq!(guard.daily_usage("u-1", t0), (1, Micros::from_usd(60).unwrap()));

        // Same key with different fingerprint -> IdempotencyMismatch.
        let mismatch = LimitReservationRequest {
            quote_id: "q-1b".into(),
            user_id: "u-1".into(),
            email: "alice@example.com".into(),
            idempotency_key: "idem-key-00000001".into(),
            request_fingerprint: "fp-different".into(),
            amount: Micros::from_usd(10).unwrap(),
            batch_items: 1,
            total_units: 1,
            is_test_mode: false,
            subject: "price".into(),
            now: t0,
        };
        assert!(matches!(
            guard.check_and_reserve(mismatch),
            Err(LimitError::IdempotencyMismatch { .. })
        ));

        // Second reservation for $50 exceeds $100 daily spend limit ($60 + $50 > $100).
        let over_daily = LimitReservationRequest {
            quote_id: "q-2".into(),
            user_id: "u-1".into(),
            email: "alice@example.com".into(),
            idempotency_key: "idem-key-00000002".into(),
            request_fingerprint: "fp-2".into(),
            amount: Micros::from_usd(50).unwrap(),
            batch_items: 1,
            total_units: 1,
            is_test_mode: false,
            subject: "price".into(),
            now: t0 + Duration::minutes(10),
        };
        match guard.check_and_reserve(over_daily) {
            Err(LimitError::DailySpendLimitExceeded(resp)) => {
                assert_eq!(resp.code, CODE_DAILY_LIMIT);
                assert_eq!(resp.limit_reason, "spend");
                assert_eq!(resp.remaining_usd, "40.000000");
            }
            other => panic!("expected DailySpendLimitExceeded, got {other:?}"),
        }

        // Second reservation for $40 succeeds ($60 + $40 = $100).
        let ok2 = LimitReservationRequest {
            quote_id: "q-2".into(),
            user_id: "u-1".into(),
            email: "alice@example.com".into(),
            idempotency_key: "idem-key-00000002".into(),
            request_fingerprint: "fp-2".into(),
            amount: Micros::from_usd(40).unwrap(),
            batch_items: 1,
            total_units: 1,
            is_test_mode: false,
            subject: "price".into(),
            now: t0 + Duration::minutes(15),
        };
        guard.check_and_reserve(ok2).expect("second reserve ok");

        // Third reservation same day hits daily_order_limit (2).
        let over_count = LimitReservationRequest {
            quote_id: "q-3".into(),
            user_id: "u-1".into(),
            email: "alice2@example.com".into(),
            idempotency_key: "idem-key-00000003".into(),
            request_fingerprint: "fp-3".into(),
            amount: Micros::from_usd(1).unwrap(),
            batch_items: 1,
            total_units: 1,
            is_test_mode: false,
            subject: "price".into(),
            now: t0 + Duration::minutes(20),
        };
        assert!(matches!(
            guard.check_and_reserve(over_count),
            Err(LimitError::DailyOrderLimitExceeded(_))
        ));

        // 25 hours later (same UTC month): daily window reset, but $100 + $60 = $160 > $150 monthly cap.
        let over_monthly = LimitReservationRequest {
            quote_id: "q-4".into(),
            user_id: "u-1".into(),
            email: "alice2@example.com".into(),
            idempotency_key: "idem-key-00000004".into(),
            request_fingerprint: "fp-4".into(),
            amount: Micros::from_usd(60).unwrap(),
            batch_items: 1,
            total_units: 1,
            is_test_mode: false,
            subject: "cart".into(),
            now: t0 + Duration::hours(25),
        };
        match guard.check_and_reserve(over_monthly) {
            Err(LimitError::MonthlySpendLimitExceeded(resp)) => {
                assert_eq!(resp.code, CODE_MONTHLY_LIMIT);
                assert_eq!(resp.remaining_usd, "50.000000");
            }
            other => panic!("expected MonthlySpendLimitExceeded, got {other:?}"),
        }

        // Different user sharing the same delivery email hits per-email daily limit ($100 already used).
        let over_email = LimitReservationRequest {
            quote_id: "q-5".into(),
            user_id: "u-2".into(),
            email: "ALICE@example.com".into(),
            idempotency_key: "idem-key-00000005".into(),
            request_fingerprint: "fp-5".into(),
            amount: Micros::from_usd(10).unwrap(),
            batch_items: 1,
            total_units: 1,
            is_test_mode: false,
            subject: "price".into(),
            now: t0 + Duration::minutes(30),
        };
        assert!(matches!(
            guard.check_and_reserve(over_email),
            Err(LimitError::EmailDailyLimitExceeded { .. })
        ));
    }

    // -----------------------------------------------------------------------
    // 4. OrderStateMachine — strict transitions & double-fulfillment guard
    // -----------------------------------------------------------------------

    #[test]
    fn order_state_machine_enforces_valid_transitions_and_blocks_double_fulfill() {
        let t0 = sample_time();
        let mut sm = OrderStateMachine::new("ord-1", t0);
        assert_eq!(sm.status(), OrderStatus::Pending);

        // Cannot jump straight from Pending to Delivered or Processing.
        assert!(matches!(
            sm.transition(OrderStatus::Processing, t0, None),
            Err(OrderTransitionError::InvalidTransition {
                from: OrderStatus::Pending,
                to: OrderStatus::Processing
            })
        ));
        assert!(matches!(
            sm.fulfill(serde_json::json!({"code": "ABC"}), t0),
            Err(OrderTransitionError::NotReadyForFulfillment { .. })
        ));

        // Happy path: Pending -> Paid -> Processing -> Delivered.
        sm.transition(OrderStatus::Paid, t0 + Duration::seconds(10), None)
            .unwrap();
        assert!(sm.record().paid_at.is_some());
        sm.transition(OrderStatus::Processing, t0 + Duration::seconds(20), None)
            .unwrap();
        sm.fulfill(
            serde_json::json!([{"code": "GIFT-1234"}]),
            t0 + Duration::seconds(30),
        )
        .unwrap();
        assert_eq!(sm.status(), OrderStatus::Delivered);
        assert!(sm.record().delivered_at.is_some());

        // Double-fulfillment MUST be rejected.
        assert!(matches!(
            sm.fulfill(serde_json::json!([{"code": "GIFT-DUP"}]), t0 + Duration::seconds(40)),
            Err(OrderTransitionError::AlreadyFulfilled { .. })
        ));

        // Delivered cannot revert to Processing or Paid.
        assert!(matches!(
            sm.transition(OrderStatus::Processing, t0 + Duration::seconds(45), None),
            Err(OrderTransitionError::InvalidTransition { .. })
        ));

        // Delivered -> Refunded is allowed; Refunded is strictly terminal.
        sm.refund(
            Some(serde_json::json!({"refund_id": "rf-1"})),
            t0 + Duration::seconds(50),
            Some("supplier refund".into()),
        )
        .unwrap();
        assert_eq!(sm.status(), OrderStatus::Refunded);
        assert!(sm
            .transition(OrderStatus::Delivered, t0 + Duration::seconds(60), None)
            .is_err());

        // Cancelled & Expired are terminal from Pending.
        let mut sm_exp = OrderStateMachine::new("ord-2", t0);
        sm_exp
            .transition(OrderStatus::Expired, t0 + Duration::minutes(30), None)
            .unwrap();
        assert!(sm_exp
            .transition(OrderStatus::Paid, t0 + Duration::minutes(31), None)
            .is_err());

        // Stages helper matches Go buildOrderStages.
        let (stages, curr) = build_order_stages(
            "delivered",
            t0,
            t0 + Duration::seconds(30),
            Some(t0 + Duration::seconds(10)),
            Some(t0 + Duration::seconds(30)),
            "",
        );
        assert_eq!(stages.len(), 4);
        assert_eq!(curr, 3);
        assert_eq!(stages[3].status, "completed");
    }

    // -----------------------------------------------------------------------
    // 5. WebhookVerifier — mandatory HMAC-SHA256 + replay-timestamp verification
    // -----------------------------------------------------------------------

    #[test]
    fn webhook_verifier_enforces_hmac_signature_and_replay_window() {
        let secret = "super-secret-webhook-key-2026";
        let verifier = WebhookVerifier::production(secret);
        let now = sample_time();
        let ts = now.timestamp();
        let body = br#"{"orderId":"CR-98765","order_status":"DONE"}"#;
        let sig = WebhookVerifier::compute_signature(secret, ts, body);

        // Valid signature (raw hex and sha256= prefixed).
        let verified = verifier
            .verify(Some(&sig), Some(&ts.to_string()), body, now)
            .expect("valid webhook");
        assert_eq!(verified.payload.order_id, "CR-98765");
        assert_eq!(verified.payload.status, "DONE");

        let prefixed = format!("sha256={sig}");
        assert!(verifier
            .verify(Some(&prefixed), Some(&ts.to_string()), body, now)
            .is_ok());

        // Missing signature rejected in production.
        assert_eq!(
            verifier.verify(None, Some(&ts.to_string()), body, now),
            Err(WebhookError::MissingSignature)
        );

        // Tampered body or wrong signature rejected.
        let tampered = br#"{"orderId":"CR-98765","order_status":"REFUNDED"}"#;
        assert_eq!(
            verifier.verify(Some(&sig), Some(&ts.to_string()), tampered, now),
            Err(WebhookError::InvalidSignature)
        );

        // Replay attack (stale timestamp > 300s) rejected even with valid HMAC for old ts.
        let stale_ts = ts - 600;
        let stale_sig = WebhookVerifier::compute_signature(secret, stale_ts, body);
        assert!(matches!(
            verifier.verify(Some(&stale_sig), Some(&stale_ts.to_string()), body, now),
            Err(WebhookError::TimestampOutOfRange { .. })
        ));

        // Empty secret refuses all webhooks.
        let unconfigured = WebhookVerifier::production("");
        assert_eq!(
            unconfigured.verify(Some(&sig), Some(&ts.to_string()), body, now),
            Err(WebhookError::NotConfigured)
        );
    }

    // -----------------------------------------------------------------------
    // 6. Settlement mapping, poll priority capping, and circuit breaker
    // -----------------------------------------------------------------------

    #[test]
    fn settlement_mapping_priority_and_circuit_breaker() {
        assert_eq!(map_supplier_status("WAITING_FOR_PAYMENT"), QuoteStatus::AwaitingPayment);
        assert_eq!(map_supplier_status("WaitingForPayment"), QuoteStatus::AwaitingPayment);
        assert_eq!(map_supplier_status("DONE"), QuoteStatus::Fulfilled);
        assert_eq!(map_supplier_status("CANCELED"), QuoteStatus::Expired);
        assert_eq!(map_supplier_status("UNKNOWN_NEW_STATE"), QuoteStatus::ManualReview);
        assert!(is_supplier_terminal("DONE"));
        assert!(is_supplier_paid_or_beyond("PAYMENT_STARTED"));
        assert!(!is_supplier_paid_or_beyond("WAITING_FOR_PAYMENT"));

        // Priority cap: live states never starved by background reconciliation rows.
        let mut due = vec![
            ("bg1", QuoteStatus::Expired),
            ("bg2", QuoteStatus::ManualReview),
            ("live1", QuoteStatus::Delivering),
            ("live2", QuoteStatus::AwaitingPayment),
        ];
        due = sort_and_cap_poll_pass(due, |x| x.1, 2);
        assert_eq!(due, vec![("live1", QuoteStatus::Delivering), ("live2", QuoteStatus::AwaitingPayment)]);

        // Circuit breaker opens on 8th transient failure inside 60s.
        let mut cb = CircuitBreaker::new();
        let now = sample_time();
        for i in 0..7 {
            assert!(!cb.note_transient_failure(now + Duration::seconds(i)));
            assert!(cb.open_until(now + Duration::seconds(i)).is_none());
        }
        assert!(cb.note_transient_failure(now + Duration::seconds(7)));
        assert!(cb.open_until(now + Duration::seconds(8)).is_some());
    }
}
