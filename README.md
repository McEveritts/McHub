<img src="assets/icon.svg" width="56" height="56" alt="McHub logo">

# McHub

**McHub** (`https://hub.x.x`) is a self-hosted Rust + WebAssembly community hub built around **Jellyfin** accounts, styled to match **AetherFlow UI v2 ("Softened A")** — flat fill-first surfaces, zero gradients/glass/page-shadows, self-hosted `AF Inter` variable typography, 24×24 Lucide stroke icons, strict CSP (`style-src 'self'`), and full dark/light theme parity.

## Features

- **Jellyfin single sign-on & library hub (`/`)** — Users sign in with their real Jellyfin credentials (`Users/AuthenticateByName`). Plaintext passwords are never stored; upstream Jellyfin tokens are encrypted at rest with AES-256-GCM inside SQLite (`WAL` mode) behind an `HttpOnly; SameSite=Lax` opaque session cookie. Displays instant library search, Continue Watching (with progress meters), Recently Added Movies & TV Shows, Live TV (`Now / Up Next` progress), Coming Soon drops, and one-click jump into chat or problem reporting.
- **Real-time multi-device continuity (`/api/hub/sync` & `/api/hub/ws`)** — Pick up right where you left off across desktop, phone, tablet, or foldable. Persists and live-syncs active pages, channels, threads, filters, dark/light theme, `Aa` comfort text size, connected device presence (**Live device mirror**), and unsent chat/report drafts in real time.
- **Plain-English readability & foldable support (Ages 13–80+)** — Friendly navigation (**Home**, **Requests**, **Chat**, **Help & Fixes**, **TV & App Setup**), `Aa` comfort large-text toggle, `>= 48px` touch targets, 5-tab mobile bottom dock with bottom-sheet drawers (`320px–599px`), and crease-aware 2-pane master–detail layouts for book foldables including **Samsung Galaxy Z Fold 8 Ultra** and **Apple iPhone Duo** (`horizontal-viewport-segments: 2` & `vertical-viewport-segments: 2`).
- **Embedded pre-authenticated Requests tab (`/seerr`)** — Authenticates against Jellyseerr / Seerr (`POST /api/v1/auth/jellyfin`), encrypts the upstream `connect.sid` cookie jar in the server-side session vault, and serves the Requests UI same-origin through `/seerr-proxy/` with automatic cookie-rotation capture, path-traversal/SSRF defenses, and instant cross-device status sync.
- **Real-time community chat (`/discuss`)** — Built-in chat tied directly to Jellyfin identities, with `TV shows`, `Movies`, and `Live TV` channels, headline topics, Discord-style reply threads, show/movie/channel tags, spoiler blocks, `@mentions`, emoji reactions, persistent unread state, live WebSocket presence/typing, and cross-device draft syncing.
- **Guided Help & Fixes (`/issues`) & Admin Operations** — Everyday problem reporting with device picker, live catalog autocomplete, active stream auto-detection, duplicate report suggestions, `Me too` confirmation voting, EXIF-stripped screenshot uploads, humanized transcode diagnostics, and an Admin Operations drawer (live stream pulse, device insights, moderation, webhook alerts, and rotating SQLite `VACUUM INTO` backups).
- **TV & App Setup (`/guide`) & Connect a TV** — Step-by-step setup cards for Apple TV, Roku, Amazon Fire TV, Google TV & Android TV, iPhone & iPad, and Web Browser, with one-click watch address copy and 6-digit Jellyfin Quick Connect TV pairing.

## Workspace layout

- [`crates/mchub-models`](crates/mchub-models) — Shared `serde` DTOs, validation bounds, and canonical enums compiled for both native and `wasm32-unknown-unknown`.
- [`crates/mchub-server`](crates/mchub-server) — Axum 0.7 backend, bundled SQLite (`rusqlite` WAL), AES-256-GCM token vault, Jellyfin client, Jellyseerr SSO authenticating reverse proxy, WebSocket chat broker, and issue tracker API.
- [`crates/mchub-web`](crates/mchub-web) — Leptos 0.8 CSR WebAssembly SPA styled via [`styles/mchub.css`](styles/mchub.css).
- [`deploy/`](deploy) — Example reverse-proxy configs for `https://hub.x.x` (Caddy and Nginx with WebSocket upgrade).
- [`scripts/`](scripts) — `build.sh` (full WASM + native release build) and `dev.sh` (local runner with optional `--demo`).

## Quickstart

### 1. Build (WASM frontend + native server)

Prerequisites: Rust stable with `wasm32-unknown-unknown` target and [`trunk`](https://trunkrs.dev/).

```bash
./scripts/build.sh
```

This outputs:
- `./dist/` — compiled Leptos WebAssembly bundle and static assets
- `./target/release/mchub-server` — standalone native server binary (serves both APIs, proxy, WebSockets, and `./dist/`)

### 2. Local first test (Demo Mode — no Jellyfin required)

```bash
./scripts/dev.sh --demo
```

Open `http://127.0.0.1:8080` and sign in with either demo account:
- Member: `alex` / `demo`
- Administrator: `admin` / `admin`

Demo mode ships a deterministic Jellyfin catalog, flat poster placeholders, seeded `#tv`/`#movies`/`#live-tv` discussions, sample issue reports, and a built-in preview at `/seerr-proxy/` showing the logged-in user.

### 3. Connect live Jellyfin & Jellyseerr (`https://hub.x.x`)

Copy [`.env.example`](.env.example) to `.env` and fill in your upstream URLs:

```bash
cp .env.example .env
```

Key environment variables:

| Variable | Description | Default |
| :--- | :--- | :--- |
| `MCHUB_BIND` | Listen address | `0.0.0.0:8080` |
| `MCHUB_PUBLIC_URL` | External origin for CSRF checks & `Secure` cookies | `https://hub.x.x` |
| `MCHUB_TRUST_PROXY` | Honor `X-Forwarded-Proto` / `X-Real-IP` behind Caddy/Nginx | `false` (set `true` behind TLS proxy) |
| `MCHUB_DATA_DIR` | SQLite DB & auto-generated `master.key` (`0600`) directory | `./data` |
| `MCHUB_DIST_DIR` | Built WASM frontend directory | `./dist` |
| `MCHUB_SESSION_SECRET` | Optional 64-hex key or passphrase for AES-256-GCM vault | Auto-generated `master.key` |
| `JELLYFIN_URL` | Server-reachable Jellyfin URL (e.g. `http://127.0.0.1:8096`) | — |
| `JELLYFIN_PUBLIC_URL` | Browser-facing Jellyfin URL for watch links | `JELLYFIN_URL` |
| `JELLYSEERR_URL` | Server-reachable Jellyseerr / Seerr URL (e.g. `http://127.0.0.1:5055`) | — |
| `MCHUB_DEMO_MODE` | Opt-in mock mode for local testing (keep `false` in prod!) | `false` |

Run the server:

```bash
./target/release/mchub-server
```

Put Caddy ([`deploy/Caddyfile.example`](deploy/Caddyfile.example)) or Nginx ([`deploy/nginx.conf.example`](deploy/nginx.conf.example)) in front of `127.0.0.1:8080` for TLS at `https://hub.x.x`.

## Verification

```bash
# Shared models + server unit & integration tests (incl. mock Jellyfin/Jellyseerr SSO proxy + WS)
cargo test

# AetherFlow UI v2 static design-contract tests
cargo test -p mchub-web --test design_contract

# Lints & formatting
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

## Security notes

- **Fail closed**: When `MCHUB_DEMO_MODE=false` (the default) and `JELLYFIN_URL` is unset or unreachable, login fails closed (`503`/`502`).
- **Encrypted upstream credentials**: Plaintext passwords are used strictly in-memory during sign-in and immediately discarded. Upstream Jellyfin tokens and Jellyseerr cookies are encrypted at rest with AES-256-GCM (random 96-bit nonce per write).
- **Same-origin isolation**: McHub APIs live under `/api/hub/*`, keeping them completely separate from Jellyseerr's `/api/v1/*` and `/_next/*` routes. McHub's session cookie is never forwarded upstream, and upstream `Set-Cookie` headers are absorbed server-side into the encrypted session vault.
- **CSRF & CSWSH protection**: State-changing `/api/hub/*` routes and `/api/hub/ws` upgrades validate `Origin`/`Referer` against the request `Host` / `MCHUB_PUBLIC_URL`.
- **Rate limiting**: Login and Seerr connect endpoints enforce a bounded sliding-window rate limiter per client IP and normalized username.
- **Strict CSP**: McHub serves `style-src 'self'`, `script-src 'self' 'wasm-unsafe-eval'`, and `frame-ancestors 'none'` (while `/seerr-proxy/*` sets `X-Frame-Options: SAMEORIGIN` and `frame-ancestors 'self'` for embedding in the `/seerr` tab).

## Third-party notices

- Self-hosted **Inter** variable font (`public/fonts/LICENSE-Inter.txt`, SIL OFL 1.1).
- 24×24 stroke icon geometry derived from **Lucide** (`public/LICENSE-Lucide.txt`, ISC / MIT).
