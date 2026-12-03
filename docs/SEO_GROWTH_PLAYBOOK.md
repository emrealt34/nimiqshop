# NimShop Executive SEO & Growth Playbook

**Canonical Production Origin:** `https://shop.nimiqbase.com`  
**Stack:** Astro 7 (Static Site Generation) + React 19 Islands on Cloudflare Pages  
**Core Offering:** Gift cards, mobile top-ups, and eSIMs paid directly with NIM via Nimiq Pay & CryptoRefills  
**Supported Locales (6):** English (`en`), Spanish (`es`), German (`de`), French (`fr`), Portuguese (`pt`), Turkish (`tr`)

---

## 1. Technical SEO Architecture

NimShop is deployed as a pure static site (`output: 'static'` in `astro.config.mjs`) behind Cloudflare Pages. Every public route ships pre-rendered HTML with deterministic metadata, hardened security headers, and strict crawl-budget controls.

### 1.1 Route Indexability & Crawl-Budget Governance

| Route Pattern | Indexability | Enforcement Mechanism | Rationale |
| :--- | :--- | :--- | :--- |
| `/`, `/product`, `/activity`, `/cashback`, `/leaderboard`, `/quiz`, `/support`, `/status` | **Index, Follow** | Canonical `<link rel="canonical">` + `public/sitemap.xml` | Core commercial, trust, community, and discovery landing pages |
| `/admin*` | **Noindex, Nofollow** | HTTP `X-Robots-Tag: noindex, nofollow` (`public/_headers`) | Internal operator console |
| `/orders*`, `/order*`, `/track*` | **Noindex, Nofollow** | HTTP `X-Robots-Tag: noindex, nofollow` (`public/_headers`) + `robots.txt` | User-specific transactional receipts and order lookup flows |
| `/cart*`, `/profile*` | **Noindex, Nofollow** | HTTP `X-Robots-Tag: noindex, nofollow` (`public/_headers`) | Ephemeral session state and wallet-linked account views |
| `/api/*` | **Noindex, Nofollow** | HTTP `X-Robots-Tag: noindex, nofollow` (`public/_headers`) + `robots.txt` | JSON backend proxy endpoints |

### 1.2 PWA & Mobile Discovery Signals (`public/manifest.webmanifest`)

A standards-compliant Web App Manifest is served at `/manifest.webmanifest` with `Content-Type: application/manifest+json; charset=utf-8`:

- **Identity:** `name: "NimShop"`, `short_name: "NimShop"`, `id: "/"`, `start_url: "/"`, `scope: "/"`
- **App Experience:** `display: "standalone"`, `theme_color: "#C94A29"`, `background_color: "#F4ECE0"`
- **Icons:** 64×64 (`/img/icon-64.png`), 180×180 (`/img/apple-touch-icon.png`), and 512×512 (`/img/icon-512.png` declared for both `any` and `maskable` purposes)
- **Categories:** `shopping`, `finance`

### 1.3 Security & Trust Headers (`public/_headers`)

All responses inherit strict transport and framing protections without blocking crawlers or social scrapers:

- `Strict-Transport-Security: max-age=63072000; includeSubDomains; preload`
- `Content-Security-Policy` with build-time SHA-256 inline script hashes (`integrations/csp-inline-hashes.mjs`) and zero `unsafe-eval` in production
- `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: strict-origin-when-cross-origin`, `Permissions-Policy`, `Cross-Origin-Opener-Policy`, `Cross-Origin-Resource-Policy`

---

## 2. Core Web Vitals (CWV) & Caching Strategy

Target thresholds aligned with Google Search's "Good" CWV band (75th percentile field data): **LCP ≤ 2.5s**, **CLS ≤ 0.1**, **INP ≤ 200ms**.

### 2.1 Largest Contentful Paint (LCP) Optimizations

1. **Zero Render-Blocking Stylesheets:** `astro.config.mjs` sets `build.inlineStylesheets: 'always'` alongside `integrations/critical-css.mjs`, eliminating an external CSS round trip (~490 ms saved on 4G mobile).
2. **Build-Time Shelf Seed (`window.__SHELF_SEED`):** The homepage embeds a pre-flattened snapshot of up to 48 brands per category (gift cards, mobile recharge, eSIM) directly into the initial HTML so above-the-fold cards paint on the first frame.
3. **High-Priority Asset & Data Preloads:**

   - Brand hero hexagon (`/img/nimiq-hexagon.png?v=40`) and both WOFF2 webfonts (`fraunces-900.woff2`, `nunito-var.woff2`) are preloaded in `<head>`.
   - Active country catalog JSON, FX rates (`/data/market/fx.json`), and NIM rate (`/data/market/nim-rate.json`) are preloaded with `fetchpriority="high"` during HTML parse.
   - `preconnect` and `dns-prefetch` warm the TLS handshake to `https://cdn.cryptorefills.com`.
4. **Deferred Non-Critical Scripts:** `/config.js` loads with `defer fetchpriority="low"`, and the Nimiq Hub SDK is lazy-loaded on idle via `src/lib/vendorLoad.ts` rather than blocking initial render.

### 2.2 Cumulative Layout Shift (CLS) Optimizations

1. **`font-display: swap` Across All `@font-face` Rules (`src/styles/fonts.css`):** Eliminates Flash of Invisible Text (FOIT) on cold mobile loads so text paints immediately.
2. **Hand-Subsetted WOFF2 Fonts:** `NunitoLocal` (variable 200–1000, 43.2 KB) and `FrauncesLocal` (weight 700–900, 21.8 KB) cover Latin, Latin-1, and all 6 locale character sets (including Turkish `İ ı Ş ş Ğ ğ` and French ligatures), enforced in CI via `npm run check:fonts`.
3. **Platform-Specific Metric-Matched Fallbacks:** Seven tuned fallback `@font-face` declarations (`Nunito Fallback`, `Nunito Fallback DejaVu`, `Nunito Fallback Roboto`, `Nunito Fallback Noto`, `Fraunces Fallback`, `Fraunces Fallback Noto`, `Fraunces Fallback DejaVu`) match webfont vertical metrics (`ascent-override`, `descent-override`, `line-gap-override: 0%`) and measured character advance ratios (`size-adjust`), reducing throttled mobile CLS from `0.055–0.092` down to `~0.005`.
4. **SSR Islands & Market Hold:** All React islands render server-side (`client:load`), preventing footer jumps. When a visitor's saved country differs from the build seed, `data-market-hold` preserves the grid's `min-height: 62vh` container until the target catalog commits.

### 2.3 Edge & Browser Caching Policy (`public/_headers`)

| Path Pattern | `Cache-Control` Policy | Purpose |
| :--- | :--- | :--- |
| `/_assets/*`, `/vendor/*` | `public, max-age=31536000, immutable` | Content-hashed JS/CSS bundles; zero revalidation on repeat visits |
| `/fonts/*` | `public, max-age=31536000, immutable` | Vendored subsetted WOFF2 fonts |
| `/img/*` | `public, max-age=31536000, immutable` | Versioned static artwork (`?v=` cache-busting convention) |
| `/manifest.webmanifest` | `public, max-age=86400, stale-while-revalidate=3600` | Fast PWA manifest loads with 24h refresh |
| `/sitemap.xml`, `/robots.txt` | `public, max-age=3600, stale-while-revalidate=86400` | Hourly freshness for search crawlers with edge resilience |
| `/fallback-catalog/*` | `public, max-age=86400, stale-while-revalidate=3600` | Build-time offline fallback catalog |
| `/data/catalog/*`, `/data/market/*` | `public, max-age=0, must-revalidate` | Hourly updated brand availability, FX, and NIM pricing |
| `/*.html`, `/config.js` | `no-store, no-cache, must-revalidate` (+ `CDN-Cache-Control: no-store`) | Guarantees visitors always receive current asset hashes and API config |

### 2.4 Automated Performance & Layout Regression Gates

- **Lighthouse CI (`.lighthouserc.json`):** Audits `/`, `/404.html`, `/activity/`, `/admin/`, and `/cart/` against `accessibility ≥ 0.90` (blocking), `seo ≥ 0.85`, `best-practices ≥ 0.85`, `performance ≥ 0.75`, and total transfer budget `≤ 4 MB`.
- **Playwright Layout Stability (`tests/e2e/layout-stability.spec.ts`):** Blocks WOFF2 loads to verify fallback font line-wrapping parity against the real webfonts.

---

## 3. Multilingual `hreflang` Strategy (6 Languages)

NimShop ships full UI and metadata translations in **6 languages**:

| Language | ISO 639-1 (`hreflang`) | Locale File | Primary Target Markets |
| :--- | :--- | :--- | :--- |
| English (Default) | `en` / `x-default` | `src/i18n/locales/en.ts` | Global, US, UK, CA, AU |
| Spanish | `es` | `src/i18n/locales/es.ts` | ES, MX, CO, AR, LATAM |
| German | `de` | `src/i18n/locales/de.ts` | DE, AT, CH |
| French | `fr` | `src/i18n/locales/fr.ts` | FR, BE, CH, CA |
| Portuguese | `pt` | `src/i18n/locales/pt.ts` | BR, PT |
| Turkish | `tr` | `src/i18n/locales/tr.ts` | TR |

### 3.1 Current Runtime Localization Pipeline

- Synchronous pre-paint `<script is:inline>` resolves language without IP geolocation: `?lang=` → explicit user pick (`nimshop.lang.user`) → `window.nimiqPay.language` → cookie `nimshop-lang` → `localStorage.nimshop.lang` → `navigator.language` → `en`.
- `integrations/dict-preload-map.mjs` injects a `<link rel="modulepreload">` for the visitor's dictionary chunk before React hydrates, minimizing translation latency.

### 3.2 `hreflang` Architecture & Search Indexing Standards

1. **Bidirectional Alternate Links:** Every indexable page should emit self-referencing and reciprocal `<link rel="alternate" hreflang="...">` tags for all 6 languages plus `x-default` pointing to the canonical English URL:

   - `hreflang="en"` → `https://shop.nimiqbase.com/<path>`
   - `hreflang="es"` → `https://shop.nimiqbase.com/<path>?lang=es` (Phase 1) / `/es/<path>` (Phase 2)
   - `hreflang="de"` → `https://shop.nimiqbase.com/<path>?lang=de` (Phase 1) / `/de/<path>` (Phase 2)
   - `hreflang="fr"` → `https://shop.nimiqbase.com/<path>?lang=fr` (Phase 1) / `/fr/<path>` (Phase 2)
   - `hreflang="pt"` → `https://shop.nimiqbase.com/<path>?lang=pt` (Phase 1) / `/pt/<path>` (Phase 2)
   - `hreflang="tr"` → `https://shop.nimiqbase.com/<path>?lang=tr` (Phase 1) / `/tr/<path>` (Phase 2)
   - `hreflang="x-default"` → `https://shop.nimiqbase.com/<path>`
2. **Phase 2 Growth Upgrade (Pre-Rendered Locale Subdirectories):** Because Googlebot crawls predominantly with `Accept-Language: en` and does not click UI language switchers, migrating from `?lang=` client hydration to Astro i18n static subdirectories (`/es/`, `/de/`, `/fr/`, `/pt/`, `/tr/`) with server-rendered localized `<title>`, `<meta name="description">`, `<h1>`, and `xhtml:link` sitemap annotations unlocks non-English organic rankings (especially high-intent queries like *"NIM hediye kartı"*, *"Krypto Gutscheine kaufen"*, *"tarjetas de regalo cripto"*).

---

## 4. Structured Data (JSON-LD) Rich-Snippet Targets

Implementing clean Schema.org JSON-LD graphs maximizes SERP real estate, click-through rate (CTR), and AI answer-engine citations.

| Schema Type | Target Route(s) | Rich-Snippet / Knowledge Graph Goal | Key Required Properties |
| :--- | :--- | :--- | :--- |
| `Organization` | All public pages (or `/`) | Brand Knowledge Panel & logo association | `name`, `url`, `logo` (`/img/icon-512.png`), `sameAs` (`https://github.com/emrealt34/nimiqshop`) |
| `WebSite` + `SearchAction` | `/` | Branded sitelinks search box & site name | `name: "NimShop"`, `url`, `potentialAction` targeting catalog search |
| `OnlineStore` / `Store` | `/` | Crypto e-commerce entity disambiguation | `name`, `description`, `currenciesAccepted: "NIM"`, `paymentAccepted: "Nimiq Pay, Cryptocurrency"` |
| `Product` + `Offer` | `/product` | Product rich results (price, availability, currency) | `name`, `image`, `brand`, `offers` (`priceCurrency`, `availability`, `url`), optional `aggregateRating` |
| `BreadcrumbList` | `/product`, `/activity`, `/cashback`, `/leaderboard`, `/quiz`, `/support`, `/status` | Hierarchical SERP breadcrumb trail | `itemListElement` with sequential `position`, `name`, `item` |
| `FAQPage` | `/support`, `/cashback` | Expandable FAQ snippets & AI Overview sourcing | `mainEntity` array of `Question` + `acceptedAnswer` (`Answer`) |

**Validation Rule:** Every JSON-LD block must accurately mirror visible on-page copy (no hidden or promotional-only markup) and pass Google's Rich Results Test and Schema.org Validator with zero errors.

---

## 5. Post-Deploy Checklist: Google Search Console & Bing Webmaster Tools

Execute this checklist immediately after deploying to `https://shop.nimiqbase.com` and re-audit quarterly.

### 5.1 Google Search Console (GSC)

- [ ] **Domain Property Verification:** Verify `sc-domain:shop.nimiqbase.com` (or parent `nimiqbase.com`) via DNS TXT record in Cloudflare DNS.
- [ ] **Submit Sitemap:** Submit `https://shop.nimiqbase.com/sitemap.xml` under *Indexing → Sitemaps* and confirm HTTP 200 and zero XML parse errors.
- [ ] **Validate `robots.txt`:** Use the GSC `robots.txt` report (*Settings → Crawling → robots.txt*) to confirm `/api/` and `/track?` are disallowed while `/`, `/_assets/`, `/img/`, and `/fonts/` remain crawlable.
- [ ] **Verify `X-Robots-Tag` Headers:** Run `curl -I` against `/admin`, `/orders`, `/order`, `/cart`, `/profile`, `/track`, and `/api/health` to confirm `X-Robots-Tag: noindex, nofollow` is returned in HTTP headers.
- [ ] **URL Inspection & Live Render Test:** Inspect `/`, `/support`, `/cashback`, `/activity`, and a sample `/product` URL; verify Googlebot renders the shelf seed, canonical URL matches `https://shop.nimiqbase.com/...`, and zero blocked resources appear in the screenshot/HTML.
- [ ] **Rich Results & Structured Data:** Test live URLs in [Google Rich Results Test](https://search.google.com/test/rich-results) and monitor *Enhancements* reports for `Product`, `BreadcrumbList`, and `FAQPage` validity.
- [ ] **Core Web Vitals Monitoring:** Track *Experience → Core Web Vitals* (Mobile & Desktop) once 28-day CrUX field data populates; confirm ≥ 90% "Good" URLs for LCP, CLS, and INP.
- [ ] **PWA Manifest Check:** Confirm `https://shop.nimiqbase.com/manifest.webmanifest` returns HTTP 200 with `Content-Type: application/manifest+json; charset=utf-8` and passes Chrome DevTools *Application → Manifest* with zero warnings.

### 5.2 Bing Webmaster Tools & IndexNow

- [ ] **Import or Verify Site:** Import the verified GSC property directly into Bing Webmaster Tools (or verify via DNS CNAME/TXT).
- [ ] **Submit Sitemap:** Submit `https://shop.nimiqbase.com/sitemap.xml` under *Sitemaps*.
- [ ] **Enable IndexNow (Recommended):** Deploy an IndexNow key file in `public/` and trigger IndexNow pings from CI/CD after catalog or page deployments for near-instant indexing across Bing, DuckDuckGo, and Yandex.
- [ ] **Run Bing Site Scan & URL Inspection:** Audit for broken canonicals, duplicate `<title>` tags, or missing `alt` attributes across all public routes.

### 5.3 Ongoing Organic Growth Cadence

1. **Monthly:** Review GSC *Performance → Search results* by country and query; identify high-impression/low-CTR brand or crypto gift-card queries and refine `<title>`/`<meta description>` copy.
2. **Per Release:** Run `npm run verify` (includes `check:fonts`, `check:i18n`, `check:config`) and Lighthouse CI before merging to protect CWV scores.
3. **Quarterly:** Audit `sitemap.xml` coverage as new high-value country/category landing pages or pre-rendered locale routes (`/es/`, `/de/`, `/fr/`, `/pt/`, `/tr/`) are added.
