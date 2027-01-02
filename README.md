<p align="center">
  <img src="assets/icon.svg" width="72" height="72" alt="McHub logo">
</p>

<h1 align="center">McHub</h1>

<p align="center">
  <strong>Self-hosted Jellyfin community hub in Rust &amp; WebAssembly.</strong><br>
  Watch in-app, browse your library, request titles with Seerr v3+, watch together, check the Live TV guide, chat in real time, and troubleshoot playback — all behind one Jellyfin sign-in.
</p>

<p align="center">
  <a href="https://github.com/McEveritts/McHub/actions/workflows/ci.yml"><img src="https://github.com/McEveritts/McHub/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/McEveritts/McHub/releases/latest"><img src="https://img.shields.io/github/v/release/McEveritts/McHub?sort=semver&style=flat&color=5856eb" alt="Latest Release"></a>
  <a href="https://github.com/McEveritts/McHub/pkgs/container/mchub"><img src="https://img.shields.io/badge/ghcr.io-mceveritts%2Fmchub-5856eb?style=flat" alt="GHCR Container Image"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/McEveritts/McHub?style=flat&color=34d399" alt="MIT License"></a>
  <a href="https://mceveritts.github.io/McHub/"><img src="https://img.shields.io/badge/site-mceveritts.github.io%2FMcHub-38bdf8?style=flat" alt="Project Site"></a>
</p>

<p align="center">
  <a href="#quick-start">Quick Start</a> ·
  <a href="#features">Features</a> ·
  <a href="#screenshots">Screenshots</a> ·
  <a href="docs/OPERATIONS.md">Operations Guide</a> ·
  <a href="https://mceveritts.github.io/McHub/">Project Site</a>
</p>

---

**McHub** turns your Jellyfin server into a self-hosted community hub for your household or friends. Members sign in with their existing Jellyfin accounts — upstream tokens stay encrypted at rest (AES-256-GCM) and never reach the browser.

Under the hood, McHub ships as a single Rust binary (Axum + SQLite WAL) paired with a Leptos WebAssembly SPA styled in **AetherFlow UI v2**: flat, calm surfaces, self-hosted Inter typography, full dark/light parity, and a strict no-iframe Content Security Policy.

## Features

Highlights as of **v0.2.3** (hardens Native YouTube circuit breakers & PO-token provisioning with Admin Pulse diagnostics, defaults YouTube multi-audio tracks to English across DASH/HLS/Shaka, and fixes TV Guide category filtering across channel tags and full program genres):

### Watch & Browse
- **Native YouTube (`/youtube/*`)** — Self-contained Rust InnerTube engine and Leptos frontend with subscriptions, channel groups, search, playlists, watch history, SponsorBlock seekbar markers & auto-skip, synchronized Watch Party rooms, persistent theater-to-mini playback (Shaka 5.3.8), and Admin Pulse diagnostics — zero third-party iframes. Videos and music play with one YouTube account that an admin signs in for the whole server ([how to](docs/OPERATIONS.md#the-youtube-account)).
- **Music (`/music/*`)** — An Apple Music-style music app on top of YouTube Music: charts, new releases, radio, search, artist and album pages, a full library with playlists, folders and smart playlists, gapless playback with crossfade and equalizer, synced lyrics, personal mixes, Replay, shared playlists and Listen Together rooms. Off by default (`MUSIC_ENABLED=true`).
- **Home & Up Next (`/`)** — Resume from **Continue watching**, jump into the next unstarted episode of followed series from the **Up next** shelf (powered by Jellyfin Next Up with immediate post-playback refresh), and search your library or Live TV in a poster grid.
- **Native Video Player (`/watch/{id}`)** — Stream movies, episodes, and Live TV via opaque token-free handles. Includes built-in `hls.js`, `jassub` (ASS), and `libbitsub` (PGS/VobSub) engines, skip-intro segments, sleep timer, "Ends at" clock, and remote subtitle search.
- **Watch Together & Play on TV** — Host synchronized 6-character SyncPlay rooms with drift correction and docked watch-party chat (`[m:ss]` seek chips), or cast directly to your own Jellyfin TV sessions with a mini remote.
- **Native Library (`/library/*`)** — Browse Movies, Shows, Collections, and Favorites with shareable genre/sort/unplayed filters, poster density controls, rich title detail pages, trailers, episode pickers, and one-click Favorite/Watched sync.
- **Native Requests for Seerr v3+ (`/requests`)** — Discover trending and upcoming releases, submit Standard or 4K movie requests and per-season TV pickers, track My Requests, and manage the Admin Approval Queue — rendered natively with zero iframes, per-user encrypted Seerr cookie jars, and an allowlisted raster-only TMDB artwork proxy.
- **Live TV EPG Guide (`/epg`)** — Browse every Jellyfin Live TV channel across 6h, 12h, or 24h grids with a sticky time ruler, category and text filters, Jump to Now, mobile agenda cards, and one-click **Watch channel**.

### Community & Support
- **Community Chat & Instant Search (`/discuss`)** — Real-time WebSocket channels tied to Jellyfin identities, with reply threads, clickable media tag chips, spoiler blocks, `@mentions`, emoji reactions, admin channel management, and global SQLite FTS5 search.
- **Unified Command Palette (`Ctrl/Cmd+K`)** — Search Movies & Shows, Chat, Help & Fixes reports, and Live TV channels in parallel from anywhere outside playback.
- **Guided Help & Fixes (`/issues`)** — Plain-English playback reporting with device picker, active-stream detection, duplicate matching, `Me too` voting, and EXIF-stripped screenshot uploads.

### Devices & Admin
- **Admin Operations Drawer** — Live stream pulse, active native-player handles, moderation tools, durable outbound alerts (Discord, ntfy, Pushover, Gotify, Telegram), local and off-site S3 SQLite backups, and Minisign-verified updates.
- **Multi-Device Continuity & Foldables** — Sync drafts, theme, `Aa` comfort text, and portable player preferences across desktop, phones (5-tab bottom dock), and dual-screen foldables, with an opt-in per-device **Live device mirror** (each device keeps its own search, channel, and filter state when off), plus PWA Web Push device management.
- **TV & App Setup (`/guide`)** — Step-by-step setup guides for Apple TV, Roku, Fire TV, Google/Android TV, iOS, and Web, plus 6-digit Jellyfin Quick Connect TV pairing and inline SVG QR codes.

## Screenshots

All screenshots below are captured from McHub `v0.2.1` in built-in Demo Mode (`MCHUB_DEMO_MODE=true`) with synthetic data and the collapsed icon rail.

| Home — Dark Theme | Home — Light Theme |
| :---: | :---: |
| ![McHub Home screen in dark theme](docs/screenshots/home-dark.png) | ![McHub Home screen in light theme](docs/screenshots/home-light.png) |

| Native Player & Watch-Party Chat (`/watch/{id}`) | Native Requests for Seerr v3+ (`/requests`) |
| :---: | :---: |
| ![McHub Native Player with subtitles, skip intro, and docked Watch-Party Chat](docs/screenshots/player-desktop.png) | ![McHub Native Requests discovery grid with 4K and status badges](docs/screenshots/requests-desktop.png) |

<details>
<summary><strong>More screenshots</strong> (Library, Live TV EPG Guide, Community Chat, Help &amp; Fixes, Command Palette, Mobile)</summary>

| Native Library (`/library/movies`) | Live TV EPG Guide (`/epg`) |
| :---: | :---: |
| ![McHub Native Library with genre, sort, and density controls](docs/screenshots/library-desktop.png) | ![McHub Live TV EPG Guide timetable grid](docs/screenshots/epg-desktop.png) |

| Community Chat (`/discuss`) | Guided Help & Fixes (`/issues`) |
| :---: | :---: |
| ![McHub Community Chat with channels, media tags, and reply threads](docs/screenshots/discuss-desktop.png) | ![McHub Help & Fixes workflow](docs/screenshots/issues-desktop.png) |

| Unified Command Palette (`Ctrl/Cmd+K`) | Mobile Bottom Dock |
| :---: | :---: |
| ![McHub Command Palette searching movies, chat, and issues](docs/screenshots/command-palette.png) | <img src="docs/screenshots/mobile-dock.png" alt="McHub mobile layout with 5-tab bottom navigation dock" width="240"> |

</details>

## Quick Start

### Option 1: Docker Compose (Recommended)

Prebuilt multi-arch images (`linux/amd64`, `linux/arm64`) are published to GitHub Container Registry at **`ghcr.io/mceveritts/mchub`** (`latest`, `0.2.3`, and `nightly`).

1. Copy [`.env.example`](.env.example) to `.env` and configure `MCHUB_PUBLIC_URL`, `JELLYFIN_URL`, and optional integrations (`JELLYSEERR_URL`, `JELLYFIN_API_KEY`, `SONARR_URL`, `RADARR_URL`):
   ```bash
   cp .env.example .env
   ```
2. Create a `compose.yaml` using the published GHCR image:
   ```yaml
   services:
     mchub:
       image: ghcr.io/mceveritts/mchub:latest
       container_name: mchub
       restart: unless-stopped
       env_file:
         - .env
       environment:
         MCHUB_BIND: "0.0.0.0:8080"
         MCHUB_DATA_DIR: "/data"
         MCHUB_DIST_DIR: "/app/dist"
       ports:
         - "127.0.0.1:8080:8080"
       volumes:
         - mchub_data:/data
       read_only: true
       tmpfs:
         - /tmp
       cap_drop:
         - ALL
       security_opt:
         - no-new-privileges:true

   volumes:
     mchub_data:
   ```
3. Start McHub:
   ```bash
   docker compose up -d
   ```
4. Place a TLS-terminating reverse proxy in front of `127.0.0.1:8080`:
   - Use [`deploy/Caddyfile.example`](deploy/Caddyfile.example) or [`deploy/nginx.conf.example`](deploy/nginx.conf.example) as a starting point.
   - Set `MCHUB_TRUST_PROXY=true` in `.env` (and add your proxy IP or Docker bridge CIDR to `MCHUB_TRUSTED_PROXIES` when proxying across containers).
   - Apply the change with `docker compose up -d`.

> [!TIP]
> To build from a local checkout instead of pulling from GHCR, run `docker compose up -d` against the repo's [`docker-compose.yml`](docker-compose.yml). The runtime image runs as non-root UID `10001` with a read-only root filesystem and built-in `/api/hub/ready` health check.

### Option 2: Try Locally in Demo Mode (No Jellyfin Required)

Prerequisites: Rust stable with `wasm32-unknown-unknown`, [`trunk`](https://trunkrs.dev/), and Python 3.

```bash
git clone https://github.com/McEveritts/McHub.git
cd McHub
./scripts/dev.sh --demo
```

Open `http://127.0.0.1:8080` and sign in with any demo account:
- **Members:** `alex` / `demo` (`Alex Rivera`), `sam` / `demo` (`Sam Chen`)
- **Admin:** `admin` / `admin` (`Taylor (Admin)`)

Demo Mode ships a deterministic Jellyfin catalog, embedded sample playback clips, Live TV EPG fixtures, seeded chat channels, sample issue reports, and a stateful Native Requests store.

> [!WARNING]
> **Never enable Demo Mode in production.** McHub refuses to bind `MCHUB_DEMO_MODE=true` to non-loopback addresses unless `MCHUB_DEMO_ALLOW_PUBLIC=true` is explicitly set.

### Option 3: Bare-Metal Linux (`systemd`)

Download a Minisign-verified Linux tarball (`x86_64` or `aarch64`) from [GitHub Releases](https://github.com/McEveritts/McHub/releases), or build from source with `./scripts/build.sh`. Install `mchub-server` and `./dist` under `/opt/mchub`, configure `/etc/mchub/mchub.env`, and enable [`deploy/mchub.service`](deploy/mchub.service).

See the step-by-step runbook in the [Operations & Configuration Guide](docs/OPERATIONS.md#bare-metal-linux-with-systemd).

## Security Highlights

- **Encrypted token vault:** Plaintext passwords are never stored. Jellyfin tokens and per-user Seerr cookies are encrypted at rest with AES-256-GCM (64-hex key, Argon2id passphrase, or auto-generated `0600` `master.key`) and never exposed to browser JavaScript.
- **Strict CSP & zero iframes:** Blocks framing, inline styles, and wildcard WebSocket connections via `frame-src 'none'`, `frame-ancestors 'none'`, `X-Frame-Options: DENY`, `style-src 'self'`, `script-src 'self' 'wasm-unsafe-eval'`, and origin-scoped `connect-src`.
- **Per-user upstream isolation:** Library, Play on TV, Live TV EPG Guide, Native Requests, and Remote Subtitles authenticate upstream strictly with the caller's own token or cookie jar.
- **Signed releases:** Official releases (`>= 0.1.9-0`) sign `sha256sums.txt` with Minisign Ed25519 (`sha256sums.txt.minisig`).

For the full security model, trusted-proxy handling, rate limits, and private vulnerability disclosure, see [Operations & Configuration Guide](docs/OPERATIONS.md#security-architecture-notes) and [Security Policy](SECURITY.md).

## Documentation

| Guide | Contents |
| :--- | :--- |
| [Operations & Configuration Guide](docs/OPERATIONS.md) | Environment variables, inbound/outbound webhooks, probes & Prometheus metrics, backup & restore runbook, upgrading, Minisign verification, bare-metal `systemd`, and security architecture. |
| [Architecture & API Map](ARCHITECTURE.md) | HTTP/WebSocket API contract, workspace module map, and AetherFlow UI v2 CSS vocabulary. |
| [Native Player Specification](docs/NATIVE_PLAYER.md) | Player architecture, opaque handle security model, Jellyfin 12.4 contract, and parity matrix. |
| [Native Requests Specification](docs/NATIVE_REQUESTS.md) | Seerr v3+ integration, per-user cookie vaulting, and allowlisted TMDB artwork proxy contract. |
| [Library & Remote Control Contract](docs/LIBRARY.md) | Native Library, Play on TV remote control, and Remote Subtitle Jellyfin 12.4 endpoints. |
| [Changelog](CHANGELOG.md) | Release history, schema migrations, and upgrade notes. |

## Workspace Layout & Development

- [`crates/mchub-models`](crates/mchub-models) — Shared `serde` DTOs, validation bounds, and canonical enums for native and `wasm32-unknown-unknown`.
- [`crates/mchub-server`](crates/mchub-server) — Axum 0.8 backend, bundled SQLite (`rusqlite` WAL), AES-256-GCM vault, Jellyfin & Seerr v3+ clients, native player proxy, SyncPlay rooms, WebSocket broker, backup/S3 engine, and internal updater.
- [`crates/mchub-web`](crates/mchub-web) — Leptos 0.8 CSR WebAssembly SPA styled via [`styles/mchub.css`](styles/mchub.css).
- [`crates/mchub-design`](crates/mchub-design) — Runs the design-contract tests of `mchub-web` without compiling it.
- [`site/`](site) — Static AetherFlow UI v2 project site, published on GitHub Pages by [`.github/workflows/pages.yml`](.github/workflows/pages.yml) and on Gitea Pages by [`.gitea/workflows/pages.yml`](.gitea/workflows/pages.yml).
- [`deploy/`](deploy) — Hardened `systemd` unit and Caddy/Nginx reverse-proxy examples.
- [`helpers/pot-provider/`](helpers/pot-provider) — Build recipe for the PO-token helper shipped in the Linux release archives.
- [`scripts/`](scripts) — `build.sh`, `dev.sh`, `gate.py` (every check of CI with one command), `web_dist.py` (gets the web app from CI, or builds it), `lean.py` (builds with less work, see [`docs/BUILDING.md`](docs/BUILDING.md)), `build_pot_helper.sh`, `finalize_dist.py`, `stage_pages.sh`, and reproducible player vendor scripts.

### Local Checks

Run the workspace test, lint, and design-contract suite before opening a pull request:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo test -p mchub-web --lib
cargo clippy -p mchub-web --target wasm32-unknown-unknown --all-targets -- -D warnings
```

See [Contributing Guide](CONTRIBUTING.md) for toolchain setup and the mechanically enforced AetherFlow UI v2 design contract.

## Community, License & Notices

- **License:** [MIT](LICENSE)
- **Security Policy:** [SECURITY.md](SECURITY.md)
- **Contributing:** [CONTRIBUTING.md](CONTRIBUTING.md)
- **Code of Conduct:** [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md)
- **Third-party notices:** Self-hosted **Inter** variable font ([`public/fonts/LICENSE-Inter.txt`](public/fonts/LICENSE-Inter.txt), SIL OFL 1.1) and 24×24 stroke icon geometry derived from **Lucide** ([`public/LICENSE-Lucide.txt`](public/LICENSE-Lucide.txt), ISC / MIT). Linux release archives also include [`bgutil-ytdlp-pot-provider`](https://github.com/Brainicism/bgutil-ytdlp-pot-provider), a separate program under the GPL-3.0, with its licence and source in `pot-provider/`.
