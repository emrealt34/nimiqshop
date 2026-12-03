#!/usr/bin/env bash
# ==============================================================================
# Zero-Failure, Rollback-Safe BadgerDB -> SQLite Migration Orchestrator
# ==============================================================================
# Orchestrates an atomic, verified, idempotent migration from the legacy Go
# BadgerDB datastore into the Rust backend's SQLite WAL database.
#
# Guarantees:
#   - Live SQLite DB is NEVER partially written (stages to <sqlite-out>.staging).
#   - Timestamped read-only backups of BadgerDB and any pre-existing SQLite DB.
#   - Mandatory SHA-256 checksum verification of the exported JSONL dump.
#   - Mandatory `nimiqshop-migrate --dry-run` gate before any write.
#   - Idempotency verification pass + SQLite PRAGMA integrity_check &
#     PRAGMA foreign_key_check + WAL checkpoint before atomic cutover.
#   - Strict 0600 permissions on final SQLite file + copy-pasteable rollback cmd.
# ==============================================================================

set -euo pipefail
umask 077

# --- Defaults & CLI State -----------------------------------------------------
BADGER_DIR=""
SQLITE_OUT=""
BACKUP_DIR=""
MIGRATOR_BIN=""
EXPORTER_BIN=""
JSONL_IN=""
DRY_RUN=0

TIMESTAMP="$(date -u +"%Y%m%dT%H%M%SZ")"
WORK_DIR=""
STAGING_DB=""
RUN_BACKUP_DIR=""
SQLITE_BACKED_UP=0
BADGER_BACKED_UP=0

# --- Logging Helpers ----------------------------------------------------------
log() {
    printf '[%s] [INFO] %s\n' "$(date -u +"%Y-%m-%dT%H:%M:%SZ")" "$*"
}

warn() {
    printf '[%s] [WARN] %s\n' "$(date -u +"%Y-%m-%dT%H:%M:%SZ")" "$*" >&2
}

die() {
    printf '[%s] [ERROR] %s\n' "$(date -u +"%Y-%m-%dT%H:%M:%SZ")" "$*" >&2
    exit 1
}

usage() {
    cat <<'EOF'
Usage: migrate-badger-to-rust.sh [OPTIONS]

Zero-failure, rollback-safe BadgerDB -> SQLite migration orchestrator.

Required options:
  --sqlite-out <path>      Target SQLite database file path
  --backup-dir <path>      Directory for timestamped read-only backups
  --migrator-bin <path>    Path to executable `nimiqshop-migrate` binary

Source options (provide either --badger-dir + --exporter-bin, or --jsonl-in):
  --badger-dir <path>      Path to existing BadgerDB directory
  --exporter-bin <path>    Path to compiled `export-badger-to-jsonl` binary
  --jsonl-in <path>        Path to pre-exported BadgerDB JSONL dump (skips export)

Optional flags:
  --dry-run                Run pre-flight, export/checksum, and migrator --dry-run
                           without writing staging or live SQLite files
  -h, --help               Show this help message and exit

Example (live export + migrate):
  ./migrate-badger-to-rust.sh \
    --badger-dir /var/lib/nimiqshop/badger \
    --sqlite-out /var/lib/nimshop/nimshop.db \
    --backup-dir /var/backups/nimshop \
    --migrator-bin /usr/local/bin/nimiqshop-migrate \
    --exporter-bin /usr/local/bin/export-badger-to-jsonl

Example (pre-exported JSONL):
  ./migrate-badger-to-rust.sh \
    --jsonl-in /tmp/badger-dump.jsonl \
    --sqlite-out /var/lib/nimshop/nimshop.db \
    --backup-dir /var/backups/nimshop \
    --migrator-bin /usr/local/bin/nimiqshop-migrate
EOF
}

# --- Cleanup Trap -------------------------------------------------------------
cleanup() {
    local exit_code=$?
    if [[ -n "$WORK_DIR" && -d "$WORK_DIR" ]]; then
        rm -rf -- "$WORK_DIR"
    fi
    # Never leave behind partial staging files on abort or completion
    if [[ -n "$STAGING_DB" ]]; then
        rm -f -- "$STAGING_DB" "${STAGING_DB}-wal" "${STAGING_DB}-shm"
    fi
    if [[ "$exit_code" -ne 0 ]]; then
        warn "Migration aborted (exit code ${exit_code}). Live database '${SQLITE_OUT:-<unset>}' was NOT modified."
    fi
}
trap cleanup EXIT

# --- Argument Parsing ---------------------------------------------------------
while [[ $# -gt 0 ]]; do
    case "$1" in
        --badger-dir)
            [[ $# -ge 2 ]] || die "Missing value for --badger-dir"
            BADGER_DIR="$2"; shift 2 ;;
        --badger-dir=*)
            BADGER_DIR="${1#*=}"; shift ;;
        --sqlite-out)
            [[ $# -ge 2 ]] || die "Missing value for --sqlite-out"
            SQLITE_OUT="$2"; shift 2 ;;
        --sqlite-out=*)
            SQLITE_OUT="${1#*=}"; shift ;;
        --backup-dir)
            [[ $# -ge 2 ]] || die "Missing value for --backup-dir"
            BACKUP_DIR="$2"; shift 2 ;;
        --backup-dir=*)
            BACKUP_DIR="${1#*=}"; shift ;;
        --migrator-bin)
            [[ $# -ge 2 ]] || die "Missing value for --migrator-bin"
            MIGRATOR_BIN="$2"; shift 2 ;;
        --migrator-bin=*)
            MIGRATOR_BIN="${1#*=}"; shift ;;
        --exporter-bin)
            [[ $# -ge 2 ]] || die "Missing value for --exporter-bin"
            EXPORTER_BIN="$2"; shift 2 ;;
        --exporter-bin=*)
            EXPORTER_BIN="${1#*=}"; shift ;;
        --jsonl-in)
            [[ $# -ge 2 ]] || die "Missing value for --jsonl-in"
            JSONL_IN="$2"; shift 2 ;;
        --jsonl-in=*)
            JSONL_IN="${1#*=}"; shift ;;
        --dry-run)
            DRY_RUN=1; shift ;;
        -h|--help)
            usage; exit 0 ;;
        *)
            die "Unknown argument: $1 (use --help for usage)" ;;
    esac
done

# --- Utility Functions --------------------------------------------------------
compute_sha256() {
    local file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$file" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$file" | awk '{print $1}'
    elif command -v python3 >/dev/null 2>&1; then
        python3 - "$file" <<'PY'
import hashlib, sys
h = hashlib.sha256()
with open(sys.argv[1], "rb") as f:
    for chunk in iter(lambda: f.read(1024 * 1024), b""):
        h.update(chunk)
print(h.hexdigest())
PY
    else
        die "No SHA-256 tool found (need sha256sum, shasum, or python3)"
    fi
}

dir_or_file_size_kb() {
    local target="$1"
    du -sk "$target" | awk '{print $1}'
}

avail_disk_kb() {
    local dir="$1"
    df -Pk "$dir" | awk 'NR==2 {print $4}'
}

verify_sqlite_db() {
    local db_path="$1"
    if command -v sqlite3 >/dev/null 2>&1; then
        log "Running SQLite verification via sqlite3 CLI..."
        # Flush WAL into main DB file so atomic mv does not lose WAL frames
        sqlite3 "$db_path" "PRAGMA wal_checkpoint(TRUNCATE);" >/dev/null

        local integrity_out
        integrity_out="$(sqlite3 "$db_path" "PRAGMA integrity_check;")"
        if [[ "$integrity_out" != "ok" ]]; then
            die "SQLite PRAGMA integrity_check failed: ${integrity_out}"
        fi
        log "SQLite PRAGMA integrity_check: ok"

        local fk_out
        fk_out="$(sqlite3 "$db_path" "PRAGMA foreign_keys = ON; PRAGMA foreign_key_check;")"
        if [[ -n "$fk_out" ]]; then
            die "SQLite PRAGMA foreign_key_check failed:\n${fk_out}"
        fi
        log "SQLite PRAGMA foreign_key_check: ok (0 violations)"

        local table_count
        table_count="$(sqlite3 "$db_path" "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%';")"
        log "SQLite user tables verified: ${table_count}"
    elif command -v python3 >/dev/null 2>&1; then
        log "Running SQLite verification via Python sqlite3 built-in..."
        python3 - "$db_path" <<'PY'
import sqlite3, sys

db_path = sys.argv[1]
conn = sqlite3.connect(db_path)
try:
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE);")
    integrity_rows = [r[0] for r in conn.execute("PRAGMA integrity_check;").fetchall()]
    if integrity_rows != ["ok"]:
        sys.stderr.write(f"SQLite PRAGMA integrity_check failed: {integrity_rows}\n")
        sys.exit(1)
    print("SQLite PRAGMA integrity_check: ok")

    conn.execute("PRAGMA foreign_keys = ON;")
    fk_rows = conn.execute("PRAGMA foreign_key_check;").fetchall()
    if fk_rows:
        sys.stderr.write(f"SQLite PRAGMA foreign_key_check failed ({len(fk_rows)} violations): {fk_rows[:10]}\n")
        sys.exit(1)
    print("SQLite PRAGMA foreign_key_check: ok (0 violations)")

    tables = [
        r[0]
        for r in conn.execute(
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name;"
        ).fetchall()
    ]
    non_empty = []
    for t in tables:
        cnt = conn.execute(f'SELECT COUNT(*) FROM "{t}";').fetchone()[0]
        if cnt > 0:
            non_empty.append(f"{t}={cnt}")
    print(f"SQLite user tables verified: {len(tables)} (populated: {', '.join(non_empty) if non_empty else 'none'})")
finally:
    conn.close()
PY
    else
        die "Neither 'sqlite3' CLI nor 'python3' is available for Step 6 verification."
    fi
}

# ==============================================================================
# STEP 1: Pre-flight Checks
# ==============================================================================
log "=== Step 1/7: Pre-flight checks ==="

[[ -n "$SQLITE_OUT" ]]   || die "Missing required flag: --sqlite-out <path>"
[[ -n "$BACKUP_DIR" ]]   || die "Missing required flag: --backup-dir <path>"
[[ -n "$MIGRATOR_BIN" ]] || die "Missing required flag: --migrator-bin <path>"

if [[ -z "$JSONL_IN" && -z "$BADGER_DIR" ]]; then
    die "Must specify either --jsonl-in <path> or --badger-dir <path> (with --exporter-bin)"
fi

# Verify migrator binary is executable
[[ -f "$MIGRATOR_BIN" && -x "$MIGRATOR_BIN" ]] || die "Migrator binary is not executable: ${MIGRATOR_BIN}"

# Verify source exists and exporter binary (if exporting) is executable
SOURCE_FOR_SIZE=""
if [[ -n "$JSONL_IN" ]]; then
    [[ -f "$JSONL_IN" && -r "$JSONL_IN" ]] || die "Pre-exported JSONL file not found or unreadable: ${JSONL_IN}"
    [[ -s "$JSONL_IN" ]] || die "Pre-exported JSONL file is empty: ${JSONL_IN}"
    SOURCE_FOR_SIZE="$JSONL_IN"
    if [[ -n "$BADGER_DIR" && ! -d "$BADGER_DIR" ]]; then
        die "Provided --badger-dir does not exist or is not a directory: ${BADGER_DIR}"
    fi
else
    [[ -d "$BADGER_DIR" && -r "$BADGER_DIR" ]] || die "BadgerDB source directory not found or unreadable: ${BADGER_DIR}"
    [[ -n "$EXPORTER_BIN" ]] || die "Missing required flag: --exporter-bin <path> (required when --jsonl-in is not provided)"
    [[ -f "$EXPORTER_BIN" && -x "$EXPORTER_BIN" ]] || die "Exporter binary is not executable: ${EXPORTER_BIN}"
    SOURCE_FOR_SIZE="$BADGER_DIR"
fi

# Verify SQLite verification tool availability
if ! command -v sqlite3 >/dev/null 2>&1 && ! command -v python3 >/dev/null 2>&1; then
    die "Need either 'sqlite3' or 'python3' installed to run SQLite integrity & FK checks"
fi

# Verify target directory exists (or create it) and is writable
TARGET_DIR="$(dirname "$SQLITE_OUT")"
if [[ ! -d "$TARGET_DIR" ]]; then
    if [[ "$DRY_RUN" -eq 1 ]]; then
        log "[dry-run] Target directory '${TARGET_DIR}' does not exist yet; checking nearest existing parent."
        CHECK_DIR="$TARGET_DIR"
        while [[ ! -d "$CHECK_DIR" && "$CHECK_DIR" != "/" ]]; do
            CHECK_DIR="$(dirname "$CHECK_DIR")"
        done
        [[ -w "$CHECK_DIR" ]] || die "Parent directory is not writable: ${CHECK_DIR}"
        TARGET_CHECK_DIR="$CHECK_DIR"
    else
        mkdir -p "$TARGET_DIR" || die "Failed to create target directory: ${TARGET_DIR}"
        TARGET_CHECK_DIR="$TARGET_DIR"
    fi
else
    [[ -w "$TARGET_DIR" ]] || die "Target directory is not writable: ${TARGET_DIR}"
    TARGET_CHECK_DIR="$TARGET_DIR"
fi

# Verify backup directory exists (or create it) and is writable
if [[ ! -d "$BACKUP_DIR" ]]; then
    if [[ "$DRY_RUN" -eq 1 ]]; then
        CHECK_DIR="$BACKUP_DIR"
        while [[ ! -d "$CHECK_DIR" && "$CHECK_DIR" != "/" ]]; do
            CHECK_DIR="$(dirname "$CHECK_DIR")"
        done
        [[ -w "$CHECK_DIR" ]] || die "Backup parent directory is not writable: ${CHECK_DIR}"
        BACKUP_CHECK_DIR="$CHECK_DIR"
    else
        mkdir -p "$BACKUP_DIR" || die "Failed to create backup directory: ${BACKUP_DIR}"
        BACKUP_CHECK_DIR="$BACKUP_DIR"
    fi
else
    [[ -w "$BACKUP_DIR" ]] || die "Backup directory is not writable: ${BACKUP_DIR}"
    BACKUP_CHECK_DIR="$BACKUP_DIR"
fi

# Verify sufficient free disk space >= 2x source size
SOURCE_SIZE_KB="$(dir_or_file_size_kb "$SOURCE_FOR_SIZE")"
if [[ -n "$BADGER_DIR" && -d "$BADGER_DIR" && "$SOURCE_FOR_SIZE" != "$BADGER_DIR" ]]; then
    BADGER_SIZE_KB="$(dir_or_file_size_kb "$BADGER_DIR")"
    if (( BADGER_SIZE_KB > SOURCE_SIZE_KB )); then
        SOURCE_SIZE_KB="$BADGER_SIZE_KB"
    fi
fi
REQUIRED_KB=$(( SOURCE_SIZE_KB * 2 ))
(( REQUIRED_KB < 1024 )) && REQUIRED_KB=1024

TARGET_AVAIL_KB="$(avail_disk_kb "$TARGET_CHECK_DIR")"
BACKUP_AVAIL_KB="$(avail_disk_kb "$BACKUP_CHECK_DIR")"

log "Disk space check: source=${SOURCE_SIZE_KB} KB, required(>=2x)=${REQUIRED_KB} KB, target_avail=${TARGET_AVAIL_KB} KB, backup_avail=${BACKUP_AVAIL_KB} KB"
if (( TARGET_AVAIL_KB < REQUIRED_KB )); then
    die "Insufficient disk space on target filesystem (${TARGET_CHECK_DIR}): available ${TARGET_AVAIL_KB} KB < required ${REQUIRED_KB} KB"
fi
if (( BACKUP_AVAIL_KB < REQUIRED_KB )); then
    die "Insufficient disk space on backup filesystem (${BACKUP_CHECK_DIR}): available ${BACKUP_AVAIL_KB} KB < required ${REQUIRED_KB} KB"
fi

log "Pre-flight checks passed."

# ==============================================================================
# STEP 2: Timestamped Read-Only Backup
# ==============================================================================
log "=== Step 2/7: Timestamped read-only backup ==="

RUN_BACKUP_DIR="${BACKUP_DIR%/}/migration-backup-${TIMESTAMP}-$$"
if [[ "$DRY_RUN" -eq 1 ]]; then
    log "[dry-run] Skipping backup creation (would create ${RUN_BACKUP_DIR})."
else
    mkdir -p "$RUN_BACKUP_DIR"

    if [[ -n "$BADGER_DIR" && -d "$BADGER_DIR" ]]; then
        log "Backing up BadgerDB directory '${BADGER_DIR}' -> '${RUN_BACKUP_DIR}/badger'..."
        cp -a "$BADGER_DIR" "${RUN_BACKUP_DIR}/badger"
        chmod -R a-w "${RUN_BACKUP_DIR}/badger"
        BADGER_BACKED_UP=1
        log "BadgerDB backup locked read-only."
    else
        log "No --badger-dir provided; skipping BadgerDB directory backup."
    fi

    if [[ -f "$SQLITE_OUT" ]]; then
        log "Existing SQLite file detected at '${SQLITE_OUT}'; backing up -> '${RUN_BACKUP_DIR}/sqlite'..."
        mkdir -p "${RUN_BACKUP_DIR}/sqlite"
        cp -a "$SQLITE_OUT" "${RUN_BACKUP_DIR}/sqlite/$(basename "$SQLITE_OUT")"
        for sidecar in "${SQLITE_OUT}-wal" "${SQLITE_OUT}-shm"; do
            if [[ -f "$sidecar" ]]; then
                cp -a "$sidecar" "${RUN_BACKUP_DIR}/sqlite/$(basename "$sidecar")"
            fi
        done
        chmod -R a-w "${RUN_BACKUP_DIR}/sqlite"
        SQLITE_BACKED_UP=1
        log "Existing SQLite backup locked read-only."
    else
        log "No pre-existing SQLite file at '${SQLITE_OUT}'; fresh target."
    fi
fi

# ==============================================================================
# STEP 3: Export BadgerDB to Temporary JSONL + SHA-256 Verification
# ==============================================================================
log "=== Step 3/7: Export / validate JSONL dump + SHA-256 checksum ==="

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/nimshop-migrate-${TIMESTAMP}.XXXXXX")"
WORK_JSONL=""

if [[ -n "$JSONL_IN" ]]; then
    WORK_JSONL="$JSONL_IN"
    log "Using pre-exported JSONL dump: ${WORK_JSONL}"
else
    WORK_JSONL="${WORK_DIR}/badger-dump-${TIMESTAMP}.jsonl"
    log "Exporting BadgerDB '${BADGER_DIR}' -> '${WORK_JSONL}' via '${EXPORTER_BIN}'..."
    "$EXPORTER_BIN" -badger "$BADGER_DIR" -out "$WORK_JSONL"
fi

[[ -f "$WORK_JSONL" && -s "$WORK_JSONL" ]] || die "JSONL dump is missing or empty: ${WORK_JSONL}"
JSONL_LINES="$(wc -l < "$WORK_JSONL" | tr -d '[:space:]')"
(( JSONL_LINES > 0 )) || die "JSONL dump contains 0 records: ${WORK_JSONL}"

JSONL_SHA256="$(compute_sha256 "$WORK_JSONL")"
log "JSONL dump verified: lines=${JSONL_LINES}, sha256=${JSONL_SHA256}"

if [[ "$DRY_RUN" -eq 0 && -d "$RUN_BACKUP_DIR" ]]; then
    printf '%s  %s\n' "$JSONL_SHA256" "$(basename "$WORK_JSONL")" > "${RUN_BACKUP_DIR}/dump.sha256"
    chmod 400 "${RUN_BACKUP_DIR}/dump.sha256"
fi

# ==============================================================================
# STEP 4: Mandatory Dry-Run Validation Gate
# ==============================================================================
log "=== Step 4/7: Mandatory migrator --dry-run validation ==="

if ! "$MIGRATOR_BIN" --input "$WORK_JSONL" --sqlite ":memory:" --dry-run; then
    die "nimiqshop-migrate --dry-run detected a fatal error. Aborting before any disk write."
fi
log "Dry-run validation passed with zero fatal errors."

if [[ "$DRY_RUN" -eq 1 ]]; then
    log "Orchestrator --dry-run mode complete. No staging or live SQLite files were modified."
    exit 0
fi

# ==============================================================================
# STEP 5: Import into Staging File (<sqlite-out>.staging)
# ==============================================================================
log "=== Step 5/7: Import into staging database ==="

STAGING_DB="${SQLITE_OUT}.staging"
rm -f -- "$STAGING_DB" "${STAGING_DB}-wal" "${STAGING_DB}-shm"

log "Importing JSONL into staging DB: ${STAGING_DB}"
"$MIGRATOR_BIN" --input "$WORK_JSONL" --sqlite "$STAGING_DB"

[[ -f "$STAGING_DB" && -s "$STAGING_DB" ]] || die "Staging SQLite database was not created or is empty: ${STAGING_DB}"
log "Staging import completed."

# ==============================================================================
# STEP 6: Verification Pass (Idempotency + PRAGMA integrity_check & FK check)
# ==============================================================================
log "=== Step 6/7: Verification pass (idempotency + SQLite PRAGMAs) ==="

log "Re-running migrator against staging DB to verify idempotency..."
"$MIGRATOR_BIN" --input "$WORK_JSONL" --sqlite "$STAGING_DB"
log "Idempotency re-run passed."

verify_sqlite_db "$STAGING_DB"

# ==============================================================================
# STEP 7: Atomic Cutover (mv staging -> live) + chmod 600 + Rollback Guidance
# ==============================================================================
log "=== Step 7/7: Atomic cutover & permissions ==="

chmod 600 "$STAGING_DB"
# Remove stale WAL/SHM sidecars on both staging and live target before atomic rename
rm -f -- "${STAGING_DB}-wal" "${STAGING_DB}-shm" "${SQLITE_OUT}-wal" "${SQLITE_OUT}-shm"
mv -f -- "$STAGING_DB" "$SQLITE_OUT"
chmod 600 "$SQLITE_OUT"

# Clear STAGING_DB so EXIT trap does not touch anything
STAGING_DB=""

FINAL_SHA256="$(compute_sha256 "$SQLITE_OUT")"
log "Atomic cutover complete: ${SQLITE_OUT} (mode=0600, sha256=${FINAL_SHA256})"

# Lock top-level backup folder read-only now that all backup artifacts are written
chmod a-w "$RUN_BACKUP_DIR" 2>/dev/null || true

printf '\n'
printf '==============================================================================\n'
printf ' MIGRATION SUCCEEDED\n'
printf '==============================================================================\n'
printf ' Target SQLite DB : %s (chmod 600)\n' "$SQLITE_OUT"
printf ' Backup Directory : %s (read-only)\n' "$RUN_BACKUP_DIR"
printf ' Dump SHA-256     : %s\n' "$JSONL_SHA256"
printf ' SQLite SHA-256   : %s\n' "$FINAL_SHA256"
printf '\n'
printf ' ROLLBACK COMMAND (if you ever need to revert):\n'
if [[ "$SQLITE_BACKED_UP" -eq 1 ]]; then
    printf '   # Restore previous SQLite database:\n'
    printf '   sudo systemctl stop nimshop-rust-backend.service && \\\n'
    printf '     sudo rm -f %q %q %q && \\\n' "$SQLITE_OUT" "${SQLITE_OUT}-wal" "${SQLITE_OUT}-shm"
    printf '     sudo cp -p %q %q && sudo chmod 600 %q\n' "${RUN_BACKUP_DIR}/sqlite/$(basename "$SQLITE_OUT")" "$SQLITE_OUT" "$SQLITE_OUT"
fi
if [[ "$BADGER_BACKED_UP" -eq 1 ]]; then
    printf '   # Revert to legacy Go service + backed-up BadgerDB:\n'
    printf '   sudo systemctl stop nimshop-rust-backend.service && \\\n'
    printf '     sudo rm -rf %q && \\\n' "$BADGER_DIR"
    printf '     sudo cp -a %q %q && sudo chmod -R u+w %q && \\\n' "${RUN_BACKUP_DIR}/badger" "$BADGER_DIR" "$BADGER_DIR"
    printf '     sudo systemctl start nimiqshop-go.service\n'
else
    printf '   # Remove newly created SQLite DB and restart legacy Go service:\n'
    printf '   sudo systemctl stop nimshop-rust-backend.service && \\\n'
    printf '     sudo rm -f %q %q %q && \\\n' "$SQLITE_OUT" "${SQLITE_OUT}-wal" "${SQLITE_OUT}-shm"
    printf '     sudo systemctl start nimiqshop-go.service\n'
fi
printf '==============================================================================\n'
