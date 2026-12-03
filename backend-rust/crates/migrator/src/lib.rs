//! Lossless BadgerDB → SQLite WAL migration library for `nimiqshop`.
//!
//! Reads JSONL dumps exported from Go's BadgerDB (`deploy/export-badger-to-jsonl.go`),
//! repairs corrupted byte-sliced UTF-8 strings (`L-02`), and imports all domain tables
//! idempotently inside an atomic SQLite `BEGIN IMMEDIATE` transaction with post-migration
//! row-count checksum verification.

pub mod badger_dump;
pub mod importer;

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

pub use badger_dump::{
    parse_dump_line, read_badger_dump, repair_utf8_bytes, sanitize_json_value,
    strip_control_chars, BadgerRecord, DumpError, SanitizeResult,
};
pub use importer::{
    migrate_from_reader, migrate_records, MigrationError, MigrationOptions, MigrationReport,
};
use storage::Storage;

/// Convenience entry point that opens a JSONL dump file and target SQLite WAL database
/// and runs the full atomic migration + verification pass.
pub fn migrate_file(
    input_jsonl: impl AsRef<Path>,
    sqlite_path: impl AsRef<Path>,
    options: &MigrationOptions,
) -> Result<MigrationReport, MigrationError> {
    let file = File::open(input_jsonl.as_ref()).map_err(|source| DumpError::Io {
        line: 0,
        source,
    })?;
    let reader = BufReader::new(file);

    let storage = if options.dry_run {
        Storage::open_in_memory()?
    } else {
        Storage::open(sqlite_path.as_ref(), 4)?
    };

    migrate_from_reader(reader, &storage, options)
}

#[cfg(test)]
mod integration_tests {
    use std::io::Cursor;

    use base64::engine::general_purpose::STANDARD as BASE64_STD;
    use base64::Engine;
    use core_domain::{Lunas, Micros};
    use storage::Storage;
    use tempfile::tempdir;

    use super::*;

    /// Builds a realistic multi-table BadgerDB JSONL fixture covering EVERY prefix
    /// (both descriptive prefixes and exact Go `keys.go` prefixes), out-of-order FK children,
    /// known BadgerDB index keys, an unknown key, and corrupted UTF-8 bytes (`L-02`).
    fn build_full_fixture_jsonl() -> String {
        let mut lines: Vec<String> = Vec::new();

        // 1. Users (both `user:` and Go `u:` prefix, plus embedded stake_addresses)
        lines.push(r#"{"key":"user:u-1","value":{"id":"u-1","nimiq_address":"nq07 0000 0000 0000 0000 0000 0000 0000 0001","created_at":"2026-05-01T10:00:00Z","last_ip":"203.0.113.10","last_country":"TR","last_seen_at":"2026-05-02T12:30:00Z","stake_addresses":[{"address":"NQ07 0000 0000 0000 0000 0000 0000 0000 0099","linked_at":"2026-05-01T11:00:00Z"}]}}"#.to_string());
        let u2_b64 = BASE64_STD.encode(r#"{"id":"u-2","nimiq_address":"NQ07 0000 0000 0000 0000 0000 0000 0000 0002","created_at":"2026-05-01T10:05:00Z","last_seen_at":"0001-01-01T00:00:00Z"}"#);
        lines.push(format!(r#"{{"key":"u:u-2","value_b64":"{u2_b64}"}}"#));

        // 2. Quiz entry BEFORE Quiz (verifies FK dependency ordering: quiz:a sorts before quiz:c!)
        lines.push(r#"{"key":"quiz_entry:quiz-1:u-1","value":{"competition_id":"quiz-1","user_id":"u-1","started_at":"2026-06-01T12:00:00Z","answers":[0,2],"submitted_at":"2026-06-01T12:05:00Z","score":2,"points":2000000,"prize_email":"winner@example.com"}}"#.to_string());

        // 3. Support message BEFORE Support ticket (verifies FK dependency ordering!)
        // Includes corrupted UTF-8 byte-sliced Turkish string + NUL control char in value_b64 (L-02)
        let mut bad_msg_bytes = Vec::new();
        bad_msg_bytes.extend_from_slice(br#"{"id":"msg-1","ticket_id":"tkt-1","order_id":"q-1","sender":"user","sender_id":"u-1","message":"Sipari"#);
        bad_msg_bytes.extend_from_slice("ş kodu gelmedi ".as_bytes());
        bad_msg_bytes.push(0x00); // NUL control byte
        bad_msg_bytes.push(0xC3); // truncated 2-byte UTF-8 sequence from Go byte-slice
        bad_msg_bytes.extend_from_slice(br#"","created_at":"2026-06-02T09:00:00Z"}"#);
        let msg_b64 = BASE64_STD.encode(&bad_msg_bytes);
        lines.push(format!(r#"{{"key":"support:msg:msg-1","value_b64":"{msg_b64}"}}"#));

        // 4. Support ticket (with BEL control char in subject)
        lines.push(r#"{"key":"support:ticket:tkt-1","value":{"id":"tkt-1","user_id":"u-1","user_address":"NQ07 0000 0000 0000 0000 0000 0000 0000 0001","order_id":"q-1","order_kind":"quote","product_id":"Steam","subject":"Steam TR \u0007help","status":"open","last_message_snippet":"Sipariş kodu gelmedi","last_message_by":"user","message_count":1,"created_at":"2026-06-02T09:00:00Z","updated_at":"2026-06-02T09:00:00Z"}}"#.to_string());

        // 5. Quiz
        lines.push(r#"{"key":"quiz:quiz-1","value":{"id":"quiz-1","title":"Nimiq Trivia","description":"Win NIM","prize":{"title":"1000 NIM","value":"1000 NIM","description":"Direct payout","image_url":""},"starts_at":"2026-06-01T00:00:00Z","ends_at":"2026-06-10T00:00:00Z","status":"active","questions":[{"id":"q1","prompt":"What is NIM?","options":["Coin","Fruit"],"correct_index":0}],"participants":1,"created_at":"2026-05-30T00:00:00Z","updated_at":"2026-06-01T12:05:00Z"}}"#.to_string());

        // 6. Quote (Go float64 cashback_code_max_usd = 20.0 -> Micros(20_000_000))
        lines.push(r#"{"key":"quote:q-1","value":{"id":"q-1","user_id":"u-1","product_id":"Steam","product_country":"TR","denomination":"100 TRY","product_currency":"TRY","product_value":100.0,"quantity":1,"product_usd":3200000,"status":"fulfilled","idempotency_key":"idem-q-1","supplier_order_id":"CR-9001","payment_method":"nimiq_pay","cashback_code":"PROMO5","cashback_code_bps":500,"cashback_code_max_usd":20.0,"test_mode":false,"anonymous":false,"rating":5,"rating_tx":"txhash-rating-1","expires_at":"2026-06-01T10:30:00Z","paid_at":"2026-06-01T10:05:00Z","delivered_at":"2026-06-01T10:06:00Z","created_at":"2026-06-01T10:00:00Z","updated_at":"2026-06-01T10:06:00Z"}}"#.to_string());

        // 7. Order
        lines.push(r#"{"key":"order:ord-1","value":{"id":"ord-1","user_id":"u-2","anonymous":true,"kind":"gift_card","supplier_order_id":"CR-8001","category_id":"gaming","product_id":"PlayStation","quantity":1,"price_usd":15000000,"status":"delivered","idempotency_key":"idem-ord-1","created_at":"2026-05-15T14:00:00Z","updated_at":"2026-05-15T14:02:00Z","paid_at":"2026-05-15T14:01:00Z","delivered_at":"2026-05-15T14:02:00Z"}}"#.to_string());

        // 8. Rating
        lines.push(r#"{"key":"rating:rat-1","value":{"id":"rat-1","kind":"quote","target_id":"q-1","user_id":"u-1","stars":5,"comment":"fast delivery","tx_hash":"txhash-rating-1","hidden":false,"test_mode":false,"anonymous":false,"address":"NQ07 0000 0000 0000 0000 0000 0000 0000 0001","product":"Steam","created_at":"2026-06-01T10:10:00Z"}}"#.to_string());

        // 9. Activity
        lines.push(r#"{"key":"activity:act-1","value":{"id":"act-1","user_id":"u-1","kind":"quote","ref_id":"q-1","product_id":"Steam","amount_usd":3200000,"estimated_nim":14566.0,"status":"fulfilled","anonymous":false,"test_mode":false,"address":"NQ07 0000 0000 0000 0000 0000 0000 0000 0001","created_at":"2026-06-01T10:06:00Z"}}"#.to_string());

        // 10. Cashback ledger
        lines.push(r#"{"key":"cashback:cb-1","value":{"id":"cb-1","quote_id":"q-1","user_id":"u-1","recipient":"NQ07 0000 0000 0000 0000 0000 0000 0000 0001","product_id":"Steam","bps":500,"product_nim":14566.0,"amount_luna":72830000,"boost_luna":10000000,"memo":"nimiqshop cashback","status":"paid","cashback_code":"PROMO5","cashback_destination":"cashback","tx_hash":"cb-tx-1","test_mode":false,"created_at":"2026-06-01T10:06:00Z","updated_at":"2026-06-01T10:07:00Z","paid_at":"2026-06-01T10:07:00Z"}}"#.to_string());

        // 11. Cashback code + sharded Go counter
        lines.push(r#"{"key":"cashback_code:PROMO5","value":{"code":"PROMO5","cashback_bps":500,"max_order_usd":20000000,"max_uses_total":100,"max_uses_per_user":2,"max_total_cashback_usd":500000000,"enabled":true,"updated_at":"2026-05-01T00:00:00Z"}}"#.to_string());
        lines.push(r#"{"key":"ix:cb:code:ct:PROMO5:a0","value":{"committed":3,"reserved":1,"paid_usd":1500000,"reserved_usd":500000}}"#.to_string());

        // 12. Admin user + Audit log
        lines.push(r#"{"key":"admin:adm-1","value":{"id":"adm-1","username":"OpsAdmin","password_hash":"$argon2id$v=19$m=65536,t=3,p=1$salt$hash","totp_secret":"JBSWY3DPEHPK3PXP","disabled":false,"created_at":"2026-01-01T00:00:00Z"}}"#.to_string());
        lines.push(r#"{"key":"audit:aud-1","value":{"id":"aud-1","admin_id":"adm-1","action":"env.update","ip":"198.51.100.5","user_agent":"Mozilla/5.0","detail":"updated NIMIQ_RPC_URL","created_at":"2026-06-01T08:00:00Z"}}"#.to_string());

        // 13. Env override, Test account, Catalog rules, Notification prefs
        lines.push(r#"{"key":"env:SITE_TITLE","value":{"key":"SITE_TITLE","value":"NimShop Live","updated_at":"2026-06-01T08:00:00Z","updated_by":"adm-1"}}"#.to_string());
        lines.push(r#"{"key":"test_account:NQ07 0000 0000 0000 0000 0000 0000 0000 0077","value":{"address":"NQ07 0000 0000 0000 0000 0000 0000 0000 0077","label":"QA Wallet","added_at":"2026-05-01T00:00:00Z"}}"#.to_string());
        lines.push(r#"{"key":"catrules","value":{"max_face_value_usd":500.0,"hidden_families":["blocked-brand"],"banned_categories":["gambling"],"out_of_stock_policy":"hide","updated_at":"2026-06-01T09:00:00Z","updated_by":"adm-1"}}"#.to_string());
        lines.push(r#"{"key":"notify_prefs:u-1","value":{"user_id":"u-1","wallet_notify_enabled":true,"email_notify_enabled":false,"updated_at":"2026-06-01T09:30:00Z"}}"#.to_string());

        // 14. Known BadgerDB secondary index key (should be skipped cleanly) + 1 unknown key
        lines.push(r#"{"key":"ix:u:addr:NQ07000000000000000000000000000000000001","value":"u-1"}"#.to_string());
        lines.push(r#"{"key":"legacy_unused:foo","value":{"note":"ignored"}}"#.to_string());

        lines.join("\n")
    }

    #[test]
    fn full_lossless_migration_utf8_repair_and_idempotent_rerun() {
        let fixture = build_full_fixture_jsonl();
        let dir = tempdir().expect("tempdir");
        let db_path = dir.path().join("nimiqshop.db");
        let storage = Storage::open(&db_path, 4).expect("open sqlite");

        // 1. Dry run leaves SQLite untouched
        let dry_report = migrate_from_reader(
            Cursor::new(fixture.as_bytes()),
            &storage,
            &MigrationOptions { dry_run: true },
        )
        .expect("dry run");
        assert!(dry_report.dry_run);
        assert_eq!(dry_report.records_read, 21);
        assert!(dry_report.repaired_utf8_count >= 2);
        assert_eq!(dry_report.skipped_index_keys, 2); // ix:cb:code:ct + ix:u:addr
        assert_eq!(dry_report.unknown_keys, vec!["legacy_unused:foo"]);
        assert!(storage.get_user("u-1").is_err(), "dry run must not write rows");

        // 2. First real run commits atomically and verifies row counts
        let report1 = migrate_from_reader(
            Cursor::new(fixture.as_bytes()),
            &storage,
            &MigrationOptions { dry_run: false },
        )
        .expect("first migration");
        assert!(!report1.dry_run);
        assert_eq!(report1.sqlite_row_counts["users"], 2);
        assert_eq!(report1.sqlite_row_counts["poolstake_links"], 1);
        assert_eq!(report1.sqlite_row_counts["quotes"], 1);
        assert_eq!(report1.sqlite_row_counts["orders"], 1);
        assert_eq!(report1.sqlite_row_counts["ratings"], 1);
        assert_eq!(report1.sqlite_row_counts["activity"], 1);
        assert_eq!(report1.sqlite_row_counts["cashback_ledger"], 1);
        assert_eq!(report1.sqlite_row_counts["cashback_codes"], 1);
        assert_eq!(report1.sqlite_row_counts["quizzes"], 1);
        assert_eq!(report1.sqlite_row_counts["quiz_entries"], 1);
        assert_eq!(report1.sqlite_row_counts["support_tickets"], 1);
        assert_eq!(report1.sqlite_row_counts["support_messages"], 1);
        assert_eq!(report1.sqlite_row_counts["admin_users"], 1);
        assert_eq!(report1.sqlite_row_counts["audit_log"], 1);
        assert_eq!(report1.sqlite_row_counts["kv_settings"], 3); // env + catrules + notify_prefs
        assert_eq!(report1.sqlite_row_counts["test_accounts"], 1);
        assert!(report1.row_count_checksum.starts_with("fnv64:"));

        // 3. Verify lossless read-back through `Storage` repository APIs
        let u1 = storage.get_user("u-1").expect("u-1");
        assert_eq!(u1.stake_addresses.len(), 1);
        assert_eq!(u1.last_country.as_deref(), Some("TR"));

        let u2 = storage.get_user("u-2").expect("u-2");
        assert_eq!(u2.last_seen_at, None, "Go zero time must decode to None");

        let q1 = storage.get_quote("q-1").expect("q-1");
        assert_eq!(q1.product_usd, Micros(3_200_000));
        assert_eq!(q1.cashback_code_max_usd, Micros(20_000_000));

        let ord1 = storage.get_order("ord-1").expect("ord-1");
        assert_eq!(ord1.price_usd, Micros(15_000_000));
        assert!(ord1.anonymous);

        let code = storage.get_cashback_code("PROMO5").expect("PROMO5");
        assert_eq!(code.committed, 3);
        assert_eq!(code.reserved, 1);
        assert_eq!(code.paid_usd, Micros(1_500_000));

        let entries = storage.list_quiz_entries("quiz-1").expect("quiz entries");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].points_micros, 2_000_000);

        let ticket = storage.get_support_ticket("tkt-1").expect("ticket");
        assert_eq!(ticket.subject, "Steam TR help"); // BEL control char stripped

        let msgs = storage.get_ticket_messages("tkt-1", true).expect("messages");
        assert_eq!(msgs.len(), 1);
        assert!(msgs[0].message.starts_with("Sipariş kodu gelmedi "));
        assert!(msgs[0].message.contains('\u{FFFD}'));
        assert!(!msgs[0].message.contains('\0'));

        let admin = storage.find_admin_by_username("opsadmin").expect("admin");
        assert_eq!(admin.id, "adm-1");

        let env = storage.get_env_setting("SITE_TITLE").expect("env");
        assert_eq!(env.value, "NimShop Live");

        let catrules = storage.get_catalog_rules().expect("catrules");
        assert_eq!(catrules.max_face_value_usd, 500.0);

        let prefs = storage.get_notification_prefs("u-1").expect("prefs");
        assert!(prefs.wallet_notify_enabled);
        assert!(!prefs.email_notify_enabled);

        assert!(storage
            .is_test_account("NQ07 0000 0000 0000 0000 0000 0000 0000 0077")
            .expect("test account"));

        let cb_rows = storage.list_cashback_for_user("u-1", 10).expect("cashback");
        assert_eq!(cb_rows.len(), 1);
        assert_eq!(cb_rows[0].amount_luna, Lunas(72_830_000));

        // 4. Duplicate re-run idempotency test: exact same row counts and checksum!
        let report2 = migrate_from_reader(
            Cursor::new(fixture.as_bytes()),
            &storage,
            &MigrationOptions { dry_run: false },
        )
        .expect("idempotent second migration");
        assert_eq!(report1.sqlite_row_counts, report2.sqlite_row_counts);
        assert_eq!(report1.row_count_checksum, report2.row_count_checksum);
    }

    #[test]
    fn supports_exact_go_production_short_prefixes_and_test_accounts_array() {
        let jsonl = [
            r#"{"key":"q:gq-1","value":{"id":"gq-1","user_id":"gu-1","product_id":"Amazon","product_usd":5000000,"status":"fulfilled","created_at":"2026-06-01T00:00:00Z","updated_at":"2026-06-01T00:01:00Z","expires_at":"2026-06-01T00:30:00Z"}}"#,
            r#"{"key":"o:go-1","value":{"id":"go-1","user_id":"gu-1","kind":"gift_card","category_id":"retail","product_id":"Amazon","quantity":1,"price_usd":5000000,"status":"delivered","created_at":"2026-06-01T00:00:00Z","updated_at":"2026-06-01T00:01:00Z"}}"#,
            r#"{"key":"cb:gcb-1","value":{"id":"gcb-1","quote_id":"gq-1","user_id":"gu-1","recipient":"NQ07 0000 0000 0000 0000 0000 0000 0000 0005","product_id":"Amazon","bps":100,"product_nim":1000.0,"amount_luna":1000000,"memo":"cb","status":"queued","created_at":"2026-06-01T00:01:00Z","updated_at":"2026-06-01T00:01:00Z"}}"#,
            r#"{"key":"quiz:a:gq-comp:gu-1","value":{"competition_id":"gq-comp","user_id":"gu-1","started_at":"2026-06-01T00:00:00Z","answers":[1],"score":1,"points":1000000}}"#,
            r#"{"key":"quiz:c:gq-comp","value":{"id":"gq-comp","title":"Go Quiz","status":"active","starts_at":"2026-06-01T00:00:00Z","ends_at":"2026-06-02T00:00:00Z","created_at":"2026-06-01T00:00:00Z","updated_at":"2026-06-01T00:00:00Z"}}"#,
            r#"{"key":"stm:gm-1","value":{"id":"gm-1","ticket_id":"gt-1","sender":"admin","sender_id":"ga-1","message":"resolved","created_at":"2026-06-01T01:00:00Z"}}"#,
            r#"{"key":"st:gt-1","value":{"id":"gt-1","user_id":"gu-1","user_address":"NQ07 0000 0000 0000 0000 0000 0000 0000 0005","subject":"Help","status":"resolved","last_message_snippet":"resolved","last_message_by":"admin","message_count":1,"created_at":"2026-06-01T00:00:00Z","updated_at":"2026-06-01T01:00:00Z"}}"#,
            r#"{"key":"au:ga-1","value":{"id":"ga-1","username":"RootOp","password_hash":"hash","totp_secret":"SECRET","created_at":"2026-01-01T00:00:00Z"}}"#,
            r#"{"key":"ae:gae-1","value":{"id":"gae-1","admin_id":"ga-1","action":"login","ip":"127.0.0.1","created_at":"2026-06-01T00:00:00Z"}}"#,
            r#"{"key":"admin:test_accounts","value":[{"address":"NQ07 0000 0000 0000 0000 0000 0000 0000 0088","label":"Sim A","added_at":"2026-05-01T00:00:00Z"},{"address":"NQ07 0000 0000 0000 0000 0000 0000 0000 0089","label":"Sim B","added_at":"2026-05-02T00:00:00Z"}]}"#,
            r#"{"key":"meta:admin:catalog-rules","value":{"max_face_value_usd":250.0,"out_of_stock_policy":"hide"}}"#,
            r#"{"key":"notifpref:gu-1","value":{"user_id":"gu-1","wallet_notify_enabled":false,"email_notify_enabled":true,"updated_at":"2026-06-01T00:00:00Z"}}"#,
        ]
        .join("\n");

        let storage = Storage::open_in_memory().expect("in-memory sqlite");
        let report = migrate_from_reader(
            Cursor::new(jsonl.as_bytes()),
            &storage,
            &MigrationOptions { dry_run: false },
        )
        .expect("go short prefixes migration");

        assert_eq!(report.sqlite_row_counts["quotes"], 1);
        assert_eq!(report.sqlite_row_counts["orders"], 1);
        assert_eq!(report.sqlite_row_counts["cashback_ledger"], 1);
        assert_eq!(report.sqlite_row_counts["quizzes"], 1);
        assert_eq!(report.sqlite_row_counts["quiz_entries"], 1);
        assert_eq!(report.sqlite_row_counts["support_tickets"], 1);
        assert_eq!(report.sqlite_row_counts["support_messages"], 1);
        assert_eq!(report.sqlite_row_counts["admin_users"], 1);
        assert_eq!(report.sqlite_row_counts["audit_log"], 1);
        assert_eq!(report.sqlite_row_counts["test_accounts"], 2);
        assert_eq!(report.sqlite_row_counts["kv_settings"], 2);
    }

    #[test]
    fn migrate_file_end_to_end_works() {
        let dir = tempdir().expect("tempdir");
        let dump_path = dir.path().join("badger-dump.jsonl");
        let sqlite_path = dir.path().join("migrated.db");
        std::fs::write(&dump_path, build_full_fixture_jsonl()).expect("write fixture");

        let report = migrate_file(&dump_path, &sqlite_path, &MigrationOptions { dry_run: false })
            .expect("migrate_file");
        assert_eq!(report.sqlite_row_counts["users"], 2);
        assert_eq!(report.sqlite_row_counts["quotes"], 1);
        assert!(sqlite_path.exists());
    }
}
