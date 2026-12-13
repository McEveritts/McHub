<img src="assets/icon.svg" width="56" height="56" alt="McHub logo">

# McHub

**McHub** (e.g., `https://hub.example.com`) is a self-hosted Rust + WebAssembly community hub built around **Jellyfin** accounts, styled to match **AetherFlow UI v2 ("Softened A")** — flat fill-first surfaces, zero gradients/glass/page-shadows, self-hosted `AF Inter` variable typography, 24×24 Lucide stroke icons, strict CSP (`style-src 'self'`), and full dark/light theme parity.

## Features

- **Jellyfin single sign-on & library hub (`/`)** — Users sign in with their real Jellyfin credentials (`Users/AuthenticateByName`). Plaintext passwords are never stored; upstream Jellyfin tokens are encrypted at rest with AES-256-GCM inside SQLite (`WAL` mode) behind an `HttpOnly; SameSite=Lax` opaque session cookie. Displays instant library search, Continue Watching (with progress meters), Recently Added Movies & TV Shows, Live TV (`Now / Up Next` progress), Coming Soon drops, one-click in-app playback (with "Open in Jellyfin" preserved as a secondary link when configured), and jumps into chat or problem reporting.
- **Native in-app video player (`/watch/{item_id}`)** — Play movies, TV episodes (resolving series and seasons automatically), and live TV right inside McHub without exposing Jellyfin tokens to the browser. Includes a live watch-party chat panel for the title's default channel (highlighting messages about the current title or series, tagging outbound posts, and turning leading `[m:ss]`/`[h:mm:ss]` tags into click-to-seek timestamps) and a one-click **Report a problem** action that pauses playback and opens Help & Fixes prefilled with the current title, position (or live channel/programme), and recent playback diagnostics. See [`docs/NATIVE_PLAYER.md`](docs/NATIVE_PLAYER.md) for the full contract.
- **Real-time multi-device continuity (`/api/hub/sync` & `/api/hub/ws`)** — Pick up right where you left off across desktop, phone, tablet, or foldable. Persists and live-syncs active pages, channels, threads, filters, dark/light theme, `Aa` comfort text size, connected device presence (**Live device mirror**), and unsent chat/report drafts in real time.
- **Plain-English readability & foldable support (Ages 13–80+)** — Friendly navigation (**Home**, **Requests**, **Chat**, **Help & Fixes**, **TV & App Setup**), `Aa` comfort large-text toggle, `>= 48px` touch targets, 5-tab mobile bottom dock with bottom-sheet drawers (`320px–599px`), and crease-aware 2-pane master–detail layouts for book foldables including **Samsung Galaxy Z Fold 8 Ultra** and **Apple iPhone Duo** (`horizontal-viewport-segments: 2` & `vertical-viewport-segments: 2`).
- **Native Requests (`/requests`, Seerr v3+)** — Discover trending, popular, and upcoming movies and TV shows, search live, inspect full cast/availability details, submit **Standard and 4K** movie requests or granular **TV season picker** requests, track **My Requests**, and triage the **Admin Queue** (Approve, Decline, Retry, Delete) natively inside McHub's Leptos UI — with zero iframes, zero proxied third-party JavaScript, strict `frame-src 'none'` CSP, per-user encrypted Seerr cookie jars, and a raster-only allowlisted TMDB artwork proxy. See [`docs/NATIVE_REQUESTS.md`](docs/NATIVE_REQUESTS.md) for the full contract.
- **Real-time community chat (`/discuss`)** — Built-in chat tied directly to Jellyfin identities, with admin-managed channels (defaulting to `TV shows`, `Movies`, and `Live TV` with custom creation, icon selection, reordering, and archiving), headline topics, Discord-style reply threads, show/movie/channel tags, spoiler blocks, `@mentions`, emoji reactions, persistent unread state, live WebSocket presence/typing, and cross-device draft syncing.
- **Guided Help & Fixes (`/issues`) & Admin Operations** — Everyday problem reporting with device picker, live catalog autocomplete, active stream auto-detection, duplicate report suggestions, `Me too` confirmation voting, EXIF-stripped screenshot uploads, humanized transcode diagnostics, and an Admin Operations drawer (live stream pulse, device insights, moderation, webhook alerts, and rotating SQLite `VACUUM INTO` backups).
- **TV & App Setup (`/guide`) & Connect a TV** — Step-by-step setup cards for Apple TV, Roku, Amazon Fire TV, Google TV & Android TV, iPhone & iPad, and Web Browser, with one-click watch address copy and 6-digit Jellyfin Quick Connect TV pairing.

## Screenshots

| Dark theme (Desktop) | Light theme (Desktop) |
| :---: | :---: |
| ![McHub Home in dark theme](docs/screenshots/home-dark.png) | ![McHub Home in light theme](docs/screenshots/home-light.png) |

| Community Chat (`/discuss`) | Help & Fixes (`/issues`) |
| :---: | :---: |
| ![McHub Community Chat with channels, media tags, and reply threads](docs/screenshots/discuss-desktop.png) | ![McHub Help & Fixes workflow](docs/screenshots/issues-desktop.png) |

<p align="center">
  <img src="docs/screenshots/mobile-dock.png" alt="McHub mobile layout with 5-tab bottom navigation dock" width="320" />
</p>

## Workspace layout

- [`crates/mchub-models`](crates/mchub-models) — Shared `serde` DTOs, validation bounds, and canonical enums compiled for both native and `wasm32-unknown-unknown`.
- [`crates/mchub-server`](crates/mchub-server) — Axum 0.8 backend, bundled SQLite (`rusqlite` WAL), AES-256-GCM token vault, Jellyfin client, native Seerr v3+ Requests client & allowlisted TMDB artwork proxy, WebSocket chat broker, sync engine, and issue tracker API.
- [`crates/mchub-web`](crates/mchub-web) — Leptos 0.8 CSR WebAssembly SPA styled via [`styles/mchub.css`](styles/mchub.css).
- [`deploy/`](deploy) — Hardened `systemd` unit ([`mchub.service`](deploy/mchub.service)) and reverse-proxy templates ([`Caddyfile.example`](deploy/Caddyfile.example), [`nginx.conf.example`](deploy/nginx.conf.example)).
- [`scripts/`](scripts) — `build.sh` (full WASM + native release build), `dev.sh` (local runner with optional `--demo`), and `finalize_dist.py` (Trunk CSP post-build hook).
- [`ARCHITECTURE.md`](ARCHITECTURE.md) — Complete HTTP/WebSocket API contract, module map, and AetherFlow UI v2 CSS vocabulary.

## Quickstart

### Option 1: Docker & Docker Compose (Recommended)

1. Copy [`.env.example`](.env.example) to `.env` and set your `MCHUB_PUBLIC_URL`, `JELLYFIN_URL`, and optional `JELLYSEERR_URL`:
   ```bash
   cp .env.example .env
   ```
2. Build and start the container:
   ```bash
   docker compose up -d
   ```
   [`docker-compose.yml`](docker-compose.yml) maps `127.0.0.1:8080:8080` by default, mounts a persistent named volume at `/data`, runs as non-root UID `10001` with a read-only root filesystem, and health-checks `/api/hub/ready`.
3. Put a TLS-terminating reverse proxy ([`deploy/Caddyfile.example`](deploy/Caddyfile.example) or [`deploy/nginx.conf.example`](deploy/nginx.conf.example)) in front of `127.0.0.1:8080`, then set `MCHUB_TRUST_PROXY=true` in `.env` (and add your proxy IP or Docker bridge subnet to `MCHUB_TRUSTED_PROXIES` if the proxy connects from a non-loopback address) and restart (`docker compose up -d`).

> **Note:** Inside Docker, `docker-compose.yml` overrides `MCHUB_BIND=0.0.0.0:8080`, `MCHUB_DATA_DIR=/data`, and `MCHUB_DIST_DIR=/app/dist` so the host loopback port mapping works seamlessly with `.env.example`.

### Option 2: Local first test from source (Demo Mode — no Jellyfin required)

Prerequisites: Rust stable with `wasm32-unknown-unknown`, [`trunk`](https://trunkrs.dev/), and Python 3.

```bash
./scripts/dev.sh --demo
```

Open `http://127.0.0.1:8080` and sign in with a demo account:
- Members: `alex` / `demo` (`Alex Rivera`), `sam` / `demo` (`Sam Chen`)
- Administrator: `admin` / `admin` (display name `Taylor (Admin)`)

Demo mode ships a deterministic Jellyfin catalog, flat poster placeholders, seeded `#tv`/`#movies`/`#live-tv` discussions, sample issue reports, and a stateful in-memory Native Requests catalog at `/requests` (with Standard & 4K toggles, TV season picker, rolling quotas, and admin approval queue). McHub refuses to start with `MCHUB_DEMO_MODE=true` on any non-loopback `MCHUB_BIND` address unless `MCHUB_DEMO_ALLOW_PUBLIC=true` is also set. **Never enable demo mode on a production deployment.**

### Option 3: Bare-metal Linux with `systemd`

1. Build from source (`./scripts/build.sh`) or extract a release tarball from GitHub Releases.
2. Create a dedicated system user and install the binary + `./dist` bundle:
   ```bash
   sudo useradd --system --home-dir /var/lib/mchub --shell /usr/sbin/nologin mchub
   sudo install -d -m 0755 /opt/mchub
   sudo install -m 0755 target/release/mchub-server /opt/mchub/mchub-server
   sudo cp -r dist /opt/mchub/dist
   ```
3. Configure `/etc/mchub/mchub.env` (restrict permissions so secrets are not world-readable):
   ```bash
   sudo install -d -m 0750 -o root -g mchub /etc/mchub
   sudo install -m 0640 -o root -g mchub .env.example /etc/mchub/mchub.env
   ```
   Edit `/etc/mchub/mchub.env` to set `MCHUB_DATA_DIR=/var/lib/mchub`, `MCHUB_DIST_DIR=/opt/mchub/dist`, `MCHUB_PUBLIC_URL`, `JELLYFIN_URL`, and any optional integrations. Keep `MCHUB_BIND=127.0.0.1:8080`.
4. Install and start the hardened unit from [`deploy/mchub.service`](deploy/mchub.service):
   ```bash
   sudo install -m 0644 deploy/mchub.service /etc/systemd/system/mchub.service
   sudo systemctl daemon-reload
   sudo systemctl enable --now mchub
   sudo systemctl status mchub
   ```
5. Front `127.0.0.1:8080` with Caddy ([`deploy/Caddyfile.example`](deploy/Caddyfile.example)) or Nginx ([`deploy/nginx.conf.example`](deploy/nginx.conf.example)) for HTTPS at `https://hub.example.com`, and set `MCHUB_TRUST_PROXY=true` in `/etc/mchub/mchub.env` (`MCHUB_TRUSTED_PROXIES` defaults to `127.0.0.0/8,::1/128`, which already matches a local reverse proxy).

## Configuration Reference

McHub loads environment variables from the process environment and an optional `.env` file in the working directory (`dotenvy`). Every environment variable read by `mchub-server` is listed below.

### Core Server, Security & Sessions

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `MCHUB_BIND` | Socket address and port to listen on. Keep `127.0.0.1:8080` behind a local reverse proxy; Docker sets `0.0.0.0:8080` inside the container. | `127.0.0.1:8080` (Docker: `0.0.0.0:8080`) | No |
| `MCHUB_PUBLIC_URL` | External `http`/`https` origin used for CSRF checks, `Secure` cookies, CSP `connect-src`, and outbound alert links (e.g. `https://hub.example.com`). Logs a startup warning if unset; always set explicitly behind HTTPS. | `http://<bind>` (`0.0.0.0` / `::` maps to `localhost`) | No |
| `MCHUB_DATA_DIR` | Directory for `mchub.sqlite`, auto-generated `master.key` (or `passphrase.salt` in passphrase mode), `uploads/issues/`, and `backups/`. Tightened to `0700` on Unix. | `./data` (Docker: `/data`) | No |
| `MCHUB_DIST_DIR` | Directory containing the compiled WASM frontend (`trunk build --release`). | `./dist` (Docker: `/app/dist`) | No |
| `MCHUB_SESSION_SECRET` | Optional AES-256-GCM token vault key. Accepts **exactly 64 hex chars** (32 raw bytes, e.g. `openssl rand -hex 32`) **or** a **passphrase >= 32 chars** (derived via Argon2id using a persisted random salt at `$MCHUB_DATA_DIR/passphrase.salt`, mirrored into SQLite `app_settings` so restoring `mchub.sqlite` alone into a fresh data dir keeps session decryption working; legacy HKDF-SHA256 and SHA-256 ciphertexts still decrypt on read). Shorter values fail startup. If omitted, McHub generates `$MCHUB_DATA_DIR/master.key` (`0600`). | Auto-generated `master.key` | **Yes** |
| `MCHUB_SESSION_TTL_HOURS` | Session cookie lifetime in hours (clamped `1..=720`). | `168` (7 days) | No |
| `MCHUB_TRUST_PROXY` | Honor `X-Forwarded-Proto`, `X-Forwarded-Host`, `X-Real-IP`, `X-Forwarded-For`, and `Forwarded` headers **only** when the direct peer IP matches `MCHUB_TRUSTED_PROXIES` (headers from untrusted peers are stripped). Enable only behind your own reverse proxy. | `false` | No |
| `MCHUB_TRUSTED_PROXIES` | Comma-separated IP addresses or CIDRs (IPv4/IPv6) trusted as reverse proxies when `MCHUB_TRUST_PROXY=true`. Ignored when `MCHUB_TRUST_PROXY=false`. | `127.0.0.0/8,::1/128` | No |
| `MCHUB_DEMO_MODE` | Opt-in mock mode without live Jellyfin/Jellyseerr (`alex`/`demo`, `sam`/`demo`, `admin`/`admin` as `"Taylor (Admin)"`). Refuses non-loopback binds unless `MCHUB_DEMO_ALLOW_PUBLIC=true`. Keep `false` in production. | `false` | No |
| `MCHUB_DEMO_ALLOW_PUBLIC` | Explicitly allows `MCHUB_DEMO_MODE=true` to start on a non-loopback `MCHUB_BIND` address (logs a warning). Leave `false` in production. | `false` | No |
| `RUST_LOG` | `tracing_subscriber` log filter expression. | `mchub_server=info,tower_http=info` | No |
| `MCHUB_LOG_FORMAT` | Server log renderer format: `compact`, `pretty`, or `json`. Every HTTP request attaches and echoes `x-request-id` (honoring sanitized inbound headers only from peers matching `MCHUB_TRUSTED_PROXIES` when `MCHUB_TRUST_PROXY=true`, else generating UUID v4). | `compact` | No |
| `MCHUB_METRICS_ENABLED` | Enable the Prometheus text-format scrape endpoint at `GET /metrics` (returns `404` when `false`). Without `MCHUB_METRICS_TOKEN`, only direct loopback scrapes carrying no forwarding headers (`Forwarded`, `X-Forwarded-*`, `X-Real-IP`, `Via`) are allowed (`403` otherwise, regardless of `MCHUB_TRUST_PROXY`). | `false` | No |
| `MCHUB_METRICS_TOKEN` | Optional bearer token (minimum **32 characters**) required (`Authorization: Bearer <token>`, constant-time SHA-256 comparison) to scrape `GET /metrics` when `MCHUB_METRICS_ENABLED=true`. | — (loopback only) | **Yes** |
| `MCHUB_UPDATE_AUTO_WINDOW` | Optional daily UTC maintenance window (`HH:MM-HH:MM`, overnight wrap supported e.g. `23:00-02:00`) for automatic upgrade-only applies on the active channel in `systemd` mode. Schedules the checker wake shortly after window start, bypasses stale release cache, and skips downgrades, channel switches, non-additive schema changes, and tags whose previous `Apply` failed or rolled back. Displayed read-only with next UTC start in Admin Operations → Updates. | — (manual) | No |
| `MCHUB_UPDATE_SIGNATURE` | Native Minisign signature verification policy over `sha256sums.txt` (`auto`, `required`, or `off`). In `auto`, official-repo releases at semver `>= 0.1.9-0` (including `0.1.9-nightly.*` and `0.1.9+`) must carry a valid `sha256sums.txt.minisig` signature matching a trusted key and `mchub release tag=... channel=...` trusted comment, while legacy `< 0.1.9-0` releases remain SHA-256 checksum-verified. | `auto` | No |
| `MCHUB_UPDATE_TRUSTED_KEYS` | Optional comma- or newline-separated Minisign public keys (base64) for forks or custom `MCHUB_UPDATE_REPO` deployments. When unset, the official repository uses the compiled-in production key (`9CFA27F557C005AA`). | Built-in Slot 1 | No |
| `MCHUB_UPDATE_CONTAINER_HOOK_URL` | Optional env-only HTTP(S) webhook URL enabling one-click updates in `container` mode (ignored in `managed` mode; never editable from or exposed to the UI beyond `host[:port]`). Allows private Docker/LAN IPs; blocks cloud IMDS (`169.254.0.0/16`, `fd00:ec2::254`), link-local (`fe80::/10`), multicast, and redirects. | — (disabled) | **Yes** |
| `MCHUB_UPDATE_CONTAINER_HOOK_TOKEN` | Optional secret token for `MCHUB_UPDATE_CONTAINER_HOOK_URL`: sent as `Authorization: Bearer` (`watchtower`), `X-API-Key` (`portainer`), or used to sign `X-McHub-Signature-256: sha256=<hex>` HMAC-SHA256 over `"{timestamp}.{body}"` with `X-McHub-Timestamp` (`generic`). | — | **Yes** |
| `MCHUB_UPDATE_CONTAINER_HOOK_KIND` | Container update hook format when `MCHUB_UPDATE_CONTAINER_HOOK_URL` is configured: `watchtower`, `portainer`, or `generic`. | `generic` | No |

### Upstream Media Services

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `JELLYFIN_URL` | Server-reachable Jellyfin base URL (e.g. `http://127.0.0.1:8096`). Required when `MCHUB_DEMO_MODE=false`. | — | No |
| `JELLYFIN_PUBLIC_URL` | Browser-facing Jellyfin URL for "Open in Jellyfin" links and TV Setup copy button (e.g. `https://watch.example.com`). | `JELLYFIN_URL` | No |
| `JELLYFIN_API_KEY` | Jellyfin API key used for `/Sessions` playback diagnostics, live Admin Pulse, and metadata refresh. | — | **Yes** |
| `JELLYSEERR_URL` | Server-reachable Seerr v3+ (or Jellyseerr) base URL (e.g. `http://127.0.0.1:5055`). Used exclusively server-side over `/api/v1/*`. | — | No |
| `JELLYSEERR_PUBLIC_URL` | Optional browser-facing Seerr URL for an external "Open in Seerr" link (e.g. admin settings). | — | No |
| `MCHUB_REQUESTS_IMAGE_UPSTREAM` | Optional TMDB artwork upstream mode for `GET /api/hub/requests/image/{size}/{file}`. Set to `seerr` to proxy allowlisted TMDB artwork via `{JELLYSEERR_URL}/imageproxy/tmdb/t/p/{size}/{file}`; default fetches directly from `https://image.tmdb.org/t/p/{size}/{file}`. | `tmdb` (direct) | No |
| `SONARR_URL` | Optional Sonarr base URL for the Home "Coming soon" TV calendar strip. | — | No |
| `SONARR_API_KEY` | Sonarr API key (required with `SONARR_URL`). | — | **Yes** |
| `RADARR_URL` | Optional Radarr base URL for the Home "Coming soon" movie calendar strip. | — | No |
| `RADARR_API_KEY` | Radarr API key (required with `RADARR_URL`). | — | **Yes** |

### Inbound Webhooks

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `MCHUB_SEERR_WEBHOOK_SECRET` | Shared secret for `POST /api/hub/webhooks/seerr`. Send via `X-McHub-Secret`, `X-McHub-Webhook-Secret`, `Authorization: Bearer <secret>`, or HTTP Basic password (`?secret=` query parameter is rejected). Endpoint fails closed (`503`) when unset and is rate-limited per IP. | — (disabled) | **Yes** |
| `MCHUB_INGEST_WEBHOOK_SECRET` | Shared secret for batched "Just Added" posts at `POST /api/hub/webhooks/just-added` (Jellyfin Webhook Plugin, Sonarr, Radarr). Accepts the same header/Basic auth methods as above (`?secret=` is rejected), fails closed (`503`) when unset, and is rate-limited per IP. | — (disabled) | **Yes** |
| `MCHUB_INGEST_DEBOUNCE_SECS` | Debounce window in seconds before flushing batched "Just Added" Library Bot posts (clamped `1..=300`). | `12` | No |
| `MCHUB_UPDATE_WEBHOOK_SECRET` | Optional HMAC-SHA256 secret for GitHub `release` webhooks at `POST /api/hub/webhooks/github-release` (verified via `X-Hub-Signature-256`, requires `repository.full_name` matching `MCHUB_UPDATE_REPO`, rate-limited per IP, deduplicated by `X-GitHub-Delivery`). Triggers a coalesced background update check (`202 Accepted`); fails closed (`503`) when unset. | — (disabled) | **Yes** |

#### Configuring Inbound Webhooks

Both `POST /api/hub/webhooks/seerr` and `POST /api/hub/webhooks/just-added` verify the configured secret in constant time and reject `?secret=` query strings (`401 Unauthorized`) so secrets are never written into reverse-proxy access logs. Both endpoints enforce per-IP sliding-window rate limits (`60` requests / `60s` and `10` failed auth attempts / `60s`).

Send the secret using **any one** of:
- `X-McHub-Secret: <secret>` header
- `X-McHub-Webhook-Secret: <secret>` header
- `Authorization: Bearer <secret>` header
- HTTP Basic authentication password (`Authorization: Basic ...`, username ignored)

Quick setup for common media services:
- **Jellyseerr / Seerr** (`POST https://hub.example.com/api/hub/webhooks/seerr`): Under **Settings → Notifications → Webhook**, set **Webhook URL** to `https://hub.example.com/api/hub/webhooks/seerr` and **Authorization Header** to `Bearer <MCHUB_SEERR_WEBHOOK_SECRET>`.
- **Jellyfin Webhook Plugin** (`POST https://hub.example.com/api/hub/webhooks/just-added`): Add a **Generic Destination** pointing to `https://hub.example.com/api/hub/webhooks/just-added`, enable **Item Added** for Movies and Episodes, and add a custom request header `X-McHub-Webhook-Secret` (or `X-McHub-Secret`) set to `<MCHUB_INGEST_WEBHOOK_SECRET>`.
- **Sonarr & Radarr** (`POST https://hub.example.com/api/hub/webhooks/just-added`): Under **Settings → Connect → Add → Webhook**, set **URL** to `https://hub.example.com/api/hub/webhooks/just-added`, **Method** to `POST`, enable **On Import** / **On File Import** (or **On Download**), enter any placeholder **Username** (e.g. `mchub`), and paste `<MCHUB_INGEST_WEBHOOK_SECRET>` into the **Password** field (Sonarr/Radarr sends HTTP Basic auth, which McHub verifies against `MCHUB_INGEST_WEBHOOK_SECRET`).

### Outbound Admin Alert Webhooks

Alerts fire on new issues, `Outage` severity reports, and when an issue's `Me too` votes reach `MCHUB_ALERT_VOTE_THRESHOLD`. Every outbound alert (including test alerts from `POST /api/hub/admin/alerts/test`) is durably queued in SQLite's `alert_outbox` table per configured channel, deduplicated while pending, and delivered independently with bounded concurrency (`4` concurrent requests, `10s` per-request timeout), deterministic exponential backoff (`30s`, `2m`, `8m`, `30m`, `2h`, capped at `6` attempts), HTTP `429 Retry-After` support, URL/secret-redacted `last_error` tracking, and automatic pruning of delivered rows older than `30` days. Outbox health (pending queue depth, 24h failures, and last sanitized error) is surfaced in the Admin Operations drawer (`GET /api/hub/admin/ops-status`).

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `MCHUB_ALERT_DISCORD_WEBHOOK_URL` | Discord incoming webhook URL. | — | **Yes** |
| `MCHUB_ALERT_NTFY_URL` | ntfy topic URL (use a long random topic on public `ntfy.sh` or a private self-hosted instance). | — | Semi-secret |
| `MCHUB_ALERT_NTFY_TOKEN` | Optional Bearer token for authenticated ntfy servers. | — | **Yes** |
| `MCHUB_ALERT_PUSHOVER_TOKEN` | Pushover application API token (requires `MCHUB_ALERT_PUSHOVER_USER`). | — | **Yes** |
| `MCHUB_ALERT_PUSHOVER_USER` | Pushover user or group key. | — | **Yes** |
| `MCHUB_PUSHOVER_API_URL` | Optional override for the Pushover API endpoint. | `https://api.pushover.net/1/messages.json` | No |
| `MCHUB_ALERT_GOTIFY_URL` | Gotify base URL (requires `MCHUB_ALERT_GOTIFY_TOKEN`). | — | No |
| `MCHUB_ALERT_GOTIFY_TOKEN` | Gotify application token (`X-Gotify-Key`). | — | **Yes** |
| `MCHUB_ALERT_TELEGRAM_BOT_TOKEN` | Telegram Bot API token (requires `MCHUB_ALERT_TELEGRAM_CHAT_ID`). | — | **Yes** |
| `MCHUB_ALERT_TELEGRAM_CHAT_ID` | Telegram target chat or channel ID. | — | No |
| `MCHUB_TELEGRAM_API_BASE` | Optional override for the Telegram Bot API base URL. | `https://api.telegram.org` | No |
| `MCHUB_ALERT_VOTE_THRESHOLD` | `Me too` vote count that triggers a one-shot vote-spike admin alert (clamped `2..=100`). | `3` | No |

### Rate Limits & Scheduled Backups

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `MCHUB_CHAT_RATE_LIMIT_MAX` | Max chat messages per non-admin user per window (clamped `1..=120`). | `8` | No |
| `MCHUB_CHAT_RATE_LIMIT_WINDOW_SECS` | Chat rate-limit sliding window in seconds (clamped `1..=3600`). | `15` | No |
| `MCHUB_ISSUE_RATE_LIMIT_MAX` | Max new issue reports per non-admin user per window (clamped `1..=100`). | `10` | No |
| `MCHUB_ISSUE_RATE_LIMIT_WINDOW_SECS` | Issue creation rate-limit window in seconds (clamped `10..=86400`). | `600` | No |
| `MCHUB_BACKUP_ENABLED` | Enable automatic online SQLite `VACUUM INTO` backups. | `true` | No |
| `MCHUB_BACKUP_INTERVAL_HOURS` | Hours between scheduled backups (clamped `1..=168`). | `6` | No |
| `MCHUB_BACKUP_RETAIN_COUNT` | Number of most recent backup files kept before pruning older ones (clamped `1..=365`). | `14` | No |
| `MCHUB_BACKUP_S3_ENDPOINT` | Optional S3-compatible endpoint URL for automatic AWS SigV4 `PUT` upload of scheduled and manual SQLite backups (AWS S3, Cloudflare R2, Backblaze B2, MinIO). When any S3 variable is set, endpoint, bucket, access key ID, and secret access key are all required; local snapshots are preserved if remote upload fails. | — (disabled) | No |
| `MCHUB_BACKUP_S3_BUCKET` | Target bucket name for off-site SQLite backup uploads (`3..=63` lowercase ASCII letters, digits, `-`, or `.`). | — | No |
| `MCHUB_BACKUP_S3_REGION` | AWS SigV4 signing region for off-site S3 uploads. | `us-east-1` | No |
| `MCHUB_BACKUP_S3_PREFIX` | Optional object key prefix prepended to uploaded backup filenames. | `mchub-backups/` | No |
| `MCHUB_BACKUP_S3_ACCESS_KEY_ID` | Access key ID used to sign off-site S3 `PUT` backup requests. | — | **Yes** |
| `MCHUB_BACKUP_S3_SECRET_ACCESS_KEY` | Secret access key used to sign off-site S3 `PUT` backup requests. | — | **Yes** |
| `MCHUB_BACKUP_S3_PATH_STYLE` | Use path-style S3 URLs (`true` for MinIO/R2/B2/IP endpoints; set `false` for virtual-hosted style). | `true` | No |
| `MCHUB_WEB_PUSH_ENABLED` | Enable optional RFC 8291 (`aes128gcm`) / RFC 8292 (VAPID ES256) background browser push alerts under **Account → Notifications** (requires HTTPS). Subscriptions are encrypted at rest and automatically pruned on HTTP `404`/`410`. | `false` | No |
| `MCHUB_VAPID_PUBLIC_KEY` | Optional unpadded base64url uncompressed 65-byte P-256 VAPID public key (must be paired with `MCHUB_VAPID_PRIVATE_KEY`; if both are omitted while enabled, McHub generates and persists `$MCHUB_DATA_DIR/vapid.key`, mode `0600`). | Auto-generated | No |
| `MCHUB_VAPID_PRIVATE_KEY` | Optional unpadded base64url 32-byte P-256 VAPID private scalar paired with `MCHUB_VAPID_PUBLIC_KEY`. | Auto-generated | **Yes** |
| `MCHUB_VAPID_SUBJECT` | Contact URI included in VAPID JWT `sub` (`mailto:...` or `https://...`). | HTTPS `MCHUB_PUBLIC_URL` or `mailto:admin@localhost` | No |
| `MCHUB_RETENTION_NOTIF_READ_DAYS` | Days to retain read in-app notifications before daily pruning (clamped `1..=3650`). | `90` | No |
| `MCHUB_RETENTION_NOTIF_UNREAD_DAYS` | Days to retain unread in-app notifications before daily pruning (clamped `1..=3650`). | `180` | No |
| `MCHUB_RETENTION_AUDIT_DAYS` | Days to retain admin audit log entries before daily pruning (clamped `7..=3650`). | `365` | No |
| `MCHUB_RETENTION_DRAFT_DAYS` | Days to retain inactive unsent drafts before daily pruning (clamped `1..=365`). | `30` | No |
| `MCHUB_RETENTION_DEVICE_DAYS` | Days to retain stale connected-device presence rows before daily pruning (clamped `1..=3650`). | `90` | No |

### Health & Readiness Probes

McHub exposes two unauthenticated probe endpoints for container orchestrators, load balancers, and monitoring:

- **`GET /api/hub/health` (Liveness)** — Lightweight process check that does not touch SQLite or disk. Returns `200 OK` with `{"status":"ok","demo_mode":false}`. Use this for liveness probes that only need to confirm the HTTP server loop is alive.
- **`GET /api/hub/ready` (Readiness)** — Verifies SQLite connectivity (`SELECT 1`) and confirms `$MCHUB_DIST_DIR/index.html` is present on disk. Returns `200 OK` with `{"status":"ready","checks":{"database":"ok","frontend":"ok"}}` when ready, or `503 Service Unavailable` with `{"status":"not_ready","reason":"...","checks":{...}}` when degraded. [`Dockerfile`](Dockerfile) and [`Dockerfile.release`](Dockerfile.release) run the built-in loopback probe `mchub-server healthcheck` (no `curl` required in runtime containers; [`docker-compose.yml`](docker-compose.yml) inherits the image's `HEALTHCHECK`) against `/api/hub/ready`.
- **`GET /metrics` (Prometheus, opt-in)** — Disabled (`404`) by default; enable via `MCHUB_METRICS_ENABLED=true`. Exports build metadata (`mchub_build_info`), in-flight/total HTTP request counters by normalized route group and status class, request duration histogram buckets, active WebSocket connections (`mchub_ws_connections_active`), and `alert_outbox` row counts. Restrict to direct loopback scrapes or protect with `MCHUB_METRICS_TOKEN`.

- [`Dockerfile.distroless`](Dockerfile.distroless) provides an optional static `musl` + digest-pinned `gcr.io/distroless/static-debian12:nonroot` build (`USER 65532:65532`, no shell or libc; if migrating an existing `/data` volume from the default UID `10001` image, `chown -R 65532:65532` first). Both [`Dockerfile`](Dockerfile) and [`Dockerfile.release`](Dockerfile.release) pin multi-arch base images by OCI digest and omit `curl` in favor of `mchub-server healthcheck`.

## Backup & Restore

### How backups work

When `MCHUB_BACKUP_ENABLED=true` (the default), McHub creates consistent online snapshots using SQLite's `VACUUM INTO` into `$MCHUB_DATA_DIR/backups/mchub-backup-<YYYYMMDD-HHMMSS>-<id>.sqlite` (directory mode `0700`, files mode `0600`). On startup, McHub checks the newest existing backup's timestamp and either runs immediately (if none exist or it is older than `MCHUB_BACKUP_INTERVAL_HOURS`) or waits the remaining interval so rapid restarts do not starve or duplicate backups. You can also trigger backups on demand (`POST /api/hub/admin/backups/run`) and download any listed snapshot directly from the **Admin Operations → Backups** tab (`GET /api/hub/admin/backups/:name/download`, streamed with `Cache-Control: no-store` and audited).

In addition, before applying any SQLite schema upgrade on an existing database, McHub automatically writes a pre-migration snapshot to `$MCHUB_DATA_DIR/backups/pre-migration-v<from>-to-v<to>-<YYYYMMDD-HHMMSS>-<id>.sqlite` (`0600`). Scheduled backup rotation (`MCHUB_BACKUP_RETAIN_COUNT`) only prunes `mchub-backup-*.sqlite` files, leaving `pre-migration-*.sqlite` snapshots intact for rollback.

For complete disaster recovery, also back up off-host:
- `$MCHUB_DATA_DIR/master.key` (if you do not set `MCHUB_SESSION_SECRET`) or `$MCHUB_DATA_DIR/passphrase.salt` (if you use a passphrase `MCHUB_SESSION_SECRET` — without it, active encrypted session tokens and Seerr links are invalidated and users simply sign in again)
- `$MCHUB_DATA_DIR/uploads/issues/` (sanitized screenshot attachments)
- Your `.env` / `/etc/mchub/mchub.env` configuration file

### Restoring a SQLite backup

Use this same procedure to restore either a scheduled backup (`mchub-backup-*.sqlite`) or a pre-migration snapshot (`pre-migration-v<from>-to-v<to>-*.sqlite`) when rolling back a binary upgrade:

1. **Stop the McHub server** cleanly so no writes are in flight:
   ```bash
   # systemd:
   sudo systemctl stop mchub
   # or Docker Compose:
   docker compose stop mchub
   ```
2. **Copy the current database aside** (safety fallback) and remove WAL/SHM sidecar files:
   ```bash
   DATA_DIR=/var/lib/mchub  # or your Docker volume mount / ./data
   cp "$DATA_DIR/mchub.sqlite" "$DATA_DIR/mchub.sqlite.pre-restore"
   rm -f "$DATA_DIR/mchub.sqlite-wal" "$DATA_DIR/mchub.sqlite-shm"
   ```
3. **Replace `mchub.sqlite` with the chosen snapshot** (for a rollback, pick the matching `pre-migration-v<from>-to-v<to>-*.sqlite` file and revert to the previous binary/image) and preserve strict ownership and `0600` permissions:
   ```bash
   cp "$DATA_DIR/backups/mchub-backup-YYYYMMDD-HHMMSS-xxxxxx.sqlite" "$DATA_DIR/mchub.sqlite"
   # Or for an upgrade rollback:
   # cp "$DATA_DIR/backups/pre-migration-v<from>-to-v<to>-YYYYMMDD-HHMMSS-xxxxxx.sqlite" "$DATA_DIR/mchub.sqlite"
   chmod 0600 "$DATA_DIR/mchub.sqlite"
   # On systemd, ensure ownership matches the service user:
   sudo chown mchub:mchub "$DATA_DIR/mchub.sqlite"
   ```
4. **Start McHub** and verify `/api/hub/ready` returns `200` `{"status":"ready",...}`:
   ```bash
   sudo systemctl start mchub
   # or: docker compose start mchub
   curl -fsS http://127.0.0.1:8080/api/hub/ready
   ```

## Upgrading

SQLite schema changes are versioned with `PRAGMA user_version` (current latest: **`14`**) and run automatically on startup inside a transaction:

- **Automatic pre-migration backup**: Before migrating an existing database, McHub automatically writes a consistent `VACUUM INTO` snapshot to `$MCHUB_DATA_DIR/backups/pre-migration-v<from>-to-v<to>-<YYYYMMDD-HHMMSS>-<id>.sqlite` (`0600`).
- **Downgrades are refused unless the newer schema is additive**: If `mchub.sqlite` has a `PRAGMA user_version` newer than the binary supports, `mchub-server` refuses to start rather than corrupting data. Since `0.1.8`, a binary still opens a newer database whose recorded minimum reader version it meets (additive migrations such as v13 and v14 keep it at `10`). To roll back to an older McHub release, restore the corresponding `pre-migration-*.sqlite` snapshot using the [Restoring a SQLite backup](#restoring-a-sqlite-backup) steps above before starting the older binary/image.

Upgrade steps:

1. Review [`CHANGELOG.md`](CHANGELOG.md) for any breaking configuration or deployment changes.
2. (Optional) Trigger an on-demand SQLite backup from the **Admin Operations** drawer before upgrading — McHub will also create an automatic `pre-migration-*.sqlite` backup if a schema migration runs.
3. Update **both** `mchub-server` and `./dist/` together so the frontend bundle matches the server API contract:
   - **Admin Operations → Updates (in-app)**: Review the **Update readiness** checklist (`GET /api/hub/admin/updates/readiness`) and release **Minisign signature** status badge. On `systemd` release-slot installs or `container` installs with `MCHUB_UPDATE_CONTAINER_HOOK_URL` configured, trigger one-click apply directly (with optional step-up password confirmation). Container installs retain a copyable rollback `docker pull` command for the previous tag.
   - **Docker Compose**: pull or rebuild the image and recreate the container (`docker compose pull && docker compose up -d`, or `docker compose up -d --build`). Your `/data` named volume is preserved automatically.
   - **systemd / tarball**: stop `mchub`, replace `/opt/mchub/mchub-server` and `/opt/mchub/dist`, and start `mchub`.
4. Verify `GET /api/hub/ready` returns `200` and check logs (`journalctl -u mchub -n 50` or `docker compose logs --tail 50 mchub`).

### Release Signature Verification (Minisign)

Official McHub releases from `v0.1.9-0` onward ship a detached classic Minisign v1 signature (`sha256sums.txt.minisig`, capped at 4 KiB) over the exact raw bytes of `sha256sums.txt`, signed in GitHub Actions with `minisign 0.12` and a trusted comment binding the target `tag` and `channel` (`mchub release tag=... channel=...`).

- **Production Public Key (Slot 1):** `RWSqBcBX9Sf6nFKNRkWKNes3zZc0W15Lk48DEgkgoy+1lNo6x639EIjt` (Key ID `9CFA27F557C005AA`). Slot 2 is reserved for future key rotation.
- **Upgrade transition:** `v0.1.8` binaries ignore `.minisig` assets (preserving `UPDATER_PROTOCOL_VERSION = 1` compatibility); cryptographic Minisign enforcement begins automatically on updates from `0.1.9+` onward (`MCHUB_UPDATE_SIGNATURE=auto`). Optional GitHub build provenance attestation verification (`MCHUB_UPDATE_REQUIRE_PROVENANCE=true`) remains available as an additional layer.

## Verification & Development

```bash
# Shared models + server unit & integration tests (incl. mock Jellyfin/Seerr v3 native requests + WS)
cargo test

# AetherFlow UI v2 static design-contract tests
cargo test -p mchub-web --test design_contract

# WASM compile check
cargo check -p mchub-web --target wasm32-unknown-unknown

# Lints & formatting
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
```

See [`CONTRIBUTING.md`](CONTRIBUTING.md) for toolchain setup and the enforced AetherFlow UI v2 rules.

## Security notes

- **Fail closed & Demo Mode guard**: When `MCHUB_DEMO_MODE=false` (the default) and `JELLYFIN_URL` is unset or unreachable, login fails closed (`503`/`502`). `MCHUB_DEMO_MODE=true` refuses to start on any non-loopback `MCHUB_BIND` unless `MCHUB_DEMO_ALLOW_PUBLIC=true` is explicitly set.
- **Encrypted upstream credentials & strict permissions**: Plaintext passwords are used strictly in-memory during sign-in and immediately discarded. Upstream Jellyfin tokens and Jellyseerr cookies are encrypted at rest with AES-256-GCM (random 96-bit nonce per write) using either a 64-hex key, an Argon2id key derived from a >=32-character passphrase plus persisted `$MCHUB_DATA_DIR/passphrase.salt` (legacy HKDF-SHA256 and SHA-256 ciphertexts still decrypt on read), or an auto-generated `$MCHUB_DATA_DIR/master.key`. On Unix, `$MCHUB_DATA_DIR` (plus `backups/` and `uploads/issues/`) is tightened to `0700`, and `mchub.sqlite` (`-wal`/`-shm`), `master.key`, `passphrase.salt`, backups, and screenshots are tightened to `0600`.
- **Trusted-proxy CIDR handling**: When `MCHUB_TRUST_PROXY=true`, McHub honors `X-Forwarded-*`, `X-Real-IP`, and `Forwarded` headers **only** from direct peers matching `MCHUB_TRUSTED_PROXIES` (default `127.0.0.0/8,::1/128`), strips those headers on requests from any untrusted peer, and walks `X-Forwarded-For` right-to-left to select the right-most untrusted client hop.
- **Periodic Jellyfin session revalidation & session management**: Active sessions are revalidated against Jellyfin `/Users/Me` every 15 minutes (on `/api/hub/auth/me`, `/api/hub/auth/sessions*`, WebSocket upgrades, and `/api/hub/admin/*`), immediately revoking disabled/expired Jellyfin sessions and syncing administrator role changes. Operations that use `JELLYFIN_API_KEY` force a fresh revalidation of the caller's own token first so a revoked user or demoted admin can never be masked by the service key. Users can inspect their active sessions (device label, throttled last-seen time, and `/24` or `/48` truncated IP prefix — never raw tokens) and revoke individual sessions or sign out all other devices from **Account → Signed-in sessions** (`GET /api/hub/auth/sessions`, `DELETE /api/hub/auth/sessions/:id`, `POST /api/hub/auth/sessions/revoke-others`); revoked sessions lose their WebSockets immediately (close code `4001`) and receive `401 Unauthorized` on their next request.
- **Zero third-party scripts, per-user cookie vaulting & allowlisted artwork proxy**: McHub's Native Requests UI (`/requests`) renders entirely in Leptos WASM and communicates solely with same-origin `/api/hub/requests/*` and `/api/hub/seerr/*` endpoints — no reverse proxy, no iframe, and no third-party Next.js scripts on McHub's origin. McHub's session cookie is never forwarded upstream, each user's Seerr `connect.sid` cookie jar (including rotated cookies and `XSRF-TOKEN`) is encrypted per-session in SQLite, upstream Seerr URLs are never leaked in error responses, and TMDB artwork is served through a tightly allowlisted, magic-byte-verified raster-only proxy (`GET /api/hub/requests/image/{size}/{file}`, capped at `4 MiB`, `CORP: same-origin`, `nosniff`, SVG rejected).
- **CSRF & CSWSH protection**: State-changing `/api/hub/*` routes and `/api/hub/ws` upgrades validate `Origin`/`Referer` against `MCHUB_PUBLIC_URL` and the request `Host` (plus `X-Forwarded-Host` from trusted proxies).
- **Multi-bucket rate limiting & moderation**: Login, Seerr connect, and Quick Connect enforce three independent sliding-window buckets — per IP, per IP+account, and per account across IPs — with per-IP distinct-account caps and fail-closed eviction protection so active lockouts cannot be flushed. Inbound webhooks enforce per-IP request and auth-failure limits; chat send/edit, message reporting (`POST /api/hub/chat/messages/:id/report`), issue creation, reporter severity changes, and screenshot uploads enforce per-user limits. Active timeouts (`ensure_not_muted`) block chat messages, thread replies, edits, reactions, issue creation, issue comments, and screenshot uploads. Admins can review and resolve reported messages (`GET /api/hub/admin/reports`, `POST /api/hub/admin/reports/:id/resolve`), suspend/unban accounts (`GET`/`POST /api/hub/admin/bans`, `DELETE /api/hub/admin/bans/:user_id`, immediately revoking all sessions and disconnecting WebSockets with close code `4001`), and bulk-purge a user's chat messages (`POST /api/hub/admin/users/:id/purge-messages`), with every action audited.
- **Strict CSP**: Every McHub route serves `style-src 'self'`, `script-src 'self' 'wasm-unsafe-eval'`, `frame-src 'none'`, `frame-ancestors 'none'`, `X-Frame-Options: DENY`, `img-src 'self' data: blob:`, and origin-scoped `connect-src 'self' ws(s)://<public_origin>` (no bare `ws:`/`wss:` wildcards and zero `'unsafe-inline'` exceptions).

To report a security issue privately, see [`SECURITY.md`](SECURITY.md).

## Community & License

- **License**: [MIT](LICENSE)
- **Security Policy**: [SECURITY.md](SECURITY.md)
- **Contributing**: [CONTRIBUTING.md](CONTRIBUTING.md)
- **Code of Conduct**: [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md)

## Third-party notices

- Self-hosted **Inter** variable font ([`public/fonts/LICENSE-Inter.txt`](public/fonts/LICENSE-Inter.txt), SIL OFL 1.1).
- 24×24 stroke icon geometry derived from **Lucide** ([`public/LICENSE-Lucide.txt`](public/LICENSE-Lucide.txt), ISC / MIT).
