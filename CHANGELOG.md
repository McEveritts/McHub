# Changelog

All notable changes to **McHub** are documented in this file.

## [Unreleased]

### Added
- **Open-source governance & GitHub templates**: Added root MIT [`LICENSE`](LICENSE), [`SECURITY.md`](SECURITY.md), [`CONTRIBUTING.md`](CONTRIBUTING.md), [`CODE_OF_CONDUCT.md`](CODE_OF_CONDUCT.md), structured issue templates (`.github/ISSUE_TEMPLATE/`), pull request template (`.github/pull_request_template.md`), and weekly Dependabot configuration (`.github/dependabot.yml`).
- **CI & automated releases**: Added `.github/workflows/ci.yml` (`cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `design_contract`, `wasm32-unknown-unknown` check, Trunk release bundle upload, and non-blocking RustSec audit) and `.github/workflows/release.yml` (tagged `v*` builds for `linux/x86_64` and `linux/aarch64` tarballs with SHA-256 checksums, GitHub Releases, and multi-arch GHCR OCI images).
- **Container & systemd packaging**: Added multi-stage non-root [`Dockerfile`](Dockerfile) (`uid 10001`, `/data` volume, `/api/hub/health` healthcheck), [`.dockerignore`](.dockerignore), [`docker-compose.yml`](docker-compose.yml), and hardened [`deploy/mchub.service`](deploy/mchub.service).
- **Draft AetherFlow Marketplace metadata**: Added [`docs/marketplace/listing.json`](docs/marketplace/listing.json) and [`docs/marketplace/README.md`](docs/marketplace/README.md).
- **Operator documentation**: Expanded [`README.md`](README.md) with Docker Compose and `systemd` quickstarts, a complete environment variable reference table covering every server config flag, SQLite `VACUUM INTO` backup & restore instructions, upgrade steps, and a screenshots placeholder section.

### Changed
- **Hardened deployment templates & `.env.example`**: Defaulted `.env.example` to `MCHUB_BIND=127.0.0.1:8080` and `MCHUB_TRUST_PROXY=false`, switched placeholder domains to RFC 2606 `*.example.com` across docs and config templates, replaced the guessable `ntfy.sh` topic example with a clear private-topic placeholder, and added HSTS, `X-Content-Type-Options`, `Referrer-Policy`, header-sanitization, and `16MB` body-size limits to [`deploy/Caddyfile.example`](deploy/Caddyfile.example) and [`deploy/nginx.conf.example`](deploy/nginx.conf.example).
- **Updated [`ARCHITECTURE.md`](ARCHITECTURE.md)**: Synced the HTTP/WebSocket API contract and backend/frontend module maps with the live router (including `/api/hub/sync*`, `/api/hub/announcements*`, `/api/hub/notifications*`, `/api/hub/admin/*`, `/api/hub/webhooks/*`, `/api/hub/media/upcoming`, Quick Connect, chat reactions/read state, issue diagnostics/screenshots/merges, and `Route::Guide`) and removed internal development swarm notes.
- **Tightened [`.gitignore`](.gitignore)**: Ignored `.env.*` (except `.env.example`), `master.key`, and `*.key`.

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
