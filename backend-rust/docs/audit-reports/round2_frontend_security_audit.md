# Round 2 Defensive Security Audit: Astro/React Frontend & Cloudflare Pages Proxy

**Target Repository:** `/working_dir/c_0d5a1c40f4dd0c52/artifacts/file_generation/ttl=63d/intermediate/nimiqshop/nimiqshop-cb96141803bc989922e77796b67d772394f64db9`  
**Scope:** `src/`, `functions/api/[[path]].js`, `public/_headers`, `public/config.js`, `integrations/`, `astro.config.mjs`  
**Audit Date:** 2026-12-03

---

## Executive Summary

The NimShop frontend and Cloudflare Pages proxy demonstrate strong foundational security engineering: session JWTs have already been migrated to `HttpOnly` cookies with double-submit CSRF tokens (`src/lib/session.ts`), production CSP uses build-time SHA-256 hashes for inline scripts (`integrations/csp-inline-hashes.mjs`), supplier HTML is parsed via `DOMParser` with an explicit tag/attribute allowlist (`src/lib/format.ts`), and the Cloudflare Pages proxy enforces a fixed upstream origin and strips incoming identity headers.

No **Critical** vulnerabilities were identified. However, the audit identified **10 actionable findings** (**1 High**, **4 Medium**, **5 Low**) across the Cloudflare Pages proxy, unsafe `href`/navigation sinks, CSP hardening, CSS value injection, client-side storage hygiene, and dev-server configuration.

| ID | Severity | Area | Location | Summary |
|---|---|---|---|---|
| **FE-01** | **High** | Pages Proxy | `functions/api/[[path]].js:34-59` | Unvalidated `country` path segment allows upstream path traversal on CryptoRefills API + uncaught `decodeURIComponent` `URIError` crash + unvalidated JSON edge caching |
| **FE-02** | **Medium** | Pages Proxy | `functions/api/[[path]].js:122-176` | Unvalidated `Connection` header tokens can throw unhandled `TypeError`; percent-encoded path traversal forwarded; `X-Nimshop-Client-*` headers lack `X-Nimshop-Proxy-Secret` authentication |
| **FE-03** | **Medium** | Pages Proxy | `functions/api/[[path]].js:211-217` | Uncaught `new URL(location, target)` crash and upstream origin leakage / unvalidated redirect pass-through on non-`/api/` 3xx responses |
| **FE-04** | **Medium** | CSP & Build | `public/_headers:39`, `src/layouts/Base.astro:161-173`, `integrations/csp-inline-hashes.mjs:210-222`, `src/pages/leaderboard.astro:7-16` | Overly broad `img-src https:`, testnet Hub origins in production CSP, wildcard `connect-src`, missing `<meta>` CSP on `leaderboard.astro`, and non-fatal `_headers` vs `<meta>` hash drift check |
| **FE-05** | **Medium** | Unsafe `href` / Redirect | `src/components/admin/AdminPage.tsx:468`, `src/components/support/SupportPage.tsx:44`, `src/lib/router.tsx:307-318` | Unvalidated API-sourced `result.url` in Admin console (missing `safeHref` & `noopener`), unvalidated markdown `href` in `SupportPage`, and open-redirect / `javascript:` fallback in `router.tsx:navigate()` |
| **FE-06** | **Low** | URI Handling | `src/lib/pay.ts:344-369`, `src/lib/miniapp.ts:140-158` | Exported `launchLightningUri` sets hidden `iframe.src` without enforcing `lightning:` scheme; `openInNimiqPay` accepts unvalidated `targetUrl` |
| **FE-07** | **Low** | CSS Injection | `src/components/ui/UnifiedThumb.tsx:53-58, 93-96` | Unvalidated catalog `bgColor` interpolated into inline CSS `background` shorthand |
| **FE-08** | **Low** | Storage & Cookies | `src/i18n/index.tsx:377`, `src/lib/session.ts:211-233`, `src/lib/stakeLinkIntent.ts:139-156` | Missing `Secure` flag on `nimshop-lang` cookie; user-scoped `localStorage` data not purged on `signOut()`; HS256 invite JWT carried in URL query parameter (`?stake_link=`) |
| **FE-09** | **Low** | Sanitizer & Config | `src/lib/format.ts:175-213`, `src/layouts/Base.astro:307-312`, `src/lib/config.ts:51-56` | `safeRichHTML` omits raw-text tags (`NOSCRIPT`, `NOEMBED`, `NOFRAMES`, `XMP`, `TITLE`) from drop list and allows `http:` image sources; prototype-chain property walk in `Base.astro` dictionary resolver; unvalidated `HUB_URL` scheme in `config.ts` |
| **FE-10** | **Low** | Dev Server | `astro.config.mjs:32, 76, 79` | `allowedHosts: true` disables DNS rebinding protection on dev/preview servers bound to `0.0.0.0` |

---

## Detailed Findings

### [FE-01] High — Upstream Path Traversal, Uncaught `URIError`, and Unvalidated Edge Caching in `crFamilyReply`

- **Location:** `functions/api/[[path]].js:34-59`
- **Root Cause:**
  1. **Unvalidated path segment (`line 37-39`):**
     ```js
     const cc = (String(incoming.searchParams.get('country') || 'TR').toUpperCase().slice(0, 2)) || 'TR';
     const lang = (String(incoming.searchParams.get('lang') || 'en').toLowerCase().slice(0, 5)) || 'en';
     const url = `${CR_BASE}/v5/products/country/${encodeURIComponent(cc)}?family_name=${encodeURIComponent(family)}&lang=${encodeURIComponent(lang)}`;
     ```
     `cc` is sliced to 2 characters but never validated against `/^[A-Z]{2}$/`. Because `.` is an RFC 3986 unreserved character, `encodeURIComponent('..')` returns `'..'` unchanged. When the backend is unavailable (5xx or unreachable) and a request supplies `?country=..` (or `.`), the constructed URL becomes `https://api.cryptorefills.com/v5/products/country/..?family_name=...`, which URL normalization resolves to `https://api.cryptorefills.com/v5/products?family_name=...`.
  2. **Uncaught `decodeURIComponent` (`line 36`):** `decodeURIComponent(m[1])` runs *outside* the `try { ... } catch` block (which starts on line 40). A malformed percent sequence in `/api/catalog/products/<invalid>` throws an uncaught `URIError`, crashing the Cloudflare Pages Function with a raw 1101 Worker error instead of returning `unavailable()`.
  3. **Unvalidated JSON cached at edge (`lines 43-55`):** Unlike `crPriceReply` (which parses and validates JSON), `crFamilyReply` reads `await r.text()` and caches it at the Cloudflare CDN (`CDN-Cache-Control: public, max-age=120`) with `Content-Type: application/json` without verifying that the upstream body is valid JSON.
- **Impact:**
  - Partial SSRF / path traversal against the authenticated CryptoRefills partner API (carrying `X-Cr-Application` partner headers) during backend outages, with responses cached publicly at the Cloudflare edge for 120 seconds.
  - Unhandled Worker exception (`URIError`) on malformed percent-encoded family names.
- **Exact Patch (`functions/api/[[path]].js`):**
  ```diff
  --- a/functions/api/[[path]].js
  +++ b/functions/api/[[path]].js
  @@ -33,15 +33,24 @@ async function crFamilyReply(incoming, method) {
     if (!['GET', 'HEAD'].includes(method)) return null;
     const m = incoming.pathname.match(/^\/api\/catalog\/products\/([^/]+)$/);
     if (!m) return null;
  -  const family = decodeURIComponent(m[1]);
  -  const cc = (String(incoming.searchParams.get('country') || 'TR').toUpperCase().slice(0, 2)) || 'TR';
  -  const lang = (String(incoming.searchParams.get('lang') || 'en').toLowerCase().slice(0, 5)) || 'en';
  +  let family;
  +  try {
  +    family = decodeURIComponent(m[1]).trim();
  +  } catch {
  +    return null;
  +  }
  +  if (!family || family.length > 200) return null;
  +  const rawCc = String(incoming.searchParams.get('country') || 'TR').trim().toUpperCase();
  +  if (!/^[A-Z]{2}$/.test(rawCc)) return null;
  +  const rawLang = String(incoming.searchParams.get('lang') || 'en').trim().toLowerCase();
  +  const lang = /^[a-z]{2}(?:-[a-z]{2})?$/.test(rawLang) ? rawLang : 'en';
  -  const url = `${CR_BASE}/v5/products/country/${encodeURIComponent(cc)}?family_name=${encodeURIComponent(family)}&lang=${encodeURIComponent(lang)}`;
  +  const url = `${CR_BASE}/v5/products/country/${rawCc}?family_name=${encodeURIComponent(family)}&lang=${encodeURIComponent(lang)}`;
     try {
       const r = await fetch(url, { headers: CR_HEADERS, signal: AbortSignal.timeout(20_000), cf: { cacheTtl: 120 } });
       if (!r.ok) { await r.body?.cancel(); return null; }
  -    const body = await r.text();
  -    return new Response(body, {
  +    const parsed = await r.json();
  +    if (!parsed || typeof parsed !== 'object') return null;
  +    return new Response(JSON.stringify(parsed), {
         status: 200,
         headers: {
           'Content-Type': 'application/json',
  ```
  Also tighten `crPriceReply` (`functions/api/[[path]].js:74-76`) to enforce `/^[A-Z]{2}$/.test(cc)` rather than `cc.length !== 2`:
  ```diff
  --- a/functions/api/[[path]].js
  +++ b/functions/api/[[path]].js
  @@ -71,9 +71,9 @@ async function crPriceReply(incoming, method) {
     const q = incoming.searchParams;
     if (q.get('coin') && q.get('coin').toUpperCase() !== 'NIM') return null; // backend rejects non-NIM pricing
     const brand = String(q.get('brand_name') || q.get('brand') || '').trim();
  -  const cc = String(q.get('country_code') || q.get('country') || '').toUpperCase().slice(0, 2);
  +  const cc = String(q.get('country_code') || q.get('country') || '').trim().toUpperCase();
     const fv = Number(q.get('face_value'));
  -  if (!brand || cc.length !== 2 || !(fv > 0) || !Number.isFinite(fv)) return null;
  +  if (!brand || !/^[A-Z]{2}$/.test(cc) || !(fv > 0) || !Number.isFinite(fv)) return null;
  ```

---

### [FE-02] Medium — Proxy Header Token Validation, Encoded Path Traversal Forwarding, and Unauthenticated Proxy-Identity Headers

- **Location:** `functions/api/[[path]].js:120-176`
- **Root Cause:**
  1. **Unhandled `TypeError` on `Connection` header (`lines 137-147`):**
     ```js
     const connectionTokens = (headers.get('Connection') || '').split(',');
     for (const name of [...HOP, ...connectionTokens.map(s => s.trim()).filter(Boolean), ...]) {
       headers.delete(name);
     }
     ```
     In the Fetch/Workers `Headers` implementation, `headers.delete(name)` throws a `TypeError` if `name` is not a valid HTTP header token (e.g., contains spaces or invalid characters). Because `connectionTokens` is attacker-controlled and not validated, a malformed `Connection` header crashes the Pages Function with an unhandled exception.
  2. **Percent-encoded path traversal forwarded (`lines 122, 134`):** `incoming.pathname.startsWith('/api/')` checks the URL-normalized path, which does *not* decode `%2e%2e`, `%2f`, or `%5c`. If the upstream reverse proxy or backend decodes percent-encoded path segments before routing, a request such as `/api/%2e%2e/...` could escape the `/api/` prefix on `UPSTREAM`.
  3. **Missing `X-Nimshop-Proxy-Secret` contract parity (`lines 145, 165, 175`):** `functions/api/[[path]].js` strips `x-nimshop-proxy-secret` and injects `X-Nimshop-Client-IP` and `X-Nimshop-Client-Country`, whereas `scripts/proxy.mjs:122` authenticates those headers with `x-nimshop-proxy-secret` (`env.FORWARDED_HEADER_SECRET`). Without passing a secret from Pages `env`, the backend cannot cryptographically distinguish trusted Pages-injected `X-Nimshop-Client-*` headers from spoofed headers sent directly to `shopapi.nimiqbase.com` (if reachable outside the tunnel/proxy).
- **Impact:**
  - Request-level DoS (unhandled Worker 1101 crash) via malformed `Connection` headers.
  - Potential path confusion / prefix bypass if upstream normalizes percent-encoded dot/slash segments.
  - IP/country attribution spoofing if the backend trusts `X-Nimshop-Client-*` without verifying `X-Nimshop-Proxy-Secret`.
- **Exact Patch (`functions/api/[[path]].js`):**
  ```diff
  --- a/functions/api/[[path]].js
  +++ b/functions/api/[[path]].js
  @@ -117,11 +117,15 @@ function unavailable(status = 502) {
     }, { status, headers: uncachedHeaders() });
   }
   
  -export async function onRequest({ request }) {
  +const HEADER_TOKEN_RE = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;
  +
  +export async function onRequest({ request, env }) {
     const incoming = new URL(request.url);
     if (!incoming.pathname.startsWith('/api/')) {
       return new Response('Not found', { status: 404 });
     }
  +  if (/(?:%2e|%2f|%5c|\/\/)/i.test(incoming.pathname)) {
  +    return Response.json({ error: 'Invalid path' }, { status: 400, headers: uncachedHeaders() });
  +  }
     // Do not weaken CSRF protection: preserve Origin for Go's allowlist and
     // reject cross-origin writes here as well. Non-browser clients may omit it.
  @@ -134,8 +138,10 @@ export async function onRequest({ request }) {
     target.pathname = incoming.pathname;
     target.search = incoming.search;
     const headers = new Headers(request.headers);
  -  const connectionTokens = (headers.get('Connection') || '').split(',');
  -  for (const name of [...HOP, ...connectionTokens.map(s => s.trim()).filter(Boolean),
  +  const connectionTokens = (headers.get('Connection') || '')
  +    .split(',')
  +    .map(s => s.trim())
  +    .filter(s => HEADER_TOKEN_RE.test(s));
  +  for (const name of [...HOP, ...connectionTokens,
       'host', 'forwarded', 'x-forwarded-for', 'x-real-ip', 'true-client-ip',
       // Cloudflare's visitor attribution is re-stated below from Cloudflare's
       // own values. A client-supplied copy must never survive this hop — it is
  @@ -174,6 +180,10 @@ export async function onRequest({ request }) {
       // first, exactly as scripts/proxy.mjs does.
       headers.set('X-Nimshop-Client-Country', edgeCountry);
     }
  +  const proxySecret = typeof env?.FORWARDED_HEADER_SECRET === 'string' ? env.FORWARDED_HEADER_SECRET.trim() : '';
  +  if (proxySecret.length >= 32 && proxySecret.length <= 512 && !/\s/.test(proxySecret)) {
  +    headers.set('X-Nimshop-Proxy-Secret', proxySecret);
  +  }
     let upstream;
  ```

---

### [FE-03] Medium — Unhandled `Location` URL Parse & Upstream Origin Leakage on 3xx Redirects

- **Location:** `functions/api/[[path]].js:211-217`
- **Root Cause:**
  ```js
  const location = reply.get('Location');
  if (location) {
    const redirect = new URL(location, target);
    if (redirect.origin === UPSTREAM && redirect.pathname.startsWith('/api/')) {
      reply.set('Location', incoming.origin + redirect.pathname + redirect.search + redirect.hash);
    }
  }
  ```
  1. `new URL(location, target)` is not wrapped in `try/catch`; a malformed upstream `Location` header causes an unhandled `TypeError`.
  2. If `upstream` returns a 3xx response whose `Location` points to a non-`/api/` path on `UPSTREAM` (e.g., `https://shopapi.nimiqbase.com/`) or an external origin, the proxy forwards the raw `Location` header untouched, leaking the internal upstream origin to browsers or acting as an unvalidated redirect relay.
- **Impact:** Internal backend hostname disclosure and potential open-redirect relay if any upstream endpoint issues a 3xx redirect outside `/api/`.
- **Exact Patch (`functions/api/[[path]].js`):**
  ```diff
  --- a/functions/api/[[path]].js
  +++ b/functions/api/[[path]].js
  @@ -210,10 +210,16 @@ export async function onRequest({ request }) {
     }
     const location = reply.get('Location');
     if (location) {
  -    const redirect = new URL(location, target);
  -    if (redirect.origin === UPSTREAM && redirect.pathname.startsWith('/api/')) {
  -      reply.set('Location', incoming.origin + redirect.pathname + redirect.search + redirect.hash);
  -    }
  +    let redirect = null;
  +    try {
  +      redirect = new URL(location, target);
  +    } catch {
  +      redirect = null;
  +    }
  +    if (redirect && redirect.origin === UPSTREAM && redirect.pathname.startsWith('/api/')) {
  +      reply.set('Location', incoming.origin + redirect.pathname + redirect.search + redirect.hash);
  +    } else {
  +      reply.delete('Location');
  +    }
     }
     return new Response(upstream.body, {
  ```

---

### [FE-04] Medium — Content Security Policy Gaps (`img-src https:`, Testnet Origins in Prod, Missing Meta CSP on `leaderboard.astro`, Non-Fatal Drift Check)

- **Location:**
  - `public/_headers:39`
  - `src/layouts/Base.astro:161-173`
  - `src/pages/leaderboard.astro:7-16`
  - `integrations/csp-inline-hashes.mjs:210-222`
- **Root Cause:**
  1. `img-src 'self' data: blob: https:` allows loading images from *any* HTTPS host. Combined with `style-src 'unsafe-inline'` and supplier-provided rich HTML (`<img src="https://...">`), this widens the data-exfiltration and IP-tracking surface if any HTML/CSS injection occurs.
  2. `connect-src` and `frame-src` unconditionally allow `https://hub.nimiq-testnet.com` and wildcard `https://*.shop.nimiqbase.com` in production builds even when `NETWORK` is `'mainnet'`.
  3. `worker-src` and `manifest-src` are not explicitly set (falling back to `default-src 'self'`, which is safe, though explicit `worker-src 'self'; child-src 'self'` is clearer defense-in-depth).
  4. `src/pages/leaderboard.astro` does not use `BaseLayout` and ships no `<meta http-equiv="Content-Security-Policy">` fallback for hosts that do not honor `_headers`.
  5. `integrations/csp-inline-hashes.mjs:217-222` only logs a `logger.warn(...)` instead of failing the build when `_headers` and `<meta>` CSP script hashes disagree, and only inspects `htmlFiles[0]` rather than all pages.
- **Impact:** Weakened CSP defense-in-depth against exfiltration via arbitrary HTTPS image/beacon URLs, unnecessary trust of testnet/wildcard origins in production, and risk of shipping mismatched header/meta CSP policies silently.
- **Exact Patch:**
  1. In `public/_headers:39` and `src/layouts/Base.astro:161-173`, tighten `img-src` to the actual image origins used by the shop (`'self' data: blob: https://cdn.cryptorefills.com https://*.cryptorefills.com`, plus any validator logo CDN if used) and gate `https://hub.nimiq-testnet.com` on `isDev` (or explicit testnet build env):
     ```diff
     --- a/public/_headers
     +++ b/public/_headers
     @@ -36,7 +36,7 @@
      # it (only a manually embedded snippet would need cloudflareinsights.com).
      # Keep this line in sync with the <meta> policy in src/layouts/Base.astro.
     -  Content-Security-Policy: default-src 'self'; script-src 'self' __CSP_SCRIPT_HASHES__ https://hub.nimiq.com https://static.cloudflareinsights.com; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; font-src 'self' data:; connect-src 'self' https://shopapi.nimiqbase.com https://*.shop.nimiqbase.com https://hub.nimiq.com https://hub.nimiq-testnet.com; frame-src https://hub.nimiq.com https://hub.nimiq-testnet.com https://widget.trustpilot.com; object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'; upgrade-insecure-requests
     +  Content-Security-Policy: default-src 'self'; script-src 'self' __CSP_SCRIPT_HASHES__ https://hub.nimiq.com https://static.cloudflareinsights.com; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https://cdn.cryptorefills.com https://*.cryptorefills.com; font-src 'self' data:; connect-src 'self' https://shopapi.nimiqbase.com https://hub.nimiq.com; frame-src https://hub.nimiq.com https://widget.trustpilot.com; worker-src 'self'; object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'; upgrade-insecure-requests
     ```
     *(Mirror the exact same `img-src`, `connect-src`, `frame-src`, and `worker-src` changes in `src/layouts/Base.astro:161-173`, keeping `https://hub.nimiq-testnet.com` only inside `isDev`.)*
  2. In `integrations/csp-inline-hashes.mjs:217-222`, fail the build on hash mismatch:
     ```diff
     --- a/integrations/csp-inline-hashes.mjs
     +++ b/integrations/csp-inline-hashes.mjs
     @@ -215,10 +215,10 @@ export default function cspInlineHashes() {
                const a = scriptSrcHashes(metaPolicy).join(' ');
                const b = scriptSrcHashes(headerPolicy).join(' ');
                if (a !== b) {
     -            logger.warn(
     +            throw new Error(
                    'csp-inline-hashes: script-src hashes differ between the <meta> CSP and _headers; ' +
                    'whichever the host enforces will win — rebuild and re-check both files'
                  );
                }
              }
     ```

---

### [FE-05] Medium — Unvalidated `href` Rendering in Admin & Support Pages and Open-Redirect / `javascript:` Sink in `router.tsx:navigate()`

- **Location:**
  - `src/components/admin/AdminPage.tsx:468`
  - `src/components/support/SupportPage.tsx:44`
  - `src/lib/router.tsx:307-318`
- **Root Cause:**
  1. **`AdminPage.tsx:468`:**
     ```tsx
     {result.url ? <div className="xs faint">Check <a href={result.url} target="_blank" rel="noreferrer">Mailtrap logs</a>.</div> : null}
     ```
     `result.url` comes directly from the `/api/admin/...` response without passing through `safeHref()` (from `src/lib/format.ts:576`), and uses `rel="noreferrer"` without `noopener`. If the API or upstream Mailtrap payload returns a `javascript:` URI or untrusted URL, it is rendered directly into an `<a>` tag in the privileged operator console.
  2. **`SupportPage.tsx:44`:**
     ```tsx
     else out.push(<a key={i++} href={m[3]}>{m[2]}</a>);
     ```
     `rich()` parses `[label](url)` from i18n strings (which are also hydrated from `localStorage['nimshop.dict.' + lang]`) and binds `m[3]` directly to `href` without scheme validation.
  3. **`router.tsx:307-318`:**
     ```tsx
     const navigate = useCallback((to: string, opts?: { replace?: boolean }) => {
       if (typeof window === 'undefined') return;
       const url = new URL(to, window.location.href);
       if (url.origin !== window.location.origin || !routeFor(url.pathname)) {
         ...
         window.location.href = url.href;
         return;
       }
     ```
     For any non-HTTP(S) scheme (such as `javascript:`) or external origin (`https://evil.example`), `url.origin !== window.location.origin` evaluates to `true` and `navigate()` assigns `window.location.href = url.href` directly. Although current call sites pass internal paths, `navigate` is a shared router primitive that should enforce same-origin `http:`/`https:` navigation.
- **Impact:** DOM-based XSS (mitigated in modern browsers only by CSP `script-src`, not by React) or open redirect if API data (`result.url`), cached i18n dictionaries, or future `navigate()` arguments contain attacker-controlled URLs.
- **Exact Patch:**
  1. `src/components/admin/AdminPage.tsx:468` (import `safeHref` from `../../lib/format`):
     ```diff
     --- a/src/components/admin/AdminPage.tsx
     +++ b/src/components/admin/AdminPage.tsx
     @@ -465,7 +465,7 @@
            {result ? (
              <div className="small mt-1" style={{ color: 'var(--green, #1a7f37)' }}>
                Sent as <b>{result.kind}</b> — message id(s): {Array.isArray(result.message_ids) ? result.message_ids.join(', ') : '—'}
     -          {result.url ? <div className="xs faint">Check <a href={result.url} target="_blank" rel="noreferrer">Mailtrap logs</a>.</div> : null}
     +          {safeHref(result.url) ? <div className="xs faint">Check <a href={safeHref(result.url)!} target="_blank" rel="noopener noreferrer">Mailtrap logs</a>.</div> : null}
              </div>
            ) : null}
     ```
  2. `src/components/support/SupportPage.tsx:44` (import `safeHref` from `../../lib/format`):
     ```diff
     --- a/src/components/support/SupportPage.tsx
     +++ b/src/components/support/SupportPage.tsx
     @@ -41,7 +41,11 @@ function rich(text: string): React.ReactNode {
        while ((m = re.exec(text)) !== null) {
          if (m.index > last) out.push(text.slice(last, m.index));
          if (m[1] !== undefined) out.push(<strong key={i++}>{m[1]}</strong>);
     -    else out.push(<a key={i++} href={m[3]}>{m[2]}</a>);
     +    else {
     +      const href = safeHref(m[3]);
     +      if (href) out.push(<a key={i++} href={href}>{m[2]}</a>);
     +      else out.push(m[2]);
     +    }
          last = re.lastIndex;
        }
     ```
  3. `src/lib/router.tsx:307-319`:
     ```diff
     --- a/src/lib/router.tsx
     +++ b/src/lib/router.tsx
     @@ -306,15 +306,19 @@ export function AppRouter({
     
        const navigate = useCallback((to: string, opts?: { replace?: boolean }) => {
          if (typeof window === 'undefined') return;
     -    const url = new URL(to, window.location.href);
     +    let url: URL;
     +    try {
     +      url = new URL(to, window.location.href);
     +    } catch {
     +      return;
     +    }
     +    if (url.protocol !== 'http:' && url.protocol !== 'https:') return;
          // external target or not one of our routes → let the browser handle it
          if (url.origin !== window.location.origin || !routeFor(url.pathname)) {
     +      if (url.origin !== window.location.origin) return;
            // unknown in-app path without the base → keep the user inside the site
            if (url.origin === window.location.origin && BASE && !url.pathname.startsWith(BASE + '/') && url.pathname !== BASE) {
              window.location.href = pagePath(url.pathname) + url.search + url.hash;
              return;
            }
            window.location.href = url.href;
            return;
          }
     ```

---

### [FE-06] Low — Missing Scheme Validation at Exported Sink Boundaries (`launchLightningUri` & `openInNimiqPay`)

- **Location:** `src/lib/pay.ts:344-369`, `src/lib/miniapp.ts:140-158`
- **Root Cause:**
  - `launchLightningUri(uri, onMiss)` assigns `frame.src = uri` (line 366) on a dynamically created hidden `<iframe>` without checking that `uri` starts with `lightning:`. While current callers construct `uri` through `lightningPaymentURI()`, the sink itself does not enforce the scheme invariant.
  - `openInNimiqPay(onUnavailable, targetUrl)` interpolates `targetUrl` into `nimiqpay://miniapp?url=...` without verifying that `targetUrl` is a same-origin `http:`/`https:` URL.
- **Impact:** Defense-in-depth weakness; a future caller passing unvalidated input to `launchLightningUri` could load arbitrary schemes or URLs in a hidden iframe, or open an arbitrary site inside the Nimiq Pay WebView via `openInNimiqPay`.
- **Exact Patch:**
  ```diff
  --- a/src/lib/pay.ts
  +++ b/src/lib/pay.ts
  @@ -343,6 +343,7 @@ export function renewalReason(q: any, localExpired = false, now = Date.now()): '
   
   export function launchLightningUri(uri: string, onMiss: () => void): void {
     if (typeof window === 'undefined') return;
  +  if (!/^lightning:ln(?:bc|tb|bcrt)[0-9a-z]+$/i.test(String(uri || '').trim())) return;
     let left = false;
  ```
  ```diff
  --- a/src/lib/miniapp.ts
  +++ b/src/lib/miniapp.ts
  @@ -141,7 +141,14 @@ export function openInNimiqPay(
     onUnavailable?: (info: { isIOS: boolean; isAndroid: boolean; deeplink: string }) => void,
     targetUrl?: string,
   ): string {
  -  const target = targetUrl || (location.origin + location.pathname + location.search);
  +  let target = location.origin + location.pathname + location.search;
  +  if (targetUrl) {
  +    try {
  +      const parsed = new URL(targetUrl, location.origin);
  +      if ((parsed.protocol === 'https:' || parsed.protocol === 'http:') && parsed.origin === location.origin) {
  +        target = parsed.href;
  +      }
  +    } catch { /* fall back to current page */ }
  +  }
     const deeplink = 'nimiqpay://miniapp?url=' + encodeURIComponent(target);
  ```

---

### [FE-07] Low — CSS Value Injection in `UnifiedThumb` `tileBackground()`

- **Location:** `src/components/ui/UnifiedThumb.tsx:53-58, 93-96`
- **Root Cause:**
  `tileBackground(bgColor)` interpolates `bgColor` (originating from catalog JSON `meta?.bg`) directly into the `background` CSS shorthand:
  ```tsx
  return `linear-gradient(${veil}, ${veil}), url(${asset('/img/brand-icon.png')}) center / 50% no-repeat ${bgColor}`;
  ```
  `bgColor` is not restricted to a valid CSS color literal.
- **Impact:** A compromised or malformed catalog entry could inject additional CSS background layers (such as `url(https://...)`), triggering unauthorized outbound image requests (allowed by `img-src https:`).
- **Exact Patch (`src/components/ui/UnifiedThumb.tsx`):**
  ```diff
  --- a/src/components/ui/UnifiedThumb.tsx
  +++ b/src/components/ui/UnifiedThumb.tsx
  @@ -50,11 +50,18 @@ export function ThumbPh({ bg }: { bg?: string }) {
   /** The ONE tile backdrop everywhere: the shop's brand-icon.png artwork behind
    * the product logo, veiled per background luminance so the logo always stays
    * legible (light veil on light brand backgrounds, dark veil on dark ones). */
  +const SAFE_CSS_COLOR_RE = /^(?:#(?:[0-9a-f]{3}|[0-9a-f]{6})|rgba?\(\s*\d{1,3}(?:\.\d+)?\s*,\s*\d{1,3}(?:\.\d+)?\s*,\s*\d{1,3}(?:\.\d+)?(?:\s*,\s*(?:0|1|0?\.\d+))?\s*\))$/i;
  +
  +function safeBgColor(raw?: string): string {
  +  const v = String(raw || '').trim();
  +  return SAFE_CSS_COLOR_RE.test(v) ? v : 'rgb(255, 255, 255)';
  +}
  +
   export function tileBackground(bgColor: string): string {
  -  const veil = isDarkBg(bgColor) ? 'rgba(24, 24, 24, 0.45)' : 'rgba(255, 255, 255, 0.45)';
  +  const safe = safeBgColor(bgColor);
  +  const veil = isDarkBg(safe) ? 'rgba(24, 24, 24, 0.45)' : 'rgba(255, 255, 255, 0.45)';
     // half the tile width (2× smaller than the old cover fill) so the artwork
     // reads as a centred motif behind the logo, not a wallpaper.
  -  return `linear-gradient(${veil}, ${veil}), url(${asset('/img/brand-icon.png')}) center / 50% no-repeat ${bgColor}`;
  +  return `linear-gradient(${veil}, ${veil}), url(${asset('/img/brand-icon.png')}) center / 50% no-repeat ${safe}`;
   }
  ```

---

### [FE-08] Low — Missing `Secure` Cookie Attribute, Incomplete Logout Cleanup in `localStorage`, and Invite JWT in Query String

- **Location:**
  - `src/i18n/index.tsx:377`
  - `src/lib/session.ts:211-233`
  - `src/lib/stakeLinkIntent.ts:125-156`
- **Root Cause:**
  1. `src/i18n/index.tsx:377` sets `nimshop-lang` via `document.cookie` with `samesite=lax` but omits `; secure` when served over HTTPS.
  2. `signOut()` in `src/lib/session.ts:211-233` removes `nimshop.sess` and `nimshop.addr`, but leaves behind user-scoped `localStorage` entries created during the session: `nimshop.pendingStake:*` (`CashbackPage.tsx:285`), `nimshop.payment-submission.v1:*` (`paymentSubmissionQueue.ts:29`), `nimshop.pendingRating:*` (`ratingPay.ts:58`), and `nimshop.checkout.v2:*` (`checkoutIntent.ts:43`).
  3. `buildStakeInviteUrl()` / `captureStakeInviteToken()` (`src/lib/stakeLinkIntent.ts:125-156`) transport the HS256 invite JWT in the query string (`?stake_link=<token>`). Although `history.replaceState` strips it after hydration, the token still traverses HTTP request URLs (potentially logged by Cloudflare/proxies and saved in browser history before JS executes).
- **Impact:** Minor cookie hardening gap, shared-device privacy leakage of transaction hashes/rating drafts/wallet addresses after logout, and exposure of short-lived pairing JWTs in HTTP logs/history.
- **Exact Patch:**
  1. `src/i18n/index.tsx:377`:
     ```diff
     --- a/src/i18n/index.tsx
     +++ b/src/i18n/index.tsx
     @@ -374,7 +374,8 @@ function writeCookie(name: string, value: string): void {
        if (typeof document === 'undefined') return;
        const d = new Date();
        d.setTime(d.getTime() + COOKIE_DAYS * 864e5);
     -  document.cookie = `${name}=${encodeURIComponent(value)}; expires=${d.toUTCString()}; path=/; samesite=lax`;
     +  const secure = typeof location !== 'undefined' && location.protocol === 'https:' ? '; secure' : '';
     +  document.cookie = `${name}=${encodeURIComponent(value)}; expires=${d.toUTCString()}; path=/; samesite=lax${secure}`;
      }
     ```
  2. `src/lib/session.ts:211-215`: purge user-scoped prefixes on `signOut()`:
     ```diff
     --- a/src/lib/session.ts
     +++ b/src/lib/session.ts
     @@ -210,6 +210,16 @@ export function saveSession(info: Partial<SessionInfo>): void {
       */
      export function signOut(silent = false): void {
        writeStored(null);
     +  try {
     +    const USER_PREFIXES = ['nimshop.pendingStake:', 'nimshop.pendingRating:', 'nimshop.payment-submission.v1:', 'nimshop.checkout.v2:'];
     +    for (let i = localStorage.length - 1; i >= 0; i--) {
     +      const k = localStorage.key(i);
     +      if (k && USER_PREFIXES.some((p) => k.startsWith(p))) localStorage.removeItem(k);
     +    }
     +  } catch { /* private mode */ }
        memory = null;
        memoryAddr = '';
     ```
  3. **Recommendation for `stakeLinkIntent.ts`:** Migrate pairing links to URL fragments (`#stake_link=<token>`) while keeping `?stake_link=` as a temporary read fallback so the JWT is never transmitted in HTTP request URLs.

---

### [FE-09] Low — `safeRichHTML` Drop-List Hardening, Prototype-Chain Lookup in `Base.astro`, and `HUB_URL` Validation

- **Location:**
  - `src/lib/format.ts:175-213`
  - `src/layouts/Base.astro:307-312`
  - `src/lib/config.ts:51-56`
- **Root Cause:**
  1. `safeRichHTML` (`src/lib/format.ts:183-184, 198, 207`) does not include `NOSCRIPT`, `NOEMBED`, `NOFRAMES`, `XMP`, or `TITLE` in `drop` (standard mXSS defense-in-depth), allows plain `http:` image URLs, and omits `referrerpolicy="no-referrer"` on sanitized `<img>` tags. Also, its JSDoc (`line 172`) states `"never user/API data in it"`, which contradicts its actual call sites (`OrderPage.tsx:118,154`, `ProductPage.tsx:1209,1234`) that pass supplier API HTML.
  2. `src/layouts/Base.astro:310` walks `n = n[parts[pi]]` on `JSON.parse(localStorage.getItem('nimshop.dict.' + lang))` without `Object.prototype.hasOwnProperty.call`.
  3. `src/lib/config.ts:55` merges `window.APP_CONFIG` via `Object.assign` without validating that `HUB_URL` uses `https:`.
- **Impact:** Defense-in-depth gaps against mXSS edge cases, referrer leakage from supplier images, and prototype-chain traversal.
- **Exact Patch:**
  ```diff
  --- a/src/lib/format.ts
  +++ b/src/lib/format.ts
  @@ -181,7 +181,8 @@ export function safeRichHTML(html: unknown): string {
         'BLOCKQUOTE', 'CODE', 'PRE', 'HR', 'TABLE', 'THEAD', 'TBODY', 'TFOOT', 'TR', 'TH',
         'TD', 'DL', 'DT', 'DD', 'A', 'IMG']);
       const drop = new Set(['SCRIPT', 'STYLE', 'IFRAME', 'OBJECT', 'EMBED', 'SVG', 'MATH',
  -      'TEMPLATE', 'FORM', 'INPUT', 'BUTTON', 'TEXTAREA', 'SELECT', 'LINK', 'META', 'BASE']);
  +      'TEMPLATE', 'NOSCRIPT', 'NOEMBED', 'NOFRAMES', 'XMP', 'TITLE',
  +      'FORM', 'INPUT', 'BUTTON', 'TEXTAREA', 'SELECT', 'LINK', 'META', 'BASE']);
       const clean = (parent: Element) => {
         for (const node of Array.from(parent.children)) {
           if (drop.has(node.tagName)) { node.remove(); continue; }
  @@ -195,7 +196,9 @@ export function safeRichHTML(html: unknown): string {
               try {
                 // URL parsing also normalizes embedded tabs/newlines in a scheme.
                 const url = new URL(attr.value, typeof location === 'undefined' ? 'https://shop.nimiqbase.com' : location.href);
  -              keep = ['http:', 'https:'].includes(url.protocol) || (node.tagName === 'A' && url.protocol === 'mailto:');
  +              keep = node.tagName === 'IMG'
  +                ? url.protocol === 'https:'
  +                : ['http:', 'https:', 'mailto:'].includes(url.protocol);
               } catch { keep = false; }
             }
             if (!keep) node.removeAttribute(attr.name);
  @@ -204,7 +207,10 @@ export function safeRichHTML(html: unknown): string {
             node.setAttribute('target', '_blank');
             node.setAttribute('rel', 'noopener noreferrer nofollow');
           }
  -        if (node.tagName === 'IMG') node.setAttribute('loading', 'lazy');
  +        if (node.tagName === 'IMG') {
  +          node.setAttribute('loading', 'lazy');
  +          node.setAttribute('referrerpolicy', 'no-referrer');
  +        }
         }
       };
  ```
  ```diff
  --- a/src/layouts/Base.astro
  +++ b/src/layouts/Base.astro
  @@ -307,7 +307,10 @@
                 var resolveKey = function (key) {
                   var n = CD;
                   var parts = String(key).split('.');
  -                for (var pi = 0; pi < parts.length; pi++) n = n == null ? undefined : n[parts[pi]];
  +                for (var pi = 0; pi < parts.length; pi++) {
  +                  if (!n || typeof n !== 'object' || !Object.prototype.hasOwnProperty.call(n, parts[pi])) return null;
  +                  n = n[parts[pi]];
  +                }
                   return typeof n === 'string' ? n : null;
                 };
  ```

---

### [FE-10] Low — Dev & Preview Server Disables Host-Header Check (`allowedHosts: true`)

- **Location:** `astro.config.mjs:32, 76, 79`
- **Root Cause:** `server.allowedHosts: true`, `vite.server.allowedHosts: true`, and `vite.preview.allowedHosts: true` disable DNS rebinding checks while `package.json` binds the dev server to `--host 0.0.0.0` and attaches the `/api/*` proxy middleware (`astro.config.mjs:56`).
- **Impact:** During local development, a malicious website visited in the developer's browser could perform DNS rebinding against the local Astro dev server and reach the proxied local backend API. Does not affect the static Cloudflare Pages production deployment.
- **Exact Patch (`astro.config.mjs`):**
  ```diff
  --- a/astro.config.mjs
  +++ b/astro.config.mjs
  @@ -29,7 +29,7 @@ export default defineConfig({
     devToolbar: { enabled: false },
     server: {
       // Accept the sandbox proxy / preview host so the live preview loads.
  -    allowedHosts: true,
  +    allowedHosts: (process.env.DEV_ALLOWED_HOSTS || 'localhost,127.0.0.1,.trycloudflare.com').split(',').map((s) => s.trim()).filter(Boolean),
     },
  ```
  *(Apply the same allowlist array to `vite.server.allowedHosts` at line 76 and `vite.preview.allowedHosts` at line 79.)*

---

## Verified Controls & Negative Findings

The following attack classes were audited across `src/`, `functions/`, `public/`, and `integrations/` and confirmed to be **adequately mitigated** in the current codebase:

- **Prototype Pollution:** No recursive object merge or unsanitized bracket assignment (`obj[userKey] = ...`) on untrusted JSON/query input was found. `supplierProblems.ts` uses `Object.prototype.hasOwnProperty.call`.
- **Session Credential Storage:** Session JWTs are stored exclusively in `HttpOnly` cookies; `src/lib/session.ts` purges legacy `nimshop.jwt` from `localStorage` on load and only caches non-secret display metadata (`uid`, `address`, `expiresAt`).
- **CSRF Protection:** State-changing authenticated API calls echo the `nimshop_csrf` double-submit cookie in `X-CSRF-Token` (`src/lib/api.ts:328-334`), and `functions/api/[[path]].js:127-132` rejects cross-origin `Origin` headers on non-safe methods.
- **Build-Time Inline Script CSP:** `integrations/csp-inline-hashes.mjs` dynamically hashes all emitted inline scripts into `script-src` without `'unsafe-inline'` or `'unsafe-eval'` in production, and fails the build if `__CSP_SCRIPT_HASHES__` survives anywhere.
- **Shelf Seed Serialization:** `src/layouts/Base.astro:543` escapes `<` as `\u003c` before injecting `window.__SHELF_SEED` via `set:html`, preventing `</script>` breakout.
- **Set-Cookie Scoping & CORS Stripping:** `functions/api/[[path]].js:201-210` strips upstream `Access-Control-*` headers and `Domain=` attributes from `Set-Cookie` using `getSetCookie()`, keeping cookies host-only.
