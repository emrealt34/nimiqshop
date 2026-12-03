//! In-memory lowercase trigram & token inverted index for sub-millisecond catalog search.

use std::collections::{HashMap, HashSet};

use crate::models::{BrandsResponse, CatalogRules, SearchResultRow};

/// Compact indexed brand document stored in the flat arena.
#[derive(Debug, Clone)]
struct SearchDoc {
    family: String,
    family_lower: String,
    kind: String,
    category: String,
    country_code: String,
    is_out_of_stock: bool,
}

/// Per-country inverted posting lists referencing doc IDs in `SearchIndex::docs`.
#[derive(Debug, Default)]
struct CountryIndex {
    trigrams: HashMap<[u8; 3], Vec<u32>>,
    tokens: HashMap<String, Vec<u32>>,
    all_docs: Vec<u32>,
}

/// Immutable, zero-lock inverted search index attached to each `CatalogSnapshot`.
#[derive(Debug, Default)]
pub struct SearchIndex {
    docs: Vec<SearchDoc>,
    by_country: HashMap<String, CountryIndex>,
}

impl SearchIndex {
    /// Builds a fresh inverted index from all loaded country brand directories.
    pub fn build<'a>(countries: impl IntoIterator<Item = (&'a String, &'a BrandsResponse)>) -> Self {
        let mut docs = Vec::new();
        let mut by_country: HashMap<String, CountryIndex> = HashMap::new();

        for (country_key, resp) in countries {
            let cc = country_key.trim().to_ascii_uppercase();
            let entry = by_country.entry(cc.clone()).or_default();

            for cat in &resp.categories {
                for brand in &cat.brands {
                    let doc_id = docs.len() as u32;
                    let family_lower = brand.family.to_lowercase();
                    let brand_cc = if brand.country_code.is_empty() {
                        cc.clone()
                    } else {
                        brand.country_code.clone()
                    };

                    // Index unique trigrams for this document.
                    let mut seen_trigrams: HashSet<[u8; 3]> = HashSet::new();
                    for tri in extract_trigrams(&family_lower) {
                        if seen_trigrams.insert(tri) {
                            entry.trigrams.entry(tri).or_default().push(doc_id);
                        }
                    }

                    // Index alphanumeric tokens for fast exact/prefix lookups.
                    let mut seen_tokens: HashSet<&str> = HashSet::new();
                    for tok in extract_tokens(&family_lower) {
                        if seen_tokens.insert(tok) {
                            entry
                                .tokens
                                .entry(tok.to_string())
                                .or_default()
                                .push(doc_id);
                        }
                    }

                    entry.all_docs.push(doc_id);
                    docs.push(SearchDoc {
                        family: brand.family.clone(),
                        family_lower,
                        kind: cat.kind.clone(),
                        category: cat.category.clone(),
                        country_code: brand_cc,
                        is_out_of_stock: brand.is_out_of_stock,
                    });
                }
            }
        }

        // Posting lists are naturally sorted by doc_id because docs are appended monotonically.
        Self { docs, by_country }
    }

    /// Total number of indexed brand entries across all countries.
    pub fn total_docs(&self) -> usize {
        self.docs.len()
    }

    /// Searches a country's indexed brands (defaults to `"TR"` when `country` is `None` or empty),
    /// applying live `CatalogRules` and returning at most `limit` ranked `SearchResultRow` items.
    pub fn search(
        &self,
        query: &str,
        country: Option<&str>,
        rules: &CatalogRules,
        tombstoned: &HashSet<String>,
        limit: usize,
    ) -> Vec<SearchResultRow> {
        let q = query.trim().to_lowercase();
        if q.is_empty() || q.len() > 100 || limit == 0 {
            return Vec::new();
        }

        let cc = country
            .map(|c| c.trim().to_ascii_uppercase())
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| "TR".to_string());

        let Some(cidx) = self.by_country.get(&cc) else {
            return Vec::new();
        };

        let candidates: Vec<u32> = if q.len() >= 3 {
            self.candidate_ids_trigram(cidx, &q)
        } else {
            // 1-2 byte query: fast scan over the country's doc IDs (typically < 1000 items).
            cidx.all_docs.clone()
        };

        let mut scored: Vec<(u8, u32)> = Vec::new();
        for doc_id in candidates {
            let doc = &self.docs[doc_id as usize];
            if !doc.family_lower.contains(&q) {
                continue;
            }
            if rules.is_family_hidden(&doc.family)
                || rules.is_kind_banned(&doc.kind)
                || rules.is_category_banned(&doc.category)
                || !rules.country_visible(&doc.country_code)
            {
                continue;
            }
            let is_oos = doc.is_out_of_stock
                || tombstoned.contains(&format!("{}|{}", doc.family_lower, cc));
            if rules.hide_out_of_stock() && is_oos {
                continue;
            }

            let rank = if doc.family_lower == q {
                0
            } else if doc.family_lower.starts_with(&q) {
                1
            } else if extract_tokens(&doc.family_lower).any(|t| t.starts_with(&q)) {
                2
            } else {
                3
            };
            scored.push((rank, doc_id));
        }

        scored.sort_unstable_by(|a, b| {
            a.0.cmp(&b.0).then_with(|| {
                self.docs[a.1 as usize]
                    .family_lower
                    .cmp(&self.docs[b.1 as usize].family_lower)
            })
        });

        scored
            .into_iter()
            .take(limit)
            .map(|(_, id)| {
                let doc = &self.docs[id as usize];
                SearchResultRow {
                    family: doc.family.clone(),
                    kind: doc.kind.clone(),
                    category: doc.category.clone(),
                    country_code: doc.country_code.clone(),
                }
            })
            .collect()
    }

    fn candidate_ids_trigram(&self, cidx: &CountryIndex, q: &str) -> Vec<u32> {
        let mut lists: Vec<&[u32]> = Vec::new();
        for tri in extract_trigrams(q) {
            match cidx.trigrams.get(&tri) {
                Some(postings) if !postings.is_empty() => lists.push(postings.as_slice()),
                _ => return Vec::new(),
            }
        }
        if lists.is_empty() {
            return Vec::new();
        }
        // Start intersection from the shortest posting list for minimal work.
        lists.sort_unstable_by_key(|l| l.len());
        let mut acc = lists[0].to_vec();
        for list in &lists[1..] {
            acc = intersect_sorted(&acc, list);
            if acc.is_empty() {
                break;
            }
        }
        acc
    }
}

/// Extracts overlapping 3-byte windows from a lowercase UTF-8 string.
#[inline]
fn extract_trigrams(s: &str) -> impl Iterator<Item = [u8; 3]> + '_ {
    s.as_bytes().windows(3).map(|w| [w[0], w[1], w[2]])
}

/// Splits a lowercase string into non-empty alphanumeric tokens.
#[inline]
fn extract_tokens(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| !c.is_alphanumeric()).filter(|t| !t.is_empty())
}

/// Two-pointer intersection of two strictly sorted `u32` slices.
fn intersect_sorted(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len().min(b.len()));
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Equal => {
                out.push(a[i]);
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
        }
    }
    out
}
