package httpx

import (
	"strings"

	"github.com/valyala/fasthttp"
	"testing"
)

func BenchmarkEncoding(b *testing.B) {
	var ctx fasthttp.RequestCtx
	ctx.Request.Header.Set("Accept-Encoding", "br, GZip;q=0.8, deflate;q=0.4, *;q=0")
	b.ReportAllocs()
	for i := 0; i < b.N; i++ {
		if !clientAcceptsGzip(&ctx) {
			b.Fatal("gzip rejected")
		}
	}
}

func TestEncodingPreference(t *testing.T) {
	for h, want := range map[string]bool{"br, GZip": true, "gzip;q=0,*;q=1": false, "deflate, *;q=0.2": true, "gzip;q=bad": false, "gzip;q=0,gzip;q=1": true, "": false, "xgzip": false} {
		var c fasthttp.RequestCtx
		c.Request.Header.Set("Accept-Encoding", h)
		if got := clientAcceptsGzip(&c); got != want {
			t.Errorf("%q: got %v, want %v", h, got, want)
		}
	}
}

func BenchmarkMime(b *testing.B) {
	for i := 0; i < b.N; i++ {
		if !isCompressibleContentType("Application/JSON; charset=utf-8") || isCompressibleContentType("application/octet-stream") {
			b.Fatal("mime")
		}
	}
}
func BenchmarkPlainGzip(b *testing.B) {
	var c fasthttp.RequestCtx
	c.Request.Header.Set("Accept-Encoding", "gzip")
	for i := 0; i < b.N; i++ {
		if !clientAcceptsGzip(&c) {
			b.Fatal("gzip")
		}
	}
}

func TestMediaTypes(t *testing.T) {
	for _, typ := range []string{"application/json", "text/plain", "text/css", "text/html", "application/javascript", "text/javascript", "application/xml", "text/xml", "application/manifest+json", "image/svg+xml"} {
		if !isCompressibleContentType(" " + strings.ToUpper(typ) + " ; charset=utf-8") {
			t.Fatal(typ)
		}
	}
	for _, typ := range []string{"", "application/octet-stream", "image/png", "text/xyz", "application/jsonp"} {
		if isCompressibleContentType(typ) {
			t.Fatal(typ)
		}
	}
}

func BenchmarkBrowserEncoding(b *testing.B) {
	var c fasthttp.RequestCtx
	c.Request.Header.Set("Accept-Encoding", "gzip, deflate, br, zstd")
	for i := 0; i < b.N; i++ {
		if !clientAcceptsGzip(&c) {
			b.Fatal("gzip rejected")
		}
	}
}
