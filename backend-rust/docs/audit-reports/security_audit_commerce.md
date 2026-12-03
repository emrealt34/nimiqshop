# Defensive Security Audit: Commerce, Quotes, Orders, Cashback, Poolstake, Ratings, Quiz, Support, Webhooks, Settlement & Database

**Target Codebase:** `/working_dir/c_0d5a1c40f4dd0c52/artifacts/file_generation/ttl=63d/intermediate/nimiqshop/nimiqshop-cb96141803bc989922e77796b67d772394f64db9/backend`  
**Audit Date:** 2026-12-03  
**Scope:** `internal/handlers/` (commerce, quotes, batch, limits, orders, webhooks, ratings, support, quiz, cashback, poolstake, test endpoints), `internal/db/`, `internal/money/`, `internal/settlement/`, `internal/cryptorefills/`, `internal/mailtrap/`, and route wiring in `cmd/server/main.go`.  
**Purpose:** Identify concrete vulnerabilities, concurrency/TOCTOU flaws, economic/business-logic bypasses, DoS vectors, and precision/injection issues, and define exact **Rust remediation requirements** for the migration.

---

## Executive Summary & Severity Counts

| Severity | Count | Finding IDs |
| :--- | :---: | :--- |
| **Critical** | **2** | C-01, C-02 |
| **High** | **6** | H-01, H-02, H-03, H-04, H-05, H-06 |
| **Medium** | **7** | M-01, M-02, M-03, M-04, M-05, M-06, M-07 |
| **Low** | **4** | L-01, L-02, L-03, L-04 |
| **Total** | **19** | |

### Summary Table of All Findings

| ID | Severity | Title | Primary Location(s) |
| :--- | :--- | :--- | :--- |
| **C-01** | Critical | Promo-code `MaxTotalCashbackUSD` budget completely bypassed due to transaction ordering bug | `internal/db/quotes.go:449-481`, `internal/db/cashback_codes.go:519-542`, `internal/db/cashback.go:345` |
| **C-02** | Critical | Daily order, daily USD spend, and monthly USD spend limits bypassed via unpaid-status exclusion + `ack_active_checkout` | `internal/db/limits.go:15-26`, `internal/db/quotes.go:227-304`, `internal/handlers/quote_handlers.go:34,481-482` |
| **H-01** | High | Retroactive staker cashback minting on arbitrary historical non-staker purchases (`ReconcileStakerCashbackForUser` lacks time window) | `internal/db/cashback.go:388-548`, `internal/db/quotes.go:653-665` |
| **H-02** | High | Real on-chain NIM cashback payout triggerable via `UserTestPay` on pre-existing non-test quotes (`q.TestMode` unchecked) | `internal/handlers/user_test_pay.go:31-64`, `internal/handlers/test_accounts.go:70-78`, `internal/db/cashback.go:264` |
| **H-03** | High | Cache-busting unbounded full-database scan & O(U²) sort DoS on public `/api/cashback/leaderboard` | `internal/handlers/cashback_me.go:182-209`, `internal/db/cashback.go:647-810` |
| **H-04** | High | Unbounded full-table scan & O(N²) sort every 5 seconds in background `OrderTracker` | `internal/settlement/track.go:212-220`, `internal/db/quotes.go:733-770` |
| **H-05** | High | TOCTOU race conditions on support ticket/message limits and unauthorized reopening of admin-closed tickets | `internal/handlers/support_handlers.go:86-93,121-153,206-246,315-344`, `internal/db/support.go:13-87,175-253,309-335` |
| **H-06** | High | Webhook secret and cross-device stake-link bearer invite token transmitted in URL query parameters | `internal/handlers/webhook_handlers.go:43,107-116`, `internal/handlers/poolstake_link.go:332-360` |
| **M-01** | Medium | Unescaped `SupportURL` HTML attribute injection in outbound emails & incomplete email/CRLF validation | `internal/mailtrap/giftnote.go:648-650`, `internal/mailtrap/mail.go:344-357,387-398`, `internal/handlers/handlers.go:433-439` |
| **M-02** | Medium | Arbitrary client-supplied 48 KB PNG embedded inline in DKIM-signed outbound gift emails (`GifterIdenticon`) | `internal/handlers/quote_handlers.go:73,185,757-777`, `internal/mailtrap/giftnote.go:258-265,955-970` |
| **M-03** | Medium | Striped global mutex held across external network I/O in checkout handlers (cross-user head-of-line blocking DoS) | `internal/handlers/checkout_guard.go:23-31`, `internal/handlers/quote_handlers.go:147-529`, `internal/handlers/quote_batch.go:230-655` |
| **M-04** | Medium | Silent integer overflow / NaN handling in `money.FromFloat`, `Micros.String`, and `QuoteNIM` + float64 precision drift | `internal/money/money.go:119-142`, `internal/money/quote.go:18-31` |
| **M-05** | Medium | Unbounded quiz participation on cashback quizzes, N+1 full scans of `quiz:pay:*`, and GET-triggered DB write transactions | `internal/handlers/quiz_handlers.go:42-80,123-142`, `internal/db/quiz.go:449-451`, `internal/db/quiz_payout.go:120-139`, `internal/db/quiz_cashback.go:48,141-153` |
| **M-06** | Medium | Unsanitized, unbounded `User-Agent` persisted on quotes and replayed in background supplier polls | `internal/handlers/quote_handlers.go:445`, `internal/handlers/quote_batch.go:573`, `internal/settlement/track.go:582`, `internal/cryptorefills/client.go:463-467` |
| **M-07** | Medium | Quiz cashback code existence oracle and missing expiry/limit validation on `GET /api/cashback/code` | `internal/handlers/cashback_code_public.go:222-259` |
| **L-01** | Low | Unchecked type assertion `ctx.UserValue("id").(string)` in `GetUserQuote` | `internal/handlers/quote_handlers.go:1038` |
| **L-02** | Low | Raw UTF-8 byte-boundary slicing in support snippets and supplier error truncation | `internal/db/support.go:32-34,216-218`, `internal/cryptorefills/client.go:556-558` |
| **L-03** | Low | Process-global `blockingIndexReady` flag and silent read-only transaction deletes in `quote_index.go` | `internal/db/quote_index.go:77,150,163` |
| **L-04** | Low | Permissive `MAILTRAP_API_ENDPOINT` URL check (allows plaintext HTTP and internal/metadata IPs) | `internal/mailtrap/mail.go:131-141`, `internal/mailtrap/config.go:101-106` |

---

## Critical Findings

### C-01: Promo-Code `MaxTotalCashbackUSD` Budget Completely Bypassed Due to Transaction Ordering Bug
- **Severity:** Critical
- **Locations:**
  - `internal/db/quotes.go:449-481` (`transitionQuote`)
  - `internal/db/cashback_codes.go:454-468, 519-542` (`moveCodeReservation`, `cashbackUSDForQuote`)
  - `internal/db/cashback.go:345` (`enqueueCashbackOnFulfill`)
- **Root Cause:**
  Inside `transitionQuote`, when a quote transitions to `"fulfilled"`, promo-code redemption settlement runs at lines 449–460:
  ```go
  case "fulfilled":
      if err = CommitCodeRedemption(tx, q.CashbackCode, q.UserID, q.ID, cashbackUSDForQuote(tx, &q), time.Now().UTC()); err != nil {
          return err
      }
  ```
  However, `enqueueCashbackOnFulfill(tx, &q, ...)`—which creates the cashback record and writes `cashbackQuoteIndexKey(q.ID)` at `internal/db/cashback.go:345`—is not called until **line 479**, *after* `CommitCodeRedemption`. Despite the comment on `cashbackUSDForQuote` (`internal/db/cashback_codes.go:517-518`) stating *"It runs INSIDE the fulfillment transaction, after enqueueCashbackOnFulfill"*, the actual call order is reversed. Because `cashbackQuoteIndexKey(q.ID)` does not exist yet at line 452, `cashbackUSDForQuote` always encounters `ErrNotFound` and returns `0`. `moveCodeReservation` then releases `res.Amount` from `c.ReservedUSD` and adds `0` to `c.PaidUSD`.
- **Impact:**
  `c.PaidUSD` remains `0` permanently for every promo code. As each order fulfills, its reserved USD budget is freed without being recorded as spent. Because Nimiq wallet identities are free to mint (bypassing `MaxUsesPerUser`), an attacker can drain a promotional code's cashback pool arbitrarily far beyond the operator's `MaxTotalCashbackUSD` ceiling.
- **Rust Remediation Requirement:**
  - In the fulfillment transaction, call `enqueue_cashback_on_fulfill` **first** and return the exact computed `CashbackAmountMicros` (or `Option<CashbackRecord>`) directly as a return value.
  - Pass that returned `CashbackAmountMicros` directly into `commit_code_redemption` in the same ACID transaction (never rely on implicit index-key ordering).
  - Add a mandatory integration test verifying that after quote fulfillment, `paid_usd_micros` equals the computed cashback USD, `reserved_usd_micros` drops to `0`, and a subsequent quote that would exceed `max_total_cashback_usd` fails with `CodeLimitError::BudgetExceeded`.

---

### C-02: Daily Order, Daily Spend, and Monthly Spend Limits Bypassed via Unpaid-Status Exclusion + `ack_active_checkout`
- **Severity:** Critical
- **Locations:**
  - `internal/db/limits.go:15-26` (`countsAgainstDailyBudget`)
  - `internal/db/quotes.go:227-304` (`createQuoteWithPurchaseLimits`)
  - `internal/handlers/quote_handlers.go:34, 481-482` (`createQuoteRequest.AckActiveCheckout`, `createQuoteInner`)
  - `internal/handlers/quote_batch.go:69, 601-602` (`batchQuoteRequest.AckActiveCheckout`, `createQuoteBatchInner`)
- **Root Cause:**
  `countsAgainstDailyBudget` (`internal/db/limits.go:19-24`) explicitly excludes `"order_creating"`, `"awaiting_payment"`, and `"payment_started"` from daily and monthly purchase budgets. Concurrently, `createQuoteWithPurchaseLimits` (`internal/db/quotes.go:242-246`) allows any buyer to bypass the single-unresolved-checkout hold by setting `"ack_active_checkout": true` in the request payload. Because daily order count, daily USD spend, and monthly USD spend are enforced **only** at quote creation time—and unpaid live quotes are excluded from those counters—a buyer can open multiple concurrent `awaiting_payment` quotes (each up to the full daily/monthly limit, up to `MaxAttemptsPerDay = 200`) before paying any of them. Each quote sees `count == 0`, `spend == 0`, and `monthlySpend == 0`. Once all invoices are issued, the buyer can pay all of them within the 25-minute Lightning invoice window, and the settlement tracker fulfills every paid order with no budget re-check.
- **Impact:**
  Complete bypass of per-account daily order count limits, rolling 24-hour USD spend limits, and UTC calendar-month USD spend limits, defeating financial-exposure and anti-abuse controls.
- **Rust Remediation Requirement:**
  - Count active, unexpired unpaid quotes (`status IN ('order_creating', 'awaiting_payment', 'payment_started') AND now < payment_deadline`) toward the user's reserved daily order count, daily USD spend, and monthly USD spend inside the atomic checkout transaction.
  - Release the reservation automatically once a quote transitions to `expired`, `failed`, or `refunded` (matching the reservation model already intended for promo codes).
  - Serialize per-user checkout budget checks using a row-level lock (`SELECT ... FOR UPDATE` on a `user_budget_lock` row in PostgreSQL or `BEGIN IMMEDIATE` in SQLite).

---

## High Findings

### H-01: Retroactive Staker Cashback Minting on Arbitrary Historical Non-Staker Purchases
- **Severity:** High
- **Locations:**
  - `internal/db/cashback.go:388-548` (`ReconcileStakerCashbackForUser`)
  - `internal/db/quotes.go:653-665` (`UserStakerStakeDetailed`)
  - `internal/handlers/cashback_public.go:39-49` (`buyerBaseBps`)
  - `internal/db/stake_recheck.go:34-38` (`StakeRecheckWindow = time.Hour`)
- **Root Cause:**
  `ReconcileStakerCashbackForUser` is designed to repair orders fulfilled during a brief pool-indexing lag (1-hour `StakeRecheckWindow`), but it is also invoked directly from `UserStakerStakeDetailed` (`internal/db/quotes.go:654, 662`) on ordinary quote/profile lookups. Inside `ReconcileStakerCashbackForUser` (`internal/db/cashback.go:404-546`), there is **no time-window cutoff** (`row.CreatedAt`) and no verification that an active `StakeRecheck` record exists for the order. It scans the user's cashback rows and unconditionally revives `CashbackSkipped` rows (lines 425–485) and mints brand-new `CashbackQueued` adjustment payouts (`staker_reconcile`) for already-`CashbackPaid` historical rows (lines 507–545).
- **Impact:**
  A buyer can shop for weeks or months with `0 NIM` staked, accumulate non-staker orders, then temporarily stake any minimal positive amount (or link a wallet with minimal stake), call a quote or cashback endpoint to trigger `UserStakerStakeDetailed`, and retroactively claim staker-base NIM cashback payouts for all historical orders before immediately unstaking.
- **Rust Remediation Requirement:**
  - Remove all side-effecting cashback reconciliation calls from read/quote paths (`user_staker_stake_detailed` must be strictly read-only).
  - Restrict staker cashback reconciliation solely to the background `StakeRecheck` worker, and require an active, unexpired `stake_recheck` row (`now <= recheck.deadline` AND `quote.fulfilled_at >= now - Duration::from_secs(3600)`) inside the reconciliation transaction before upgrading or adjusting any cashback row.

---

### H-02: Real On-Chain Cashback Payout Triggerable via `UserTestPay` on Pre-Existing Non-Test Quotes
- **Severity:** High
- **Locations:**
  - `cmd/server/main.go:1133` (`POST /api/quotes/{id}/test-pay`)
  - `internal/handlers/user_test_pay.go:31-64` (`UserTestPay`)
  - `internal/handlers/test_accounts.go:70-78` (`canTestPay`)
  - `internal/handlers/admin_test_center.go:415-460` (`driveTestQuote`)
  - `internal/db/cashback.go:264` (`enqueueCashbackOnFulfill`)
- **Root Cause:**
  `POST /api/quotes/{id}/test-pay` is registered unconditionally in production (`cmd/server/main.go:1133`). Its authorization check `canTestPay(q)` (`internal/handlers/test_accounts.go:70-78`) verifies `h.isTestAccountUser(q.UserID)` and `!settledForTestPay(q)` but **omits a check that `q.TestMode == true`**. If a user creates a real quote while not on the test-accounts list (`q.TestMode == false`), and an admin subsequently adds that address to the test-accounts list before the quote settles, `UserTestPay` drives that `TestMode == false` quote to `fulfilled`. `enqueueCashbackOnFulfill` copies `cb.TestMode = q.TestMode` (`false`), queuing a **real** cashback payout. In addition, even when `q.TestMode == true`, `driveTestQuote` triggers `enqueueCashbackOnFulfill`, which debits real `stakeledger` balances (`debitLedger()`), commits promo-code counters, and fires real Mailtrap notifications.
- **Impact:**
  A test-account holder can force-fulfill an unpaid `TestMode == false` quote and trigger a genuine on-chain NIM payout from the shop's hot wallet without paying the invoice, as well as mutate real promo-code and stake-ledger state.
- **Rust Remediation Requirement:**
  - Require `quote.test_mode == true` unconditionally in both the handler (`can_test_pay`) and the database state transition (`apply_simulated_order_state` must reject any row where `test_mode == false`).
  - Gate the customer `test-pay` route behind an explicit non-production configuration flag or separate staging build feature (`#[cfg(feature = "test-pay")]`).
  - Ensure `quote.test_mode == true` transitions never debit production `stakeledger` balances or increment production promo-code redemption counters.

---

### H-03: Cache-Busting Unbounded Full-Database Scan & O(U²) Sort DoS on Public `/api/cashback/leaderboard`
- **Severity:** High
- **Locations:**
  - `cmd/server/main.go:1236` (`GET /api/cashback/leaderboard`)
  - `internal/handlers/cashback_me.go:182-209` (`CashbackLeaderboard`)
  - `internal/db/cashback.go:647-810` (`CashbackLeaderboardAndTotals`)
- **Root Cause:**
  `GET /api/cashback/leaderboard` is an unauthenticated public endpoint wrapped in `publicCached(60, 600, ...)`. However, `CashbackLeaderboard` (`internal/handlers/cashback_me.go:193`) accepts **arbitrary** `bucket` strings prefixed with `week:` or `month:` without syntax validation (`if !strings.HasPrefix(bucket, "week:") && !strings.HasPrefix(bucket, "month:")`). Any unique query value (e.g., `?bucket=week:<arbitrary>`) bypasses CDN/reverse-proxy caching and invokes `CashbackLeaderboardAndTotals` (`internal/db/cashback.go:647-810`), which:
  1. Executes an unbounded scan (`scanIndex(..., 0, ...)`) across 4 cashback status indexes (`paid`, `queued`, `sending`, `broadcast`).
  2. Performs up to 3 `getJSON` deserializations per cashback row (cashback record + quote record + user record).
  3. Sorts the aggregated user list using an **O(U²) nested-loop sort** (`internal/db/cashback.go:788-794`).
- **Impact:**
  An unauthenticated remote attacker can bypass caching with unique query parameters and trigger repeated full-database scans and quadratic sorts, causing CPU, disk I/O, and memory exhaustion.
- **Rust Remediation Requirement:**
  - Validate `bucket` strictly against an enum/regex (`all`, `week:YYYYWww`, `month:YYYY-MM` within a bounded date range such as current/past 12 periods) and reject invalid values with `400 Bad Request` before touching storage.
  - Replace full-table scans with pre-aggregated leaderboard tables/materialized views updated atomically when cashback rows transition to `queued`/`paid`, queried with `ORDER BY total_luna DESC LIMIT 50` using an index, and never use O(N²) sorting.

---

### H-04: Unbounded Full-Table Scan & O(N²) Sort Every 5 Seconds in Background `OrderTracker`
- **Severity:** High
- **Locations:**
  - `internal/settlement/track.go:212-220` (`OrderTracker.tick`)
  - `internal/db/quotes.go:733-770` (`ListQuotesByStatuses`)
- **Root Cause:**
  On every 5-second tick, `OrderTracker.tick` calls `w.Store.ListQuotesByStatuses(..., 0)` with **`limit = 0`** across 7 statuses including `QuoteExpired` and `QuoteFailed`. `ListQuotesByStatuses` (`internal/db/quotes.go:737-768`) scans every single record in those status indexes, JSON-decodes every historical expired/failed quote into a single slice in RAM, and sorts the entire slice with an **O(N²) selection/bubble sort** (`internal/db/quotes.go:762-768`). Because expired and failed quotes remain in their status indexes indefinitely, `N` grows monotonically—and an attacker can rapidly inflate `N` by minting free Nimiq wallets and abandoning 200 quotes/day per wallet.
- **Impact:**
  Progressive CPU saturation and OOM termination of the backend process every 5 seconds, halting fulfillment polling for all legitimate customers.
- **Rust Remediation Requirement:**
  - Maintain a dedicated poll-queue index (`needs_supplier_poll = true`, indexed by `(poll_rank, next_poll_at, updated_at DESC)`) and set `needs_supplier_poll = false` once a quote exits its `LateMoneyReconcileWindow` or reaches a final state.
  - Bound every tracker query with an explicit `LIMIT` (e.g., `LIMIT 200`) and use database-indexed ordering rather than loading and sorting full tables in memory.

---

### H-05: TOCTOU Race Conditions on Support Limits & Unauthorized Reopening of Admin-Closed Tickets
- **Severity:** High
- **Locations:**
  - `internal/handlers/support_handlers.go:86-93, 121-153, 206-246, 305-350`
  - `internal/db/support.go:13-87, 175-253, 309-335`
- **Root Cause:**
  1. **Open-ticket cap TOCTOU:** `CreateSupportTicket` (`support_handlers.go:86-93`) calls `CountOpenSupportTicketsForUser(userID, 25)` outside any transaction, then calls `h.Store.CreateSupportTicket` (`line 153`), which performs no count check inside `s.Update`. Concurrent requests bypass the 25-ticket limit.
  2. **Message cap TOCTOU:** `CreateSupportTicket` (`line 124`) and `AddSupportMessage` (`line 232`) check `ticket.MessageCount >= 500` on a stale read before calling `db.AddSupportMessage` (`internal/db/support.go:175-253`), which does not re-check the limit inside `s.Update`.
  3. **Closed-ticket reopen bypass:** `AddSupportMessage` (`support_handlers.go:206-246`) never checks whether `ticket.Status == "closed"` or `"resolved"`. `db.AddSupportMessage` (`internal/db/support.go:202-208`) unconditionally sets `t.Status = "waiting_admin"`, allowing any buyer to unilaterally reopen an admin-`closed` ticket—directly contradicting the policy in `UpdateSupportTicketStatusCustomer` (`support_handlers.go:304, 326-338`).
  4. **Status transition TOCTOU:** `UpdateSupportTicketStatusCustomer` (`support_handlers.go:316-340`) checks `allowedFrom` on a pre-fetched `ticket` and then calls `UpdateSupportTicketStatus(ticket.ID, newStatus)` with no expected-status CAS, allowing a buyer's request to overwrite a concurrent admin transition to `"closed"`.
- **Impact:**
  Bypass of anti-flooding storage/queue limits via concurrent requests and unauthorized reopening of closed support tickets.
- **Rust Remediation Requirement:**
  - Enforce all invariants atomically inside the database transaction:
    - `create_support_ticket`: lock per-user row / count open tickets inside the same transaction and reject if `>= 25`.
    - `add_support_message`: `SELECT ... FOR UPDATE` the ticket row, verify `user_id == caller_id`, `status != 'closed'`, and `message_count < 500` before inserting and incrementing.
    - `update_support_ticket_status_customer`: execute a conditional `UPDATE support_tickets SET status = $new WHERE id = $id AND user_id = $uid AND status = ANY($allowed_from)` and return `409 Conflict` if `rows_affected == 0`.

---

### H-06: Webhook Secret & Cross-Device Stake-Link Bearer Invite Token Transmitted in URL Query Parameters
- **Severity:** High
- **Locations:**
  - `internal/handlers/webhook_handlers.go:43, 107-116` (`CryptoRefillsWebhook`, `WebhookURLFor`)
  - `internal/handlers/poolstake_link.go:332-360` (`StakeAddressInviteInfo`)
- **Root Cause:**
  1. `WebhookURLFor` (`webhook_handlers.go:111`) appends `h.Cfg.CRWebhookKey` directly into the query string (`?key=` + `h.Cfg.CRWebhookKey`, also unescaped) and `CryptoRefillsWebhook` (`line 43`) accepts `?key=...`.
  2. `GET /api/poolstake/stake-address/invite?token=...` (`poolstake_link.go:338`) accepts a signed bearer JWT (`invite_token`) in the URL query string. Because `/api/poolstake/stake-address/invite/challenge` and `/invite/claim` require **no session cookie**, anyone who obtains a live `invite_token` from proxy/CDN access logs, browser history, or `Referer` headers can link their own staked wallet to the victim's account via `AddStakeAddressWithProof`—merging their stake group with the victim's account (sharing the account's boost-eligible spend budget and consuming the victim's `MaxLinkedStakeAddresses` slots).
- **Impact:**
  Secret/token exposure in HTTP access logs, CDN logs, browser history, and `Referer` headers; leaked webhook keys permit unauthenticated triggering of supplier `GetOrder` calls (partner API quota drain), and leaked invite tokens permit unauthorized stake-group merges on the victim's account.
- **Rust Remediation Requirement:**
  - For webhooks: authenticate via header-only secret (`X-Webhook-Key`) or HMAC-SHA256 request body signature (`X-Webhook-Signature` + timestamp replay window); if legacy query-string fallback must temporarily remain for supplier compatibility, strip/redact `key` in all HTTP access logs and error handlers and URL-encode when generating callback URLs.
  - For cross-device stake-link invites: transport the invite token in the URL fragment (`#stake_link=...`) on the client and send it exclusively in a `POST` JSON body (e.g., `POST /api/poolstake/stake-address/invite/inspect`) or `Authorization: Bearer` header—never in a `GET` query string. Bind each invite JWT (`jti`) to a single-use server-side record consumed atomically on claim.

---

## Medium Findings

### M-01: Unescaped `SupportURL` HTML Attribute Injection in Outbound Emails & Incomplete Email/CRLF Validation
- **Severity:** Medium
- **Locations:**
  - `internal/mailtrap/giftnote.go:648-650` (`htmlBody`)
  - `internal/mailtrap/mail.go:344-357, 373-382, 387-398` (`headers`, `toSDK`, `looksLikeAddress`)
  - `internal/handlers/handlers.go:433-439` (`validEmail`)
- **Root Cause:**
  1. On `internal/mailtrap/giftnote.go:649`, `u := safeURL(n.SupportURL)` is interpolated directly into `<a href="` + u + `"` **without `esc(u)`** (contrast with line 622 which properly uses `esc(cta)`). Go's `url.Parse` permits `"` in URL paths/queries, enabling HTML attribute breakout if `SupportURL` is misconfigured or ever becomes attacker-influenced.
  2. `validEmail` (`internal/handlers/handlers.go:433-439`) checks only `mail.ParseAddress(s) == nil` without verifying `parsed.Address == s && parsed.Name == ""` (unlike `ClaimQuizPrize` in `quiz_handlers.go:241-242`). This allows display-name strings such as `"Display <user@example.com>"` to pass checkout validation, only to fail later in `mailtrap.looksLikeAddress` (which rejects `<` and `>`), silently dropping post-payment receipt/gift emails.
  3. `looksLikeAddress` (`internal/mailtrap/mail.go:393`) checks `\n` but omits `\r` and other ASCII control characters, and `Message.headers()` (`mail.go:344-357`) passes `OrderID` and `MessageID` into headers without rejecting CRLF.
- **Impact:**
  HTML attribute injection sink in transactional emails, post-payment receipt delivery failures on display-name-smuggled email addresses, and potential header injection if relayed through SMTP.
- **Rust Remediation Requirement:**
  - Render all email HTML with a compile-time auto-escaping template engine (`askama` or `maud`) so every URL and text interpolation is escaped automatically.
  - Define a single validated `EmailAddress` newtype enforcing strict `addr-spec` format (no display names, no angle brackets, no ASCII control characters `<= 0x1F` or `0x7F`, length `<= 254`) and use it across checkout, quiz, and mailtrap. Strip/reject CR/LF on all custom email headers.

---

### M-02: Arbitrary Client-Supplied 48 KB PNG Embedded Inline in DKIM-Signed Outbound Gift Emails
- **Severity:** Medium
- **Locations:**
  - `internal/handlers/quote_handlers.go:73, 185, 757-777` (`normalizeGifterIdenticon`)
  - `internal/handlers/quote_batch.go:77, 191`
  - `internal/mailtrap/giftnote.go:258-265, 955-970` (`identiconImage`)
- **Root Cause:**
  `normalizeGifterIdenticon` accepts any buyer-supplied `data:image/png;base64,...` up to 48 KB (16×16 to 320×320 px) without verifying that it matches the buyer's Nimiq address identicon. `GiftNote.Build` attaches those raw client-supplied PNG bytes inline (`cid:buyer-identicon`) to the shop's DKIM-signed gift email sent to the recipient's email address.
- **Impact:**
  An authenticated buyer can abuse the shop's trusted sending domain to deliver arbitrary phishing graphics, offensive imagery, or spoofed brand logos to third-party email recipients, while also inflating BadgerDB quote records by up to ~64 KB per quote.
- **Rust Remediation Requirement:**
  - Remove `gifter_identicon` from the client checkout API entirely.
  - Render the buyer's Nimiq identicon deterministically on the server from `user.nimiq_address` (or omit it if not rendered server-side) when constructing the outbound email.

---

### M-03: Striped Global Mutex Held Across External Network I/O in Checkout Handlers (Cross-User Head-of-Line Blocking)
- **Severity:** Medium
- **Locations:**
  - `internal/handlers/checkout_guard.go:23-31` (`checkoutLocks`, `lockCreateQuote`)
  - `internal/handlers/quote_handlers.go:147-148, 200, 240, 389, 524`
  - `internal/handlers/quote_batch.go:230-231, 297, 501, 508, 647`
- **Root Cause:**
  `lockCreateQuote(userID)` locks one of 256 global `sync.Mutex` stripes (`checkoutLocks[fnv32a(userID)%256]`) and holds it across the entire request lifecycle, including synchronous network I/O to CryptoRefills (`ValidateOrder`, `CreateOrder`, `ProductsByCountry`, `askSupplierAboutALapsedInvoice`, `diagnoseBatch`) and the staking pool (`syncBuyerProfitOnDemand`).
- **Impact:**
  Any slow or hung upstream call for one user blocks ~1/256th of all other shoppers from checking out. An attacker with multiple free Nimiq wallets can intentionally occupy mutex stripes with slow batch validations to cause cross-user checkout DoS.
- **Rust Remediation Requirement:**
  - Do not hold any in-process `Mutex` across `.await` points or external HTTP calls.
  - Perform all idempotency, active-checkout, and budget serialization solely inside short-lived database transactions (`SELECT ... FOR UPDATE` on the user's checkout lock row), releasing the DB lock before dispatching supplier HTTP requests.

---

### M-04: Silent Integer Overflow / NaN Handling in `money.FromFloat`, `Micros.String`, and `QuoteNIM`
- **Severity:** Medium
- **Locations:**
  - `internal/money/money.go:119-142` (`FromFloat`, `String`)
  - `internal/money/quote.go:18-31` (`QuoteNIM`)
  - `internal/db/cashback.go:137-158, 222` (float64 round-trips of `ProductUSD`)
- **Root Cause:**
  1. `money.FromFloat(f float64)` (`money.go:119-124`) does not check `math.IsNaN(f)`, `math.IsInf(f, 0)`, or bounds against `math.MaxInt64 / unit`. Out-of-range or `NaN` values silently convert to `math.MinInt64` (negative).
  2. `Micros.String()` (`money.go:135`) negates `v = -v` on `int64`, which overflows on `math.MinInt64` and renders an invalid negative-fraction string.
  3. `QuoteNIM` (`quote.go:27`) compares `lunas > float64(math.MaxInt64)`. Because `float64(math.MaxInt64)` rounds up to `2^63` (`9223372036854775808.0`), when `lunas == 2^63` the guard passes and `int64(lunas)` wraps to `math.MinInt64`.
  4. Cashback and promo-cap calculations convert `money.Micros` to `float64` and back (`float64(q.ProductUSD)/1_000_000`), introducing IEEE-754 precision drift.
- **Impact:**
  Silent wraparound to negative monetary amounts on extreme/malformed oracle or supplier inputs, plus rounding discrepancies in cashback and promo-cap accounting.
- **Rust Remediation Requirement:**
  - Represent USD micro-amounts and Luna amounts with `rust_decimal::Decimal` or checked `i128` integer arithmetic (`Micros(i64)` / `Lunas(i64)`), parsing supplier/oracle decimal strings directly without `f64`.
  - Implement `Micros::try_from_f64` rejecting `!f.is_finite()` and out-of-range values, and use `checked_add`, `checked_mul`, `checked_sub`, and `i64::unsigned_abs()` for formatting.

---

### M-05: Unbounded Quiz Participation, N+1 Full Scans of `quiz:pay:*`, and GET-Triggered Write Transactions
- **Severity:** Medium
- **Locations:**
  - `internal/db/quiz.go:449-451, 532-567` (`StartQuiz`, `quizEntries`)
  - `internal/db/quiz_payout.go:120-139` (`ListQuizPayouts`)
  - `internal/db/quiz_cashback.go:48, 141-153` (`validateQuizCashback`, `EnsureQuizCashbackGrant`)
  - `internal/handlers/quiz_handlers.go:42-80, 123-142` (`quizView`, `ListQuizzes`)
- **Root Cause:**
  1. `StartQuiz` (`internal/db/quiz.go:449`) bypasses `quizMaxParticipants` (10,000) whenever `c.CashbackReward != nil`, allowing unbounded attempt, grant, and unique-code key creation from free Nimiq wallets.
  2. `ListQuizPayouts(competition)` (`internal/db/quiz_payout.go:120-139`) scans the entire `quiz:pay:` prefix across **all** competitions and filters in Go. `ListQuizzes` (`quiz_handlers.go:124-140`) calls `quizView` -> `ListQuizPayouts` for every published quiz (up to 200 full scans per `GET /api/quiz`).
  3. `quizView` (`quiz_handlers.go:43-49`) invokes `EnsureQuizCashbackGrant` (an `s.Update` write transaction) on every `GET /api/quiz` and `GET /api/quiz/{id}` call for users with a submitted attempt.
  4. `validateQuizCashback` (`internal/db/quiz_cashback.go:48`) allows `CashbackBps` up to `10000` (100% cashback) instead of clamping to the shop's global `MaxCashbackBps`.
- **Impact:**
  Read-amplification and write-amplification DoS via `GET /api/quiz`, unbounded storage growth on cashback quizzes, and exposure to 100% cashback misconfiguration.
- **Rust Remediation Requirement:**
  - Enforce a strict participant cap on all quizzes (including cashback-reward quizzes).
  - Index `quiz_payouts` by `(competition_id, id)` so listing payouts for a competition is O(winners) rather than a full-table scan, and fetch counts/payouts in a single batched query for `GET /api/quiz`.
  - Remove write transactions from `GET` endpoints; grant quiz cashback codes exclusively in `POST /api/quiz/{id}/submit`.
  - Clamp `quiz_cashback.cashback_bps` to the shop's global `MAX_CASHBACK_BPS`.

---

### M-06: Unsanitized, Unbounded `User-Agent` Persisted on Quotes and Replayed in Background Supplier Polls
- **Severity:** Medium
- **Locations:**
  - `internal/handlers/quote_handlers.go:445`
  - `internal/handlers/quote_batch.go:573`
  - `internal/handlers/webhook_handlers.go:81`
  - `internal/settlement/track.go:582` (`supplierQuoteContext`)
  - `internal/cryptorefills/client.go:463-467`
- **Root Cause:**
  `q.EndUserAgent` is stored directly from `string(ctx.Request.Header.UserAgent())` with no length cap or character validation, and later replayed verbatim as the outbound `User-Agent` header on every background `GetOrder` poll and webhook verification call.
- **Impact:**
  An attacker sending an oversized or non-RFC-7230 `User-Agent` (containing control/DEL or non-ASCII bytes) bloats quote storage and can cause outbound HTTP header validation errors or supplier WAF rejections during background settlement polling, stalling fulfillment and pushing quotes into `manual_review`.
- **Rust Remediation Requirement:**
  - Sanitize `User-Agent` at ingress: filter to printable ASCII (`0x20..=0x7E`), truncate to `<= 256` bytes, validate with `http::HeaderValue::from_str`, and fall back to the shop's default `User-Agent` if empty or invalid.

---

### M-07: Quiz Cashback Code Existence Oracle & Missing Expiry/Limit Checks on `GET /api/cashback/code`
- **Severity:** Medium
- **Locations:**
  - `internal/handlers/cashback_code_public.go:222-259` (`PublicCashbackCode`)
- **Root Cause:**
  `PublicCashbackCode` returns `403 "complete the quiz to unlock this cashback code for your account"` for existing quiz codes (`lines 231-233`) versus `404` for nonexistent codes (`line 241`), creating an unauthenticated enumeration oracle for active quiz reward codes. Additionally, unlike `resolveQuoteCashback` (`lines 158-187`), `PublicCashbackCode` never checks `rule.ExpiresAt`, `MaxUsesTotal`, `MaxUsesPerUser`, or `MaxTotalCashbackUSD`, returning `"valid": true` for expired or exhausted promotions.
- **Impact:**
  Enumeration of gated quiz cashback codes and inconsistent/stale promo validation on the storefront.
- **Rust Remediation Requirement:**
  - Return a uniform `404 Not Found` for locked/un-unlocked quiz codes on the public lookup endpoint.
  - Share a single `validate_cashback_code_eligibility` service function between `GET /api/cashback/code` and quote creation so expiry, per-user, total-use, and USD-budget checks cannot drift.

---

## Low Findings

### L-01: Unchecked Type Assertion in `GetUserQuote`
- **Severity:** Low
- **Location:** `internal/handlers/quote_handlers.go:1038`
- **Root Cause:** `id := ctx.UserValue("id").(string)` uses a bare type assertion instead of the comma-ok form used across other handlers (`id, _ := ctx.UserValue("id").(string)`).
- **Impact:** Handler panic if invoked without the `{id}` path parameter present in context.
- **Rust Remediation Requirement:** Use strongly-typed route extractors (e.g., `axum::extract::Path<Uuid>`) so missing or malformed path IDs are rejected with `400 Bad Request` at extraction time without panicking.

---

### L-02: Raw UTF-8 Byte-Boundary Slicing in Support Snippets and Supplier Error Truncation
- **Severity:** Low
- **Locations:**
  - `internal/db/support.go:32-34, 216-218` (`snippet[:117]`)
  - `internal/cryptorefills/client.go:556-558` (`detail[:200]`)
- **Root Cause:** Slicing Go strings by byte index (`[:117]`, `[:200]`) can split multi-byte UTF-8 characters (common in Turkish and other supported locales), storing invalid UTF-8 sequences inside JSON records.
- **Impact:** Display corruption and potential UTF-8 deserialization errors when migrating existing records into Rust `String` fields.
- **Rust Remediation Requirement:** Truncate using `s.chars().take(N).collect::<String>()` (or `floor_char_boundary`), and apply `String::from_utf8_lossy` when importing legacy BadgerDB records during migration.

---

### L-03: Process-Global `blockingIndexReady` Flag and Silent Read-Only Transaction Deletes
- **Severity:** Low
- **Location:** `internal/db/quote_index.go:77, 150, 163`
- **Root Cause:** `blockingIndexReady` is a package-level `atomic.Bool` rather than a per-`Store` field, and `blockingQuotesFor` calls `_ = tx.Delete(...)` even when invoked inside read-only `s.View` transactions (`BlockingQuotesForUser`), where writes silently fail with `ErrReadOnlyTxn`.
- **Impact:** State leakage across multiple `Store` instances (e.g., tests/reloads) and ineffective self-healing on read paths.
- **Rust Remediation Requirement:** Keep all store state scoped to the `Store` struct (never process globals), use native relational indexes instead of hand-maintained KV secondary indexes, and ensure read-only transactions never attempt mutations.

---

### L-04: Permissive `MAILTRAP_API_ENDPOINT` Configuration Without HTTPS-Only / SSRF Guardrails
- **Severity:** Low
- **Locations:**
  - `internal/mailtrap/mail.go:131-141`
  - `internal/mailtrap/config.go:101-106`
- **Root Cause:** `MAILTRAP_API_ENDPOINT` accepts any `http://` or `https://` URL with a non-empty host—including plaintext `http://` and internal/link-local addresses—and attaches the `MAILTRAP_API_TOKEN` credential to requests sent there.
- **Impact:** Risk of bearer-token exfiltration over plaintext HTTP or SSRF to internal/metadata endpoints if `MAILTRAP_API_ENDPOINT` is misconfigured or modified via operator config.
- **Rust Remediation Requirement:** Enforce `https://` in production (permitting `http://127.0.0.1` / `localhost` only in explicit test/dev builds), disable automatic HTTP redirects on outbound API clients (`reqwest::redirect::Policy::none()`), and reject private/link-local IP literals when custom endpoints are configured.

---

## Cross-Cutting Rust Migration Security Checklist

1. **ACID Relational Storage (PostgreSQL/SQLite) Replacing Manual BadgerDB Indexes:** Eliminates manual secondary-index drift, unbounded prefix scans (`H-03`, `H-04`, `M-05`), and TOCTOU handler-level checks (`H-05`, `C-02`).
2. **Exact Fixed-Point Money Types:** Adopt `rust_decimal::Decimal` or checked `i128` micros/Lunas across `money`, `quotes`, `cashback`, and `stakeledger` (`M-04`).
3. **Strict Transaction Ordering & Reservation Accounting:** Reserve budgets (daily/monthly spend and promo-code USD) atomically at quote creation, and compute/enqueue cashback *before* committing promo-code spend (`C-01`, `C-02`).
4. **No Locks Across `.await`:** Replace striped `sync::Mutex` around network I/O with short-lived DB row locks (`M-03`).
5. **Auto-Escaping Templates & Strict Input Newtypes:** Use `askama`/`maud` for email HTML, strict `EmailAddress` / `SanitizedUserAgent` newtypes, and server-side identicon rendering (`M-01`, `M-02`, `M-06`).
6. **Zero Query-String Secrets:** Keep webhook secrets and cross-device invite tokens out of URL query strings (`H-06`).
