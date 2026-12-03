# Cloudflare Tunnel Zero-Trust Security Guide — NimShop Rust Backend

This guide hardens the `nimiqshop-server` Rust backend so that **zero public inbound ports** are exposed on the origin host and every external request must traverse Cloudflare Edge, WAF, Zero-Trust Access (for admin routes), and an authenticated Cloudflare Tunnel.

---

## 1. Defense-in-Depth Architecture

Every request passes through six independent security layers:

1. **Host Firewall (Deny-All Inbound)**: Drops all unsolicited inbound TCP/UDP traffic (including ports `80`, `443`, and `8080`). Only outbound connections from `cloudflared` to Cloudflare Edge (`TCP/UDP 7844` and `TCP 443`) are needed.
2. **Strict Loopback Bind (`127.0.0.1:8080`)**: `CloudflareTunnelConfig::validate_listen_addr` refuses to boot if `LISTEN_ADDR` is `0.0.0.0`, `[::]`, or any non-loopback address while `CLOUDFLARE_TUNNEL_ONLY=true`.
3. **Origin Shared Secret (`X-Nimshop-Tunnel-Secret`)**: Injected at the Cloudflare edge via a Transform Rule and verified in constant time (`subtle::ConstantTimeEq`) by `cloudflare_tunnel_middleware`.
4. **Cloudflare Edge Header Enforcement**: Requires syntactically valid `CF-Ray` and IPv4/IPv6 `CF-Connecting-IP` headers, extracting the canonical client IP strictly from `CF-Connecting-IP` and ignoring spoofed `X-Forwarded-For`.
5. **Cloudflare Access for `/api/admin/*`**: Enforces Zero-Trust identity verification before requests reach admin endpoints and checks `Cf-Access-Jwt-Assertion` (and its `iss` claim against `CLOUDFLARE_ACCESS_TEAM_DOMAIN`).
6. **Cloudflare WAF & Rate Limiting**: Blocks volumetric abuse, credential stuffing, and automated checkout scraping at the edge before traffic ever enters the tunnel.

---

## 2. Host Firewall: Deny-All Inbound Ports

Block all inbound traffic on the VPS/server so even a misconfigured service cannot be reached from the internet.

### Option A: `ufw` (Ubuntu / Debian)

```bash
sudo ufw default deny incoming
sudo ufw default allow outgoing
sudo ufw enable
sudo ufw status verbose
```

> **Management access**: Do not leave port `22` open to the public internet. Use Cloudflare Tunnel SSH (`cloudflared access ssh`), a private WireGuard/Tailscale interface, or your cloud provider's out-of-band console. If you must keep temporary SSH during migration, restrict it to your static bastion IP (`sudo ufw allow from <BASTION_IP> to any port 22 proto tcp`) and remove the rule once Cloudflare Access SSH is verified.

### Option B: `nftables` (Minimal Production Ruleset)

```nft
table inet filter {
  chain input {
    type filter hook input priority 0; policy drop;
    iifname "lo" accept
    ct state established,related accept
  }
  chain forward {
    type filter hook forward priority 0; policy drop;
  }
  chain output {
    type filter hook output priority 0; policy accept;
  }
}
```

Confirm that the Rust backend is bound exclusively to loopback:

```bash
ss -tlnp | grep 8080
# Expected: LISTEN 0 128 127.0.0.1:8080 0.0.0.0:* users:(("nimiqshop-server",...))
```

---

## 3. Cloudflare Tunnel Setup

1. Authenticate `cloudflared` and create a named tunnel:

   ```bash
   cloudflared tunnel login
   cloudflared tunnel create nimshop-prod
   cloudflared tunnel route dns nimshop-prod api.<DOMAIN>
   ```

2. Copy `deploy/cloudflared-config.yml` to `/etc/cloudflared/config.yml`, substitute `<TUNNEL_UUID>` and `<DOMAIN>`, and lock down permissions:

   ```bash
   sudo chown cloudflared:cloudflared /etc/cloudflared/config.yml /etc/cloudflared/<TUNNEL_UUID>.json
   sudo chmod 600 /etc/cloudflared/config.yml /etc/cloudflared/<TUNNEL_UUID>.json
   ```

3. Install and enable the `cloudflared` and `nimshop-rust-backend` services:

   ```bash
   sudo cloudflared service install
   sudo cp deploy/nimshop-rust-backend.service /etc/systemd/system/
   sudo systemctl daemon-reload
   sudo systemctl enable --now nimshop-rust-backend cloudflared
   ```

---

## 4. Origin Shared Secret via Cloudflare Transform Rules

Even though the origin only listens on `127.0.0.1:8080`, adding a shared secret header prevents any local process or misrouted tunnel from spoofing `CF-Ray` / `CF-Connecting-IP`.

1. Generate a 256-bit secret:

   ```bash
   openssl rand -hex 32
   ```

2. Add it to `/etc/nimshop/backend.env` (`chmod 600`):

   ```ini
   CLOUDFLARE_TUNNEL_SECRET=<64-char-hex-secret>
   ```

3. In the Cloudflare Dashboard -> **Rules -> Transform Rules -> Modify Request Header -> Create rule**:

   - **Rule name**: `Inject NimShop Origin Tunnel Secret`
   - **When incoming requests match**: `Hostname equals api.<DOMAIN>`
   - **Action**: `Set static`
   - **Header name**: `X-Nimshop-Tunnel-Secret`
   - **Value**: `<64-char-hex-secret>`
4. **Zero-downtime rotation**: Rotate the secret quarterly by briefly updating the Transform Rule and restarting `nimshop-rust-backend` during a low-traffic window.

---

## 5. Cloudflare Access Policy for `/api/admin/*`

Protect all administrative routes with Cloudflare Zero Trust Access before traffic ever hits the backend:

1. In **Cloudflare Zero Trust -> Access -> Applications -> Add an application -> Self-hosted**:

   - **Application name**: `NimShop Admin API`
   - **Application domain**: `api.<DOMAIN>` with **Path**: `/api/admin/*`
   - **Session duration**: `8 hours` (or shorter for high-privilege actions)
2. Add an **Allow** policy:

   - **Include**: Specific operator emails or Identity Provider group (e.g., Google Workspace / GitHub org).
   - **Require**: Hardware security key / WebAuthn MFA (or `Authentication Method: hwkey`).
3. Configure the backend environment in `/etc/nimshop/backend.env`:

   ```ini
   CLOUDFLARE_ACCESS_TEAM_DOMAIN=<your-team>.cloudflareaccess.com
   ```

4. With `CLOUDFLARE_ACCESS_TEAM_DOMAIN` set, `cloudflare_tunnel_middleware` rejects any `/api/admin/*` request lacking a `Cf-Access-Jwt-Assertion` header or carrying a mismatched `iss` claim with HTTP `403`. For full cryptographic RS256 verification of the Access JWT signature, validate against `https://<your-team>.cloudflareaccess.com/cdn-cgi/access/certs` in your admin auth layer.

---

## 6. Cloudflare WAF & Rate Limiting Rules

Configure these rules in **Security -> WAF -> Rate limiting rules** and **Custom rules** on `api.<DOMAIN>`:

| Rule | Match Expression | Threshold | Action |
| :--- | :--- | :--- | :--- |
| **Auth Challenge / Login** | `(http.host eq "api.<DOMAIN>" and http.request.uri.path contains "/api/auth/")` | 15 requests / 1 min per IP | Block (10 min) |
| **Order & Checkout Creation** | `(http.host eq "api.<DOMAIN>" and http.request.uri.path contains "/api/orders" and http.request.method eq "POST")` | 10 requests / 1 min per IP | Managed Challenge / Block |
| **Admin API Burst** | `(http.host eq "api.<DOMAIN>" and starts_with(http.request.uri.path, "/api/admin"))` | 30 requests / 1 min per IP | Block (15 min) |
| **Global API Ceiling** | `(http.host eq "api.<DOMAIN>")` | 120 requests / 1 min per IP | Managed Challenge |

Additional recommended WAF Custom Rules:

- **Enforce TLS 1.2+**: Set Minimum TLS Version to `TLS 1.2`, enable **Always Use HTTPS**, and enable **HSTS** (`max-age=63072000; includeSubDomains; preload`).
- **Strip Client-Spoofed Secret**: Ensure the Transform Rule uses **Set static** (which overwrites any client-supplied `X-Nimshop-Tunnel-Secret` header).
- **Block Unneeded HTTP Methods**: Allow only `GET`, `HEAD`, `POST`, `PUT`, `PATCH`, `DELETE`, `OPTIONS`.

---

## 7. Verification & Smoke-Test Checklist

Run these checks after deployment:

```bash
# 1. Local systemd/Docker healthcheck succeeds without CF headers (200 OK)
curl -i http://127.0.0.1:8080/api/health

# 2. Direct loopback API call without CF headers is rejected (403 Forbidden)
curl -i http://127.0.0.1:8080/api/catalog
# Expected: HTTP/1.1 403 Forbidden
# {"error":"direct origin access forbidden","code":"cloudflare_tunnel_required"}

# 3. Direct loopback API call with spoofed CF headers but wrong secret is rejected (403 Forbidden)
curl -i http://127.0.0.1:8080/api/catalog \
  -H "CF-Ray: 8a1b2c3d4e5f6789-IST" \
  -H "CF-Connecting-IP: 198.51.100.42" \
  -H "X-Nimshop-Tunnel-Secret: invalid"

# 4. External request through Cloudflare Tunnel succeeds (200 OK)
curl -i https://api.<DOMAIN>/api/health

# 5. Unauthenticated external request to /api/admin/* is intercepted by Cloudflare Access
curl -i https://api.<DOMAIN>/api/admin/stats
```
