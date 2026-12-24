// Package nimiq provides Nimiq chain utilities: address derivation and
// signature verification for wallet login, plus a minimal RPC client used
// by the operator notification feature. shop.nimiqbase.com itself is non-custodial:
// it never watches addresses for incoming payments and never holds customer
// funds. We deliberately don't run a full node — the tradeoff is trusting
// the RPC provider's view of the chain, which is fine for the notification
// feature but should move to a self-hosted node once volume justifies it.
//
// Two independent public RPCs are the default (nimiqwatch + nimiqscan).
// Read methods (height, tx receipt) require them to agree before the
// cashback worker treats a result as fact; broadcasts are submitted to
// every configured endpoint so a single provider outage cannot stall a send.
package nimiq

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log"
	"net/http"
	"strings"
	"sync"
	"time"
)

// sharedRPCTransport is reused across all Client instances so keep-alive
// connections are pooled instead of creating a new transport per client.
var sharedRPCTransport = &http.Transport{
	MaxIdleConns:        12,
	MaxIdleConnsPerHost: 4,
	IdleConnTimeout:     30 * time.Second,
}

// maxHeightSkew is how far two healthy RPCs may disagree on head height
// before we refuse to sign. Albatross blocks are ~1s; a few blocks of
// lag is normal, a large gap means one provider is on a different view.
const maxHeightSkew = int64(10)

type Client struct {
	urls []string
	http *http.Client
}

// NewClient builds an RPC client. Empty / duplicate URLs are dropped.
// One URL = no cross-check. Two or more = reads must agree.
func NewClient(urls ...string) *Client {
	seen := make(map[string]struct{}, len(urls))
	out := make([]string, 0, len(urls))
	for _, u := range urls {
		u = strings.TrimSpace(strings.TrimRight(u, "/"))
		if u == "" {
			continue
		}
		if _, ok := seen[u]; ok {
			continue
		}
		seen[u] = struct{}{}
		out = append(out, u)
	}
	return &Client{
		urls: out,
		http: &http.Client{
			Timeout:   15 * time.Second,
			Transport: sharedRPCTransport,
		},
	}
}

// Endpoints is the de-duplicated RPC URL list (for logs / health).
func (c *Client) Endpoints() []string {
	if c == nil {
		return nil
	}
	return append([]string(nil), c.urls...)
}

type rpcRequest struct {
	JSONRPC string        `json:"jsonrpc"`
	Method  string        `json:"method"`
	Params  []interface{} `json:"params"`
	ID      int           `json:"id"`
}

type rpcResponse struct {
	Result json.RawMessage `json:"result"`
	Error  *struct {
		Code    int             `json:"code"`
		Message string          `json:"message"`
		Data    json.RawMessage `json:"data"` // Albatross puts the detail here, e.g. "Transaction not found: <hash>"
	} `json:"error"`
}

type RPCError struct {
	Code    int
	Message string
	Data    string // the error's "data" member as text, "" when absent
}

func (e *RPCError) Error() string {
	if e.Data != "" {
		return fmt.Sprintf("nimiq rpc error %d: %s (%s)", e.Code, e.Message, e.Data)
	}
	return fmt.Sprintf("nimiq rpc error %d: %s", e.Code, e.Message)
}

// ErrNoStaker is the typed answer to "this address has no staking position".
//
// It exists because the public RPCs do not say that in ONE place. Live on
// rpc.nimiqwatch.com (2026-10-25, owner's report — an address that never
// staked):
//
//	{"error":{"code":-32603,"message":"Internal error",
//	          "data":"No staker with address: NQ14 6MRC …"}}
//
// The sentence a caller needs is in `data`, not in `message`; the older
// NimiqWatch shape put it in `message` ("no staker with this address in this
// pool"). Matching only `message` therefore read a plain "never staked" as a
// chain outage: /api/wallet/stake answered 502 and the wallet strip printed
// "Stake miktarı okunamadı" for an address whose stake is simply zero.
//
// Callers ask errors.Is(err, nimiq.ErrNoStaker) — one rule, both shapes, no
// caller needs to know which wording its provider uses.
var ErrNoStaker = errors.New("no staking position for this address")

// noStakerNeedles are the wordings the providers are known to use for "this
// address is not a staker". Kept in one place so the balance read, the public
// stake endpoint and the chain-verified staking fallback cannot drift apart
// (they each used to carry their own copy, and one of them was wrong).
var noStakerNeedles = []string{
	"no staker",
	"not a staker",
	"no account",
	"account not found",
	"does not exist",
}

// IsNoStaker reports whether err is a provider's "no staking position" answer
// (as opposed to an outage, a timeout or a malformed response).
//
// It reads BOTH the JSON-RPC `message` and the JSON-RPC `data` member: the
// live shape above keeps the useful sentence in `data` while `message` is a
// generic "Internal error".
func IsNoStaker(err error) bool {
	if err == nil {
		return false
	}
	if errors.Is(err, ErrNoStaker) {
		return true
	}
	var rpcErr *RPCError
	if !errors.As(err, &rpcErr) {
		return false
	}
	message := strings.ToLower(rpcErr.Message + " " + rpcErr.Data)
	for _, needle := range noStakerNeedles {
		if strings.Contains(message, needle) {
			return true
		}
	}
	return false
}

// rpcErrorData renders an error's optional "data" member as plain text: a
// JSON string is unquoted, anything else is kept as compact JSON.
func rpcErrorData(raw json.RawMessage) string {
	if len(raw) == 0 {
		return ""
	}
	var s string
	if json.Unmarshal(raw, &s) == nil {
		return s
	}
	return string(raw)
}

// callURL posts one JSON-RPC request. NimiqWatch-style endpoints (rpc.nimiqwatch.com,
// rpc.testnet.nimiqwatch.com) wrap every result as {"data": <payload>,
// "metadata": …}; that wrapper is unwrapped here so every caller below can
// unmarshal the payload directly (int for getBlockNumber, string for
// pushTransaction, object for getAccountByAddress, array for
// getTransactionsByAddress). Endpoints that return the payload bare keep
// working — the unwrap only applies when the wrapper is present.
func (c *Client) callURL(ctx context.Context, baseURL, method string, params []interface{}, out interface{}) error {
	body, err := json.Marshal(rpcRequest{JSONRPC: "2.0", Method: method, Params: params, ID: 1})
	if err != nil {
		return err
	}

	req, err := http.NewRequestWithContext(ctx, http.MethodPost, baseURL, bytes.NewReader(body))
	if err != nil {
		return err
	}
	req.Header.Set("Content-Type", "application/json")

	resp, err := c.http.Do(req)
	if err != nil {
		return fmt.Errorf("nimiq rpc %s %s: %w", baseURL, method, err)
	}
	defer func() { _ = resp.Body.Close() }()
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 4096))
		return fmt.Errorf("nimiq rpc %s: HTTP %d", method, resp.StatusCode)
	}

	var rr rpcResponse
	if err := json.NewDecoder(io.LimitReader(resp.Body, 4<<20)).Decode(&rr); err != nil {
		return fmt.Errorf("decode rpc response from %s: %w", baseURL, err)
	}
	if rr.Error != nil {
		return &RPCError{Code: rr.Error.Code, Message: rr.Error.Message, Data: rpcErrorData(rr.Error.Data)}
	}
	if out != nil {
		if len(rr.Result) == 0 {
			return fmt.Errorf("nimiq rpc %s: missing result", method)
		}
		// Unwrap {"data": <payload>, "metadata": …} when present. Both keys
		// must exist — a bare transaction object may itself carry a "data"
		// (memo) field and must never be mistaken for the wrapper.
		if len(rr.Result) > 0 && rr.Result[0] == '{' {
			var probe struct {
				Data     json.RawMessage `json:"data"`
				Metadata json.RawMessage `json:"metadata"`
			}
			if json.Unmarshal(rr.Result, &probe) == nil && len(probe.Data) > 0 && len(probe.Metadata) > 0 {
				rr.Result = probe.Data
			}
		}
		return json.Unmarshal(rr.Result, out)
	}
	return nil
}

func (c *Client) requireURLs() error {
	if c == nil || len(c.urls) == 0 {
		return fmt.Errorf("no nimiq rpc url configured")
	}
	return nil
}

// Transaction mirrors the fields we actually use from getTransactionsByAddress
// (shape verified live against rpc.nimiqwatch.com). Nimiq amounts are in Luna
// (1 NIM = 100000 Luna); we convert to NIM.
type Transaction struct {
	RecipientData *string `json:"recipientData"` // optional memo hex for bounded rating discovery
	Hash          string  `json:"hash"`
	From          string  `json:"from"`
	To            string  `json:"to"`
	Value         int64   `json:"value"` // Luna
	BlockHeight   int64   `json:"blockNumber"`
	Timestamp     int64   `json:"timestamp"`
	Confirmations int64   `json:"confirmations"`
}

func (t Transaction) ValueNIM() float64 {
	return float64(t.Value) / 100000.0
}

// GetAccountBalance reads a public account's current balance in Luna.
// callURL already unwraps NimiqWatch's {"data": …} envelope, so the account
// object arrives bare. No signing or wallet access is involved.
func (c *Client) GetAccountBalance(ctx context.Context, addr string) (int64, error) {
	if err := c.requireURLs(); err != nil {
		return 0, err
	}
	var out struct {
		Balance *int64 `json:"balance"`
	}
	// A public balance read is safe to use against the primary endpoint. The
	// handler adds a short cache so this endpoint is not hit on every page view.
	if err := c.callURL(ctx, c.urls[0], "getAccountByAddress", []interface{}{addr}, &out); err != nil {
		return 0, err
	}
	if out.Balance == nil || *out.Balance < 0 {
		return 0, fmt.Errorf("nimiq rpc account response has no valid balance")
	}
	return *out.Balance, nil
}

// StakerInfo is the chain's answer about one address' staking position
// (getStakerByAddress). Balance is the ACTIVE stake in Luna; Delegation is the
// validator the address delegates to ("NQ49 …" spaced form, as the RPC prints
// it); InactiveBalance is stake that is no longer active (kept so a caller can
// tell "unstaked" from "never staked").
//
// Verified live: rpc.nimiqwatch.com returns
// {"data":{"address":"…","balance":10000000,"delegation":"NQ49 …","inactiveBalance":0,
// "inactiveFrom":null,"retiredBalance":0},"metadata":{…}} and callURL already
// unwraps the envelope. An address with no staking record makes the RPC answer
// an error, which is surfaced as an error here (callers treat "no record" as
// not staked, never as a lookup failure).
type StakerInfo struct {
	Address         string  `json:"address"`
	Balance         int64   `json:"balance"`
	Delegation      string  `json:"delegation"`
	InactiveBalance int64   `json:"inactiveBalance"`
	RetiredBalance  int64   `json:"retiredBalance"`
	InactiveFrom    *uint32 `json:"inactiveFrom"`
}

// HasStake reports whether the chain sees an active stake worth using.
func (s StakerInfo) HasStake() bool { return s.Balance > 0 }

// GetStaker reads the address' staking position from the chain. This is the
// same provider used for payment verification, so no new dependency is added
// and no wallet access is involved — a staking position is public data.
func (c *Client) GetStaker(ctx context.Context, addr string) (StakerInfo, error) {
	if err := c.requireURLs(); err != nil {
		return StakerInfo{}, err
	}
	var raw json.RawMessage
	if err := c.callURL(ctx, c.urls[0], "getStakerByAddress", []interface{}{addr}, &raw); err != nil {
		// Both provider shapes ("no staker…" in `message`, or in `data` under a
		// generic "Internal error") are normalized into the typed verdict, with
		// the provider's own words kept for the log.
		if IsNoStaker(err) {
			return StakerInfo{}, fmt.Errorf("%w: %v", ErrNoStaker, err)
		}
		return StakerInfo{}, err
	}
	if string(bytes.TrimSpace(raw)) == "null" {
		// The provider answered with a bare null: same verdict as the error
		// shape above, so it is surfaced as the typed no-staker answer.
		return StakerInfo{}, fmt.Errorf("getStakerByAddress: %w", ErrNoStaker)
	}
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(raw, &fields); err != nil || len(fields["balance"]) == 0 || string(fields["balance"]) == "null" {
		return StakerInfo{}, fmt.Errorf("invalid staking position response")
	}
	var out StakerInfo
	if err := json.Unmarshal(raw, &out); err != nil {
		return StakerInfo{}, err
	}
	if out.Balance < 0 || out.InactiveBalance < 0 || out.RetiredBalance < 0 {
		return StakerInfo{}, fmt.Errorf("invalid staking balances")
	}
	return out, nil
}

// GetTransactionsByAddress returns recent transactions touching addr, newest
// first. A null cursor selects the first page; a previous transaction hash
// selects older history. Empty strings are not valid RPC cursor hashes.
// Cross-check: every RPC must succeed; we return the primary list when the
// first-hash of each list matches (same head of history).
func (c *Client) GetTransactionsByAddress(ctx context.Context, addr string, limit int, cursor string) ([]Transaction, error) {
	var pageCursor interface{}
	if cursor != "" {
		pageCursor = cursor
	}
	if err := c.requireURLs(); err != nil {
		return nil, err
	}
	if len(c.urls) == 1 {
		var txs []Transaction
		err := c.callURL(ctx, c.urls[0], "getTransactionsByAddress", []interface{}{addr, limit, pageCursor}, &txs)
		return txs, err
	}
	type res struct {
		txs []Transaction
		err error
	}
	out := make([]res, len(c.urls))
	var wg sync.WaitGroup
	for i, u := range c.urls {
		wg.Add(1)
		go func(i int, u string) {
			defer wg.Done()
			var txs []Transaction
			err := c.callURL(ctx, u, "getTransactionsByAddress", []interface{}{addr, limit, pageCursor}, &txs)
			out[i] = res{txs, err}
		}(i, u)
	}
	wg.Wait()
	for _, r := range out {
		if r.err != nil {
			return nil, fmt.Errorf("nimiq rpc cross-check incomplete: %w", r.err)
		}
	}
	primary := out[0].txs
	if len(primary) > 0 {
		for i := 1; i < len(out); i++ {
			if len(out[i].txs) == 0 || out[i].txs[0].Hash != primary[0].Hash {
				return nil, fmt.Errorf("nimiq rpc cross-check: transaction lists disagree")
			}
		}
	}
	return primary, nil
}

// GetBlockNumber returns the current head height. With two RPCs the lower
// of the two agreeing heights is used (safer validity-start for signing).
func (c *Client) GetBlockNumber(ctx context.Context) (int64, error) {
	if err := c.requireURLs(); err != nil {
		return 0, err
	}
	type res struct {
		h   int64
		err error
	}
	out := make([]res, len(c.urls))
	var wg sync.WaitGroup
	for i, u := range c.urls {
		wg.Add(1)
		go func(i int, u string) {
			defer wg.Done()
			var h int64
			err := c.callURL(ctx, u, "getBlockNumber", nil, &h)
			if err == nil && (h <= 0 || h > int64(^uint32(0))-5) {
				err = fmt.Errorf("nimiq rpc: invalid head height %d", h)
			}
			out[i] = res{h, err}
		}(i, u)
	}
	wg.Wait()
	var heights []int64
	var firstErr error
	for _, r := range out {
		if r.err != nil {
			if firstErr == nil {
				firstErr = r.err
			}
			continue
		}
		heights = append(heights, r.h)
	}
	if len(c.urls) == 1 {
		if firstErr != nil {
			return 0, firstErr
		}
		return heights[0], nil
	}
	if len(heights) < len(c.urls) {
		if firstErr == nil {
			firstErr = fmt.Errorf("nimiq rpc cross-check incomplete")
		}
		return 0, fmt.Errorf("nimiq rpc cross-check incomplete: %w", firstErr)
	}
	min, max := heights[0], heights[0]
	for _, h := range heights[1:] {
		if h < min {
			min = h
		}
		if h > max {
			max = h
		}
	}
	if max-min > maxHeightSkew {
		return 0, fmt.Errorf("nimiq rpc cross-check: head height skew %d (limit %d)", max-min, maxHeightSkew)
	}
	return min, nil
}

// BroadcastRawTransaction submits an already-signed, hex-encoded Nimiq
// transaction to every configured RPC (method: pushTransaction — the
// Albatross JSON-RPC used by rpc.nimiqwatch.com; the response payload is the
// tx hash as a bare JSON string after the data-envelope unwrap in callURL).
// Returns the first accepted hash.
func (c *Client) BroadcastRawTransaction(ctx context.Context, txHex string) (string, error) {
	if err := c.requireURLs(); err != nil {
		return "", err
	}
	type res struct {
		hash string
		err  error
		url  string
	}
	out := make([]res, len(c.urls))
	var wg sync.WaitGroup
	for i, u := range c.urls {
		wg.Add(1)
		go func(i int, u string) {
			defer wg.Done()
			var hash string
			err := c.callURL(ctx, u, "pushTransaction", []interface{}{txHex}, &hash)
			out[i] = res{hash, err, u}
		}(i, u)
	}
	wg.Wait()
	var accepted string
	var firstErr error
	for _, r := range out {
		if r.err != nil {
			if firstErr == nil {
				firstErr = r.err
			}
			log.Printf("nimiq rpc broadcast %s: %v", r.url, r.err)
			continue
		}
		if r.hash == "" {
			continue
		}
		if accepted == "" {
			accepted = r.hash
		} else if accepted != r.hash {
			log.Printf("nimiq rpc broadcast hash mismatch: %s vs %s", accepted, r.hash)
		}
	}
	if accepted != "" {
		return accepted, nil
	}
	if firstErr == nil {
		firstErr = fmt.Errorf("nimiq rpc broadcast: empty hash from all endpoints")
	}
	return "", firstErr
}

type txLookup struct {
	found     bool
	confirmed bool
	err       error
}

// getTxOne asks one RPC about a transaction hash. Response shape (verified
// live): {"hash", "blockNumber", "confirmations", "executionResult", …} —
// a mempool tx has no blockNumber/confirmations yet.
func (c *Client) getTxOne(ctx context.Context, baseURL, hash string) (found bool, confirmed bool, err error) {
	var raw json.RawMessage
	var out struct {
		Hash            *string `json:"hash"`
		BlockNumber     *int64  `json:"blockNumber"`
		Confirmations   int64   `json:"confirmations"`
		ExecutionResult *bool   `json:"executionResult"`
	}
	if err := c.callURL(ctx, baseURL, "getTransactionByHash", []interface{}{hash}, &raw); err != nil {
		var rpcErr *RPCError
		if errors.As(err, &rpcErr) && strings.EqualFold(strings.TrimSpace(rpcErr.Message), "Transaction not found: "+hash) {
			return false, false, nil
		}
		return false, false, err
	}
	if string(raw) == "null" {
		return false, false, nil
	}
	if err := json.Unmarshal(raw, &out); err != nil {
		return false, false, err
	}
	if out.Hash == nil {
		return false, false, fmt.Errorf("nimiq rpc: malformed transaction lookup")
	}
	if !strings.EqualFold(*out.Hash, hash) {
		return false, false, fmt.Errorf("nimiq rpc: lookup returned another transaction hash")
	}
	confirmed = (out.Confirmations > 0 && out.ExecutionResult != nil && *out.ExecutionResult) ||
		(out.BlockNumber != nil && out.ExecutionResult != nil && *out.ExecutionResult)
	if confirmed {
		if out.BlockNumber == nil || *out.BlockNumber <= 0 {
			return true, false, nil
		}
		var head int64
		if err := c.callURL(ctx, baseURL, "getBlockNumber", []interface{}{}, &head); err != nil {
			return true, false, err
		}
		var finalized int64
		if err := c.callURL(ctx, baseURL, "getLastMacroBlock", []interface{}{head}, &finalized); err != nil {
			return true, false, err
		}
		confirmed = finalized >= *out.BlockNumber && finalized <= head
	}
	return true, confirmed, nil
}

// GetTransactionByHash reports whether a transaction with this hash exists on
// the network (accepted, mining or confirmed) and returns its receipt status.
// With two RPCs both must succeed; confirmed only when BOTH say confirmed.
func (c *Client) GetTransactionByHash(ctx context.Context, hash string) (found bool, confirmed bool, err error) {
	if err := c.requireURLs(); err != nil {
		return false, false, err
	}
	if len(c.urls) == 1 {
		return c.getTxOne(ctx, c.urls[0], hash)
	}
	out := make([]txLookup, len(c.urls))
	var wg sync.WaitGroup
	for i, u := range c.urls {
		wg.Add(1)
		go func(i int, u string) {
			defer wg.Done()
			f, conf, e := c.getTxOne(ctx, u, hash)
			out[i] = txLookup{f, conf, e}
		}(i, u)
	}
	wg.Wait()
	var firstErr error
	ok := 0
	foundN, confN := 0, 0
	for _, r := range out {
		if r.err != nil {
			if firstErr == nil {
				firstErr = r.err
			}
			continue
		}
		ok++
		if r.found {
			foundN++
		}
		if r.confirmed {
			confN++
		}
	}
	if ok < len(c.urls) {
		if firstErr == nil {
			firstErr = fmt.Errorf("nimiq rpc cross-check incomplete")
		}
		return false, false, fmt.Errorf("nimiq rpc cross-check incomplete: %w", firstErr)
	}
	if foundN == 0 {
		return false, false, nil
	}
	if foundN < len(c.urls) {
		// One RPC sees it, the other does not — wait, do not mark paid.
		return true, false, nil
	}
	return true, confN == len(c.urls), nil
}
