# McHub Operations & Configuration Guide

This guide covers bare-metal deployment, container image variants, full environment configuration, inbound and outbound webhooks, health probes, backup and restore procedures, schema upgrades, release signature verification, and production security architecture.

For a quick overview and Docker Compose quick start, see [`README.md`](../README.md).

## Contents

- [Bare-Metal Linux with `systemd`](#bare-metal-linux-with-systemd)
- [Container & Distroless Images](#container--distroless-images)
- [Configuration Reference](#configuration-reference)
  - [Core Server, Security & Sessions](#core-server-security--sessions)
  - [Upstream Media Services](#upstream-media-services)
  - [Native YouTube Engine & PO-Token Provider](#native-youtube-engine--po-token-provider)
  - [Inbound Webhooks](#inbound-webhooks)
  - [Outbound Admin Alert Webhooks](#outbound-admin-alert-webhooks)
  - [Rate Limits](#rate-limits)
  - [Scheduled & Off-Site S3 Backups](#scheduled--off-site-s3-backups)
  - [Browser Web Push (VAPID)](#browser-web-push-vapid)
  - [Data Retention](#data-retention)
  - [Internal Updater](#internal-updater)
- [Health, Readiness & Metrics Probes](#health-readiness--metrics-probes)
- [Backup & Restore](#backup--restore)
  - [How Backups Work](#how-backups-work)
  - [Restoring a SQLite Backup](#restoring-a-sqlite-backup)
- [Upgrading](#upgrading)
  - [Release Signature Verification (Minisign)](#release-signature-verification-minisign)
- [Security Architecture Notes](#security-architecture-notes)

---

## Bare-Metal Linux with `systemd`

1. Build from source (`./scripts/build.sh`) or extract a release tarball from [GitHub Releases](https://github.com/McEveritts/McHub/releases).
2. Create a dedicated system user and install the binary plus the `./dist` WASM bundle:
   ```bash
   sudo useradd --system --home-dir /var/lib/mchub --shell /usr/sbin/nologin mchub
   sudo install -d -m 0755 /opt/mchub
   sudo install -m 0755 target/release/mchub-server /opt/mchub/mchub-server
   sudo cp -r dist /opt/mchub/dist
   # Release archives only: the PO-token helper for YouTube (optional, needs Node.js 22.13+).
   sudo cp -r pot-provider /opt/mchub/pot-provider
   ```
3. Copy [`.env.example`](../.env.example) to `/etc/mchub/mchub.env` with restricted permissions so secrets are never world-readable:
   ```bash
   sudo install -d -m 0750 -o root -g mchub /etc/mchub
   sudo install -m 0640 -o root -g mchub .env.example /etc/mchub/mchub.env
   ```
   Edit `/etc/mchub/mchub.env` and set:
   - `MCHUB_BIND=127.0.0.1:8080` (keep loopback-only behind a local proxy)
   - `MCHUB_DATA_DIR=/var/lib/mchub`
   - `MCHUB_DIST_DIR=/opt/mchub/dist`
   - `MCHUB_PUBLIC_URL` (e.g., `https://hub.example.com`)
   - `JELLYFIN_URL` (plus any optional integrations)
4. Install and start the hardened unit from [`deploy/mchub.service`](../deploy/mchub.service):
   ```bash
   sudo install -m 0644 deploy/mchub.service /etc/systemd/system/mchub.service
   sudo systemctl daemon-reload
   sudo systemctl enable --now mchub
   sudo systemctl status mchub
   ```
5. Front `127.0.0.1:8080` with Caddy ([`deploy/Caddyfile.example`](../deploy/Caddyfile.example)) or Nginx ([`deploy/nginx.conf.example`](../deploy/nginx.conf.example)) for HTTPS. Set `MCHUB_TRUST_PROXY=true` in `/etc/mchub/mchub.env` (`MCHUB_TRUSTED_PROXIES` defaults to `127.0.0.0/8,::1/128`, which already matches a local reverse proxy).

---

## Container & Distroless Images

- **Default image ([`Dockerfile`](../Dockerfile), [`Dockerfile.release`](../Dockerfile.release)):** Pins multi-arch base images (`linux/amd64`, `linux/arm64`) by OCI digest, runs as non-root UID/GID `10001`, supports a read-only root filesystem, and omits `curl` in favor of the built-in `mchub-server healthcheck` probe.
- **Distroless image ([`Dockerfile.distroless`](../Dockerfile.distroless)):** Optional static `musl` binary on digest-pinned `gcr.io/distroless/static-debian12:nonroot` (`USER 65532:65532`, no shell or `libc`).

> [!IMPORTANT]
> When migrating an existing `/data` volume from the default UID `10001` image to `Dockerfile.distroless`, update ownership first with `chown -R 65532:65532 <data_dir>`.

---

## Configuration Reference

McHub reads environment variables from the process environment and an optional `.env` file in the working directory (`dotenvy`). See [`.env.example`](../.env.example) for a copy-ready template.

### Core Server, Security & Sessions

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `MCHUB_BIND` | Listen socket address and port. Keep `127.0.0.1:8080` behind a local reverse proxy. | `127.0.0.1:8080` (Docker: `0.0.0.0:8080`) | No |
| `MCHUB_PUBLIC_URL` | External `http`/`https` origin for CSRF checks, `Secure` cookies, CSP `connect-src`, and alert links. Always set behind HTTPS (warns if unset; `0.0.0.0`/`::` maps to `localhost`). | `http://<bind>` | No |
| `MCHUB_DATA_DIR` | Data directory for `mchub.sqlite`, `master.key`/`passphrase.salt`, `uploads/issues/`, and `backups/` (tightened to `0700` on Unix). | `./data` (Docker: `/data`) | No |
| `MCHUB_DIST_DIR` | Directory containing the compiled WASM frontend (`trunk build --release`). | `./dist` (Docker: `/app/dist`) | No |
| `MCHUB_SESSION_SECRET` | Optional AES-256-GCM token vault key (64 hex chars or `>= 32`-char passphrase; shorter values fail startup). See key modes below. | Auto-generated `master.key` | **Yes** |
| `MCHUB_SESSION_TTL_HOURS` | Session cookie lifetime in hours (clamped `1..=720`). | `168` (7 days) | No |
| `MCHUB_TRUST_PROXY` | Honor forwarding headers only from peers matching `MCHUB_TRUSTED_PROXIES` (strips headers from untrusted peers). | `false` | No |
| `MCHUB_TRUSTED_PROXIES` | Comma-separated IPv4/IPv6 addresses or CIDRs trusted as reverse proxies when `MCHUB_TRUST_PROXY=true`. | `127.0.0.0/8,::1/128` | No |
| `MCHUB_DEMO_MODE` | Opt-in mock mode without live Jellyfin/Seerr (`alex`/`demo`, `sam`/`demo`, `admin`/`admin`). Keep `false` in production. | `false` | No |
| `MCHUB_DEMO_ALLOW_PUBLIC` | Allows `MCHUB_DEMO_MODE=true` on a non-loopback `MCHUB_BIND` (logs a warning). Leave `false` in production. | `false` | No |
| `RUST_LOG` | `tracing_subscriber` log filter expression. | `mchub_server=info,mchub_youtube=info,tower_http=info` | No |
| `MCHUB_LOG_FORMAT` | Server log output format: `compact`, `pretty`, or `json`. See request-ID behavior below. | `compact` | No |
| `MCHUB_METRICS_ENABLED` | Enable the Prometheus scrape endpoint at `GET /metrics` (`404` when `false`). See access rules below. | `false` | No |
| `MCHUB_METRICS_TOKEN` | Optional Bearer token (minimum `32` chars, constant-time SHA-256 comparison) protecting `GET /metrics`. | — (loopback only) | **Yes** |

#### Session Vault Key Modes (`MCHUB_SESSION_SECRET`)
- **64 hex characters (32 raw bytes):** Used directly as the AES-256-GCM key (e.g., `openssl rand -hex 32`).
- **Passphrase (`>= 32` characters):** Derived via Argon2id with a persisted random salt at `$MCHUB_DATA_DIR/passphrase.salt` and mirrored into SQLite `app_settings` so restoring `mchub.sqlite` alone into a fresh data directory preserves session decryption. Legacy HKDF-SHA256 and SHA-256 ciphertexts still decrypt on read.
- **Omitted:** McHub generates and persists `$MCHUB_DATA_DIR/master.key` (`0600`).

#### Request IDs & Metrics Access
- **Request IDs:** Every HTTP request attaches and echoes `x-request-id`. Inbound `x-request-id` headers are honored (sanitized) only from peers matching `MCHUB_TRUSTED_PROXIES` when `MCHUB_TRUST_PROXY=true`; otherwise a UUID v4 is generated.
- **Metrics (`GET /metrics`):** When `MCHUB_METRICS_ENABLED=true` and `MCHUB_METRICS_TOKEN` is unset, only direct loopback scrapes with no forwarding headers (`Forwarded`, `X-Forwarded-*`, `X-Real-IP`, `Via`) are allowed (`403` otherwise, regardless of `MCHUB_TRUST_PROXY`).

### Upstream Media Services

> [!NOTE]
> The `JELLYSEERR_*` environment prefix applies to both **Seerr v3+** and legacy **Jellyseerr** instances.

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `JELLYFIN_URL` | Server-reachable Jellyfin base URL (e.g., `http://127.0.0.1:8096`). Required when `MCHUB_DEMO_MODE=false`. | — | No |
| `JELLYFIN_PUBLIC_URL` | Browser-facing Jellyfin URL for "Open in Jellyfin" links and TV Setup copy button (e.g., `https://watch.example.com`). | `JELLYFIN_URL` | No |
| `JELLYFIN_API_KEY` | Jellyfin API key for `/Sessions` playback diagnostics, live Admin Pulse, and metadata refresh. | — | **Yes** |
| `JELLYSEERR_URL` | Server-reachable Seerr v3+ (or Jellyseerr) base URL (e.g., `http://127.0.0.1:5055`). Used strictly server-side over `/api/v1/*`. | — | No |
| `JELLYSEERR_PUBLIC_URL` | Optional browser-facing Seerr URL for an external "Open in Seerr" admin link. | — | No |
| `MCHUB_REQUESTS_IMAGE_UPSTREAM` | TMDB artwork upstream for `GET /api/hub/requests/image/{size}/{file}`. Set to `seerr` to route through `{JELLYSEERR_URL}/imageproxy/tmdb/t/p/{size}/{file}`; default fetches `https://image.tmdb.org/t/p/{size}/{file}` directly. | `tmdb` (direct) | No |
| `SONARR_URL` | Optional Sonarr base URL for the Home "Coming soon" TV calendar strip. | — | No |
| `SONARR_API_KEY` | Sonarr API key (required with `SONARR_URL`). | — | **Yes** |
| `RADARR_URL` | Optional Radarr base URL for the Home "Coming soon" movie calendar strip. | — | No |
| `RADARR_API_KEY` | Radarr API key (required with `RADARR_URL`). | — | **Yes** |

### Native YouTube Engine & PO-Token Provider

McHub includes a self-contained Rust YouTube engine (`mchub-youtube`) with embedded QuickJS-ng (`yt-dlp/ejs`) challenge solving, fleet-aware background feed polling (automatically throttling InnerTube `browse` fallbacks during RSS outages and pausing background polls whenever player clients are under upstream rate-limit/bot-check pressure), and optional Proof-of-Origin (PO) token minting via [`bgutil-ytdlp-pot-provider`](https://github.com/Brainicism/bgutil-ytdlp-pot-provider).

- **Docker Compose (default):** [`docker-compose.yml`](../docker-compose.yml) runs `brainicism/bgutil-ytdlp-pot-provider` as an internal-only `pot-provider` sidecar (no published host port) and wires `TUBE_POT_PROVIDER_URL=http://pot-provider:4416` + `TUBE_POT_ALLOW_REMOTE=true` automatically. Set `TUBE_POT_PROVIDER_URL=` (empty) in `.env` if you want to disable it.
- **Linux release archives (default):** the helper ships in the archive's `pot-provider/` folder. McHub starts it on a loopback port when that folder sits next to `mchub-server` and the server has **Node.js 22.13 or newer**, restarts it if it stops, and stops it on shutdown. There is nothing to configure. **Admin Operations → Pulse → YouTube Engine** shows `Healthy · built in`, or what is missing.
  - It runs with no access to McHub's settings, database or keys: an empty environment, no files outside its own folder, no writing, no other programs. It uses about 125–200 MB of memory.
  - Set `TUBE_POT_PROVIDER_URL=` (empty) to turn it off, or to a URL to use your own provider instead.
  - It connects to YouTube directly and ignores proxy settings.
  - It is a separate program under the GPL-3.0; its licence and source are in the same folder. Build it from a checkout with `scripts/build_pot_helper.sh <folder>`.
- **No Node.js, or source builds:** run [`deploy/bgutil-pot-provider.service`](../deploy/bgutil-pot-provider.service) (needs Docker, bound strictly to `127.0.0.1:4416`) and set `TUBE_POT_PROVIDER_URL=http://127.0.0.1:4416` in `/etc/mchub/mchub.env`.
- **What to expect from it:** a provider adds one more player, `mweb`, as the last resort when the four normal ones fail. YouTube currently gives that player up to **360p** only. It helps videos keep playing during some bot checks, but it doesn't raise rate limits and can't get past every block.
- **Diagnostics & recovery:** Open **Admin Operations → Pulse → YouTube Engine** (or scrape `GET /api/hub/admin/tube/health` and `/metrics`) to inspect PO-token health, per-client circuit breaker errors/cooldowns, canary results, and trigger **Run live canary** or **Reset cooldowns**.

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `TUBE_ENABLED` | Enable the native YouTube frontend and `/api/hub/tube/*` API. | `true` | No |
| `TUBE_MAX_HEIGHT` | Server-side max video resolution height in pixels (`0` = uncapped ABR). | `0` | No |
| `TUBE_EGRESS_FAMILY` | Outbound IP family for YouTube/googlevideo traffic: `ipv4`, `ipv6`, or `any`. | `ipv4` | No |
| `TUBE_CLIENTS` | Comma-separated InnerTube player fallback chain (`mweb` appends automatically when a PO-token provider is in use). | `visionos,ios_producer,tv_simply,tv_downgraded` | No |
| `TUBE_CLIENTS_OVERRIDE_FILE` | Optional JSON override file hot-reloaded without restarting. | — | No |
| `TUBE_JSC` | Embedded QuickJS-ng EJS solver mode: `subprocess`, `inprocess`, or `off`. | `subprocess` | No |
| `TUBE_POT_PROVIDER_URL` | Your own `bgutil-ytdlp-pot-provider` base URL (`127.0.0.1` / `::1` unless `TUBE_POT_ALLOW_REMOTE=true`). Empty = no provider. | — (built-in helper; Docker Compose: `http://pot-provider:4416`) | No |
| `TUBE_POT_ALLOW_REMOTE` | Allow non-loopback `TUBE_POT_PROVIDER_URL` (e.g. Docker Compose internal service name). | `false` (Docker Compose: `true`) | No |
| `TUBE_INNERTUBE_RPS` | Sustained rate of foreground InnerTube requests per second (`0.1..=20.0`). Bursts of 16 go through at once, playback first. Prefetching a video somebody is about to open counts towards it, and is left out when less than half of the burst is left. | `2.0` | No |
| `TUBE_BACKGROUND_RPS` | Background feed-poller token-bucket rate (`0.05..=5.0`). | `0.2` | No |
| `TUBE_FEED_POLL_MINUTES` | Base warm channel poll cadence in minutes (`15..=720`; auto-scales gently above 150 active channels). | `60` | No |

### Inbound Webhooks

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `MCHUB_SEERR_WEBHOOK_SECRET` | Shared secret for `POST /api/hub/webhooks/seerr`. Fails closed (`503`) when unset; rate-limited per IP. | — (disabled) | **Yes** |
| `MCHUB_INGEST_WEBHOOK_SECRET` | Shared secret for batched "Just Added" posts at `POST /api/hub/webhooks/just-added`. Fails closed (`503`) when unset; rate-limited per IP. | — (disabled) | **Yes** |
| `MCHUB_INGEST_DEBOUNCE_SECS` | Debounce window in seconds before flushing batched "Just Added" Library Bot posts (clamped `1..=300`). | `12` | No |
| `MCHUB_UPDATE_WEBHOOK_SECRET` | Optional HMAC-SHA256 secret for GitHub `release` webhooks at `POST /api/hub/webhooks/github-release`. Fails closed (`503`) when unset. | — (disabled) | **Yes** |

#### Configuring Inbound Webhooks

Both `POST /api/hub/webhooks/seerr` and `POST /api/hub/webhooks/just-added` verify secrets in constant time and reject `?secret=` query parameters (`401 Unauthorized`) so secrets are never logged by reverse proxies. Both enforce per-IP sliding-window limits (`60` requests / `60s` and `10` failed auth attempts / `60s`).

Send the secret using **any one** of:
- `X-McHub-Secret: <secret>` header
- `X-McHub-Webhook-Secret: <secret>` header
- `Authorization: Bearer <secret>` header
- HTTP Basic authentication password (`Authorization: Basic ...`, username ignored)

Quick setup by service:

- **Seerr (or Jellyseerr):**
  - **Endpoint:** `POST https://hub.example.com/api/hub/webhooks/seerr`
  - **Setup:** **Settings → Notifications → Webhook**
  - **Auth:** Set **Authorization Header** to `Bearer <MCHUB_SEERR_WEBHOOK_SECRET>`.
- **Jellyfin Webhook Plugin:**
  - **Endpoint:** `POST https://hub.example.com/api/hub/webhooks/just-added`
  - **Event:** Add a **Generic Destination** and enable **Item Added** for Movies and Episodes.
  - **Auth:** Add custom request header `X-McHub-Webhook-Secret` (or `X-McHub-Secret`) set to `<MCHUB_INGEST_WEBHOOK_SECRET>`.
- **Sonarr & Radarr:**
  - **Endpoint:** `POST https://hub.example.com/api/hub/webhooks/just-added` (`POST`)
  - **Event:** **Settings → Connect → Add → Webhook** → enable **On Import** / **On File Import** (or **On Download**).
  - **Auth:** Enter any placeholder **Username** (e.g., `mchub`) and paste `<MCHUB_INGEST_WEBHOOK_SECRET>` into **Password** (sent via HTTP Basic auth).
- **GitHub Release Webhook (Internal Updater):**
  - **Endpoint:** `POST https://hub.example.com/api/hub/webhooks/github-release`
  - **Event:** `release` events for the repository matching `MCHUB_UPDATE_REPO`.
  - **Auth:** Verified via `X-Hub-Signature-256` against `MCHUB_UPDATE_WEBHOOK_SECRET`, rate-limited per IP, deduplicated by `X-GitHub-Delivery`, and triggers a coalesced background update check (`202 Accepted`).

### Outbound Admin Alert Webhooks

Alerts fire on new issues, `Outage` severity reports, and when an issue's `Me too` votes reach `MCHUB_ALERT_VOTE_THRESHOLD`.

- **Durable queue & dedupe:** Every outbound alert (including test alerts from `POST /api/hub/admin/alerts/test`) is queued in SQLite's `alert_outbox` table per configured channel and deduplicated while pending.
- **Concurrency & backoff:** Delivered independently with bounded concurrency (`4` concurrent requests, `10s` per-request timeout), deterministic exponential backoff (`30s`, `2m`, `8m`, `30m`, `2h`, capped at `6` attempts), and HTTP `429 Retry-After` handling.
- **Redaction & pruning:** `last_error` strips URLs and secrets; delivered rows older than `30` days are pruned automatically.
- **Ops visibility:** Pending queue depth, 24h failures, and last sanitized error appear in the Admin Operations drawer (`GET /api/hub/admin/ops-status`).

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `MCHUB_ALERT_DISCORD_WEBHOOK_URL` | Discord incoming webhook URL. | — | **Yes** |
| `MCHUB_ALERT_NTFY_URL` | ntfy topic URL. Treat public `ntfy.sh` topic URLs as secret (use a long random topic or self-hosted ntfy). | — | No |
| `MCHUB_ALERT_NTFY_TOKEN` | Optional Bearer token for authenticated ntfy servers. | — | **Yes** |
| `MCHUB_ALERT_PUSHOVER_TOKEN` | Pushover application API token (requires `MCHUB_ALERT_PUSHOVER_USER`). | — | **Yes** |
| `MCHUB_ALERT_PUSHOVER_USER` | Pushover user or group key. | — | **Yes** |
| `MCHUB_PUSHOVER_API_URL` | Optional override for the Pushover API endpoint. | `https://api.pushover.net/1/messages.json` | No |
| `MCHUB_ALERT_GOTIFY_URL` | Gotify base URL (requires `MCHUB_ALERT_GOTIFY_TOKEN`). | — | No |
| `MCHUB_ALERT_GOTIFY_TOKEN` | Gotify application token (`X-Gotify-Key`). | — | **Yes** |
| `MCHUB_ALERT_TELEGRAM_BOT_TOKEN` | Telegram Bot API token (requires `MCHUB_ALERT_TELEGRAM_CHAT_ID`). | — | **Yes** |
| `MCHUB_ALERT_TELEGRAM_CHAT_ID` | Telegram target chat or channel ID. | — | No |
| `MCHUB_TELEGRAM_API_BASE` | Optional override for the Telegram Bot API base URL. | `https://api.telegram.org` | No |
| `MCHUB_ALERT_VOTE_THRESHOLD` | `Me too` vote count that triggers a one-shot vote-spike alert (clamped `2..=100`). | `3` | No |

### Rate Limits

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `MCHUB_CHAT_RATE_LIMIT_MAX` | Max chat messages per non-admin user per window (clamped `1..=120`). | `8` | No |
| `MCHUB_CHAT_RATE_LIMIT_WINDOW_SECS` | Chat rate-limit sliding window in seconds (clamped `1..=3600`). | `15` | No |
| `MCHUB_ISSUE_RATE_LIMIT_MAX` | Max new issue reports per non-admin user per window (clamped `1..=100`). | `10` | No |
| `MCHUB_ISSUE_RATE_LIMIT_WINDOW_SECS` | Issue creation rate-limit window in seconds (clamped `10..=86400`). | `600` | No |

### Scheduled & Off-Site S3 Backups

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `MCHUB_BACKUP_ENABLED` | Enable automatic online SQLite `VACUUM INTO` backups. | `true` | No |
| `MCHUB_BACKUP_INTERVAL_HOURS` | Hours between scheduled backups (clamped `1..=168`). | `6` | No |
| `MCHUB_BACKUP_RETAIN_COUNT` | Number of most recent local backup files retained before pruning (clamped `1..=365`). | `14` | No |
| `MCHUB_BACKUP_S3_ENDPOINT` | Optional S3-compatible endpoint URL for AWS SigV4 uploads (AWS S3, R2, B2, MinIO). | — (disabled) | No |
| `MCHUB_BACKUP_S3_BUCKET` | Target bucket name (`3..=63` lowercase ASCII letters, digits, `-`, or `.`). | — | No |
| `MCHUB_BACKUP_S3_REGION` | AWS SigV4 signing region for S3 uploads. | `us-east-1` | No |
| `MCHUB_BACKUP_S3_PREFIX` | Optional object key prefix prepended to uploaded backup filenames. | `mchub-backups/` | No |
| `MCHUB_BACKUP_S3_ACCESS_KEY_ID` | Access key ID used to sign off-site S3 requests. | — | **Yes** |
| `MCHUB_BACKUP_S3_SECRET_ACCESS_KEY` | Secret access key used to sign off-site S3 requests. | — | **Yes** |
| `MCHUB_BACKUP_S3_PATH_STYLE` | Use path-style S3 URLs (`true` for MinIO/R2/B2/IP endpoints; `false` for virtual-hosted style). | `true` | No |
| `MCHUB_BACKUP_S3_RETAIN_COUNT` | Number of most recent remote `mchub-backup-*.sqlite` objects kept in S3 (clamped `1..=365`). | `MCHUB_BACKUP_RETAIN_COUNT` (`14`) | No |

- **S3 all-or-nothing rule & local fallback:** When any S3 variable is set, `ENDPOINT`, `BUCKET`, `ACCESS_KEY_ID`, and `SECRET_ACCESS_KEY` are all required. Local snapshots are always preserved if a remote upload fails.
- **Pre-migration safety:** Neither local nor remote S3 rotation ever prunes `pre-migration-*` snapshots, health probes, or out-of-prefix keys.

### Browser Web Push (VAPID)

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `MCHUB_WEB_PUSH_ENABLED` | Enable RFC 8291 (`aes128gcm`) / RFC 8292 (VAPID ES256) background push under **Account → Notifications** (requires HTTPS; subscriptions encrypted at rest and pruned on HTTP `404`/`410`). | `false` | No |
| `MCHUB_VAPID_PUBLIC_KEY` | Optional unpadded base64url 65-byte P-256 public key (must pair with `MCHUB_VAPID_PRIVATE_KEY`; auto-generates `$MCHUB_DATA_DIR/vapid.key`, mode `0600`, if both omitted). | Auto-generated | No |
| `MCHUB_VAPID_PRIVATE_KEY` | Optional unpadded base64url 32-byte P-256 private scalar paired with `MCHUB_VAPID_PUBLIC_KEY`. | Auto-generated | **Yes** |
| `MCHUB_VAPID_SUBJECT` | Contact URI included in VAPID JWT `sub` (`mailto:...` or `https://...`). | HTTPS `MCHUB_PUBLIC_URL` or `mailto:admin@localhost` | No |

### Data Retention

Daily bounded-batch pruning windows (in days):

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `MCHUB_RETENTION_NOTIF_READ_DAYS` | Days to retain read in-app notifications (clamped `1..=3650`). | `90` | No |
| `MCHUB_RETENTION_NOTIF_UNREAD_DAYS` | Days to retain unread in-app notifications (clamped `1..=3650`). | `180` | No |
| `MCHUB_RETENTION_AUDIT_DAYS` | Days to retain admin audit log entries (clamped `7..=3650`). | `365` | No |
| `MCHUB_RETENTION_DRAFT_DAYS` | Days to retain inactive unsent drafts (clamped `1..=365`). | `30` | No |
| `MCHUB_RETENTION_DEVICE_DAYS` | Days to retain stale connected-device presence rows (clamped `1..=3650`). | `90` | No |

### Internal Updater

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `MCHUB_UPDATE_MODE` | Execution mode: `systemd`, `container`, `managed`, `notify`, or `off`. | `notify` | No |
| `MCHUB_UPDATE_REPO` | GitHub repository (`owner/repo`) queried for Stable and Nightly releases. | `McEveritts/McHub` | No |
| `MCHUB_UPDATE_ALLOWED_AUTHORS` | Comma-separated GitHub logins permitted as release authors. | `McEveritts,github-actions[bot]` | No |
| `MCHUB_UPDATE_GITHUB_TOKEN` | Optional GitHub token for authenticated release checks/downloads (avoids anonymous API rate limits). | — | **Yes** |
| `MCHUB_UPDATE_CHECK_INTERVAL_HOURS` | Hours between background GitHub release checks. | `12` | No |
| `MCHUB_UPDATE_ROOT_DIR` | Installation root holding release slots plus `current`/`previous` symlinks (`systemd` mode). | `/opt/mchub` | No |
| `MCHUB_UPDATE_STATE_DIR` | Privileged worker state directory for locks, history, and logs (`systemd` mode). | `/var/lib/mchub-updater` | No |
| `MCHUB_UPDATE_SERVICE_NAME` | `systemd` unit name restarted on update or rollback (without `.service`). | `mchub` | No |
| `MCHUB_UPDATE_ALLOW_UI_DOWNGRADE` | Reserved setting for UI downgrades; use CLI `release apply --tag <tag> --force` or `rollback` for cross-version downgrades. | `false` | No |
| `MCHUB_UPDATE_REQUIRE_PROVENANCE` | Require GitHub build provenance attestation verification before applying a downloaded release. | `false` | No |
| `MCHUB_UPDATE_REQUIRE_PASSWORD` | Require re-entering the admin password when triggering an update or rollback from the UI. | `false` | No |
| `MCHUB_UPDATE_AUTO_WINDOW` | Optional daily UTC maintenance window (`HH:MM-HH:MM`, overnight wrap supported e.g. `23:00-02:00`) for automatic upgrades in `systemd` mode. See rules below. | — (manual) | No |
| `MCHUB_UPDATE_SIGNATURE` | Minisign verification policy over `sha256sums.txt`: `auto`, `required`, or `off`. See Minisign details below. | `auto` | No |
| `MCHUB_UPDATE_TRUSTED_KEYS` | Optional comma- or newline-separated base64 Minisign public keys for forks or custom `MCHUB_UPDATE_REPO`. | Built-in Slot 1 | No |
| `MCHUB_UPDATE_CONTAINER_HOOK_URL` | Optional env-only HTTP(S) webhook URL enabling one-click updates in `container` mode. See hook security below. | — (disabled) | **Yes** |
| `MCHUB_UPDATE_CONTAINER_HOOK_TOKEN` | Optional secret token for `MCHUB_UPDATE_CONTAINER_HOOK_URL` (auth format depends on `MCHUB_UPDATE_CONTAINER_HOOK_KIND`). | — | **Yes** |
| `MCHUB_UPDATE_CONTAINER_HOOK_KIND` | Container update hook format: `watchtower`, `portainer`, or `generic`. | `generic` | No |

#### Automatic Maintenance Window (`MCHUB_UPDATE_AUTO_WINDOW`)
- Schedules the checker wake shortly after window start and bypasses stale release cache.
- Upgrade-only on the active channel in `systemd` mode; automatically skips downgrades, channel switches, non-additive schema changes, and tags whose previous `Apply` failed or rolled back.
- Displayed read-only with the next UTC start time in **Admin Operations → Updates**.

#### Container Update Hooks (`MCHUB_UPDATE_CONTAINER_HOOK_*`)
- Environment-only (never editable from or exposed to the UI beyond `host[:port]`) and ignored in `managed` mode.
- Allows private Docker/LAN IPs while blocking cloud IMDS (`169.254.0.0/16`, `fd00:ec2::254`), link-local (`fe80::/10`), multicast, unspecified ranges, and HTTP redirects.

| `MCHUB_UPDATE_CONTAINER_HOOK_KIND` | Token Authentication Sent |
| :--- | :--- |
| `watchtower` | `Authorization: Bearer <token>` |
| `portainer` | `X-API-Key: <token>` |
| `generic` | `X-McHub-Timestamp` + `X-McHub-Signature-256: sha256=<hex>` (HMAC-SHA256 over `"{timestamp}.{body}"`) |

---

## Health, Readiness & Metrics Probes

| Endpoint | Check | Auth | Default |
| :--- | :--- | :--- | :--- |
| `GET /api/hub/health` | Liveness (process HTTP loop; no disk/SQLite touch) | None | Enabled |
| `GET /api/hub/ready` | Readiness (SQLite `SELECT 1` + `$MCHUB_DIST_DIR/index.html`) | None | Enabled |
| `GET /metrics` | Prometheus text metrics | Direct loopback or `MCHUB_METRICS_TOKEN` | Disabled (`404`) |

- **`GET /api/hub/health` (Liveness):** Returns `200 OK` with `{"status":"ok","demo_mode":false}`. Use for liveness probes that only verify the server loop is alive.
- **`GET /api/hub/ready` (Readiness):** Returns `200 OK` with `{"status":"ready","checks":{"database":"ok","frontend":"ok"}}`, or `503 Service Unavailable` with `{"status":"not_ready","reason":"...","checks":{...}}` when degraded. Container `HEALTHCHECK` runs `mchub-server healthcheck` against `/api/hub/ready` (no `curl` required; [`docker-compose.yml`](../docker-compose.yml) inherits the image's `HEALTHCHECK`).
- **`GET /metrics` (Prometheus, opt-in):** Enable with `MCHUB_METRICS_ENABLED=true`. Exports build metadata (`mchub_build_info`), in-flight/total HTTP request counters by normalized route group and status class, request duration histograms, active WebSocket connections (`mchub_ws_connections_active`), `alert_outbox` row counts, native-player active handles/negotiations/errors, S3 backup uploads, and Web Push delivery counters.

---

## Backup & Restore

### How Backups Work

- **Scheduled local snapshots:** When `MCHUB_BACKUP_ENABLED=true` (the default), McHub writes consistent online SQLite `VACUUM INTO` snapshots to `$MCHUB_DATA_DIR/backups/mchub-backup-<YYYYMMDD-HHMMSS>-<id>.sqlite` (directory `0700`, files `0600`). On startup, McHub checks the newest backup timestamp and runs immediately or waits the remaining `MCHUB_BACKUP_INTERVAL_HOURS` so restarts neither starve nor duplicate backups.
- **On-demand & Admin UI downloads:** Trigger snapshots on demand (`POST /api/hub/admin/backups/run`) or download any listed snapshot from **Admin Operations → Backups** (`GET /api/hub/admin/backups/:name/download`, streamed with `Cache-Control: no-store` and audited).
- **Pre-migration & off-site S3 sync:** Before any SQLite schema upgrade, McHub writes `$MCHUB_DATA_DIR/backups/pre-migration-v<from>-to-v<to>-<YYYYMMDD-HHMMSS>-<id>.sqlite` (`0600`), which scheduled rotation never prunes. When off-site S3 is configured, snapshots upload via AWS SigV4 with `MCHUB_BACKUP_S3_RETAIN_COUNT` remote retention, round-trip test probes, and streamed Admin UI downloads.

> [!IMPORTANT]
> For complete disaster recovery, also back up off-host:
> - `$MCHUB_DATA_DIR/master.key` (if `MCHUB_SESSION_SECRET` is unset) or `$MCHUB_DATA_DIR/passphrase.salt` (if using a passphrase — without it, active encrypted tokens and Seerr links are invalidated and users simply sign in again)
> - `$MCHUB_DATA_DIR/uploads/issues/` (sanitized screenshot attachments)
> - Your `.env` or `/etc/mchub/mchub.env` configuration file

### Restoring a SQLite Backup

Use this procedure for either a scheduled backup (`mchub-backup-*.sqlite`) or a pre-migration rollback snapshot (`pre-migration-v<from>-to-v<to>-*.sqlite`). Prefix `cp`/`rm`/`chmod` commands with `sudo` when restoring under `/var/lib/mchub` on `systemd` installs.

1. **Stop the McHub server** cleanly so no writes are in flight:
   ```bash
   # systemd:
   sudo systemctl stop mchub
   # or Docker Compose:
   docker compose stop mchub
   ```
2. **Copy the current database aside** and remove WAL/SHM sidecar files:
   ```bash
   DATA_DIR=/var/lib/mchub  # or your Docker volume mount / ./data
   sudo cp "$DATA_DIR/mchub.sqlite" "$DATA_DIR/mchub.sqlite.pre-restore"
   sudo rm -f "$DATA_DIR/mchub.sqlite-wal" "$DATA_DIR/mchub.sqlite-shm"
   ```
3. **Replace `mchub.sqlite` with the chosen snapshot** (for a rollback, pick the matching `pre-migration-v<from>-to-v<to>-*.sqlite` file and revert to the previous binary/image) and preserve `0600` permissions:
   ```bash
   sudo cp "$DATA_DIR/backups/mchub-backup-YYYYMMDD-HHMMSS-xxxxxx.sqlite" "$DATA_DIR/mchub.sqlite"
   # Or for an upgrade rollback:
   # sudo cp "$DATA_DIR/backups/pre-migration-v<from>-to-v<to>-YYYYMMDD-HHMMSS-xxxxxx.sqlite" "$DATA_DIR/mchub.sqlite"
   sudo chmod 0600 "$DATA_DIR/mchub.sqlite"
   # On systemd, ensure ownership matches the service user:
   sudo chown mchub:mchub "$DATA_DIR/mchub.sqlite"
   ```
4. **Start McHub** and confirm `/api/hub/ready` returns `200`:
   ```bash
   sudo systemctl start mchub
   # or: docker compose start mchub
   curl -fsS http://127.0.0.1:8080/api/hub/ready
   ```

---

## Upgrading

SQLite schema changes are versioned with `PRAGMA user_version` (current latest: **`14`**) and apply automatically on startup inside a transaction:

- **Automatic pre-migration backup:** Before migrating an existing database, McHub writes a consistent `VACUUM INTO` snapshot to `$MCHUB_DATA_DIR/backups/pre-migration-v<from>-to-v<to>-<YYYYMMDD-HHMMSS>-<id>.sqlite` (`0600`).
- **Downgrade refusal:** If `mchub.sqlite` has a `PRAGMA user_version` newer than the binary supports, `mchub-server` refuses to start rather than corrupt data. To roll back across a breaking schema change, restore the matching `pre-migration-*.sqlite` snapshot using [Restoring a SQLite Backup](#restoring-a-sqlite-backup) before starting the older release.
- **Additive migration compatibility:** Since `v0.1.8`, a binary still opens a newer database whose recorded minimum reader version it meets (additive migrations v13 and v14 keep `MIN_READER_SCHEMA_VERSION = 10`).

Upgrade steps:

1. Review [`CHANGELOG.md`](../CHANGELOG.md) for any breaking configuration or deployment changes.
2. *(Optional)* Trigger an on-demand SQLite backup from **Admin Operations → Backups** (McHub also takes an automatic pre-migration snapshot whenever a schema migration runs).
3. Update **both** `mchub-server` and `./dist/` together so the frontend matches the server API contract:
   - **Admin Operations → Updates (in-app):** Check the **Update readiness** checklist (`GET /api/hub/admin/updates/readiness`) and **Minisign signature** badge. Trigger one-click apply on `systemd` release-slot installs or `container` installs with `MCHUB_UPDATE_CONTAINER_HOOK_URL` (with optional step-up password confirmation); container installs also show a copyable rollback `docker pull` command.
   - **Docker Compose:** Pull or rebuild and recreate the container (`docker compose pull && docker compose up -d`, or `docker compose up -d --build`). Your `/data` volume is preserved automatically.
   - **`systemd` / tarball:** Stop `mchub`, replace `/opt/mchub/mchub-server` and `/opt/mchub/dist`, and start `mchub`.
4. Verify `GET /api/hub/ready` returns `200` and inspect logs (`journalctl -u mchub -n 50` or `docker compose logs --tail 50 mchub`).

### Release Signature Verification (Minisign)

Official McHub releases from `>= 0.1.9-0` onward ship a detached classic Minisign v1 signature (`sha256sums.txt.minisig`, capped at `4 KiB`) over the exact raw bytes of `sha256sums.txt`. Signatures are created in GitHub Actions with `minisign 0.12` and a trusted comment binding `tag` and `channel` (`mchub release tag=... channel=...`).

| Slot | Key ID | Public Key |
| :--- | :--- | :--- |
| Slot 1 (Production) | `9CFA27F557C005AA` | `RWSqBcBX9Sf6nFKNRkWKNes3zZc0W15Lk48DEgkgoy+1lNo6x639EIjt` |
| Slot 2 | — | Reserved for future key rotation |

- **Upgrade transition:** `v0.1.8` binaries ignore `.minisig` assets (`UPDATER_PROTOCOL_VERSION = 1`). Under `MCHUB_UPDATE_SIGNATURE=auto`, official-repo releases `>= 0.1.9-0` (including `0.1.9-nightly.*`) must carry a valid signature matching a trusted key and trusted comment, while legacy `< 0.1.9-0` releases remain SHA-256 verified. Optional GitHub build provenance verification (`MCHUB_UPDATE_REQUIRE_PROVENANCE=true`) is available as an additional layer.

---

## Security Architecture Notes

### Fail-Closed Auth & Demo Mode Guard
- **Fail closed:** When `MCHUB_DEMO_MODE=false` (default) and `JELLYFIN_URL` is unset or unreachable, sign-in fails closed (`503`/`502`).
- **Demo Mode guard:** `MCHUB_DEMO_MODE=true` refuses to start on any non-loopback `MCHUB_BIND` unless `MCHUB_DEMO_ALLOW_PUBLIC=true` is explicitly set.

### Credential Encryption & File Permissions
- **Encrypted upstream tokens:** Plaintext passwords are used strictly in memory during sign-in and discarded immediately. Jellyfin tokens and Seerr cookies are encrypted at rest with AES-256-GCM (random 96-bit nonce per write) using a 64-hex key, an Argon2id passphrase (`>= 32` chars + persisted `$MCHUB_DATA_DIR/passphrase.salt`; legacy HKDF-SHA256 and SHA-256 ciphertexts still decrypt on read), or auto-generated `$MCHUB_DATA_DIR/master.key`.
- **Strict Unix permissions:** `$MCHUB_DATA_DIR`, `backups/`, and `uploads/issues/` are tightened to `0700`; `mchub.sqlite` (`-wal`/`-shm`), `master.key`, `passphrase.salt`, backups, and screenshots are tightened to `0600`.

### Trusted Proxies, CSRF/CSWSH & Strict CSP
- **Trusted-proxy CIDR handling:** When `MCHUB_TRUST_PROXY=true`, McHub honors `X-Forwarded-*`, `X-Real-IP`, and `Forwarded` headers only from direct peers matching `MCHUB_TRUSTED_PROXIES` (default `127.0.0.0/8,::1/128`), strips them from untrusted peers, and walks `X-Forwarded-For` right-to-left to select the right-most untrusted client hop.
- **CSRF & CSWSH protection:** State-changing `/api/hub/*` routes and `/api/hub/ws` upgrades validate `Origin`/`Referer` against `MCHUB_PUBLIC_URL` and request `Host` (plus `X-Forwarded-Host` from trusted proxies).
- **Strict CSP:** Every route serves `style-src 'self'`, `script-src 'self' 'wasm-unsafe-eval'`, `frame-src 'none'`, `frame-ancestors 'none'`, `X-Frame-Options: DENY`, `img-src 'self' data: blob:`, and origin-scoped `connect-src 'self' ws(s)://<public_origin>` (no bare `ws:`/`wss:` wildcards and zero `'unsafe-inline'` exceptions).

### Session Revalidation, Revocation & Upstream Isolation
- **Periodic Jellyfin revalidation:** Active sessions are revalidated against Jellyfin `/Users/Me` every 15 minutes (on `/api/hub/auth/me`, `/api/hub/auth/sessions*`, WebSocket upgrades, and `/api/hub/admin/*`), revoking disabled/expired accounts and syncing admin role changes. Operations using `JELLYFIN_API_KEY` force a fresh caller token revalidation first so a revoked user or demoted admin can never be masked by the service key.
- **Self-service session management:** Users can inspect active sessions (device label, throttled last-seen time, and `/24` or `/48` truncated IP prefix — never raw tokens) and revoke individual sessions or sign out all other devices under **Account → Signed-in sessions** (`GET /api/hub/auth/sessions`, `DELETE /api/hub/auth/sessions/:id`, `POST /api/hub/auth/sessions/revoke-others`). Revoked sessions lose WebSockets immediately (close code `4001`) and receive `401 Unauthorized` on their next request.
- **Per-user token isolation:** Native Library, Play on TV, Live TV EPG Guide, and Remote Subtitle endpoints authenticate upstream strictly with the caller's own Jellyfin token (never `JELLYFIN_API_KEY`) so Jellyfin parental controls, library permissions, and subtitle policies are enforced upstream.
- **Zero-iframe Native Requests & TMDB proxy:** `/requests` renders natively in Leptos WASM over same-origin `/api/hub/requests/*` and `/api/hub/seerr/*` endpoints with zero iframes or third-party scripts. McHub's session cookie is never forwarded upstream, each user's Seerr `connect.sid` jar (including rotated cookies and `XSRF-TOKEN`) is encrypted per session in SQLite, upstream Seerr URLs are never leaked in errors, and TMDB artwork is served through an allowlisted, magic-byte-verified raster-only proxy (`GET /api/hub/requests/image/{size}/{file}`, `4 MiB` cap, `CORP: same-origin`, `nosniff`, SVG rejected).

### Multi-Bucket Rate Limiting & Moderation
- **Auth & webhook rate limits:** Login, Seerr connect, and Quick Connect enforce three independent sliding-window buckets (per IP, per IP+account, and per account across IPs) with per-IP distinct-account caps and fail-closed eviction protection. Inbound webhooks enforce per-IP request and auth-failure limits; chat send/edit, message reporting (`POST /api/hub/chat/messages/:id/report`), issue creation, reporter severity changes, and screenshot uploads enforce per-user limits.
- **Timeouts, bans & audited moderation:** Active timeouts (`ensure_not_muted`) block chat messages, thread replies, edits, reactions, issue creation, issue comments, and screenshot uploads. Admins can review/resolve reported messages (`GET /api/hub/admin/reports`, `POST /api/hub/admin/reports/:id/resolve`), suspend/unban accounts (`GET`/`POST /api/hub/admin/bans`, `DELETE /api/hub/admin/bans/:user_id`, immediately revoking all sessions and closing WebSockets with `4001`), and bulk-purge a user's messages (`POST /api/hub/admin/users/:id/purge-messages`), with every action audited.

To report a security issue privately, see [`SECURITY.md`](../SECURITY.md).
