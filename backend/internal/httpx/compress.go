package httpx

import (
	"bytes"
	"strconv"
	"strings"
	"sync"

	"github.com/klauspost/compress/gzip"
	"github.com/valyala/fasthttp"
)

// Compressor gzips JSON responses on the way out.
//
// Rationale: the catalog payloads this API serves are hundreds of kilobytes
// of highly repetitive JSON. Even with Cloudflare compressing the
// client-facing hop, the ORIGIN → edge hop still carries the full body, and
// in a same-origin nginx deployment nothing compresses it at all. Gzipping
// at the source cuts those bytes ~10x.
//
// It is written to be a no-op in the common case:
//   - only application/json bodies are touched (images, fonts and already
//     encoded payloads are skipped by content type);
//   - only bodies above MinBytes are touched, because compressing a 90-byte
//     error costs more CPU than the ~30 bytes it saves;
//   - only when the client actually advertised gzip/deflate;
//   - a response that already carries Content-Encoding is left alone, so a
//     pre-compressed body is never double-encoded.
//
// Writers come from a sync.Pool: at six-figure request rates the
// allocation of a gzip.Writer (and its 256 KB deflate window) per response
// would dominate the GC profile.
type Compressor struct {
	level    int
	minBytes int
	enabled  bool
	pool     sync.Pool
}

// CompressConfig tunes the compressor.
type CompressConfig struct {
	// Enabled turns compression on. Default true.
	Enabled bool
	// Level is the gzip level, 1 (fastest) .. 9 (smallest). Default 5:
	// measurably smaller than 1 for a fraction of the CPU of 9.
	Level int
	// MinBytes is the smallest body worth compressing. Default 1024.
	MinBytes int
}

// DefaultCompressConfig is the production profile.
func DefaultCompressConfig() CompressConfig {
	return CompressConfig{Enabled: true, Level: 5, MinBytes: 1024}
}

// NewCompressor builds the middleware.
func NewCompressor(cfg CompressConfig) *Compressor {
	level := cfg.Level
	if level < gzip.BestSpeed || level > gzip.BestCompression {
		level = 5
	}
	min := cfg.MinBytes
	if min <= 0 {
		min = 1024
	}
	c := &Compressor{level: level, minBytes: min, enabled: cfg.Enabled}
	c.pool.New = func() any {
		w, _ := gzip.NewWriterLevel(nil, c.level)
		return w
	}
	return c
}

// clientAcceptsGzip reports whether the request's Accept-Encoding allows
// gzip. A wildcard ("*") and an explicit q=0 are both handled, because a
// client that says "gzip;q=0" must not be sent gzip.
//
// fasthttp exposes no Accept-Encoding parser, so this implements the RFC 9110
// q-value rules directly: highest matching q wins, q=0 means "refuse", and
// "*" matches anything not explicitly refused.
func clientAcceptsGzip(ctx *fasthttp.RequestCtx) bool {
	ae := ctx.Request.Header.Peek("Accept-Encoding")
	if len(ae) == 0 || bytes.Equal(ae, []byte("identity")) || bytes.Equal(ae, []byte("br")) {
		return false
	}
	// A single gzip token cannot have an overriding q-value.
	if len(ae) == len(gzipToken) && bytes.EqualFold(ae, gzipToken) {
		return true
	}
	// Bound the work: a hostile client can send a very long header, and
	// parsing it must never cost more than the compression would save.
	if len(ae) > 512 {
		ae = ae[:512]
	}
	bestGzip, bestWild := -1.0, -1.0
	for part := range bytes.SplitSeq(ae, comma) {
		part = bytes.TrimSpace(part)
		if len(part) == 0 {
			continue
		}
		enc := part
		q := 1.0
		if i := bytes.IndexByte(part, ';'); i >= 0 {
			enc = bytes.TrimSpace(part[:i])
			for param := range bytes.SplitSeq(part[i+1:], semicolon) {
				param = bytes.TrimSpace(param)
				if !bytes.HasPrefix(param, qPrefix) {
					continue
				}
				if v, err := strconv.ParseFloat(strings.TrimSpace(string(param[len(qPrefix):])), 64); err == nil {
					q = v
				} else {
					q = 0
				}
			}
		}
		switch {
		case bytes.EqualFold(enc, gzipToken):
			// Any positive explicit value wins over the wildcard and later duplicates.
			if q > 0 {
				return true
			}
			if q > bestGzip {
				bestGzip = q
			}
		case bytes.Equal(enc, starToken):
			if q > bestWild {
				bestWild = q
			}
		}
	}
	if bestGzip >= 0 {
		return bestGzip > 0
	}
	return bestWild > 0
}

var (
	comma     = []byte(",")
	semicolon = []byte(";")
	qPrefix   = []byte("q=")
	gzipToken = []byte("gzip")
	starToken = []byte("*")
)

// Wrap applies compression around next.
func (c *Compressor) Wrap(next fasthttp.RequestHandler) fasthttp.RequestHandler {
	if c == nil || !c.enabled {
		return next
	}
	return func(ctx *fasthttp.RequestCtx) {
		next(ctx)
		c.compressResponse(ctx)
	}
}

func (c *Compressor) compressResponse(ctx *fasthttp.RequestCtx) {
	h := &ctx.Response.Header
	if len(h.Peek("Content-Encoding")) > 0 {
		return // already encoded somewhere upstream
	}
	// HEAD and 204/304 carry no body by definition.
	if ctx.Response.StatusCode() == fasthttp.StatusNoContent ||
		ctx.Response.StatusCode() == fasthttp.StatusNotModified ||
		ctx.Request.Header.IsHead() {
		return
	}

	body := ctx.Response.Body()
	if len(body) < c.minBytes {
		return
	}
	if !isCompressibleContentType(string(h.Peek("Content-Type"))) {
		return
	}
	if !clientAcceptsGzip(ctx) {
		return
	}
	w := c.pool.Get().(*gzip.Writer)
	out := gzipBufPool.Get().(*bytes.Buffer)
	out.Reset()
	if out.Cap() < len(body)/3+64 {
		out.Grow(len(body)/3 + 64)
	}
	w.Reset(out)
	if _, err := w.Write(body); err != nil {
		w.Reset(nil)
		c.pool.Put(w)
		putGzipBuf(out)
		return
	}
	if err := w.Close(); err != nil {
		w.Reset(nil)
		c.pool.Put(w)
		putGzipBuf(out)
		return
	}
	w.Reset(nil)
	c.pool.Put(w)

	if out.Len() >= len(body) {
		putGzipBuf(out)
		return // incompressible: keep the original bytes
	}
	ctx.Response.SetBody(out.Bytes())
	putGzipBuf(out)
	h.Set("Content-Encoding", "gzip")
	appendVaryHeader(h, "Accept-Encoding")
	h.Del("Content-Length") // fasthttp recomputes it from the new body
}

var gzipBufPool = sync.Pool{
	New: func() any { return new(bytes.Buffer) },
}

func putGzipBuf(b *bytes.Buffer) {
	if b.Cap() <= 512*1024 {
		b.Reset()
		gzipBufPool.Put(b)
	}
}

func appendVaryHeader(h *fasthttp.ResponseHeader, token string) {
	existing := string(h.Peek("Vary"))
	if existing == "" {
		h.Set("Vary", token)
		return
	}
	for _, part := range strings.Split(existing, ",") {
		if strings.EqualFold(strings.TrimSpace(part), token) {
			return
		}
	}
	h.Set("Vary", existing+", "+token)
}

func isCompressibleContentType(ct string) bool {
	if ct == "" {
		return false
	}
	// Strip parameters ("application/json; charset=utf-8").
	if i := strings.IndexByte(ct, ';'); i >= 0 {
		ct = ct[:i]
	}
	ct = strings.TrimSpace(ct)
	// Group by byte length to avoid scanning unrelated types.
	switch len(ct) {
	case 8:
		return strings.EqualFold(ct, "text/css") || strings.EqualFold(ct, "text/xml")
	case 9:
		return strings.EqualFold(ct, "text/html")
	case 10:
		return strings.EqualFold(ct, "text/plain")
	case 13:
		return strings.EqualFold(ct, "image/svg+xml")
	case 15:
		return strings.EqualFold(ct, "application/xml") || strings.EqualFold(ct, "text/javascript")
	case 16:
		return strings.EqualFold(ct, "application/json")
	case 22:
		return strings.EqualFold(ct, "application/javascript")
	case 25:
		return strings.EqualFold(ct, "application/manifest+json")
	}
	return false
}

// SizeString is a tiny helper for log lines.
func SizeString(n int) string { return strconv.Itoa(n) + "B" }
