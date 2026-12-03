#!/usr/bin/env node
/**
 * Generates RFC/Sitemaps-compliant public/sitemap.xml with 6-locale hreflang
 * alternates and top popular product landing pages from TR/US catalog snapshots.
 *
 * Pure Node ESM, zero external dependencies.
 *   node scripts/generate-sitemap.mjs
 */
import { existsSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = dirname(fileURLToPath(import.meta.url));
const ROOT = resolve(__dirname, '..');
const OUTPUT_PATH = join(ROOT, 'public', 'sitemap.xml');

const ORIGIN = 'https://shop.nimiqbase.com';
const LOCALES = ['en', 'es', 'de', 'fr', 'pt', 'tr'];
const MAX_PRODUCT_URLS = 50;

// Public indexable pages (excludes private/admin routes like /orders.html,
// /order.html, /cart.html, /profile.html, /track.html, /admin.html, /404.html)
const PUBLIC_PAGES = [
  { path: '/', changefreq: 'hourly', priority: '1.0' },
  { path: '/activity.html', changefreq: 'hourly', priority: '0.8' },
  { path: '/cashback.html', changefreq: 'daily', priority: '0.8' },
  { path: '/quiz.html', changefreq: 'weekly', priority: '0.7' },
  { path: '/leaderboard.html', changefreq: 'daily', priority: '0.6' },
  { path: '/support.html', changefreq: 'weekly', priority: '0.7' },
  { path: '/status.html', changefreq: 'hourly', priority: '0.5' },
];

// High-value categories prioritized when selecting top popular brands
const CATEGORY_PRIORITY = [
  'e-sim',
  'e-commerce',
  'games',
  'streaming',
  'entertainment',
  'retail',
  'food',
  'electronics',
  'travel_flights',
  'mobile_credits',
  'mobile_bundle',
  'groceries',
  'apparel_clothing',
  'home',
  'health_beauty',
  'books_learning',
  'sports_fitness',
];

function escapeXml(value) {
  return String(value)
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&apos;');
}

function isoDateOnly(raw) {
  if (raw) {
    const d = new Date(raw);
    if (!Number.isNaN(d.getTime())) {
      return d.toISOString().slice(0, 10);
    }
  }
  return new Date().toISOString().slice(0, 10);
}

function slug(value) {
  return String(value || '')
    .trim()
    .toLowerCase()
    .replace(/[\s_-]+/g, '');
}

function truthy(value) {
  return value === true || value === 1 || value === 'true' || value === '1';
}

function isExcludedBrand(row, catName) {
  if (!row || typeof row !== 'object') return true;
  if (truthy(row.is_out_of_stock)) return true;
  const family = String(row.family || row.family_name || row.brand || '').trim();
  if (!family) return true;
  const categories = [
    catName,
    row.category,
    ...(Array.isArray(row.additional_categories) ? row.additional_categories : []),
  ];
  return (
    categories.some((c) => slug(c) === 'emoney') ||
    slug(family).includes('emoney') ||
    truthy(row.is_e_money) ||
    truthy(row.kyc_required) ||
    truthy(row.requires_kyc)
  );
}

function loadCountryBrands(countryCode) {
  const filePath = join(ROOT, 'public', 'data', 'catalog', 'brands', `${countryCode}.json`);
  if (!existsSync(filePath)) {
    return { brands: [], lastmod: isoDateOnly() };
  }
  const data = JSON.parse(readFileSync(filePath, 'utf8'));
  const lastmod = isoDateOnly(data.generated_at);
  const categories = Array.isArray(data.categories) ? data.categories : [];

  // Sort categories by commercial relevance so top popular brands come first
  const sortedCategories = [...categories].sort((a, b) => {
    const ia = CATEGORY_PRIORITY.indexOf(String(a.category || ''));
    const ib = CATEGORY_PRIORITY.indexOf(String(b.category || ''));
    const ra = ia === -1 ? 999 : ia;
    const rb = ib === -1 ? 999 : ib;
    return ra - rb;
  });

  const seen = new Set();
  const brands = [];
  for (const cat of sortedCategories) {
    if (slug(cat.category) === 'emoney') continue;
    const rows = Array.isArray(cat.brands) ? cat.brands : [];
    for (const row of rows) {
      if (isExcludedBrand(row, cat.category)) continue;
      const family = String(row.family || row.family_name || row.brand || '').trim();
      const dedupeKey = family.toLowerCase();
      if (seen.has(dedupeKey)) continue;
      seen.add(dedupeKey);
      brands.push({
        family,
        country: countryCode,
        category: String(cat.category || row.category || ''),
        lastmod,
      });
    }
  }
  return { brands, lastmod };
}

function selectTopProducts(maxCount) {
  const tr = loadCountryBrands('TR').brands;
  const us = loadCountryBrands('US').brands;

  // Interleave TR and US to keep a balanced set of top high-value brands
  // across both primary markets, capped cleanly to maxCount.
  const selected = [];
  const seen = new Set();
  let ti = 0;
  let ui = 0;
  while (selected.length < maxCount && (ti < tr.length || ui < us.length)) {
    if (ti < tr.length) {
      const item = tr[ti++];
      const key = `${item.country}|${item.family.toLowerCase()}`;
      if (!seen.has(key)) {
        seen.add(key);
        selected.push(item);
      }
    }
    if (selected.length >= maxCount) break;
    if (ui < us.length) {
      const item = us[ui++];
      const key = `${item.country}|${item.family.toLowerCase()}`;
      if (!seen.has(key)) {
        seen.add(key);
        selected.push(item);
      }
    }
  }
  return selected;
}

function buildLocalizedHref(baseUrl, locale) {
  const sep = baseUrl.includes('?') ? '&' : '?';
  return `${baseUrl}${sep}lang=${locale}`;
}

function renderUrlEntry({ loc, lastmod, changefreq, priority, includeHreflang }) {
  const lines = [
    '  <url>',
    `    <loc>${escapeXml(loc)}</loc>`,
    `    <lastmod>${escapeXml(lastmod)}</lastmod>`,
    `    <changefreq>${escapeXml(changefreq)}</changefreq>`,
    `    <priority>${escapeXml(priority)}</priority>`,
  ];
  if (includeHreflang) {
    for (const locale of LOCALES) {
      const href = buildLocalizedHref(loc, locale);
      lines.push(
        `    <xhtml:link rel="alternate" hreflang="${escapeXml(locale)}" href="${escapeXml(href)}" />`
      );
    }
    lines.push(
      `    <xhtml:link rel="alternate" hreflang="x-default" href="${escapeXml(loc)}" />`
    );
  }
  lines.push('  </url>');
  return lines.join('\n');
}

function generateSitemap() {
  const today = isoDateOnly();
  const entries = [];

  for (const page of PUBLIC_PAGES) {
    const loc = `${ORIGIN}${page.path}`;
    entries.push(
      renderUrlEntry({
        loc,
        lastmod: today,
        changefreq: page.changefreq,
        priority: page.priority,
        includeHreflang: true,
      })
    );
  }

  const topProducts = selectTopProducts(MAX_PRODUCT_URLS);
  for (const prod of topProducts) {
    const loc = `${ORIGIN}/product.html?family=${encodeURIComponent(prod.family)}&country=${encodeURIComponent(prod.country)}`;
    entries.push(
      renderUrlEntry({
        loc,
        lastmod: prod.lastmod,
        changefreq: 'daily',
        priority: '0.7',
        includeHreflang: false,
      })
    );
  }

  const xml = [
    '<?xml version="1.0" encoding="UTF-8"?>',
    '<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9"',
    '        xmlns:xhtml="http://www.w3.org/1999/xhtml">',
    ...entries,
    '</urlset>',
    '',
  ].join('\n');

  writeFileSync(OUTPUT_PATH, xml, 'utf8');
  console.log(
    `✓ Generated ${OUTPUT_PATH} (${PUBLIC_PAGES.length} public pages + ${topProducts.length} product URLs = ${entries.length} total <url> entries)`
  );
}

generateSitemap();
