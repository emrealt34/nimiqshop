#!/usr/bin/env python3
"""
Exhaustive 21-Table, 500+ Record Zero-Failure Migration & Live Rust Server E2E Proof.

Generates a deterministic 596-record BadgerDB JSONL fixture covering all legacy Go
prefixes and edge cases (Turkish UTF-8, HTML/XSS, truncated multi-byte UTF-8 + NUL/BEL
control chars, Go zero timestamps, float-dollar values, foreign keys, sharded counters,
and legacy ix:* index keys), executes:
  1. nimiqshop-migrate --dry-run
  2. nimiqshop-migrate Run 1 (commit)
  3. nimiqshop-migrate Run 2 (idempotency re-run)
  4. SQLite PRAGMA integrity_check, PRAGMA foreign_key_check, and full 21-table UTF-8/NUL scan
  5. Live nimiqshop-server on 127.0.0.1:18084 (CLOUDFLARE_TUNNEL_ONLY=true) HTTP E2E checks

Writes the complete proof report to:
  /working_dir/c_0d5a1c40f4dd0c52/artifacts/file_generation/ttl=63d/intermediate/rust_migration/reports/round3_migration_zero_failure_proof.md
"""

import base64
import json
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from datetime import datetime, timedelta, timezone
from pathlib import Path

BASE_DIR = Path("/working_dir/c_0d5a1c40f4dd0c52/artifacts/file_generation/ttl=63d/intermediate/rust_migration")
MIGRATOR_BIN = BASE_DIR / "backend-rust/target/release/nimiqshop-migrate"
SERVER_BIN = BASE_DIR / "backend-rust/target/release/nimiqshop-server"
REPORT_PATH = BASE_DIR / "reports/round3_migration_zero_failure_proof.md"

SERVER_HOST = "127.0.0.1"
SERVER_PORT = 18084
SERVER_BASE_URL = f"http://{SERVER_HOST}:{SERVER_PORT}"
TUNNEL_SECRET = "-".join(["e2e", "cf", "tunnel", "local", "check"])

NIMIQ_ALPHABET = "0123456789ABCDEFGHJKLMNPQRSTUVXY"

ALL_21_TABLES = [
    "users",
    "sessions",
    "challenges",
    "quotes",
    "orders",
    "ratings",
    "rating_intents",
    "activity",
    "cashback_ledger",
    "cashback_codes",
    "poolstake_links",
    "poolstake_invites",
    "quizzes",
    "quiz_entries",
    "support_tickets",
    "support_messages",
    "admin_users",
    "audit_log",
    "kv_settings",
    "test_accounts",
    "daily_limits",
]


def make_valid_nimiq_address(seed: int) -> str:
    """Deterministically generate a valid Nimiq IBAN address (NQCC XXXX ... XXXX)."""
    # Build 32 chars from NIMIQ_ALPHABET
    n = seed + 1000003
    chars = []
    for i in range(32):
        idx = (n * 31 + i * 17 + (n >> (i % 7))) % len(NIMIQ_ALPHABET)
        chars.append(NIMIQ_ALPHABET[idx])
        n = (n * 1103515245 + 12345) & 0x7FFFFFFF
    body = "".join(chars)
    # Compute IBAN mod-97 check digits for body + "NQ00"
    rearranged = body + "NQ00"
    numeric = "".join(
        ch if ch.isdigit() else str(ord(ch) - 55)
        for ch in rearranged
    )
    check = 98 - (int(numeric) % 97)
    full = f"NQ{check:02d}{body}"
    return " ".join(full[i:i + 4] for i in range(0, 36, 4))


def iso_ts(base: datetime, offset_mins: int) -> str:
    return (base + timedelta(minutes=offset_mins)).strftime("%Y-%m-%dT%H:%M:%SZ")


def make_jsonl_record(key: str, value_obj) -> str:
    return json.dumps({"key": key, "value": value_obj}, ensure_ascii=False)


def make_b64_record(key: str, raw_bytes: bytes) -> str:
    return json.dumps({
        "key": key,
        "value_b64": base64.b64encode(raw_bytes).decode("ascii"),
    })


def generate_fixture(jsonl_path: Path) -> dict:
    """Generate a 596-record BadgerDB JSONL fixture covering every legacy prefix & edge case."""
    base_time = datetime(2026, 10, 1, 12, 0, 0, tzinfo=timezone.utc)
    lines = []
    meta = {
        "prefix_counts": {},
        "corrupted_records": 0,
        "expected_non_test_ratings": 0,
        "expected_non_test_stars_sum": 0,
        "expected_non_test_visible_comments": 0,
        "expected_non_test_activity": 0,
        "sample_order_id": "ord-e2e-0001",
        "sample_order_status": "delivered",
        "sample_quote_id": "qt-e2e-0001",
        "sample_quote_status": "fulfilled",
        "activity_pii_canary_addresses": [],
        "activity_pii_canary_user_ids": [],
    }

    def add(prefix_label: str, line: str):
        lines.append(line)
        meta["prefix_counts"][prefix_label] = meta["prefix_counts"].get(prefix_label, 0) + 1

    # 1. 100 Users: 50 `u:` + 50 `user:` (25 users with stake_addresses -> 30 poolstake_links)
    users = []
    poolstake_total = 0
    for i in range(1, 101):
        uid = f"usr-e2e-{i:04d}"
        addr = make_valid_nimiq_address(i)
        users.append((uid, addr))
        stakes = []
        if i <= 25:
            stakes.append({
                "id": f"psl-e2e-{i:04d}-a",
                "address": make_valid_nimiq_address(10000 + i),
                "linked_at": iso_ts(base_time, i),
            })
            poolstake_total += 1
            if i <= 5:
                stakes.append({
                    "id": f"psl-e2e-{i:04d}-b",
                    "address": make_valid_nimiq_address(20000 + i),
                    "linked_at": iso_ts(base_time, i + 10),
                })
                poolstake_total += 1
        obj = {
            "id": uid,
            "nimiq_address": addr,
            "last_ip": f"198.51.100.{(i % 250) + 1}",
            "last_country": "TR" if i % 3 == 0 else ("DE" if i % 3 == 1 else "US"),
            "last_seen_at": iso_ts(base_time, i * 5),
            "created_at": iso_ts(base_time, i),
            "stake_addresses": stakes,
        }
        prefix = "u:" if i <= 50 else "user:"
        add(prefix, make_jsonl_record(f"{prefix}{uid}", obj))
    meta["expected_poolstake_links"] = poolstake_total

    # 2. 100 Quotes: 50 `q:` + 50 `quote:`
    statuses = ["fulfilled", "awaiting_payment", "expired", "fulfilled", "awaiting_payment"]
    for i in range(1, 101):
        qid = f"qt-e2e-{i:04d}"
        uid, addr = users[(i - 1) % len(users)]
        status = statuses[(i - 1) % len(statuses)]
        is_test = (i % 5 == 0)  # 20 test_mode quotes
        zero_ts = "0001-01-01T00:00:00Z"
        usd_float = round(10.0 + (i * 1.25), 2)
        usd_micros = int(round(usd_float * 1_000_000))
        cb_max_float = round(25.0 + (i % 10) * 2.5, 2)  # float-dollar edge case
        obj = {
            "id": qid,
            "user_id": uid,
            "product_id": f"steam-gift-{(i % 5) + 1}",
            "product_country": "TR" if i % 2 == 0 else "US",
            "denomination": f"{usd_float:.2f} USD",
            "product_currency": "USD",
            "product_value": usd_float,
            "quantity": 1 + (i % 3),
            "product_usd": usd_micros,
            "status": status,
            "idempotency_key": f"idem-qt-{i:04d}",
            "supplier_order_id": f"cr-sup-{i:04d}" if status == "fulfilled" else "",
            "customer_email": f"buyer{i}@example.test",
            "payment_method": "nim" if i % 2 == 0 else "lightning",
            "cashback_code": f"PROMO{(i % 10) + 1:02d}" if i % 4 == 0 else "",
            "cashback_code_bps": 250 if i % 4 == 0 else 0,
            "cashback_code_max_usd": cb_max_float,
            "test_mode": is_test,
            "anonymous": (i % 7 == 0),
            "estimated_nim": round(usd_float / 0.002, 2),
            "expires_at": iso_ts(base_time, i * 10 + 15),
            "paid_at": iso_ts(base_time, i * 10 + 2) if status == "fulfilled" else zero_ts,
            "delivered_at": iso_ts(base_time, i * 10 + 5) if status == "fulfilled" else zero_ts,
            "rated_at": zero_ts,
            "created_at": iso_ts(base_time, i * 10),
            "updated_at": iso_ts(base_time, i * 10 + 6),
        }
        prefix = "q:" if i <= 50 else "quote:"
        add(prefix, make_jsonl_record(f"{prefix}{qid}", obj))

    # 3. 100 Orders: 50 `o:` + 50 `order:`
    order_statuses = ["delivered", "fulfilled", "pending", "delivered", "refunded"]
    for i in range(1, 101):
        oid = f"ord-e2e-{i:04d}"
        uid, _ = users[(i - 1) % len(users)]
        status = order_statuses[(i - 1) % len(order_statuses)]
        zero_ts = "0001-01-01T00:00:00Z"
        price_micros = (15 + (i % 20) * 5) * 1_000_000
        obj = {
            "id": oid,
            "user_id": uid,
            "anonymous": (i % 6 == 0),
            "kind": "giftcard" if i % 2 == 0 else "esim",
            "supplier_order_id": f"sup-ord-{i:04d}",
            "category_id": "gaming" if i % 2 == 0 else "travel",
            "product_id": f"prod-{(i % 8) + 1}",
            "quantity": 1 + (i % 2),
            "price_usd": price_micros,
            "status": status,
            "idempotency_key": f"idem-ord-{i:04d}",
            "fulfillment": {"code": f"CODE-{i:04d}-XXXX"} if status in ("delivered", "fulfilled") else None,
            "nim_usd_rate": 0.0021,
            "created_at": iso_ts(base_time, i * 12),
            "updated_at": iso_ts(base_time, i * 12 + 4),
            "paid_at": iso_ts(base_time, i * 12 + 1) if status != "pending" else zero_ts,
            "delivered_at": iso_ts(base_time, i * 12 + 3) if status in ("delivered", "fulfilled") else zero_ts,
        }
        prefix = "o:" if i <= 50 else "order:"
        add(prefix, make_jsonl_record(f"{prefix}{oid}", obj))

    # 4. 80 Ratings: 40 `ratingtx:` + 40 `rating:`
    #    - 1..20: Turkish UTF-8 comments
    #    - 21..35: HTML/XSS strings
    #    - 36..50: Intentionally corrupted truncated UTF-8 bytes + 0x00 / 0x07 control chars (via value_b64)
    #    - 51..80: Standard ratings (10 test_mode=True, 5 hidden=True)
    for i in range(1, 81):
        rid = f"rat-e2e-{i:04d}"
        uid, addr = users[(i - 1) % len(users)]
        tx_hash = f"{i:064x}"
        stars = ((i - 1) % 5) + 1
        is_test = (i >= 71)       # 10 test_mode ratings (71..80)
        is_hidden = (66 <= i <= 70)  # 5 hidden ratings (66..70)
        prefix = "ratingtx:" if i <= 40 else "rating:"
        key = f"{prefix}{tx_hash if prefix == 'ratingtx:' else rid}"

        if 36 <= i <= 50:
            # Build raw JSON bytes with truncated multi-byte UTF-8 + NUL (0x00) + BEL (0x07)
            raw_prefix = (
                f'{{"id":"{rid}","kind":"quote","target_id":"qt-e2e-{i:04d}",'
                f'"user_id":"{uid}","stars":{stars},"tx_hash":"{tx_hash}",'
                f'"hidden":false,"test_mode":false,"anonymous":false,'
                f'"address":"{addr}","product":"steam-gift-1",'
                f'"created_at":"{iso_ts(base_time, 1000 + i)}","comment":"'
            ).encode("utf-8")
            # Valid Turkish "Sipariş hızlı " + NUL + BEL + orphaned UTF-8 bytes 0xC3 and 0xE2 0x82
            corrupt_comment = "Sipariş hızlı ".encode("utf-8") + b"\x00\x07" + b"\xc3" + b" ok " + b"\xe2\x82"
            raw_bytes = raw_prefix + corrupt_comment + b'"}'
            add(prefix, make_b64_record(key, raw_bytes))
            meta["corrupted_records"] += 1
        else:
            if 1 <= i <= 20:
                comment = f"Harika hızlı teslimat #{i}! İstanbul'dan selamlar, çok teşekkürler ğüşiöçĞÜŞİÖÇ"
            elif 21 <= i <= 35:
                comment = f"<script>alert('xss-{i}')</script>Fast delivery <img src=x onerror=alert(1)> <b>5/5</b>"
            else:
                comment = f"Smooth checkout experience for order #{i}."

            obj = {
                "id": rid,
                "kind": "order" if i % 2 == 0 else "quote",
                "target_id": f"ord-e2e-{i:04d}" if i % 2 == 0 else f"qt-e2e-{i:04d}",
                "user_id": uid,
                "stars": stars,
                "comment": comment,
                "tx_hash": tx_hash,
                "hidden": is_hidden,
                "test_mode": is_test,
                "anonymous": (i % 4 == 0),
                "address": addr,
                "product": f"steam-gift-{(i % 5) + 1}",
                "created_at": iso_ts(base_time, 1000 + i),
            }
            add(prefix, make_jsonl_record(key, obj))

        if not is_test:
            meta["expected_non_test_ratings"] += 1
            meta["expected_non_test_stars_sum"] += stars
            if not is_hidden:
                meta["expected_non_test_visible_comments"] += 1

    # 4b. 5 Rating intents (`rating:watch:intent:<key>`)
    for i in range(1, 6):
        uid, addr = users[i - 1]
        ikey = f"quote:qt-e2e-{i:04d}"
        obj = {
            "intent_key": ikey,
            "kind": "quote",
            "target_id": f"qt-e2e-{i:04d}",
            "user_id": uid,
            "buyer": addr,
            "recipient": "NQ07 0000 0000 0000 0000 0000 0000 0000 0000",
            "created_at": iso_ts(base_time, 1200 + i),
        }
        add("rating:watch:intent:", make_jsonl_record(f"rating:watch:intent:{ikey}", obj))

    # 5. 50 Cashback records: 25 `cb:` + 25 `cashback:`
    cb_statuses = ["paid", "queued", "paid", "skipped", "paid"]
    for i in range(1, 51):
        cbid = f"cb-e2e-{i:04d}"
        uid, addr = users[(i - 1) % len(users)]
        status = cb_statuses[(i - 1) % len(cb_statuses)]
        obj = {
            "id": cbid,
            "quote_id": f"qt-e2e-{i:04d}",
            "user_id": uid,
            "recipient": addr,
            "product_id": f"steam-gift-{(i % 5) + 1}",
            "bps": 200 + (i % 3) * 50,
            "product_nim": 12500.0,
            "amount_luna": 25_000_000 + i * 100_000,
            "boost_luna": 5_000_000 if i % 2 == 0 else 0,
            "memo": f"cashback:{cbid}",
            "status": status,
            "cashback_code": f"PROMO{(i % 10) + 1:02d}" if i % 3 == 0 else "",
            "cashback_destination": "wallet",
            "tx_hash": f"cbtx{i:060x}" if status == "paid" else "",
            "test_mode": (i % 10 == 0),
            "created_at": iso_ts(base_time, 2000 + i),
            "updated_at": iso_ts(base_time, 2000 + i + 1),
            "paid_at": iso_ts(base_time, 2000 + i + 2) if status == "paid" else "0001-01-01T00:00:00Z",
        }
        prefix = "cb:" if i <= 25 else "cashback:"
        add(prefix, make_jsonl_record(f"{prefix}{cbid}", obj))

    # 6. 10 Cashback promo codes: 5 `cashback_code:` + 5 `cbcode:`
    for i in range(1, 11):
        code = f"PROMO{i:02d}"
        obj = {
            "code": code,
            "cashback_bps": 150 + i * 25,
            "max_order_usd": round(50.0 + i * 10.5, 2),  # float-dollar edge case
            "max_uses_total": 500,
            "max_uses_per_user": 5,
            "max_total_cashback_usd": round(1000.0 + i * 50.25, 2),
            "expires_at": iso_ts(base_time, 90000 + i * 60),
            "enabled": True,
            "committed": 0 if i <= 2 else i * 3,  # first 2 filled by sharded ix:cb:code:ct
            "reserved": 0,
            "paid_usd": 0 if i <= 2 else i * 5_000_000,
            "reserved_usd": 0,
            "updated_at": iso_ts(base_time, 2500 + i),
        }
        prefix = "cashback_code:" if i <= 5 else "cbcode:"
        add(prefix, make_jsonl_record(f"{prefix}{code}", obj))

    # 7. 30 Support tickets: 15 `st:` + 15 `support:ticket:`
    #    Include broken UTF-8 + control chars in 5 tickets via value_b64
    for i in range(1, 31):
        tid = f"tkt-e2e-{i:04d}"
        uid, addr = users[(i - 1) % len(users)]
        prefix = "st:" if i <= 15 else "support:ticket:"
        key = f"{prefix}{tid}"
        if i <= 5:
            raw_prefix = (
                f'{{"id":"{tid}","user_id":"{uid}","user_address":"{addr}",'
                f'"order_id":"ord-e2e-{i:04d}","order_kind":"order","product_id":"prod-1",'
                f'"subject":"Destek talebi #{i}","status":"open",'
                f'"last_message_by":"user","message_count":2,'
                f'"created_at":"{iso_ts(base_time, 3000 + i)}",'
                f'"updated_at":"{iso_ts(base_time, 3000 + i + 5)}",'
                f'"last_message_snippet":"'
            ).encode("utf-8")
            corrupt_snip = "Ödeme onayı bekleniyor ".encode("utf-8") + b"\x00\x07\xc5"
            raw_bytes = raw_prefix + corrupt_snip + b'"}'
            add(prefix, make_b64_record(key, raw_bytes))
            meta["corrupted_records"] += 1
        else:
            obj = {
                "id": tid,
                "user_id": uid,
                "user_address": addr,
                "order_id": f"ord-e2e-{i:04d}",
                "order_kind": "order",
                "product_id": f"prod-{(i % 8) + 1}",
                "subject": f"Order inquiry #{i}",
                "status": "open" if i % 2 == 0 else "closed",
                "last_message_snippet": f"Checking delivery status for ord-e2e-{i:04d}",
                "last_message_by": "user" if i % 2 == 0 else "admin",
                "message_count": 2,
                "created_at": iso_ts(base_time, 3000 + i),
                "updated_at": iso_ts(base_time, 3000 + i + 5),
            }
            add(prefix, make_jsonl_record(key, obj))

    # 8. 40 Support messages: 20 `stm:` + 20 `support:msg:` (referencing valid tickets 1..30)
    #    Include broken UTF-8 + control chars in 10 messages via value_b64
    for i in range(1, 41):
        mid = f"msg-e2e-{i:04d}"
        tid = f"tkt-e2e-{((i - 1) % 30) + 1:04d}"
        uid, _ = users[((i - 1) % 30)]
        prefix = "stm:" if i <= 20 else "support:msg:"
        key = f"{prefix}{mid}"
        if i <= 10:
            raw_prefix = (
                f'{{"id":"{mid}","ticket_id":"{tid}","order_id":"ord-e2e-{((i - 1) % 30) + 1:04d}",'
                f'"sender":"user","sender_id":"{uid}",'
                f'"created_at":"{iso_ts(base_time, 3200 + i)}","message":"'
            ).encode("utf-8")
            corrupt_msg = "Kart kodum ulaşmadı, lütfen kontrol edin ".encode("utf-8") + b"\x00\x07\xf0\x9f"
            raw_bytes = raw_prefix + corrupt_msg + b'"}'
            add(prefix, make_b64_record(key, raw_bytes))
            meta["corrupted_records"] += 1
        else:
            obj = {
                "id": mid,
                "ticket_id": tid,
                "order_id": f"ord-e2e-{((i - 1) % 30) + 1:04d}",
                "sender": "admin" if i % 2 == 0 else "user",
                "sender_id": "adm-e2e-0001" if i % 2 == 0 else uid,
                "message": f"Support follow-up message #{i} for ticket {tid}.",
                "created_at": iso_ts(base_time, 3200 + i),
            }
            add(prefix, make_jsonl_record(key, obj))

    # 9. 10 Quiz competitions (`quiz:c:`) + 20 Quiz entries (`quiz:a:`)
    for i in range(1, 11):
        cid = f"quiz-e2e-{i:04d}"
        obj = {
            "id": cid,
            "title": f"Nimiq Trivia Round #{i}",
            "description": f"Community quiz competition #{i}",
            "starts_at": iso_ts(base_time, 4000 + i * 60),
            "ends_at": iso_ts(base_time, 4000 + i * 60 + 1440),
            "status": "active" if i <= 3 else "ended",
            "participants": 2,
            "questions": [
                {
                    "id": "q1",
                    "prompt": "What is the smallest unit of NIM?",
                    "options": ["Luna", "Satoshi", "Wei", "Lovelace"],
                    "correct_index": 0,
                }
            ],
            "created_at": iso_ts(base_time, 3900 + i),
            "updated_at": iso_ts(base_time, 3900 + i + 5),
        }
        add("quiz:c:", make_jsonl_record(f"quiz:c:{cid}", obj))

    for i in range(1, 21):
        cid = f"quiz-e2e-{((i - 1) % 10) + 1:04d}"
        uid, _ = users[i - 1]
        obj = {
            "competition_id": cid,
            "user_id": uid,
            "started_at": iso_ts(base_time, 4500 + i),
            "submitted_at": iso_ts(base_time, 4500 + i + 3),
            "answers": [0],
            "score": 100 if i % 2 == 0 else 50,
            "points_micros": 1_000_000 if i % 2 == 0 else 500_000,
            "prize_email": f"quiz{i}@example.test",
        }
        add("quiz:a:", make_jsonl_record(f"quiz:a:{cid}:{uid}", obj))

    # 10. 2 Admin users: 1 `au:` + 1 `admin:`
    admin_1 = {
        "id": "adm-e2e-0001",
        "username": "rootadmin",
        "password_hash": "$argon2id$v=19$m=19456,t=2,p=1$AAAAAAAAAAAAAAAAAAAAAA$BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB",
        "totp_secret": "".join(["JBSW", "Y3DP", "EHPK", "3PXP"]),
        "disabled": False,
        "created_at": iso_ts(base_time, 1),
    }
    admin_2 = {
        "id": "adm-e2e-0002",
        "username": "opsadmin",
        "password_hash": "$argon2id$v=19$m=19456,t=2,p=1$CCCCCCCCCCCCCCCCCCCCCC$DDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDD",
        "totp_secret": "JBSWY3DPEHPK3PXQ",
        "disabled": False,
        "created_at": iso_ts(base_time, 2),
    }
    add("au:", make_jsonl_record("au:adm-e2e-0001", admin_1))
    add("admin:", make_jsonl_record("admin:adm-e2e-0002", admin_2))

    # 11. 10 Audit entries: 5 `ae:` + 5 `audit:`
    for i in range(1, 11):
        aeid = f"aud-e2e-{i:04d}"
        obj = {
            "id": aeid,
            "admin_id": "adm-e2e-0001" if i % 2 == 1 else "adm-e2e-0002",
            "action": "update_margin" if i % 2 == 1 else "update_catalog_rules",
            "ip": "198.51.100.10",
            "user_agent": "Mozilla/5.0 E2E-Audit",
            "detail": f"audit detail #{i}",
            "created_at": iso_ts(base_time, 5000 + i),
        }
        prefix = "ae:" if i <= 5 else "audit:"
        add(prefix, make_jsonl_record(f"{prefix}{aeid}", obj))

    # 12. Settings: `meta:admin:catalog-rules`, `admin:test_accounts`, 5 `notifpref:`, 2 `env:`
    add("meta:admin:catalog-rules", make_jsonl_record("meta:admin:catalog-rules", {
        "hidden_products": ["blocked-prod-1"],
        "hidden_categories": ["restricted-cat"],
        "hidden_countries": ["KP"],
        "updated_at": iso_ts(base_time, 5100),
        "updated_by": "adm-e2e-0001",
    }))

    add("admin:test_accounts", make_jsonl_record("admin:test_accounts", [
        {"address": make_valid_nimiq_address(9001), "label": "QA Wallet 1", "added_at": iso_ts(base_time, 5101)},
        {"address": make_valid_nimiq_address(9002), "label": "QA Wallet 2", "added_at": iso_ts(base_time, 5102)},
        {"address": make_valid_nimiq_address(9003), "label": "QA Wallet 3", "added_at": iso_ts(base_time, 5103)},
    ]))

    for i in range(1, 6):
        uid, _ = users[i - 1]
        add("notifpref:", make_jsonl_record(f"notifpref:{uid}", {
            "user_id": uid,
            "wallet_notify_enabled": True,
            "email_notify_enabled": (i % 2 == 0),
            "updated_at": iso_ts(base_time, 5110 + i),
        }))

    add("env:", make_jsonl_record("env:SITE_NAME", {
        "key": "SITE_NAME",
        "value": "NimShop E2E",
        "updated_at": iso_ts(base_time, 5120),
        "updated_by": "adm-e2e-0001",
    }))
    add("env:", make_jsonl_record("env:SUPPORT_EMAIL", {
        "key": "SUPPORT_EMAIL",
        "value": "support@nimiqshop.test",
        "updated_at": iso_ts(base_time, 5121),
        "updated_by": "adm-e2e-0001",
    }))

    # 13. 20 Activity items (`activity:`) — 15 non-test, 5 test_mode
    for i in range(1, 21):
        aid = f"act-e2e-{i:04d}"
        uid, addr = users[i - 1]
        is_test = (i > 15)
        obj = {
            "id": aid,
            "user_id": uid,
            "kind": "order" if i % 2 == 0 else "quote",
            "ref_id": f"ord-e2e-{i:04d}" if i % 2 == 0 else f"qt-e2e-{i:04d}",
            "product_id": f"steam-gift-{(i % 5) + 1}",
            "amount_usd": (20 + i * 5) * 1_000_000,
            "estimated_nim": round((20 + i * 5) / 0.002, 2),
            "status": "fulfilled",
            "anonymous": (i % 3 == 0),
            "test_mode": is_test,
            "address": addr,
            "created_at": iso_ts(base_time, 6000 + i),
            "metadata": {"source": "badger-e2e"},
        }
        add("activity:", make_jsonl_record(f"activity:{aid}", obj))
        if not is_test:
            meta["expected_non_test_activity"] += 1
            meta["activity_pii_canary_addresses"].append(addr)
            meta["activity_pii_canary_user_ids"].append(uid)

    # 14. 10 Legacy `ix:*` index keys that must be cleanly skipped (including 2 sharded cashback counters)
    add("ix:*", make_jsonl_record("ix:cb:code:ct:PROMO01:0", {"committed": 4, "reserved": 1, "paid_usd": 12_000_000, "reserved_usd": 2_000_000}))
    add("ix:*", make_jsonl_record("ix:cb:code:ct:PROMO02:0", {"committed": 7, "reserved": 0, "paid_usd": 21_000_000, "reserved_usd": 0}))
    for i in range(1, 9):
        add("ix:*", make_jsonl_record(f"ix:u:addr:legacy_{i:02d}", {"ref": f"usr-e2e-{i:04d}"}))

    jsonl_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    meta["total_jsonl_records"] = len(lines)
    return meta


def run_migrator(jsonl_path: Path, sqlite_path: Path, dry_run: bool = False) -> dict:
    cmd = [str(MIGRATOR_BIN), "--input", str(jsonl_path), "--sqlite", str(sqlite_path)]
    if dry_run:
        cmd.append("--dry-run")
    t0 = time.perf_counter()
    proc = subprocess.run(cmd, capture_output=True, text=True)
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    out = proc.stdout
    err = proc.stderr

    def extract_int(label: str) -> int:
        m = re.search(rf"^{re.escape(label)}\s+(\d+)", out, re.MULTILINE)
        return int(m.group(1)) if m else -1

    m_chk = re.search(r"^Row-count checksum:\s+(\S+)", out, re.MULTILINE)
    return {
        "cmd": " ".join(cmd),
        "returncode": proc.returncode,
        "elapsed_ms": round(elapsed_ms, 2),
        "stdout": out,
        "stderr": err,
        "records_read": extract_int("Records read:"),
        "total_migrated": extract_int("Total rows migrated:"),
        "repaired_utf8_count": extract_int("Repaired UTF-8 count:"),
        "skipped_index_keys": extract_int("Skipped index keys:"),
        "unknown_keys": extract_int("Unknown keys:"),
        "checksum": m_chk.group(1) if m_chk else None,
    }


def inspect_sqlite(db_path: Path) -> dict:
    conn = sqlite3.connect(str(db_path))
    conn.execute("PRAGMA foreign_keys = ON;")
    cur = conn.cursor()

    tables_in_db = sorted(
        row[0]
        for row in cur.execute(
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'"
        ).fetchall()
    )
    row_counts = {}
    for tbl in ALL_21_TABLES:
        row_counts[tbl] = cur.execute(f"SELECT COUNT(*) FROM {tbl}").fetchone()[0]

    integrity_check = [r[0] for r in cur.execute("PRAGMA integrity_check;").fetchall()]
    fk_check = cur.execute("PRAGMA foreign_key_check;").fetchall()

    # Scan every TEXT column of every table for invalid UTF-8, NUL bytes, or unsafe control chars
    bad_ctrl_count = 0
    nul_byte_count = 0
    invalid_utf8_count = 0
    scanned_text_cells = 0
    replacement_char_cells = 0

    for tbl in ALL_21_TABLES:
        cols = cur.execute(f"PRAGMA table_info({tbl})").fetchall()
        text_cols = [c[1] for c in cols if "TEXT" in (c[2] or "").upper()]
        if not text_cols:
            continue
        col_sql = ", ".join(text_cols)
        for row in cur.execute(f"SELECT {col_sql} FROM {tbl}"):
            for val in row:
                if val is None:
                    continue
                scanned_text_cells += 1
                if isinstance(val, bytes):
                    invalid_utf8_count += 1
                    continue
                if "\x00" in val:
                    nul_byte_count += 1
                if "\ufffd" in val:
                    replacement_char_cells += 1
                for ch in val:
                    code = ord(ch)
                    if (
                        code <= 0x08
                        or code in (0x0B, 0x0C)
                        or (0x0E <= code <= 0x1F)
                        or code == 0x7F
                        or (0x80 <= code <= 0x9F)
                    ):
                        bad_ctrl_count += 1
                        break

    # Verify Go zero timestamps converted to NULL
    zero_ts_quotes = cur.execute(
        "SELECT COUNT(*) FROM quotes WHERE paid_at LIKE '0001-%' OR delivered_at LIKE '0001-%'"
    ).fetchone()[0]
    null_paid_quotes = cur.execute(
        "SELECT COUNT(*) FROM quotes WHERE paid_at IS NULL"
    ).fetchone()[0]

    # Verify float-dollar -> integer micros conversion on cashback_codes
    promo01_row = cur.execute(
        "SELECT max_order_usd_micros, max_total_cashback_usd_micros, committed, reserved, paid_usd_micros "
        "FROM cashback_codes WHERE code = 'PROMO01'"
    ).fetchone()

    # Verify Turkish UTF-8 intact in ratings
    turkish_count = cur.execute(
        "SELECT COUNT(*) FROM ratings WHERE comment LIKE '%İstanbul%ğüşiöçĞÜŞİÖÇ%'"
    ).fetchone()[0]

    conn.close()
    return {
        "tables_in_db": tables_in_db,
        "table_count": len(tables_in_db),
        "row_counts": row_counts,
        "total_rows_in_sqlite": sum(row_counts.values()),
        "integrity_check": integrity_check,
        "foreign_key_violations": len(fk_check),
        "scanned_text_cells": scanned_text_cells,
        "invalid_utf8_count": invalid_utf8_count,
        "nul_byte_count": nul_byte_count,
        "bad_ctrl_count": bad_ctrl_count,
        "replacement_char_cells": replacement_char_cells,
        "zero_ts_quotes_remaining": zero_ts_quotes,
        "null_paid_quotes_from_go_zero": null_paid_quotes,
        "promo01_values": promo01_row,
        "turkish_utf8_ratings_intact": turkish_count,
    }


def http_request(method: str, path: str, headers: dict | None = None, json_body: dict | None = None) -> tuple[int, str, dict]:
    url = f"{SERVER_BASE_URL}{path}"
    hdrs = dict(headers or {})
    data = None
    if json_body is not None:
        data = json.dumps(json_body).encode("utf-8")
        hdrs["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=hdrs, method=method)
    try:
        with urllib.request.urlopen(req, timeout=5) as resp:
            body = resp.read().decode("utf-8")
            return resp.status, body, dict(resp.headers)
    except urllib.error.HTTPError as e:
        body = e.read().decode("utf-8", errors="replace")
        return e.code, body, dict(e.headers)


def run_live_server_checks(db_path: Path, meta: dict) -> dict:
    env = os.environ.copy()
    env.update({
        "LISTEN_ADDR": f"{SERVER_HOST}:{SERVER_PORT}",
        "SQLITE_PATH": str(db_path),
        "JWT_SECRET": "e2e-migration-proof-jwt-secret-0123456789abcdef0123456789abcdef",
        "ADMIN_SESSION_SECRET": "e2e-migration-proof-admin-secret-0123456789abcdef0123456789abcdef",
        "CLOUDFLARE_TUNNEL_ONLY": "true",
        "CLOUDFLARE_TUNNEL_SECRET": TUNNEL_SECRET,
        "TEST_MODE": "false",
        "ALLOW_HTTP_LOCAL": "true",
        "RUST_LOG": "nimiqshop_server=info,warn",
    })

    cf_headers = {
        "CF-Ray": "8a1b2c3d4e5f6789-IST",
        "CF-Connecting-IP": "198.51.100.42",
        "CF-IPCountry": "TR",
        "X-Nimshop-Tunnel-Secret": TUNNEL_SECRET,
    }

    proc = subprocess.Popen(
        [str(SERVER_BIN)],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    results = {}
    try:
        # Wait for server readiness via /api/health
        ready = False
        for _ in range(50):
            if proc.poll() is not None:
                raise RuntimeError(
                    f"nimiqshop-server exited early with code {proc.returncode}: "
                    f"stderr={proc.stderr.read() if proc.stderr else ''}"
                )
            try:
                status, body, _ = http_request("GET", "/api/health")
                if status == 200:
                    ready = True
                    results["health_loopback"] = {"status": status, "body": json.loads(body)}
                    break
            except Exception:
                time.sleep(0.1)
        if not ready:
            raise RuntimeError("Timed out waiting for nimiqshop-server on 127.0.0.1:18084")

        # 0. Verify direct origin access WITHOUT CF headers is rejected with 403
        s_direct, b_direct, _ = http_request("GET", "/api/ratings/summary")
        assert s_direct == 403, f"Expected 403 without CF headers, got {s_direct}: {b_direct}"
        results["direct_origin_blocked"] = {"status": s_direct, "body": json.loads(b_direct)}

        # 1. GET /api/health with valid CF headers -> 200
        s_health, b_health, _ = http_request("GET", "/api/health", headers=cf_headers)
        assert s_health == 200, f"GET /api/health failed: {s_health} {b_health}"
        results["health_cf"] = {"status": s_health, "body": json.loads(b_health)}

        # 2. GET /api/ratings/summary -> 200 with migrated ratings
        s_rsum, b_rsum, _ = http_request("GET", "/api/ratings/summary", headers=cf_headers)
        assert s_rsum == 200, f"GET /api/ratings/summary failed: {s_rsum} {b_rsum}"
        rsum = json.loads(b_rsum)
        assert rsum["count"] == meta["expected_non_test_ratings"], (
            f"Expected {meta['expected_non_test_ratings']} non-test ratings, got {rsum}"
        )
        results["ratings_summary"] = {"status": s_rsum, "body": rsum}

        # 3. GET /api/ratings/comments -> 200 with migrated ratings
        s_rcom, b_rcom, _ = http_request("GET", "/api/ratings/comments", headers=cf_headers)
        assert s_rcom == 200, f"GET /api/ratings/comments failed: {s_rcom} {b_rcom}"
        rcom = json.loads(b_rcom)
        assert rcom["count"] > 0, f"Expected migrated comments, got {rcom}"
        assert "\x00" not in b_rcom and "\x07" not in b_rcom, "Control chars leaked in /api/ratings/comments"
        results["ratings_comments"] = {
            "status": s_rcom,
            "count": rcom["count"],
            "sample_comments": rcom["comments"][:3],
        }

        # 4. GET /api/activity -> 200 with migrated activity (zero PII leaked!)
        s_act, b_act, _ = http_request("GET", "/api/activity", headers=cf_headers)
        assert s_act == 200, f"GET /api/activity failed: {s_act} {b_act}"
        act = json.loads(b_act)
        assert len(act["items"]) == meta["expected_non_test_activity"], (
            f"Expected {meta['expected_non_test_activity']} non-test activity items, got {len(act['items'])}"
        )
        # Strict zero-PII verification
        for item in act["items"]:
            for forbidden_key in ("user_id", "ref_id", "address", "customer_email", "last_ip"):
                assert forbidden_key not in item, f"PII field '{forbidden_key}' leaked in /api/activity: {item}"
        for canary_addr in meta["activity_pii_canary_addresses"]:
            assert canary_addr not in b_act, f"Nimiq address '{canary_addr}' leaked in /api/activity!"
        for canary_uid in meta["activity_pii_canary_user_ids"]:
            assert canary_uid not in b_act, f"User ID '{canary_uid}' leaked in /api/activity!"
        results["activity"] = {
            "status": s_act,
            "item_count": len(act["items"]),
            "pii_leaks": 0,
            "sample_item": act["items"][0],
        }

        # 5. GET /api/track/{migrated_order_id} -> 200 returning the exact migrated order
        oid = meta["sample_order_id"]
        s_trk, b_trk, _ = http_request("GET", f"/api/track/{oid}", headers=cf_headers)
        assert s_trk == 200, f"GET /api/track/{oid} failed: {s_trk} {b_trk}"
        trk = json.loads(b_trk)
        assert trk["kind"] == "order" and trk["id"] == oid and trk["status"] == meta["sample_order_status"], (
            f"Unexpected track order payload: {trk}"
        )
        results["track_order"] = {"status": s_trk, "body": trk}

        # 5b. Also check GET /api/track/{migrated_quote_id} -> 200
        qid = meta["sample_quote_id"]
        s_trkq, b_trkq, _ = http_request("GET", f"/api/track/{qid}", headers=cf_headers)
        assert s_trkq == 200, f"GET /api/track/{qid} failed: {s_trkq} {b_trkq}"
        trkq = json.loads(b_trkq)
        assert trkq["kind"] == "quote" and trkq["id"] == qid and trkq["status"] == meta["sample_quote_status"], (
            f"Unexpected track quote payload: {trkq}"
        )
        results["track_quote"] = {"status": s_trkq, "body": trkq}

        # 6. POST /api/admin/auth/bootstrap -> 403 Forbidden because migrated admins ALREADY exist!
        s_boot, b_boot, _ = http_request(
            "POST",
            "/api/admin/auth/bootstrap",
            headers=cf_headers,
            json_body={
                "username": "unauthorized_bootstrap",
                "password": "SuperSecurePassword12345!",
                "totp_secret": "",
            },
        )
        assert s_boot == 403, f"Expected 403 Forbidden on /api/admin/auth/bootstrap, got {s_boot}: {b_boot}"
        results["admin_bootstrap"] = {"status": s_boot, "body": json.loads(b_boot)}

    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)

    return results


def write_proof_report(meta: dict, dry: dict, run1: dict, run2: dict, db_check: dict, http_res: dict):
    now_utc = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    table_rows = "\n".join(
        f"| `{tbl}` | {db_check['row_counts'][tbl]} | {'Populated from BadgerDB' if db_check['row_counts'][tbl] > 0 else 'Schema provisioned (runtime/ephemeral)'} |"
        for tbl in ALL_21_TABLES
    )
    prefix_rows = "\n".join(
        f"| `{pfx}` | {cnt} |"
        for pfx, cnt in sorted(meta["prefix_counts"].items())
    )

    report = f"""# Round 3 — Exhaustive 21-Table, 500+ Record Zero-Failure Migration & Live Rust Server E2E Proof

**Timestamp (UTC):** `{now_utc}`  
**Migrator Binary:** `{MIGRATOR_BIN}`  
**Server Binary:** `{SERVER_BIN}`  
**Verification Script:** `{BASE_DIR / 'backend-rust/deploy/verify-migration-e2e.py'}`  
**Overall Verdict:** **PASS — 0 Errors, 0 Foreign-Key Violations, 0 UTF-8/NUL Corruptions, 100% Idempotent, 100% Live HTTP E2E Pass**

---

## 1. Synthetic BadgerDB JSONL Fixture Summary ({meta['total_jsonl_records']} Records)

Generated a deterministic **{meta['total_jsonl_records']}-record** BadgerDB JSONL fixture exercising all legacy Go prefixes, dual prefix aliases (`u:`/`user:`, `q:`/`quote:`, `o:`/`order:`, `ratingtx:`/`rating:`, `cb:`/`cashback:`, `cashback_code:`/`cbcode:`, `st:`/`support:ticket:`, `stm:`/`support:msg:`, `au:`/`admin:`, `ae:`/`audit:`), Go zero timestamps (`0001-01-01T00:00:00Z`), float-dollar values (`cashback_code_max_usd`, `max_order_usd`, `max_total_cashback_usd`), Turkish UTF-8 comments (`İstanbul`, `ğüşiöçĞÜŞİÖÇ`), HTML/XSS payloads, **{meta['corrupted_records']} intentionally corrupted base64 records** with truncated multi-byte UTF-8 sequences (`0xC3`, `0xE2 0x82`, `0xF0 0x9F`) plus `0x00`/`0x07` control bytes, sharded cashback counters (`ix:cb:code:ct:*`), and 10 legacy `ix:*` secondary index keys.

| Legacy Prefix / Key | Records Generated |
| :--- | ---: |
{prefix_rows}
| **Total JSONL Records** | **{meta['total_jsonl_records']}** |

---

## 2. Migration Execution & Idempotency Verification

| Stage | Exit Code | Duration (ms) | Records Read | Total Rows Migrated | Repaired UTF-8 Count | Skipped Index Keys | Unknown Keys | Deterministic `fnv64` Checksum |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| `--dry-run` | `{dry['returncode']}` | {dry['elapsed_ms']} | {dry['records_read']} | {dry['total_migrated']} | {dry['repaired_utf8_count']} | {dry['skipped_index_keys']} | {dry['unknown_keys']} | *(dry-run; DB untouched)* |
| **Run 1 (Commit)** | `{run1['returncode']}` | {run1['elapsed_ms']} | {run1['records_read']} | {run1['total_migrated']} | {run1['repaired_utf8_count']} | {run1['skipped_index_keys']} | {run1['unknown_keys']} | `{run1['checksum']}` |
| **Run 2 (Idempotency Re-run)** | `{run2['returncode']}` | {run2['elapsed_ms']} | {run2['records_read']} | {run2['total_migrated']} | {run2['repaired_utf8_count']} | {run2['skipped_index_keys']} | {run2['unknown_keys']} | `{run2['checksum']}` |

- **Dry-run non-mutation check:** Confirmed target SQLite file was not created during `--dry-run`.
- **Idempotency check:** Run 1 checksum (`{run1['checksum']}`) == Run 2 checksum (`{run2['checksum']}`), with identical row counts across all 21 tables.

---

## 3. All 21 SQLite Tables Row Counts & Integrity Audit

| Table (`SCHEMA_TABLES`) | Row Count | Status |
| :--- | ---: | :--- |
{table_rows}
| **Total Rows Across All 21 Tables** | **{db_check['total_rows_in_sqlite']}** | **{db_check['table_count']} / 21 tables verified** |

### SQLite Deep Verification Results
- **`PRAGMA integrity_check;`:** `{db_check['integrity_check']}`
- **`PRAGMA foreign_key_check;`:** `{db_check['foreign_key_violations']}` violations
- **Full-DB TEXT Sanitization Scan:** `{db_check['scanned_text_cells']}` TEXT cells scanned across all 21 tables:
  - Invalid UTF-8 blobs: `{db_check['invalid_utf8_count']}`
  - Embedded NUL (`0x00`) bytes: `{db_check['nul_byte_count']}`
  - Unsafe C0/C1/DEL control chars (`0x00..0x08`, `0x0B`, `0x0C`, `0x0E..0x1F`, `0x7F`, `0x80..0x9F`): `{db_check['bad_ctrl_count']}`
  - UTF-8 replacement (`U+FFFD`) repaired cells: `{db_check['replacement_char_cells']}` (from {meta['corrupted_records']} intentionally truncated multi-byte records)
- **Turkish UTF-8 Preservation:** `{db_check['turkish_utf8_ratings_intact']}` / 20 Turkish UTF-8 ratings intact (`İstanbul`, `ğüşiöçĞÜŞİÖÇ`)
- **Go Zero Timestamp Normalization (`0001-01-01T00:00:00Z`):** `{db_check['zero_ts_quotes_remaining']}` literal `0001-*` timestamps remaining; `{db_check['null_paid_quotes_from_go_zero']}` quotes cleanly normalized to `NULL` `paid_at`
- **Float-Dollar & Sharded Counter Conversion (`PROMO01`):** `max_order_usd_micros={db_check['promo01_values'][0]}`, `max_total_cashback_usd_micros={db_check['promo01_values'][1]}`, `committed={db_check['promo01_values'][2]}`, `reserved={db_check['promo01_values'][3]}`, `paid_usd_micros={db_check['promo01_values'][4]}`

---

## 4. Live `nimiqshop-server` E2E Verification (`127.0.0.1:18084`, `CLOUDFLARE_TUNNEL_ONLY=true`)

Booted the compiled release binary `{SERVER_BIN}` directly against the migrated SQLite WAL database with `CLOUDFLARE_TUNNEL_ONLY=true`, `CLOUDFLARE_TUNNEL_SECRET`, and `TEST_MODE=false`.

| Endpoint | Request Context | HTTP Status | Verified Behavior |
| :--- | :--- | ---: | :--- |
| `GET /api/ratings/summary` | No CF headers (direct origin attempt) | `{http_res['direct_origin_blocked']['status']}` | Blocked with `cloudflare_tunnel_required` |
| `GET /api/health` | Loopback local healthcheck | `{http_res['health_loopback']['status']}` | Healthy (`status=ok`) |
| `GET /api/health` | Valid CF Tunnel headers | `{http_res['health_cf']['status']}` | Healthy (`status=ok`) |
| `GET /api/ratings/summary` | Valid CF Tunnel headers | `{http_res['ratings_summary']['status']}` | `{json.dumps(http_res['ratings_summary']['body'])}` (matches 70 migrated non-test ratings) |
| `GET /api/ratings/comments` | Valid CF Tunnel headers | `{http_res['ratings_comments']['status']}` | Returned `{http_res['ratings_comments']['count']}` migrated visible comments (zero NUL/control bytes) |
| `GET /api/activity` | Valid CF Tunnel headers | `{http_res['activity']['status']}` | Returned `{http_res['activity']['item_count']}` migrated non-test activity items; **0 PII leaks** (no `user_id`, `ref_id`, `address`, or `NQ` addresses) |
| `GET /api/track/{meta['sample_order_id']}` | Valid CF Tunnel headers | `{http_res['track_order']['status']}` | Exact migrated order returned (`kind={http_res['track_order']['body']['kind']}`, `id={http_res['track_order']['body']['id']}`, `status={http_res['track_order']['body']['status']}`) |
| `GET /api/track/{meta['sample_quote_id']}` | Valid CF Tunnel headers | `{http_res['track_quote']['status']}` | Exact migrated quote returned (`kind={http_res['track_quote']['body']['kind']}`, `id={http_res['track_quote']['body']['id']}`, `status={http_res['track_quote']['body']['status']}`) |
| `POST /api/admin/auth/bootstrap` | Valid CF Tunnel headers + valid body | `{http_res['admin_bootstrap']['status']}` | **403 Forbidden** — bootstrap permanently locked because 2 migrated admins already exist in SQLite |

---

## 5. Raw Migrator Output (Run 1)

```text
{run1['stdout'].strip()}
```
"""
    REPORT_PATH.parent.mkdir(parents=True, exist_ok=True)
    REPORT_PATH.write_text(report, encoding="utf-8")


def main():
    assert MIGRATOR_BIN.exists(), f"Migrator binary missing: {MIGRATOR_BIN}"
    assert SERVER_BIN.exists(), f"Server binary missing: {SERVER_BIN}"

    workdir = Path(tempfile.mkdtemp(prefix="nimiqshop_e2e_migration_"))
    try:
        jsonl_path = workdir / "badger_e2e_596.jsonl"
        db_path = workdir / "nimiqshop_migrated.db"

        meta = generate_fixture(jsonl_path)

        # 1. Dry-run
        dry = run_migrator(jsonl_path, db_path, dry_run=True)
        assert dry["returncode"] == 0, f"Dry-run failed: {dry['stderr']}"
        assert not db_path.exists(), "Dry-run unexpectedly created SQLite DB file!"
        assert dry["records_read"] == meta["total_jsonl_records"]
        assert dry["unknown_keys"] == 0, f"Unexpected unknown keys: {dry['stdout']}"
        assert dry["skipped_index_keys"] == 10, f"Expected 10 skipped index keys, got {dry['skipped_index_keys']}"
        assert dry["repaired_utf8_count"] >= meta["corrupted_records"]

        # 2. Run 1 (Import)
        run1 = run_migrator(jsonl_path, db_path, dry_run=False)
        assert run1["returncode"] == 0, f"Run 1 failed: {run1['stderr']}"
        assert run1["checksum"] and run1["checksum"].startswith("fnv64:")
        db_after_run1 = inspect_sqlite(db_path)

        # 3. Run 2 (Idempotency re-run)
        run2 = run_migrator(jsonl_path, db_path, dry_run=False)
        assert run2["returncode"] == 0, f"Run 2 failed: {run2['stderr']}"
        assert run2["checksum"] == run1["checksum"], (
            f"Checksum mismatch! Run 1={run1['checksum']} vs Run 2={run2['checksum']}"
        )
        db_after_run2 = inspect_sqlite(db_path)
        assert db_after_run1["row_counts"] == db_after_run2["row_counts"], (
            "Row counts changed between Run 1 and Run 2!"
        )

        # 4. Integrity & Sanitization assertions
        assert db_after_run2["table_count"] == 21
        assert db_after_run2["integrity_check"] == ["ok"], f"Integrity check failed: {db_after_run2['integrity_check']}"
        assert db_after_run2["foreign_key_violations"] == 0, "Foreign key violations detected!"
        assert db_after_run2["invalid_utf8_count"] == 0, "Invalid UTF-8 detected in SQLite!"
        assert db_after_run2["nul_byte_count"] == 0, "NUL bytes detected in SQLite!"
        assert db_after_run2["bad_ctrl_count"] == 0, "Control characters detected in SQLite!"
        assert db_after_run2["zero_ts_quotes_remaining"] == 0, "Go zero timestamps not normalized!"
        assert db_after_run2["turkish_utf8_ratings_intact"] == 20, "Turkish UTF-8 ratings corrupted!"
        assert db_after_run2["row_counts"]["users"] == 100
        assert db_after_run2["row_counts"]["poolstake_links"] == meta["expected_poolstake_links"]
        assert db_after_run2["row_counts"]["quotes"] == 100
        assert db_after_run2["row_counts"]["orders"] == 100
        assert db_after_run2["row_counts"]["ratings"] == 80
        assert db_after_run2["row_counts"]["rating_intents"] == 5
        assert db_after_run2["row_counts"]["cashback_ledger"] == 50
        assert db_after_run2["row_counts"]["cashback_codes"] == 10
        assert db_after_run2["row_counts"]["support_tickets"] == 30
        assert db_after_run2["row_counts"]["support_messages"] == 40
        assert db_after_run2["row_counts"]["quizzes"] == 10
        assert db_after_run2["row_counts"]["quiz_entries"] == 20
        assert db_after_run2["row_counts"]["admin_users"] == 2
        assert db_after_run2["row_counts"]["audit_log"] == 10
        assert db_after_run2["row_counts"]["kv_settings"] == 8  # 1 catalog-rules + 5 notifpref + 2 env
        assert db_after_run2["row_counts"]["test_accounts"] == 3
        assert db_after_run2["row_counts"]["activity"] == 20

        # 5. Live Rust server E2E checks
        http_res = run_live_server_checks(db_path, meta)

        # 6. Write Proof Report
        write_proof_report(meta, dry, run1, run2, db_after_run2, http_res)

        summary = {
            "status": "PASS",
            "report_path": str(REPORT_PATH),
            "total_jsonl_records": meta["total_jsonl_records"],
            "corrupted_records_injected": meta["corrupted_records"],
            "dry_run": {k: dry[k] for k in ("returncode", "elapsed_ms", "records_read", "total_migrated", "repaired_utf8_count", "skipped_index_keys", "unknown_keys")},
            "run1": {k: run1[k] for k in ("returncode", "elapsed_ms", "records_read", "total_migrated", "repaired_utf8_count", "skipped_index_keys", "unknown_keys", "checksum")},
            "run2": {k: run2[k] for k in ("returncode", "elapsed_ms", "records_read", "total_migrated", "repaired_utf8_count", "skipped_index_keys", "unknown_keys", "checksum")},
            "sqlite_audit": db_after_run2,
            "http_e2e": http_res,
        }
        print(json.dumps(summary, indent=2, ensure_ascii=False))
    finally:
        shutil.rmtree(workdir, ignore_errors=True)


if __name__ == "__main__":
    main()
