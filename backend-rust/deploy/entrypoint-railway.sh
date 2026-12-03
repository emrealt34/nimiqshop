#!/usr/bin/env bash
set -euo pipefail

SQLITE_PATH="${SQLITE_PATH:-${DB_PATH:-/data/nimiqshop.db}}"
BADGER_DIR="${BADGER_DIR:-/data/badger}"
export SQLITE_PATH

DATA_DIR="$(dirname "$SQLITE_PATH")"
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

# Zero-loss automatic one-time migration from legacy Go BadgerDB volume
if [ ! -s "$SQLITE_PATH" ] && [ -d "$BADGER_DIR" ] && [ -f "$BADGER_DIR/MANIFEST" ]; then
  echo "[entrypoint] Legacy BadgerDB detected at $BADGER_DIR and $SQLITE_PATH does not exist yet."
  echo "[entrypoint] Starting lossless read-only export -> SQLite WAL migration..."
  DUMP_FILE="/tmp/badger-dump-$$.jsonl"
  trap 'rm -f "$DUMP_FILE"' EXIT

  /app/badger-export -badger "$BADGER_DIR" -out "$DUMP_FILE"
  /app/nimiqshop-migrate --input "$DUMP_FILE" --sqlite "$SQLITE_PATH"
  rm -f "$DUMP_FILE"
  trap - EXIT
  echo "[entrypoint] Migration completed cleanly. Original BadgerDB preserved read-only at $BADGER_DIR."
else
  echo "[entrypoint] Using SQLite database at $SQLITE_PATH (no migration needed)."
fi

exec /app/nimiqshop-server
