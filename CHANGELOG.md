# Changelog

All notable changes to **McHub** are documented in this file.

## [Unreleased]

### Added
- **Home "Up next" shelf**: Home now shows the next unstarted episode of each series you are following, right after **Continue watching**, most recently watched series first (up to 12). It comes from Jellyfin's Next Up (`/Shows/NextUp` with `EnableResumable=false` and the Jellyfin web default 365-day cutoff), never repeats an episode already in Continue watching, follows the **TV Shows** filter, and opens straight into `/watch/{id}`. `MediaHomeResponse` gains a `#[serde(default)] up_next` list; a failed Next Up lookup leaves the shelf empty instead of failing Home. Demo Mode shows Slow Horses S04E02 and Fallout S01E02 (their previous episodes are now marked watched).

### Fixed
- **Episode artwork on Home**: Continue watching and Up next episode cards without their own still now use the series art instead of the generic "Episode" placeholder, preferring wide art (thumb, then backdrop) over the poster so the 16:9 card isn't a cropped poster.
- **Home freshness after playback**: Stopping native playback now drops that viewer's cached Home payload once Jellyfin has the stop report, so Continue watching and Up next update right away instead of up to 20 s later.

## [0.2.0] - 2026-12-13

Release `0.2.0` brings native Requests for Seerr v3+ (with 4K), the native Library, Play on TV, SyncPlay Watch Together rooms, the Live TV EPG guide, the `Ctrl/Cmd+K` command palette, S3 backup retention, Web Push device management, Minisign-verified updates, and a faster native player (first previewed in `0.2.0-nightly.12.1`). SQLite upgrades automatically from schema v12 (`0.1.8`) to v14 (migrations v13–v14, `MIN_READER_SCHEMA_VERSION = 10`) after writing a `pre-migration-v12-to-v14-*` backup. Both migrations are additive, so 0.1.8 can still open the database if you go back.

### Added
- **Native Requests (`/requests`, with permanent `/seerr` alias)**: Movies and TV discovery, search, rich title details, requesting (including **4K** and per-season TV pickers), personal request tracking, and admin approval queues now run natively inside McHub's Leptos UI against **Seerr v3+** instead of embedding Seerr inside an iframe reverse proxy.
- **Typed Requests API (`/api/hub/requests/*`)**:
  - New `/bootstrap`, `/discover`, `/search`, `/title/{movie|tv}/{tmdb_id}`, `/mine`, `/queue`, `/`, `/{id}/approve`, `/{id}/decline`, `/{id}` (`DELETE`), and `/image/{kind}/{size}/{file}` endpoints powered by a single allowlisted `SeerrClient` choke point.
  - Per-user encrypted Seerr cookie jars remain the sole identity for user actions (zero shared-API-key privilege creep), with serialized per-session cookie rotation, Seerr `X-XSRF-TOKEN` double-submit support, `403` permission vs. expiry disambiguation via `/api/v1/auth/me`, and `428 seerr_session_expired` / `seerr_not_connected` responses (never `401`, preserving McHub login sessions).
  - Hardened server-side TMDB image proxy (`image.tmdb.org` host-pinned, allowlisted sizes and filenames, redirects disabled, raster-only JPEG/PNG/WebP magic-byte verification, 4 MiB cap, optional `MCHUB_REQUESTS_IMAGE_UPSTREAM=seerr` fallback for air-gapped hosts).
  - Bounded split caching (shared public TMDB metadata/feature/image caches + per-session bootstrap cache with generation guard and full invalidation on mutations, disconnect, logout, and revocation).
  - Stateful **Demo Mode** requests store (`19` curated titles overlapping playable demo Jellyfin IDs, per-user quotas, 4K tiers, per-season pickers, admin approve/decline/delete, and geometric demo SVG art).
- **Integrations & real-time updates**:
  - **Watch now** handoff directly into `/watch/{id}` (per-user Jellyfin item access check), **Discuss in Chat** and **Report a problem** pre-fills with `tmdb_id` context, Home search empty-state handoff to `/requests/search?q=`, clickable Upcoming Drops linking to native title detail, and `/` keyboard focus shortcut.
  - SQLite migration **v13** (`seerr_user_links`, `MIN_READER_SCHEMA_VERSION = 10` preserved) mapping McHub accounts to Seerr user IDs/emails for accurate webhook notification routing, `/requests/{movie|tv}/{tmdb_id}` deep links, cache invalidation, and scoped `WsServerEvent::RequestsUpdated` live updates.
- **Docs**: [`docs/NATIVE_REQUESTS.md`](docs/NATIVE_REQUESTS.md) covers the architecture, Seerr v3+ contract, security model, typed API surface, UI structure, and verification invariants.
- **Global Chat FTS5 Search UI**: Wired `GET /api/hub/chat/search` into a non-destructive search overlay in **Discuss** with **All channels & threads** vs current-channel scope switching, archived-channel support, spoiler-safe highlighted snippets, thread-reply/starter badges, offset pagination, HTTP `429` rate-limit retry callouts, live WebSocket edit/delete sync, keyboard navigation (`/` to open, `Arrow`/`Home`/`End`, `Escape` to close), and direct jump-to-message/thread highlighting.
- **Synced portable player preferences & rich Watch continuity**: Added SQLite migration v14 (`user_workspace_state.player_prefs_json`, keeping `MIN_READER_SCHEMA_VERSION = 10` and automatic pre-migration `VACUUM INTO` backups) syncing portable native-player settings (`skip_back_secs`, `skip_forward_secs`, `segment_actions`, `subtitle_appearance`, `autoplay_next`) across devices without touching hardware-local `volume`/`muted`/`quality`/`aspect`, plus debounced `Watching · <Title>` device activity summaries and canonical `/watch/{id}` sync paths.
- **Native `/watch/{id}` entry points**: Clicking playable `Movie`, `Episode`, or `LiveTv` tags in chat (`MediaTagChip`) or **Watch in McHub** inside Help & Fixes issue details now opens the native player directly, while `Series` tags open the show's `/library/title/{id}` page (preserving library search fallback for `General`/missing/unsafe IDs, *Back to watching* deduplication from active player handoffs, and the `WatchPartyPanel` non-interruption contract with static chips).
- **Prometheus native-player/backup/push metrics, S3 backup status & Admin Live Pulse stop-handle**: Separated `/api/hub/media/:id/stream` proxy routes from API latency histograms, exported `mchub_player_active_handles`, `mchub_player_active_handles_by_method{play_method,media_kind}`, `mchub_player_negotiations_total{outcome}`, `mchub_player_errors_total{stage,reason}`, `mchub_backup_s3_uploads_total{outcome}`, and `mchub_webpush_deliveries_total{outcome}`, surfaced secret-free `S3BackupStatus` in `BackupStatusResponse`/`OpsStatusResponse` and **Admin Operations → Backups** (with earliest-offset credential/endpoint error scrubbing), and added **McHub Native Player** active-handle inspection + CSRF/revalidated `POST /api/hub/admin/pulse/handles/{handle_id}/stop` with two-step inline confirmation in Admin Live Pulse.
- **Household announcement Web Push & self-test endpoint/UI**: `POST /api/hub/announcements` now dispatches non-blocking bounded-concurrency RFC 8291 Web Push notifications (PII-free truncated preview, topic-toggle bypass, ban exclusion, automatic `404`/`410` pruning), and `POST /api/hub/notifications/push/test` (CSRF-protected, session-revalidated, `3/60s` per-user rate-limited) powers a **Send test notification** control in **Account → Notification settings**.
- **Media Discovery & Native Library (`/library/*`, `/api/hub/library/*`)**:
  - Added user-token-scoped Jellyfin library browse endpoints (`GET /api/hub/library/views`, `/items`, `/genres`, `/items/{id}`, `/items/{id}/episodes`, `/items/{id}/children`, `/items/{id}/similar`) plus idempotent `PUT`/`DELETE /api/hub/library/items/{id}/{favorite,played}` endpoints that invalidate `MediaHomeCache` and include full Demo Mode parity via a bounded per-user in-memory overlay (zero SQLite schema changes).
  - Added `/library/movies`, `/library/shows`, `/library/collections`, `/library/favorites` with URL-query filters (`view`, `genre`, `sort`, `order`, `filter`), poster density toggle, `UnplayedItemCount` badges, watch-progress bars, and incremental pagination.
  - Added `/library/title/{id}` Title Detail pages with AetherFlow v2 flat backdrop banners, runtime / locale "Ends at" clocks, cast strip, collapsible technical media specs, optimistic Favorite & Watched toggles, Play on TV launcher, local & external `https` trailers, series season chips & episode picker (with per-episode and per-season watched toggles), collection children grids, and "More like this" shelves.
  - Added desktop/foldable **Library** rail navigation, Home Library quick-chip bar, shelf "See all" links, and poster/title navigation to Title Detail while preserving direct `/watch/{id}` playback from Watch/Resume actions, Continue Watching, and Live TV.
- **Next-tier Player Capabilities**:
  - **Play on TV (`/api/hub/media/remote/*`)**: Same-origin server-proxied Jellyfin session remote control (`GET /api/hub/media/remote/sessions`, `POST .../play`, `POST .../command`) enforcing per-user session ownership on every command, excluding McHub web sessions, and exposing a **Play on TV** sheet with mini remote (`-15s`, Play/Pause, `+15s`, Stop) from both Title Detail and the native player.
  - **In-player Favorite & Watched toggles**: Top-bar and post-play end-card toggles synced with Jellyfin `/api/hub/library/items/{id}/{favorite,played}`.
  - **Sleep Timer**: Session-only wall-clock sleep timer (`15m`, `30m`, `45m`, `60m`, `90m`, and **End of Episode** for episodic playback) with live countdown badge and automatic pause on expiry.
  - **"Playback will end at" time**: Movies and episodes always show when playback will finish (`Playback will end at h:mm` inline on wide docks; `Ends at` on narrower docks, on phones and on the resume card), adjusted for playback speed with a 2 s hysteresis. Live TV omits it.
  - **Remote Subtitle Search & Download (`/api/hub/media/{item_id}/subtitles/{search,download}`)**: Policy-gated (`EnableSubtitleManagement || IsAdministrator`, verified live via `/Users/Me`) remote subtitle search and download in the player Subtitles menu, with non-disruptive track refresh once the new track appears.
- **Internal Updater Upgrades**:
  - **Minisign Ed25519 Release Verification**: Native `minisign-verify` verification of `sha256sums.txt.minisig` with embedded production key (`9CFA27F557C005AA`), `MCHUB_UPDATE_SIGNATURE=auto|required|off` policy (anti-strip floor `>= 0.1.9-0`), GitHub Actions `release` environment signing with pinned `minisign 0.12`, and signature verification badges in Admin Updates.
  - **Container Update Hook**: Env-only SSRF/IMDS-hardened webhook trigger (`watchtower`, `portainer`, `generic` with optional `X-McHub-Signature-256` HMAC) and startup receipt reconciliation for container deployments.
  - **Updater Readiness & Window Visibility**: Added `GET /api/hub/admin/updates/readiness` pre-flight check panel, read-only auto-update maintenance window display (local time + UTC), and explicit container-mode signature metadata labeling.
- **Unified `Ctrl/Cmd+K` Command Palette**: Accessible modal search (`role="dialog"`, focus trap, Escape/backdrop focus restoration) triggered by `Ctrl/Cmd+K` or the header search button everywhere outside immersive `/watch/*`. Queries Media, Chat, Help & Fixes issues, and Live TV channels in parallel with sequence-guarded debouncing, category filter chips (`All`, `Media`, `Chat`, `Issues`, `Live TV`), keyboard `↑`/`↓`/`Enter` navigation, recent quick actions, graceful per-group error handling, and full Demo Mode support.
- **S3 Backups Phase 2 (Remote Retention, Test & Download)**: Zero-dependency AWS SigV4 `ListObjectsV2`, `GetObject`, `PutObject`, and `DeleteObject` operations under `/api/hub/admin/s3-backups/*`, `MCHUB_BACKUP_S3_RETAIN_COUNT` remote retention pruning (never deleting `pre-migration-*` snapshots, probes, or out-of-prefix keys), round-trip health probe (`POST /api/hub/admin/s3-backups/test`), streamed downloads with strict filename allowlisting, per-admin rate limiting, audit logging, and the **Off-site S3 backups** panel in Admin Operations.
- **Web Push Device Manager & GDPR Export Parity**: Per-user Web Push device listing and individual revocation (`GET /api/hub/push-devices`, `DELETE /api/hub/push-devices/{id}`) built on existing SQLite v12 queries with zero schema changes, secret-free `web_push_devices` metadata included in `GET /api/hub/account/export`, and the **Push devices** panel inside **Account → Notification settings**.
- **Live TV EPG Timetable Grid (`/epg`)**: User-token Jellyfin `/LiveTv/Channels` and `/LiveTv/Programs` guide (`GET /api/hub/epg/guide?hours=6|12|24`) with 60-second per-user caching, session revalidation, and rich Demo Mode fixtures. Features a sticky channel/time-ruler timetable on wide screens, stacked channel-agenda cards on phones (`< 600px`), `Jump to Now`, text and category filters, and an accessible program detail dialog with one-click **Watch channel**.
- **Synchronized Watch Together (SyncPlay Rooms)**: In-memory household Watch Together rooms (`GET`/`POST /api/hub/syncplay/rooms`, `POST /api/hub/syncplay/rooms/{code}/leave`, dedicated same-origin WebSocket `/api/hub/syncplay/rooms/{code}/ws`) with 6-character unambiguous codes, per-user room/connection caps, automatic host promotion, idle room reaping, host-only or shared playback controls, drift correction, `/watch/{id}?sync={code}` invite links, and an integrated **Watch Together** panel inside the native player.

### Changed
- **Native player performance**: Media segment requests reuse a generation-guarded session cache (no SQLite query or AES-GCM decrypt per segment), the stream handle registry is split-lock with atomic activity stamps, the proxy pump takes a `try_send` fast path, and trickplay, chapter and item-image requests can answer `304 Not Modified`. The web player caches its capability probe, runs one early-aborting 2 MiB bitrate probe in parallel with `GET /player`, renders subtitles from cue boundaries instead of a per-frame loop, bounds hls.js buffers, batches signal updates, and the service worker caches `/player/vendor/**` immutably. Measured in Chromium against a release server: cold-start download 14.25 MB → 3.24 MB, localhost time to first frame 708 ms → 447 ms, steady-state playback layouts 24 → 3.
- **Player visual cleanup (AetherFlow v2)**: Split top-bar scrims, indigo-tinted toggles, calmer slate chrome, in-track seek segments, flat Settings switches, single-line subtitle rows, and relative timestamps in docked Chat.
- **Per-route request metrics**: `mchub_http_requests_total` gives the new `/api/hub/library`, `/api/hub/push-devices`, `/api/hub/epg` and `/api/hub/syncplay` routes their own `route` label (unknown paths still count as `static`).
- **Admin audit labels**: Admin Live Pulse names the automatic-update (`queued`, `skipped`, container hook requested) and S3 backup (`pruned`, `tested`, `downloaded`) audit events in plain language.
- **Strict CSP & zero-iframe architecture**: Tightened the global Content-Security-Policy from `frame-src 'self'` to `frame-src 'none'` and enforced unconditional `X-Frame-Options: DENY` across all routes. Added permanent design-contract tests forbidding `<iframe>` and `inner_html` in `crates/mchub-web/src`.
- **Upcoming Drops & session teardown**: `upcoming.rs` now reads Seerr through the typed `SeerrClient` and includes `tmdb_id` links; McHub logout, session revocation, suspension, and account deletion now clear Requests caches and best-effort log out the upstream Seerr session.
- **External Seerr admin link**: `JELLYSEERR_PUBLIC_URL` powers an explicit external **"Open in Seerr"** link for out-of-scope Seerr administration (users, *arr servers, global quotas/settings).
- **Live device mirror `/watch/*` protection**: Exempted both active `/watch/*` playback and remote `/watch/*` targets from automatic live-mirror navigation while preserving the non-disruptive *Continue from `<device>`* offer; prefs-only workspace patches preserve each device's `active_path`/`active_summary` and never hijack navigation or re-open dismissed offers.

### Removed
- **Legacy Seerr reverse proxy & iframe bridge**: Deleted `/seerr-proxy/*`, the 5 root passthrough routes (`/_next/*`, `/api/v1/*`, `/imageproxy/*`, `/avatarproxy/*`, `/images/*`), `public/seerr-bridge.js`, the HTML/CSS/JS rewriter, `is_seerr_route` CSP/frame exemptions, the `proxy_http` client, the embedded demo proxy HTML/JS/CSS, and the legacy `pages/seerr.rs` iframe shell.

### Security
- **SSRF / IMDS hardening for Container Update Hook**: Rejects loopback/private/link-local/metadata ranges (including IPv4 embedded in IPv6 NAT64 `64:ff9b::/96` & `64:ff9b:1::/48`, 6to4 `2002::/16`, IPv4-compatible `::/96`, and `100.100.100.200`), pins resolved IPs per request, and disables redirects unless loopback is explicitly opted in for testing.
- **Per-user token isolation**: Every Native Library, Play on TV, and Remote Subtitle endpoint authenticates upstream Jellyfin calls strictly with the caller's own Jellyfin token (never `JELLYFIN_API_KEY`) and validates all media, session, and subtitle IDs server-side.

## [0.1.8] - 2026-12-12

Release `0.1.8` brings the native HTML5/HLS player (first previewed in `0.1.8-nightly.20261212`), the internal Stable/Nightly updater, FTS5 search, observability, Web Push, S3 backups, and reliability/security hardening. SQLite upgrades automatically from schema v9 (`0.1.7`) to v12 (migrations v10–v12, `MIN_READER_SCHEMA_VERSION = 10`) after writing a `pre-migration-v9-to-v12-*` backup.

### Added
- **Native player (`/watch/{id}`)**: Movies, episodes and Live TV now play in McHub's own Leptos player instead of the embedded Jellyfin web client. The player is built on `<video>` with vendored, lazily loaded [hls.js](https://github.com/video-dev/hls.js) 1.7.5, [jassub](https://github.com/ThaUnknown/jassub) 2.5.38 (ASS/SSA) and [libbitsub](https://github.com/altqx/libbitsub) 1.13.3 (PGS/VobSub). All of them are served from `/player/vendor/` under the existing strict CSP, and `scripts/vendor_player_libs.sh` rebuilds them reproducibly.
- **Playback API**:
  - New `/api/hub/media/{item_id}/player`, `…/playback` and `…/playback/{handle}/…` endpoints wrap Jellyfin `PlaybackInfo`. The `DeviceProfile` is built on the server from a probe of the browser's codec support.
  - Playback runs behind opaque 128-bit handles bound to the session, user and item.
  - Direct streams (Range-aware) and HLS go through token-free proxies. Playlists are allowlisted and rewritten.
  - Subtitles, font attachments, trickplay and chapter images are proxied too.
  - Playback is reported to Jellyfin's `/Sessions/Playing` as start, progress, ping and stopped. The stop is also reported on `pagehide`, and idle handles are reaped after 5 minutes with their Live TV streams released.
  - The Jellyfin token never reaches the browser.
- **Player features**:
  - resume prompt, or a direct resume from Continue Watching (`?start=resume`)
  - audio tracks
  - text, ASS (with attached fonts) and bitmap subtitles, plus a secondary subtitle with appearance and offset settings
  - quality and bitrate cap
  - media versions
  - playback speed and aspect ratio
  - chapters with trickplay thumbnails
  - media segments with skip intro/credits, falling back to chapter names
  - configurable skip lengths, an "Ends at" clock and repeat
  - Up Next with autoplay
  - episode, chapter and channel panels, with Live TV channel zapping and a "Go live" button after pausing
  - picture-in-picture, fullscreen and AirPlay
  - Media Session controls
  - playback info
  - full keyboard shortcuts (`?`) and touch double-tap seek
  - an immersive, always-dark watch layout: on wide screens, panels dock beside the video; on phones and tablets, they become sheets
- **Player integrations**:
  - Home **Watch** buttons open the native player, with **Open in Jellyfin** kept as a secondary action.
  - The player has a watch-party chat panel with `[m:ss]` seek chips.
  - **Report a problem** pauses playback and pre-fills an issue with the playback context, Web browser and the player's diagnostics, with a "Back to watching" link that returns to the same position.
- **Demo mode playback**: Demo items play an embedded sample clip, and `preview-*` ids drive every player state without a Jellyfin server.
- **Docs**: [`docs/NATIVE_PLAYER.md`](docs/NATIVE_PLAYER.md) covers the architecture, security model, API, Jellyfin 12.4 behaviour, UI, integrations, licensing and the parity matrix.
- **Internal Stable/Nightly updater & nightly release pipeline**: Self-updating `mchub-server` with Stable/Nightly channels, signed `POST /api/hub/webhooks/github-release` refresh webhook, opt-in UTC auto-update maintenance windows, rollback support, `build-info` / `release` CLI subcommands, and atomic GitHub pre-release + multi-arch GHCR `:nightly` publishing.
- **FTS5 search, observability, Web Push & S3 backups (#11)**: Additive SQLite schema v10–v12 (`app_settings`, `chat_messages_fts` / `issues_fts`, `web_push_subscriptions`), `GET /api/hub/chat/search`, opt-in Prometheus `GET /metrics`, native `mchub-server healthcheck`, RFC 8291/8292 Web Push notifications, zero-dependency AWS SigV4 S3 backup uploads, precompressed `.br`/`.gz` static asset serving, and static musl `Dockerfile.distroless`.

### Changed
- **Session teardown stops playback**: Logout, session revocation (single and "sign out other sessions"), suspensions and McHub data deletion now stop the affected native-player sessions in Jellyfin (reporting `Stopped` and releasing Live TV streams) before the Jellyfin logout.
- **Service worker**: `sw.js` routes same-origin `/api/*` traffic straight to the network with the Service Worker Static Routing API (Chromium 123+). It also relays the player's unload-time stop report, so closing a tab no longer leaves the Jellyfin session "playing".
- **SQLite schema v10–v12**: Additive migrations adding `app_settings` and `schema_meta` (v10), external-content FTS5 tables `chat_messages_fts` / `issues_fts` and sync triggers (v11), and encrypted `web_push_subscriptions` (v12), upgrading cleanly from `0.1.7` (v9) after an automatic `pre-migration-v9-to-v12-*` backup.

### Fixed
- **Stale issue & chat thread self-healing (#13)**: Atomically clears matching `user_workspace_state` and `user_devices` references when issues or chat thread roots are deleted/purged, self-heals stale IDs on read/write and HTTP `404`, and hardens deep-link URL parameter decoding/stripping.
- **Release binary glibc compatibility**: Builds Linux release tarballs (`x86_64` and `aarch64`) inside pinned `rust:1.100.1-bookworm` so linked binaries stay within `debian:bookworm-slim`'s `GLIBC_2.36` ABI envelope.
- **Security & reliability hardening**: Peer-aware CSRF middleware, admin revalidation & updater step-up auth, Argon2id passphrase KDF with SQLite salt recovery, `spawn_blocking` SQLite offload, and WebSocket liveness checks.

## [0.1.7] - 2026-12-11

### Changed
- **Dependencies**: Upgraded `axum` 0.8 (`0.8.9`, migrating route paths to `{param}`/`{*wildcard}`, native async `FromRequestParts` for `AuthUser`, `OptionalConnectInfo`, and `Utf8Bytes`/`Bytes` WebSocket frames), `aes-gcm` 0.11 (`0.11.1`, replacing deprecated `from_slice` with `From`/`TryFrom`), `base64` 0.23 (`0.23.1`), and `gloo-events` 0.3 (`0.3.1`), merging Dependabot PRs #5–#8.
- **GitHub Actions**: Upgraded Docker release workflow actions (`docker/build-push-action` v7, `docker/login-action` v4, `docker/metadata-action` v6, `docker/setup-buildx-action` v4), merging Dependabot PRs #1–#4.

## [0.1.6] - 2026-12-11

### Fixed
- **Seerr v3 / Next.js Turbopack chunk registration**: Left `/_next/*` HTML asset URLs root-relative in the `/seerr-proxy/` HTML rewriter so they load through the authenticated `/_next/*` root passthrough and match Turbopack's literal `<script src>` chunk keys instead of stalling client hydration, which had left the embedded Requests page frozen on the Discover spinner on every device.
- **Chat media tag search ("Unknown media kind: all")**: Clicking a tagged movie or TV show in chat now opens Home with the canonical All filter instead of failing with `Search error: Unknown media kind: all`. `/api/hub/media/search` treats `all`/`any` as no filter (unknown kinds still return `400`), and synced workspace state folds `all`/`any` into `""` on save and load, so devices that already stored the bad value heal without a migration.

### Changed
- **Rust 1.95 clippy**: Cleared the eight `mchub-web` clippy errors (`collapsible_match`, `nonminimal_bool`, `overly_complex_bool_expr`) introduced by Rust 1.95, with no behavior change.

## [0.1.5] - 2026-12-10

### Added
- **Chat message reporting & moderation queue**: Added `POST /api/hub/chat/messages/:id/report` (idempotent per reporter while open, rejects self-reports and deleted messages, rate-limited) and a live-updating **Admin Operations → Moderation** report queue (`GET /api/hub/admin/reports`, `POST /api/hub/admin/reports/:id/resolve`) with private reporter review notifications and live open-report badges.
- **Account suspensions & bulk message purge**: Added `GET`/`POST /api/hub/admin/bans` and `DELETE /api/hub/admin/bans/:user_id` (suspensions immediately revoke sessions, close WebSockets with `4001`, block login and cached-session access, and expire automatically) plus `POST /api/hub/admin/users/:id/purge-messages`.
- **Admin chat channel management**: Added `GET`/`POST /api/hub/admin/channels`, `PATCH /api/hub/admin/channels/:slug`, and `POST /api/hub/admin/channels/reorder` with a **Channels** tab in Admin Operations (icon allowlist picker, move up/down ordering, edit dialog, archive/unarchive confirmation, 24 active-channel cap, immutable slugs, full audit logging).
- **Live channel sync & archived channels**: Added `WsServerEvent::ChannelsUpdated`, which refreshes member channel lists and unread badges across the sidebar and phone dock and moves viewers out of a newly archived channel while keeping unsent drafts. Direct links to archived channels stay readable with a read-only banner; posts, replies, reactions, and edits return `409 Conflict`.
- **Notification settings**: Added per-kind in-app notification preferences (`GET`/`PUT /api/hub/notifications/prefs` and **Account → Notification settings**) synced across devices via `WsServerEvent::NotificationPrefsUpdated`, suppressing disabled kinds at creation time while announcements and moderation outcomes stay always on.
- **Data export & McHub data deletion**: Added `GET /api/hub/account/export` (secret-free JSON download, rate-limited to 3/hour) and password-verified `POST /api/hub/account/delete` (**Account → Your data**) that removes personal rows, anonymizes authored content under "Former member", closes active WebSockets (`4001`), and leaves the Jellyfin account untouched.
- **Data retention**: Added daily bounded-batch pruning of read/unread notifications, admin audit entries, stale drafts, and inactive devices, configurable via `MCHUB_RETENTION_{NOTIF_READ,NOTIF_UNREAD,AUDIT,DRAFT,DEVICE}_DAYS`.
- **Issue unmerge & durable alert outbox**: Added admin `POST /api/hub/issues/:id/unmerge` with a merged-target banner and **Unmerge** action, and routed all outbound alerts through a durable `alert_outbox` (per-channel delivery, `30s`–`2h` exponential backoff, 6-attempt cap, `429 Retry-After` support, 30-day delivered pruning, and outbox health in Admin Operations → Backups).

### Changed
- **Terminal issue merges**: Merged duplicates are now terminal (`409 Conflict` naming the canonical target on status, comment, or screenshot edits); deleting a canonical issue atomically reopens its merged sources and removes watchers in one audited transaction; `IssueMerged` events always refetch the canonical ticket.
- **SQLite schema v9**: Added migrations v6 (`message_reports`, `user_bans`), v7 (`user_notification_prefs`, retention indexes, "Former member" tombstone user), v8 (`alert_outbox`, converting pending legacy vote-threshold retries), and v9 (channel `icon`, `sort_order`, `archived_at`, `created_by`). Databases from 0.1.4 (v5) upgrade in a single transaction after an automatic `pre-migration-v5-to-v9-*` backup, and existing sessions stay signed in.
- **Dependencies**: Upgraded `rand` 0.10 (`SysRng`), `sha2` 0.11 (verified against known-answer vectors and pre-upgrade sessions), `tower-http` 0.7, `gloo-timers` 0.4, and `tokio-tungstenite` 0.30 (integration tests), merging Dependabot PRs #1–#9.
- **GitHub Actions**: Moved CI and release workflows to `actions/checkout` v7, `actions/upload-artifact` v7, `actions/download-artifact` v8, `softprops/action-gh-release` v3, and `docker/setup-qemu-action` v4.
- **Responsive UI polish**: Compacted phone Signed-in sessions cards; reorganized narrow-screen Home hero actions and announcement banners; fixed Login demo buttons at 344px, laptop Continue watching rails, phone thread replies, tablet composer crowding, issue detail fact alignment, dark-mode Report a problem tiles, TV & App Setup copy/jump chips, and fold-open Help & Fixes filters; the five Admin Operations tabs now fit on one row down to 344px.

### Fixed
- **Uniform chat timeouts**: Active mutes are now enforced through a single `ensure_not_muted` check on chat messages, thread replies, edits, reactions, issue creation, issue comments, and screenshot uploads.
- **Release metadata**: Replaced `OWNER` placeholders in the marketplace listing and systemd unit with `McEveritts/McHub` (`ghcr.io/mceveritts/mchub`), and demo-privacy tests now assert the exact neutral placeholder allowlist.

### Packaging & Docs
- **Prebuilt release container images**: Added runtime-only [`Dockerfile.release`](Dockerfile.release) and updated `.github/workflows/release.yml` so the multi-arch GHCR `container` job reuses the cross-compiled `x86_64` and `aarch64` release binaries and WASM `dist/` bundle instead of compiling Rust under QEMU, enforces a `<= GLIBC_2.36` symbol-version guard in `build-linux`, smoke-tests both `linux/amd64` and `linux/arm64` images against `/api/hub/ready` before pushing, and supports `workflow_dispatch` tag republishing.

## [0.1.4] - 2026-12-09

### Added
- **Self-service session management**: Added `GET /api/hub/auth/sessions`, `DELETE /api/hub/auth/sessions/:id`, and `POST /api/hub/auth/sessions/revoke-others` (CSRF-checked, opaque public session IDs, `Cache-Control: no-store`) with SQLite schema migration v5 (throttled `last_seen_at`, User-Agent device labels, `/24` or `/48` truncated IP prefixes), instant WebSocket disconnection (close code `4001`) on revocation and logout, and a **Signed-in sessions** dialog in the account menu.
- **Admin backup downloads**: Added `GET /api/hub/admin/backups/:name/download` (strictly validated against listed backups, symlink/traversal-safe, streamed with `Content-Disposition: attachment` and `Cache-Control: no-store`, audited as `backup_downloaded`) with per-row **Download** links in Admin Operations → Backups.

### Security
- **Multi-bucket authentication rate limiting (`AuthRateLimiter`)**: Replaced single-bucket auth limiters on login, Jellyseerr connect, and Quick Connect with three isolated sliding-window buckets (per IP, per IP+account, and per account across IPs), per-IP distinct-account caps, and fail-closed eviction protection so active lockouts cannot be flushed.
- **Trusted-proxy CIDR enforcement**: Added `MCHUB_TRUSTED_PROXIES` (default `127.0.0.0/8,::1/128`), middleware that strips `X-Forwarded-*`, `X-Real-IP`, and `Forwarded` headers from untrusted peers, and right-to-left `X-Forwarded-For` parsing selecting the right-most untrusted hop.
- **Vault key derivation & file permissions**: Upgraded `MCHUB_SESSION_SECRET` to accept either a 64-character hex key or a >=32-character passphrase derived via RFC 5869 HKDF-SHA256 (transparently decrypting and re-encrypting legacy SHA-256 ciphertexts on read), rejecting shorter passphrases at startup. Tightened `$MCHUB_DATA_DIR` (`backups/`, `uploads/issues/`) to `0700` and `mchub.sqlite` (`-wal`/`-shm`), `master.key`, backups, and screenshots to `0600` on Unix.
- **Periodic Jellyfin session revalidation**: Revalidates active sessions against Jellyfin `/Users/Me` every 15 minutes (on `/api/hub/auth/me`, `/api/hub/ws`, and `/api/hub/admin/*`), immediately revoking disabled/expired Jellyfin sessions and syncing administrator role changes; forces fresh caller revalidation before any `JELLYFIN_API_KEY` escalation.
- **Seerr proxy & CSP hardening**: Canonicalized `/seerr-proxy/*` paths against traversal and redirect escapes, added `Cache-Control: private, no-store` on authenticated proxied Seerr responses (preserving immutable `/_next/static/*` assets) and `Cache-Control: no-store` on auth/Seerr status endpoints, sanitized upstream error messages, and removed bare `ws:`/`wss:` wildcards from CSP `connect-src` in favor of origin-scoped `ws(s)://<public_origin>`.
- **Inbound webhook & upload hardening**: Removed `?secret=` query-parameter auth from `/api/hub/webhooks/seerr` and `/api/hub/webhooks/just-added` in favor of `X-McHub-Secret`, `X-McHub-Webhook-Secret`, `Authorization: Bearer`, or HTTP Basic password; added per-IP webhook request and auth-failure rate limiters; bounded ingest titles/episodes/pending batches; tightened WebP screenshot sanitization to a strict chunk allowlist clearing `VP8X` metadata flags; enforced active mute and `chat_limiter` on chat message edits (`PATCH /api/hub/chat/messages/:id`).
- **Demo Mode guard & secret redaction**: Changed default `MCHUB_BIND` to `127.0.0.1:8080`, defaulted `MCHUB_PUBLIC_URL` to `http://<bind>` (mapping `0.0.0.0`/`::` to `localhost`) with a startup warning, refused non-loopback `MCHUB_DEMO_MODE=true` unless `MCHUB_DEMO_ALLOW_PUBLIC=true` is set, redacted secrets in `Debug` impls (`Config`, `AuthUser`, `SessionRecord`, login/Seerr requests), and stripped URLs/tokens from outbound webhook error logs.

### Reliability
- **Versioned SQLite schema migrations (`PRAGMA user_version` v5)**: Replaced ad-hoc DDL checks with transactional versioned migrations, automatic pre-migration `VACUUM INTO` backups (`$MCHUB_DATA_DIR/backups/pre-migration-v<from>-to-v<to>-*.sqlite`), and startup downgrade refusal when a database is newer than the binary.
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
- **App frame & design system**: Monotonic light/dark border tokens with `>= 3:1` form control borders, full `--af-ts-*` typography/radius token coverage, tactile `:active` feedback and compositor-only enter motion, expandable mobile announcement banners with 5s Undo dismiss, bounded **Your devices** popover with collapsed offline entries and pruning, **Live device mirror** off by default and form-safe, mutually exclusive keyboard-coordinated header popovers with mobile scrim, two-step Sign out confirmation, global `/` and `Cmd/Ctrl+K` quick search, offline reconnect banner, Memo-ized session subscriptions, and strict `design_contract` guards including sub-12px `rem`/`em` checks. Added client-side WebSocket resync (`resync_epoch` on reconnect and close code `4000`) re-hydrating announcements, notifications, unread counts, session/Seerr status, and active pages without losing drafts or scroll position; 2x ping-interval Pong deadline with half-open socket replay queue for workspace patches and drafts; and centralized HTTP 401 / WS handshake-expiry detection that stops reconnect loops and redirects to `/login` with a friendly session-ended notice while preserving `returnTo`.
- **Home & Login**: Functional library type filter bar, clickable posters with play affordances and 6 distinct flat geometric demo motifs, labeled card footers across all viewports, horizontal snap rails with desktop scroll arrows, **Request a title** primary CTA, composite loading skeletons, first-run onboarding strip, time-of-day greeting with inline library status, fine-grained KPI count signals, centered Login/modals on flat `840x1000` displays, `Aa` comfort-text toggle on Login, and post-expiry `"Your session ended. Please sign in again."` banner with automatic `returnTo` restoration after sign-in.
- **Chat & Requests**: Bounded DOM stream (`MAX_DOM_MESSAGES`) with cached timestamp/day-key parsing, UTF-16-safe spoiler/mention insertion, improved message menus/reaction pickers/pinned jump-to-message, tie-safe `ChannelMessagesResponse.next_before` pagination cursor for **Load earlier messages**, on-demand **Show earlier replies** expansion in the thread pane backed by `ThreadResponse.has_more` and `?limit=` (up to 250), Requests iframe slow-load recovery controls, demo-mode bridge polish, and corrected `JELLYSEERR_URL` admin setup example copy (plus `sam/demo` listed in `scripts/dev.sh`).
- **Help & Fixes / TV Setup / Admin**: Guided Help & Fixes report/detail drawers with docked two-pane foldable ergonomics, duplicate-suggestion auto-scroll, inline delete/discard confirmations, and automatic resync of the issue list and open ticket detail; TV & App Setup self-contained inline SVG QR code encoder (`ISO/IEC 18004` Level L, zero inline styles) with per-device jump navigation; and Admin Operations drawer with humanized audit summaries, tabbed ARIA navigation, accent-tint segmented tabs, and fold-open quick access button.
- **Accessibility**: Skip-to-main-content link and `#main-content` landmark target, visible `:focus-visible` rings across all controls, focus trapping and trigger-focus restoration across modals, popovers, and drawers (`QuickConnectModal`, `AnnouncementModal`, `NotificationBell`, `Seerr` sign-in, `Issues` drawers, and `AdminOpsDrawer`), `48px` coarse-pointer touch targets across header and action controls, and richer `aria-label`/`aria-live`/`aria-pressed` semantics.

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
