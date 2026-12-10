# McHub Architecture & Shared Contracts

**Example Public URL:** `https://hub.example.com`
**Stack:** Rust (Axum 0.7 + bundled SQLite `rusqlite` WAL + AES-256-GCM + `reqwest` rustls) + Leptos 0.8 CSR WebAssembly (`mchub-web`, built with `trunk`).
**Design System:** AetherFlow UI v2 ("Softened A") — flat fill-first surfaces (`--af-bg-canvas`, `--af-v2-surface-1/2/3/sunken`), faint subtle edges (`--af-v2-border-subtle`), 3-step radius scale (`6px` / `8px` / `12px`, plus `0`, `4px`, `50%`), zero CSS gradients, zero `backdrop-filter`, zero `text-shadow`/`drop-shadow()`, overlay-only `box-shadow`, 2px left-rule callouts, one solid filled primary CTA per active view, strict CSP (`style-src 'self'`, zero inline `style="..."` in Rust templates), complete dark & light theme parity, `AF Inter` self-hosted variable font, 24×24 Lucide stroke icons, >=44px/48px touch targets, foldable viewport-segment layouts, and reduced motion support.

---

## 1. HTTP & WebSocket API Contract

All McHub backend endpoints live under `/api/hub/*` so Jellyseerr's `/api/v1/*` and `/_next/*` routes never collide.

- **Body limits**: `/api/hub/*` enforces a `2 MiB` default limit; `/api/hub/issues/:id/screenshot` enforces `MAX_SCREENSHOT_BYTES + 4096` (`4 MiB + 4 KiB`); `/seerr-proxy/*` and Seerr root passthroughs enforce `16 MiB`.
- **CSRF / CSWSH protection**: State-changing `/api/hub/*` endpoints validate `Origin` / `Referer` against the request `Host` and `MCHUB_PUBLIC_URL`; `GET /api/hub/ws` enforces strict `Origin` matching. Inbound webhooks (`/api/hub/webhooks/*`) authenticate via shared secret instead of session cookies.
- **Role guards**: Endpoints marked *(admin)* require `auth.session.user.is_admin == true` and return `403 Forbidden` otherwise.

### Public & Auth (`lib.rs`, `auth.rs`)
- `GET  /api/hub/health` -> `200 { "status": "ok", "demo_mode": bool }`
- `GET  /api/hub/config` -> `200 PublicConfig`
- `POST /api/hub/auth/login` (`LoginRequest`) -> `200 SessionResponse` + `Set-Cookie: mchub_session=<opaque>; HttpOnly; SameSite=Lax; Path=/[; Secure]; Max-Age=...`
  - Authenticates with Jellyfin (`POST {JELLYFIN_URL}/Users/AuthenticateByName`). Plaintext passwords are never persisted.
  - Best-effort follow-up SSO login against Jellyseerr (`POST {JELLYSEERR_URL}/api/v1/auth/jellyfin`) capturing the `connect.sid` cookie jar into the encrypted SQLite session (`seerr_cookies_enc`). Login still succeeds if Jellyseerr is unreachable or unlinked (`seerr.connected = false`, `seerr.last_error = Some(...)`).
  - Rate-limited via `AppState::login_limiter`.
- `POST /api/hub/auth/logout` -> `200 { "ok": true }` (deletes session row, clears cookie, notifies Jellyfin best-effort).
- `GET  /api/hub/auth/me` -> `200 SessionResponse` (or `401`).

### Jellyfin Media & Quick Connect (`media.rs`, `jellyfin.rs`, `upcoming.rs`) — requires session
- `GET  /api/hub/media/home` -> `200 MediaHomeResponse` (Continue Watching, Recently Added Movies & TV Shows, Live TV, hub counts)
- `GET  /api/hub/media/search?q=<query>&kind=<movie|series|episode|live_tv>&limit=<1..30>` -> `200 MediaSearchResponse`
- `GET  /api/hub/media/live` -> `200 Vec<MediaItem>`
- `GET  /api/hub/media/upcoming` -> `200 Vec<UpcomingDrop>` (aggregated from Sonarr/Radarr calendars with 5-minute `UpcomingCache`, falling back to Jellyseerr or demo schedule)
- `GET  /api/hub/media/image/:item_id?max_width=<u32>` -> proxies Jellyfin item Primary/Backdrop image (`image/jpeg|png|webp`, or `image/svg+xml` in demo mode). Validates `is_safe_media_id`.
- `GET  /api/hub/users/:user_id/avatar` -> proxies Jellyfin user avatar (or `404` when absent). Validates `is_safe_media_id`.
- `GET  /api/hub/jellyfin/quick-connect/status` -> `200 QuickConnectStatus`
- `POST /api/hub/jellyfin/quick-connect/authorize` (`QuickConnectAuthorizeRequest`) -> `200 QuickConnectAuthorizeResponse` (CSRF-checked, rate-limited)

### Jellyseerr SSO & Authenticating Reverse Proxy (`seerr.rs`) — requires session
- `GET  /api/hub/seerr/status?verify=<bool>` -> `200 SeerrStatus` (optionally probes `/api/v1/auth/me` when `verify=true`)
- `POST /api/hub/seerr/connect` (`SeerrConnectRequest`) -> `200 SeerrStatus` (authenticates via Jellyfin or Local endpoint, stores encrypted cookie jar on active session; CSRF-checked, rate-limited)
- `POST /api/hub/seerr/disconnect` -> `200 SeerrStatus` (clears stored Seerr cookies on active session; CSRF-checked)
- `ANY  /seerr-proxy`, `ANY /seerr-proxy/`, `ANY /seerr-proxy/*path` -> authenticated reverse proxy to `JELLYSEERR_URL` injecting the caller's decrypted upstream `Cookie` header. Rewrites `Location`, captures refreshed `Set-Cookie` headers back into the encrypted session, rewrites HTML root-relative attributes, and injects `<script src="/seerr-bridge.js"></script>` into `<head>` (external script, never inline). In `MCHUB_DEMO_MODE=true` without a live `JELLYSEERR_URL`, serves a built-in interactive demo Jellyseerr preview page showing the signed-in user.
- Authenticated root passthrough routes for Jellyseerr's Next.js assets/APIs (returns `401` if unauthenticated or `404` if Seerr is unconfigured):
  - `ANY /_next/*path`
  - `ANY /api/v1/*path`
  - `ANY /imageproxy/*path`
  - `ANY /avatarproxy/*path`
  - `ANY /images/*path`

### Chat / Discuss (`chat.rs`) — requires session
- `GET    /api/hub/chat/users` -> `200 Vec<UserSummary>` (for `@mention` autocomplete)
- `GET    /api/hub/chat/channels` -> `200 ChannelsResponse` (channels with per-user unread counts + currently online users)
- `GET    /api/hub/chat/channels/:slug/messages?before=<iso>&q=<search>&limit=<1..150>` -> `200 ChannelMessagesResponse` (top-level messages with `parent_id IS NULL`, plus pinned messages, ordered oldest-to-newest for display)
- `POST   /api/hub/chat/channels/:slug/messages` (`SendMessageRequest`) -> `201 ChatMessage` (checks active mute & `chat_limiter`, notifies `@mentions` & thread participants, broadcasts `WsServerEvent::MessageCreated`)
- `POST   /api/hub/chat/channels/:slug/read` (`MarkChannelReadRequest`) -> `200 ChannelReadResponse` (persists per-user read cursor, sends `WsServerEvent::ChannelReadUpdated` to user's devices)
- `GET    /api/hub/chat/messages/:id/thread` -> `200 ThreadResponse`
- `PATCH  /api/hub/chat/messages/:id` (`EditMessageRequest`) -> `200 ChatMessage` (author only; broadcasts `MessageUpdated`)
- `DELETE /api/hub/chat/messages/:id` -> `200 { "ok": true }` (author or admin; cascades replies; records admin audit log when deleted by admin; broadcasts `MessageDeleted`)
- `PATCH  /api/hub/chat/messages/:id/pin` (`PinMessageRequest`) -> `200 ChatMessage` *(admin)* (records audit entry; broadcasts `MessageUpdated`)
- `POST   /api/hub/chat/messages/:id/reactions` (`ToggleReactionRequest`) -> `200 MessageReactionsResponse` (validates against `REACTION_CHOICES`; broadcasts `MessageReactionUpdated`)

### Multi-Device Continuity & Sync (`sync.rs`) — requires session
- `GET    /api/hub/sync` -> `200 SyncSnapshotResponse` (persisted workspace state, synced drafts, and merged active/recent devices)
- `PUT    /api/hub/sync/state` (`UpdateWorkspaceStateRequest`) -> `200 UserWorkspaceState` (updates theme, text size, active route, chat/issue filters, and live device metadata; emits `WorkspaceStateSynced` and `DevicesUpdated` to the user's connected sockets)
- `PUT    /api/hub/sync/drafts` (`UpsertDraftRequest`) -> `200 SyncedDraft` (persists scoped draft payload up to `MAX_DRAFT_JSON_CHARS` and emits `DraftSynced` to the user's devices)
- `DELETE /api/hub/sync/drafts/:scope?device_id=&device_label=` -> `200 { "ok": true, "scope": String, "revision": i64 }` (clears draft and emits `DraftCleared` to the user's devices)

### Real-Time WebSocket (`chat.rs`) — requires session + same-origin `Origin`
- `GET /api/hub/ws` -> WebSocket upgrade backed by `ChatHub`.
  - **Client events (`WsClientEvent`)**: `Subscribe`, `Typing`, `Ping`, `DeviceHello`, `SyncWorkspace`, `SyncDraft`, `ClearDraft`.
  - **Server events (`WsServerEvent`)**: `Ready`, `Presence`, `MessageCreated`, `MessageUpdated`, `MessageDeleted`, `MessageReactionUpdated`, `ChannelReadUpdated`, `AnnouncementCreated`, `AnnouncementRemoved`, `AnnouncementDismissed`, `NotificationCreated`, `NotificationsRead`, `Typing`, `Pong`, `Error`, `IssueCreated`, `IssueUpdated`, `IssueDeleted`, `IssueVoted`, `IssueCommentCreated`, `IssueMerged`, `SeerrStatusUpdated`, `SyncSnapshot`, `WorkspaceStateSynced`, `DraftSynced`, `DraftCleared`, `DevicesUpdated`.

### Issues / Help & Fixes (`issues.rs`, `attachments.rs`, `webhooks.rs`) — requires session
- `GET    /api/hub/issues?status=&media_kind=&platform=&severity=&q=&mine=<bool>&sort=<newest|votes|updated>&limit=&offset=` -> `200 IssueListResponse`
- `POST   /api/hub/issues` (`CreateIssueRequest`) -> `201 IssueSummary` (rate-limited via `issue_limiter`; consumes optional `PlaybackSnapshotCache` token; dispatches outbound admin alerts; broadcasts `IssueCreated`)
- `GET    /api/hub/issues/playback-context` -> `200 PlaybackContextResponse` (queries active/recent Jellyfin playback session for the caller and caches a short-lived snapshot token)
- `GET    /api/hub/issues/duplicates?item_id=&title=&kind=` -> `200 DuplicateCheckResponse` (suggests matching open/investigating reports)
- `GET    /api/hub/issues/:id` -> `200 IssueDetailResponse`
- `PATCH  /api/hub/issues/:id` (`UpdateIssueRequest`) -> `200 IssueSummary` (admin can update `status`, `severity`, `admin_note`; reporter can adjust `severity` while `open` or close own issue to `resolved`; auto-appends `is_status_note` comment on status changes; notifies watchers; broadcasts `IssueUpdated`)
- `DELETE /api/hub/issues/:id` -> `200 { "ok": true }` (reporter while open, or admin; deletes attached screenshot file; broadcasts `IssueDeleted`)
- `POST   /api/hub/issues/:id/vote` -> `200 VoteResponse` (atomically toggles `Me too` confirmation; triggers one-shot vote-threshold admin alert when `vote_count >= MCHUB_ALERT_VOTE_THRESHOLD`; broadcasts `IssueVoted`)
- `POST   /api/hub/issues/:id/comments` (`CreateIssueCommentRequest`) -> `201 IssueComment` (notifies issue watchers & `@mentions`; broadcasts `IssueCommentCreated`)
- `POST   /api/hub/issues/:id/merge` (`MergeIssueRequest`) -> `200 MergeIssueResponse` *(admin)* (merges duplicate ticket & votes into target, notifies watchers, records audit entry, broadcasts `IssueMerged`)
- `POST   /api/hub/issues/:id/refresh-metadata` -> `200 RefreshMetadataResponse` *(admin)* (triggers Jellyfin metadata refresh for the issue's `media_item_id`, records audit entry)
- `GET    /api/hub/issues/:id/screenshot` -> serves sanitized PNG/JPEG/WebP screenshot with `X-Content-Type-Options: nosniff`, `Content-Security-Policy: default-src 'none'; sandbox`, `Cache-Control: private, max-age=300`
- `POST   /api/hub/issues/:id/screenshot` (raw image bytes, max `4 MiB`) -> `200 ScreenshotUploadResponse` (reporter or admin; validates magic bytes/dimensions and strips metadata via `attachments::sanitize_screenshot`; broadcasts `IssueUpdated`)
- `DELETE /api/hub/issues/:id/screenshot` -> `200 { "ok": true }` (reporter or admin; removes file from disk; broadcasts `IssueUpdated`)

### Announcements (`announcements.rs`) — requires session
- `GET    /api/hub/announcements` -> `200 AnnouncementsResponse` (active, non-dismissed announcements for caller)
- `POST   /api/hub/announcements` (`CreateAnnouncementRequest`) -> `201 Announcement` *(admin)* (optional `expires_in_hours` clamped `1..=720`; broadcasts `AnnouncementCreated`)
- `DELETE /api/hub/announcements/:id` -> `200 { "ok": true }` *(admin)* (deactivates announcement; broadcasts `AnnouncementRemoved`)
- `POST   /api/hub/announcements/:id/dismiss` -> `200 { "ok": true }` (dismisses for caller across all devices; sends `AnnouncementDismissed`)

### Notifications (`notifications.rs`) — requires session
- `GET  /api/hub/notifications?limit=<1..100>` -> `200 NotificationsResponse`
- `POST /api/hub/notifications/read-all` -> `200 NotificationReadResponse` (sends `NotificationsRead` to user's devices)
- `POST /api/hub/notifications/:id/read` -> `200 NotificationReadResponse` (sends `NotificationsRead` to user's devices)

### Admin Operations (`admin.rs`, `backup.rs`, `webhooks.rs`) — requires admin session
- `GET    /api/hub/admin/pulse` -> `200 AdminLivePulseResponse` (active Jellyfin sessions, transcodes, bandwidth)
- `GET    /api/hub/admin/insights?days=<1..365>` -> `200 UsageInsightsResponse` (issue hotspots by device/title/symptom)
- `GET    /api/hub/admin/audit?limit=<1..200>` -> `200 Vec<AdminAuditEntry>`
- `GET    /api/hub/admin/users` -> `200 Vec<UserSummary>`
- `GET    /api/hub/admin/mutes` -> `200 Vec<UserMute>` (active chat timeouts)
- `POST   /api/hub/admin/mutes` (`CreateMuteRequest`) -> `200 UserMute` (cannot mute self or another admin; records audit entry)
- `DELETE /api/hub/admin/mutes/:user_id` -> `200 { "unmuted": true }` (records audit entry)
- `GET    /api/hub/admin/backups` -> `200 BackupStatusResponse`
- `POST   /api/hub/admin/backups/run` -> `200 BackupFileInfo` (triggers online `VACUUM INTO` snapshot + rotation + audit entry)
- `GET    /api/hub/admin/ops-status` -> `200 OpsStatusResponse` (configured alert channels, ingest status, rate limits, backup summary)
- `POST   /api/hub/admin/alerts/test` -> `200 AlertTestResponse` (dispatches a test alert to all configured outbound webhook channels + audit entry)

### Inbound Webhooks (`notifications.rs`, `ingest.rs`) — shared secret auth
- `POST /api/hub/webhooks/seerr` (`SeerrWebhookPayload`) -> `200 { "ok": true, "notified": usize }`
  - Fails closed (`503`) if `MCHUB_SEERR_WEBHOOK_SECRET` is unset. Authenticates via constant-time SHA-256 comparison of `X-McHub-Webhook-Secret` or `Authorization: Bearer <secret>`. Creates in-app `SeerrAvailable` notifications for the requester (or admins if unmatched).
- `POST /api/hub/webhooks/just-added` (Jellyfin Webhook Plugin, Sonarr, or Radarr JSON payload) -> `202 { "ok": true, "queued": usize, "ignored": false }` (or `200 { "ok": true, "queued": 0, "ignored": true }`)
  - Fails closed (`503`) if `MCHUB_INGEST_WEBHOOK_SECRET` is unset. Authenticates via `X-McHub-Webhook-Secret` or `Authorization: Bearer <secret>`. Debounces bursts (`MCHUB_INGEST_DEBOUNCE_SECS`) via `JustAddedBatcher` and posts grouped "Just Added" announcements into `#tv` and `#movies` as Library Bot.

---

## 2. Backend Module Map (`crates/mchub-server/src/`)

| Module | Responsibility |
| :--- | :--- |
| `main.rs` | Loads `.env` (`dotenvy`), initializes `tracing-subscriber` (`RUST_LOG`) and `rustls` ring provider, builds `AppState`, spawns periodic session/mute pruner (15 min) and scheduled `VACUUM INTO` backup loop, serves Axum with `ConnectInfo<SocketAddr>`, and flushes pending `JustAddedBatcher` items on graceful `SIGINT`/`SIGTERM` shutdown. |
| `lib.rs` | Declares all 20 server modules, wires `build_router(Arc<AppState>)`, applies route body limits and global `security_headers_middleware` (`X-Content-Type-Options`, `Referrer-Policy`, `Permissions-Policy`, `X-Frame-Options`, `STRICT_CSP`), and serves static assets + SPA fallback from `config.dist_dir`. |
| `config.rs` | Parses and validates all `MCHUB_*`, `JELLYFIN_*`, `JELLYSEERR_*`, `SONARR_*`, and `RADARR_*` environment variables into `Config`, validates `http`/`https` URLs, derives `public_origin`, and builds `PublicConfig`. |
| `error.rs` | `ApiError` enum and `ApiResult<T>` alias serializing as `mchub_models::ApiErrorResponse { error, code }`. Logs `Internal` errors server-side and returns a generic client message. |
| `crypto.rs` | AES-256-GCM encryption/decryption with random 96-bit `OsRng` nonces per write, `master.key` (`0600`) persistence when `MCHUB_SESSION_SECRET` is unset, CSPRNG session token generation, and SHA-256 token hashing. |
| `db.rs` | Bundled SQLite (`rusqlite` + `r2d2_sqlite`) in `WAL` mode (`foreign_keys = ON`, `busy_timeout = 5000`). Owns schema initialization, idempotent demo data seeding, and queries for users, sessions, chat channels/messages/reactions/read cursors, issues/votes/comments/merges, announcements, notifications, mutes, audit log, workspace continuity/drafts/devices, and `VACUUM INTO` snapshots. |
| `state.rs` | `AppState` container holding `Config`, `Db`, `Crypto`, `reqwest` clients (`http` 15s + `proxy_http` 30s, no auto-redirects), `ChatHub`, sliding-window limiters (`login_limiter`, `chat_limiter`, `issue_limiter`), `PlaybackSnapshotCache` (15-min TTL), `UpcomingCache` (5-min TTL), and `JustAddedBatcher`. |
| `auth.rs` | `AuthUser` Axum extractor (`mchub_session` cookie lookup + token decryption via `spawn_blocking`), login/logout/me handlers, CSRF `Origin`/`Referer` verification, forwarded-header helpers, and `SeerrStatus` builder. |
| `jellyfin.rs` | Jellyfin REST client (`Users/AuthenticateByName`, library home/search/live TV, artwork/avatar proxy, Quick Connect status & authorization, `/Sessions` playback diagnostics, live Admin Pulse, item metadata refresh) plus deterministic Demo Mode fixtures. |
| `media.rs` | Axum router for `/api/hub/media/*`, `/api/hub/users/:user_id/avatar`, and `/api/hub/jellyfin/quick-connect/*`. |
| `seerr.rs` | Jellyseerr / Seerr SSO authentication (`authenticate_with_jellyfin`, `authenticate_local`), `/api/hub/seerr/*` API router, authenticated reverse proxy (`/seerr-proxy/*` and root passthroughs), cookie-jar rotation, HTML/Location rewriting, `/seerr-bridge.js` injection, and Demo Mode preview page. |
| `chat.rs` | `ChatHub` WebSocket broker (presence tracking, live device registry, channel/global & user-targeted dispatch), `/api/hub/chat/*` REST router, and `GET /api/hub/ws` handler. |
| `sync.rs` | `/api/hub/sync*` REST router for multi-device workspace continuity state and scoped unsent drafts. |
| `issues.rs` | `/api/hub/issues*` REST router (CRUD, playback context, duplicate detection, voting, comments, duplicate merging, metadata refresh, and screenshot upload/download/delete). |
| `attachments.rs` | Binary image validation & metadata sanitizer (`sanitize_screenshot` for PNG, JPEG, WebP up to `4 MiB` / `8192×8192`) and safe on-disk storage under `$MCHUB_DATA_DIR/uploads/issues/`. |
| `announcements.rs` | `/api/hub/announcements*` REST router for admin-created banners and per-user dismissal synced across devices. |
| `notifications.rs` | `/api/hub/notifications*` REST router, `notify_user` helper, shared webhook secret extraction & constant-time comparison, and `POST /api/hub/webhooks/seerr`. |
| `admin.rs` | Admin-gated `/api/hub/admin/*` router (live pulse, usage insights, audit log, user list, chat mutes, backup listing/trigger, ops status, and outbound test alerts). |
| `backup.rs` | Online SQLite `VACUUM INTO` snapshot creation (mode `0600` inside `0700` `$MCHUB_DATA_DIR/backups/`), listing, and count-based rotation (`MCHUB_BACKUP_RETAIN_COUNT`). |
| `upcoming.rs` | Aggregates upcoming TV episodes and movie releases from Sonarr, Radarr, and Jellyseerr into `Vec<UpcomingDrop>` with in-memory TTL caching. |
| `webhooks.rs` | Outbound admin alert formatter and async dispatcher supporting Discord, ntfy, Pushover, Gotify, and Telegram (`NewIssue`, `OutageIssue`, `VoteThreshold`, `TestAlert`). |
| `ingest.rs` | `JustAddedBatcher` debouncer and `POST /api/hub/webhooks/just-added` handler parsing Jellyfin Webhook Plugin, Sonarr, and Radarr payloads into batched Library Bot posts. |

---

## 3. Frontend Module Map (`crates/mchub-web/src/`)

| Module | Responsibility |
| :--- | :--- |
| `main.rs` | WASM entry point mounting the root Leptos `App` into `document.body`. |
| `lib.rs` | `Route` enum (`Home`, `Seerr`, `Discuss`, `Issues`, `Guide`, `Login`), `AppContext` reactive signals (session, config, theme, `Aa` comfort text size, WebSocket event bus, announcements, notifications, unread counts, multi-device workspace sync, drafts, device registry, toasts), and browser History API routing. |
| `api.rs` | Typed `fetch` helpers (`api_get`, `api_post`, `api_post_empty`, `api_put`, `api_patch`, `api_delete`), URL/query helpers (`safe_return_to`, `encode_uri_component`), WebSocket URL builder, relative/local time formatters, and transcode reason humanizer. |
| `icons.rs` | `IconName` enum and `<Icon>` component rendering 24×24 Lucide-derived stroke SVGs (`stroke-width="1.75"`, `aria-hidden="true"`). |
| `components.rs` | Shared AetherFlow UI v2 primitives (`Chip`, `Dot`, `Callout`, `EmptyState`, `Avatar`, `KpiTile`, `MediaTagChip`, `PosterThumb`). |
| `shell.rs` | Application shell: desktop collapsible sidebar / foldable 80px rail / 5-tab mobile bottom dock, top header bar, live WS connection & device mirror manager, announcement banner strip, Account & Display Settings popover, notification inbox popover, and toast host. |
| `modals.rs` | Shared modals including **Connect a TV** (6-digit Jellyfin Quick Connect pairing) and admin **Post Announcement** dialog. |
| `admin_pulse.rs` | Slide-over **Admin Operations** drawer (Live Stream Pulse, Usage Insights, Audit Log, Chat Mutes, Backup Manager, Ops Status, and Test Alerts). |
| `pages/login.rs` | Jellyfin sign-in screen (`/login`) with Demo Mode hints when enabled. |
| `pages/home.rs` | Media-first Home hub (`/`) with library search, Continue Watching, Recently Added Movies & TV Shows, Live TV, Coming Soon strip, Continuity Resume bar, and Overview KPI tiles. |
| `pages/seerr.rs` | Embedded Requests workspace (`/seerr`) hosting the same-origin `/seerr-proxy/` iframe, account link/unlink flow, and Demo Mode preview. |
| `pages/discuss.rs` | Community Chat workspace (`/discuss`) with channel rail, presence list, pinned messages, spoiler blocks, `@mentions`, media tags, emoji reactions, unread dividers, typing indicators, draft sync, and 2-pane thread panel. |
| `pages/issues.rs` | Guided Help & Fixes workspace (`/issues`) with device picker, catalog autocomplete, live playback auto-detection, duplicate suggestions, `Me too` voting, screenshot uploader, and detail/triage drawer. |
| `pages/guide.rs` | TV & App Setup guide (`/guide`) with one-click watch address copy, Quick Connect launcher, and platform setup cards. |

### Shared Models (`crates/mchub-models/src/lib.rs`)
Shared `serde` DTOs, validation bounds (`MAX_SCREENSHOT_BYTES`, `MAX_DRAFT_JSON_CHARS`, `MAX_MESSAGE_CHARS`, etc.), `REACTION_CHOICES`, `ADMIN_CANNED_REPLIES`, and canonical enums (`MediaKind`, `Platform`, `IssueStatus`, `IssueSeverity`, `AnnouncementTone`, `NotificationKind`, `DeviceFormFactor`, `WsClientEvent`, `WsServerEvent`) compiled for both native server and `wasm32-unknown-unknown`.

---

## 4. Exact CSS Class Vocabulary (`styles/mchub.css`)

All styling obeys **AetherFlow UI v2 ("Softened A")** — mechanically verified by `crates/mchub-web/tests/design_contract.rs`:
- Zero CSS gradients (`linear-gradient`, `radial-gradient`, `conic-gradient`), zero `backdrop-filter`, zero `text-shadow`, zero `filter: drop-shadow(...)`.
- Overlay-only `box-shadow` (`none` or `var(--af-v2-shadow-popover)`).
- Radius values strictly from `{0, 0px, 4px, 6px, 8px, 12px, 50%, var(--af-radius-sm|md|lg|control)}`.
- Exact `--af-*` dark/light token parity between `:root` and `html[data-theme="light"]` (never `.light`).
- Zero `overflow-x: hidden` on `html`/`body` (use `overflow-x: clip`), zero `display: ... !important`, zero `font-weight: 700`/`bold` (max `600`), all font sizes >= `12px`, `dl, dd { margin: 0; }` reset, and zero inline `style="..."` attributes in Rust templates.
- Comfort typography (`data-text-size="large"`, `--af-ts-base`), `100dvh`, and dual-screen foldable media queries (`horizontal-viewport-segments: 2`, `vertical-viewport-segments: 2`).

### Shell & Chrome (`shell.rs`)
- `.af-shell`, `.af-sidebar`, `.af-sidebar-expanded`, `.af-logo-button`, `.af-sidebar-logo`, `.af-logo-mark`, `.af-logo-title`, `.af-logo-sub`, `.af-sidebar-nav`, `.af-sidebar-footer`
- `.af-nav-button`, `.af-nav-active`, `.af-nav-icon`, `.af-nav-label`, `.af-nav-count`
- `.af-nav-home`, `.af-nav-seerr`, `.af-nav-discuss`, `.af-nav-issues`, `.af-nav-guide`
- `.af-shell-main`, `.af-header`, `.af-header-left`, `.af-header-heading`, `.af-header-title`, `.af-header-sub`, `.af-header-actions`, `.af-header-toggle`
- `.af-connection`, `.af-connection-label`, `.af-user-pill`, `.af-user-name`
- `.af-main-scroll`, `.af-main-scroll--locked` (for full-bleed `/seerr` and `/discuss` routes so inner frame/chat panes own scroll cleanly)
- `.af-mobile-nav`, `.af-mobile-nav-btn`, `.af-mobile-nav-active`
- `.af-toast-host`, `.af-toast` (`data-tone="ok"|"warn"|"bad"|"accent"`)
- `.af-public-toolbar`, `.af-login-page`, `.af-login-panel`, `.af-login-brand`, `.af-login-title`, `.af-login-lede`, `.af-login-form`, `.af-login-foot`

### Shared UI v2 Primitives (`[data-ui="v2"]`)
- Page root: `.af-page`, `.af-page--full`
- Page header: `.af-v2-page-head`, `.af-v2-page-head-copy`, `.af-v2-page-title` (24px / 600), `.af-v2-lede` (14px, muted), `.af-v2-page-actions`
- Section header: `.af-v2-section`, `.af-v2-section-head`, `.af-v2-section-title` (15px / 600), `.af-v2-section-meta` (13px, faint, `tabular-nums`), `.af-v2-section-actions`
- Containers: `.af-v2-panel`, `.af-v2-panel--pad`, `.af-v2-card`
- KPI strip: `.af-v2-strip`, `.af-v2-tile`, `.af-v2-tile-label`, `.af-v2-tile-val-row`, `.af-v2-tile-value`, `.af-v2-tile-unit`, `.af-v2-tile-meta`
- Buttons: `.af-v2-btn` (`data-variant="ghost"`, `data-tone="accent"|"ok"|"warn"|"bad"`, `--sm`, `--xs`, `--lg`, `--block`, `--active`), `.af-v2-btn-primary` (`--sm`, `--block`), `.af-v2-icon-btn` (`--sm`)
- Chips & dots: `.af-v2-chip`, `.af-v2-dot` (`data-tone="ok"|"warn"|"bad"|"accent"|"idle"`)
- Callouts: `.af-v2-callout`, `.af-v2-callout-icon`, `.af-v2-callout-content`, `.af-v2-callout-title`, `.af-v2-callout-body`, `.af-v2-callout-actions`
- Forms: `.af-v2-field`, `.af-v2-label`, `.af-v2-hint`, `.af-v2-input`, `.af-v2-textarea`, `.af-v2-select`, `.af-v2-search`, `.af-v2-search-icon`, `.af-v2-field-row`
- Toolbar & segmented switch: `.af-v2-toolbar`, `.af-v2-toolbar-group`, `.af-v2-toolbar-spacer`, `.af-v2-seg`, `.af-v2-seg-btn`, `.af-v2-seg-btn--active`
- Meter: `.af-v2-meter`, `.af-v2-meter-fill`
- Rows, facts, scroll, empty, avatar, skeleton: `.af-v2-rows`, `.af-v2-row`, `.af-v2-facts`, `.af-v2-fact`, `.af-v2-fact-label`, `.af-v2-fact-value`, `.af-v2-scroll`, `.af-v2-empty`, `.af-v2-empty-icon`, `.af-v2-empty-title`, `.af-v2-empty-hint`, `.af-v2-avatar` (`--sm`, `--lg`), `.af-v2-avatar-img`, `.af-v2-skeleton`
- Media tag chip: `.mh-media-tag`, `.mh-media-tag-kind`, `.mh-media-tag-title`, `.mh-media-tag-remove`
- Modal, Drawer & Popover: `.mh-backdrop`, `.mh-modal`, `.mh-drawer`, `.mh-dialog-head`, `.mh-dialog-title`, `.mh-dialog-sub`, `.mh-dialog-body`, `.mh-dialog-foot`, `.mh-pop-wrap`, `.mh-popover`
- Icons: `.af-icon` (16px), `.af-icon--sm` (14px), `.af-icon--lg` (20px)

### Page Vocabularies
- **Home (`pages/home.rs`)**: `.mh-home`, `.mh-search-bar`, `.mh-media-grid`, `.mh-media-grid--wide`, `.mh-media-card`, `.mh-poster`, `.mh-poster--wide`, `.mh-poster-img`, `.mh-poster-fallback`, `.mh-media-body`, `.mh-media-title`, `.mh-media-meta`, `.mh-media-actions`, `.mh-live-grid`, `.mh-live-card`, `.mh-live-head`, `.mh-live-ch-num`, `.mh-live-name`, `.mh-live-prog`
- **Requests (`pages/seerr.rs`)**: `.mh-seerr`, `.mh-seerr-bar`, `.mh-seerr-bar-left`, `.mh-seerr-bar-right`, `.mh-seerr-title`, `.mh-seerr-stage`, `.mh-seerr-frame`, `.mh-seerr-state`
- **Discuss (`pages/discuss.rs` — AetherFlow UI v2 split workspace)**: `.mh-discuss`, `.mh-discuss--with-thread`, `.mh-chan-rail`, `.mh-chan-rail--open`, `.mh-chan-rail-head`, `.mh-chan-group-label`, `.mh-chan-list`, `.mh-chan-item`, `.mh-chan-item--active`, `.mh-chan-name`, `.mh-chan-desc`, `.mh-chan-count`, `.mh-presence`, `.mh-presence-list`, `.mh-presence-row`, `.mh-presence-name`, `.mh-chat-col`, `.mh-chat-head`, `.mh-chat-head-left`, `.mh-chat-head-title`, `.mh-chat-head-desc`, `.mh-chat-head-actions`, `.mh-chat-rail-btn`, `.mh-pinned-panel`, `.mh-pinned-item`, `.mh-chat-stream`, `.mh-msg`, `.mh-msg--pinned`, `.mh-msg-avatar`, `.mh-msg-main`, `.mh-msg-head`, `.mh-msg-author`, `.mh-msg-time`, `.mh-msg-edited`, `.mh-msg-thread-title`, `.mh-msg-body`, `.mh-msg-media`, `.mh-msg-foot`, `.mh-msg-thread-btn`, `.mh-msg-actions`, `.mh-msg-edit-box`, `.mh-typing-bar`, `.mh-composer-wrap`, `.mh-composer`, `.mh-composer-top`, `.mh-composer-thread-input`, `.mh-composer-input`, `.mh-composer-bar`, `.mh-composer-tools`, `.mh-composer-hint`, `.mh-picker-results`, `.mh-picker-item`, `.mh-picker-item-meta`, `.mh-thread-pane`, `.mh-thread-head`, `.mh-thread-root`, `.mh-thread-replies`, `.mh-thread-divider`
- **Help & Fixes (`pages/issues.rs`)**: `.mh-issues`, `.mh-issue-list`, `.mh-issue-row`, `.mh-issue-vote`, `.mh-issue-vote--active`, `.mh-issue-vote-num`, `.mh-issue-main`, `.mh-issue-top`, `.mh-issue-title`, `.mh-issue-badges`, `.mh-issue-excerpt`, `.mh-issue-meta`, `.mh-issue-aside`, `.mh-platform-grid`, `.mh-platform-tile`, `.mh-platform-tile--active`, `.mh-symptom-grid`, `.mh-symptom-chip`, `.mh-symptom-chip--active`, `.mh-suggest-list`, `.mh-suggest-item`, `.mh-form-section`, `.mh-form-step-title`, `.mh-detail-summary`, `.mh-detail-desc`, `.mh-triage-box`, `.mh-comments-list`, `.mh-comment`, `.mh-comment--system`, `.mh-comment-head`, `.mh-comment-body`, `.mh-comment-form`
