package handlers

import (
	"encoding/json"
	"errors"
	"log"
	"math"
	"net/url"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/valyala/fasthttp"

	"nimiqshop/internal/catalog"
	"nimiqshop/internal/cryptorefills"
	phonepkg "nimiqshop/internal/phone"
)

// errEmptyCatalog signals a supplier SUCCESS that carried no data. It is
// never cached as fresh content: an empty brand/family payload (a glitch,
// a half-migrated account, a filtered response) must fall back to the
// stale/disk layers instead of blanking the storefront for the whole TTL.
// THIS was the root cause of "products stopped showing": the old code
// cached empty results exactly like real ones.
var errEmptyCatalog = errors.New("supplier returned an empty catalog payload")

/*
The catalog handlers are thin, deeply-cached proxies over the CryptoRefills
API. Cache layout for every public catalog endpoint:

	L1  in-memory fresh   brands 6h · family 1h · price 10m · vias 12h
	L2  in-memory stale   served on supplier error (up to 30 days old)
	L3  Badger snapshot   served on L1/L2 miss + supplier error, survives restarts
	L4  supplier          reached at most once per key per fresh TTL, and every
	                      concurrent miss collapses through ONE singleflight

On top of the server layers, public responses carry Cache-Control so the
browser and Cloudflare absorb repeat traffic before it reaches us, and the
CryptoRefills client itself micro-caches every GET (3s-10min).

ADMIN CATALOG RULES: responses are filtered AFTER the cache with the live
operator rules (price cap, hidden families, banned categories/kinds,
country visibility), so a rule change applies to the very next request
without any cache flush. The purchase path re-checks the rules at quote
time (catalog.GateQuote) — a stale page can never buy.

A buyer hammering F5, a bot, or fifty tabs of the same user therefore
produce ZERO supplier calls until the fresh TTL expires — and even then,
exactly ONE upstream call (singleflight) that all concurrent requests share.
*/

// Catalog fresh-TTL constants. Deliberately long: catalogs change at most
// daily, the purchase path re-validates everything against the supplier
// anyway, and every minute of TTL is a minute the partner budget is not
// spent on re-fetching static data.
const (
	ttlBrands         = 6 * time.Hour
	ttlFamily         = 1 * time.Hour
	ttlPrice          = 10 * time.Minute
	ttlVias           = 12 * time.Hour
	ttlFamilyMeta     = 1 * time.Hour
	ttlFamilyMetaMiss = 30 * time.Second // negative/empty lookups only
)

// MISSING-FAMILY TOMBSTONES — the self-healing list. The /v2/brands
// listing and the /v5/products listing are DIFFERENT supplier endpoints:
// a brand can appear in the directory while its product listing is empty
// (delisted, region-locked, supplier data quirk). That mismatch used to
// mean "card on the home page -> Product not found on the product page",
// forever. Now: when a family proves empty, a tombstone is recorded and
// PUBLIC listings drop that card for the tombstone TTL; the moment the
// family serves products again, the tombstone clears and the card returns.
var (
	missingMu       sync.RWMutex
	missingFamilies = map[string]time.Time{} // "family|country" -> hidden until
)

const missingFamilyTTL = 45 * time.Minute

func missingKey(family, country string) string {
	return strings.ToLower(strings.TrimSpace(family)) + "|" + strings.ToUpper(strings.TrimSpace(country))
}
func markFamilyMissing(family, country string) {
	missingMu.Lock()
	defer missingMu.Unlock()
	missingFamilies[missingKey(family, country)] = time.Now().Add(missingFamilyTTL)
}
func clearFamilyMissing(family, country string) {
	missingMu.Lock()
	defer missingMu.Unlock()
	delete(missingFamilies, missingKey(family, country))
}

// familyIsMissing is on the read path of every public listing, so the common
// cases (no tombstone, or a live tombstone) take only the READ lock. Taking
// the write lock to expire a stale entry would serialise every concurrent
// catalog render on the rarest branch.
func familyIsMissing(family, country string) bool {
	k := missingKey(family, country)
	missingMu.RLock()
	until, ok := missingFamilies[k]
	missingMu.RUnlock()
	if !ok {
		return false
	}
	if time.Now().After(until) {
		missingMu.Lock()
		// Re-check: another goroutine may already have refreshed or removed
		// the tombstone while we waited for the write lock.
		if cur, still := missingFamilies[k]; still && time.Now().After(cur) {
			delete(missingFamilies, k)
		}
		missingMu.Unlock()
		return false
	}
	return true
}

// dropMissingBrands flags tombstoned brands as out of stock in a public
// listing copy. They stay on the shelf: a card the supplier refused must read
// "Out of stock", not vanish, so a buyer is never told a product is gone when
// it is only sold out for now.
func dropMissingBrands(resp *cryptorefills.BrandsResponse, country string) *cryptorefills.BrandsResponse {
	if resp == nil {
		return resp
	}
	missingMu.RLock()
	empty := len(missingFamilies) == 0
	missingMu.RUnlock()
	if empty {
		return resp
	}
	out := *resp
	out.Categories = make([]cryptorefills.BrandCategory, 0, len(resp.Categories))
	for _, cat := range resp.Categories {
		brands := make([]cryptorefills.Brand, 0, len(cat.Brands))
		for _, b := range cat.Brands {
			if familyIsMissing(b.Family, country) {
				b.OutOfStock = true
			}
			brands = append(brands, b)
		}
		cat.Brands = brands
		out.Categories = append(out.Categories, cat)
	}
	return &out
}

// outOfStockProblem reports whether a supplier validation failure means the
// product itself cannot be sold right now (sold out, or no longer offered).
func outOfStockProblem(err error) bool {
	var pe *cryptorefills.ProblemError
	if !errors.As(err, &pe) || pe == nil {
		return false
	}
	for _, p := range pe.Problems {
		switch strings.ToUpper(strings.TrimSpace(p.Code)) {
		case "OUT_OF_STOCK", "NOT_AVAILABLE_PRODUCT", "PRODUCT_NOT_AVAILABLE":
			return true
		}
	}
	return false
}

// noteSupplierOutOfStock records a family the supplier just refused as sold
// out, so every listing shows it as out of stock for the tombstone TTL and the
// next visitor is not sent into the same dead end. Any other error is left
// alone: a rate limit or a timeout is not evidence the product is gone.
func noteSupplierOutOfStock(err error, family, country string) {
	if strings.TrimSpace(family) == "" || !outOfStockProblem(err) {
		return
	}
	markFamilyMissing(family, country)
}

// UnavailableFamilies lists the families currently flagged out of stock for a
// country, so the storefront can mark cards it loaded from the static listing.
// GET /api/catalog/unavailable?country=XX  ->  {"country":"XX","families":[...]}
func (h *Handlers) UnavailableFamilies(ctx *fasthttp.RequestCtx) {
	country := strings.ToUpper(strings.TrimSpace(string(ctx.QueryArgs().Peek("country"))))
	if len(country) != 2 {
		writeError(ctx, fasthttp.StatusBadRequest, "country must be a 2-letter code")
		return
	}
	suffix := "|" + country
	now := time.Now()
	families := []string{}
	missingMu.RLock()
	for k, until := range missingFamilies {
		if strings.HasSuffix(k, suffix) && now.Before(until) {
			families = append(families, strings.TrimSuffix(k, suffix))
		}
	}
	missingMu.RUnlock()
	sort.Strings(families)
	ctx.Response.Header.Set("Cache-Control", "no-store")
	writeJSON(ctx, fasthttp.StatusOK, map[string]any{"country": country, "families": families})
}

// rulesForRequest loads the live catalog rules (cheap: single Badger key)
// with a 10-second in-memory cache so every product-card render on the
// homepage does not hit Badger 20+ times at once.
func (h *Handlers) rulesForRequest() catalog.Rules {
	rules := h.storedRules()
	// The supplier's per-order ceiling is folded into the price cap for
	// every browse/price response, so a range or denomination the supplier
	// would refuse at checkout is never offered in the first place.
	h.orderLimit().Apply(&rules)
	return rules
}

// storedRules is the operator policy as persisted (short-cached), without
// the supplier ceiling folded in.
func (h *Handlers) storedRules() catalog.Rules {
	if cached, ok := h.cache.get("catalog:rules"); ok {
		if rules, ok := cached.(catalog.Rules); ok {
			return rules
		}
	}
	rules, err := h.Store.GetCatalogRules()
	if err != nil {
		// Fail OPEN on the browse path (an operator DB hiccup must not
		// blank the storefront); the quote gate fails CLOSED separately.
		return catalog.Rules{}
	}
	h.cache.setTTL("catalog:rules", rules, 10*time.Second)
	return rules
}

// orderLimit is the supplier per-order ceiling the shop mirrors (see
// catalog.OrderLimit and config.SupplierOrderLimitEUR).
func (h *Handlers) orderLimit() catalog.OrderLimit {
	return catalog.OrderLimit{TotalEUR: h.Cfg.SupplierOrderLimitEUR, MarginPct: h.Cfg.SupplierOrderMarginPct, DailyEUR: h.Cfg.SupplierDailyLimitEUR, MonthlyEUR: h.Cfg.SupplierMonthlyLimitEUR}
}

// CatalogLimits is the public statement of the supplier's Lightning rule
// the storefront repeats before the buyer reaches the last step: the
// per-order ceiling on the order total (mirrored by the catalog caps) and
// the delivery email's daily and monthly budgets, which the shop cannot
// enforce — it does not see orders placed elsewhere — but must not hide
// until the supplier refuses. No operator data, no supplier call.
var catalogLimitsCache struct {
	mu     sync.RWMutex
	fxAt   time.Time
	fxSrc  string
	fxCnt  int
	limit  catalog.OrderLimit
	body   []byte
}

func (h *Handlers) CatalogLimits(ctx *fasthttp.RequestCtx) {
	limit := h.orderLimit()
	fxAt, fxSrc, fxCnt := catalog.LiveFXStatus()

	catalogLimitsCache.mu.RLock()
	if len(catalogLimitsCache.body) > 0 &&
		catalogLimitsCache.limit == limit &&
		catalogLimitsCache.fxAt.Equal(fxAt) &&
		catalogLimitsCache.fxSrc == fxSrc &&
		catalogLimitsCache.fxCnt == fxCnt {
		cached := catalogLimitsCache.body
		catalogLimitsCache.mu.RUnlock()
		ctx.SetStatusCode(fasthttp.StatusOK)
		ctx.SetContentType("application/json")
		ctx.Response.SetBodyRaw(cached)
		return
	}
	catalogLimitsCache.mu.RUnlock()

	// The largest whole face value per currency that fits the per-order
	// ceiling at the configured fee floor — what a brand card may promise
	// before the family's real fee is known (the product page, which prices
	// the family, can only be lower). The storefront builds its cards from
	// static brand files, so the backend's own card clamp never reaches it.
	faceCaps := map[string]float64{}
	if limit.Enabled() {
		for code := range catalog.FXTable() {
			if c := math.Floor(limit.FaceCapIn(code)); c >= 1 {
				faceCaps[code] = c
			}
		}
	}
	payload := map[string]any{
		"supplier_order_limit": map[string]any{
			"enabled":     limit.Enabled(),
			"currency":    "EUR",
			"total_eur":   limit.TotalEUR,
			"daily_eur":   limit.DailyEUR,
			"monthly_eur": limit.MonthlyEUR,
			"margin_pct":  limit.MarginPct,
			"face_caps":   faceCaps,
			// Every order counts against the email's budgets as soon as the
			// supplier creates it, paid or not, until the day or month ends.
			"unpaid_orders_count": true,
			"scope":               "delivery_email",
		},
	}
	if b, err := json.Marshal(payload); err == nil {
		catalogLimitsCache.mu.Lock()
		catalogLimitsCache.fxAt = fxAt
		catalogLimitsCache.fxSrc = fxSrc
		catalogLimitsCache.fxCnt = fxCnt
		catalogLimitsCache.limit = limit
		catalogLimitsCache.body = b
		catalogLimitsCache.mu.Unlock()
		ctx.SetStatusCode(fasthttp.StatusOK)
		ctx.SetContentType("application/json")
		ctx.Response.SetBodyRaw(b)
		return
	}
	writeJSON(ctx, fasthttp.StatusOK, payload)
}

// writeOrderLimitError answers a purchase that would exceed the supplier's
// per-order ceiling with the ceiling itself, in machine-readable form, so
// the storefront can tell the buyer the real maximum in their language.
func writeOrderLimitError(ctx *fasthttp.RequestCtx, err *catalog.OrderLimitError) {
	body := map[string]any{"error": err.Error(), "code": "SUPPLIER_ORDER_LIMIT", "order_limit": err.Payload()}
	writeJSON(ctx, fasthttp.StatusForbidden, body)
}

/* --------------------------------- brands -------------------------------- */

func (h *Handlers) listBrandsCore(ctx *fasthttp.RequestCtx) (*cryptorefills.BrandsResponse, bool) {
	country := strings.ToUpper(strings.TrimSpace(string(ctx.QueryArgs().Peek("country"))))
	if len(country) > 2 {
		writeError(ctx, fasthttp.StatusBadRequest, "country must be a 2-letter code")
		return nil, false
	}
	if country == "" {
		country = "TR"
	}
	const prefix = "cr:brands:"
	cacheKey := prefix + country

	// L1: fresh in-memory (6h). The overwhelming majority of requests end
	// here — zero supplier calls, zero allocations beyond the response.
	if cached, ok := h.cache.get(cacheKey); ok {
		if resp, ok := cached.(*cryptorefills.BrandsResponse); ok {
			return resp, true
		}
	}

	// L4 via singleflight; L2/L3 inside the fallback path below.
	snapKey := "snap:" + cacheKey
	v, err := h.flights.Do("brands:"+country, func() (interface{}, error) {
		// Another goroutine may have populated the cache while we queued.
		if cached, ok := h.cache.get(cacheKey); ok {
			if resp, ok := cached.(*cryptorefills.BrandsResponse); ok {
				return resp, nil
			}
		}
		resp, ferr := h.CR.Brands(h.supplierContext(ctx), country)
		if ferr != nil {
			return nil, ferr
		}
		if resp == nil || len(resp.Categories) == 0 {
			return nil, errEmptyCatalog
		}
		h.cache.setTTL(cacheKey, resp, ttlBrands)
		h.saveCatalogSnapshot(snapKey, resp)
		return resp, nil
	})
	if err == nil {
		return v.(*cryptorefills.BrandsResponse), true
	}
	if !errors.Is(err, errEmptyCatalog) {
		log.Printf("cr brands(%s): %v", country, err)
	}

	// L2: stale in-memory — a 429 storm or outage serves slightly-old data.
	if stale, age, ok := h.cache.peekStale(cacheKey); ok && age < catalogStaleCap {
		if resp, ok := stale.(*cryptorefills.BrandsResponse); ok {
			log.Printf("cr brands(%s): serving stale in-memory catalog (age %s) after supplier error", country, age.Round(time.Second))
			return resp, true
		}
	}
	// L3: disk snapshot — covers cold starts and long outages.
	if snap, ok := h.loadCatalogSnapshot(snapKey, decodeBrands); ok {
		if resp, ok := snap.(*cryptorefills.BrandsResponse); ok && len(resp.Categories) > 0 {
			log.Printf("cr brands(%s): serving disk snapshot after supplier error", country)
			// Short TTL so the next pass retries the supplier soon.
			h.cache.setTTL(cacheKey, resp, 5*time.Minute)
			return resp, true
		}
	}
	if errors.Is(err, errEmptyCatalog) {
		log.Printf("cr brands(%s): supplier returned empty catalog and no fallback exists", country)
		writeError(ctx, fasthttp.StatusServiceUnavailable, "brand catalog is temporarily unavailable; please retry")
		return nil, false
	}
	h.supplierError(ctx, err, "could not load brand catalog")
	return nil, false
}

// publicBrands = listBrandsCore + tombstone filtering for PUBLIC paths.
// (AdminListBrands keeps the raw view so the operator can see everything.)
func (h *Handlers) publicBrands(ctx *fasthttp.RequestCtx) (*cryptorefills.BrandsResponse, string, bool) {
	full, ok := h.listBrandsCore(ctx)
	if !ok {
		return nil, "", false
	}
	country := strings.ToUpper(strings.TrimSpace(string(ctx.QueryArgs().Peek("country"))))
	if len(country) != 2 {
		country = "TR"
	}
	return dropMissingBrands(full, country), country, true
}

// ListBrands returns the full brand directory for a country (grouped by
// kind/category), filtered by the live admin rules. This is the primary
// browse endpoint.
// AdminListBrands is the same directory WITHOUT rule filtering and
// WITHOUT tombstones, so the operator can see (and then hide) everything.
func (h *Handlers) AdminListBrands(ctx *fasthttp.RequestCtx) {
	full, ok := h.listBrandsCore(ctx)
	if !ok {
		return
	}
	ctx.Response.Header.Set("Cache-Control", "no-store")
	writeJSON(ctx, fasthttp.StatusOK, full)
}

// ListBrands serves the brand directory, optionally narrowed by
// ?kind=giftcard|mobile_recharge|esim. One canonical endpoint; the old
// /api/catalog/{giftcards,topups,esims} aliases are gone.
func (h *Handlers) ListBrands(ctx *fasthttp.RequestCtx) {
	if kind := strings.ToLower(strings.TrimSpace(string(ctx.QueryArgs().Peek("kind")))); kind != "" {
		if kind != "giftcard" && kind != "mobile_recharge" && kind != "esim" {
			writeError(ctx, fasthttp.StatusBadRequest, "kind must be giftcard, mobile_recharge or esim")
			return
		}
		h.listBrandsFiltered(ctx, kind)
		return
	}
	h.listBrands(ctx)
}

func (h *Handlers) listBrands(ctx *fasthttp.RequestCtx) {
	full, country, ok := h.publicBrands(ctx)
	if !ok {
		return
	}
	ctx.Response.Header.Set("Cache-Control", "public, max-age=300")
	rules := h.rulesForRequest()
	filtered := catalog.FilterBrands(&rules, full)
	h.clampBrandMaxima(&rules, country, filtered)
	writeJSON(ctx, fasthttp.StatusOK, filtered)
}

func (h *Handlers) listBrandsFiltered(ctx *fasthttp.RequestCtx, kind string) {
	full, country, ok := h.publicBrands(ctx)
	if !ok {
		return
	}
	ctx.Response.Header.Set("Cache-Control", "public, max-age=300")
	rules := h.rulesForRequest()
	filtered := catalog.FilterBrands(&rules, full)
	h.clampBrandMaxima(&rules, country, filtered)
	out := filterBrandCategories(filtered, kind)
	writeJSON(ctx, fasthttp.StatusOK, out)
}

// clampBrandMaxima lowers a brand card's "max" label to what the shop will
// actually sell. The card used to repeat the supplier's own range ("$5 -
// $500" for Walmart) while the product page, clamped by the supplier's
// per-order ceiling, stopped at $104 — the buyer read two different
// maxima for one product before being refused at the third. The cap is
// the same one the product page applies: the operator's price cap with
// the supplier ceiling folded in (rules.MaxFaceValueUSD), tightened by
// the family's observed supplier fee when that has already been measured
// (never priced here: a brand list is hundreds of families). FilterBrands
// hands back copies, so the cached supplier response is untouched.
func (h *Handlers) clampBrandMaxima(rules *catalog.Rules, country string, resp *cryptorefills.BrandsResponse) {
	if resp == nil || rules == nil || rules.MaxFaceValueUSD <= 0 {
		return
	}
	for ci := range resp.Categories {
		brands := resp.Categories[ci].Brands
		for bi := range brands {
			b := &brands[bi]
			v, code := catalog.ParseDenominationLabel(b.Max)
			if v <= 0 || !catalog.CurrencyKnown(code) {
				continue
			}
			capUSD := rules.MaxFaceValueUSD
			if lim := h.orderLimitKnown(b.Family, country); lim.Enabled() {
				if c := lim.FaceCapUSD(); c > 0 && c < capUSD {
					capUSD = c
				}
			}
			if catalog.ToUSD(v, code) <= capUSD {
				continue
			}
			if clamped := catalog.ClampMoneyLabel(b.Max, capUSD, code); clamped != "" {
				b.Max = clamped
			}
		}
	}
}

// filterBrandCategories keeps only the categories matching the requested
// kind ("giftcard", "mobile_recharge") or the e-sim category.
func filterBrandCategories(full *cryptorefills.BrandsResponse, kind string) interface{} {
	if full == nil {
		return map[string]interface{}{"categories": []interface{}{}}
	}
	out := []cryptorefills.BrandCategory{}
	for _, c := range full.Categories {
		match := c.Kind == kind || c.Category == kind || (c.Category == "e-sim" && kind == "esim")
		if kind == "mobile_recharge" && c.Category == "e-sim" {
			match = false // eSIMs are their own tab, not top-ups
		}
		if match {
			out = append(out, c)
		}
	}
	if out == nil {
		out = []cryptorefills.BrandCategory{}
	}
	return map[string]interface{}{"categories": out}
}

/* -------------------------------- products ------------------------------- */

// GetFamily returns one family's product options (denominations/ranges) for
// a country, filtered by the live rules (hidden families 404, ranges
// clamped to the price cap). The path param is the family name;
// ?country= is required.
func (h *Handlers) GetFamily(ctx *fasthttp.RequestCtx) {
	h.getFamily(ctx, false)
}

// AdminGetFamily is the unfiltered variant for the operator console.
func (h *Handlers) AdminGetFamily(ctx *fasthttp.RequestCtx) {
	h.getFamily(ctx, true)
}

func (h *Handlers) getFamily(ctx *fasthttp.RequestCtx, bypassRules bool) {
	family, _ := ctx.UserValue("productId").(string)
	if family == "" {
		family = strings.TrimSpace(string(ctx.QueryArgs().Peek("family")))
	}
	// PATH-DECODE FIX: fasthttp/router hands path params over STILL
	// PERCENT-ENCODED ("Google%20Play"). The supplier call escapes them a
	// second time ("Google%2520Play"), which never matches and every
	// family whose name contains a space/&/() answered a false
	// "product not found" (Google Play, App Store & iTunes, Valorant
	// Point (VP)…). Decode the path segment once; the ?family= query
	// fallback is already decoded by fasthttp and stays untouched.
	if u, uerr := url.PathUnescape(family); uerr == nil {
		family = u
	}
	if family == "" {
		writeError(ctx, fasthttp.StatusBadRequest, "family is required")
		return
	}
	country := strings.ToUpper(strings.TrimSpace(string(ctx.QueryArgs().Peek("country"))))
	if len(country) != 2 {
		writeError(ctx, fasthttp.StatusBadRequest, "country query param (2-letter code) is required")
		return
	}
	// The payment coin is decided SERVER-SIDE — clients do not (and need not)
	// send ?coin= on public calls; it is always forced to the shop's rail.
	coin := string(ctx.QueryArgs().Peek("coin"))
	if bypassRules {
		coin = strings.ToUpper(coin)
	} else {
		coin = PaymentCoinNIM
	}
	// The family payload embeds the supplier's own rich content, which is
	// translated by the supplier — so the language is part of the cache key.
	// Without it the first buyer's language served the whole shop for a full
	// TTL (a Turkish how-to-redeem shown to everyone, or the reverse).
	lang := supplierLang(ctx)
	cacheKey := "cr:family:" + family + ":" + country + ":" + coin + ":" + lang

	// L1 fresh. A cached EMPTY slice is a short-lived NEGATIVE entry
	// (30s): "this family genuinely does not exist" — 404 without any
	// supplier call. It is the only empty result we ever cache.
	if cached, ok := h.cache.get(cacheKey); ok {
		if c, ok := cached.([]cryptorefills.Family); ok {
			h.respondFamilies(ctx, c, bypassRules)
			return
		}
	}

	snapKey := "snap:" + cacheKey
	v, err := h.flights.Do("family:"+family+":"+country+":"+coin+":"+lang, func() (interface{}, error) {
		if cached, ok := h.cache.get(cacheKey); ok {
			if c, ok := cached.([]cryptorefills.Family); ok {
				return c, nil
			}
		}
		fams, ferr := h.CR.ProductsByCountry(h.supplierContext(ctx), country, family, coin, lang)
		if ferr != nil {
			return nil, ferr
		}
		if len(fams) == 0 {
			// Empty supplier answer: a transient glitch or a truly unknown
			// family. BEFORE conceding a 404, try the stale in-memory layer
			// and the disk snapshot — for any family that ever existed,
			// "product not found" must be effectively impossible. The
			// negative cache is armed LAST (30s) so dead lookups cannot
			// hammer the supplier — writing it first would overwrite the
			// very stale layer we are falling back to.
			// Tombstone: PUBLIC listings drop this card so nobody else
			// clicks into a 404 (self-healing list).
			markFamilyMissing(family, country)
			if stale, age, ok := h.cache.peekStale(cacheKey); ok && age < catalogStaleCap {
				if c, ok := stale.([]cryptorefills.Family); ok && len(c) > 0 {
					log.Printf("cr products(%s/%s): supplier returned empty; serving stale in-memory family (age %s)", country, family, age.Round(time.Second))
					h.cache.setTTL(cacheKey, c, ttlFamilyMetaMiss)
					return c, nil
				}
			}
			if snap, ok := h.loadCatalogSnapshot(snapKey, decodeFamilies); ok {
				if c, ok := snap.([]cryptorefills.Family); ok && len(c) > 0 {
					log.Printf("cr products(%s/%s): supplier returned empty; serving disk snapshot family", country, family)
					h.cache.setTTL(cacheKey, c, ttlFamilyMetaMiss)
					return c, nil
				}
			}
			h.cache.setTTL(cacheKey, fams, ttlFamilyMetaMiss)
			return fams, nil
		}
		clearFamilyMissing(family, country) // family is back: unhide the card
		h.cache.setTTL(cacheKey, fams, ttlFamily)
		h.saveCatalogSnapshot(snapKey, fams)
		return fams, nil
	})
	if err == nil {
		fams, _ := v.([]cryptorefills.Family)
		h.respondFamilies(ctx, fams, bypassRules)
		return
	}
	if !errors.Is(err, errEmptyCatalog) {
		log.Printf("cr products(%s/%s): %v", country, family, err)
	}
	// L2 stale, then L3 disk.
	if stale, age, ok := h.cache.peekStale(cacheKey); ok && age < catalogStaleCap {
		if c, ok := stale.([]cryptorefills.Family); ok && len(c) > 0 {
			log.Printf("cr products(%s/%s): serving stale in-memory family (age %s) after supplier error", country, family, age.Round(time.Second))
			h.respondFamilies(ctx, c, bypassRules)
			return
		}
	}
	if snap, ok := h.loadCatalogSnapshot(snapKey, decodeFamilies); ok {
		if c, ok := snap.([]cryptorefills.Family); ok && len(c) > 0 {
			log.Printf("cr products(%s/%s): serving disk snapshot after supplier error", country, family)
			h.cache.setTTL(cacheKey, c, 5*time.Minute)
			h.respondFamilies(ctx, c, bypassRules)
			return
		}
	}
	h.supplierError(ctx, err, "product not available in this country")
}

// respondFamilies writes the family payload handling the empty/negative
// case (404) and the rule filter in one place.
func (h *Handlers) respondFamilies(ctx *fasthttp.RequestCtx, fams []cryptorefills.Family, bypassRules bool) {
	if len(fams) == 0 {
		writeError(ctx, fasthttp.StatusNotFound, "product not found")
		return
	}
	if bypassRules {
		ctx.Response.Header.Set("Cache-Control", "no-store")
		writeJSON(ctx, fasthttp.StatusOK, fams)
		return
	}
	ctx.Response.Header.Set("Cache-Control", "public, max-age=120")
	// The body now depends on the request language: without Vary a shared
	// cache (Cloudflare) could hand a German buyer the Turkish payload.
	ctx.Response.Header.Set("Vary", "Accept-Language")
	rules := h.rulesForRequest()
	// The supplier's fee differs per product (Amazon.co.jp charges five
	// times what Amazon.fr does); the cap the buyer sees is calibrated on
	// this family's own price quote so the maximum offered is one the
	// supplier will accept.
	h.refineOrderLimit(h.supplierContext(ctx), &rules, strings.ToUpper(strings.TrimSpace(string(ctx.QueryArgs().Peek("country")))), fams)
	filtered := catalog.FilterFamilies(&rules, fams)
	if len(filtered) == 0 {
		writeError(ctx, fasthttp.StatusNotFound, "product not found")
		return
	}
	writeJSON(ctx, fasthttp.StatusOK, filtered)
}

// GetProduct keeps the legacy route shape: /api/catalog/products/{id} with
// ?country= mapping to the family lookup.
func (h *Handlers) GetProduct(ctx *fasthttp.RequestCtx) {
	h.GetFamily(ctx)
}

/* --------------------------------- price --------------------------------- */

// ProductPrice converts a face value to the exact BTC amount for the
// frontend's "you will pay X BTC (≈ N NIM)" display. The coin parameter is
// accepted but forced to BTC — the shop's only rail is Lightning.
// ProductPrice is a read-only conversion. It never creates or validates an
// order and never serves stale/disk snapshots as an exact current price.
func (h *Handlers) ProductPrice(ctx *fasthttp.RequestCtx) {
	arg := func(a, b string) string {
		v := strings.TrimSpace(string(ctx.QueryArgs().Peek(a)))
		if v == "" {
			v = strings.TrimSpace(string(ctx.QueryArgs().Peek(b)))
		}
		return v
	}
	brand := arg("brand_name", "brand")
	country := strings.ToUpper(arg("country_code", "country"))
	if requested := strings.ToUpper(arg("coin", "coin")); requested != "" && requested != PaymentCoinNIM {
		writeError(ctx, 400, "pricing is available only for the shop payment method")
		return
	}
	value, err := strconv.ParseFloat(strings.TrimSpace(string(ctx.QueryArgs().Peek("face_value"))), 64)
	if brand == "" || len(country) != 2 || value <= 0 || value >= maxFaceValue || err != nil || math.IsNaN(value) || math.IsInf(value, 0) {
		writeError(ctx, 400, "brand_name, country_code and a finite positive face_value are required")
		return
	}
	rules := h.rulesForRequest()
	if rules.IsFamilyHidden(brand) {
		writeError(ctx, 404, "product not found")
		return
	}
	// Negative cache: once the supplier confirms a SKU can't be priced it
	// stays "not available" for a minute so a reload/revisit doesn't re-send
	// the same doomed request (and re-log it) each time. Successful prices
	// are short-cached by the supplier client already.
	skuKey := "price:na:" + brand + "|" + country + "|" + strconv.FormatFloat(value, 'f', -1, 64)
	if cached, ok := h.cache.get(skuKey); ok {
		ctx.Response.Header.Set("Cache-Control", "no-store")
		writeJSON(ctx, fasthttp.StatusNotFound, cached)
		return
	}
	out, err := h.CR.Price(h.supplierContext(ctx), brand, country, value)
	ctx.Response.Header.Set("Cache-Control", "no-store")
	if err != nil {
		// A DEFINITE supplier rejection (404 product not found / not priceable,
		// 400 malformed-but-understood) is NOT a transient outage. Return a
		// clean 404 so the frontend stops auto-retrying forever instead of
		// re-hitting the supplier every few seconds on a SKU that can never
		// price. Transient failures (429/5xx/timeout) still flow through
		// supplierError as a retryable 502.
		var sup *cryptorefills.SupplierError
		if errors.As(err, &sup) && (sup.Status == fasthttp.StatusNotFound || sup.Status == fasthttp.StatusBadRequest) {
			notAvail := map[string]interface{}{
				"error":         "No live supplier price for this product right now.",
				"not_available": true,
				"detail":        sup.Detail,
			}
			h.cache.setTTL(skuKey, notAvail, 60*time.Second)
			writeJSON(ctx, fasthttp.StatusNotFound, notAvail)
			return
		}
		h.supplierError(ctx, err, "current supplier price unavailable; no order was created")
		return
	}
	out.Mock = h.Cfg.TestMode
	writeJSON(ctx, 200, out)
}

/* ------------------------------ payment vias ----------------------------- */

// PaymentVias lists supported coins/networks. NOTE: the shop no longer
// offers a coin picker — this endpoint stays for transparency/debugging
// and always returns the supplier list unfiltered. Fresh 12h, disk-backed.
func (h *Handlers) PaymentVias(ctx *fasthttp.RequestCtx) {
	const cacheKey = "cr:payment_vias"
	if cached, ok := h.cache.get(cacheKey); ok {
		ctx.Response.Header.Set("Cache-Control", "public, max-age=600")
		writeJSON(ctx, fasthttp.StatusOK, cached)
		return
	}
	snapKey := "snap:" + cacheKey
	v, err := h.flights.Do("vias", func() (interface{}, error) {
		if cached, ok := h.cache.get(cacheKey); ok {
			return cached, nil
		}
		out, ferr := h.CR.PaymentVias(h.supplierContext(ctx))
		if ferr != nil {
			return nil, ferr
		}
		if len(out) == 0 {
			return nil, errEmptyCatalog
		}
		h.cache.setTTL(cacheKey, out, ttlVias)
		h.saveCatalogSnapshot(snapKey, out)
		return out, nil
	})
	if err == nil {
		ctx.Response.Header.Set("Cache-Control", "public, max-age=600")
		writeJSON(ctx, fasthttp.StatusOK, v)
		return
	}
	if stale, age, ok := h.cache.peekStale(cacheKey); ok && age < catalogStaleCap {
		if out, ok := stale.([]cryptorefills.PaymentVia); ok && len(out) > 0 {
			log.Printf("cr payment_vias: serving stale (age %s) after supplier error", age.Round(time.Second))
			ctx.Response.Header.Set("Cache-Control", "no-store")
			writeJSON(ctx, fasthttp.StatusOK, out)
			return
		}
	}
	if snap, ok := h.loadCatalogSnapshot(snapKey, decodeVias); ok {
		if out, ok := snap.([]cryptorefills.PaymentVia); ok && len(out) > 0 {
			log.Printf("cr payment_vias: serving disk snapshot after supplier error")
			h.cache.setTTL(cacheKey, out, time.Hour)
			ctx.Response.Header.Set("Cache-Control", "no-store")
			writeJSON(ctx, fasthttp.StatusOK, out)
			return
		}
	}
	h.supplierError(ctx, err, "could not load payment methods")
}

/* --------------------------------- search -------------------------------- */

// SearchProducts does a case-insensitive brand-name search over the cached
// country directory, then applies the admin rules. The supplier has no
// free-text search endpoint. It inherits listBrandsCore's cache: a search
// storm costs zero supplier calls.
func (h *Handlers) SearchProducts(ctx *fasthttp.RequestCtx) {
	q := strings.ToLower(strings.TrimSpace(string(ctx.QueryArgs().Peek("q"))))
	country := strings.ToUpper(string(ctx.QueryArgs().Peek("country")))
	if len(q) == 0 || len(q) > 100 {
		writeError(ctx, fasthttp.StatusBadRequest, "q is required (1-100 chars)")
		return
	}
	if len(country) > 2 {
		writeError(ctx, fasthttp.StatusBadRequest, "country must be a 2-letter code")
		return
	}
	full, _, ok := h.publicBrands(ctx)
	if !ok {
		return
	}
	ctx.Response.Header.Set("Cache-Control", "public, max-age=60")
	rules := h.rulesForRequest()
	type row struct {
		Family   string `json:"family"`
		Kind     string `json:"kind"`
		Category string `json:"category"`
		Country  string `json:"country_code,omitempty"`
	}
	results := []row{}
	for _, c := range full.Categories {
		for _, b := range c.Brands {
			if strings.Contains(strings.ToLower(b.Family), q) {
				results = append(results, row{Family: b.Family, Kind: c.Kind, Category: c.Category, Country: b.CountryCode})
			}
		}
		if len(results) >= 50 {
			break
		}
	}
	// Apply rules on the flattened rows.
	filtered := make([]row, 0, len(results))
	for _, r := range results {
		if rules.IsFamilyHidden(r.Family) || rules.IsKindBanned(r.Kind) ||
			rules.IsCategoryBanned(r.Category) || !rules.CountryVisible(r.Country) {
			continue
		}
		filtered = append(filtered, r)
	}
	writeJSON(ctx, fasthttp.StatusOK, filtered)
}

/* ------------------------------- check phone ----------------------------- */

// CheckPhone is kept for frontend compatibility. CryptoRefills has no
// operator-lookup endpoint; the supplier validates the number at order
// time, so this returns the country's top-up brands (the realistic set of
// possible operators) plus the phone echo.
func (h *Handlers) CheckPhone(ctx *fasthttp.RequestCtx) {
	rawPhone := string(ctx.QueryArgs().Peek("phone_number"))
	if rawPhone == "" {
		rawPhone = string(ctx.QueryArgs().Peek("phone"))
	}
	if rawPhone == "" {
		writeError(ctx, fasthttp.StatusBadRequest, "phone_number is required (E.164, e.g. +905551234567)")
		return
	}
	country := strings.ToUpper(string(ctx.QueryArgs().Peek("country")))
	// Normalize (separators, 00 access prefix, national 0-prefix format via
	// the product's country) and enforce strict E.164. The response returns
	// the normalized value so clients always send exactly what the supplier
	// requires.
	phone, err := phonepkg.Normalize(rawPhone, country)
	if err != nil {
		writeError(ctx, fasthttp.StatusBadRequest, err.Error())
		return
	}
	operators := []map[string]interface{}{}
	full, _, ok := h.publicBrands(ctx)
	if ok && len(country) == 2 {
		rules := h.rulesForRequest()
		filtered := catalog.FilterBrands(&rules, full)
		for _, c := range filtered.Categories {
			if c.Kind != "mobile_recharge" || c.Category == "e-sim" {
				continue
			}
			for _, b := range c.Brands {
				operators = append(operators, map[string]interface{}{"id": b.Family, "name": b.Family})
			}
		}
	}
	writeJSON(ctx, fasthttp.StatusOK, map[string]interface{}{
		"phone_number": phone,
		"operators":    operators,
		"supported":    len(operators) > 0,
		"note":         "operator support is validated by the supplier at order time",
	})
}
