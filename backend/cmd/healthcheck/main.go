// Command healthcheck is the container HEALTHCHECK probe: the runtime image
// is distroless (no shell, no curl), so a tiny static binary asks the
// running server for /api/health and exits 0 only when it answers ok.
//
//	healthcheck            # probes LISTEN_ADDR (default :8084) on loopback
//	healthcheck -addr :9000
package main

import (
	"bytes"
	"flag"
	"fmt"
	"io"
	"net"
	"os"
	"strings"
	"time"

	"nimiqshop/internal/loopback"
)

func main() {
	addr := flag.String("addr", envOr("LISTEN_ADDR", ":8084"), "server listen address (host:port or :port)")
	timeout := flag.Duration("timeout", 3*time.Second, "probe timeout")
	flag.Parse()

	if err := probe(*addr, *timeout); err != nil {
		fmt.Fprintln(os.Stderr, "unhealthy:", err)
		os.Exit(1)
	}
	fmt.Println("ok")
}

// probe performs one GET /api/health against addr using a raw TCP socket
// instead of net/http + encoding/json so the periodic Docker HEALTHCHECK
// binary starts and exits in a few milliseconds without spiking container CPU.
func probe(addr string, timeout time.Duration) error {
	target := hostPort(addr)
	deadline := time.Now().Add(timeout)
	conn, err := net.DialTimeout("tcp", target, timeout)
	if err != nil {
		return err
	}
	defer func() { _ = conn.Close() }()
	_ = conn.SetDeadline(deadline)

	req := "GET /api/health HTTP/1.1\r\nHost: " + target + "\r\nConnection: close\r\n\r\n"
	if _, err := io.WriteString(conn, req); err != nil {
		return err
	}
	resp, err := io.ReadAll(io.LimitReader(conn, 64<<10))
	if err != nil {
		return err
	}
	head, body, ok := bytes.Cut(resp, []byte("\r\n\r\n"))
	if !ok {
		return fmt.Errorf("malformed http response")
	}
	statusLine, _, _ := bytes.Cut(head, []byte("\r\n"))
	if !bytes.HasPrefix(statusLine, []byte("HTTP/1.")) || !bytes.Contains(statusLine, []byte(" 200 ")) {
		return fmt.Errorf("status %s", string(statusLine))
	}
	if !bytes.Contains(body, []byte(`"ok":true`)) && !bytes.Contains(body, []byte(`"ok": true`)) {
		return fmt.Errorf("server reports ok=false")
	}
	return nil
}

// hostPort turns a listen address into a dialable host:port. A bare ":8084"
// (listen on every interface) is probed through the loopback interface.
func hostPort(addr string) string {
	host, port, err := net.SplitHostPort(strings.TrimSpace(addr))
	if err != nil || port == "" {
		return loopback.HostPort("8084")
	}
	if host == "" || host == "0.0.0.0" || host == "::" {
		return loopback.HostPort(port)
	}
	return net.JoinHostPort(host, port)
}

func envOr(key, def string) string {
	if v := strings.TrimSpace(os.Getenv(key)); v != "" {
		return v
	}
	return def
}
