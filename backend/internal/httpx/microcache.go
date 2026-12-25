package httpx

import (
	"bytes"
	"sync"
	"time"

	"github.com/klauspost/compress/gzip"
	"github.com/valyala/fasthttp"
)

type microCacheEntry struct {
	expiresAt   time.Time
	contentType []byte
	plain       []byte
	gzipped     []byte
}

// PublicMicroCache is a bounded, pre-compressed origin response cache for
// public GET endpoints (catalog brands, activity feed, cashback leaderboard).
// Keeping TTL short (e.g. <= 15s) absorbs burst/repeat traffic in <0.2ms while
// still reflecting operator rule changes within seconds.
type PublicMicroCache struct {
	mu         sync.RWMutex
	entries    map[string]microCacheEntry
	totalBytes int
	maxEntries int
	maxBytes   int
	gzPool     sync.Pool
	bufPool    sync.Pool
}

func NewPublicMicroCache(maxEntries, maxBytes int) *PublicMicroCache {
	if maxEntries <= 0 {
		maxEntries = 128
	}
	if maxBytes <= 0 {
		maxBytes = 4 << 20
	}
	c := &PublicMicroCache{
		entries:    make(map[string]microCacheEntry, 32),
		maxEntries: maxEntries,
		maxBytes:   maxBytes,
	}
	c.gzPool.New = func() any {
		w, _ := gzip.NewWriterLevel(nil, gzip.BestSpeed)
		return w
	}
	c.bufPool.New = func() any {
		return bytes.NewBuffer(make([]byte, 0, 4096))
	}
	return c
}

// Purge clears all cached entries, e.g. after an operator mutation so changes
// are reflected immediately on public read endpoints.
func (c *PublicMicroCache) Purge() {
	if c == nil {
		return
	}
	c.mu.Lock()
	clear(c.entries)
	c.totalBytes = 0
	c.mu.Unlock()
}

func (c *PublicMicroCache) Wrap(ttl time.Duration, next fasthttp.RequestHandler) fasthttp.RequestHandler {
	if c == nil || ttl <= 0 {
		return next
	}
	return func(ctx *fasthttp.RequestCtx) {
		if !ctx.IsGet() {
			next(ctx)
			return
		}
		key := string(ctx.RequestURI())
		now := time.Now()

		c.mu.RLock()
		entry, ok := c.entries[key]
		c.mu.RUnlock()
		if ok && now.Before(entry.expiresAt) {
			if len(entry.contentType) > 0 {
				ctx.Response.Header.SetContentTypeBytes(entry.contentType)
			}
			if len(entry.gzipped) > 0 && clientAcceptsGzip(ctx) {
				ctx.Response.Header.Set(fasthttp.HeaderContentEncoding, "gzip")
				appendVaryHeader(&ctx.Response.Header, "Accept-Encoding")
				ctx.SetStatusCode(fasthttp.StatusOK)
				ctx.Response.SetBodyRaw(entry.gzipped)
				return
			}
			ctx.SetStatusCode(fasthttp.StatusOK)
			ctx.Response.SetBodyRaw(entry.plain)
			return
		}

		next(ctx)

		if ctx.Response.StatusCode() != fasthttp.StatusOK {
			return
		}
		// Never cache already-encoded or oversized responses.
		if len(ctx.Response.Header.Peek(fasthttp.HeaderContentEncoding)) > 0 {
			return
		}
		raw := ctx.Response.Body()
		if len(raw) == 0 || len(raw) > 512*1024 {
			return
		}
		plain := append([]byte(nil), raw...)
		var gz []byte
		if len(plain) >= 1024 {
			buf := c.bufPool.Get().(*bytes.Buffer)
			buf.Reset()
			gw := c.gzPool.Get().(*gzip.Writer)
			gw.Reset(buf)
			_, werr := gw.Write(plain)
			cerr := gw.Close()
			c.gzPool.Put(gw)
			if werr == nil && cerr == nil && buf.Len() < len(plain) {
				gz = append([]byte(nil), buf.Bytes()...)
			}
			if buf.Cap() <= 64<<10 {
				c.bufPool.Put(buf)
			}
		}
		ct := append([]byte(nil), ctx.Response.Header.ContentType()...)
		e := microCacheEntry{
			expiresAt:   now.Add(ttl),
			contentType: ct,
			plain:       plain,
			gzipped:     gz,
		}
		sz := len(plain) + len(gz)

		c.mu.Lock()
		if old, existed := c.entries[key]; existed {
			c.totalBytes -= len(old.plain) + len(old.gzipped)
		}
		if len(c.entries) >= c.maxEntries || c.totalBytes+sz > c.maxBytes {
			for k, v := range c.entries {
				if !now.Before(v.expiresAt) {
					c.totalBytes -= len(v.plain) + len(v.gzipped)
					delete(c.entries, k)
				}
			}
			if len(c.entries) >= c.maxEntries || c.totalBytes+sz > c.maxBytes {
				c.entries = make(map[string]microCacheEntry, 32)
				c.totalBytes = 0
			}
		}
		c.entries[key] = e
		c.totalBytes += sz
		c.mu.Unlock()

		// Serve pre-compressed bytes immediately on the miss too so the outer
		// Compressor middleware doesn't re-compress this response a second time.
		if len(gz) > 0 && clientAcceptsGzip(ctx) {
			ctx.Response.Header.Set(fasthttp.HeaderContentEncoding, "gzip")
			appendVaryHeader(&ctx.Response.Header, "Accept-Encoding")
			ctx.Response.SetBodyRaw(gz)
		}
	}
}
