//! `catalog-market`: Lock-free catalog store, in-memory trigram/token search,
//! market/FX pricing engine, geo resolution, and regex-free E.164 phone validation
//! for the `nimiqshop` Rust backend migration.

pub mod catalog;
pub mod geo;
pub mod market;
pub mod models;
pub mod search;

pub use catalog::{
    clamp_money_label, parse_denomination_label, CatalogEngine, CatalogSnapshot, CatalogSource,
    SiteConfigData, DEFAULT_SEARCH_LIMIT, DEFAULT_TOMBSTONE_TTL_MINS,
};
pub use geo::{
    dial_code_for_country, GeoPolicy, GeoRequestHeaders, GeoService, IpCidr, PhoneValidator,
    ProxyHeaderMode,
};
pub use market::{embedded_usd_per_unit, format_plain_btc, FxSnapshot, MarketEngine, MarketSnapshot};
pub use models::{
    is_emoney_category, Brand, BrandCategory, BrandsResponse, CatalogError, CatalogLimitsResponse,
    CatalogManifest, CatalogRules, CheckPhoneResponse, CurrencyVia, ErApiRatesPayload, Family,
    FilteredBrandsResponse, FxRatesResponse, GeoError, GeoResponse, MarketError, Network,
    NimRateResponse, OrderLimit, PaymentVia, PhoneError, PhoneOperator, PriceQuote, Product,
    QuotePriceCalculation, RangeCap, RichDescription, SearchResultRow, SiteConfigResponse,
    SiteResponse, SupplierOrderLimitPayload, UnavailableResponse, ValueRange, CATEGORY_ESIM,
    KIND_ESIM, KIND_GIFTCARD, KIND_MOBILE_RECHARGE, RANGE_CAP_SUPPLIER_ORDER_LIMIT,
};
pub use search::SearchIndex;

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Utc};
    use std::collections::HashMap;
    use std::net::{IpAddr, Ipv4Addr};
    use std::path::Path;
    use std::time::Instant;

    #[test]
    fn test_seed_catalog_brands_limits_and_products() {
        let market = MarketEngine::new_with_seed();
        let catalog = CatalogEngine::new_with_seed();

        // Default country TR
        let tr = catalog.list_brands(None, &market).expect("TR brands");
        assert_eq!(tr.country_code, "TR");
        assert!(!tr.categories.is_empty());

        // Kind filtering: mobile_recharge must exclude e-sim, esim must include only e-sim
        let topups = catalog
            .list_brands_by_kind(Some("TR"), "mobile_recharge", &market)
            .expect("mobile_recharge");
        assert!(topups.categories.iter().all(|c| c.category != "e-sim"));
        assert!(!topups.categories.is_empty());

        let esims = catalog
            .list_brands_by_kind(Some("TR"), "esim", &market)
            .expect("esim");
        assert_eq!(esims.categories.len(), 1);
        assert_eq!(esims.categories[0].category, "e-sim");

        // Invalid kind rejected
        assert!(matches!(
            catalog.list_brands_by_kind(Some("TR"), "crypto", &market),
            Err(CatalogError::InvalidKind)
        ));

        // US Walmart $500 max is clamped by default 100 EUR Lightning ceiling (~$102)
        let us = catalog.list_brands(Some("US"), &market).expect("US brands");
        let walmart = us
            .categories
            .iter()
            .flat_map(|c| c.brands.iter())
            .find(|b| b.family == "Walmart")
            .expect("Walmart present");
        assert_eq!(walmart.max, "$102");

        // Percent-encoded product lookup ("App%20Store%20%26%20iTunes")
        let fams = catalog
            .get_products("App%20Store%20%26%20iTunes", "US", &market)
            .expect("App Store family");
        assert_eq!(fams.len(), 1);
        assert_eq!(fams[0].family, "App Store & iTunes");
        let range = fams[0].products[0].range.as_ref().expect("dynamic range");
        assert!(range.max <= 103.0);
        assert!(range.cap.is_some());

        // Catalog limits JSON shape
        let limits = catalog.catalog_limits(&market);
        assert!(limits.supplier_order_limit.enabled);
        assert_eq!(limits.supplier_order_limit.currency, "EUR");
        assert_eq!(limits.supplier_order_limit.face_caps.get("EUR"), Some(&95.0));
        assert!(limits.supplier_order_limit.unpaid_orders_count);
        assert_eq!(limits.supplier_order_limit.scope, "delivery_email");
    }

    #[test]
    fn test_catalog_loads_from_disk_and_falls_back_on_empty_dir() {
        let market = MarketEngine::new_with_seed();
        let tmp = tempfile::tempdir().expect("tempdir");

        // Empty dir -> built-in seed fallback
        let engine = CatalogEngine::load_from_dir(tmp.path()).expect("fallback seed");
        assert_eq!(engine.snapshot().source, CatalogSource::BuiltInSeed);

        // Write a real brands/US.json file and reload atomically
        let brands_dir = tmp.path().join("brands");
        std::fs::create_dir_all(&brands_dir).unwrap();
        let sample = r#"{
            "country_code": "US",
            "categories": [
                {
                    "kind": "giftcard",
                    "category": "gaming",
                    "brands": [
                        {
                            "family": "Nintendo eShop",
                            "brand_id": "nintendo-us",
                            "min": "$10",
                            "max": "$100",
                            "category": "gaming",
                            "kind": "giftcard",
                            "is_out_of_stock": false,
                            "country_code": "US"
                        },
                        {
                            "family": "Secret E-Money Voucher",
                            "brand_id": "emoney-us",
                            "min": "$10",
                            "max": "$50",
                            "category": "e-money",
                            "kind": "giftcard",
                            "is_out_of_stock": false,
                            "country_code": "US"
                        }
                    ]
                }
            ]
        }"#;
        std::fs::write(brands_dir.join("US.json"), sample).unwrap();

        let count = engine.reload_from_dir(tmp.path()).expect("reload from disk");
        assert_eq!(count, 2);
        assert!(matches!(engine.snapshot().source, CatalogSource::Disk(_)));

        // E-money must be stripped on public endpoints
        let us = engine.list_brands(Some("US"), &market).expect("US");
        let names: Vec<&str> = us
            .categories
            .iter()
            .flat_map(|c| c.brands.iter().map(|b| b.family.as_str()))
            .collect();
        assert_eq!(names, vec!["Nintendo eShop"]);
    }

    #[test]
    fn test_real_repo_public_catalog_disk_load_and_sub_ms_search() {
        let repo_catalog = Path::new(
            "/working_dir/c_0d5a1c40f4dd0c52/artifacts/file_generation/ttl=63d/intermediate/nimiqshop/nimiqshop-cb96141803bc989922e77796b67d772394f64db9/public/data/catalog",
        );
        if !repo_catalog.is_dir() {
            return;
        }
        let engine = CatalogEngine::load_from_dir(repo_catalog).expect("load repo catalog");
        assert!(engine.snapshot().country_count() >= 50);
        assert!(engine.snapshot().indexed_brand_count() >= 5_000);

        let start = Instant::now();
        let hits = engine.search("amazon", Some("US")).expect("search amazon");
        let elapsed = start.elapsed();
        assert!(!hits.is_empty());
        assert!(
            hits.iter().any(|r| r.family.to_lowercase().contains("amazon")),
            "expected Amazon in results"
        );
        assert!(
            elapsed.as_millis() < 50,
            "search took unexpectedly long: {elapsed:?}"
        );
    }

    #[test]
    fn test_fast_search_ranking_rules_and_tombstones() {
        let catalog = CatalogEngine::new_with_seed();

        // Trigram search (len >= 3)
        let res = catalog.search("ama", Some("TR")).expect("trigram search");
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].family, "Amazon.com.tr");

        // Short 2-char search fallback
        let short = catalog.search("st", Some("TR")).expect("short search");
        assert!(short.iter().any(|r| r.family == "Steam"));

        // Tombstone marks unavailable and hides when out_of_stock_policy="hide"
        catalog.mark_family_missing("Steam", "TR", Duration::minutes(45));
        let unavail = catalog.unavailable_families("TR").expect("unavailable");
        assert_eq!(unavail.families, vec!["steam"]);

        let mut rules = CatalogRules::default();
        rules.out_of_stock_policy = "hide".to_string();
        catalog.set_rules(rules);
        let after_hide = catalog.search("steam", Some("TR")).expect("hidden search");
        assert!(after_hide.is_empty());

        catalog.clear_family_missing("Steam", "TR");
        let after_clear = catalog.search("steam", Some("TR")).expect("restored search");
        assert_eq!(after_clear.len(), 1);
    }

    #[test]
    fn test_market_price_calculation_margin_and_staleness() {
        let market = MarketEngine::new().with_stale_threshold_secs(60);

        // Cold boot -> WarmingUp
        assert!(market.is_stale());
        assert!(matches!(market.nim_rate_response(), Err(MarketError::WarmingUp)));

        // Update live rates
        let now = Utc::now();
        market
            .update_rates(0.002, 100_000.0, 4, 3, now)
            .expect("update rates");
        assert!(!market.is_stale());

        let nim_resp = market.nim_rate_response().expect("nim rate");
        assert!((nim_resp.usd_per_nim - 0.002).abs() < 1e-12);
        assert_eq!(nim_resp.usd_per_btc, Some(100_000.0));
        assert!(nim_resp.cached);

        // Quote price: 100 EUR face value @ 1.08 USD/EUR = $108, +5% margin = $113.40
        // BTC = 113.40 / 100_000 = 0.001134 BTC; NIM = 113.40 / 0.002 = 56,700 NIM
        let calc = market
            .compute_quote_price("Amazon.de", "DE", 100.0, "EUR", Some(5.0), true)
            .expect("compute quote price");
        assert!((calc.face_value_usd - 108.0).abs() < 1e-9);
        assert!((calc.total_usd - 113.4).abs() < 1e-9);
        assert!((calc.total_eur - 105.0).abs() < 1e-9);
        assert_eq!(calc.btc_amount_str, "0.001134");
        assert_eq!(calc.estimated_nim, 56_700);
        assert!(!calc.stale);
        assert!(calc.price_quote.mock);
        assert_eq!(calc.price_quote.coin, "BTC");
        assert_eq!(calc.price_quote.coin_amount, "0.001134");

        // Simulate stale snapshot (older than 60s)
        let mut stale_snap = (*market.market_snapshot()).clone();
        stale_snap.updated_at = Utc::now() - Duration::seconds(120);
        market.swap_market_snapshot(stale_snap);
        assert!(market.is_stale());
        let stale_calc = market
            .compute_quote_price("Amazon.de", "DE", 50.0, "EUR", None, false)
            .expect("stale calc still works");
        assert!(stale_calc.stale);
    }

    #[test]
    fn test_fx_er_api_inversion_and_sanity_checks() {
        let market = MarketEngine::new();
        let initial = market.fx_rates_response();
        assert_eq!(initial.base, "USD");
        assert_eq!(initial.live_source, "embedded");
        assert!(initial.usd_per_unit.len() >= 150);

        // Reject partial payload (< 50 currencies)
        let too_small = br#"{"result":"success","base_code":"USD","rates":{"USD":1,"TRY":40}}"#;
        assert!(matches!(
            market.update_fx_from_er_api_json(too_small, "test"),
            Err(MarketError::FxRejected(_))
        ));

        // Build valid 60-currency ER-API payload (units per 1 USD -> must invert to USD per 1 unit)
        let mut rates_map = HashMap::new();
        rates_map.insert("USD".to_string(), 1.0);
        rates_map.insert("EUR".to_string(), 0.90);
        rates_map.insert("TRY".to_string(), 40.0);
        for i in 0..57 {
            let c1 = (b'A' + (i / 26) as u8) as char;
            let c2 = (b'A' + (i % 26) as u8) as char;
            rates_map.insert(format!("X{c1}{c2}"), 2.0 + i as f64);
        }
        let body = serde_json::json!({
            "result": "success",
            "base_code": "USD",
            "time_last_update_unix": Utc::now().timestamp(),
            "rates": rates_map
        });
        let accepted = market
            .update_fx_from_er_api_json(body.to_string().as_bytes(), "open.er-api.com")
            .expect("valid ER-API update");
        assert_eq!(accepted, 60);

        // TRY = 40 per USD -> 0.025 USD per TRY
        let try_usd = market.usd_per_unit("TRY").expect("TRY rate");
        assert!((try_usd - 0.025).abs() < 1e-12);

        let fx_resp = market.fx_rates_response();
        assert_eq!(fx_resp.live_source, "open.er-api.com");
        assert_eq!(fx_resp.live_currencies, Some(60));
        assert!(fx_resp.live_observed_at.is_some());
    }

    #[test]
    fn test_phone_validator_e164_and_check_phone() {
        // Strict validation
        assert!(PhoneValidator::validate("+905551234567").is_ok());
        assert!(PhoneValidator::validate("+14155551234").is_ok());
        assert_eq!(PhoneValidator::validate("905551234567"), Err(PhoneError::InvalidE164));
        assert_eq!(PhoneValidator::validate("+0123456789"), Err(PhoneError::InvalidE164));
        assert_eq!(PhoneValidator::validate("+1234567"), Err(PhoneError::InvalidE164));

        // Normalization: formatted international, 00 prefix, TR national 0-prefix, IT keep-zero
        assert_eq!(
            PhoneValidator::normalize("+90 (555) 123-45.67", None),
            Ok("+905551234567".to_string())
        );
        assert_eq!(
            PhoneValidator::normalize("0090 555 123 45 67", None),
            Ok("+905551234567".to_string())
        );
        assert_eq!(
            PhoneValidator::normalize("0555 123 45 67", Some("TR")),
            Ok("+905551234567".to_string())
        );
        assert_eq!(
            PhoneValidator::normalize("06 1234 5678", Some("IT")),
            Ok("+390612345678".to_string())
        );

        // Fail closed on bare national number or invalid chars or oversized input
        assert_eq!(
            PhoneValidator::normalize("5551234567", Some("TR")),
            Err(PhoneError::NeedCountryCode)
        );
        assert_eq!(
            PhoneValidator::normalize("+90555abc4567", Some("TR")),
            Err(PhoneError::InvalidChars)
        );
        let huge = format!("+{}", "9".repeat(100));
        assert_eq!(PhoneValidator::normalize(&huge, None), Err(PhoneError::InvalidE164));

        // End-to-end check-phone via CatalogEngine
        let market = MarketEngine::new_with_seed();
        let catalog = CatalogEngine::new_with_seed();
        let check = catalog
            .check_phone("0555 123 45 67", Some("TR"), &market)
            .expect("check phone");
        assert_eq!(check.phone_number, "+905551234567");
        assert!(check.supported);
        assert!(check.operators.iter().any(|o| o.name == "Turkcell"));
    }

    #[test]
    fn test_geo_service_and_site_config() {
        // Direct mode ignores forwarded headers
        let direct = GeoService::default();
        let headers = GeoRequestHeaders {
            x_forwarded_for: vec!["1.2.3.4"],
            cf_ipcountry: Some("US"),
            country_hint_header: Some("de"),
            client_ip_hint_header: Some("8.8.8.8"),
            ..Default::default()
        };
        let resp = direct
            .resolve(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), &headers)
            .expect("direct geo");
        assert_eq!(resp.ip, "93.184.216.34");
        assert_eq!(resp.country, "");
        assert!(!resp.cloudflare);
        assert_eq!(resp.country_hint, "DE");
        assert_eq!(resp.ip_hint, "8.8.8.8");

        // Trusted proxy with CF-Ray + CF-IPCountry peels right-to-left
        let proxied = GeoService::new(GeoPolicy {
            trust_proxy: true,
            trusted_proxy_cidrs: vec![IpCidr::parse("127.0.0.0/8").unwrap()],
            header_mode: ProxyHeaderMode::Forwarded,
            shared_secret: None,
        });
        let p_headers = GeoRequestHeaders {
            x_forwarded_for: vec!["1.1.1.1, 127.0.0.1"],
            cf_ray: Some("8abc-IST"),
            cf_ipcountry: Some("TR"),
            client_ip_hint_header: Some("240.0.0.1"), // Pseudo IPv4 must be rejected
            ..Default::default()
        };
        let presp = proxied
            .resolve(IpAddr::V4(Ipv4Addr::LOCALHOST), &p_headers)
            .expect("proxied geo");
        assert_eq!(presp.ip, "1.1.1.1");
        assert_eq!(presp.country, "TR");
        assert!(presp.cloudflare);
        assert_eq!(presp.ip_hint, "");

        // Site & SiteConfig
        let catalog = CatalogEngine::new_with_seed();
        catalog.set_site_config(SiteConfigData {
            site_host: "shop.nimiq.com".to_string(),
            site_name: "shop.nimiq.com".to_string(),
            site_url: "https://shop.nimiq.com".to_string(),
            burn_nim_address: "NQ00 0000 0000 0000 0000 0000 0000 0000 0000".to_string(),
        });
        assert_eq!(catalog.site().host, "shop.nimiq.com");
        assert_eq!(
            catalog.site_config().burn_nim_address,
            "NQ00 0000 0000 0000 0000 0000 0000 0000 0000"
        );
    }
}
