# Native Requests (`/requests`)

McHub lets members discover, search, request, and manage movies and TV shows directly inside its own Leptos UI instead of proxying Seerr's Next.js app in an iframe. The browser talks only to McHub over same-origin `/api/hub/requests/*` and `/api/hub/seerr/*` endpoints. McHub holds each user's encrypted Seerr session cookie server-side, talks only to Seerr v3+ `/api/v1/*` APIs, and proxies TMDB artwork through a tightly allowlisted raster-only image endpoint.

This document is the contract between `mchub-models`, `mchub-server`, and `mchub-web`. Shared types and path builders live in `crates/mchub-models/src/requests.rs`. If code and this document disagree, fix one of them in the same change.

---

## 1. Scope (Seerr v3+ Target, Clean Proxy Cutover)

**In scope (v1):**

- **Account connection & SSO:** Automatic Seerr SSO on Jellyfin login (`POST /api/v1/auth/jellyfin`), manual Connect / Switch Account modal (Jellyfin or Local Seerr credentials), Disconnect with best-effort upstream `POST /api/v1/auth/logout`, live status & reconnect flow on expiry.
- **Discover & Browse:** Five curated horizontal shelves (Trending, Popular Movies, Popular TV, Upcoming Movies, Upcoming TV) plus paginated "See all" grids (`/requests/browse/{section}`).
- **Search:** Live debounced search across movies and TV shows (`/requests/search?q=`), `/` keyboard focus shortcut, media-kind filter, and Load More pagination.
- **Movie & TV Detail (`/requests/movie/{tmdb_id}`, `/requests/tv/{tmdb_id}`):** Poster, framed backdrop, overview, genres, runtime, rating, release date, top 12 cast strip, Standard & **4K** availability badges, existing requests, and external trailer link (no iframe embeds).
- **Standard & 4K Requests:**
  - Movie requests (Standard and **4K** when enabled on Seerr and permitted for the caller).
  - TV Season Picker (All Seasons or specific season checkboxes honoring `partialRequestsEnabled` and `enableSpecialEpisodes`, per-season Standard and **4K** status, locking already-available/pending seasons).
  - Live quota readout (`movie` and `tv` rolling quotas) and permission-gated UI derived from Seerr's bitmask.
- **My Requests & Admin Queue:**
  - **My Requests (`/requests/mine`):** Filter by status (`all`, `pending`, `approved`, `processing`, `available`, `declined`, `failed`), cancel own pending requests.
  - **Admin Queue (`/requests/queue`):** For users with Seerr `MANAGE_REQUESTS` / `ADMIN` (or `REQUEST_VIEW` read-only): view all requests with requester avatars, **Approve**, **Decline**, **Retry**, and **Delete** requests.
- **McHub Cross-App Integrations:**
  - Direct **"Watch now"** button (`/watch/{jellyfin_media_id}`) on available titles after verifying the item is accessible to the viewer on Jellyfin (never auto-linking `jellyfinMediaId4k`).
  - Home search empty-state and search-footer handoff directly to `/requests/search?q=…`.
  - Coming Soon cards with `tmdb_id` deep-link to `/requests/{movie|tv}/{tmdb_id}`.
  - **"Chat about this"** hands off `MediaRef` (carrying optional `tmdb_id` for titles not yet in Jellyfin) to `/discuss`.
  - **"Report a problem"** on available titles opens McHub `/issues?new=1`.
  - Upgraded `POST /api/hub/webhooks/seerr`: matches `seerr_user_links` first (avoiding display-name collisions), deep-links notifications to `/requests/{movie|tv}/{tmdb_id}`, invalidates server caches, and emits `WsServerEvent::RequestsUpdated`.
  - Optional external **"Open in Seerr"** link when `JELLYSEERR_PUBLIC_URL` is configured.
- **Native Stateful Demo Mode (`requests/demo.rs`):** Full interactive in-memory demo catalog overlapping Jellyfin's demo library (`demo-movie-dune2`, `demo-show-severance`, `demo-show-silo`, etc.) with 4K toggles, multi-season TV picking, quota consumption, and admin approval queue.

**Out of scope:**

- Seerr server/Radarr/Sonarr/user/notification-agent settings administration (managed directly in Seerr via `JELLYSEERR_PUBLIC_URL`).
- Seerr Issues (`/api/v1/issue`) — McHub `/issues` is the single issue tracker.
- Embedded YouTube/third-party trailer iframes (violates `frame-src 'none'`).
- Seerr v2/Overseerr legacy quirks (we target **Seerr v3+**; integer status enums still decode with `Unknown` fallbacks for forward resilience).
- Advanced per-request Radarr/Sonarr profile/root-folder overrides, watchlist management, and blocklist CRUD (deferred to Phase 2; blocklisted items are clearly marked as unavailable to request in v1).

---

## 2. Architecture

```
Browser (McHub origin only)                    McHub server                         Seerr v3+ / TMDB
┌────────────────────────────┐  GET  /api/hub/requests/bootstrap   ┌────────────────┐  /api/v1/status, /settings/public
│ pages/requests/*           │ ──────────────────────────────────▶ │ requests/      │  /api/v1/auth/me, /user/{id}/quota
│  - Discover / Browse       │  GET  /api/hub/requests/discover    │  client.rs     │  /api/v1/discover/*
│  - Search (?q=)            │  GET  /api/hub/requests/search      │  upstream.rs   │  /api/v1/search?query=… (%20)
│  - Detail + Season Picker  │  GET  /api/hub/requests/{m|t}/{id}  │  map.rs        │  /api/v1/{movie|tv}/{id}
│  - My Requests / Queue     │  POST /api/hub/requests             │  cache.rs      │  /api/v1/request (+ approve/decline/retry/delete)
│  - Connect Modal           │  GET  /api/hub/requests/image/…     │  image.rs      │  https://image.tmdb.org/t/p/{size}/{file}
└────────────────────────────┘                                     │  demo.rs       │  (in-memory stateful demo store)
                                                                   └────────────────┘
```

---

## 3. Security Model & Strict CSP

1. **Zero third-party scripts or iframes on McHub's origin.**
   - Deleting `/seerr-proxy/*`, the 5 root passthrough routes (`/_next/*`, `/api/v1/*`, `/imageproxy/*`, `/avatarproxy/*`, `/images/*`), `public/seerr-bridge.js`, and the `is_seerr_route` middleware exemption removes all `'unsafe-inline'` scripts and restores uniform `X-Frame-Options: DENY` and strict CSP across every McHub route.
   - `build_strict_csp` tightens `frame-src 'self'` to **`frame-src 'none'`**.
   - Browser traffic never touches `image.tmdb.org`, `JELLYSEERR_URL`, or any external host (`img-src 'self' data: blob:`).
2. **Per-user least privilege.**
   - Every Seerr API call uses the caller's own encrypted `sessions.seerr_cookies_enc` cookie jar. McHub never holds or impersonates with a global Seerr admin API key.
   - Seerr permissions are decoded server-side into `RequestCapabilities` purely as UI hints; Seerr remains the authoritative enforcer.
   - `SeerrClient` serializes cookie-jar rotation per `token_hash` via `state.seerr_cookie_locks` (preserving the disconnect generation guard), echoes `XSRF-TOKEN` as `X-XSRF-TOKEN` on mutating requests (priming via `/api/v1/auth/me` once if missing or rejected with CSRF 403), and caps upstream JSON bodies at **4 MiB**.
   - Upstream Seerr URLs and raw upstream error text are never forwarded to the browser (mapped to sanitized McHub messages).
3. **Never return HTTP 401 for upstream Seerr expiry.**
   - The web client treats HTTP `401` as McHub session expiry (`api.rs`).
   - Upstream Seerr `401` (or `403` confirmed expired via a single `/api/v1/auth/me` probe) clears `seerr_cookies_enc`, pushes `WsServerEvent::SeerrStatusUpdated`, and returns **`428 Precondition Required`** (`code: "seerr_session_expired"` or `"seerr_not_connected"`).
   - A `403` where `/api/v1/auth/me` still succeeds returns **`403 Forbidden`** (`code: "seerr_forbidden"`) without clearing the user's Seerr session.
4. **Hardened TMDB artwork proxy (`GET /api/hub/requests/image/{size}/{file}`).**
   - Requires authenticated `AuthUser`.
   - `{size}` strictly allowlisted: `w92 | w154 | w185 | w300 | w342 | w500 | w780 | w1280 | h632` (`original` is banned).
   - `{file}` strictly validated: `^[A-Za-z0-9_-]{1,64}\.(jpg|jpeg|png|webp)$` (no slashes, dots, percent signs, schemes, or SVG).
   - Upstream URL constructed exclusively by McHub against `https://image.tmdb.org/t/p/{size}/{file}` (or `{JELLYSEERR_URL}/imageproxy/tmdb/t/p/{size}/{file}` only when `MCHUB_REQUESTS_IMAGE_UPSTREAM=seerr` is explicitly configured).
   - Redirects disabled (`state.http`), raster MIME + **magic-byte validation** (JPEG/PNG/WebP only; SVG rejected), **4 MiB** byte cap, per-user/global concurrency limit, `Cross-Origin-Resource-Policy: same-origin`, `X-Content-Type-Options: nosniff`, `Cache-Control: private, max-age=604800, immutable`.
   - Requester avatars are never fetched from `/avatarproxy` or external Gravatar/Plex hosts; they resolve via `jellyfinUserId` to McHub's `/api/hub/users/{id}/avatar` or deterministic initials.
5. **Split caching & privacy isolation.**
   - Static TMDB title metadata (title, year, poster path) may live in a bounded global LRU cache (2,000 entries, 6 h TTL).
   - Per-user capabilities, quotas, and request states are **never** stored in a shared cache.
   - `WsServerEvent::RequestsUpdated` carries no private user metadata; webhook notifications route via `seerr_user_links` (recorded at connect/SSO time) before falling back to exact username/admin matching.
6. **Untrusted text & design contract.**
   - All TMDB/Seerr text renders as Leptos text nodes only (never `inner_html`).
   - UI strictly adheres to `crates/mchub-web/tests/design_contract.rs` (flat surfaces, no gradients/backdrop-filter/text-shadow/inline styles, exact dark/light token parity, `>= 12px`, weight `<= 600`, no `<iframe>`).

---

## 4. Server API Contract

Account linking routes stay at `/api/hub/seerr/{status,connect,disconnect}`. Native Requests routes nest under `/api/hub/requests` (builders in `mchub_models::requests_paths`):

| Method | Path | Response / Notes | Rate Limit |
|---|---|---|---|
| `GET` | `/api/hub/requests/bootstrap` | `RequestBootstrapResponse` (status, capabilities, quota, 4K/partial flags, request counts) | 60/min |
| `GET` | `/api/hub/requests/discover` | `RequestsDiscoverHome` (all 5 shelves fetched concurrently) | 60/min |
| `GET` | `/api/hub/requests/discover/{section}?page=` | `RequestsPagedTitles` (`trending\|popular_movies\|popular_tv\|upcoming_movies\|upcoming_tv`) | 120/min |
| `GET` | `/api/hub/requests/search?q=&page=` | `RequestsPagedTitles` (`urlencoding::encode` `%20`, max `MAX_SEARCH_QUERY_CHARS`) | 60/min |
| `GET` | `/api/hub/requests/title/{movie\|tv}/{tmdb_id}` | `RequestTitleDetail` (full metadata, seasons, cast, requests, verified `watch_item_id`) | 120/min |
| `POST` | `/api/hub/requests` | `CreateMediaRequestBody` → `RequestSummary` (8 KiB cap, CSRF checked) | 20/min |
| `GET` | `/api/hub/requests/mine?filter=&page=` | `RequestsListResponse` (server-hydrated titles/posters, concurrency 6) | 60/min |
| `GET` | `/api/hub/requests/queue?filter=&page=` | `RequestsListResponse` (requires `can_manage_requests` or `can_view_all_requests`) | 60/min |
| `DELETE` | `/api/hub/requests/{id}` | Cancel own pending request or admin delete (CSRF checked) | 30/min |
| `POST` | `/api/hub/requests/{id}/approve` | Admin approve → `RequestSummary` (CSRF checked) | 30/min |
| `POST` | `/api/hub/requests/{id}/decline` | Admin decline → `RequestSummary` (CSRF checked) | 30/min |
| `POST` | `/api/hub/requests/{id}/retry` | Admin retry failed dispatch → `RequestSummary` (CSRF checked) | 30/min |
| `GET` | `/api/hub/requests/image/{size}/{file}` | Allowlisted TMDB raster bytes (or demo SVG) | 600/min + concurrency cap |

### Coded Errors (`ApiErrorResponse { error, code }`)

| Status | `code` | Meaning |
|---|---|---|
| `428` | `seerr_not_connected` | User has no active Seerr session cookie |
| `428` | `seerr_session_expired` | Upstream Seerr rejected session; cookie cleared & WS notified |
| `403` | `seerr_forbidden` | Valid Seerr session, caller lacks permission |
| `403` | `seerr_quota_exceeded` | Caller reached their movie or TV request quota |
| `409` | `seerr_already_requested` | Title/season/4K tier already requested or available |
| `404` | `not_found` | Title, request, or image not found |
| `502` / `503` | `bad_gateway` / `service_unavailable` | Seerr unreachable or unconfigured |

---

## 5. Seerr v3+ Facts

- **Permissions bitmask (`User.permissions`):**
  - `ADMIN = 2` (implies all permissions)
  - `MANAGE_REQUESTS = 16`, `REQUEST = 32`, `AUTO_APPROVE = 128`, `AUTO_APPROVE_MOVIE = 256`, `AUTO_APPROVE_TV = 512`
  - `REQUEST_4K = 1024`, `REQUEST_4K_MOVIE = 2048`, `REQUEST_4K_TV = 4096`, `REQUEST_ADVANCED = 8192`, `REQUEST_VIEW = 16384`
  - `AUTO_APPROVE_4K = 32768`, `AUTO_APPROVE_4K_MOVIE = 65536`, `AUTO_APPROVE_4K_TV = 131072`
  - `REQUEST_MOVIE = 262144`, `REQUEST_TV = 524288`, `MANAGE_BLOCKLIST = 268435456`
- **MediaStatus integers:** `1 = Unknown`, `2 = Pending`, `3 = Processing`, `4 = PartiallyAvailable`, `5 = Available`, `6 = Blocklisted`, `7 = Deleted` (any other integer maps to `Unknown`).
- **MediaRequestStatus integers:** `1 = Pending`, `2 = Approved`, `3 = Declined`, `4 = Failed`, `5 = Completed` (any other integer maps to `Unknown`).
- **Search encoding:** Always percent-encode spaces as `%20` via `urlencoding::encode`, not `application/x-www-form-urlencoded` `+`.
- **Watch IDs:** `mediaInfo.jellyfinMediaId` is validated with `is_safe_media_id` and verified on detail load against Jellyfin `GET /Items/{id}?userId=`. `mediaInfo.jellyfinMediaId4k` is never auto-linked to `/watch/{id}`.

---

## 6. File Ownership

| Area | Files |
|---|---|
| Contract & shared DTOs | `docs/NATIVE_REQUESTS.md`, `crates/mchub-models/src/requests.rs`, `crates/mchub-models/src/lib.rs` |
| Native Requests backend | `crates/mchub-server/src/requests/{mod,client,upstream,map,image,cache,demo}.rs` |
| Server wiring, DB v13 & teardown | `crates/mchub-server/src/{seerr,lib,state,config,db,auth,upcoming,notifications}.rs`, `public/sw.js`, `Trunk.toml`, delete `public/seerr-bridge.js` |
| Native Requests frontend | `crates/mchub-web/src/pages/requests/{mod,connect_modal,discover,detail,request_modal,queue,cards}.rs`, `crates/mchub-web/src/pages/mod.rs`, delete `pages/seerr.rs` |
| Shell, Home, API & styles | `crates/mchub-web/src/{lib,shell,api,components}.rs`, `crates/mchub-web/src/pages/home.rs`, `crates/mchub-web/Cargo.toml`, `styles/mchub.css` |
| Tests & docs | `crates/mchub-server/tests/{native_requests,security_hardening,integration,reliability}.rs`, `crates/mchub-web/tests/design_contract.rs`, `README.md`, `ARCHITECTURE.md`, `SECURITY.md`, `.env.example`, `deploy/*`, `CHANGELOG.md` |
