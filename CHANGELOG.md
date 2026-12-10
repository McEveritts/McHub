# Changelog

All notable changes to **McHub** are documented in this file.

## [Unreleased]

### Security
- **Multi-bucket authentication rate limiting (`AuthRateLimiter`)**: Replaced single-bucket auth limiters on login, Jellyseerr connect, and Quick Connect with three isolated sliding-window buckets (per IP, per IP+account, and per account across IPs), per-IP distinct-account caps, and fail-closed eviction protection so active lockouts cannot be flushed.
- **Trusted-proxy CIDR enforcement**: Added `MCHUB_TRUSTED_PROXIES` (default `127.0.0.0/8,::1/128`), middleware that strips `X-Forwarded-*`, `X-Real-IP`, and `Forwarded` headers from untrusted peers, and right-to-left `X-Forwarded-For` parsing selecting the right-most untrusted hop.
- **Vault key derivation & file permissions**: Upgraded `MCHUB_SESSION_SECRET` to accept either a 64-character hex key or a >=32-character passphrase derived via RFC 5869 HKDF-SHA256 (transparently decrypting and re-encrypting legacy SHA-256 ciphertexts on read), rejecting shorter passphrases at startup. Tightened `$MCHUB_DATA_DIR` (`backups/`, `uploads/issues/`) to `0700` and `mchub.sqlite` (`-wal`/`-shm`), `master.key`, backups, and screenshots to `0600` on Unix.
- **Periodic Jellyfin session revalidation**: Revalidates active sessions against Jellyfin `/Users/Me` every 15 minutes (on `/api/hub/auth/me`, `/api/hub/ws`, and `/api/hub/admin/*`), immediately revoking disabled/expired Jellyfin sessions and syncing administrator role changes; forces fresh caller revalidation before any `JELLYFIN_API_KEY` escalation.
- **Seerr proxy & CSP hardening**: Canonicalized `/seerr-proxy/*` paths against traversal and redirect escapes, added `Cache-Control: private, no-store` on authenticated proxied Seerr responses (preserving immutable `/_next/static/*` assets) and `Cache-Control: no-store` on auth/Seerr status endpoints, sanitized upstream error messages, and removed bare `ws:`/`wss:` wildcards from CSP `connect-src` in favor of origin-scoped `ws(s)://<public_origin>`.
- **Inbound webhook & upload hardening**: Removed `?secret=` query-parameter auth from `/api/hub/webhooks/seerr` and `/api/hub/webhooks/just-added` in favor of `X-McHub-Secret`, `X-McHub-Webhook-Secret`, `Authorization: Bearer`, or HTTP Basic password; added per-IP webhook request and auth-failure rate limiters; bounded ingest titles/episodes/pending batches; tightened WebP screenshot sanitization to a strict chunk allowlist clearing `VP8X` metadata flags; enforced active mute and `chat_limiter` on chat message edits (`PATCH /api/hub/chat/messages/:id`).
- **Demo Mode guard & secret redaction**: Changed default `MCHUB_BIND` to `127.0.0.1:8080`, defaulted `MCHUB_PUBLIC_URL` to `http://<bind>` (mapping `0.0.0.0`/`::` to `localhost`) with a startup warning, refused non-loopback `MCHUB_DEMO_MODE=true` unless `MCHUB_DEMO_ALLOW_PUBLIC=true` is set, redacted secrets in `Debug` impls (`Config`, `AuthUser`, `SessionRecord`, login/Seerr requests), and stripped URLs/tokens from outbound webhook error logs.

### Reliability
- **Versioned SQLite schema migrations (`PRAGMA user_version` v4)**: Replaced ad-hoc DDL checks with transactional versioned migrations, automatic pre-migration `VACUUM INTO` backups (`$MCHUB_DATA_DIR/backups/pre-migration-v<from>-to-v<to>-*.sqlite`), and startup downgrade refusal when a database is newer than the binary.
- **Readiness probe (`GET /api/hub/ready`)**: Added a dedicated readiness endpoint verifying SQLite connectivity (`SELECT 1`) and `$MCHUB_DIST_DIR/index.html` (`200 ready` / `503 not_ready`) while keeping `GET /api/hub/health` as a lightweight liveness probe.
- **WebSocket fanout & lag recovery**: Added per-user WebSocket channels alongside global broadcast, made `SeerrStatusUpdated` strictly session-scoped (`token_hash`), and closed lagged WebSocket consumers with close code `4000` (`"resync"`) instead of silently dropping events.
- **Chat pagination & draft monotonicity**: Added `ThreadResponse.has_more` with `?limit=` (default/max `250`) returning newest replies, composite tie-safe `ChannelMessagesResponse.next_before` (`<created_at>|<id>` / `before_id`), and `user_draft_revisions` for strictly monotonic draft revisions across clear/recreate cycles.
- **Issue & alert integrity**: Redirected `POST /api/hub/issues/:id/vote` on merged duplicates to the canonical target issue (`VoteResponse.issue_id`), latched outage alerts once per issue (`alert_outage_notified_at`), added a durable vote-threshold alert outbox with exponential backoff retries (up to 6 attempts), rate-limited non-admin severity edits (`4/300s`), and restricted reporter screenshot uploads/deletes to `open` issues (`6/60s` upload limit).
- **Restart-safe backup scheduling**: Computed startup backup delay (`next_backup_delay`) from the newest existing backup's timestamp so frequent restarts neither duplicate nor starve scheduled `VACUUM INTO` snapshots.

### Performance
- **Compressed & cached static assets**: Enabled `gzip` and Brotli (`CompressionLayer`) on static SPA responses and served Trunk/finalize content-hashed `.js`/`.wasm`/`.css` bundles with `Cache-Control: public, max-age=31536000, immutable`.
- **SQLite indexing & blocking offload**: Added migration v2 query indexes (`idx_issues_created`, `idx_issues_media_item`, `idx_issues_merged_into`, `idx_chat_messages_user_created`), consolidated unread/channel queries, and moved heavy SQLite and filesystem work onto `tokio::task::spawn_blocking`.
- **Media home cache & streaming image proxy**: Added per-user `MediaHomeCache` (20s TTL, invalidated on Just Added ingest publish) and streamed proxied Jellyfin artwork/avatars bounded to `10 MiB`.

### Packaging & Docs
- **Open-source governance & GitHub templates**: Added root MIT [`LICENSE`](LICENSE), [`SECURITY.md`](SECURITY.md), [`CONTRIBUTING.md`](CONTRIBUTING.md), [`CODE_OF_CONDUCT.md`](CODE_OF_CONDUCT.md), structured issue templates (`.github/ISSUE_TEMPLATE/`), pull request template (`.github/pull_request_template.md`), and weekly Dependabot configuration (`.github/dependabot.yml`).
- **CI & automated releases**: Added `.github/workflows/ci.yml` (`cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `design_contract`, `wasm32-unknown-unknown` check, Trunk release bundle upload, and non-blocking RustSec audit) and `.github/workflows/release.yml` (tagged `v*` builds for `linux/x86_64` and `linux/aarch64` tarballs with SHA-256 checksums, GitHub Releases, and multi-arch GHCR OCI images).
- **Container, systemd & reverse-proxy packaging**: Added multi-stage non-root [`Dockerfile`](Dockerfile) (`uid 10001`, `/data` volume, `/api/hub/ready` healthcheck), [`.dockerignore`](.dockerignore), [`docker-compose.yml`](docker-compose.yml), hardened [`deploy/mchub.service`](deploy/mchub.service), hardened [`deploy/Caddyfile.example`](deploy/Caddyfile.example) and [`deploy/nginx.conf.example`](deploy/nginx.conf.example), tightened [`.gitignore`](.gitignore), and draft AetherFlow Marketplace metadata under [`docs/marketplace/`](docs/marketplace/).
- **Synced operator & architecture documentation**: Updated [`README.md`](README.md), [`.env.example`](.env.example), [`ARCHITECTURE.md`](ARCHITECTURE.md), [`SECURITY.md`](SECURITY.md), and [`CONTRIBUTING.md`](CONTRIBUTING.md) with all 42 environment variables and clamps, inbound webhook setup guides (Jellyseerr, Jellyfin Webhook plugin, Sonarr/Radarr), liveness vs readiness probe guidance, schema migration & pre-migration rollback runbooks, and hardened security posture.

### UI polish
- Pending UI swarm merge.

## [0.1.0] - 2026-12-09

### Highlights
Initial `0.1.0` release of **McHub** — a self-hosted Rust (`Axum` + `SQLite` WAL + `AES-256-GCM`) and `Leptos` WebAssembly community media hub built around Jellyfin accounts and AetherFlow UI v2 ("Softened A").

### Added
- **Jellyfin Single Sign-On & Home Hub (`/`)**:
  - Direct authentication against Jellyfin (`Users/AuthenticateByName`) with zero plaintext password storage; upstream tokens are encrypted at rest with AES-256-GCM behind `HttpOnly; SameSite=Lax` session cookies.
  - Media-first Home workspace featuring instant library search, Continue Watching progress shelves, Recently Added Movies & TV Shows, Live TV (`Now / Up Next` broadcast meters), Coming Soon schedule (`Sonarr` / `Radarr` calendar integration), and plain-English Overview tiles.
- **Real-Time Multi-Device Continuity & Sync Engine (`/api/hub/sync` & `/api/hub/ws`)**:
  - Persistent per-user workspace continuity (`user_workspace_state`, `user_drafts`, `user_devices`) across sessions and devices: restores theme, text size, active route, chat channel/thread, search/filter state, and unsent message or report drafts, with a one-click **Continue from \<device\>** resume bar on Home.
  - Live WebSocket device registry (`DeviceHello`, `SyncWorkspace`, `SyncDraft`, `ClearDraft`, `DevicesUpdated`) with **Live device mirror** toggle and active-typing draft protection.
  - App-wide real-time WebSocket broadcasts for chat messages, reactions, unread state, mentions/notifications, announcements, Requests connection state, and all Help & Fixes report mutations.
- **Cross-Generational Readability & Comfort Typography (Ages 13–80+)**:
  - Unified plain-English navigation (**Home**, **Requests**, **Chat**, **Help & Fixes**, **TV & App Setup**) removing sysadmin and rip-format jargon across the entire UI.
  - Instant **`Aa` Larger Text** comfort scaling (`data-text-size="large"`) synced across devices, high-contrast dark/light token parity, resting input borders, and consolidated **Account & Display Settings** popover.
- **Phone & Foldable Support (Samsung Galaxy Z Fold 8 Ultra & Apple iPhone Duo)**:
  - Responsive phone & folded cover-screen ergonomics (`320px–599px`): 5-tab bottom navigation dock, `100dvh` + `viewport-fit=cover` + `interactive-widget=resizes-content`, bottom-sheet drawers/modals with drag handles, snap-scrolling shelves, `>= 48px` coarse-pointer targets, and `16px` touch inputs.
  - Unfolded book-foldable (`600px–1023px`), dual-segment vertical hinge (`@media (horizontal-viewport-segments: 2)`), and tabletop horizontal hinge (`@media (vertical-viewport-segments: 2) and (device-posture: folded)`) layouts with an `80px` icon+label rail, crease-safe even-column grids, and docked 50/50 2-pane master–detail workspaces for **Chat + Thread** and **Help & Fixes + Problem Details**.
- **Embedded Requests Workspace (`/seerr`)**:
  - Same-origin authenticating reverse proxy (`/seerr-proxy/`) for Jellyseerr / Seerr with encrypted cookie-jar rotation, SSRF/path-traversal protection, theme + foldable `data-fold` bridge, and built-in Demo Mode preview.
- **Community Chat (`/discuss`)**:
  - Real-time channels (`TV shows`, `Movies`, `Live TV`), headline posts, spoiler tags (`||spoiler||`), `@mentions`, media tags, emoji reactions, per-message reply threads, persistent unread markers, and live typing indicators.
- **Help & Fixes (`/issues`) & Admin Operations Pulse**:
  - Guided playback problem reporting with device picker, catalog autocomplete, active playback suggestion, duplicate detection, `Me too` voting, EXIF-stripped photo attachments, and humanized playback diagnostics.
  - Admin Operations drawer with live stream pulse, report hotspots by device/title, chat moderation/rate-limits, outbound webhook alerts, and automatic `VACUUM INTO` SQLite backups.
- **TV & App Setup (`/guide`) & Quick Connect**:
  - One-click watch address copy, 6-digit **Connect a TV** Jellyfin Quick Connect pairing modal, and step-by-step setup cards for Apple TV, Roku, Amazon Fire TV, Google TV & Android TV, iPhone & iPad, and Web Browsers.
