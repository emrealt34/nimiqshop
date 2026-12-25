// Package settlement observes authenticated Cryptorefills order states and
// recovers durable order intents. Purchase payments are non-custodial; optional
// cashback/notification signers are separate workers, not this settlement rail.
//
// A one-shot durable dispatch claim prevents automatic create replays after an
// ambiguous result. An undispatched, unexpired intent may be recovered only from
// its exact outbox payload (legacy single-item fallback is conservative). A known
// supplier ID is re-fetched, never recreated. Missing IDs after dispatch require
// operator/partner reconciliation and remain a buyer-wide checkout hold.
//
// Awaiting/started/received poll every 10s, delivery every 8s and manual/legacy
// expiry reconciliation every 60s, subject to the global queue, an 8-call pass cap,
// backoff and circuit breaking. No timing SLA is guaranteed under rate limits.
// Closing the local payment window stops pay controls, NOT supplier observation.
package settlement

import (
	"context"
	"crypto/rand"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"hash/fnv"
	"log"
	"net"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"nimiqshop/internal/cryptorefills"
	"nimiqshop/internal/db"
	"nimiqshop/internal/i18n"
	"nimiqshop/internal/safe"
)

const (
	// MaxPollsPerTick bounds supplier order-polls per tracker pass. With a
	// 4s tick this is ≤2 polls/s upstream worst case, regardless of how
	// many orders are open — one buyer can no longer stampede the partner
	// account by opening many tabs.
	MaxPollsPerTick = 8

	// breakerWindow is the rolling window in which breakerThreshold
	// transient failures trip the global breaker.
	breakerWindow = 60 * time.Second
	// breakerThreshold: 8 failures/min means the endpoint is effectively
	// down for us (supplier 429 window or network) — pause everything.
	breakerThreshold = 8
	// breakerBaseOpen is the first pause duration; each consecutive trip
	// doubles it up to breakerMaxOpen.
	breakerBaseOpen = 2 * time.Minute
	breakerMaxOpen  = 15 * time.Minute

	// errLogDedupWindow: the same backoff message for the same quote is
	// logged at most once per window. This alone kills the log flood from
	// the old behavior (one line per order per 4s tick).
	errLogDedupWindow = 10 * time.Minute

	// cooldownSkipLogEvery: while a pass is skipped due to endpoint
	// cooldown, log that fact at most once per window.
	cooldownSkipLogEvery = 60 * time.Second

	// There is deliberately NO automatic cancellation pass here any more.
	//
	// For a while the tracker "released" abandoned partner orders on its own:
	// an order whose window had lapsed unpaid looked like free inventory to
	// give back. It was never the shop's to give back. Cancelling is a
	// one-way door at the supplier, and the reason an order looks dead
	// locally can be nothing more than OUR clock, OUR poll being late, or a
	// payment that landed seconds ago and has not been fetched yet — the
	// supplier's own 409 (it refuses once money is visible) is the only thing
	// that made it survivable, and a shop should not be betting a customer's
	// order on that.
	//
	// Owner (2026-10-19): "sipariş iptali öldürme yapılmaz." So: cancelling
	// is a HUMAN decision, taken from the admin console on an order an
	// operator is looking at (AdminCancelOrder — which re-reads the supplier
	// first and refuses when money is involved). The tracker asks questions
	// and applies answers; it never withdraws an order.
)

type OrderTracker struct {
	Store      *db.Store
	CR         *cryptorefills.Client
	Interval   time.Duration
	StaleAfter time.Duration
	MaxOrders  int

	// Per-quote poll state (process-local by design: a restart resets the
	// backoff clock, which is the right thing — restarting is the
	// operator's signal that the upstream budget had time to recover).
	pollMu       sync.Mutex
	nextPollAt   map[string]time.Time // quoteID -> earliest next poll
	consecErrors map[string]int       // quoteID -> consecutive transient errors
	lastErrLog   map[string]errLog    // quoteID -> last logged error (dedup)

	// Global circuit breaker. Per-quote backoff handles one bad order;
	// the breaker handles a bad supplier or a thundering-herd stampede.
	// breakerThreshold failures in any rolling breakerWindow open the
	// breaker; every poll pass is paused while open. Each consecutive
	// trip doubles the pause up to breakerMaxOpen; any success resets.
	breakerMu        sync.Mutex
	breakerWindowAt  time.Time
	breakerWindowErr int
	breakerOpenedAt  time.Time
	breakerReopensAt time.Time
	breakerStreak    int

	// skipLogAt dedups the pass-skip log lines.
	skipLogAt time.Time
	// lastTerminalScan throttles scanning expired/failed quotes for late
	// payment reconciliation (60s when payment-observed terminal quotes exist,
	// 5m otherwise) instead of scanning them on every 5s tick.
	lastTerminalScan   time.Time
	hasUrgentTerminal  bool
}

type errLog struct {
	msg string
	at  time.Time
}

// Run is the tracker loop. Each iteration is panic-guarded: the worst
// outcome of any panic is one skipped poll pass, never a process outage.
func (w *OrderTracker) Run(ctx context.Context) {
	if w.Interval <= 0 {
		w.Interval = 5 * time.Second
	}
	if w.StaleAfter <= 0 {
		w.StaleAfter = 300 * time.Second
	}
	if w.MaxOrders <= 0 {
		w.MaxOrders = 100
	}
	w.pollMu.Lock()
	w.nextPollAt = make(map[string]time.Time)
	w.consecErrors = make(map[string]int)
	w.lastErrLog = make(map[string]errLog)
	w.pollMu.Unlock()

	safe.Go("settlement:tracker", func() {
		t := time.NewTicker(w.Interval)
		defer t.Stop()
		for {
			func() {
				defer safe.Guard("settlement:tracker:tick", func(panicked bool) {
					if panicked {
						select {
						case <-time.After(2 * time.Second):
						case <-ctx.Done():
						}
					}
				})
				w.tick(ctx)
			}()
			select {
			case <-ctx.Done():
				return
			case <-t.C:
			}
		}
	})
}

func (w *OrderTracker) tick(ctx context.Context) {
	now := time.Now()
	nowUTC := now.UTC()

	// Single BadgerDB View scan for all active + creating statuses (avoids 3
	// separate transactions and double-scanning awaiting_payment on every tick).
	statuses := []string{
		cryptorefills.QuoteOrderCreating,
		cryptorefills.QuoteAwaitingPay,
		cryptorefills.QuotePaidStarted,
		cryptorefills.QuotePaidReceived,
		cryptorefills.QuoteDelivering,
		cryptorefills.QuoteManualReview,
	}
	w.pollMu.Lock()
	terminalEvery := 5 * time.Minute
	if w.hasUrgentTerminal {
		terminalEvery = 60 * time.Second
	}
	includeTerminal := w.lastTerminalScan.IsZero() || now.Sub(w.lastTerminalScan) >= terminalEvery
	if includeTerminal {
		w.lastTerminalScan = now
	}
	w.pollMu.Unlock()
	if includeTerminal {
		statuses = append(statuses, cryptorefills.QuoteExpired, cryptorefills.QuoteFailed)
	}

	tracked, err := w.Store.ListQuotesByStatuses(statuses, 0)
	if err != nil {
		log.Printf("tracker: list tracked quotes: %v", err)
		return
	}
	if len(tracked) == 0 {
		if includeTerminal {
			w.pollMu.Lock()
			w.hasUrgentTerminal = false
			w.pollMu.Unlock()
		}
		return
	}

	// 1) Local expiry sweep: only run the write sweep when at least one
	// awaiting_payment quote is actually past ExpiresAt.
	hasExpirable := false
	urgentTerminal := false
	for _, q := range tracked {
		if q.Status == cryptorefills.QuoteAwaitingPay && nowUTC.After(q.ExpiresAt) {
			hasExpirable = true
		}
		if includeTerminal && (q.Status == cryptorefills.QuoteExpired || q.Status == cryptorefills.QuoteFailed) && q.PaymentObserved && q.NeedsSupplierPoll() {
			urgentTerminal = true
		}
	}
	if includeTerminal {
		w.pollMu.Lock()
		w.hasUrgentTerminal = urgentTerminal
		w.pollMu.Unlock()
	}
	if hasExpirable {
		if n, err := w.Store.SweepExpiredQuotes(nowUTC, 200); err == nil && n > 0 {
			log.Printf("tracker: expired %d unpaid quotes locally", n)
		}
	}

	// 2) Crash-window resolution for order-creation intents (local DB work
	// only — no supplier budget is consumed here).
	for _, q := range tracked {
		if q.Status != cryptorefills.QuoteOrderCreating {
			continue
		}
		// Only a fabricated (TESTSIM-) id belongs to the simulated
		// supplier; polling the REAL supplier for it would burn budget
		// and flag manual review. The admin test-pay endpoint drives
		// those. A listed test wallet's quote is NOT one of them: it
		// has a real supplier order behind it and is resolved (and
		// later polled) exactly like any other purchase.
		if q.SimulatedSupplier() {
			continue
		}
		w.resolveCreating(ctx, q)
	}

	// 3) Global breaker check: while open, no order polls at all.
	if until, open := w.breakerOpen(); open {
		w.logSkipOnce(fmt.Sprintf("tracker: order polling paused by circuit breaker until %s", until.UTC().Format(time.RFC3339)))
		return
	}

	// 4) Endpoint cooldown check: if the scheduler says the next order
	// poll would be rejected anyway (supplier 429 window / remote budget),
	// skip the entire pass. One supplier-state question costs nothing;
	// burning one rejection per order per tick is what used to flood the
	// log and deepen the budget hole.
	if wait := w.CR.OrderPollWait(); wait > 2*time.Second {
		w.logSkipOnce(fmt.Sprintf("tracker: order polling paused %s (order endpoint cooling down; supplier budget recovering)", wait.Round(time.Second)))
		return
	}

	// 5) Bulk budget gate — refuse this entire pass if our own supplier
	// queue is already loaded. Prevents a thundering-herd burst from
	// every tracker tick re-driving the same 429 window.
	stats := w.CR.QueueStats()
	if stats.Queued >= w.MaxOrders {
		w.logSkipOnce(fmt.Sprintf("tracker: supplier queue full (%d/%d), skipping this pass", stats.Queued, w.MaxOrders))
		return
	}

	// 6) Poll only DUE quotes, highest priority first, capped per pass.
	due := make([]db.Quote, 0, len(tracked))
	for _, q := range tracked {
		if ctx.Err() != nil {
			return
		}
		if q.Status == cryptorefills.QuoteOrderCreating {
			continue
		}
		// Only a fabricated (TESTSIM-) id is driven by the admin test-pay
		// endpoint instead of the real supplier poller. A listed test
		// wallet's order is a real supplier order: if the buyer really
		// pays the invoice, this poller is what delivers the product.
		if q.SimulatedSupplier() {
			continue
		}
		if q.NeedsSupplierPoll() && w.markDue(q, now) {
			due = append(due, q)
		}
	}
	if len(due) == 0 {
		return
	}
	// Priority: delivering > payment_received > payment_started >
	// awaiting_payment > background reconciliation. Within a class, keep DB
	// order (newest first).
	sortQuotesByPriority(due)
	due = capPollPass(due)
	for _, q := range due {
		if ctx.Err() != nil {
			return
		}
		w.pollMu.Lock()
		w.nextPollAt[q.ID] = now.Add(pollIntervalFor(q, now))
		w.pollMu.Unlock()
		w.trackOne(ctx, q)
	}
}

// logSkipOnce logs a skip reason at most once per cooldownSkipLogEvery so
// a stuck supplier can never flood the log again.
func (w *OrderTracker) logSkipOnce(msg string) {
	w.breakerMu.Lock()
	defer w.breakerMu.Unlock()
	if time.Since(w.skipLogAt) < cooldownSkipLogEvery {
		return
	}
	w.skipLogAt = time.Now()
	log.Print(msg)
}

// markDue reports whether this quote should be polled now, and (re)arms
// its due time. First sight of a quote is staggered pseudo-randomly across
// its natural interval so a restart does not poll-burst every order at
// once.
func (w *OrderTracker) markDue(q db.Quote, now time.Time) bool {
	interval := pollIntervalFor(q, now)
	w.pollMu.Lock()
	defer w.pollMu.Unlock()
	next, ok := w.nextPollAt[q.ID]
	if !ok {
		// Stagger: deterministic hash of the quote id spread over the
		// interval. No quotes are due instantly after a restart.
		h := fnv.New32a()
		_, _ = h.Write([]byte(q.ID))
		offset := time.Duration(uint64(h.Sum32()) % uint64(interval)) //nolint:gosec // hash mod is fine
		w.nextPollAt[q.ID] = now.Add(offset)
		return false
	}
	if now.Before(next) {
		return false
	}
	// Only SELECTED quotes are re-armed by tick. Re-arming every due
	// candidate before applying the per-tick cap starves the discarded ones.
	// Opportunistic pruning: if the maps grew large (long-lived process,
	// many churned quotes), drop entries that are no longer tracked.
	if len(w.nextPollAt) > 4096 {
		for id, t := range w.nextPollAt {
			if t.Before(now.Add(-2 * time.Hour)) {
				delete(w.nextPollAt, id)
				delete(w.consecErrors, id)
				delete(w.lastErrLog, id)
			}
		}
	}
	return true
}

// lateMoneyReconcileInterval is the cadence for a quote the shop expired on
// its own clock and is still re-asking the supplier about (see
// db.LateMoneyReconcileWindow). Owner, 2026-10-17: "expired olsa bile 6
// saatte bir bak expired olanlara 3 gün boyunca".
//
// It is the least urgent class in the tracker: slow enough that days of
// abandoned carts cannot consume the poll budget a buyer on the pay screen
// needs, and short enough that a payment the supplier confirms late is still
// picked up inside the window (72h / 6h ≈ 12 chances per quote).
const lateMoneyReconcileInterval = 6 * time.Hour

// pollIntervalFor is the adaptive schedule. Fresh awaiting_payment orders
// poll fast (the customer is actively on the payment page and the webhook
// may not be configured), then decay as the order ages. Paid orders poll
// fast because delivery typically completes within seconds.
func pollIntervalFor(q db.Quote, now time.Time) time.Duration {
	switch q.Status {
	case cryptorefills.QuoteDelivering:
		return 8 * time.Second
	case cryptorefills.QuotePaidReceived, cryptorefills.QuotePaidStarted, cryptorefills.QuoteAwaitingPay:
		return 10 * time.Second
	case cryptorefills.QuoteExpired, cryptorefills.QuoteFailed:
		if q.PaymentObserved {
			return 60 * time.Second // real money to reconcile: keep it tight
		}
		return lateMoneyReconcileInterval
	default:
		return 60 * time.Second // manual/legacy expiry reconciliation, not a pay prompt
	}
}

// pollRank orders one tracker pass. Lower is more urgent.
//
// The live payment states (0-3) are quotes a human is waiting on right now.
// The background states (4-5) are reconciliation rows that NeedsSupplierPoll
// keeps alive for a long time — manual_review forever, expired/failed until
// their late-money window closes. They are PERMANENT RESIDENTS of the tracked
// set, which is why they must rank below every live state: with one shared
// rank the oldest residents filled the whole per-pass cap and a buyer who had
// just paid was truncated out of every pass.
func pollRank(status string) int {
	switch status {
	case cryptorefills.QuoteDelivering:
		return 0
	case cryptorefills.QuotePaidReceived:
		return 1
	case cryptorefills.QuotePaidStarted:
		return 2
	case cryptorefills.QuoteAwaitingPay:
		return 3
	case cryptorefills.QuoteManualReview:
		return 4
	default: // expired / failed reconciliation
		return 5
	}
}

// livePollRank is the highest rank that a human is actively waiting on.
const livePollRank = 3

// sortQuotesByPriority is a stable sort by pollRank, so the DB's
// newest-first order is preserved inside each class.
func sortQuotesByPriority(qs []db.Quote) {
	// Insertion sort: the slice is tiny (≤ MaxOrders) and stability matters.
	for i := 1; i < len(qs); i++ {
		for j := i; j > 0 && pollRank(qs[j].Status) < pollRank(qs[j-1].Status); j-- {
			qs[j], qs[j-1] = qs[j-1], qs[j]
		}
	}
}

// capPollPass applies MaxPollsPerTick WITHOUT letting background
// reconciliation starve a live purchase.
//
// A plain `due[:MaxPollsPerTick]` over a rank-sorted slice is not enough on
// its own: ranks 0-3 can legitimately be empty for a whole pass while dozens
// of expired/manual rows are due, and the next pass can be the one where the
// buyer's payment finally needs observing. Live rows are therefore served
// first and background rows only take whatever is left over — and, so a large
// resident backlog can never push a live row out either, live rows are taken
// first regardless of how many background rows are waiting.
func capPollPass(due []db.Quote) []db.Quote {
	if len(due) <= MaxPollsPerTick {
		return due
	}
	out := make([]db.Quote, 0, MaxPollsPerTick)
	for _, q := range due {
		if pollRank(q.Status) <= livePollRank {
			out = append(out, q)
			if len(out) == MaxPollsPerTick {
				return out
			}
		}
	}
	for _, q := range due {
		if pollRank(q.Status) > livePollRank {
			out = append(out, q)
			if len(out) == MaxPollsPerTick {
				return out
			}
		}
	}
	return out
}

// creationRecoveryGrace bounds how long a LIVE process may hold an
// order_creating intent without the request-start marker (between the
// write-ahead intent row and the marker commit — microseconds in practice).
// Anything older is a crash remnant, not in-flight work.
const creationRecoveryGrace = 15 * time.Second

// maxCreationAttempts bounds total supplier order-creation attempts for one
// intent (the live call + one tracker re-dispatch). The supplier has no
// idempotency key, so the bound is the duplicate-order guard for the
// recovery path.
const maxCreationAttempts = 2

// resolveCreating owns the order_creating crash window. The durable
// request-start marker (Quote.SupplierRequestAt, committed immediately
// before the CreateOrder call) splits it into two safe halves:
//
//   - marker ZERO: the process died between the write-ahead intent and the
//     marker commit; no request was dispatched, so no supplier order can
//     exist. The intent is re-dispatched (bounded by OrderAttempts) and the
//     purchase completes; a failed re-dispatch flips the quote to failed.
//   - marker SET: the request left (or left and lost its response in the
//     crash). The supplier has no order-listing endpoint, so the order id
//     cannot be re-attached; past the stale bound the quote becomes
//     manual_review — visible, never silent.
//
// The stale clock runs from the marker, NOT from the quote write: the local
// supplier queue may legitimately hold the call for a while, and the
// in-flight round trip is bounded by the supplier call timeout, which the
// config validation requires StaleAfter to exceed.
func (w *OrderTracker) resolveCreating(ctx context.Context, q db.Quote) {
	if ctx.Err() != nil {
		return
	}
	if q.SupplierOrderID != "" {
		// The response link survived, but invoice attachment may not have.
		if time.Since(q.UpdatedAt) < creationRecoveryGrace {
			return
		}
		callCtx, cancel := supplierQuoteContext(ctx, q)
		defer cancel()
		order, err := w.CR.GetOrder(callCtx, q.SupplierOrderID)
		if err == nil {
			w.attachRecoveredOrder(q, order)
		}
		return
	}
	if q.SupplierRequestAt.IsZero() {
		if time.Since(q.UpdatedAt) < creationRecoveryGrace {
			return // still inside the live-process window; act next tick
		}
		if q.OrderAttempts >= maxCreationAttempts {
			// A re-dispatch was already spent (or the bound is exhausted):
			// stop and surface it instead of looping supplier calls.
			if err := w.Store.MarkQuoteManualReview(q.ID, "order-creation recovery bound exhausted: supplier request start was never durable; operator must inspect and re-create the quote"); err == nil {
				log.Printf("CRITICAL tracker: quote %s creation-recovery bound exhausted, flagged manual review", q.ID)
			}
			return
		}
		w.redeliverCreation(ctx, q)
		return
	}
	if time.Since(q.SupplierRequestAt) > w.StaleAfter {
		if err := w.Store.MarkQuoteManualReview(q.ID, "order creation crash window: supplier order may exist but is unattributable (no supplier listing endpoint); the unpaid order expires on the supplier side"); err == nil {
			log.Printf("CRITICAL tracker: quote %s stuck in order_creating since %s, flagged manual review", q.ID, q.SupplierRequestAt.UTC().Format(time.RFC3339))
		}
	}
}

// redeliverCreation re-sends the supplier order for an intent that provably
// never reached the supplier (crash between the write-ahead row and the
// request-start marker). The request is rebuilt from the durable quote
// fields and the outcome is attached through the same conditional
// transition as the live path.
func (w *OrderTracker) redeliverCreation(ctx context.Context, q db.Quote) {
	if !q.ExpiresAt.IsZero() && !q.ExpiresAt.After(time.Now()) {
		_ = w.Store.HoldQuote(q.ID, "undispatched purchase intent is too old; review rather than create a surprise order")
		return
	}
	var req cryptorefills.CreateOrderRequest
	if len(q.SupplierRequest) > 0 {
		if err := json.Unmarshal(q.SupplierRequest, &req); err != nil || len(req.Deliveries) == 0 {
			_ = w.Store.HoldQuote(q.ID, "stored supplier request is invalid; not redispatched")
			return
		}
	} else {
		// Compatibility for old SINGLE-item rows only. A joined batch label
		// cannot reconstruct its deliveries, countries or phone beneficiaries.
		if q.ProductCountry == "" || strings.Contains(q.ProductID, " + ") {
			_ = w.Store.HoldQuote(q.ID, "legacy batch lacks an exact supplier request; never reconstructed from display labels")
			return
		}
		beneficiary := q.BeneficiaryAccount
		if beneficiary == "" {
			beneficiary = q.PhoneNumber
			if beneficiary == "" {
				beneficiary = q.CustomerEmail
			}
		}
		d := cryptorefills.Delivery{BrandName: q.ProductID, CountryCode: q.ProductCountry, Denomination: q.Denomination, BeneficiaryAccount: beneficiary}
		if strings.EqualFold(q.Denomination, "range") {
			value := q.ProductValue
			d.ProductValue = &value
		}
		req = cryptorefills.CreateOrderRequest{Payment: cryptorefills.OrderPayment{Type: "via", PaymentVia: "USER_WALLET", Coin: q.Coin, Network: q.Network}, Lang: i18n.SupplierLang(q.Lang), Acquisition: &cryptorefills.Acquisition{UTMSource: "nimshop"}}
		if q.CustomerEmail != "" {
			req.User = &cryptorefills.OrderUser{Email: q.CustomerEmail}
		}
		for i := 0; i < q.Quantity; i++ {
			req.Deliveries = append(req.Deliveries, d)
		}
	}
	// The v6 partner idempotency key: this is a REDISPATCH of a request that
	// was frozen for this exact quote, so the partner API must be told it is
	// the same order. Without it a create that actually succeeded upstream —
	// but whose answer never reached us — would open a second order for the
	// same cart. (The user.email the partner API requires is already in the
	// stored payload: it was stamped before the payload was frozen.)
	if w.CR != nil && w.CR.PartnerMode() {
		req.ExternalOrderID = q.ID
	}
	// The CAS succeeds for exactly one live handler/recovery worker. A set
	// marker NEVER gets refreshed or cleared, even after timeout/restart.
	if err := w.Store.MarkSupplierRequestStarted(q.ID); err != nil {
		return
	}
	callCtx, cancel := supplierQuoteContext(ctx, q)
	defer cancel()
	order, err := w.CR.CreateOrder(callCtx, &req)
	if err != nil {
		if !cryptorefills.CreateOutcomeAmbiguous(err) {
			_ = w.Store.MarkSupplierFailure(q.ID, "supplier rejected recovery: "+err.Error())
		}
		return
	}
	w.attachRecoveredOrder(q, order)
}

func (w *OrderTracker) attachRecoveredOrder(q db.Quote, order *cryptorefills.Order) {
	if err := w.Store.RecordSupplierOrder(q.ID, order); err != nil {
		_ = w.Store.HoldQuote(q.ID, "recovered supplier link could not be stored")
		return
	}
	now := time.Now().UTC()
	_, err := cryptorefills.ValidatePayableOrder(order, now)
	if err != nil {
		_ = w.Store.HoldQuote(q.ID, "recovered order is not safely payable; verify supplier state")
		if cryptorefills.MapToQuoteStatus(order.Status) != "awaiting_payment" {
			_, _ = ApplySupplierOrderNotify(w.Store, q.ID, order)
		}
		return
	}
	if order.Network == "" && !order.IsLightning() {
		order.Network = "Polygon (Matic)"
	} else if order.Network == "" {
		order.Network = "Lightning"
	}
	if err := w.Store.AttachQuotePayment(q.ID, order.ID, order.WalletAddress, order.Coin, order.CoinAmount, order.Network, cryptorefills.PaymentExpiryFor(order, now)); err != nil {
		_ = w.Store.HoldQuote(q.ID, "recovered invoice attachment failed; do not issue a replacement")
	}
}

// Preserve the original customer's mandatory attribution in background calls,
// rather than forwarding a webhook server's IP or inventing a customer IP.
func supplierQuoteContext(parent context.Context, q db.Quote) (context.Context, context.CancelFunc) {
	ctx, cancel := context.WithTimeout(parent, 20*time.Second)
	ctx = cryptorefills.WithActor(ctx, "system:tracker")
	ctx = cryptorefills.WithEndUserIP(ctx, q.EndUserIP)
	ctx = cryptorefills.WithEndUserAgent(ctx, q.EndUserAgent)
	return ctx, cancel
}

// backoffSchedule returns the wait before the next poll attempt after a
// TRANSIENT supplier call failed: 30s, 90s, 4m30s, 13m30s, 30min cap, with
// ±20% jitter so many paused orders do not re-synchronize into a stampede.
func backoffSchedule(consecutive int) time.Duration {
	var d time.Duration
	switch {
	case consecutive <= 1:
		d = 30 * time.Second
	case consecutive == 2:
		d = 90 * time.Second
	case consecutive == 3:
		d = 4*time.Minute + 30*time.Second
	case consecutive == 4:
		d = 13*time.Minute + 30*time.Second
	default:
		d = 30 * time.Minute
	}
	return jitter(d)
}

// jitter widens d by ±20% so many paused orders do not re-synchronize
// into a synchronized stampede when the cooldown lifts.
func jitter(d time.Duration) time.Duration {
	if d <= 0 {
		return d
	}
	spread := d / 5 // 20%
	var buf [8]byte
	if _, err := rand.Read(buf[:]); err != nil {
		return d // no entropy → no jitter, still a valid delay
	}
	offset := binary.LittleEndian.Uint64(buf[:]) % uint64(2*spread+1)
	return d - spread + time.Duration(offset)
}

// classifyPollError decides whether a GetOrder failure is TRANSIENT
// (back off, retry forever, never bother the operator) or PERMANENT
// (the supplier definitively answered that this order cannot be polled —
// flag manual review so a stuck order is visible).
func classifyPollError(err error) (permanent bool, reason string) {
	var rl *cryptorefills.RateLimitError
	if errors.As(err, &rl) {
		return false, "supplier 429"
	}
	if errors.Is(err, cryptorefills.ErrBudgetWait) || errors.Is(err, cryptorefills.ErrQueueFull) {
		return false, "local supplier queue budget"
	}
	var pe *cryptorefills.ProblemError
	if errors.As(err, &pe) {
		switch pe.HTTPStatus {
		case 400, 401, 403, 404, 422:
			return true, fmt.Sprintf("supplier policy HTTP %d", pe.HTTPStatus)
		default:
			return false, "supplier problem response"
		}
	}
	var se *cryptorefills.SupplierError
	if errors.As(err, &se) {
		if se.Edge {
			// nginx's "403 Forbidden" page from a WAF or rate limiter in
			// front of the API: the supplier never looked at the order.
			return false, fmt.Sprintf("supplier edge HTTP %d (not an API answer)", se.Status)
		}
		switch se.Status {
		case http400, http401, http403, http404:
			// The supplier definitively refused: order unknown, partner
			// key problem, or a request the supplier will never accept.
			// Retrying forever cannot fix a 404; surface it.
			return true, fmt.Sprintf("supplier %d", se.Status)
		default:
			// 429 handled above; 5xx and anything else is transient.
			return false, fmt.Sprintf("supplier HTTP %d", se.Status)
		}
	}
	// Timeouts, connection refused/ reset, TLS errors, DNS... all transient.
	if errors.Is(err, context.DeadlineExceeded) || errors.Is(err, context.Canceled) {
		return false, "timed out"
	}
	if _, ok := err.(net.Error); ok {
		return false, "network error"
	}
	return false, "transient error"
}

// Convenience aliases so classifyPollError reads cleanly without importing
// net/http here.
const (
	http400 = 400
	http401 = 401
	http403 = 403
	http404 = 404
)

// noteTransientFailure feeds the global breaker. Returns true when the
// breaker just OPENED (for a single loud log line).
func (w *OrderTracker) noteTransientFailure(now time.Time) bool {
	w.breakerMu.Lock()
	defer w.breakerMu.Unlock()
	if w.breakerWindowAt.IsZero() || now.Sub(w.breakerWindowAt) > breakerWindow {
		w.breakerWindowAt = now
		w.breakerWindowErr = 0
	}
	w.breakerWindowErr++
	if w.breakerWindowErr < breakerThreshold {
		return false
	}
	if !w.breakerReopensAt.After(now) { // not already open
		streak := w.breakerStreak + 1
		open := breakerBaseOpen << (streak - 1) //nolint:gosec // bounded by max below
		if open > breakerMaxOpen || open <= 0 {
			open = breakerMaxOpen
		}
		w.breakerOpenedAt = now
		w.breakerReopensAt = now.Add(open)
		w.breakerStreak = streak
		w.breakerWindowErr = 0
		return true
	}
	return false
}

// breakerOpen returns (reopensAt, true) while the breaker is open.
func (w *OrderTracker) breakerOpen() (time.Time, bool) {
	now := time.Now()
	w.breakerMu.Lock()
	defer w.breakerMu.Unlock()
	if w.breakerReopensAt.After(now) {
		return w.breakerReopensAt, true
	}
	return time.Time{}, false
}

// notePollSuccess resets the breaker streak and clears per-quote state.
func (w *OrderTracker) notePollSuccess(q db.Quote) {
	w.pollMu.Lock()
	if w.nextPollAt == nil {
		w.nextPollAt = make(map[string]time.Time)
	}
	w.nextPollAt[q.ID] = time.Now().Add(pollIntervalFor(q, time.Now()))
	delete(w.consecErrors, q.ID)
	delete(w.lastErrLog, q.ID)
	w.pollMu.Unlock()
	w.breakerMu.Lock()
	w.breakerStreak = 0
	w.breakerMu.Unlock()
}

// trackOne polls one supplier order and applies the conditional transition.
// Transient errors back the quote off exponentially and NEVER escalate;
// permanent supplier refusals flag manual review exactly once.
func (w *OrderTracker) trackOne(ctx context.Context, q db.Quote) {
	callCtx, cancel := supplierQuoteContext(ctx, q)
	defer cancel()
	order, err := w.CR.GetOrder(callCtx, q.SupplierOrderID)
	if err != nil {
		// The supplier's "no such order" (a bare 404) is an ANSWER, not an
		// outage: the order is not visible to the shop's partner key, and
		// in practice it predates the v6 PARTNER API entirely. Asking again
		// cannot change it, so the order is marked and dropped out of the
		// poll set; an operator is told what is missing and why.
		if cryptorefills.IsOrderNotFound(err) {
			if merr := w.Store.MarkSupplierOrderUnknown(q.ID); merr != nil {
				log.Printf("tracker: quote %s: could not record the supplier's 404: %v", q.ID, merr)
			}
			// Only an order that money could still be sitting on needs a
			// human. A long-dead, unpaid invoice the supplier cannot see
			// is simply finished: flagging it would just fill the review
			// queue with rows nobody can act on.
			moneyPossible := q.PaymentObserved ||
				q.Status == cryptorefills.QuoteAwaitingPay ||
				q.Status == cryptorefills.QuotePaidStarted ||
				q.Status == cryptorefills.QuotePaidReceived ||
				q.Status == cryptorefills.QuoteDelivering
			if q.Status != cryptorefills.QuoteManualReview && moneyPossible {
				reason := "the supplier does not recognise this order (HTTP 404): it is not a partner order (it predates the v6 PARTNER API, or it belongs to another partner key), so it can never be polled, synced or cancelled. Check whether the buyer paid and settle it by hand."
				if merr := w.Store.MarkQuoteManualReview(q.ID, reason); merr == nil {
					log.Printf("tracker: quote %s flagged manual review (supplier 404: not a partner order); polling stopped", q.ID)
				}
			} else if q.Status != cryptorefills.QuoteManualReview {
				log.Printf("tracker: order %s is not visible to the supplier (404) and carries no payment; polling stopped", q.SupplierOrderID)
			}
			return
		}
		permanent, class := classifyPollError(err)
		if permanent {
			// A definitive supplier refusal will not heal by polling.
			// Flag once and back off. Manual-review quotes remain reconcilable.
			if q.Status != cryptorefills.QuoteManualReview {
				if merr := w.Store.MarkQuoteManualReview(q.ID, "supplier refuses to serve this order ("+class+"): "+err.Error()+"; operator must inspect"); merr == nil {
					log.Printf("CRITICAL tracker: quote %s flagged manual review (%s)", q.ID, class)
				}
			}
			w.pollMu.Lock()
			w.nextPollAt[q.ID] = time.Now().Add(5 * time.Minute)
			delete(w.consecErrors, q.ID)
			w.pollMu.Unlock()
			return
		}
		w.pollMu.Lock()
		w.consecErrors[q.ID]++
		consec := w.consecErrors[q.ID]
		backoff := backoffSchedule(consec)
		w.nextPollAt[q.ID] = time.Now().Add(backoff)
		var last errLog
		if l, ok := w.lastErrLog[q.ID]; ok {
			last = l
		}
		w.pollMu.Unlock()
		opened := w.noteTransientFailure(time.Now())
		if opened {
			log.Printf("tracker: TRANSIENT failures clustered (supplier budget storm) — pausing all order polls via circuit breaker")
		}
		if last.msg != class || time.Since(last.at) > errLogDedupWindow {
			w.pollMu.Lock()
			w.lastErrLog[q.ID] = errLog{msg: class, at: time.Now()}
			w.pollMu.Unlock()
			log.Printf("tracker: order %s poll paused %s (attempt %d, %s): %v",
				q.SupplierOrderID, backoff.Round(time.Second), consec, class, err)
		}
		return
	}
	changed, err := ApplySupplierOrderNotify(w.Store, q.ID, order)
	if err != nil {
		log.Printf("tracker: quote %s persistence failure: %v", q.ID, err)
		return
	}
	w.notePollSuccess(q)
	if changed && cryptorefills.MapToQuoteStatus(order.Status) == cryptorefills.QuoteFulfilled {
		if latest, e := w.Store.GetQuote(q.ID); e == nil {
			w.notifyFulfilled(latest)
		}
	}
}

// MailNotifyFn is the seam for the fulfilled-order EMAIL hook; main wires it.
// Both shapes of mail ride it:
//
//   - a gift note for the recipient, when the quote carries the buyer-supplied
//     GiftChannel/GiftMessage, and
//   - the order confirmation every OTHER purchase gets at its delivery address
//     (owner, 2026-10-05: "satın alımlarda hediye olsun olmasın e-posta gider").
//
// So the gate is the RECIPIENT ADDRESS, never the gift channel: a plain
// purchase used to be skipped here, which is exactly why its buyer never heard
// from the shop. The mailtrap builder picks the wording (gift note vs. self
// confirmation) from the quote itself, so one hook serves both.
//
// When this hook returns, the notifier has already persisted GiftNotifiedAt
// (the durable "fulfilled-order email dispatched" marker), so a subsequent
// retry over the same quote is a no-op.
var mailNotifyFnVal atomic.Value // func(db.Quote)

// SetMailNotifyFn wires the fulfilled-order email hook. Safe to call at any
// time; a nil fn simply detaches it again (tests).
func SetMailNotifyFn(fn func(q db.Quote)) { mailNotifyFnVal.Store(fn) }

func mailNotifyFn() func(q db.Quote) {
	fn, _ := mailNotifyFnVal.Load().(func(q db.Quote))
	return fn
}

// HasMailRecipient reports whether a fulfilled quote has an inbox to mail —
// the buyer's own address on a plain purchase, the recipient's on an emailed
// gift. Phone-only top-ups carry no address at all (the credit lands on the
// number), so they stay silent instead of mailing nobody.
func HasMailRecipient(q db.Quote) bool { return strings.TrimSpace(q.CustomerEmail) != "" }

// notifyFulfilled fires the fulfilled-order email. The wallet memo is NOT sent
// here: it goes out at payment confirmation (see ApplySupplierOrderNotify).
func (w *OrderTracker) notifyFulfilled(q db.Quote) {
	// Fulfilled-order email: EVERY purchase with a delivery address, gift or
	// not (owner, 2026-10-05). The hook owns its own send-once marker.
	if fn := mailNotifyFn(); fn != nil && HasMailRecipient(q) {
		qq := q
		safe.Go("settlement:mail-notify", func() { fn(qq) })
	}
}

// NotifyFulfilled shares the post-commit notification hook with webhooks.
func NotifyFulfilled(q db.Quote) { (&OrderTracker{}).notifyFulfilled(q) }
