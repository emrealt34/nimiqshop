# Round 3 — Exhaustive 21-Table, 500+ Record Zero-Failure Migration & Live Rust Server E2E Proof

**Timestamp (UTC):** `2026-12-03T13:49:09Z`  
**Migrator Binary:** `/working_dir/c_0d5a1c40f4dd0c52/artifacts/file_generation/ttl=63d/intermediate/rust_migration/backend-rust/target/release/nimiqshop-migrate`  
**Server Binary:** `/working_dir/c_0d5a1c40f4dd0c52/artifacts/file_generation/ttl=63d/intermediate/rust_migration/backend-rust/target/release/nimiqshop-server`  
**Verification Script:** `/working_dir/c_0d5a1c40f4dd0c52/artifacts/file_generation/ttl=63d/intermediate/rust_migration/backend-rust/deploy/verify-migration-e2e.py`  
**Overall Verdict:** **PASS — 0 Errors, 0 Foreign-Key Violations, 0 UTF-8/NUL Corruptions, 100% Idempotent, 100% Live HTTP E2E Pass**

---

## 1. Synthetic BadgerDB JSONL Fixture Summary (596 Records)

Generated a deterministic **596-record** BadgerDB JSONL fixture exercising all legacy Go prefixes, dual prefix aliases (`u:`/`user:`, `q:`/`quote:`, `o:`/`order:`, `ratingtx:`/`rating:`, `cb:`/`cashback:`, `cashback_code:`/`cbcode:`, `st:`/`support:ticket:`, `stm:`/`support:msg:`, `au:`/`admin:`, `ae:`/`audit:`), Go zero timestamps (`0001-01-01T00:00:00Z`), float-dollar values (`cashback_code_max_usd`, `max_order_usd`, `max_total_cashback_usd`), Turkish UTF-8 comments (`İstanbul`, `ğüşiöçĞÜŞİÖÇ`), HTML/XSS payloads, **30 intentionally corrupted base64 records** with truncated multi-byte UTF-8 sequences (`0xC3`, `0xE2 0x82`, `0xF0 0x9F`) plus `0x00`/`0x07` control bytes, sharded cashback counters (`ix:cb:code:ct:*`), and 10 legacy `ix:*` secondary index keys.

| Legacy Prefix / Key | Records Generated |
| :--- | ---: |
| `activity:` | 20 |
| `admin:` | 1 |
| `admin:test_accounts` | 1 |
| `ae:` | 5 |
| `au:` | 1 |
| `audit:` | 5 |
| `cashback:` | 25 |
| `cashback_code:` | 5 |
| `cb:` | 25 |
| `cbcode:` | 5 |
| `env:` | 2 |
| `ix:*` | 10 |
| `meta:admin:catalog-rules` | 1 |
| `notifpref:` | 5 |
| `o:` | 50 |
| `order:` | 50 |
| `q:` | 50 |
| `quiz:a:` | 20 |
| `quiz:c:` | 10 |
| `quote:` | 50 |
| `rating:` | 40 |
| `rating:watch:intent:` | 5 |
| `ratingtx:` | 40 |
| `st:` | 15 |
| `stm:` | 20 |
| `support:msg:` | 20 |
| `support:ticket:` | 15 |
| `u:` | 50 |
| `user:` | 50 |
| **Total JSONL Records** | **596** |

---

## 2. Migration Execution & Idempotency Verification

| Stage | Exit Code | Duration (ms) | Records Read | Total Rows Migrated | Repaired UTF-8 Count | Skipped Index Keys | Unknown Keys | Deterministic `fnv64` Checksum |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| `--dry-run` | `0` | 8.71 | 596 | 618 | 30 | 10 | 0 | *(dry-run; DB untouched)* |
| **Run 1 (Commit)** | `0` | 22.4 | 596 | 618 | 30 | 10 | 0 | `fnv64:8232d92c9980d373` |
| **Run 2 (Idempotency Re-run)** | `0` | 18.8 | 596 | 618 | 30 | 10 | 0 | `fnv64:8232d92c9980d373` |

- **Dry-run non-mutation check:** Confirmed target SQLite file was not created during `--dry-run`.
- **Idempotency check:** Run 1 checksum (`fnv64:8232d92c9980d373`) == Run 2 checksum (`fnv64:8232d92c9980d373`), with identical row counts across all 21 tables.

---

## 3. All 21 SQLite Tables Row Counts & Integrity Audit

| Table (`SCHEMA_TABLES`) | Row Count | Status |
| :--- | ---: | :--- |
| `users` | 100 | Populated from BadgerDB |
| `sessions` | 0 | Schema provisioned (runtime/ephemeral) |
| `challenges` | 0 | Schema provisioned (runtime/ephemeral) |
| `quotes` | 100 | Populated from BadgerDB |
| `orders` | 100 | Populated from BadgerDB |
| `ratings` | 80 | Populated from BadgerDB |
| `rating_intents` | 5 | Populated from BadgerDB |
| `activity` | 20 | Populated from BadgerDB |
| `cashback_ledger` | 50 | Populated from BadgerDB |
| `cashback_codes` | 10 | Populated from BadgerDB |
| `poolstake_links` | 30 | Populated from BadgerDB |
| `poolstake_invites` | 0 | Schema provisioned (runtime/ephemeral) |
| `quizzes` | 10 | Populated from BadgerDB |
| `quiz_entries` | 20 | Populated from BadgerDB |
| `support_tickets` | 30 | Populated from BadgerDB |
| `support_messages` | 40 | Populated from BadgerDB |
| `admin_users` | 2 | Populated from BadgerDB |
| `audit_log` | 10 | Populated from BadgerDB |
| `kv_settings` | 8 | Populated from BadgerDB |
| `test_accounts` | 3 | Populated from BadgerDB |
| `daily_limits` | 0 | Schema provisioned (runtime/ephemeral) |
| **Total Rows Across All 21 Tables** | **618** | **21 / 21 tables verified** |

### SQLite Deep Verification Results
- **`PRAGMA integrity_check;`:** `['ok']`
- **`PRAGMA foreign_key_check;`:** `0` violations
- **Full-DB TEXT Sanitization Scan:** `5719` TEXT cells scanned across all 21 tables:
  - Invalid UTF-8 blobs: `0`
  - Embedded NUL (`0x00`) bytes: `0`
  - Unsafe C0/C1/DEL control chars (`0x00..0x08`, `0x0B`, `0x0C`, `0x0E..0x1F`, `0x7F`, `0x80..0x9F`): `0`
  - UTF-8 replacement (`U+FFFD`) repaired cells: `30` (from 30 intentionally truncated multi-byte records)
- **Turkish UTF-8 Preservation:** `20` / 20 Turkish UTF-8 ratings intact (`İstanbul`, `ğüşiöçĞÜŞİÖÇ`)
- **Go Zero Timestamp Normalization (`0001-01-01T00:00:00Z`):** `0` literal `0001-*` timestamps remaining; `60` quotes cleanly normalized to `NULL` `paid_at`
- **Float-Dollar & Sharded Counter Conversion (`PROMO01`):** `max_order_usd_micros=60500000`, `max_total_cashback_usd_micros=1050250000`, `committed=4`, `reserved=1`, `paid_usd_micros=12000000`

---

## 4. Live `nimiqshop-server` E2E Verification (`127.0.0.1:18084`, `CLOUDFLARE_TUNNEL_ONLY=true`)

Booted the compiled release binary `/working_dir/c_0d5a1c40f4dd0c52/artifacts/file_generation/ttl=63d/intermediate/rust_migration/backend-rust/target/release/nimiqshop-server` directly against the migrated SQLite WAL database with `CLOUDFLARE_TUNNEL_ONLY=true`, `CLOUDFLARE_TUNNEL_SECRET`, and `TEST_MODE=false`.

| Endpoint | Request Context | HTTP Status | Verified Behavior |
| :--- | :--- | ---: | :--- |
| `GET /api/ratings/summary` | No CF headers (direct origin attempt) | `403` | Blocked with `cloudflare_tunnel_required` |
| `GET /api/health` | Loopback local healthcheck | `200` | Healthy (`status=ok`) |
| `GET /api/health` | Valid CF Tunnel headers | `200` | Healthy (`status=ok`) |
| `GET /api/ratings/summary` | Valid CF Tunnel headers | `200` | `{"count": 70, "dist": [0, 14, 14, 14, 14, 14], "sum": 210}` (matches 70 migrated non-test ratings) |
| `GET /api/ratings/comments` | Valid CF Tunnel headers | `200` | Returned `50` migrated visible comments (zero NUL/control bytes) |
| `GET /api/activity` | Valid CF Tunnel headers | `200` | Returned `15` migrated non-test activity items; **0 PII leaks** (no `user_id`, `ref_id`, `address`, or `NQ` addresses) |
| `GET /api/track/ord-e2e-0001` | Valid CF Tunnel headers | `200` | Exact migrated order returned (`kind=order`, `id=ord-e2e-0001`, `status=delivered`) |
| `GET /api/track/qt-e2e-0001` | Valid CF Tunnel headers | `200` | Exact migrated quote returned (`kind=quote`, `id=qt-e2e-0001`, `status=fulfilled`) |
| `POST /api/admin/auth/bootstrap` | Valid CF Tunnel headers + valid body | `403` | **403 Forbidden** — bootstrap permanently locked because 2 migrated admins already exist in SQLite |

---

## 5. Raw Migrator Output (Run 1)

```text
=== nimiqshop BadgerDB -> SQLite Migration Report (COMMITTED) ===
Records read:         596
Total rows migrated:  618
Repaired UTF-8 count: 30
Skipped index keys:   10
Unknown keys:         0

Migrated per table:
  activity             20
  admin_users          2
  audit_log            10
  cashback_codes       10
  cashback_ledger      50
  kv_settings          8
  orders               100
  poolstake_links      30
  quiz_entries         20
  quizzes              10
  quotes               100
  rating_intents       5
  ratings              80
  support_messages     40
  support_tickets      30
  test_accounts        3
  users                100

Post-migration SQLite row-count verification:
  activity             20 rows
  admin_users          2 rows
  audit_log            10 rows
  cashback_codes       10 rows
  cashback_ledger      50 rows
  kv_settings          8 rows
  orders               100 rows
  poolstake_links      30 rows
  quiz_entries         20 rows
  quizzes              10 rows
  quotes               100 rows
  rating_intents       5 rows
  ratings              80 rows
  support_messages     40 rows
  support_tickets      30 rows
  test_accounts        3 rows
  users                100 rows
Row-count checksum:   fnv64:8232d92c9980d373
```
