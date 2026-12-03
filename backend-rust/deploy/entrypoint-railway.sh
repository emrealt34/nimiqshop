#!/usr/bin/env bash
set -euo pipefail

# Resolve target SQLite path (matches core-domain AppConfig::from_env)
SQLITE_PATH="${SQLITE_PATH:-${DB_PATH:-/data/nimiqshop.db}}"
BADGER_DIR="${BADGER_DIR:-/data/badger}"
export SQLITE_PATH

mkdir -p "$(dirname "$SQLITE_PATH")"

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
