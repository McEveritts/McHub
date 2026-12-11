# McHub Architecture & Shared Contracts

**Example Public URL:** `https://hub.example.com`
**Stack:** Rust (Axum 0.8 + bundled SQLite `rusqlite` WAL + AES-256-GCM + `reqwest` rustls) + Leptos 0.8 CSR WebAssembly (`mchub-web`, built with `trunk`).
**Design System:** AetherFlow UI v2 ("Softened A") — flat fill-first surfaces (`--af-bg-canvas`, `--af-v2-surface-1/2/3/sunken`), faint subtle edges (`--af-v2-border-subtle`), 3-step radius scale (`6px` / `8px` / `12px`, plus `0`, `4px`, `50%`), zero CSS gradients, zero `backdrop-filter`, zero `text-shadow`/`drop-shadow()`, overlay-only `box-shadow`, 2px left-rule callouts, one solid filled primary CTA per active view, strict CSP (`style-src 'self'`, zero inline `style="..."` in Rust templates), complete dark & light theme parity, `AF Inter` self-hosted variable font, 24×24 Lucide stroke icons, >=44px/48px touch targets, foldable viewport-segment layouts, and reduced motion support.

---

## 1. HTTP & WebSocket API Contract

All McHub backend endpoints live under `/api/hub/*` so Jellyseerr's `/api/v1/*` and `/_next/*` routes never collide.

- **Body limits**: `/api/hub/*` enforces a `2 MiB` default limit; `/api/hub/issues/:id/screenshot` enforces `MAX_SCREENSHOT_BYTES + 4096` (`4 MiB + 4 KiB`); `/seerr-proxy/*` and Seerr root passthroughs enforce `16 MiB`.
- **Trusted-proxy handling & CSRF / CSWSH protection**: `strip_untrusted_proxy_headers_middleware` strips `X-Forwarded-For`, `X-Real-IP`, `X-Forwarded-Proto`, `X-Forwarded-Host`, and `Forwarded` unless `MCHUB_TRUST_PROXY=true` and the direct TCP peer matches `MCHUB_TRUSTED_PROXIES` (default `127.0.0.0/8,::1/128`). State-changing `/api/hub/*` endpoints and mutating `/seerr-proxy/*` requests validate `Origin` / `Referer` against `MCHUB_PUBLIC_URL`, `Host`, and trusted `X-Forwarded-Host`; `GET /api/hub/ws` requires an explicit same-origin `Origin` header. Inbound webhooks (`/api/hub/webhooks/*`) authenticate via shared secret instead of session cookies.
- **Role guards & session revalidation**: Endpoints marked *(admin)* revalidate the caller's Jellyfin session against `/Users/Me` every 15 minutes (`SessionValidationCache`) and require `auth.session.user.is_admin == true`, returning `403 Forbidden` otherwise. Operations escalating to `JELLYFIN_API_KEY` force fresh caller token revalidation first.

### Public & Auth (`lib.rs`, `auth.rs`)
- `GET  /api/hub/health` -> `200 { "status": "ok", "demo_mode": bool }` (cheap liveness probe; does not touch SQLite or disk)
- `GET  /api/hub/ready` -> `200 { "status": "ready", "checks": { "database": "ok", "frontend": "ok" } }` or `503 { "status": "not_ready", "reason": String, "checks": { "database": String, "frontend": String } }` (readiness probe verifying SQLite `SELECT 1` and `$MCHUB_DIST_DIR/index.html`)
- `GET  /api/hub/config` -> `200 PublicConfig`
- `POST /api/hub/auth/login` (`LoginRequest`) -> `200 SessionResponse` + `Set-Cookie: mchub_session=<opaque>; HttpOnly; SameSite=Lax; Path=/[; Secure]; Max-Age=...` + `Cache-Control: no-store`
  - Authenticates with Jellyfin (`POST {JELLYFIN_URL}/Users/AuthenticateByName`). Plaintext passwords are never persisted.
  - Best-effort follow-up SSO login against Jellyseerr (`POST {JELLYSEERR_URL}/api/v1/auth/jellyfin`) capturing the `connect.sid` cookie jar into the encrypted SQLite session (`seerr_cookies_enc`). Login still succeeds if Jellyseerr is unreachable or unlinked (`seerr.connected = false`, `seerr.last_error = Some(...)`).
  - Rate-limited via multi-bucket `AppState::login_limiter` (`AuthRateLimiter`: per-IP, per-IP+account, and per-account sliding windows).
- `POST /api/hub/auth/logout` -> `200 { "ok": true }` + `Cache-Control: no-store` (invalidates session caches, deletes session row, immediately closes that session's WebSockets with code `4001` `"session_revoked"`, clears cookie, notifies Jellyfin best-effort).
- `GET  /api/hub/auth/me` -> `200 SessionResponse` + `Cache-Control: no-store` (or `401`; revalidates against Jellyfin `/Users/Me` every 15 min).
- `GET  /api/hub/auth/sessions` -> `200 AuthSessionsResponse` + `Cache-Control: no-store` (lists the caller's active McHub sessions with opaque SHA-256-derived public `id`, `created_at`, throttled `last_seen_at`, `expires_at`, User-Agent-derived `device_label`, `/24` IPv4 or `/48` IPv6 truncated `ip_prefix`, and `is_current`).
- `DELETE /api/hub/auth/sessions/:id` -> `200 RevokeSessionResponse` + `Cache-Control: no-store` (CSRF-checked; revokes one of the caller's sessions by opaque public id, clears the session cookie if revoking the current session, immediately closes matching WebSockets with close code `4001` `"session_revoked"`, and notifies Jellyfin best-effort).
- `POST /api/hub/auth/sessions/revoke-others` -> `200 RevokeOtherSessionsResponse` + `Cache-Control: no-store` (CSRF-checked; revokes all of the caller's sessions except the current one, immediately closes their WebSockets with close code `4001` `"session_revoked"`, and notifies Jellyfin best-effort).

### Jellyfin Media & Quick Connect (`media.rs`, `jellyfin.rs`, `upcoming.rs`) — requires session
- `GET  /api/hub/media/home` -> `200 MediaHomeResponse` (Continue Watching, Recently Added Movies & TV Shows, Live TV, upcoming drops, live hub counts; caches per-user Jellyfin payload in `MediaHomeCache` for 20s, invalidated on Just Added ingest publish)
- `GET  /api/hub/media/search?q=<query>&kind=<movie|series|episode|live_tv>&limit=<1..30>` -> `200 MediaSearchResponse`
- `GET  /api/hub/media/live` -> `200 Vec<MediaItem>`
- `GET  /api/hub/media/upcoming` -> `200 Vec<UpcomingDrop>` (aggregated from Sonarr/Radarr calendars with 5-minute `UpcomingCache`, falling back to Jellyseerr or demo schedule)
- `GET  /api/hub/media/image/:item_id?max_width=<u32>&kind=<primary|backdrop|thumb|logo>` -> streams proxied Jellyfin item image (`primary` falls back to `Backdrop/0` on `404`) bounded to `10 MiB` (`image/jpeg|png|webp|gif|avif`, or `image/svg+xml` in demo mode) with `Cross-Origin-Resource-Policy: same-origin`. Validates `is_safe_media_id`.
- `GET  /api/hub/users/:user_id/avatar` -> streams proxied Jellyfin user avatar bounded to `10 MiB` (or `404` when absent). Validates `is_safe_media_id`.
- `GET  /api/hub/jellyfin/quick-connect/status` -> `200 QuickConnectStatus`
- `POST /api/hub/jellyfin/quick-connect/authorize` (`QuickConnectAuthorizeRequest`) -> `200 QuickConnectAuthorizeResponse` (CSRF-checked, rate-limited via multi-bucket `quick_connect_limiter`)

### Native Video Player (`player/{mod,registry,profile,hls,jf,proxy,demo}.rs`) — requires session
All paths match `mchub_models::player_paths`. Upstream Jellyfin requests authenticate strictly via `Authorization: MediaBrowser …` (never query tokens), and all stream/subtitle/attachment/event/stats handles are 128-bit lowercase-hex capabilities bound to session token hash, user ID, and item ID (mismatches return `404` `handle_expired`, except idempotent `stop` returning `200 { "ok": true, "handle_alive": false }`). Concurrent upstream media requests are capped at `16` per user and `256` globally (`429` `too_many_requests`). Media responses carry `Cross-Origin-Resource-Policy: same-origin`, `X-Content-Type-Options: nosniff`, and allowlisted headers only. Full contract in `docs/NATIVE_PLAYER.md`.
- `GET  /api/hub/media/{item_id}/player` -> `200 PlayerItemResponse` (resolves `Series` via Next Up / first episode and `Season` via first unplayed / first episode with `resolved_from`, maps `/Users/Me` playback prefs, chapters capped at `MAX_PLAYER_CHAPTERS`, width-320 or smallest trickplay manifest, `/MediaSegments/{id}` with case-insensitive whole-name chapter fallback, alternate versions when `>= 2`, episode queues avoiding season-0 specials for non-specials, and live TV programme + numerically sorted wrapping channel guide; non-playable types return `404` `not_playable`).
- `POST /api/hub/media/{item_id}/playback` (`PlaybackStartRequest`) -> `200 PlaybackSession` (CSRF-checked, `30/min/user` `rate_limited`; builds a Jellyfin 12.4 `DeviceProfile` without `ResponseProfiles` from `ClientMediaCapabilities`, calls `POST /Items/{id}/PlaybackInfo` with a JSON body, maps `NotAllowed`/`NoCompatibleStream`/`RateLimitExceeded` to `403`/`422`/`429`, supports `replaces_handle` encoding cleanup via `DELETE /Videos/ActiveEncodings` without reporting `Stopped`, and caps live handles at `6` per user by evicting and stopping the oldest).
- `POST /api/hub/media/{item_id}/playback/{handle}/events` (`PlaybackEventRequest`, max `4 KiB`, accepts any `Content-Type` for `sendBeacon`) -> `200 PlaybackEventResponse` (CSRF-checked, `240/min/user` `rate_limited`; forwards to `/Sessions/Playing`, `/Progress`, `/Ping?playSessionId=` with empty body, and `/Stopped` plus `/LiveStreams/Close` when live; idle handles expire after `300s` via a `30s` background reaper, and session logout/revocation/ban/deletion stops matching handles; records a 10-minute recently stopped snapshot for `/api/hub/issues/playback-context`).
- `GET  /api/hub/media/{item_id}/playback/{handle}/stats` -> `200 PlaybackServerStats` (`30/min/user` `rate_limited`; queries `/Sessions?deviceId=` and maps `TranscodingInfo`).
- `GET, HEAD /api/hub/media/{item_id}/stream/{handle}/direct` -> Range-aware progressive proxy (`200`/`206`/`304`/`416`, `Cache-Control: private, no-store`, dedicated `media_http` client with no total timeout, `10s` connect, `120s` read, no redirects, no auto-decompression).
- `GET  /api/hub/media/{item_id}/stream/{handle}/hls/{*path}` -> strict allowlist (`master.m3u8`, `main.m3u8`, `live.m3u8`, `hls1/{name}/{seg}.{ext}`, live bare `hls/{dir}/{file}.{ext}`), `4 KiB` query allowlist pinning `DeviceId`/`PlaySessionId` (and `LiveStreamId` when live) and stripping auth keys, and playlist rewriting (`4 MiB` cap, drops `#EXT-X-IMAGE-STREAM-INF` and `#EXT-X-I-FRAME-STREAM-INF`, rejects non-relative/traversal URIs and encrypted `#EXT-X-KEY` / `#EXT-X-SESSION-KEY`).
- `GET  /api/hub/media/{item_id}/subtitles/{handle}/{index}/stream.{ext}` -> text subtitles (`js`, `vtt`, `ass`, `ssa`) and Range-enabled bitmap subtitles (`sup`, `sub`) via validated stored `DeliveryUrl` (`20 MiB` cap).
- `GET  /api/hub/media/{item_id}/attachments/{handle}/{index}` -> embedded font attachment bytes for allowlisted font indexes (`50 MiB` cap).
- `GET  /api/hub/media/{item_id}/trickplay/{width}/{index}.jpg?msid=` -> trickplay JPEG tile sheet (`width <= 1920`, `index <= 9999`, `8 MiB` cap, session-only).
- `GET  /api/hub/media/{item_id}/chapters/{index}/image` -> chapter thumbnail image (`index <= 9999`, `8 MiB` cap, session-only).
- `GET  /api/hub/media/bitrate-test?size=` -> deterministic incompressible xorshift64* stream clamped to `64 KiB`–`10 MiB` (`6/min/user` `rate_limited`, `Cache-Control: no-store, no-transform`).
- In `MCHUB_DEMO_MODE=true` (without `JELLYFIN_URL`), player endpoints serve synthetic MIT-licensed assets embedded from `crates/mchub-server/assets/demo-player/` (`demo.mp4`, `demo-trickplay-320.jpg`, `demo.en.tracks.json`, `demo.en.vtt`, `demo.styled.ass`) with Range support, chapters, Intro/Outro segments, series episode queues, and live channels (`is_live: true`, `can_seek: false`).

### Jellyseerr SSO & Authenticating Reverse Proxy (`seerr.rs`) — requires session
- `GET  /api/hub/seerr/status?verify=<bool>` -> `200 SeerrStatus` + `Cache-Control: no-store` (optionally probes `/api/v1/auth/me` when `verify=true`)
- `POST /api/hub/seerr/connect` (`SeerrConnectRequest`) -> `200 SeerrStatus` + `Cache-Control: no-store` (authenticates via Jellyfin or Local endpoint, stores encrypted cookie jar on active session, emits session-scoped `WsServerEvent::SeerrStatusUpdated`; CSRF-checked, rate-limited via multi-bucket `seerr_connect_limiter`)
- `POST /api/hub/seerr/disconnect` -> `200 SeerrStatus` + `Cache-Control: no-store` (clears stored Seerr cookies on active session, emits session-scoped `WsServerEvent::SeerrStatusUpdated`; CSRF-checked)
- `ANY  /seerr-proxy`, `ANY /seerr-proxy/`, `ANY /seerr-proxy/*path` -> authenticated reverse proxy to `JELLYSEERR_URL` injecting the caller's decrypted upstream `Cookie` header. Canonicalizes paths against traversal/redirect escapes, rewrites `Location`, captures refreshed `Set-Cookie` headers back into the encrypted session, sets `Cache-Control: private, no-store` on authenticated responses (except content-hashed `/_next/static/*` assets), rewrites HTML root-relative attributes (deliberately leaving `/_next/*` asset URLs root-relative so they are served by the authenticated root passthrough, because Turbopack's runtime keys chunks on the literal script `src`), and injects `<script src="/seerr-bridge.js"></script>` into `<head>` (external script, never inline). In `MCHUB_DEMO_MODE=true` without a live `JELLYSEERR_URL`, serves a built-in interactive demo Jellyseerr preview page showing the signed-in user.
- Authenticated root passthrough routes for Jellyseerr's Next.js assets/APIs (returns `401` if unauthenticated or `404` if Seerr is unconfigured):
  - `ANY /_next/*path`
  - `ANY /api/v1/*path`
  - `ANY /imageproxy/*path`
  - `ANY /avatarproxy/*path`
  - `ANY /images/*path`

### Chat / Discuss (`chat.rs`) — requires session
- `GET    /api/hub/chat/users` -> `200 Vec<UserSummary>` (for `@mention` autocomplete)
- `GET    /api/hub/chat/channels` -> `200 ChannelsResponse` (active channels ordered by `sort_order` with per-user unread counts + currently online users; archived channels are omitted)
- `GET    /api/hub/chat/channels/:slug/messages?before=<iso|iso|id>&before_id=<id>&q=<search>&limit=<1..150>` -> `200 ChannelMessagesResponse` (top-level messages with `parent_id IS NULL`, plus pinned messages, ordered oldest-to-newest for display; returns `next_before: Option<String>` as composite `"<created_at>|<id>"` cursor when `has_more` is true, and accepts either composite `before=<created_at>|<id>` or separate `before=<created_at>&before_id=<id>` for tie-safe pagination; direct-linked archived channels remain readable with `channel.archived_at` set and `unread_count = 0`)
- `POST   /api/hub/chat/channels/:slug/messages` (`SendMessageRequest`) -> `201 ChatMessage` (returns `409 Conflict` if the channel is archived; checks active mute & `chat_limiter`, notifies `@mentions` & thread participants, broadcasts `WsServerEvent::MessageCreated`)
- `POST   /api/hub/chat/channels/:slug/read` (`MarkChannelReadRequest`) -> `200 MarkChannelReadResponse` (persists per-user read cursor, sends `WsServerEvent::ChannelReadUpdated` to user's devices)
- `GET    /api/hub/chat/messages/:id/thread?limit=<1..250>` -> `200 ThreadResponse` (`{ root, replies, has_more }`; returns up to `limit` newest replies ordered oldest-to-newest, default/max `250`, with `has_more: true` if older replies exist)
- `PATCH  /api/hub/chat/messages/:id` (`EditMessageRequest`) -> `200 ChatMessage` (author only; returns `409 Conflict` if the channel is archived; enforces active mute & `chat_limiter` for non-admin users; broadcasts `MessageUpdated`)
- `DELETE /api/hub/chat/messages/:id` -> `200 { "ok": true }` (author or admin; cascades replies; records admin audit log when deleted by admin; broadcasts `MessageDeleted`)
- `PATCH  /api/hub/chat/messages/:id/pin` (`PinMessageRequest`) -> `200 ChatMessage` *(admin)* (records audit entry; broadcasts `MessageUpdated`)
- `POST   /api/hub/chat/messages/:id/reactions` (`ToggleReactionRequest`) -> `200 MessageReactionsResponse` (enforces active mute via `ensure_not_muted`; returns `409 Conflict` if the message's channel is archived; validates against `REACTION_CHOICES`; broadcasts `MessageReactionUpdated`)
- `POST   /api/hub/chat/messages/:id/report` (`CreateMessageReportRequest`) -> `201`/`200 MessageReportResponse` (idempotent per reporter/message while open; rejects self-reports and deleted messages; rate-limited via `report_limiter`; notifies connected admins with `WsServerEvent::ModerationReportsUpdated`)

### Multi-Device Continuity & Sync (`sync.rs`) — requires session
- `GET    /api/hub/sync` -> `200 SyncSnapshotResponse` (persisted workspace state, synced drafts, and merged active/recent devices)
- `PUT    /api/hub/sync/state` (`UpdateWorkspaceStateRequest`) -> `200 UserWorkspaceState` (updates theme, text size, active route, chat/issue filters, and live device metadata; emits `WorkspaceStateSynced` and `DevicesUpdated` to the user's connected sockets)
- `PUT    /api/hub/sync/drafts` (`UpsertDraftRequest`) -> `200 SyncedDraft` (persists scoped draft payload up to `MAX_DRAFT_JSON_CHARS` with strictly monotonic per-scope revisions via `user_draft_revisions` and emits `DraftSynced` to the user's devices)
- `DELETE /api/hub/sync/drafts/:scope?device_id=&device_label=` -> `200 { "ok": true, "scope": String, "revision": i64 }` (clears draft, advances revision monotonically, and emits `DraftCleared` to the user's devices)

### Real-Time WebSocket (`chat.rs`) — requires session + same-origin `Origin`
- `GET /api/hub/ws` -> WebSocket upgrade backed by `ChatHub` (revalidates Jellyfin session on upgrade; periodic 30s keepalive verifies the session remains active in SQLite).
  - **Fanout & backpressure**: Global events broadcast over a `512`-slot channel; per-user events route over dedicated per-connection channels (`128`-slot). If a client lags behind either channel, the server closes the socket with WebSocket close code **`4000`** and reason **`"resync"`** so the client reconnects and reloads fresh state.
  - **Session-scoped events & instant revocation**: `SeerrStatusUpdated` is delivered strictly to WebSocket connections sharing the caller's session (`send_to_session` keyed by `token_hash`), not user-wide across other sessions. Revoking or logging out a session (`disconnect_session` / `disconnect_other_sessions`) or suspending an account (`disconnect_user_sessions`) immediately disconnects affected sockets with close code **`4001`** and reason **`"session_revoked"`**. Admin-only events (`ModerationReportsUpdated`) are delivered strictly to connected admin sockets (`send_to_admins`).
  - **Client events (`WsClientEvent`)**: `Subscribe`, `Typing`, `Ping`, `DeviceHello`, `SyncWorkspace`, `SyncDraft`, `ClearDraft`.
  - **Server events (`WsServerEvent`)**: `Ready`, `Presence`, `MessageCreated`, `MessageUpdated`, `MessageDeleted`, `MessageReactionUpdated`, `ChannelReadUpdated`, `ChannelsUpdated`, `AnnouncementCreated`, `AnnouncementRemoved`, `AnnouncementDismissed`, `NotificationCreated`, `NotificationsRead`, `Typing`, `Pong`, `Error`, `IssueCreated`, `IssueUpdated`, `IssueDeleted`, `IssueVoted`, `IssueCommentCreated`, `IssueMerged`, `SeerrStatusUpdated`, `SyncSnapshot`, `WorkspaceStateSynced`, `DraftSynced`, `DraftCleared`, `DevicesUpdated`, `ModerationReportsUpdated`, `NotificationPrefsUpdated`.

### Issues / Help & Fixes (`issues.rs`, `attachments.rs`, `webhooks.rs`) — requires session
- `GET    /api/hub/issues?status=&media_kind=&platform=&severity=&q=&mine=<bool>&sort=<newest|votes|updated>&limit=&offset=` -> `200 IssueListResponse`
- `POST   /api/hub/issues` (`CreateIssueRequest`) -> `201 IssueSummary` (enforces active mute via `ensure_not_muted`; rate-limited via `issue_limiter`; consumes optional `PlaybackSnapshotCache` token; dispatches outbound admin alerts — latching `Outage` alerts once per issue via `alert_outage_notified_at`; broadcasts `IssueCreated`)
- `GET    /api/hub/issues/playback-context` -> `200 PlaybackContextResponse` (prefers the caller's most recent live or recently stopped `<= 10 min` native-player handle from `PlayerRegistry` before falling back to active Jellyfin `/Sessions` scraping, and caches a short-lived snapshot token)
- `GET    /api/hub/issues/duplicates?item_id=&title=&kind=` -> `200 DuplicateCheckResponse` (suggests matching open/investigating reports)
- `GET    /api/hub/issues/:id` -> `200 IssueDetailResponse` (includes `merged_into_summary` when viewing a merged duplicate)
- `PATCH  /api/hub/issues/:id` (`UpdateIssueRequest`) -> `200 IssueSummary` (admin can update `status`, `severity`, `admin_note`; reporter can adjust `severity` while `open` — rate-limited via `issue_severity_limiter` at 4/300s — or close own open/investigating issue to `resolved`; returns `409 Conflict` naming the canonical target if the issue is a merged duplicate; outage alerts are latched once per issue and queued via `alert_outbox`; auto-appends `is_status_note` comment on status/note changes; notifies watchers; broadcasts `IssueUpdated`)
- `DELETE /api/hub/issues/:id` -> `200 { "ok": true }` (reporter while open, or admin; atomically reopens any merged duplicate sources by clearing `merged_into_id` and setting status to `open`, records `issue_unmerged`/`issue_deleted` audit entries in the same transaction, removes watchers/votes, deletes attached screenshot file, and broadcasts `IssueDeleted` plus `IssueUpdated` for reopened sources)
- `POST   /api/hub/issues/:id/vote` -> `200 VoteResponse` (resolves merged duplicate chains via `resolve_canonical_issue_id` so voting on a merged duplicate transparently redirects to the canonical target issue and returns the canonical `VoteResponse.issue_id`; atomically toggles `Me too` confirmation; queues a durable one-shot vote-threshold admin alert into `alert_outbox` when `vote_count >= MCHUB_ALERT_VOTE_THRESHOLD`; broadcasts `IssueVoted`)
- `POST   /api/hub/issues/:id/comments` (`CreateIssueCommentRequest`) -> `201 IssueComment` (enforces active mute via `ensure_not_muted`; returns `409 Conflict` naming the canonical target on merged duplicates; notifies issue watchers & `@mentions`; broadcasts `IssueCommentCreated`)
- `POST   /api/hub/issues/:id/merge` (`MergeIssueRequest`) -> `200 MergeIssueResponse` *(admin)* (merges duplicate ticket & votes into target, notifies watchers, records audit entry, queues durable vote-threshold alert into `alert_outbox` if target crosses threshold, broadcasts `IssueMerged`)
- `POST   /api/hub/issues/:id/unmerge` -> `200 IssueSummary` *(admin, CSRF-verified)* (clears `merged_into_id`, reopens the source issue to `open`, appends a system status comment, records an `issue_unmerged` audit entry in the same transaction, and broadcasts `IssueUpdated` + `IssueCommentCreated`)
- `POST   /api/hub/issues/:id/refresh-metadata` -> `200 RefreshMetadataResponse` *(admin)* (triggers Jellyfin metadata refresh for the issue's `media_item_id`, records audit entry)
- `GET    /api/hub/issues/:id/screenshot` -> serves sanitized PNG/JPEG/WebP screenshot with `X-Content-Type-Options: nosniff`, `Content-Security-Policy: default-src 'none'; sandbox`, `Cache-Control: private, max-age=300`
- `POST   /api/hub/issues/:id/screenshot` (raw image bytes, max `4 MiB`) -> `200 ScreenshotUploadResponse` (returns `409 Conflict` naming the canonical target on merged duplicates; admin at any status, or reporter **only while `open`** and rate-limited via `screenshot_limiter` at 6/60s; validates magic bytes/dimensions and strips metadata via allowlist-only `attachments::sanitize_screenshot`; broadcasts `IssueUpdated`)
- `DELETE /api/hub/issues/:id/screenshot` -> `200 { "ok": true }` (returns `409 Conflict` naming the canonical target on merged duplicates; admin at any status, or reporter **only while `open`**; removes file from disk; broadcasts `IssueUpdated`)

### Announcements (`announcements.rs`) — requires session
- `GET    /api/hub/announcements` -> `200 AnnouncementsResponse` (active, non-dismissed announcements for caller)
- `POST   /api/hub/announcements` (`CreateAnnouncementRequest`) -> `201 Announcement` *(admin)* (optional `expires_in_hours` clamped `1..=720`; broadcasts `AnnouncementCreated`)
- `DELETE /api/hub/announcements/:id` -> `200 { "ok": true }` *(admin)* (deactivates announcement; broadcasts `AnnouncementRemoved`)
- `POST   /api/hub/announcements/:id/dismiss` -> `200 { "ok": true }` (dismisses for caller across all devices; sends `AnnouncementDismissed`)

### Notifications (`notifications.rs`) — requires session
- `GET  /api/hub/notifications?limit=<1..100>` -> `200 NotificationsResponse`
- `GET  /api/hub/notifications/prefs` -> `200 NotificationPrefsResponse` + `Cache-Control: no-store` (per-kind in-app notification toggles; defaults all on; announcements always stay on)
- `PUT  /api/hub/notifications/prefs` (`UpdateNotificationPrefsRequest`) -> `200 NotificationPrefsResponse` + `Cache-Control: no-store` (CSRF-checked; persists to `user_notification_prefs` and pushes `NotificationPrefsUpdated` to the user's devices)
- `POST /api/hub/notifications/read-all` -> `200 NotificationReadResponse` (sends `NotificationsRead` to user's devices)
- `POST /api/hub/notifications/:id/read` -> `200 NotificationReadResponse` (sends `NotificationsRead` to user's devices)

### Account Data (`account.rs`) — requires session
- `GET  /api/hub/account/export` -> `200 AccountExport` JSON attachment (`mchub-export-<username>-<YYYY-MM-DD>.json`) + `Cache-Control: no-store` (rate-limited to 3/hour/user; includes profile, sanitized sessions, devices, workspace state, drafts, chat messages, reactions, reported issues, issue comments, votes, notifications, and notification prefs; excludes all tokens, encrypted blobs, raw session hashes, and other users' private data)
- `POST /api/hub/account/delete` (`DeleteAccountDataRequest`) -> `200 DeleteAccountDataResponse` + `Cache-Control: no-store` (CSRF-checked, rate-limited, re-verifies password via `jellyfin::authenticate`; deletes sessions, drafts, workspace state, devices, notifications, prefs, reactions, read markers, votes, and the McHub user row; anonymizes chat messages, issue comments, and reported issues under `"Former member"` with `"Message removed"` tombstones; disconnects all user WebSockets with code `4001`; records a privacy-preserving `account_data_deleted` audit entry; leaves the Jellyfin account untouched)

### Admin Operations (`admin.rs`, `backup.rs`, `webhooks.rs`) — requires admin session
- `GET    /api/hub/admin/pulse` -> `200 AdminLivePulseResponse` (active Jellyfin sessions, transcodes, bandwidth)
- `GET    /api/hub/admin/insights?days=<1..365>` -> `200 UsageInsightsResponse` (issue hotspots by device/title/symptom)
- `GET    /api/hub/admin/audit?limit=<1..200>` -> `200 Vec<AdminAuditEntry>`
- `GET    /api/hub/admin/users` -> `200 Vec<UserSummary>`
- `GET    /api/hub/admin/mutes` -> `200 Vec<UserMute>` (active chat timeouts)
- `POST   /api/hub/admin/mutes` (`CreateMuteRequest`) -> `200 UserMute` (cannot mute self or another admin; records audit entry)
- `DELETE /api/hub/admin/mutes/:user_id` -> `200 { "unmuted": true }` (records audit entry)
- `GET    /api/hub/admin/reports?status=open|resolved&limit=<1..200>` -> `200 AdminReportsResponse` (grouped chat message report queue + `open_count`; `Cache-Control: no-store`)
- `POST   /api/hub/admin/reports/:id/resolve` (`ResolveMessageReportRequest`) -> `200 ResolveMessageReportResponse` (`dismiss` | `delete_message` | `mute_author`; resolves all open reports on that message, notifies reporters without revealing the action taken, broadcasts `MessageDeleted` when deleting, pushes `ModerationReportsUpdated` to admins, and records `report_resolved` audit entry)
- `GET    /api/hub/admin/bans` -> `200 Vec<UserBan>` (active account suspensions; `Cache-Control: no-store`)
- `POST   /api/hub/admin/bans` (`CreateBanRequest`) -> `200 UserBan` (cannot ban self or another admin; deletes all target sessions, invalidates validation caches, disconnects target WebSockets with close code `4001`, blocks login & cached session auth with `403`, and records `user_banned` audit entry)
- `DELETE /api/hub/admin/bans/:user_id` -> `200 { "unbanned": true }` (lifts suspension and records `user_unbanned` audit entry)
- `POST   /api/hub/admin/users/:id/purge-messages` -> `200 PurgeUserMessagesResponse` (deletes all chat messages authored by user via the standard delete path, broadcasts `MessageDeleted` events, and records `user_messages_purged` audit entry)
- `GET    /api/hub/admin/backups` -> `200 BackupStatusResponse`
- `POST   /api/hub/admin/backups/run` -> `200 BackupFileInfo` (triggers online `VACUUM INTO` snapshot + rotation + audit entry)
- `GET    /api/hub/admin/backups/:name/download` -> streams the requested SQLite backup with `Content-Type: application/vnd.sqlite3`, `Content-Disposition: attachment; filename="<name>"`, and `Cache-Control: no-store` *(admin)* (strictly validated against `backup::list_backups` with symlink/traversal rejection; file I/O runs off async worker threads; records `backup_downloaded` audit entry)
- `GET    /api/hub/admin/ops-status` -> `200 OpsStatusResponse` (configured alert channels, `alert_outbox` health — pending count, failures in last 24h, last sanitized error — ingest status, rate limits, backup summary)
- `POST   /api/hub/admin/alerts/test` -> `200 AlertTestResponse` (queues a test alert per configured channel through `alert_outbox`, runs an immediate delivery pass, returns delivered/pending counts, outbox IDs, and sanitized errors + audit entry)
- `GET    /api/hub/admin/channels` -> `200 AdminChannelsResponse` (all channels including archived, ordered active-first by `sort_order`, plus `active_count` and `max_active`)
- `POST   /api/hub/admin/channels` (`CreateChannelRequest`) -> `201 ChannelSummary` (validates trimmed name 1–40 chars, description ≤140 chars, icon against `CHANNEL_ICON_CHOICES`, max 24 active channels; auto-derives a unique immutable slug; records `channel_created` audit entry; broadcasts `WsServerEvent::ChannelsUpdated`)
- `PATCH  /api/hub/admin/channels/:slug` (`UpdateChannelRequest`) -> `200 ChannelSummary` (updates `name`, `description`, `icon`, and/or `archived`; slug is immutable; refuses archiving the last active channel or exceeding 24 active channels with `409 Conflict`; records `channel_updated` / `channel_archived` / `channel_unarchived` audit entry; broadcasts `WsServerEvent::ChannelsUpdated`)
- `POST   /api/hub/admin/channels/reorder` (`ReorderChannelsRequest`) -> `200 AdminChannelsResponse` (persists `sort_order` for all active channels; records `channels_reordered` audit entry; broadcasts `WsServerEvent::ChannelsUpdated`)

### Inbound Webhooks (`notifications.rs`, `ingest.rs`) — shared secret auth
- Both endpoints enforce per-IP rate limits (`webhook_limiter`: 60/60s; `webhook_auth_fail_limiter`: 10 failed auth attempts/60s), verify secrets via constant-time SHA-256 comparison from `X-McHub-Secret`, `X-McHub-Webhook-Secret`, `Authorization: Bearer <secret>`, or HTTP Basic password (`Authorization: Basic ...`), and **reject `?secret=` query parameters** (`401`).
- `POST /api/hub/webhooks/seerr` (`SeerrWebhookPayload`) -> `200 { "ok": true, "notified": usize }`
  - Fails closed (`503`) if `MCHUB_SEERR_WEBHOOK_SECRET` is unset. Creates in-app `SeerrAvailable` notifications for the requester (or admins if unmatched).
- `POST /api/hub/webhooks/just-added` (Jellyfin Webhook Plugin, Sonarr, or Radarr JSON payload) -> `202 { "ok": true, "queued": usize, "ignored": false }` (or `200 { "ok": true, "queued": 0, "ignored": true }`)
  - Fails closed (`503`) if `MCHUB_INGEST_WEBHOOK_SECRET` is unset. Enforces title (`<= 256` chars), episode count (`<= 50`/request), safe `ItemId`, and bounded batcher caps (`256` pending batches, `200` episodes/batch); ignores Jellyfin `Season`/`Series` notifications. Debounces bursts (`MCHUB_INGEST_DEBOUNCE_SECS`) via `JustAddedBatcher`, invalidates `MediaHomeCache`, and posts grouped "Just Added" announcements into `#tv` and `#movies` as Library Bot.

---

## 2. Backend Module Map (`crates/mchub-server/src/`)

| Module | Responsibility |
| :--- | :--- |
| `main.rs` | Loads `.env` (`dotenvy`), initializes `tracing-subscriber` (`RUST_LOG`) and `rustls` ring provider, builds `AppState`, spawns periodic session/mute pruner (15 min), daily bounded-batch retention pruner (`MCHUB_RETENTION_*_DAYS`), vote-alert outbox retry loop (30s), native-player idle handle reaper (30s, retiring handles idle > 300s), and restart-safe scheduled `VACUUM INTO` backup loop (`next_backup_delay`), serves Axum with `ConnectInfo<SocketAddr>`, and flushes pending `JustAddedBatcher` items on graceful `SIGINT`/`SIGTERM` shutdown.; also prunes delivered `alert_outbox` rows older than 30 days and drives the unified `alert_outbox` delivery worker (30s tick, deterministic backoff, 6-attempt cap, `429 Retry-After`). |
| `lib.rs` | Declares all 22 server modules, wires `build_router(Arc<AppState>)` (including `/api/hub/health` and `/api/hub/ready`), applies route body limits, `strip_untrusted_proxy_headers_middleware`, and global `security_headers_middleware` (`X-Content-Type-Options`, `Referrer-Policy`, `Permissions-Policy`, `X-Frame-Options`, origin-scoped `build_strict_csp` including `media-src 'self' blob:`), and serves static assets + SPA fallback from `config.dist_dir` with explicit MIME types (`.mjs`/`.js` as `text/javascript`, `.wasm` as `application/wasm`, `.woff2` as `font/woff2`), gzip/Brotli `CompressionLayer`, and immutable caching for `/player/vendor/**` and Trunk-hashed assets. |
| `config.rs` | Parses and validates all `MCHUB_*`, `JELLYFIN_*`, `JELLYSEERR_*`, `SONARR_*`, and `RADARR_*` environment variables into `Config` (with secret-redacting `Debug`), parses `IpCidr` lists for `MCHUB_TRUSTED_PROXIES`, enforces the non-loopback `MCHUB_DEMO_ALLOW_PUBLIC` guard, derives bind-based `MCHUB_PUBLIC_URL` fallback, and builds `PublicConfig`. |
| `error.rs` | `ApiError` enum (including custom `Coded { status, code, message }` responses via `ApiError::with_code`) and `ApiResult<T>` alias serializing as `mchub_models::ApiErrorResponse { error, code }`. Logs `Internal` errors server-side and returns a generic client message. |
| `crypto.rs` | AES-256-GCM encryption/decryption with random 96-bit `OsRng` nonces per write; accepts 64-hex keys or >=32-char passphrases via RFC 5869 HKDF-SHA256 (with transparent legacy SHA-256 decryption & re-encryption), `master.key` (`0600`) persistence and permission tightening when `MCHUB_SESSION_SECRET` is unset, CSPRNG session token generation, and SHA-256 token hashing. |
| `db.rs` | Bundled SQLite (`rusqlite` + `r2d2_sqlite`) in `WAL` mode (`foreign_keys = ON`, `busy_timeout = 5000`) with `0700` dir / `0600` DB+WAL+SHM permission tightening. Owns `PRAGMA user_version` migrations (latest v9: v6 `message_reports`/`user_bans` via `apply_migration_moderation`, v7 `user_notification_prefs` + retention indexes via `apply_migration_account`, v8 durable `alert_outbox` + legacy vote-alert conversion via `apply_migration_ops`, v9 channel `sort_order`/`archived_at`/`icon`/`created_by` metadata via `apply_migration_channels`) with automatic pre-migration `VACUUM INTO` backups and downgrade refusal, idempotent demo seeding, and queries for users, sessions (including `last_seen_at`, `user_agent`, `ip_prefix`, listing, and revocation), admin-managed chat channels/messages/reactions/read cursors/composite pagination, issues/votes/canonical duplicate resolution/comments/merges/alert outbox, announcements, notifications and `user_notification_prefs`, bounded-batch retention pruning, account data export/anonymized deletion, mutes, message reports, bans, audit log, workspace continuity/monotonic draft revisions/devices, and `VACUUM INTO` snapshots. |
| `state.rs` | `AppState` container holding `Config`, `Db`, `Crypto`, `reqwest` clients (`http` 15s, `proxy_http` 30s, and streaming `media_http` with no total timeout / 10s connect / 120s read / no redirects / no auto-decompression), `ChatHub`, `PlayerRegistry`, `MediaConcurrencyGuard` (16/user, 256 global), multi-bucket `AuthRateLimiter`s (`login_limiter`, `seerr_connect_limiter`, `quick_connect_limiter`), sliding-window limiters (`webhook_limiter`, `webhook_auth_fail_limiter`, `chat_limiter`, `report_limiter`, `issue_limiter`, `issue_severity_limiter`, `screenshot_limiter`, `account_export_limiter`, `player_playback_limiter`, `player_events_limiter`, `player_stats_limiter`, `player_bitrate_limiter`), `PlaybackSnapshotCache` (15-min TTL), `UpcomingCache` (5-min TTL), `SessionValidationCache`, `MediaHomeCache` (20s TTL), and `JustAddedBatcher`. |
| `auth.rs` | `AuthUser` Axum extractor (`mchub_session` cookie lookup + token decryption & transparent legacy re-encryption via `spawn_blocking`), login/logout/me handlers, CSRF `Origin`/`Referer` verification, CIDR-checked right-to-left `X-Forwarded-For` / `X-Real-IP` helpers, and `SeerrStatus` builder. |
| `jellyfin.rs` | Jellyfin REST client (`Users/AuthenticateByName`, 15-min `/Users/Me` session revalidation & forced caller verification before `JELLYFIN_API_KEY` escalation, library home/search/live TV, 10 MiB streaming artwork/avatar proxy, Quick Connect status & authorization, `/Sessions` playback diagnostics, live Admin Pulse, item metadata refresh) plus deterministic Demo Mode fixtures. |
| `media.rs` | Axum router for `/api/hub/media/*` (merging `player::router()` and supporting image `kind=primary|backdrop|thumb|logo`), `/api/hub/users/:user_id/avatar`, and `/api/hub/jellyfin/quick-connect/*`. |
| `player/` | Native video player backend (`mod.rs` router/reaper/revocation helpers, `registry.rs` capability handle store with redacting `Debug` and 10-min stopped snapshots + `MediaConcurrencyGuard`, `profile.rs` clean-room Jellyfin 12.4 `DeviceProfile` builder, `hls.rs` auth-param scrubbing, subpath allowlist & playlist rewriter, `jf.rs` Jellyfin 12.4 item/negotiation/event/stats client, `proxy.rs` header-hygienic Range/HLS/subtitle/attachment/trickplay/chapter proxies & bitrate test, `demo.rs` embedded synthetic MIT demo playback). |
| `seerr.rs` | Jellyseerr / Seerr SSO authentication (`authenticate_with_jellyfin`, `authenticate_local`), `/api/hub/seerr/*` API router (with session-scoped `SeerrStatusUpdated` events), authenticated reverse proxy (`/seerr-proxy/*` and root passthroughs) with path canonicalization, `Cache-Control: private, no-store`, cookie-jar rotation, HTML/Location rewriting, `/seerr-bridge.js` injection, and Demo Mode preview page. |
| `chat.rs` | `ChatHub` WebSocket broker (presence tracking, live device registry, global `512`-slot & per-user `128`-slot channels, session-scoped dispatch, close code `4000` `"resync"` on lag), `/api/hub/chat/*` REST router, and `GET /api/hub/ws` handler. |
| `sync.rs` | `/api/hub/sync*` REST router for multi-device workspace continuity state and scoped unsent drafts. |
| `issues.rs` | `/api/hub/issues*` REST router (CRUD, playback context, duplicate detection, canonical duplicate voting, terminal merged-duplicate enforcement, unmerge, transactional canonical-delete source reopening, comments, duplicate merging, metadata refresh, reporter severity rate-limiting, outage alert latching, and open-only reporter screenshot upload/download/delete). |
| `attachments.rs` | Allowlist-only binary image validation & metadata sanitizer (`sanitize_screenshot` for PNG, JPEG, WebP up to `4 MiB` / `8192×8192`, stripping EXIF/XMP/ICC/text metadata and clearing WebP `VP8X` flags) and safe `0600` on-disk storage under `$MCHUB_DATA_DIR/uploads/issues/`. |
| `announcements.rs` | `/api/hub/announcements*` REST router for admin-created banners and per-user dismissal synced across devices. |
| `notifications.rs` | `/api/hub/notifications*` REST router (including `GET`/`PUT /prefs`), preference-aware `notify_user` helper, header/Basic webhook secret extraction & constant-time comparison, and `POST /api/hub/webhooks/seerr`. |
| `account.rs` | `/api/hub/account/*` REST router (`GET /export` rate-limited JSON attachment download and `POST /delete` password-reverified McHub data deletion with anonymization, WS disconnect, and privacy-preserving audit entry). |
| `admin.rs` | Admin-gated `/api/hub/admin/*` router (with revalidated admin checks, live pulse, usage insights, channel management CRUD/reorder/archive, audit log, user list, chat mutes, backup listing/trigger/download, ops status, and outbound test alerts). |
| `moderation.rs` | Centralized `ensure_not_muted` UGC check, `POST /api/hub/chat/messages/:id/report`, admin report queue/resolution (`GET /api/hub/admin/reports`, `POST /api/hub/admin/reports/:id/resolve`), account suspensions (`GET`/`POST /api/hub/admin/bans`, `DELETE /api/hub/admin/bans/:user_id`), and bulk message purge (`POST /api/hub/admin/users/:id/purge-messages`). |
| `backup.rs` | Online SQLite `VACUUM INTO` snapshot creation (mode `0600` inside `0700` `$MCHUB_DATA_DIR/backups/`), listing, restart-safe `next_backup_delay` scheduling, and count-based rotation (`MCHUB_BACKUP_RETAIN_COUNT`, preserving `pre-migration-*.sqlite` files). |
| `upcoming.rs` | Aggregates upcoming TV episodes and movie releases from Sonarr, Radarr, and Jellyseerr into `Vec<UpcomingDrop>` with in-memory TTL caching. |
| `webhooks.rs` | Outbound admin alert formatter and durable `alert_outbox` enqueue + worker (`process_alert_outbox`) supporting Discord, ntfy, Pushover, Gotify, and Telegram (`NewIssue`, `OutageIssue`, `VoteThreshold`, `TestAlert`) with per-channel independent delivery, pending deduplication, bounded concurrency (`4`) and timeouts (`10s`), deterministic backoff (`30s`/`2m`/`8m`/`30m`/`2h`, max `6` attempts), HTTP `429 Retry-After` handling, and URL/secret-redacted errors. |
| `ingest.rs` | Bounded `JustAddedBatcher` debouncer and `POST /api/hub/webhooks/just-added` handler parsing Jellyfin Webhook Plugin, Sonarr, and Radarr payloads into batched Library Bot posts. |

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
| `sessions.rs` | **Signed-in sessions** modal (opened from the Account & Display Settings popover) listing active sessions with "This device" badge, single-session sign-out, and inline-confirmed "Sign out all other sessions". |
| `account.rs` | **Notification settings** (instant-save per-kind toggles + always-on announcements row) and **Your data** (JSON data export download + username/password-confirmed McHub data deletion) modals opened from the Account & Display Settings popover. |
| `admin_pulse.rs` | Slide-over **Admin Operations** drawer (Live Stream Pulse, Usage Insights, Channel Management with create/edit dialog/reorder/archive confirmation, Moderation (message report queue, chat mutes, account suspensions, bulk message purge), Audit Log, Backup Manager, Ops Status, and Test Alerts). |
| `pages/login.rs` | Jellyfin sign-in screen (`/login`) with Demo Mode hints when enabled. |
| `pages/home.rs` | Media-first Home hub (`/`) with library search, Continue Watching, Recently Added Movies & TV Shows, Live TV, Coming Soon strip, Continuity Resume bar, and Overview KPI tiles. |
| `pages/seerr.rs` | Embedded Requests workspace (`/seerr`) hosting the same-origin `/seerr-proxy/` iframe, account link/unlink flow, and Demo Mode preview. |
| `pages/discuss.rs` | Community Chat workspace (`/discuss`) with channel rail, presence list, pinned messages, spoiler blocks, `@mentions`, media tags, emoji reactions, unread dividers, typing indicators, draft sync, and 2-pane thread panel. |
| `pages/issues.rs` | Guided Help & Fixes workspace (`/issues`) with device picker, catalog autocomplete, live playback auto-detection, duplicate suggestions, `Me too` voting, screenshot uploader, and detail/triage drawer. |
| `pages/guide.rs` | TV & App Setup guide (`/guide`) with one-click watch address copy, Quick Connect launcher, and platform setup cards. |

### Shared Models (`crates/mchub-models/src/lib.rs`)
Shared `serde` DTOs, validation bounds (`MAX_SCREENSHOT_BYTES`, `MAX_DRAFT_JSON_CHARS`, `MAX_CHAT_BODY_CHARS`, etc.), `REACTION_CHOICES`, `ADMIN_CANNED_REPLIES`, and canonical enums (`MediaKind`, `Platform`, `IssueStatus`, `IssueSeverity`, `AnnouncementTone`, `NotificationKind`, `DeviceFormFactor`, `WsClientEvent`, `WsServerEvent`) compiled for both native server and `wasm32-unknown-unknown`.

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
