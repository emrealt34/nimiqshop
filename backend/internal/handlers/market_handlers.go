package handlers

import (
	"context"
	"encoding/json"
	"sync"
	"time"

	"github.com/valyala/fasthttp"

	"nimiqshop/internal/catalog"
)

type nimRateResponse struct {
	USDPerNIM     float64    `json:"usd_per_nim"`
	ObservedAt    time.Time  `json:"observed_at"`
	Sources       int        `json:"sources"`
	Cached        bool       `json:"cached"`
	AgeSeconds    int        `json:"age_seconds"`
	USDPerBTC     float64    `json:"usd_per_btc,omitempty"`
	BTCObservedAt *time.Time `json:"btc_observed_at,omitempty"`
	BTCSources    int        `json:"btc_sources,omitempty"`
}

type fxRatesResponse struct {
	Base           string          `json:"base"`
	USDPerUnit     json.RawMessage `json:"usd_per_unit"`
	LiveObservedAt string          `json:"live_observed_at,omitempty"`
	LiveSource     string          `json:"live_source"`
	LiveCurrencies int             `json:"live_currencies,omitempty"`
	LiveAgeSeconds *int            `json:"live_age_seconds,omitempty"`
}

var fxTableCache struct {
	mu     sync.RWMutex
	at     time.Time
	source string
	count  int
	raw    json.RawMessage
}

func cachedFXTableJSON(at time.Time, source string, n int) json.RawMessage {
	fxTableCache.mu.RLock()
	if fxTableCache.raw != nil && fxTableCache.at.Equal(at) && fxTableCache.source == source && fxTableCache.count == n {
		raw := fxTableCache.raw
		fxTableCache.mu.RUnlock()
		return raw
	}
	fxTableCache.mu.RUnlock()

	encoded, err := json.Marshal(catalog.FXTable())
	if err != nil {
		return json.RawMessage("{}")
	}
	fxTableCache.mu.Lock()
	fxTableCache.at = at
	fxTableCache.source = source
	fxTableCache.count = n
	fxTableCache.raw = encoded
	fxTableCache.mu.Unlock()
	return encoded
}

// NIMRate serves the ALWAYS-WARM rate snapshot maintained by the 60s
// background refresher (market_rates.go). It NEVER waits for an oracle
// round trip: cold boot → 503 "warming up" while the first fetch runs;
// every other request is instant from memory.
var nimRateJSONCache struct {
	mu        sync.RWMutex
	updatedAt time.Time
	ageSec    int
	body      []byte
}

func (h *Handlers) NIMRate(ctx *fasthttp.RequestCtx) {
	h.StartRatesRefresher(context.Background())
	snap := currentRates()
	if !snap.fetched || snap.nimUSD <= 0 {
		// Cold boot (first seconds of the process): kick a refresh and
		// answer immediately — never block the caller on the oracle.
		go h.refreshRatesNow()
		ctx.Response.Header.Set("Retry-After", "2")
		writeError(ctx, fasthttp.StatusServiceUnavailable, "price feed is warming up — retry in a few seconds")
		return
	}
	age := int(time.Since(snap.updatedAt).Seconds())
	nimRateJSONCache.mu.RLock()
	if len(nimRateJSONCache.body) > 0 && nimRateJSONCache.updatedAt.Equal(snap.updatedAt) && nimRateJSONCache.ageSec == age {
		cached := nimRateJSONCache.body
		nimRateJSONCache.mu.RUnlock()
		ctx.SetStatusCode(fasthttp.StatusOK)
		ctx.SetContentType("application/json")
		ctx.Response.SetBodyRaw(cached)
		return
	}
	nimRateJSONCache.mu.RUnlock()

	resp := nimRateResponse{
		USDPerNIM:  snap.nimUSD,
		ObservedAt: snap.nimAt,
		Sources:    snap.nimSources,
		Cached:     true,
		AgeSeconds: age,
	}
	if snap.btcUSD > 0 {
		btcAt := snap.btcAt
		resp.USDPerBTC = snap.btcUSD
		resp.BTCObservedAt = &btcAt
		resp.BTCSources = snap.btcSources
	}
	if b, err := json.Marshal(resp); err == nil {
		nimRateJSONCache.mu.Lock()
		nimRateJSONCache.updatedAt = snap.updatedAt
		nimRateJSONCache.ageSec = age
		nimRateJSONCache.body = b
		nimRateJSONCache.mu.Unlock()
		ctx.SetStatusCode(fasthttp.StatusOK)
		ctx.SetContentType("application/json")
		ctx.Response.SetBodyRaw(b)
		return
	}
	writeJSON(ctx, fasthttp.StatusOK, resp)
}

func (h *Handlers) FXRates(ctx *fasthttp.RequestCtx) {
	// The table now follows the live market (see fx_refresh.go), so the old
	// hour-long public cache would pin a stale snapshot on every edge. Ten
	// minutes still absorbs the storefront's read burst while a refresh
	// becomes visible quickly.
	ctx.Response.Header.Set("Cache-Control", "public, max-age=600")
	at, source, n := catalog.LiveFXStatus()
	payload := fxRatesResponse{
		Base:       "USD",
		USDPerUnit: cachedFXTableJSON(at, source, n),
		LiveSource: source,
	}
	// Additive diagnostics: when the snapshot was observed, where it came
	// from, and how many currencies it covers. Clients that only read
	// usd_per_unit are unaffected.
	if !at.IsZero() {
		age := int(time.Since(at).Seconds())
		payload.LiveObservedAt = at.UTC().Format(time.RFC3339)
		payload.LiveCurrencies = n
		payload.LiveAgeSeconds = &age
	}
	writeJSON(ctx, fasthttp.StatusOK, payload)
}
