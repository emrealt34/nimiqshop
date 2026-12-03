#!/usr/bin/env node
/**
 * Automated SEO CI validation script (pure Node ESM, zero external deps).
 * Validates:
 *   1. public/robots.txt (sitemap directive, private routes disallowed)
 *   2. public/sitemap.xml (well-formed XML, zero private URLs, canonical HTTPS domain, hreflang)
 *   3. src/layouts/Base.astro (canonical, hreflang, OG, Twitter, robots meta, JSON-LD)
 *   4. src/pages/*.astro (all private pages have noindex={true}, all public pages have unique title & description)
 *
 *   node scripts/check-seo.mjs
 */
import { existsSync, readdirSync, readFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = dirname(fileURLToPath(import.meta.url));
const ROOT = resolve(__dirname, '..');

const CANONICAL_ORIGIN = 'https://shop.nimiqbase.com';
const EXPECTED_SITEMAP_LINE = `Sitemap: ${CANONICAL_ORIGIN}/sitemap.xml`;
const REQUIRED_LOCALES = ['en', 'es', 'de', 'fr', 'pt', 'tr'];

const REQUIRED_DISALLOW_PATHS = [
  '/api/',
  '/admin',
  '/admin.html',
  '/cart',
  '/cart.html',
  '/profile',
  '/profile.html',
  '/orders',
  '/orders.html',
  '/order',
  '/order.html',
  '/track',
  '/track.html',
  '/track?',
];

const PRIVATE_URL_PATTERNS = [
  /^\/api(\/|$)/i,
  /^\/admin(\.html)?(\?|$)/i,
  /^\/cart(\.html)?(\?|$)/i,
  /^\/profile(\.html)?(\?|$)/i,
  /^\/orders(\.html)?(\?|$)/i,
  /^\/order(\.html)?(\?|$)/i,
  /^\/track(\.html)?(\?|$)/i,
  /^\/404(\.html)?(\?|$)/i,
];

const REQUIRED_PUBLIC_SITEMAP_PATHS = [
  '/',
  '/activity.html',
  '/cashback.html',
  '/quiz.html',
  '/leaderboard.html',
  '/support.html',
  '/status.html',
];

const PRIVATE_PAGE_FILES = new Set([
  'admin.astro',
  'cart.astro',
  'order.astro',
  'orders.astro',
  'profile.astro',
  'track.astro',
  '404.astro',
]);

const VALID_CHANGEFREQ = new Set([
  'always',
  'hourly',
  'daily',
  'weekly',
  'monthly',
  'yearly',
  'never',
]);

let errors = 0;
let passed = 0;

function pass(msg) {
  passed++;
  console.log(`✓ ${msg}`);
}

function fail(msg) {
  errors++;
  console.error(`✗ ${msg}`);
}

// ---------------------------------------------------------------------------
// 1. Validate public/robots.txt
// ---------------------------------------------------------------------------
function checkRobotsTxt() {
  console.log('\n[1/4] Checking public/robots.txt');
  const filePath = join(ROOT, 'public', 'robots.txt');
  if (!existsSync(filePath)) {
    fail('public/robots.txt does not exist');
    return;
  }
  const content = readFileSync(filePath, 'utf8');
  const lines = content
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter((l) => l && !l.startsWith('#'));

  if (lines.includes('User-agent: *')) {
    pass('robots.txt declares User-agent: *');
  } else {
    fail('robots.txt is missing "User-agent: *"');
  }

  if (lines.includes('Allow: /')) {
    pass('robots.txt explicitly allows "/"');
  } else {
    fail('robots.txt is missing "Allow: /"');
  }

  if (lines.includes(EXPECTED_SITEMAP_LINE)) {
    pass(`robots.txt includes "${EXPECTED_SITEMAP_LINE}"`);
  } else {
    fail(`robots.txt is missing exact directive "${EXPECTED_SITEMAP_LINE}"`);
  }

  const disallowed = new Set(
    lines
      .filter((l) => /^Disallow:/i.test(l))
      .map((l) => l.replace(/^Disallow:\s*/i, '').trim())
  );

  const missingDisallows = REQUIRED_DISALLOW_PATHS.filter((p) => !disallowed.has(p));
  if (missingDisallows.length === 0) {
    pass(`robots.txt disallows all ${REQUIRED_DISALLOW_PATHS.length} required private routes`);
  } else {
    fail(`robots.txt is missing Disallow rules for: ${missingDisallows.join(', ')}`);
  }
}

// ---------------------------------------------------------------------------
// 2. Validate public/sitemap.xml
// ---------------------------------------------------------------------------
function checkSitemapXml() {
  console.log('\n[2/4] Checking public/sitemap.xml');
  const filePath = join(ROOT, 'public', 'sitemap.xml');
  if (!existsSync(filePath)) {
    fail('public/sitemap.xml does not exist');
    return;
  }
  const xml = readFileSync(filePath, 'utf8');

  if (/^<\?xml\s+version="1\.0"\s+encoding="UTF-8"\?>/.test(xml.trimStart())) {
    pass('sitemap.xml has valid UTF-8 XML declaration');
  } else {
    fail('sitemap.xml is missing <?xml version="1.0" encoding="UTF-8"?> declaration');
  }

  const hasSitemapNs = xml.includes('xmlns="http://www.sitemaps.org/schemas/sitemap/0.9"');
  const hasXhtmlNs = xml.includes('xmlns:xhtml="http://www.w3.org/1999/xhtml"');
  const hasClosingUrlset = /<\/urlset>\s*$/.test(xml.trimEnd());
  if (hasSitemapNs && hasXhtmlNs && hasClosingUrlset) {
    pass('sitemap.xml declares sitemaps.org + xhtml namespaces and closes </urlset>');
  } else {
    fail('sitemap.xml is missing required sitemaps/xhtml namespace or closing </urlset>');
  }

  // Check for unescaped ampersands (any & not starting a valid XML entity)
  const unescapedAmp = xml.match(/&(?!amp;|lt;|gt;|quot;|apos;|#\d+;|#x[0-9a-fA-F]+;)/g);
  if (!unescapedAmp) {
    pass('sitemap.xml has zero unescaped ampersands (&)');
  } else {
    fail(`sitemap.xml contains ${unescapedAmp.length} unescaped "&" character(s)`);
  }

  const urlBlocks = [...xml.matchAll(/<url>([\s\S]*?)<\/url>/g)];
  const openUrlCount = (xml.match(/<url>/g) || []).length;
  const closeUrlCount = (xml.match(/<\/url>/g) || []).length;
  if (openUrlCount === closeUrlCount && urlBlocks.length === openUrlCount && openUrlCount > 0) {
    pass(`sitemap.xml has ${urlBlocks.length} balanced <url> entries`);
  } else {
    fail(`sitemap.xml has unbalanced <url> tags (open=${openUrlCount}, close=${closeUrlCount})`);
  }

  const seenLocs = new Set();
  const foundPublicPaths = new Set();
  let badDomainCount = 0;
  let privateUrlCount = 0;
  let duplicateLocCount = 0;
  let badMetaCount = 0;
  let missingHreflangPages = [];

  for (const match of urlBlocks) {
    const block = match[1];
    const locMatch = block.match(/<loc>([^<]+)<\/loc>/);
    if (!locMatch) {
      fail('Found <url> block without <loc>');
      continue;
    }
    const rawLoc = locMatch[1].trim();
    const loc = rawLoc.replace(/&amp;/g, '&');

    if (!loc.startsWith(`${CANONICAL_ORIGIN}/`)) {
      badDomainCount++;
      fail(`Non-canonical URL in sitemap.xml: ${loc}`);
      continue;
    }

    if (seenLocs.has(loc)) {
      duplicateLocCount++;
      fail(`Duplicate <loc> in sitemap.xml: ${loc}`);
    }
    seenLocs.add(loc);

    let parsed;
    try {
      parsed = new URL(loc);
    } catch {
      fail(`Malformed URL in sitemap.xml: ${loc}`);
      continue;
    }

    const pathWithQuery = `${parsed.pathname}${parsed.search}`;
    if (PRIVATE_URL_PATTERNS.some((re) => re.test(pathWithQuery))) {
      privateUrlCount++;
      fail(`Private/disallowed URL leaked into sitemap.xml: ${loc}`);
    }

    if (!parsed.search) {
      foundPublicPaths.add(parsed.pathname);
    }

    // Validate <lastmod>, <changefreq>, <priority>
    const lastmodMatch = block.match(/<lastmod>([^<]+)<\/lastmod>/);
    if (!lastmodMatch || !/^\d{4}-\d{2}-\d{2}(T[\d:.+-]+Z?)?$/.test(lastmodMatch[1].trim())) {
      badMetaCount++;
      fail(`Missing or invalid <lastmod> for ${loc}`);
    }

    const freqMatch = block.match(/<changefreq>([^<]+)<\/changefreq>/);
    if (!freqMatch || !VALID_CHANGEFREQ.has(freqMatch[1].trim())) {
      badMetaCount++;
      fail(`Missing or invalid <changefreq> for ${loc}`);
    }

    const prioMatch = block.match(/<priority>([^<]+)<\/priority>/);
    const prioVal = prioMatch ? Number(prioMatch[1].trim()) : Number.NaN;
    if (!prioMatch || Number.isNaN(prioVal) || prioVal < 0 || prioVal > 1) {
      badMetaCount++;
      fail(`Missing or invalid <priority> for ${loc}`);
    }

    // Validate 6-locale hreflang alternates on core public pages
    if (REQUIRED_PUBLIC_SITEMAP_PATHS.includes(parsed.pathname) && !parsed.search) {
      const hreflangs = new Set(
        [...block.matchAll(/<xhtml:link[^>]*rel="alternate"[^>]*hreflang="([^"]+)"[^>]*href="([^"]+)"/g)].map(
          (m) => {
            if (!m[2].startsWith(`${CANONICAL_ORIGIN}/`)) {
              badDomainCount++;
              fail(`Non-canonical hreflang URL for ${loc}: ${m[2]}`);
            }
            return m[1];
          }
        )
      );
      const missingLocales = REQUIRED_LOCALES.filter((l) => !hreflangs.has(l));
      if (missingLocales.length > 0) {
        missingHreflangPages.push(`${parsed.pathname} (missing: ${missingLocales.join(',')})`);
      }
    }
  }

  if (badDomainCount === 0) pass(`All sitemap URLs use canonical origin ${CANONICAL_ORIGIN}`);
  if (privateUrlCount === 0) pass('Zero private/admin URLs in sitemap.xml');
  if (duplicateLocCount === 0) pass('Zero duplicate <loc> URLs in sitemap.xml');
  if (badMetaCount === 0) pass('All <url> entries have valid <lastmod>, <changefreq>, and <priority>');

  const missingPublic = REQUIRED_PUBLIC_SITEMAP_PATHS.filter((p) => !foundPublicPaths.has(p));
  if (missingPublic.length === 0) {
    pass(`All ${REQUIRED_PUBLIC_SITEMAP_PATHS.length} core public pages are included in sitemap.xml`);
  } else {
    fail(`sitemap.xml is missing required public page(s): ${missingPublic.join(', ')}`);
  }

  if (missingHreflangPages.length === 0) {
    pass(`All core public pages have 6-locale hreflang alternates (${REQUIRED_LOCALES.join(', ')})`);
  } else {
    fail(`Missing hreflang alternates on: ${missingHreflangPages.join('; ')}`);
  }
}

// ---------------------------------------------------------------------------
// 3. Validate src/layouts/Base.astro
// ---------------------------------------------------------------------------
function checkBaseLayout() {
  console.log('\n[3/4] Checking src/layouts/Base.astro');
  const filePath = join(ROOT, 'src', 'layouts', 'Base.astro');
  if (!existsSync(filePath)) {
    fail('src/layouts/Base.astro does not exist');
    return;
  }
  const src = readFileSync(filePath, 'utf8');

  const checks = [
    {
      label: 'canonical <link rel="canonical">',
      ok: /<link\s+[^>]*rel=["']canonical["']/.test(src),
    },
    {
      label: 'hreflang <link rel="alternate" hreflang=...>',
      ok: /rel=["']alternate["'][^>]*hreflang=|hreflang=[^>]*rel=["']alternate["']/.test(src),
    },
    {
      label: 'Open Graph meta tags (og:title, og:description, og:url, og:image, og:type)',
      ok:
        /property=["']og:title["']/.test(src) &&
        /property=["']og:description["']/.test(src) &&
        /property=["']og:url["']/.test(src) &&
        /property=["']og:image["']/.test(src) &&
        /property=["']og:type["']/.test(src),
    },
    {
      label: 'Twitter Card meta tags (twitter:card, twitter:title, twitter:description, twitter:image)',
      ok:
        /name=["']twitter:card["']/.test(src) &&
        /name=["']twitter:title["']/.test(src) &&
        /name=["']twitter:description["']/.test(src) &&
        /name=["']twitter:image["']/.test(src),
    },
    {
      label: 'robots meta tag (<meta name="robots" ...> with noindex support)',
      ok: /<meta\s+[^>]*name=["']robots["']/.test(src) && /\bnoindex\b/.test(src),
    },
    {
      label: 'JSON-LD structured data (<script type="application/ld+json">)',
      ok: /type=["']application\/ld\+json["']/.test(src),
    },
  ];

  for (const c of checks) {
    if (c.ok) pass(`Base.astro includes ${c.label}`);
    else fail(`Base.astro is missing ${c.label}`);
  }
}

// ---------------------------------------------------------------------------
// 4. Validate src/pages/*.astro
// ---------------------------------------------------------------------------
function extractBaseLayoutOpenTag(src) {
  const m = src.match(/<BaseLayout\b([\s\S]*?)>/);
  return m ? m[1] : null;
}

function extractPropString(attrs, propName) {
  // Matches prop="value", prop='value', or prop={"value"} / prop={'value'}
  const quoted = attrs.match(new RegExp(`\\b${propName}\\s*=\\s*"([^"]*)"`));
  if (quoted) return quoted[1].trim();
  const single = attrs.match(new RegExp(`\\b${propName}\\s*=\\s*'([^']*)'`));
  if (single) return single[1].trim();
  const expr = attrs.match(new RegExp(`\\b${propName}\\s*=\\s*\\{\\s*["'\`]([^"'\`]*)["'\`]\\s*\\}`));
  if (expr) return expr[1].trim();
  return null;
}

function checkPages() {
  console.log('\n[4/4] Checking src/pages/*.astro');
  const pagesDir = join(ROOT, 'src', 'pages');
  if (!existsSync(pagesDir)) {
    fail('src/pages directory does not exist');
    return;
  }

  const files = readdirSync(pagesDir)
    .filter((f) => f.endsWith('.astro'))
    .sort();

  const seenTitles = new Map();
  const seenDescriptions = new Map();

  for (const file of files) {
    const src = readFileSync(join(pagesDir, file), 'utf8');
    const isPrivate = PRIVATE_PAGE_FILES.has(file);
    const attrs = extractBaseLayoutOpenTag(src);

    // Handle pure meta-refresh redirect pages (e.g. leaderboard.astro -> /cashback)
    if (!attrs) {
      if (/http-equiv=["']refresh["']/i.test(src)) {
        pass(`${file}: redirect page (no BaseLayout)`);
        continue;
      }
      fail(`${file}: missing <BaseLayout ...> wrapper`);
      continue;
    }

    if (isPrivate) {
      if (/\bnoindex\s*=\s*\{\s*true\s*\}/.test(attrs)) {
        pass(`${file} (private): has noindex={true}`);
      } else {
        fail(`${file} (private): missing noindex={true} on <BaseLayout>`);
      }
      continue;
    }

    // Public page checks: must NOT have noindex={true}, must have unique title & description
    if (/\bnoindex\s*=\s*\{\s*true\s*\}/.test(attrs)) {
      fail(`${file} (public): unexpectedly sets noindex={true}`);
    }

    const title = extractPropString(attrs, 'title');
    const description = extractPropString(attrs, 'description');

    let pageOk = true;
    if (!title) {
      fail(`${file} (public): missing non-empty title prop on <BaseLayout>`);
      pageOk = false;
    } else if (seenTitles.has(title)) {
      fail(`${file} (public): duplicate title "${title}" (also in ${seenTitles.get(title)})`);
      pageOk = false;
    } else {
      seenTitles.set(title, file);
    }

    if (!description) {
      fail(`${file} (public): missing non-empty description prop on <BaseLayout>`);
      pageOk = false;
    } else if (seenDescriptions.has(description)) {
      fail(
        `${file} (public): duplicate description "${description}" (also in ${seenDescriptions.get(description)})`
      );
      pageOk = false;
    } else {
      seenDescriptions.set(description, file);
    }

    if (pageOk) {
      pass(`${file} (public): unique title & description`);
    }
  }
}

checkRobotsTxt();
checkSitemapXml();
checkBaseLayout();
checkPages();

console.log(`\nSEO check summary: ${passed} passed, ${errors} failed.`);
if (errors > 0) {
  process.exit(1);
}
console.log('✓ All SEO checks passed.');
