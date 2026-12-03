# BadgerDB → SQLite Migration & Zero-Downtime Cutover Runbook

## (BadgerDB → SQLite Geçiş ve Kesintisiz Devreye Alma Kılavuzu)

This runbook covers migrating **NimShop** from the legacy Go/BadgerDB service (`nimiqshop-go.service`) to the Rust/SQLite backend (`nimshop-rust-backend.service`) behind **Cloudflare Tunnel** (`cloudflared`) with zero data loss and an instant rollback path.

---

## 0. Pre-Flight Checklist / Ön Kontroller

- **Rust binaries installed / Rust binary'leri kurulu:**
  - `/usr/local/bin/nimiqshop-server`
  - `/usr/local/bin/nimiqshop-migrate`
- **BadgerDB exporter built / BadgerDB dışa aktarıcı derlenmiş:**
  - `/usr/local/bin/export-badger-to-jsonl` (built from `deploy/export-badger-to-jsonl.go` inside the legacy Go module)
- **Systemd & secrets ready / Systemd ve gizli anahtarlar hazır:**
  - `/etc/systemd/system/nimshop-rust-backend.service` (copied from `deploy/nimshop-rust-backend.service`)
  - `/etc/nimshop/backend.env` (`chmod 600`, `chown root:nimshop`, includes `SQLITE_PATH=/var/lib/nimshop/nimshop.db`)
  - `/etc/cloudflared/config.yml` (points `api.<DOMAIN>` → `http://127.0.0.1:8080`)
- **Free disk space / Boş disk alanı:** At least **2×** the size of `/var/lib/nimiqshop/badger` on both `/var/lib/nimshop` and `/var/backups/nimshop`.

```bash
# Build the Go exporter once (from the legacy Go backend directory)
# Eski Go backend dizininden exporter binary'sini bir kez derleyin:
go build -o /usr/local/bin/export-badger-to-jsonl ../backend-rust/deploy/export-badger-to-jsonl.go
sudo chmod 755 /usr/local/bin/export-badger-to-jsonl

# Prepare directories and permissions / Dizin ve izinleri hazırlayın:
sudo install -d -o nimshop -g nimshop -m 750 /var/lib/nimshop
sudo install -d -o root -g root -m 700 /var/backups/nimshop
```

---

## 1. Online Dry-Run (Zero Impact) / Canlıya Dokunmadan Prova (`--dry-run`)

Run a full dry-run while the legacy Go service is still serving traffic. Because `export-badger-to-jsonl` opens BadgerDB read-only (or you can test against a snapshot copy), live traffic is unaffected.

(Eski Go servisi çalışırken hiçbir canlı dosyayı değiştirmeden tam prova yapın.)

```bash
sudo ./deploy/migrate-badger-to-rust.sh \
  --badger-dir /var/lib/nimiqshop/badger \
  --sqlite-out /var/lib/nimshop/nimshop.db \
  --backup-dir /var/backups/nimshop \
  --migrator-bin /usr/local/bin/nimiqshop-migrate \
  --exporter-bin /usr/local/bin/export-badger-to-jsonl \
  --dry-run
```

Verify output shows `Dry-run validation passed with zero fatal errors.` before proceeding to cutover.

---

## 2. Production Cutover / Canlı Geçiş Adımları

### Step A — Pause writes & stop legacy Go service / Eski Go servisini durdurun

Stopping the Go service guarantees a consistent point-in-time BadgerDB snapshot with no in-flight orders lost.

```bash
# Stop legacy Go service (keeps Cloudflare Tunnel running)
# Eski Go servisini durdurun (Cloudflare Tunnel çalışmaya devam eder):
sudo systemctl stop nimiqshop-go.service
sudo systemctl status nimiqshop-go.service --no-pager
```

### Step B — Run atomic BadgerDB → SQLite migration / Atomik geçişi çalıştırın

The orchestrator automatically creates read-only backups, exports JSONL + SHA-256, runs `--dry-run`, imports to `.staging`, verifies idempotency + `PRAGMA integrity_check` + `PRAGMA foreign_key_check`, and atomically swaps into `/var/lib/nimshop/nimshop.db` (`chmod 600`).

```bash
sudo ./deploy/migrate-badger-to-rust.sh \
  --badger-dir /var/lib/nimiqshop/badger \
  --sqlite-out /var/lib/nimshop/nimshop.db \
  --backup-dir /var/backups/nimshop \
  --migrator-bin /usr/local/bin/nimiqshop-migrate \
  --exporter-bin /usr/local/bin/export-badger-to-jsonl

# Ensure ownership matches nimshop-rust-backend.service (User=nimshop)
# Dosya sahipliğini systemd servis kullanıcısına (nimshop) atayın:
sudo chown nimshop:nimshop /var/lib/nimshop/nimshop.db
sudo chmod 600 /var/lib/nimshop/nimshop.db
```

### Step C — Start Rust backend & verify behind Cloudflare Tunnel / Rust servisini başlatın ve doğrulayın

```bash
# Install unit if not already loaded / Unit dosyası yüklü değilse yükleyin:
sudo cp deploy/nimshop-rust-backend.service /etc/systemd/system/nimshop-rust-backend.service
sudo systemctl daemon-reload

# Enable and start Rust backend / Rust servisini etkinleştirin ve başlatın:
sudo systemctl enable --now nimshop-rust-backend.service
sudo systemctl status nimshop-rust-backend.service --no-pager

# 1) Local loopback healthcheck / Yerel loopback sağlık kontrolü (200 OK beklenir):
curl -fsS -i http://127.0.0.1:8080/api/health

# 2) Public Cloudflare Tunnel healthcheck / Cloudflare Tunnel üzerinden dış sağlık kontrolü:
curl -fsS -i https://api.<DOMAIN>/api/health

# 3) Check live logs for errors / Canlı loglarda hata olup olmadığını izleyin:
sudo journalctl -u nimshop-rust-backend.service -u cloudflared.service -n 50 --no-pager
```

> **Note on Cloudflare Tunnel / Cloudflare Tunnel Notu:** Because both the legacy Go backend and `nimshop-rust-backend.service` listen on `127.0.0.1:8080`, `cloudflared` automatically resumes routing to the new Rust backend as soon as it binds `127.0.0.1:8080` — no tunnel restart is needed unless `config.yml` changed. If you updated `/etc/cloudflared/config.yml`, run `sudo systemctl reload-or-restart cloudflared.service`.

### Step D — Disable legacy Go service after soak window / Gözlem sonrası eski servisi devre dışı bırakın

After 24–48 hours of clean production traffic:

```bash
sudo systemctl disable nimiqshop-go.service
```

---

## 3. Emergency Rollback (< 30 seconds) / Acil Geri Alma (Rollback)

If any issue appears after cutover, revert immediately using the exact rollback command printed by `migrate-badger-to-rust.sh` (or the procedure below). The original BadgerDB backup in `/var/backups/nimshop/migration-backup-<TIMESTAMP>/badger` is locked read-only and untouched.

(Geçiş sonrası herhangi bir sorun görülürse aşağıdaki komutlarla 30 saniyeden kısa sürede eski Go servisine dönün:)

```bash
# 1) Stop the Rust backend / Rust servisini durdurun:
sudo systemctl stop nimshop-rust-backend.service

# 2) (Optional) Restore BadgerDB from the read-only backup if needed
# (Opsiyonel) Gerekirse salt-okunur yedekten BadgerDB'yi geri yükleyin:
# BACKUP_TS="<TIMESTAMP>"
# sudo rm -rf /var/lib/nimiqshop/badger
# sudo cp -a "/var/backups/nimshop/migration-backup-${BACKUP_TS}/badger" /var/lib/nimiqshop/badger
# sudo chmod -R u+w /var/lib/nimiqshop/badger

# 3) Start the legacy Go service / Eski Go servisini yeniden başlatın:
sudo systemctl start nimiqshop-go.service
sudo systemctl status nimiqshop-go.service --no-pager

# 4) Verify healthcheck / Sağlık kontrolünü doğrulayın:
curl -fsS -i http://127.0.0.1:8080/api/health
curl -fsS -i https://api.<DOMAIN>/api/health
```

---

## 4. Quick Troubleshooting / Hızlı Sorun Giderme

| Symptom / Belirti | Cause & Fix / Neden ve Çözüm |
| --- | --- |
| `Insufficient disk space` | Free up space or point `--backup-dir` to a larger volume (`>= 2×` source size). |
| `nimiqshop-migrate --dry-run` fails | Live DB was NOT touched. Inspect the reported JSONL line/key error before retrying. |
| `nimshop-rust-backend` fails to open SQLite (`Permission denied`) | Run `sudo chown nimshop:nimshop /var/lib/nimshop/nimshop.db && sudo chmod 600 /var/lib/nimshop/nimshop.db` and verify `ReadWritePaths=/var/lib/nimshop` in the systemd unit. |
| `403 Forbidden` via `curl` on `127.0.0.1:8080` | Expected for non-health endpoints when `CLOUDFLARE_TUNNEL_ONLY=true`; test `/api/health` locally and other endpoints via `https://api.<DOMAIN>/...`. |
