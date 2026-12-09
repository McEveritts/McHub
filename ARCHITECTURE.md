# McHub Architecture & Shared Contracts

**Public URL:** `https://hub.x.x`
**Stack:** Rust (Axum 0.7 + bundled SQLite `rusqlite` WAL + AES-256-GCM + `reqwest` rustls) + Leptos 0.8 CSR WebAssembly (`mchub-web`, built with `trunk`).
**Design System:** AetherFlow UI v2 ("Softened A") — flat fill-first surfaces (`--af-bg-canvas`, `--af-v2-surface-1/2/3/sunken`), faint subtle edges (`--af-v2-border-subtle`), 3-step radius scale (`6px` / `8px` / `12px`, plus `0`, `4px`, `50%`), zero CSS gradients, zero `backdrop-filter`, zero `text-shadow`/`drop-shadow()`, overlay-only `box-shadow`, 2px left-rule callouts, one solid filled primary CTA per active view, strict CSP (`style-src 'self'`, zero inline `style="..."` in Rust templates), complete dark & light theme parity, `AF Inter` self-hosted variable font, 24×24 Lucide stroke icons, >=44px touch targets, reduced motion support.

---

## 1. HTTP & WebSocket API Contract (`/api/hub/*`)

All McHub backend endpoints live under `/api/hub/*` so Jellyseerr's `/api/v1/*` and `/_next/*` routes never collide.

### Public & Auth
- `GET  /api/hub/health` -> `200 { "status": "ok", "demo_mode": bool }`
- `GET  /api/hub/config` -> `200 PublicConfig`
- `POST /api/hub/auth/login` (`LoginRequest`) -> `200 SessionResponse` + `Set-Cookie: mchub_session=<opaque>; HttpOnly; SameSite=Lax; Path=/[; Secure]; Max-Age=...`
  - Authenticates with Jellyfin (`POST {JELLYFIN_URL}/Users/AuthenticateByName`). Never persists plaintext password.
  - Best-effort parallel/follow-up SSO login against Jellyseerr (`POST {JELLYSEERR_URL}/api/v1/auth/jellyfin`) capturing `connect.sid` cookie jar into encrypted SQLite session (`seerr_cookies_enc`). Login still succeeds if Jellyseerr is down or unlinked (`seerr.connected = false`, `seerr.last_error = Some(...)`).
  - Rate-limited by IP + lowercase username.
- `POST /api/hub/auth/logout` -> `200 { "ok": true }` (deletes session row, clears cookie, notifies Jellyfin best-effort).
- `GET  /api/hub/auth/me` -> `200 SessionResponse` (or `401`).

### Jellyfin Media (requires session)
- `GET  /api/hub/media/home` -> `200 MediaHomeResponse`
- `GET  /api/hub/media/search?q=<query>&kind=<movie|series|episode|live_tv>&limit=<1..30>` -> `200 MediaSearchResponse`
- `GET  /api/hub/media/live` -> `200 Vec<MediaItem>`
- `GET  /api/hub/media/image/:item_id` -> proxies Jellyfin item Primary/Backdrop image (`image/jpeg|png|webp|svg+xml` in demo mode). Validates `is_safe_media_id`.
- `GET  /api/hub/users/:user_id/avatar` -> proxies Jellyfin user avatar (or `404` when absent). Validates `is_safe_media_id`.

### Jellyseerr SSO & Authenticating Same-Origin Reverse Proxy (requires session)
- `GET  /api/hub/seerr/status` -> `200 SeerrStatus` (optionally probes `/api/v1/auth/me` when `?verify=true`)
- `POST /api/hub/seerr/connect` (`SeerrConnectRequest`) -> `200 SeerrStatus` (authenticates via Jellyfin or Local endpoint, stores encrypted cookie jar on active session; rate-limited)
- `POST /api/hub/seerr/disconnect` -> `200 SeerrStatus` (clears stored Seerr cookies on active session)
- `ANY  /seerr-proxy` and `ANY /seerr-proxy/*path` -> authenticated reverse proxy to `JELLYSEERR_URL` injecting the caller's decrypted upstream `Cookie` header. Rewrites `Location`, captures refreshed `Set-Cookie` back into the encrypted session, removes `X-Frame-Options` / rewrites CSP `frame-ancestors 'self'`, rewrites HTML root-relative attributes and injects `<script src="/seerr-bridge.js"></script>` into `<head>` (external script, not inline). In `MCHUB_DEMO_MODE=true` (when no real `JELLYSEERR_URL` is configured or demo mode active), serves a clean built-in interactive demo Jellyseerr preview HTML page showing the currently logged-in Jellyfin user already signed in!
- Root passthrough routes for Next.js assets/APIs (authenticated only; returns `401` if no session or `404` if Seerr unconfigured):
  - `ANY /_next/*path`
  - `ANY /api/v1/*path`
  - `ANY /imageproxy/*path`
  - `ANY /avatarproxy/*path`
  - `ANY /images/*path`

### Chat / Discuss (requires session)
- `GET    /api/hub/chat/channels` -> `200 ChannelsResponse`
- `GET    /api/hub/chat/channels/:slug/messages?before=<iso>&q=<search>&limit=<1..150>` -> `200 ChannelMessagesResponse` (top-level messages with `parent_id IS NULL`, plus pinned messages, ordered oldest-to-newest for display)
- `POST   /api/hub/chat/channels/:slug/messages` (`SendMessageRequest`) -> `201 ChatMessage` (also broadcasts `WsServerEvent::MessageCreated`)
- `GET    /api/hub/chat/messages/:id/thread` -> `200 ThreadResponse`
- `PATCH  /api/hub/chat/messages/:id` (`EditMessageRequest`) -> `200 ChatMessage` (author only; broadcasts `MessageUpdated`)
- `PATCH  /api/hub/chat/messages/:id/pin` (`PinMessageRequest`) -> `200 ChatMessage` (admin only; broadcasts `MessageUpdated`)
- `DELETE /api/hub/chat/messages/:id` -> `200 { "ok": true }` (author or admin; cascades replies; broadcasts `MessageDeleted`)
- `GET    /api/hub/ws` -> WebSocket upgrade (requires session cookie + valid same-origin `Origin` header). Tracks online presence in `ChatHub`, emits `Ready`, broadcasts `Presence`, forwards `MessageCreated`/`MessageUpdated`/`MessageDeleted`/`Typing`, replies to `Ping` with `Pong`.

### Issues (requires session)
- `GET    /api/hub/issues?status=&media_kind=&platform=&severity=&q=&mine=<bool>&sort=<newest|votes|updated>&limit=&offset=` -> `200 IssueListResponse`
- `POST   /api/hub/issues` (`CreateIssueRequest`) -> `201 IssueSummary`
- `GET    /api/hub/issues/:id` -> `200 IssueDetailResponse`
- `PATCH  /api/hub/issues/:id` (`UpdateIssueRequest`) -> `200 IssueSummary` (admin can change `status`, `severity`, `admin_note`; reporter can update `severity` while `open` or close own issue to `resolved` — adding an automatic `is_status_note` comment when status changes)
- `DELETE /api/hub/issues/:id` -> `200 { "ok": true }` (reporter while open or admin)
- `POST   /api/hub/issues/:id/vote` -> `200 VoteResponse` (toggles voter row atomically in transaction)
- `POST   /api/hub/issues/:id/comments` (`CreateIssueCommentRequest`) -> `201 IssueComment`

---

## 2. Backend Rust Internal Interfaces (`crates/mchub-server/src/`)

### `error.rs`
```rust
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    BadRequest(String),
    Unauthorized(String),
    Forbidden(String),
    NotFound(String),
    Conflict(String),
    TooManyRequests(String),
    BadGateway(String),
    ServiceUnavailable(String),
    PayloadTooLarge(String),
    Internal(String),
}
impl ApiError {
    pub fn with_code(status: axum::http::StatusCode, code: &'static str, msg: impl Into<String>) -> Self; // optional helper if desired, variants suffice
}
pub type ApiResult<T> = Result<T, ApiError>;
```
All variants serialize as JSON `mchub_models::ApiErrorResponse { error, code }` with matching HTTP status code. Never return internal DB/crypto messages to callers on `Internal` (log server-side via `tracing::error!`, send generic message `"Internal server error"`).

### `config.rs`
```rust
#[derive(Clone, Debug)]
pub struct Config {
    pub bind_addr: std::net::SocketAddr,
    pub public_url: String,                 // trimmed no trailing slash, e.g. "https://hub.x.x"
    pub public_origin: Option<String>,      // scheme://host[:port] lowercase
    pub data_dir: std::path::PathBuf,
    pub dist_dir: std::path::PathBuf,
    pub session_secret: Option<String>,
    pub session_ttl_hours: i64,
    pub trust_proxy: bool,
    pub jellyfin_url: Option<String>,       // trimmed no trailing slash, validated http/https
    pub jellyfin_public_url: Option<String>,
    pub jellyseerr_url: Option<String>,     // trimmed no trailing slash, validated http/https
    pub jellyseerr_public_url: Option<String>,
    pub demo_mode: bool,
}
impl Config {
    pub fn from_env() -> anyhow::Result<Self>;
    pub fn effective_jellyfin_public_url(&self) -> Option<&str>;
    pub fn cookie_secure_default(&self) -> bool;
}
```

### `crypto.rs`
```rust
#[derive(Clone)]
pub struct Crypto { ... }
impl Crypto {
    pub fn from_config(data_dir: &std::path::Path, env_secret: Option<&str>) -> anyhow::Result<Self>;
    pub fn from_key_bytes(key: [u8; 32]) -> Self;
    pub fn encrypt_str(&self, plaintext: &str) -> anyhow::Result<Vec<u8>>;
    pub fn decrypt_str(&self, blob: &[u8]) -> anyhow::Result<String>;
    pub fn generate_session_token() -> String; // 32 CSPRNG bytes base64url no-pad
    pub fn hash_token(token: &str) -> String;  // lowercase hex SHA-256
}
```

### `db.rs`
SQLite WAL pool (`r2d2::Pool<r2d2_sqlite::SqliteConnectionManager>`), `PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL; PRAGMA busy_timeout = 5000;`.
```rust
#[derive(Clone, Debug)]
pub struct SessionRecord {
    pub token_hash: String,
    pub user: mchub_models::UserSummary,
    pub jf_token_enc: Vec<u8>,
    pub jf_device_id: String,
    pub seerr_cookies_enc: Option<Vec<u8>>,
    pub seerr_username: Option<String>,
    pub seerr_email: Option<String>,
    pub seerr_last_error: Option<String>,
    pub expires_at: String,
}

#[derive(Clone, Debug, Default)]
pub struct IssueFilter {
    pub status: Option<mchub_models::IssueStatus>,
    pub media_kind: Option<mchub_models::MediaKind>,
    pub platform: Option<mchub_models::Platform>,
    pub severity: Option<mchub_models::IssueSeverity>,
    pub query: Option<String>,
    pub reporter_id: Option<String>,
    pub sort: String, // "newest" | "votes" | "updated"
    pub limit: i64,
    pub offset: i64,
}

#[derive(Clone)]
pub struct Db { ... }
impl Db {
    pub fn open(path: &std::path::Path) -> anyhow::Result<Self>;
    pub fn seed_demo_data(&self) -> anyhow::Result<()>; // idempotent, called only when demo_mode=true
    // Users & sessions
    pub fn upsert_user(&self, id: &str, username: &str, display_name: &str, is_admin: bool, primary_image_tag: Option<&str>) -> ApiResult<mchub_models::UserSummary>;
    pub fn get_user(&self, id: &str) -> ApiResult<Option<mchub_models::UserSummary>>;
    pub fn create_session(
        &self,
        token_hash: &str,
        user_id: &str,
        jf_token_enc: &[u8],
        jf_device_id: &str,
        seerr_cookies_enc: Option<&[u8]>,
        seerr_username: Option<&str>,
        seerr_email: Option<&str>,
        seerr_last_error: Option<&str>,
        expires_at: &str,
    ) -> ApiResult<()>;
    pub fn get_session(&self, token_hash: &str) -> ApiResult<Option<SessionRecord>>;
    pub fn update_session_seerr(
        &self,
        token_hash: &str,
        seerr_cookies_enc: Option<&[u8]>,
        seerr_username: Option<&str>,
        seerr_email: Option<&str>,
        seerr_last_error: Option<&str>,
    ) -> ApiResult<()>;
    pub fn delete_session(&self, token_hash: &str) -> ApiResult<()>;
    pub fn prune_expired_sessions(&self) -> ApiResult<usize>;
    pub fn hub_counts(&self, online_users: u64) -> ApiResult<mchub_models::HubCounts>;

    // Chat
    pub fn list_channels(&self) -> ApiResult<Vec<mchub_models::ChannelSummary>>;
    pub fn get_channel(&self, slug: &str) -> ApiResult<Option<mchub_models::ChannelSummary>>;
    pub fn list_channel_messages(
        &self,
        slug: &str,
        before: Option<&str>,
        query: Option<&str>,
        limit: i64,
    ) -> ApiResult<(Vec<mchub_models::ChatMessage>, Vec<mchub_models::ChatMessage>, bool)>; // (messages, pinned, has_more)
    pub fn get_message(&self, id: &str) -> ApiResult<Option<mchub_models::ChatMessage>>;
    pub fn list_thread_replies(&self, root_id: &str, limit: i64) -> ApiResult<Vec<mchub_models::ChatMessage>>;
    pub fn insert_message(
        &self,
        channel_slug: &str,
        parent_id: Option<&str>,
        thread_title: Option<&str>,
        user_id: &str,
        body: &str,
        media_ref: Option<&mchub_models::MediaRef>,
    ) -> ApiResult<mchub_models::ChatMessage>;
    pub fn edit_message(&self, id: &str, body: &str) -> ApiResult<Option<mchub_models::ChatMessage>>;
    pub fn set_message_pinned(&self, id: &str, pinned: bool) -> ApiResult<Option<mchub_models::ChatMessage>>;
    pub fn delete_message(&self, id: &str) -> ApiResult<bool>;

    // Issues
    pub fn issue_counts(&self) -> ApiResult<mchub_models::IssueCounts>;
    pub fn list_issues(&self, filter: &IssueFilter, viewer_id: &str) -> ApiResult<(Vec<mchub_models::IssueSummary>, i64, bool)>;
    pub fn get_issue(&self, id: &str, viewer_id: &str) -> ApiResult<Option<mchub_models::IssueSummary>>;
    pub fn create_issue(&self, reporter_id: &str, req: &mchub_models::CreateIssueRequest, summary: &str) -> ApiResult<mchub_models::IssueSummary>;
    pub fn update_issue(
        &self,
        id: &str,
        actor_id: &str,
        actor_name: &str,
        status: Option<mchub_models::IssueStatus>,
        severity: Option<mchub_models::IssueSeverity>,
        admin_note: Option<Option<&str>>,
        status_note_body: Option<&str>,
    ) -> ApiResult<Option<mchub_models::IssueSummary>>;
    pub fn delete_issue(&self, id: &str) -> ApiResult<bool>;
    pub fn toggle_issue_vote(&self, issue_id: &str, user_id: &str) -> ApiResult<mchub_models::VoteResponse>;
    pub fn list_issue_comments(&self, issue_id: &str) -> ApiResult<Vec<mchub_models::IssueComment>>;
    pub fn insert_issue_comment(&self, issue_id: &str, user_id: &str, body: &str, is_status_note: bool) -> ApiResult<mchub_models::IssueComment>;
}
```

### `state.rs`
```rust
#[derive(Clone)]
pub struct LoginRateLimiter { ... }
impl LoginRateLimiter {
    pub fn new(max_attempts: usize, window: std::time::Duration) -> Self;
    pub fn check_and_record(&self, key: &str) -> Result<(), u64>; // Err(retry_after_secs)
}

pub struct AppState {
    pub config: crate::config::Config,
    pub db: crate::db::Db,
    pub crypto: crate::crypto::Crypto,
    pub http: reqwest::Client,       // general JSON/media client (15s timeout, no redirects)
    pub proxy_http: reqwest::Client, // reverse proxy client (30s timeout, redirect::Policy::none())
    pub chat: crate::chat::ChatHub,
    pub login_limiter: LoginRateLimiter,
}
impl AppState {
    pub fn new(config: crate::config::Config) -> anyhow::Result<std::sync::Arc<Self>>;
}
```

### `auth.rs`
```rust
pub const SESSION_COOKIE_NAME: &str = "mchub_session";

#[derive(Clone, Debug)]
pub struct AuthUser {
    pub session: crate::db::SessionRecord,
    pub jf_access_token: String,
    pub seerr_cookies: Option<String>,
}
// Implements `FromRequestParts<Arc<AppState>>` with Rejection = ApiError

pub fn extract_session_token(headers: &axum::http::HeaderMap) -> Option<String>;
pub fn load_auth_user(state: &crate::state::AppState, headers: &axum::http::HeaderMap) -> ApiResult<AuthUser>;
pub fn request_is_secure(config: &crate::config::Config, headers: &axum::http::HeaderMap) -> bool;
pub fn verify_csrf_origin(config: &crate::config::Config, headers: &axum::http::HeaderMap) -> ApiResult<()>;
pub fn client_ip_key(config: &crate::config::Config, headers: &axum::http::HeaderMap, remote: Option<std::net::SocketAddr>) -> String;
pub fn build_seerr_status(config: &crate::config::Config, session: &crate::db::SessionRecord) -> mchub_models::SeerrStatus;
pub fn router() -> axum::Router<std::sync::Arc<crate::state::AppState>>;
```

### `seerr.rs` (owned by Worker 2 - Hydrogen)
```rust
#[derive(Clone, Debug)]
pub struct SeerrAuthOutcome {
    pub cookie_header: String,
    pub username: Option<String>,
    pub email: Option<String>,
}

pub async fn authenticate_with_jellyfin(
    state: &crate::state::AppState,
    username: &str,
    password: &str,
) -> Result<SeerrAuthOutcome, String>;

pub async fn authenticate_local(
    state: &crate::state::AppState,
    email: &str,
    password: &str,
) -> Result<SeerrAuthOutcome, String>;

pub fn api_router() -> axum::Router<std::sync::Arc<crate::state::AppState>>; // routes mounted under /api/hub/seerr: GET /status, POST /connect, POST /disconnect
pub async fn proxy_root(
    axum::extract::State(state): axum::extract::State<std::sync::Arc<crate::state::AppState>>,
    req: axum::extract::Request,
) -> axum::response::Response;
pub async fn proxy_subpath(
    axum::extract::State(state): axum::extract::State<std::sync::Arc<crate::state::AppState>>,
    axum::extract::Path(path): axum::extract::Path<String>,
    req: axum::extract::Request,
) -> axum::response::Response;
pub async fn root_passthrough(
    axum::extract::State(state): axum::extract::State<std::sync::Arc<crate::state::AppState>>,
    req: axum::extract::Request,
) -> axum::response::Response;
```

### `chat.rs` (owned by Worker 2 - Hydrogen)
```rust
#[derive(Clone)]
pub struct ChatHub { ... }
impl Default for ChatHub { fn default() -> Self; }
impl ChatHub {
    pub fn new() -> Self;
    pub fn online_users(&self) -> Vec<mchub_models::UserSummary>;
    pub fn online_count(&self) -> u64;
    pub fn broadcast(&self, event: mchub_models::WsServerEvent);
}
pub fn api_router() -> axum::Router<std::sync::Arc<crate::state::AppState>>; // mounted at /api/hub/chat: GET /channels, GET/POST /channels/:slug/messages, GET /messages/:id/thread, PATCH/DELETE /messages/:id, PATCH /messages/:id/pin
pub async fn ws_handler(
    axum::extract::State(state): axum::extract::State<std::sync::Arc<crate::state::AppState>>,
    headers: axum::http::HeaderMap,
    ws: axum::extract::ws::WebSocketUpgrade,
) -> Result<axum::response::Response, crate::error::ApiError>;
```

### `issues.rs` (owned by Worker 2 - Hydrogen)
```rust
pub fn api_router() -> axum::Router<std::sync::Arc<crate::state::AppState>>; // mounted at /api/hub/issues: GET/POST /, GET/PATCH/DELETE /:id, POST /:id/vote, POST /:id/comments
```

### `lib.rs` (owned by Worker 1 - Neon)
```rust
pub mod auth;
pub mod chat;
pub mod config;
pub mod crypto;
pub mod db;
pub mod error;
pub mod issues;
pub mod jellyfin;
pub mod media;
pub mod seerr;
pub mod state;

pub fn build_router(state: std::sync::Arc<state::AppState>) -> axum::Router;
```
Mounts:
- `/api/hub` -> health, config, auth routes, media routes
- `/api/hub/seerr` -> `seerr::api_router()`
- `/api/hub/chat` -> `chat::api_router()`
- `/api/hub/ws` -> `get(chat::ws_handler)`
- `/api/hub/issues` -> `issues::api_router()`
- `/seerr-proxy` -> `any(seerr::proxy_root)`
- `/seerr-proxy/` -> `any(seerr::proxy_root)`
- `/seerr-proxy/*path` -> `any(seerr::proxy_subpath)`
- `/_next/*path`, `/api/v1/*path`, `/imageproxy/*path`, `/avatarproxy/*path`, `/images/*path` -> `any(seerr::root_passthrough)`
- Fallback -> serves static files from `config.dist_dir` (and `index.html` for SPA client routes like `/`, `/seerr`, `/discuss`, `/issues`, `/login`) with strict CSP and security headers!

---

## 3. Frontend Rust Internal Interfaces (`crates/mchub-web/src/`)

### `api.rs`
```rust
#[derive(Clone, Debug)]
pub struct ApiErr {
    pub status: u16,
    pub code: String,
    pub message: String,
}
impl std::fmt::Display for ApiErr { ... }

pub async fn api_get<T: serde::de::DeserializeOwned>(path: &str) -> Result<T, ApiErr>;
pub async fn api_post<B: serde::Serialize, T: serde::de::DeserializeOwned>(path: &str, body: &B) -> Result<T, ApiErr>;
pub async fn api_post_empty<T: serde::de::DeserializeOwned>(path: &str) -> Result<T, ApiErr>;
pub async fn api_patch<B: serde::Serialize, T: serde::de::DeserializeOwned>(path: &str, body: &B) -> Result<T, ApiErr>;
pub async fn api_delete<T: serde::de::DeserializeOwned>(path: &str) -> Result<T, ApiErr>;
pub fn current_pathname() -> String;
pub fn current_search() -> String;
pub fn query_param(name: &str) -> Option<String>;
pub fn push_url(path: &str);
pub fn replace_url(path: &str);
pub fn safe_return_to(raw: &str) -> String;
pub fn encode_uri_component(raw: &str) -> String;
pub fn ws_endpoint(path: &str) -> Option<String>;
pub fn fmt_relative_time(iso: &str) -> String;
pub fn fmt_short_time(iso: &str) -> String;
pub fn fmt_date_time(iso: &str) -> String;
pub fn initials(name: &str) -> String;
```

### `icons.rs`
```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IconName {
    Home, Compass, MessageSquare, CircleAlert,
    Tv, Film, Radio, Hash,
    Play, Search, Send, Plus, RefreshCw, ExternalLink,
    Check, X, ChevronRight, ChevronLeft, ChevronDown,
    PanelLeft, Sun, Moon, LogOut, Menu,
    Pin, Trash2, Pencil, CornerDownRight, ThumbsUp,
    Clock, Users, ShieldCheck, TriangleAlert, Info,
    Sparkles, Lock, Link, Unlink,
    Monitor, Smartphone, Laptop, Globe, Cast, HardDrive, SlidersHorizontal,
    Tag, Star, Calendar, Filter, ArrowUp,
}

#[component]
pub fn Icon(
    name: IconName,
    #[prop(optional, into)] class: String,
) -> impl IntoView
```
Always renders `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true" class=...>`.

### `components.rs`
```rust
#[component]
pub fn Chip(
    #[prop(optional, into)] tone: String, // "" | "ok" | "warn" | "bad" | "accent" | "idle"
    #[prop(optional)] small: bool,
    #[prop(optional)] xs: bool,
    children: Children,
) -> impl IntoView

#[component]
pub fn Dot(
    #[prop(optional, into)] tone: String, // "" | "ok" | "warn" | "bad" | "accent" | "idle"
) -> impl IntoView

#[component]
pub fn Callout(
    #[prop(into)] tone: String, // "accent" | "ok" | "warn" | "bad"
    #[prop(into)] title: String,
    #[prop(optional, into)] body: String,
    #[prop(optional)] children: Option<Children>,
) -> impl IntoView

#[component]
pub fn EmptyState(
    icon: IconName,
    #[prop(into)] title: String,
    #[prop(into)] hint: String,
    #[prop(optional)] children: Option<Children>,
) -> impl IntoView

#[component]
pub fn Avatar(
    user: mchub_models::UserSummary,
    #[prop(optional)] size: &'static str, // "" | "sm" | "lg"
) -> impl IntoView

#[component]
pub fn KpiTile(
    #[prop(into)] label: String,
    #[prop(into)] value: Signal<String>,
    #[prop(optional, into)] unit: String,
    #[prop(optional, into)] meta: Signal<String>,
    #[prop(optional, into)] tone: Signal<String>,
) -> impl IntoView

#[component]
pub fn MediaTagChip(
    media: mchub_models::MediaRef,
    #[prop(optional)] on_remove: Option<Callback<()>>,
) -> impl IntoView

#[component]
pub fn PosterThumb(
    item: mchub_models::MediaItem,
    #[prop(optional)] wide: bool,
) -> impl IntoView
```

### `lib.rs` (AppContext & Routing)
```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Home,
    Seerr,
    Discuss,
    Issues,
    Login,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingDiscussDraft {
    pub channel: String,
    pub media_ref: mchub_models::MediaRef,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingIssueDraft {
    pub media_kind: mchub_models::MediaKind,
    pub media_item_id: Option<String>,
    pub media_title: String,
    pub media_detail: Option<String>,
}

#[derive(Clone, Copy)]
pub struct AppContext {
    pub route: RwSignal<Route>,
    pub path: RwSignal<String>,
    pub config: RwSignal<Option<mchub_models::PublicConfig>>,
    pub session: RwSignal<Option<mchub_models::SessionResponse>>,
    pub auth_loading: RwSignal<bool>,
    pub theme: RwSignal<String>, // "dark" | "light"
    pub sidebar_expanded: RwSignal<bool>,
    pub ws_connected: RwSignal<bool>,
    pub ws_event: RwSignal<Option<(u64, mchub_models::WsServerEvent)>>,
    pub ws_outbound: RwSignal<Option<(u64, mchub_models::WsClientEvent)>>,
    pub online_users: RwSignal<Vec<mchub_models::UserSummary>>,
    pub open_issues_count: RwSignal<i64>,
    pub discuss_draft: RwSignal<Option<PendingDiscussDraft>>,
    pub issue_draft: RwSignal<Option<PendingIssueDraft>>,
    pub toast: RwSignal<Option<(String, String)>>, // (tone, message)
}
impl AppContext {
    pub fn navigate(&self, path: &str);
    pub fn refresh_session(&self);
    pub fn toggle_theme(&self);
    pub fn is_light(&self) -> bool;
    pub fn show_toast(&self, tone: &str, message: impl Into<String>);
    pub fn send_ws(&self, event: mchub_models::WsClientEvent);
    pub fn open_discuss_with_media(&self, item: &mchub_models::MediaItem);
    pub fn open_issue_with_media(&self, item: &mchub_models::MediaItem);
    pub fn logout(&self);
}
pub fn app() -> AppContext;
```

---

## 4. Parallel Swarm Ownership Matrix (Zero File Overlap)

| Agent | Model | Owned Files |
| :--- | :--- | :--- |
| Backend Core | `gemini-4-neon` | `crates/mchub-server/src/{config,error,crypto,state,db,jellyfin,auth,media,lib,main}.rs` |
| Backend Features | `gemini-4-hydrogen` | `crates/mchub-server/src/{seerr,chat,issues}.rs`, `public/seerr-bridge.js`, `crates/mchub-server/tests/integration.rs` |
| Frontend Core & CSS | `gemini-4-neon` | `styles/mchub.css`, `crates/mchub-web/src/{main,lib,api,icons,components,shell}.rs`, `crates/mchub-web/src/pages/{mod,login}.rs` |
| Frontend Pages & Contract Tests | `gemini-4-hydrogen` | `crates/mchub-web/src/pages/{home,seerr,discuss,issues}.rs`, `crates/mchub-web/tests/design_contract.rs` |

---

## 5. Exact CSS Class Vocabulary (`styles/mchub.css`)

All styling obeys **AetherFlow UI v2 ("Softened A")** with zero CSS gradients, zero `backdrop-filter`, zero `text-shadow`, zero `filter: drop-shadow(...)`, overlay-only `box-shadow` (`var(--af-v2-shadow-popover)`), radius values strictly from `{0, 4px, 6px, 8px, 12px, 50%}`, zero `overflow-x: hidden` on `html`/`body`, zero `.light` selectors (always `html[data-theme="light"]`), zero `font-bold` (`font-weight: 700` avoided; max `600`), and zero inline `style="..."` attributes in Rust templates (single computed properties use Leptos `style:width=...` or `style=("--pct", ...)`). All font sizes >= `12px` (never `10px` or `11px`).

### Shell & Chrome (owned by `shell.rs`)
- `.af-shell`, `.af-sidebar`, `.af-sidebar-expanded`, `.af-logo-button`, `.af-sidebar-logo`, `.af-logo-mark`, `.af-logo-title`, `.af-logo-sub`, `.af-sidebar-nav`, `.af-sidebar-footer`
- `.af-nav-button`, `.af-nav-active`, `.af-nav-icon`, `.af-nav-label`, `.af-nav-count`
- `.af-nav-home`, `.af-nav-seerr`, `.af-nav-discuss`, `.af-nav-issues` (subtle icon hue matching AetherFlow rail)
- `.af-shell-main`, `.af-header`, `.af-header-left`, `.af-header-heading`, `.af-header-title`, `.af-header-sub`, `.af-header-actions`, `.af-header-toggle`
- `.af-connection`, `.af-connection-label`, `.af-user-pill`, `.af-user-name`
- `.af-main-scroll`, `.af-main-scroll--locked` (for full-bleed `/seerr` and `/discuss` routes so inner frame/chat panes own scroll cleanly)
- `.af-mobile-nav`, `.af-mobile-nav-btn`, `.af-mobile-nav-active`
- `.af-toast-host`, `.af-toast` (`data-tone="ok"|"warn"|"bad"|"accent"`)
- `.af-public-toolbar`, `.af-login-page`, `.af-login-panel`, `.af-login-brand`, `.af-login-title`, `.af-login-lede`, `.af-login-form`, `.af-login-foot`

### Shared UI v2 Primitives (`[data-ui="v2"]`)
- Page root: `.af-page` (centered `max-width: 1680px; width: 100%; margin-inline: auto; padding: 20px var(--af-shell-gutter) 44px; display: grid; gap: 20px; align-content: start;`), `.af-page--full` (full height & width, `padding: 0; gap: 0; height: 100%; min-height: 0; max-width: none;`)
- Page header: `.af-v2-page-head`, `.af-v2-page-head-copy`, `.af-v2-page-title` (24px / 600), `.af-v2-lede` (14px, muted), `.af-v2-page-actions`
- Section header: `.af-v2-section`, `.af-v2-section-head`, `.af-v2-section-title` (15px / 600), `.af-v2-section-meta` (13px, faint, `tabular-nums`), `.af-v2-section-actions`
- Containers: `.af-v2-panel` (`surface-1`, 1px `--af-v2-border-subtle`, `radius-lg`), `.af-v2-panel--pad`, `.af-v2-card` (`surface-1`, `radius-lg`, flat fill, hover `surface-2`)
- KPI strip: `.af-v2-strip` (4-col desktop grid, 2x2 <= 1023px, `grid-auto-rows: 1fr`, `gap: 12px`), `.af-v2-tile`, `.af-v2-tile-label`, `.af-v2-tile-val-row`, `.af-v2-tile-value` (24px / 600 `tabular-nums`), `.af-v2-tile-unit`, `.af-v2-tile-meta`
- Buttons:
  - `.af-v2-btn` (borderless filled `surface-2`, hover `surface-3`, `radius-sm`, min-height 36px, weight 500, 13px; modifiers: `data-variant="ghost"`, `data-tone="accent"|"ok"|"warn"|"bad"`, `.af-v2-btn--sm`, `.af-v2-btn--xs`, `.af-v2-btn--lg`, `.af-v2-btn--block`, `.af-v2-btn--active`)
  - `.af-v2-btn-primary` (ONLY solid filled CTA: `--af-v2-accent-strong`, hover `--af-v2-accent-strong-hover`, white text, `radius-sm`; modifiers: `.af-v2-btn-primary--sm`, `.af-v2-btn-primary--block`)
  - `.af-v2-icon-btn` (square icon button, `surface-2` or transparent ghost, `radius-sm`; `.af-v2-icon-btn--sm`)
- Chips & dots: `.af-v2-chip` (`data-tone="ok"|"warn"|"bad"|"accent"|"idle"`, `.af-v2-chip--sm`, `.af-v2-chip--xs`), `.af-v2-dot` (`data-tone="ok"|"warn"|"bad"|"accent"|"idle"`)
- Callouts: `.af-v2-callout` (`data-tone="accent"|"ok"|"warn"|"bad"`, radius `0`, 2px left tone rule, tone-soft fill), `.af-v2-callout-icon`, `.af-v2-callout-content`, `.af-v2-callout-title`, `.af-v2-callout-body`, `.af-v2-callout-actions`
- Forms: `.af-v2-field`, `.af-v2-label`, `.af-v2-hint`, `.af-v2-input` (filled, 1px transparent border resting, `border-color: var(--af-v2-accent)` on focus, `radius-sm`), `.af-v2-textarea`, `.af-v2-select`, `.af-v2-search`, `.af-v2-search-icon`, `.af-v2-field-row` (2-col responsive)
- Toolbar & segmented switch: `.af-v2-toolbar`, `.af-v2-toolbar-group`, `.af-v2-toolbar-spacer`, `.af-v2-seg`, `.af-v2-seg-btn`, `.af-v2-seg-btn--active`
- Meter: `.af-v2-meter` (height 4px track `--af-v2-track`, `radius-sm`), `.af-v2-meter-fill` (solid `--af-v2-accent` fill; set width with `style:width=...`)
- Rows, facts, scroll, empty, avatar, skeleton: `.af-v2-rows`, `.af-v2-row`, `.af-v2-facts`, `.af-v2-fact`, `.af-v2-fact-label`, `.af-v2-fact-value`, `.af-v2-scroll`, `.af-v2-empty`, `.af-v2-empty-icon`, `.af-v2-empty-title`, `.af-v2-empty-hint`, `.af-v2-avatar` (`.af-v2-avatar--sm`, `.af-v2-avatar--lg`), `.af-v2-avatar-img`, `.af-v2-skeleton`
- Media tag chip: `.mh-media-tag`, `.mh-media-tag-kind`, `.mh-media-tag-title`, `.mh-media-tag-remove`
- Modal & slide-over Drawer: `.mh-backdrop`, `.mh-modal`, `.mh-drawer`, `.mh-dialog-head`, `.mh-dialog-title`, `.mh-dialog-sub`, `.mh-dialog-body`, `.mh-dialog-foot`
- Popover panel (anchored relative wrapper): `.mh-pop-wrap`, `.mh-popover` (uses `var(--af-v2-surface-1)`/`var(--af-surface-overlay)`, 1px `var(--af-v2-border-default)`, `var(--af-v2-shadow-popover)`, `radius-md`)
- Icons: `.af-icon` (16px), `.af-icon--sm` (14px), `.af-icon--lg` (20px)

### Home Page (`pages/home.rs`)
- `.mh-home`, `.mh-search-bar`, `.mh-media-grid` (responsive poster grid `repeat(auto-fill, minmax(185px, 1fr))`), `.mh-media-grid--wide` (Continue Watching `repeat(auto-fill, minmax(280px, 1fr))`)
- `.mh-media-card`, `.mh-poster` (2:3 aspect ratio, `radius-md`, flat `--af-v2-surface-sunken`), `.mh-poster--wide` (16:9 aspect ratio), `.mh-poster-img`, `.mh-poster-fallback`, `.mh-media-body`, `.mh-media-title`, `.mh-media-meta`, `.mh-media-actions`
- `.mh-live-grid` (`repeat(auto-fill, minmax(250px, 1fr))`), `.mh-live-card`, `.mh-live-head`, `.mh-live-ch-num`, `.mh-live-name`, `.mh-live-prog`

### Seerr Page (`pages/seerr.rs`)
- `.mh-seerr`, `.mh-seerr-bar`, `.mh-seerr-bar-left`, `.mh-seerr-bar-right`, `.mh-seerr-title`, `.mh-seerr-stage`, `.mh-seerr-frame` (`width: 100%; height: 100%; border: 0; display: block; background: var(--af-bg-canvas);`), `.mh-seerr-state`

### Discuss Page (`pages/discuss.rs` — FlowAI v2 split workspace)
- `.mh-discuss`, `.mh-discuss--with-thread` (3-column grid: `252px minmax(0, 1fr) 360px`; default 2-column `252px minmax(0, 1fr)`)
- `.mh-chan-rail`, `.mh-chan-rail--open` (mobile slide-over), `.mh-chan-rail-head`, `.mh-chan-group-label`, `.mh-chan-list`, `.mh-chan-item`, `.mh-chan-item--active` (2px `--af-v2-accent` left bar + `surface-2` fill), `.mh-chan-name`, `.mh-chan-desc`, `.mh-chan-count`
- `.mh-presence`, `.mh-presence-list`, `.mh-presence-row`, `.mh-presence-name`
- `.mh-chat-col`, `.mh-chat-head`, `.mh-chat-head-left`, `.mh-chat-head-title`, `.mh-chat-head-desc`, `.mh-chat-head-actions`, `.mh-chat-rail-btn`
- `.mh-pinned-panel`, `.mh-pinned-item`
- `.mh-chat-stream`, `.mh-msg`, `.mh-msg--pinned`, `.mh-msg-avatar`, `.mh-msg-main`, `.mh-msg-head`, `.mh-msg-author`, `.mh-msg-time`, `.mh-msg-edited`, `.mh-msg-thread-title`, `.mh-msg-body`, `.mh-msg-media`, `.mh-msg-foot`, `.mh-msg-thread-btn`, `.mh-msg-actions`, `.mh-msg-edit-box`
- `.mh-typing-bar`, `.mh-composer-wrap`, `.mh-composer`, `.mh-composer-top`, `.mh-composer-thread-input`, `.mh-composer-input`, `.mh-composer-bar`, `.mh-composer-tools`, `.mh-composer-hint`
- `.mh-picker-results`, `.mh-picker-item`, `.mh-picker-item-meta`
- `.mh-thread-pane`, `.mh-thread-head`, `.mh-thread-root`, `.mh-thread-replies`, `.mh-thread-divider`

### Issues Page (`pages/issues.rs`)
- `.mh-issues`, `.mh-issue-list`, `.mh-issue-row`, `.mh-issue-vote`, `.mh-issue-vote--active`, `.mh-issue-vote-num`, `.mh-issue-main`, `.mh-issue-top`, `.mh-issue-title`, `.mh-issue-badges`, `.mh-issue-excerpt`, `.mh-issue-meta`, `.mh-issue-aside`
- Guided Report Form: `.mh-platform-grid` (responsive clickable flat tiles `repeat(auto-fill, minmax(120px, 1fr))`), `.mh-platform-tile`, `.mh-platform-tile--active`, `.mh-symptom-grid`, `.mh-symptom-chip`, `.mh-symptom-chip--active`, `.mh-suggest-list`, `.mh-suggest-item`, `.mh-form-section`, `.mh-form-step-title`
- Issue Detail Drawer: `.mh-detail-summary`, `.mh-detail-desc`, `.mh-triage-box`, `.mh-comments-list`, `.mh-comment`, `.mh-comment--system`, `.mh-comment-head`, `.mh-comment-body`, `.mh-comment-form`
