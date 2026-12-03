//! Lock-free `ArcSwap` catalog store (`CatalogEngine`), disk loader, built-in seed catalog,
//! rule filtering, denomination clamping, tombstones, and site metadata.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arc_swap::ArcSwap;
use chrono::{DateTime, Duration, Utc};

use crate::geo::{GeoService, PhoneValidator};
use crate::market::MarketEngine;
use crate::models::{
    is_emoney_category, Brand, BrandCategory, BrandsResponse, CatalogError, CatalogLimitsResponse,
    CatalogManifest, CatalogRules, CheckPhoneResponse, CurrencyVia, Family, FilteredBrandsResponse,
    Network, OrderLimit, PaymentVia, PhoneOperator, Product, SearchResultRow, SiteConfigResponse,
    SiteResponse, SupplierOrderLimitPayload, UnavailableResponse, ValueRange, CATEGORY_ESIM,
    KIND_ESIM, KIND_GIFTCARD, KIND_MOBILE_RECHARGE,
};
use crate::search::SearchIndex;

/// Default tombstone TTL matching `missingFamilyTTL` in `catalog_handlers.go`.
pub const DEFAULT_TOMBSTONE_TTL_MINS: i64 = 45;

/// Default max search rows matching `catalog_handlers.go`.
pub const DEFAULT_SEARCH_LIMIT: usize = 50;

/// Origin of the active `CatalogSnapshot`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogSource {
    Disk(PathBuf),
    BuiltInSeed,
}

/// Site branding & config backing `GET /api/site` and `GET /api/site-config`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteConfigData {
    pub site_host: String,
    pub site_name: String,
    pub site_url: String,
    pub burn_nim_address: String,
}

impl Default for SiteConfigData {
    fn default() -> Self {
        Self {
            site_host: "shop.nimiqbase.com".to_string(),
            site_name: "shop.nimiqbase.com".to_string(),
            site_url: "https://shop.nimiqbase.com".to_string(),
            burn_nim_address: String::new(),
        }
    }
}

/// Immutable catalog snapshot swapped atomically via `ArcSwap`.
#[derive(Debug)]
pub struct CatalogSnapshot {
    pub countries: HashMap<String, BrandsResponse>,
    pub families: HashMap<(String, String), Vec<Family>>,
    pub payment_vias: Vec<PaymentVia>,
    pub search_index: SearchIndex,
    pub source: CatalogSource,
    pub loaded_at: DateTime<Utc>,
    pub manifest: Option<CatalogManifest>,
}

impl CatalogSnapshot {
    /// Builds an immutable `CatalogSnapshot` and its in-memory trigram/token `SearchIndex`.
    pub fn from_parts(
        countries: HashMap<String, BrandsResponse>,
        families: HashMap<(String, String), Vec<Family>>,
        payment_vias: Vec<PaymentVia>,
        source: CatalogSource,
        manifest: Option<CatalogManifest>,
    ) -> Self {
        let search_index = SearchIndex::build(countries.iter());
        Self {
            countries,
            families,
            payment_vias,
            search_index,
            source,
            loaded_at: Utc::now(),
            manifest,
        }
    }

    pub fn country_count(&self) -> usize {
        self.countries.len()
    }

    pub fn indexed_brand_count(&self) -> usize {
        self.search_index.total_docs()
    }
}

/// Lock-free catalog engine backed by `ArcSwap` snapshots.
///
/// All read paths (`/api/catalog/brands`, `/api/catalog/products`, `/api/catalog/search`,
/// `/api/catalog/limits`, `/api/catalog/unavailable`, `/api/catalog/payment-vias`,
/// `/api/catalog/check-phone`, `/api/site`, `/api/site-config`) perform zero disk I/O
/// and zero mutex locking.
#[derive(Debug)]
pub struct CatalogEngine {
    snapshot: ArcSwap<CatalogSnapshot>,
    rules: ArcSwap<CatalogRules>,
    order_limit: ArcSwap<OrderLimit>,
    tombstones: ArcSwap<HashMap<String, DateTime<Utc>>>,
    site: ArcSwap<SiteConfigData>,
}

impl Default for CatalogEngine {
    fn default() -> Self {
        Self::new_with_seed()
    }
}

impl CatalogEngine {
    /// Creates a `CatalogEngine` populated with the realistic built-in seed catalog.
    pub fn new_with_seed() -> Self {
        let snap = build_seed_snapshot();
        Self::from_snapshot(snap)
    }

    /// Creates a `CatalogEngine` from an explicit `CatalogSnapshot`.
    pub fn from_snapshot(snapshot: CatalogSnapshot) -> Self {
        Self {
            snapshot: ArcSwap::from_pointee(snapshot),
            rules: ArcSwap::from_pointee(CatalogRules::default()),
            order_limit: ArcSwap::from_pointee(OrderLimit::default_lightning()),
            tombstones: ArcSwap::from_pointee(HashMap::new()),
            site: ArcSwap::from_pointee(SiteConfigData::default()),
        }
    }

    /// Loads catalog JSON files from `dir` (supporting `public/data/catalog` layout with
    /// `brands/*.json`, optional `manifest.json`, optional `families/*.json`, and optional
    /// `payment_vias.json`). Falls back to the built-in seed catalog if `dir` does not exist
    /// or contains no country brand files.
    pub fn load_from_dir(dir: impl AsRef<Path>) -> Result<Self, CatalogError> {
        let snap = load_snapshot_from_dir(dir.as_ref())?;
        Ok(Self::from_snapshot(snap))
    }

    /// Reloads catalog JSON from `dir` and atomically swaps the live snapshot.
    /// Returns the number of indexed brand documents in the new snapshot.
    pub fn reload_from_dir(&self, dir: impl AsRef<Path>) -> Result<usize, CatalogError> {
        let snap = load_snapshot_from_dir(dir.as_ref())?;
        let count = snap.indexed_brand_count();
        self.snapshot.store(Arc::new(snap));
        Ok(count)
    }

    /// Atomically swaps in a pre-built `CatalogSnapshot`.
    pub fn swap_snapshot(&self, snapshot: CatalogSnapshot) {
        self.snapshot.store(Arc::new(snapshot));
    }

    /// Returns a lock-free handle to the current `CatalogSnapshot`.
    pub fn snapshot(&self) -> Arc<CatalogSnapshot> {
        self.snapshot.load_full()
    }

    /// Updates the live operator `CatalogRules` (normalized before storing).
    pub fn set_rules(&self, mut rules: CatalogRules) {
        rules.normalize();
        self.rules.store(Arc::new(rules));
    }

    /// Returns the current operator `CatalogRules` (without process order-limit folded in).
    pub fn rules(&self) -> Arc<CatalogRules> {
        self.rules.load_full()
    }

    /// Updates the supplier per-order ceiling (`OrderLimit`).
    pub fn set_order_limit(&self, limit: OrderLimit) {
        self.order_limit.store(Arc::new(limit));
    }

    /// Returns the current `OrderLimit`.
    pub fn order_limit(&self) -> Arc<OrderLimit> {
        self.order_limit.load_full()
    }

    /// Computes effective request rules by folding the active `OrderLimit` into `CatalogRules`.
    pub fn effective_rules(&self, fx: &MarketEngine) -> CatalogRules {
        let mut rules = (**self.rules.load()).clone();
        let limit = **self.order_limit.load();
        let eur_usd = fx.usd_per_unit("EUR").unwrap_or(1.08);
        limit.apply(&mut rules, eur_usd);
        rules
    }

    /* ---------------------------- Tombstones ----------------------------- */

    /// Marks a `(family, country)` pair as temporarily out of stock / missing for `ttl`.
    pub fn mark_family_missing(&self, family: &str, country: &str, ttl: Duration) {
        let key = tombstone_key(family, country);
        if key.starts_with('|') {
            return;
        }
        let until = Utc::now() + ttl;
        let cur = self.tombstones.load();
        let mut next = (**cur).clone();
        next.insert(key, until);
        self.tombstones.store(Arc::new(next));
    }

    /// Clears a tombstone when a family serves products again.
    pub fn clear_family_missing(&self, family: &str, country: &str) {
        let key = tombstone_key(family, country);
        let cur = self.tombstones.load();
        if !cur.contains_key(&key) {
            return;
        }
        let mut next = (**cur).clone();
        next.remove(&key);
        self.tombstones.store(Arc::new(next));
    }

    /// Returns active tombstoned families for a country (`GET /api/catalog/unavailable?country=XX`).
    pub fn unavailable_families(&self, country: &str) -> Result<UnavailableResponse, CatalogError> {
        let cc = normalize_country_strict(country)?;
        let suffix = format!("|{cc}");
        let now = Utc::now();
        let map = self.tombstones.load();
        let mut families: Vec<String> = map
            .iter()
            .filter_map(|(k, &until)| {
                if now < until {
                    k.strip_suffix(&suffix).map(str::to_string)
                } else {
                    None
                }
            })
            .collect();
        families.sort();
        Ok(UnavailableResponse {
            country: cc,
            families,
        })
    }

    fn active_tombstone_set(&self) -> HashSet<String> {
        let now = Utc::now();
        self.tombstones
            .load()
            .iter()
            .filter_map(|(k, &until)| if now < until { Some(k.clone()) } else { None })
            .collect()
    }

    /* ------------------------------ Brands ------------------------------- */

    /// Public `GET /api/catalog/brands?country=XX` (defaults to `"TR"`).
    /// Applies tombstones, operator rules, e-money exclusion, and `max` label clamping.
    pub fn list_brands(
        &self,
        country: Option<&str>,
        fx: &MarketEngine,
    ) -> Result<BrandsResponse, CatalogError> {
        let cc = normalize_country_or_default(country)?;
        let snap = self.snapshot.load();
        let raw = resolve_country_brands(&snap, &cc)?;
        let rules = self.effective_rules(fx);
        let tombstoned = self.active_tombstone_set();
        let with_oos = apply_tombstones(raw, &cc, &tombstoned);
        let mut filtered = filter_brands(&rules, &with_oos, fx);
        clamp_brand_maxima(&rules, &mut filtered, fx);
        Ok(filtered)
    }

    /// Public `GET /api/catalog/brands?country=XX&kind=giftcard|mobile_recharge|esim`.
    pub fn list_brands_by_kind(
        &self,
        country: Option<&str>,
        kind: &str,
        fx: &MarketEngine,
    ) -> Result<FilteredBrandsResponse, CatalogError> {
        let kind_norm = kind.trim().to_ascii_lowercase();
        if kind_norm != KIND_GIFTCARD && kind_norm != KIND_MOBILE_RECHARGE && kind_norm != KIND_ESIM
        {
            return Err(CatalogError::InvalidKind);
        }
        let filtered = self.list_brands(country, fx)?;
        let categories = filtered
            .categories
            .into_iter()
            .filter(|c| {
                let mut m = c.kind == kind_norm
                    || c.category == kind_norm
                    || (c.category == CATEGORY_ESIM && kind_norm == KIND_ESIM);
                if kind_norm == KIND_MOBILE_RECHARGE && c.category == CATEGORY_ESIM {
                    m = false;
                }
                m
            })
            .collect();
        Ok(FilteredBrandsResponse { categories })
    }

    /// Admin `GET /api/admin/catalog/brands` — raw directory without rule filtering or tombstones.
    pub fn admin_list_brands(&self, country: Option<&str>) -> Result<BrandsResponse, CatalogError> {
        let cc = normalize_country_or_default(country)?;
        let snap = self.snapshot.load();
        Ok(resolve_country_brands(&snap, &cc)?.clone())
    }

    /* ----------------------------- Products ------------------------------ */

    /// Public `GET /api/catalog/products/{productId}?country=XX` or `?family=...&country=XX`.
    pub fn get_products(
        &self,
        product_id_or_family: &str,
        country: &str,
        fx: &MarketEngine,
    ) -> Result<Vec<Family>, CatalogError> {
        let decoded = percent_decode(product_id_or_family.trim());
        if decoded.is_empty() {
            return Err(CatalogError::MissingFamily);
        }
        let cc = normalize_country_strict(country)?;
        let snap = self.snapshot.load();
        let raw_fams = lookup_families(&snap, &cc, &decoded).ok_or(CatalogError::ProductNotFound)?;
        let rules = self.effective_rules(fx);
        let filtered = filter_families(&rules, &raw_fams, fx);
        if filtered.is_empty() {
            return Err(CatalogError::ProductNotFound);
        }
        Ok(filtered)
    }

    /// Unfiltered admin variant of `get_products`.
    pub fn admin_get_products(
        &self,
        product_id_or_family: &str,
        country: &str,
    ) -> Result<Vec<Family>, CatalogError> {
        let decoded = percent_decode(product_id_or_family.trim());
        if decoded.is_empty() {
            return Err(CatalogError::MissingFamily);
        }
        let cc = normalize_country_strict(country)?;
        let snap = self.snapshot.load();
        lookup_families(&snap, &cc, &decoded).ok_or(CatalogError::ProductNotFound)
    }

    /* ------------------------------ Limits ------------------------------- */

    /// Builds the exact `GET /api/catalog/limits` response.
    pub fn catalog_limits(&self, fx: &MarketEngine) -> CatalogLimitsResponse {
        let limit = **self.order_limit.load();
        let eur_usd = fx.usd_per_unit("EUR").unwrap_or(1.08);
        let mut face_caps = BTreeMap::new();
        if limit.enabled() {
            for (code, rate) in fx.fx_table() {
                let cap = limit.face_cap_in(&code, eur_usd, Some(rate));
                if cap >= 1.0 {
                    face_caps.insert(code, cap);
                }
            }
        }
        CatalogLimitsResponse {
            supplier_order_limit: SupplierOrderLimitPayload {
                enabled: limit.enabled(),
                currency: "EUR".to_string(),
                total_eur: limit.total_eur,
                daily_eur: limit.daily_eur,
                monthly_eur: limit.monthly_eur,
                margin_pct: limit.margin_pct,
                face_caps,
                unpaid_orders_count: true,
                scope: "delivery_email".to_string(),
            },
        }
    }

    /* --------------------------- Payment Vias ---------------------------- */

    /// Builds `GET /api/catalog/payment-vias`.
    pub fn payment_vias(&self) -> Vec<PaymentVia> {
        self.snapshot.load().payment_vias.clone()
    }

    /* ------------------------------ Search ------------------------------- */

    /// Sub-millisecond lock-free `GET /api/catalog/search?q=...&country=XX`.
    pub fn search(
        &self,
        query: &str,
        country: Option<&str>,
    ) -> Result<Vec<SearchResultRow>, CatalogError> {
        let q = query.trim();
        if q.is_empty() || q.len() > 100 {
            return Err(CatalogError::InvalidSearchQuery);
        }
        let cc = normalize_country_or_default(country)?;
        let snap = self.snapshot.load();
        let rules = self.rules.load();
        let tombstoned = self.active_tombstone_set();
        Ok(snap.search_index.search(
            q,
            Some(&cc),
            &rules,
            &tombstoned,
            DEFAULT_SEARCH_LIMIT,
        ))
    }

    /* ---------------------------- Check Phone ---------------------------- */

    /// Builds `GET /api/catalog/check-phone?phone_number=...&country=XX`.
    pub fn check_phone(
        &self,
        raw_phone: &str,
        country: Option<&str>,
        fx: &MarketEngine,
    ) -> Result<CheckPhoneResponse, CatalogError> {
        let normalized = PhoneValidator::normalize(raw_phone, country)?;
        let mut operators = Vec::new();
        if let Some(cc) = country.map(|c| c.trim().to_ascii_uppercase()) {
            if cc.len() == 2 {
                if let Ok(filtered) = self.list_brands(Some(&cc), fx) {
                    for cat in filtered.categories {
                        if cat.kind != KIND_MOBILE_RECHARGE || cat.category == CATEGORY_ESIM {
                            continue;
                        }
                        for b in cat.brands {
                            operators.push(PhoneOperator {
                                id: b.family.clone(),
                                name: b.family,
                            });
                        }
                    }
                }
            }
        }
        let supported = !operators.is_empty();
        Ok(CheckPhoneResponse {
            phone_number: normalized,
            operators,
            supported,
            note: "operator support is validated by the supplier at order time".to_string(),
        })
    }

    /* ------------------------- Site & Site Config ------------------------ */

    pub fn set_site_config(&self, cfg: SiteConfigData) {
        self.site.store(Arc::new(cfg));
    }

    /// Builds `GET /api/site`.
    pub fn site(&self) -> SiteResponse {
        let cfg = self.site.load();
        SiteResponse {
            host: cfg.site_name.clone(),
            name: cfg.site_name.clone(),
            url: cfg.site_url.clone(),
        }
    }

    /// Builds `GET /api/site-config`.
    pub fn site_config(&self) -> SiteConfigResponse {
        let cfg = self.site.load();
        SiteConfigResponse {
            site_host: cfg.site_host.clone(),
            site_name: cfg.site_name.clone(),
            burn_nim_address: cfg.burn_nim_address.clone(),
        }
    }
}

/* =========================== Disk Loader ================================= */

fn load_snapshot_from_dir(dir: &Path) -> Result<CatalogSnapshot, CatalogError> {
    if !dir.exists() || !dir.is_dir() {
        return Ok(build_seed_snapshot());
    }

    let manifest_path = dir.join("manifest.json");
    let manifest: Option<CatalogManifest> = if manifest_path.is_file() {
        let raw = fs::read_to_string(&manifest_path)?;
        serde_json::from_str(&raw).ok()
    } else {
        None
    };

    let brands_dir = if dir.join("brands").is_dir() {
        dir.join("brands")
    } else {
        dir.to_path_buf()
    };

    let mut countries: HashMap<String, BrandsResponse> = HashMap::new();
    if brands_dir.is_dir() {
        for entry in fs::read_dir(&brands_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if stem.eq_ignore_ascii_case("manifest") || stem.eq_ignore_ascii_case("payment_vias") {
                continue;
            }
            let raw = fs::read_to_string(&path)?;
            if let Ok(mut resp) = serde_json::from_str::<BrandsResponse>(&raw) {
                let key = if stem.eq_ignore_ascii_case("_global") {
                    "_GLOBAL".to_string()
                } else {
                    let cc = if resp.country_code.is_empty() {
                        stem.to_ascii_uppercase()
                    } else {
                        resp.country_code.trim().to_ascii_uppercase()
                    };
                    resp.country_code = cc.clone();
                    cc
                };
                if !resp.categories.is_empty() {
                    countries.insert(key, resp);
                }
            }
        }
    }

    if countries.is_empty() {
        return Ok(build_seed_snapshot());
    }

    let mut families: HashMap<(String, String), Vec<Family>> = HashMap::new();
    let families_dir = dir.join("families");
    if families_dir.is_dir() {
        for entry in fs::read_dir(&families_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let raw = fs::read_to_string(&path)?;
            if let Ok(fams) = serde_json::from_str::<Vec<Family>>(&raw) {
                for fam in fams {
                    let key = (
                        fam.country_code.trim().to_ascii_uppercase(),
                        fam.family.trim().to_lowercase(),
                    );
                    families.entry(key).or_default().push(fam);
                }
            }
        }
    }

    let vias_path = dir.join("payment_vias.json");
    let payment_vias: Vec<PaymentVia> = if vias_path.is_file() {
        let raw = fs::read_to_string(&vias_path)?;
        serde_json::from_str(&raw).unwrap_or_else(|_| default_payment_vias())
    } else {
        default_payment_vias()
    };

    Ok(CatalogSnapshot::from_parts(
        countries,
        families,
        payment_vias,
        CatalogSource::Disk(dir.to_path_buf()),
        manifest,
    ))
}

/* =========================== Filtering Helpers =========================== */

fn tombstone_key(family: &str, country: &str) -> String {
    format!(
        "{}|{}",
        family.trim().to_lowercase(),
        country.trim().to_ascii_uppercase()
    )
}

fn normalize_country_strict(country: &str) -> Result<String, CatalogError> {
    let cc = country.trim().to_ascii_uppercase();
    if cc.len() != 2 || !cc.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(CatalogError::InvalidCountry);
    }
    Ok(cc)
}

fn normalize_country_or_default(country: Option<&str>) -> Result<String, CatalogError> {
    match country {
        None => Ok("TR".to_string()),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Ok("TR".to_string())
            } else {
                normalize_country_strict(trimmed)
            }
        }
    }
}

fn resolve_country_brands<'a>(
    snap: &'a CatalogSnapshot,
    cc: &str,
) -> Result<&'a BrandsResponse, CatalogError> {
    snap.countries
        .get(cc)
        .or_else(|| snap.countries.get("_GLOBAL"))
        .ok_or(CatalogError::CatalogUnavailable)
}

fn apply_tombstones(
    resp: &BrandsResponse,
    country: &str,
    tombstoned: &HashSet<String>,
) -> BrandsResponse {
    let mut out = BrandsResponse {
        country_code: resp.country_code.clone(),
        categories: Vec::with_capacity(resp.categories.len()),
    };
    for cat in &resp.categories {
        let mut brands = Vec::with_capacity(cat.brands.len());
        for b in &cat.brands {
            let mut copy = b.clone();
            if tombstoned.contains(&tombstone_key(&copy.family, country)) {
                copy.is_out_of_stock = true;
            }
            brands.push(copy);
        }
        out.categories.push(BrandCategory {
            kind: cat.kind.clone(),
            category: cat.category.clone(),
            brands,
        });
    }
    out
}

fn filter_brands(rules: &CatalogRules, input: &BrandsResponse, fx: &MarketEngine) -> BrandsResponse {
    if !rules.country_visible(&input.country_code) {
        return BrandsResponse {
            country_code: input.country_code.clone(),
            categories: Vec::new(),
        };
    }

    // Collect families that appear in any e-money category so duplicates are also dropped.
    let mut emoney_blocked: HashSet<String> = HashSet::new();
    for cat in &input.categories {
        for b in &cat.brands {
            if is_emoney_category(&cat.category) || is_emoney_category(&b.category) {
                emoney_blocked.insert(clean_family_name(&b.family).to_lowercase());
            }
        }
    }

    let mut categories = Vec::new();
    for cat in &input.categories {
        if rules.is_kind_banned(&cat.kind) || rules.is_category_banned(&cat.category) {
            continue;
        }
        let mut brands = Vec::new();
        for b in &cat.brands {
            let clean_name = clean_family_name(&b.family);
            if emoney_blocked.contains(&clean_name.to_lowercase()) {
                continue;
            }
            if !brand_visible(rules, b, fx) {
                continue;
            }
            let mut kept = b.clone();
            kept.family = clean_name;
            kept.logo_url = clean_logo_url(&kept.logo_url);
            kept.logo_base_url = clean_logo_url(&kept.logo_base_url);
            brands.push(kept);
        }
        if !brands.is_empty() {
            categories.push(BrandCategory {
                kind: cat.kind.clone(),
                category: cat.category.clone(),
                brands,
            });
        }
    }

    BrandsResponse {
        country_code: input.country_code.clone(),
        categories,
    }
}

fn brand_visible(rules: &CatalogRules, b: &Brand, fx: &MarketEngine) -> bool {
    if rules.is_family_hidden(&b.family)
        || rules.is_category_banned(&b.category)
        || rules.is_kind_banned(&b.kind)
    {
        return false;
    }
    if rules.hide_out_of_stock() && b.is_out_of_stock {
        return false;
    }
    if rules.max_face_value_usd > 0.0 {
        if let Some((val, code)) = parse_denomination_label(&b.min) {
            if val > 0.0 && fx.currency_known(&code) && fx.to_usd(val, &code) > rules.max_face_value_usd {
                return false;
            }
        }
    }
    true
}

fn clamp_brand_maxima(rules: &CatalogRules, resp: &mut BrandsResponse, fx: &MarketEngine) {
    if rules.max_face_value_usd <= 0.0 {
        return;
    }
    for cat in &mut resp.categories {
        for b in &mut cat.brands {
            if let Some((val, code)) = parse_denomination_label(&b.max) {
                if val > 0.0 && fx.currency_known(&code) && fx.to_usd(val, &code) > rules.max_face_value_usd {
                    if let Some(clamped) = clamp_money_label(&b.max, rules.max_face_value_usd, &code, fx) {
                        b.max = clamped;
                    }
                }
            }
        }
    }
}

fn filter_families(rules: &CatalogRules, input: &[Family], fx: &MarketEngine) -> Vec<Family> {
    let mut emoney_blocked: HashSet<String> = HashSet::new();
    for f in input {
        if is_emoney_category(&f.category)
            || f.additional_categories.iter().any(|c| is_emoney_category(c))
        {
            emoney_blocked.insert(clean_family_name(&f.family).to_lowercase());
        }
    }

    let mut out = Vec::with_capacity(input.len());
    for f in input {
        let clean_fam = clean_family_name(&f.family);
        if emoney_blocked.contains(&clean_fam.to_lowercase())
            || rules.is_family_hidden(&f.family)
            || rules.is_family_hidden(&f.brand)
        {
            continue;
        }
        if rules.is_category_banned(&f.category)
            || f.additional_categories
                .iter()
                .any(|c| rules.is_category_banned(c))
        {
            continue;
        }
        if rules.is_kind_banned(&f.kind) || !rules.country_visible(&f.country_code) {
            continue;
        }
        if rules.hide_out_of_stock() && f.is_out_of_stock {
            continue;
        }
        let mut kept = f.clone();
        kept.family = clean_fam;
        kept.brand = clean_family_name(&kept.brand);
        kept.logo_url = clean_logo_url(&kept.logo_url);
        kept.logo_base_url = clean_logo_url(&kept.logo_base_url);
        kept.products = filter_products(rules, f, fx);
        if kept.products.is_empty() {
            continue;
        }
        out.push(kept);
    }
    out
}

fn filter_products(rules: &CatalogRules, f: &Family, fx: &MarketEngine) -> Vec<Product> {
    let mut out = Vec::with_capacity(f.products.len());
    for p in &f.products {
        if p.is_dynamic {
            if let Some(ref range) = p.range {
                if let Some(clamped) = clamp_value_range(rules, range, fx) {
                    let mut q = p.clone();
                    q.range = Some(clamped);
                    out.push(q);
                }
                continue;
            }
        }
        if rules.max_face_value_usd > 0.0 && p.amount > 0.0 && fx.currency_known(&p.currency_code) {
            if fx.to_usd(p.amount, &p.currency_code) > rules.max_face_value_usd {
                continue;
            }
        }
        out.push(p.clone());
    }
    out
}

fn clamp_value_range(rules: &CatalogRules, r: &ValueRange, fx: &MarketEngine) -> Option<ValueRange> {
    if rules.max_face_value_usd <= 0.0 {
        return Some(r.clone());
    }
    let min_usd = fx.to_usd(r.min, &r.currency);
    let max_usd = fx.to_usd(r.max, &r.currency);
    if min_usd > rules.max_face_value_usd {
        return None;
    }
    if max_usd > rules.max_face_value_usd {
        let mut q = r.clone();
        let mut local_cap = fx
            .usd_to_local(rules.max_face_value_usd, &r.currency)
            .unwrap_or(rules.max_face_value_usd);
        if r.step_size > 0.0 {
            local_cap = (local_cap / r.step_size).floor() * r.step_size;
        } else {
            local_cap = local_cap.floor();
        }
        if local_cap < r.min {
            return None;
        }
        q.max = local_cap;
        if let Some(lim) = rules.active_order_limit {
            q.cap = lim.range_cap(r.max);
        }
        return Some(q);
    }
    Some(r.clone())
}

fn lookup_families(snap: &CatalogSnapshot, cc: &str, query: &str) -> Option<Vec<Family>> {
    let key_lower = query.to_lowercase();
    if let Some(fams) = snap.families.get(&(cc.to_string(), key_lower.clone())) {
        return Some(fams.clone());
    }
    // Synthesize a Family on demand from the loaded BrandsResponse (matching brand_id or family name).
    let resp = snap.countries.get(cc)?;
    for cat in &resp.categories {
        for b in &cat.brands {
            if b.family.to_lowercase() == key_lower
                || (!b.brand_id.is_empty() && b.brand_id.eq_ignore_ascii_case(query))
            {
                return Some(vec![synthesize_family_from_brand(b, cat, cc)]);
            }
        }
    }
    None
}

fn synthesize_family_from_brand(b: &Brand, cat: &BrandCategory, cc: &str) -> Family {
    let min_parsed = parse_denomination_label(&b.min);
    let max_parsed = parse_denomination_label(&b.max);
    let fallback_cur = GeoService::currency_for_country(cc).unwrap_or("USD");

    let products = match (min_parsed, max_parsed) {
        (Some((min_v, min_c)), Some((max_v, _))) if min_v > 0.0 && max_v > min_v => {
            let cur = if min_c.is_empty() {
                fallback_cur.to_string()
            } else {
                min_c
            };
            vec![Product {
                product_id: format!("{}-range", b.brand_id),
                is_dynamic: true,
                range: Some(ValueRange {
                    min: min_v,
                    max: max_v,
                    currency: cur.clone(),
                    step_size: 1.0,
                    default: format!("{}", min_v as u64),
                    cap: None,
                }),
                coin: "BTC".to_string(),
                coin_amount: String::new(),
                original_coin_amount: String::new(),
                payment_method: "USER_WALLET".to_string(),
                delivery_type: "INSTANT".to_string(),
                points: String::new(),
                product_type: b.product_type.clone(),
                denomination: "range".to_string(),
                localized_denomination: format!("{} - {}", b.min, b.max),
                amount: 0.0,
                currency_code: cur,
                face_value: None,
            }]
        }
        (Some((v, c)), _) if v > 0.0 => {
            let cur = if c.is_empty() {
                fallback_cur.to_string()
            } else {
                c
            };
            vec![Product {
                product_id: format!("{}-fixed-{}", b.brand_id, v as u64),
                is_dynamic: false,
                range: None,
                coin: "BTC".to_string(),
                coin_amount: String::new(),
                original_coin_amount: String::new(),
                payment_method: "USER_WALLET".to_string(),
                delivery_type: "INSTANT".to_string(),
                points: String::new(),
                product_type: b.product_type.clone(),
                denomination: b.min.clone(),
                localized_denomination: b.min.clone(),
                amount: v,
                currency_code: cur,
                face_value: None,
            }]
        }
        _ => vec![Product {
            product_id: format!("{}-default", b.brand_id),
            is_dynamic: false,
            range: None,
            coin: "BTC".to_string(),
            coin_amount: String::new(),
            original_coin_amount: String::new(),
            payment_method: "USER_WALLET".to_string(),
            delivery_type: "INSTANT".to_string(),
            points: String::new(),
            product_type: b.product_type.clone(),
            denomination: if b.min.is_empty() {
                "standard".to_string()
            } else {
                b.min.clone()
            },
            localized_denomination: b.min.clone(),
            amount: 0.0,
            currency_code: String::new(),
            face_value: None,
        }],
    };

    Family {
        country_code: cc.to_string(),
        category: cat.category.clone(),
        additional_categories: Vec::new(),
        kind: cat.kind.clone(),
        default_denomination: b.min.clone(),
        products,
        family: b.family.clone(),
        brand_id: b.brand_id.clone(),
        brand: b.family.clone(),
        is_out_of_stock: b.is_out_of_stock,
        logo_url: b.logo_url.clone(),
        logo_base_url: b.logo_base_url.clone(),
        bg_color: b.bg_color.clone(),
        product_tc: "Instant email delivery. Pay with Nimiq Pay.".to_string(),
        rich_description: None,
    }
}

/* ==================== Regex-Free Money & String Helpers ================== */

/// Parses a supplier denomination label like `"$500"`, `"TRY5,000"`, `"150.000 IDR"`, `"€25"`
/// into `(amount, ISO-4217 currency_code)` using a pure linear parser (no regex).
pub fn parse_denomination_label(label: &str) -> Option<(f64, String)> {
    let normalized: String = label
        .trim()
        .chars()
        .map(|c| match c as u32 {
            0x0660..=0x0669 => char::from_u32(c as u32 - 0x0660 + '0' as u32).unwrap_or(c),
            0x06F0..=0x06F9 => char::from_u32(c as u32 - 0x06F0 + '0' as u32).unwrap_or(c),
            0x0966..=0x096F => char::from_u32(c as u32 - 0x0966 + '0' as u32).unwrap_or(c),
            _ => c,
        })
        .collect();

    let (token, num_part) = extract_currency_token(&normalized)?;
    if !is_money_number(num_part) {
        return None;
    }
    let val = parse_money_amount_raw(num_part);
    if val <= 0.0 {
        return None;
    }
    let code = symbol_to_iso(token).unwrap_or(token).to_string();
    Some((val, code))
}

/// Rewrites a supplier max label so it reads the largest whole local unit fitting `cap_usd`.
pub fn clamp_money_label(
    label: &str,
    cap_usd: f64,
    code: &str,
    fx: &MarketEngine,
) -> Option<String> {
    if cap_usd <= 0.0 || !fx.currency_known(code) {
        return None;
    }
    let cap_local = fx.usd_to_local(cap_usd, code)?.floor();
    if cap_local < 1.0 {
        return None;
    }
    let raw = label.trim();
    let (prefix, num_part, suffix) = split_money_parts(raw)?;
    if !is_money_number(num_part) {
        return None;
    }
    let sep = [",", ".", " ", "\u{00A0}", "\u{202F}"]
        .into_iter()
        .find(|cand| {
            num_part
                .find(cand)
                .map(|i| i > 0 && num_part.len() - i - cand.len() == 3)
                .unwrap_or(false)
        })
        .unwrap_or("");

    let digits_plain = format!("{}", cap_local as i64);
    let formatted = if sep.is_empty() {
        digits_plain
    } else {
        let mut out = String::with_capacity(digits_plain.len() + 4);
        let total = digits_plain.len();
        for (i, ch) in digits_plain.chars().enumerate() {
            if i > 0 && (total - i) % 3 == 0 {
                out.push_str(sep);
            }
            out.push(ch);
        }
        out
    };
    Some(format!("{prefix}{formatted}{suffix}"))
}

fn symbol_to_iso(tok: &str) -> Option<&'static str> {
    match tok {
        "$" => Some("USD"),
        "€" => Some("EUR"),
        "£" => Some("GBP"),
        "¥" => Some("JPY"),
        "₩" => Some("KRW"),
        "₺" | "TL" => Some("TRY"),
        "₹" => Some("INR"),
        "₽" => Some("RUB"),
        "﷼" => Some("SAR"),
        _ => None,
    }
}

fn match_currency_prefix(s: &str) -> Option<(&str, &str)> {
    for sym in ["$", "€", "£", "¥", "₩", "₺", "₹", "₽", "﷼", "TL"] {
        if let Some(rest) = s.strip_prefix(sym) {
            return Some((sym, rest));
        }
    }
    let bytes = s.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_uppercase()
        && bytes[1].is_ascii_uppercase()
        && bytes[2].is_ascii_uppercase()
    {
        return Some((&s[..3], &s[3..]));
    }
    None
}

fn match_currency_suffix(s: &str) -> Option<(&str, &str)> {
    for sym in ["$", "€", "£", "¥", "₩", "₺", "₹", "₽", "﷼", "TL"] {
        if let Some(rest) = s.strip_suffix(sym) {
            return Some((rest, sym));
        }
    }
    let bytes = s.as_bytes();
    if bytes.len() >= 3 {
        let n = bytes.len();
        if bytes[n - 3].is_ascii_uppercase()
            && bytes[n - 2].is_ascii_uppercase()
            && bytes[n - 1].is_ascii_uppercase()
        {
            return Some((&s[..n - 3], &s[n - 3..]));
        }
    }
    None
}

fn extract_currency_token(s: &str) -> Option<(&str, &str)> {
    if let Some((tok, rest)) = match_currency_prefix(s) {
        return Some((tok, rest.trim()));
    }
    if let Some((rest, tok)) = match_currency_suffix(s) {
        return Some((tok, rest.trim()));
    }
    None
}

fn split_money_parts(s: &str) -> Option<(&str, &str, &str)> {
    if let Some((tok, rest)) = match_currency_prefix(s) {
        let num = rest.trim_start();
        let prefix_len = s.len() - num.len();
        let _ = tok;
        return Some((&s[..prefix_len], num, ""));
    }
    if let Some((rest, _tok)) = match_currency_suffix(s) {
        let num = rest.trim_end();
        let suffix_start = num.len();
        return Some(("", num, &s[suffix_start..]));
    }
    None
}

fn is_money_number(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_digit() {
        return false;
    }
    let mut last = first;
    for ch in chars {
        if !(ch.is_ascii_digit()
            || ch == '.'
            || ch == ','
            || ch == ' '
            || ch == '\u{00A0}'
            || ch == '\u{202F}')
        {
            return false;
        }
        last = ch;
    }
    last.is_ascii_digit()
}

fn parse_money_amount_raw(s: &str) -> f64 {
    let compact: String = s
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '.' || *c == ',')
        .collect();
    if compact.is_empty() {
        return 0.0;
    }
    let last_dot = compact.rfind('.');
    let last_comma = compact.rfind(',');
    let normalized = match (last_dot, last_comma) {
        (Some(d), Some(c)) => {
            if d > c {
                compact.replace(',', "")
            } else {
                compact.replace('.', "").replace(',', ".")
            }
        }
        (None, Some(_)) => {
            let parts: Vec<&str> = compact.split(',').collect();
            let grouped = parts.len() > 1 && parts[1..].iter().all(|p| p.len() == 3);
            if grouped {
                compact.replace(',', "")
            } else {
                compact.replacen(',', ".", 1)
            }
        }
        (Some(_), None) => {
            let parts: Vec<&str> = compact.split('.').collect();
            let grouped = parts.len() > 1 && parts[1..].iter().all(|p| p.len() == 3);
            if grouped {
                compact.replace('.', "")
            } else {
                compact
            }
        }
        (None, None) => compact,
    };
    normalized.parse::<f64>().ok().filter(|&v| v > 0.0).unwrap_or(0.0)
}

fn clean_family_name(s: &str) -> String {
    if s.starts_with('[') {
        if let Some(idx) = s.find(']') {
            return s[1..idx].to_string();
        }
    }
    s.trim_matches(|c| matches!(c, '[' | ']' | '(' | ')'))
        .to_string()
}

fn clean_logo_url(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    if let Some(start) = s.find("https://").or_else(|| s.find("http://")) {
        let tail = &s[start..];
        let end = tail
            .find(|c: char| c.is_whitespace() || c == ')' || c == ']')
            .unwrap_or(tail.len());
        return tail[..end].to_string();
    }
    s.trim_matches(|c| matches!(c, '[' | ']' | '(' | ')'))
        .to_string()
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/* ========================= Built-In Seed Catalog ========================= */

fn default_payment_vias() -> Vec<PaymentVia> {
    vec![PaymentVia {
        name: "USER_WALLET".to_string(),
        available: true,
        logo_url: "https://cdn.cryptorefills.com/vias/user_wallet.webp".to_string(),
        currencies: vec![
            CurrencyVia {
                name: "BTC".to_string(),
                threshold: "0.000001".to_string(),
                is_suspended: false,
                logo_url: "https://cdn.cryptorefills.com/coins/btc.webp".to_string(),
                networks: vec![Network {
                    name: "Lightning".to_string(),
                    chain_id: 0,
                    base_token: "BTC".to_string(),
                    threshold: "0.000001".to_string(),
                    logo_url: "https://cdn.cryptorefills.com/networks/lightning.webp".to_string(),
                    is_suspended: false,
                }],
            },
            CurrencyVia {
                name: "USDT".to_string(),
                threshold: "1".to_string(),
                is_suspended: false,
                logo_url: "https://cdn.cryptorefills.com/coins/usdt.webp".to_string(),
                networks: vec![Network {
                    name: "Polygon (Matic)".to_string(),
                    chain_id: 137,
                    base_token: "MATIC".to_string(),
                    threshold: "1".to_string(),
                    logo_url: "https://cdn.cryptorefills.com/networks/polygon.webp".to_string(),
                    is_suspended: false,
                }],
            },
        ],
    }]
}

fn seed_brand(
    family: &str,
    brand_id: &str,
    min: &str,
    max: &str,
    category: &str,
    kind: &str,
    country_code: &str,
    bg_color: &str,
) -> Brand {
    Brand {
        family: family.to_string(),
        brand_id: brand_id.to_string(),
        logo_url: format!(
            "https://cdn.cryptorefills.com/logos_v2/{}.webp",
            family.to_lowercase().replace([' ', '.'], "-")
        ),
        logo_base_url: format!(
            "https://cdn.cryptorefills.com/logos_v2/{}",
            family.to_lowercase().replace([' ', '.'], "-")
        ),
        bg_color: bg_color.to_string(),
        min: min.to_string(),
        max: max.to_string(),
        category: category.to_string(),
        kind: kind.to_string(),
        is_out_of_stock: false,
        country_code: country_code.to_string(),
        product_type: "digital".to_string(),
    }
}

fn build_seed_snapshot() -> CatalogSnapshot {
    let mut countries = HashMap::new();

    // Turkey (TR)
    countries.insert(
        "TR".to_string(),
        BrandsResponse {
            country_code: "TR".to_string(),
            categories: vec![
                BrandCategory {
                    kind: KIND_MOBILE_RECHARGE.to_string(),
                    category: CATEGORY_ESIM.to_string(),
                    brands: vec![seed_brand(
                        "eSIM",
                        "42b0f483-0c21-4c41-b51a-12509f1f672b",
                        "1 GB 3 days",
                        "50 GB 90 days",
                        CATEGORY_ESIM,
                        KIND_MOBILE_RECHARGE,
                        "TR",
                        "#0e131f",
                    )],
                },
                BrandCategory {
                    kind: KIND_GIFTCARD.to_string(),
                    category: "e-commerce".to_string(),
                    brands: vec![
                        seed_brand(
                            "Amazon.com.tr",
                            "ac552f64-5c80-43f1-8914-5e2d65e914b2",
                            "TRY56",
                            "TRY5,000",
                            "e-commerce",
                            KIND_GIFTCARD,
                            "TR",
                            "#FFFFFF",
                        ),
                        seed_brand(
                            "Hepsiburada",
                            "a74b79a4-69fd-47ed-bd99-a9ec0467ffb8",
                            "TRY100",
                            "TRY1,000",
                            "e-commerce",
                            KIND_GIFTCARD,
                            "TR",
                            "#FFFFFF",
                        ),
                        seed_brand(
                            "Getir",
                            "ffbbbc3e-b540-4f6e-b3fe-ffc62b329d52",
                            "TRY250",
                            "TRY500",
                            "e-commerce",
                            KIND_GIFTCARD,
                            "TR",
                            "#fbcc0c",
                        ),
                    ],
                },
                BrandCategory {
                    kind: KIND_GIFTCARD.to_string(),
                    category: "gaming".to_string(),
                    brands: vec![
                        seed_brand(
                            "Steam",
                            "seed-steam-tr",
                            "TRY100",
                            "TRY2,500",
                            "gaming",
                            KIND_GIFTCARD,
                            "TR",
                            "#171a21",
                        ),
                        seed_brand(
                            "Google Play",
                            "seed-gplay-tr",
                            "TRY50",
                            "TRY2,000",
                            "gaming",
                            KIND_GIFTCARD,
                            "TR",
                            "#FFFFFF",
                        ),
                    ],
                },
                BrandCategory {
                    kind: KIND_MOBILE_RECHARGE.to_string(),
                    category: "mobile_recharge".to_string(),
                    brands: vec![
                        seed_brand(
                            "Turkcell",
                            "seed-turkcell-tr",
                            "TRY100",
                            "TRY1,000",
                            "mobile_recharge",
                            KIND_MOBILE_RECHARGE,
                            "TR",
                            "#ffc900",
                        ),
                        seed_brand(
                            "Vodafone TR",
                            "seed-vodafone-tr",
                            "TRY100",
                            "TRY1,000",
                            "mobile_recharge",
                            KIND_MOBILE_RECHARGE,
                            "TR",
                            "#e60000",
                        ),
                    ],
                },
            ],
        },
    );

    // United States (US)
    countries.insert(
        "US".to_string(),
        BrandsResponse {
            country_code: "US".to_string(),
            categories: vec![
                BrandCategory {
                    kind: KIND_GIFTCARD.to_string(),
                    category: "e-commerce".to_string(),
                    brands: vec![
                        seed_brand(
                            "Amazon.com",
                            "seed-amazon-us",
                            "$5",
                            "$500",
                            "e-commerce",
                            KIND_GIFTCARD,
                            "US",
                            "#FFFFFF",
                        ),
                        seed_brand(
                            "Walmart",
                            "seed-walmart-us",
                            "$5",
                            "$500",
                            "e-commerce",
                            KIND_GIFTCARD,
                            "US",
                            "#0071ce",
                        ),
                    ],
                },
                BrandCategory {
                    kind: KIND_GIFTCARD.to_string(),
                    category: "gaming".to_string(),
                    brands: vec![
                        seed_brand(
                            "Steam",
                            "seed-steam-us",
                            "$10",
                            "$100",
                            "gaming",
                            KIND_GIFTCARD,
                            "US",
                            "#171a21",
                        ),
                        seed_brand(
                            "App Store & iTunes",
                            "seed-itunes-us",
                            "$10",
                            "$200",
                            "gaming",
                            KIND_GIFTCARD,
                            "US",
                            "#000000",
                        ),
                    ],
                },
                BrandCategory {
                    kind: KIND_MOBILE_RECHARGE.to_string(),
                    category: "mobile_recharge".to_string(),
                    brands: vec![seed_brand(
                        "T-Mobile",
                        "seed-tmobile-us",
                        "$10",
                        "$100",
                        "mobile_recharge",
                        KIND_MOBILE_RECHARGE,
                        "US",
                        "#e20074",
                    )],
                },
            ],
        },
    );

    // Germany (DE)
    countries.insert(
        "DE".to_string(),
        BrandsResponse {
            country_code: "DE".to_string(),
            categories: vec![BrandCategory {
                kind: KIND_GIFTCARD.to_string(),
                category: "e-commerce".to_string(),
                brands: vec![
                    seed_brand(
                        "Amazon.de",
                        "seed-amazon-de",
                        "€5",
                        "€250",
                        "e-commerce",
                        KIND_GIFTCARD,
                        "DE",
                        "#FFFFFF",
                    ),
                    seed_brand(
                        "Zalando",
                        "seed-zalando-de",
                        "€15",
                        "€150",
                        "e-commerce",
                        KIND_GIFTCARD,
                        "DE",
                        "#ff6900",
                    ),
                ],
            }],
        },
    );

    CatalogSnapshot::from_parts(
        countries,
        HashMap::new(),
        default_payment_vias(),
        CatalogSource::BuiltInSeed,
        None,
    )
}
