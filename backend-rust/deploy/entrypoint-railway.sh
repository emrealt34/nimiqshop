#!/usr/bin/env bash
set -euo pipefail
# Railway build trigger: atomic BadgerDB->SQLite v2

SQLITE_PATH="${SQLITE_PATH:-${DB_PATH:-/data/nimiqshop.db}}"
BADGER_DIR="${BADGER_DIR:-/data/badger}"
export SQLITE_PATH

DATA_DIR="$(dirname "$SQLITE_PATH")"
MIGRATED_MARKER="${DATA_DIR}/.badger-migrated-v2"
mkdir -p "$DATA_DIR"

# Railway mounts persistent volumes owned by root:root; fix ownership and drop
# privileges to uid/gid 65532 before running migration or the Rust server.
if [ "$(id -u)" -eq 0 ]; then
  chown 65532:65532 "$DATA_DIR" || true
  if [ -d "$BADGER_DIR" ]; then
    chmod -R a+rX "$BADGER_DIR" || true
  fi
  if [ -e "$SQLITE_PATH" ]; then
    chown 65532:65532 "$SQLITE_PATH" "${SQLITE_PATH}-wal" "${SQLITE_PATH}-shm" 2>/dev/null || true
  fi
  exec setpriv --reuid=65532 --regid=65532 --clear-groups "$0" "$@"
fi

# Atomic one-time migration from legacy Go BadgerDB volume.
# Uses a temp target file + marker so a partial/failed run can never leave an empty DB behind.
if [ ! -f "$MIGRATED_MARKER" ] && [ -d "$BADGER_DIR" ] && [ -f "$BADGER_DIR/MANIFEST" ]; then
  echo "[entrypoint] Legacy BadgerDB detected at $BADGER_DIR (marker $MIGRATED_MARKER absent)."
  echo "[entrypoint] Starting atomic lossless read-only export -> SQLite WAL migration..."
  DUMP_FILE="/tmp/badger-dump-$$.jsonl"
  TMP_DB="${SQLITE_PATH}.migrating"
  trap 'rm -f "$DUMP_FILE" "$TMP_DB" "${TMP_DB}-wal" "${TMP_DB}-shm"' EXIT

  rm -f "$TMP_DB" "${TMP_DB}-wal" "${TMP_DB}-shm"
  /app/badger-export -badger "$BADGER_DIR" -out "$DUMP_FILE"
  /app/nimiqshop-migrate --input "$DUMP_FILE" --sqlite "$TMP_DB"

  # Atomically swap the verified SQLite DB into place (clearing any earlier empty/stale WAL files)
  rm -f "${SQLITE_PATH}-wal" "${SQLITE_PATH}-shm"
  mv -f "$TMP_DB" "$SQLITE_PATH"
  if [ -f "${TMP_DB}-wal" ]; then mv -f "${TMP_DB}-wal" "${SQLITE_PATH}-wal"; fi
  if [ -f "${TMP_DB}-shm" ]; then mv -f "${TMP_DB}-shm" "${SQLITE_PATH}-shm"; fi
  date -u +"%Y-%m-%dT%H:%M:%SZ" > "$MIGRATED_MARKER"
  rm -f "$DUMP_FILE"
  trap - EXIT
  echo "[entrypoint] Atomic migration completed cleanly. Original BadgerDB preserved read-only at $BADGER_DIR."
else
  echo "[entrypoint] Using SQLite database at $SQLITE_PATH (already migrated or no BadgerDB present)."
fi

exec /app/nimiqshop-server
