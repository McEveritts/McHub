# McHub Operations & Configuration Guide

This guide covers bare-metal deployment, container image variants, full environment configuration, inbound and outbound webhooks, health probes, backup and restore procedures, schema upgrades, release signature verification, and production security architecture.

For a quick overview and Docker Compose quick start, see [`README.md`](../README.md).

## Contents

- [Bare-Metal Linux with `systemd`](#bare-metal-linux-with-systemd)
- [Container & Distroless Images](#container--distroless-images)
- [Configuration Reference](#configuration-reference)
  - [Core Server, Security & Sessions](#core-server-security--sessions)
  - [Upstream Media Services](#upstream-media-services)
  - [Native YouTube Engine, Account & PO-Token Provider](#native-youtube-engine-account--po-token-provider)
  - [Music](#music)
  - [Inbound Webhooks](#inbound-webhooks)
  - [Outbound Admin Alert Webhooks](#outbound-admin-alert-webhooks)
  - [Rate Limits](#rate-limits)
  - [Scheduled & Off-Site S3 Backups](#scheduled--off-site-s3-backups)
  - [Browser Web Push (VAPID)](#browser-web-push-vapid)
  - [Data Retention](#data-retention)
  - [Internal Updater](#internal-updater)
- [Health, Readiness & Metrics Probes](#health-readiness--metrics-probes)
  - [If Something Crashes](#if-something-crashes)
- [Backup & Restore](#backup--restore)
  - [How Backups Work](#how-backups-work)
  - [Restoring a SQLite Backup](#restoring-a-sqlite-backup)
- [Upgrading](#upgrading)
  - [Release Signature Verification (Minisign)](#release-signature-verification-minisign)
- [Security Architecture Notes](#security-architecture-notes)

---

## Bare-Metal Linux with `systemd`

1. Build from source (`./scripts/build.sh`) or extract a release tarball from [GitHub Releases](https://github.com/McEveritts/McHub/releases).
2. Create a dedicated system user, install the binary plus the `./dist` WASM bundle, and set up the release folders the unit starts from. Run these from the checkout or the extracted archive:
   ```bash
   sudo useradd --system --home-dir /var/lib/mchub --shell /usr/sbin/nologin mchub
   sudo install -d -m 0755 /opt/mchub
   # Source build; in a release archive the binary is ./mchub-server.
   sudo install -m 0755 target/release/mchub-server /opt/mchub/mchub-server
   sudo cp -r dist /opt/mchub/dist
   # Release archives only: the PO-token helper for YouTube (optional, needs Node.js 22.13+).
   sudo cp -r pot-provider /opt/mchub/pot-provider
   # Copies the files into /opt/mchub/releases/<tag> and points /opt/mchub/current at that folder.
   sudo /opt/mchub/mchub-server release adopt
   ```
   Don't skip `release adopt`: the unit runs `/opt/mchub/current/mchub-server`, which doesn't exist until then.
3. Copy [`.env.example`](../.env.example) to `/etc/mchub/mchub.env` with restricted permissions so secrets are never world-readable:
   ```bash
   sudo install -d -m 0750 -o root -g mchub /etc/mchub
   sudo install -m 0640 -o root -g mchub .env.example /etc/mchub/mchub.env
   ```
   Edit `/etc/mchub/mchub.env` and set the values below. This file overrides the paths in the unit, so replace the sample's `./data` and `./dist`:
   - `MCHUB_BIND=127.0.0.1:8080` (keep loopback-only behind a local proxy)
   - `MCHUB_DATA_DIR=/var/lib/mchub`
   - `MCHUB_DIST_DIR=/opt/mchub/current/dist`
   - `MCHUB_PUBLIC_URL` (e.g., `https://hub.example.com`)
   - `JELLYFIN_URL` (plus any optional integrations)
4. Install and start the hardened unit from [`deploy/mchub.service`](../deploy/mchub.service), plus the updater units that apply updates started from the UI:
   ```bash
   sudo install -m 0644 deploy/mchub-updater.tmpfiles.conf /etc/tmpfiles.d/mchub-updater.conf
   sudo systemd-tmpfiles --create
   sudo install -m 0644 deploy/mchub.service /etc/systemd/system/mchub.service
   sudo install -m 0644 deploy/mchub-updater.path /etc/systemd/system/mchub-updater.path
   sudo install -m 0644 deploy/mchub-updater.service /etc/systemd/system/mchub-updater.service
   sudo systemctl daemon-reload
   sudo systemctl enable --now mchub mchub-updater.path
   sudo systemctl status mchub
   sudo /opt/mchub/current/mchub-server release doctor  # checks the updater setup
   ```
5. Front `127.0.0.1:8080` with Caddy ([`deploy/Caddyfile.example`](../deploy/Caddyfile.example)) or Nginx ([`deploy/nginx.conf.example`](../deploy/nginx.conf.example)) for HTTPS. Set `MCHUB_TRUST_PROXY=true` in `/etc/mchub/mchub.env` (`MCHUB_TRUSTED_PROXIES` defaults to `127.0.0.0/8,::1/128`, which already matches a local reverse proxy).

> [!NOTE]
> Installs from `v0.1.7` or older run `/opt/mchub/mchub-server` directly. To move one to the layout above: stop `mchub`, delete `/opt/mchub/dist`, repeat step 2 without `useradd`, set `MCHUB_DIST_DIR=/opt/mchub/current/dist` in `/etc/mchub/mchub.env`, and repeat step 4.

---

## Container & Distroless Images

- **Default image ([`Dockerfile`](../Dockerfile), [`Dockerfile.release`](../Dockerfile.release)):** Pins multi-arch base images (`linux/amd64`, `linux/arm64`) by OCI digest, runs as non-root UID/GID `10001`, supports a read-only root filesystem, and omits `curl` in favor of the built-in `mchub-server healthcheck` probe.
- **Distroless image ([`Dockerfile.distroless`](../Dockerfile.distroless)):** Optional static `musl` binary on digest-pinned `gcr.io/distroless/static-debian12:nonroot` (`USER 65532:65532`, no shell or `libc`).

> [!IMPORTANT]
> When migrating an existing `/data` volume from the default UID `10001` image to `Dockerfile.distroless`, update ownership first with `chown -R 65532:65532 <data_dir>`.

---

## Configuration Reference

McHub reads environment variables from the process environment and an optional `.env` file in the working directory (`dotenvy`). See [`.env.example`](../.env.example) for a copy-ready template.

### Core Server, Security & Sessions

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `MCHUB_BIND` | Listen socket address and port. Keep `127.0.0.1:8080` behind a local reverse proxy. | `127.0.0.1:8080` (Docker: `0.0.0.0:8080`) | No |
| `MCHUB_PUBLIC_URL` | External `http`/`https` origin for CSRF checks, `Secure` cookies, CSP `connect-src`, and alert links. Always set behind HTTPS (warns if unset; `0.0.0.0`/`::` maps to `localhost`). | `http://<bind>` | No |
| `MCHUB_DATA_DIR` | Data directory for `mchub.sqlite`, `master.key`/`passphrase.salt`, `vapid.key`, `uploads/issues/`, `backups/`, updater state, and the YouTube caches (tightened to `0700` on Unix). | `./data` (Docker: `/data`) | No |
| `MCHUB_DIST_DIR` | Directory containing the compiled WASM frontend (`trunk build --release`). | `./dist` (Docker: `/app/dist`) | No |
| `MCHUB_SESSION_SECRET` | Optional AES-256-GCM token vault key (64 hex chars or `>= 32`-char passphrase; shorter values fail startup). See key modes below. | Auto-generated `master.key` | **Yes** |
| `MCHUB_SESSION_TTL_HOURS` | Session cookie lifetime in hours (clamped `1..=720`). | `168` (7 days) | No |
| `MCHUB_TRUST_PROXY` | Honor forwarding headers only from peers matching `MCHUB_TRUSTED_PROXIES` (strips headers from untrusted peers). | `false` | No |
| `MCHUB_TRUSTED_PROXIES` | Comma-separated IPv4/IPv6 addresses or CIDRs trusted as reverse proxies when `MCHUB_TRUST_PROXY=true`. | `127.0.0.0/8,::1/128` | No |
| `MCHUB_DEMO_MODE` | Opt-in mock mode without live Jellyfin/Seerr (`alex`/`demo`, `sam`/`demo`, `admin`/`admin`). Keep `false` in production. | `false` | No |
| `MCHUB_DEMO_ALLOW_PUBLIC` | Allows `MCHUB_DEMO_MODE=true` on a non-loopback `MCHUB_BIND` (logs a warning). Leave `false` in production. | `false` | No |
| `RUST_LOG` | `tracing_subscriber` log filter expression. | `mchub_server=info,mchub_youtube=info,tower_http=info` | No |
| `MCHUB_LOG_FORMAT` | Server log output format: `compact`, `pretty`, or `json`. See request-ID behavior below. | `compact` | No |
| `MCHUB_METRICS_ENABLED` | Enable the Prometheus scrape endpoint at `GET /metrics` (`404` when `false`). See access rules below. | `false` | No |
| `MCHUB_METRICS_TOKEN` | Optional Bearer token (minimum `32` chars, constant-time SHA-256 comparison) protecting `GET /metrics`. | — (loopback only) | **Yes** |

#### Session Vault Key Modes (`MCHUB_SESSION_SECRET`)
- **64 hex characters (32 raw bytes):** Used directly as the AES-256-GCM key (e.g., `openssl rand -hex 32`).
- **Passphrase (`>= 32` characters):** Derived via Argon2id with a persisted random salt at `$MCHUB_DATA_DIR/passphrase.salt` and mirrored into SQLite `app_settings` so restoring `mchub.sqlite` alone into a fresh data directory preserves session decryption. Legacy HKDF-SHA256 and SHA-256 ciphertexts still decrypt on read.
- **Omitted:** McHub generates and persists `$MCHUB_DATA_DIR/master.key` (`0600`).

#### Request IDs & Metrics Access
- **Request IDs:** Every HTTP request attaches and echoes `x-request-id`. Inbound `x-request-id` headers are honored (sanitized) only from peers matching `MCHUB_TRUSTED_PROXIES` when `MCHUB_TRUST_PROXY=true`; otherwise a UUID v4 is generated.
- **Metrics (`GET /metrics`):** When `MCHUB_METRICS_ENABLED=true` and `MCHUB_METRICS_TOKEN` is unset, only direct loopback scrapes with no forwarding headers (`Forwarded`, `X-Forwarded-*`, `X-Real-IP`, `Via`) are allowed (`403` otherwise, regardless of `MCHUB_TRUST_PROXY`).

### Upstream Media Services

> [!NOTE]
> The `JELLYSEERR_*` environment prefix applies to both **Seerr v3+** and legacy **Jellyseerr** instances.

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `JELLYFIN_URL` | Server-reachable Jellyfin base URL (e.g., `http://127.0.0.1:8096`). Required when `MCHUB_DEMO_MODE=false`. | — | No |
| `JELLYFIN_PUBLIC_URL` | Browser-facing Jellyfin URL for "Open in Jellyfin" links and TV Setup copy button (e.g., `https://watch.example.com`). | `JELLYFIN_URL` | No |
| `JELLYFIN_API_KEY` | Jellyfin API key for `/Sessions` playback diagnostics, live Admin Pulse, and metadata refresh. | — | **Yes** |
| `JELLYSEERR_URL` | Server-reachable Seerr v3+ (or Jellyseerr) base URL (e.g., `http://127.0.0.1:5055`). Used strictly server-side over `/api/v1/*`. | — | No |
| `JELLYSEERR_PUBLIC_URL` | Optional browser-facing Seerr URL for an external "Open in Seerr" admin link. | — | No |
| `MCHUB_REQUESTS_IMAGE_UPSTREAM` | TMDB artwork upstream for `GET /api/hub/requests/image/{size}/{file}`. Set to `seerr` to route through `{JELLYSEERR_URL}/imageproxy/tmdb/t/p/{size}/{file}`; default fetches `https://image.tmdb.org/t/p/{size}/{file}` directly. | `tmdb` (direct) | No |
| `SONARR_URL` | Optional Sonarr base URL for the Home "Coming soon" TV calendar strip. | — | No |
| `SONARR_API_KEY` | Sonarr API key (required with `SONARR_URL`). | — | **Yes** |
| `RADARR_URL` | Optional Radarr base URL for the Home "Coming soon" movie calendar strip. | — | No |
| `RADARR_API_KEY` | Radarr API key (required with `RADARR_URL`). | — | **Yes** |

### Native YouTube Engine, Account & PO-Token Provider

McHub includes a self-contained Rust YouTube engine (`mchub-youtube`) with embedded QuickJS-ng (`yt-dlp/ejs`) challenge solving, fleet-aware background feed polling (automatically throttling InnerTube `browse` fallbacks during RSS outages and pausing background polls whenever player clients are under upstream rate-limit/bot-check pressure), and optional Proof-of-Origin (PO) token minting via [`bgutil-ytdlp-pot-provider`](https://github.com/Brainicism/bgutil-ytdlp-pot-provider).

#### The YouTube account
McHub asks YouTube for every video and song with one YouTube account that an admin signs in for the whole server. There is no fallback without it: until an account is signed in, or after YouTube signs it out, new videos and music don't play (`503 tube_account_required`). Search, channels, comments, captions and the subscription feed don't use the account and keep working.

**Choosing an account**
- Don't use your main account. YouTube can suspend accounts that are used this way, for a while or for good.
- Everyone on this McHub can watch whatever the account can, including age-restricted and members-only videos and its own private ones.
- YouTube Premium isn't required, but it helps: according to yt-dlp, YouTube's web client needs no PO token for videos when the account has Premium. McHub's second client is that one.
- yt-dlp's documentation puts the limit at about 2,000 videos an hour with an account and about 300 without one. YouTube doesn't publish or promise either number.

**Signing in**
1. Open a private window and sign in to `youtube.com` with the account McHub should use.
2. In the same window, open `youtube.com/robots.txt`, press F12, choose **Network** and reload the page.
3. Click `robots.txt` in the list and copy the whole value of `Cookie` under **Request Headers**. The contents of a `cookies.txt` export work too.
4. In McHub, open **Admin Operations → Pulse → YouTube Engine**, paste it under **YouTube account** and select **Sign McHub in**. McHub checks the cookies with YouTube before it saves them, and keeps the account it had if YouTube refuses them.
5. Close the private window without signing out. YouTube replaces the cookies of a session that stays open in a browser, and signing out ends the session McHub uses.
6. Select **Run live canary** to test a video with the account.

**Good to know**
- The cookies are stored encrypted in `mchub.sqlite`, and McHub never shows them again. If `master.key` or `MCHUB_SESSION_SECRET` changes, McHub can't read them any more and you have to sign in again.
- **Remove** deletes the cookies from McHub but doesn't end the session at Google. Do that under **Your devices** in the Google account.
- Videos that are already loaded keep playing for a while after the account is removed or signed out.
- McHub doesn't report what people watch to YouTube, and everyone's history, likes and subscriptions stay in McHub.
- If YouTube reports a device-bound session (`IS_DBSC`, typical of Chrome on Windows), Admin Operations shows a **Device-bound** badge because those cookies can expire quickly when copied to a server. Signing in from a Linux browser avoids device-bound sessions.
- **Optional on-demand cookie keeper (`TUBE_ACCOUNT_KEEPER_SOCKET`):** On Linux, you can point `TUBE_ACCOUNT_KEEPER_SOCKET` at a local systemd Unix socket (for example `/run/mchub-youtube-keeper.sock`, mode `0660`, group `mchub`) backed by an isolated browser profile that you sign into manually. McHub never contacts the keeper automatically while no account is configured; an admin opts in by clicking **Use keeper's account** under **Admin Operations → Pulse → YouTube Engine** (which sends `read\n` to read the closed profile without starting a browser). Only if YouTube later signs out that account does McHub ask the keeper once (`read\n`, then at most one `renew\n`), refusing to switch to a different account or resurrect an account an admin removed, and alerting admins if recovery fails.

#### PO-token provider
Videos played with the YouTube account don't use PO tokens, so a provider currently makes no difference to playback. Set `TUBE_POT_PROVIDER_URL=` (empty) to save its memory.

- **Docker Compose (default):** [`docker-compose.yml`](../docker-compose.yml) runs `brainicism/bgutil-ytdlp-pot-provider` as an internal-only `pot-provider` sidecar (no published host port) and wires `TUBE_POT_PROVIDER_URL=http://pot-provider:4416` + `TUBE_POT_ALLOW_REMOTE=true` automatically. Set `TUBE_POT_PROVIDER_URL=` (empty) in `.env` if you want to disable it.
- **Linux release archives (default):** the helper ships in the archive's `pot-provider/` folder. McHub starts it on a loopback port when that folder sits next to `mchub-server` and the server has **Node.js 22.13 or newer**, restarts it if it stops, and stops it on shutdown. There is nothing to configure. **Admin Operations → Pulse → YouTube Engine** shows `Healthy · built in`, or what is missing.
  - It runs with no access to McHub's settings, database or keys: an empty environment, no files outside its own folder, no writing, no other programs. It uses about 125–200 MB of memory.
  - Set `TUBE_POT_PROVIDER_URL=` (empty) to turn it off, or to a URL to use your own provider instead.
  - It connects to YouTube directly and ignores proxy settings.
  - It is a separate program under the GPL-3.0; its licence and source are in the same folder. Build it from a checkout with `scripts/build_pot_helper.sh <folder>`.
- **No Node.js, or source builds:** run [`deploy/bgutil-pot-provider.service`](../deploy/bgutil-pot-provider.service) (needs Docker, bound strictly to `127.0.0.1:4416`) and set `TUBE_POT_PROVIDER_URL=http://127.0.0.1:4416` in `/etc/mchub/mchub.env`.

#### Diagnostics & recovery
Open **Admin Operations → Pulse → YouTube Engine** (or scrape `GET /api/hub/admin/tube/health` and `/metrics`) to inspect the YouTube account, PO-token health, per-client circuit breaker errors/cooldowns, canary results, and trigger **Run live canary** or **Reset cooldowns**.

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `TUBE_ENABLED` | Enable the native YouTube frontend and `/api/hub/tube/*` API. | `true` | No |
| `TUBE_MAX_HEIGHT` | Server-side max video resolution height in pixels (`0` = uncapped ABR). | `0` | No |
| `TUBE_EGRESS_FAMILY` | Outbound IP family for YouTube/googlevideo traffic: `ipv4`, `ipv6`, or `any`. | `ipv4` | No |
| `TUBE_CLIENTS` | Comma-separated InnerTube player fallback chain. A list with a client that can't use the YouTube account is ignored as a whole, and the default is used. | `tv_downgraded,web_account,tv_samsung` | No |
| `TUBE_CLIENTS_OVERRIDE_FILE` | Optional JSON override file hot-reloaded without restarting. A player client in it needs `"supports_cookies": true` to be used with the YouTube account. | — | No |
| `TUBE_JSC` | Embedded QuickJS-ng EJS solver mode: `subprocess`, `inprocess`, or `off`. Every client that uses the YouTube account needs it, so with `off` no new video plays. | `subprocess` | No |
| `TUBE_POT_PROVIDER_URL` | Your own `bgutil-ytdlp-pot-provider` base URL (`127.0.0.1` / `::1` unless `TUBE_POT_ALLOW_REMOTE=true`). Empty = no provider. | — (built-in helper; Docker Compose: `http://pot-provider:4416`) | No |
| `TUBE_POT_ALLOW_REMOTE` | Allow non-loopback `TUBE_POT_PROVIDER_URL` (e.g. Docker Compose internal service name). | `false` (Docker Compose: `true`) | No |
| `TUBE_INNERTUBE_RPS` | Sustained rate of foreground InnerTube requests per second (`0.1..=20.0`). Bursts of 16 go through at once, playback first. Prefetching a video somebody is about to open counts towards it, and is left out when less than half of the burst is left. | `2.0` | No |
| `TUBE_BACKGROUND_RPS` | Background feed-poller token-bucket rate (`0.05..=5.0`). | `0.2` | No |
| `TUBE_MEDIA_CACHE_MB` | Memory for YouTube video and audio shared between viewers, rewinds and read-ahead (`0` = keep nothing and fetch nothing ahead). | `192` | No |
| `TUBE_FEED_POLL_MINUTES` | Base warm channel poll cadence in minutes (`15..=720`; auto-scales gently above 150 active channels). | `60` | No |
| `TUBE_STREAMS_PER_SESSION` | Media requests one signed-in session may have open at once (clamped `1..=32`). See stream limits below. | `6` | No |
| `TUBE_STREAMS_PER_USER` | The same limit per user, across all their devices (clamped `2..=64`). | `12` | No |
| `TUBE_STREAMS_GLOBAL` | The same limit for the whole server (clamped `4..=256`). | `48` | No |
| `TUBE_RANGE_CHUNK_BYTES` | Size in bytes of the pieces McHub fetches from YouTube, `256 KiB` to `16 MiB` (clamped `262144..=16777216`). | `10485760` (`10 MiB`) | No |
| `TUBE_HL` | Language code sent to YouTube. | `en` | No |
| `TUBE_GL` | Country code sent to YouTube. | `US` | No |
| `SPONSORBLOCK_API_URL` | SponsorBlock API base URL. | `https://sponsor.ajay.app` | No |
| `DEARROW_API_URL` | DeArrow API base URL. | `https://sponsor.ajay.app` | No |
| `TUBE_ARCHIVE_DIR` | Folder for **Save to Jellyfin**. Unset = the feature is off, unless `TUBE_ARCHIVE_HOOK_CMD` is set. See below. | — (disabled) | No |
| `TUBE_ARCHIVE_HOOK_CMD` | Command that saves the video instead of the built-in downloader. See below. | — | No |
| `TUBE_ACCOUNT_KEEPER_SOCKET` | Optional Unix socket path for an external on-demand YouTube cookie keeper (e.g. `/run/mchub-youtube-keeper.sock`). Never contacted automatically while no account is configured. | — (disabled) | No |

#### Stream Limits (`TUBE_STREAMS_*`)
A request over any of the three limits waits up to 4 seconds for a free slot, then gets `503` with `Retry-After: 2`. One playing video can use more than one slot, and **Save to Jellyfin** downloads use slots too. `mchub_tube_active_streams` in `/metrics` shows how many are in use.

#### Save to Jellyfin (`TUBE_ARCHIVE_*`)
- Admins only. Videos go into one subfolder per channel under `TUBE_ARCHIVE_DIR`. Point a Jellyfin library at that folder to see them there.
- **`systemd`:** add the folder to `ReadWritePaths=` in `mchub.service` and make it writable by the `mchub` user. The unit blocks writes everywhere else.
- **Docker:** mount the folder as a volume that the container's user can write to. The rest of the container is read-only.
- **Your own command:** `TUBE_ARCHIVE_HOOK_CMD` runs directly, not through a shell, so pipes and `$VARIABLES` don't work. McHub adds the video URL, the video ID and, if `TUBE_ARCHIVE_DIR` is set, the target folder as the last arguments. The command also gets `MCHUB_TUBE_VIDEO_URL`, `MCHUB_TUBE_VIDEO_ID`, `MCHUB_TUBE_TITLE`, `MCHUB_TUBE_CHANNEL`, `MCHUB_TUBE_AUDIO_ONLY` (`1` or `0`), `MCHUB_TUBE_JOB_ID` and `MCHUB_TUBE_OUTPUT_DIR` (the target folder, if set), but none of McHub's own settings. It has to finish within 2 hours. If its last line of output is the full path of the saved file inside the target folder, McHub shows that path. Under the shipped `systemd` unit the command can't use programs that need a JIT.

### Music

Music is a second frontend for the same YouTube engine, with YouTube Music as its source. Turn it on with `MUSIC_ENABLED=true` and restart. It needs `TUBE_ENABLED=true`, and each user who has YouTube access also has Music. The YouTube account, rate limits and the egress settings above apply to it as well.

- **Streaming:** songs are proxied through McHub like YouTube videos. A song needs far less bandwidth than a video, about 130 kbit/s for each listener.
- **Song cache:** with `MUSIC_SONG_CACHE=true`, played songs are kept on disk, and the ones not played for longest are removed when the limit is reached. The files are not part of McHub's backups and can be deleted at any time.
- **Diagnostics:** open **Admin Operations → Pulse** to see Music health, run a live test or empty the caches (`GET /api/hub/admin/music/health`).
- **Turning it off:** set `MUSIC_ENABLED=false` and restart. Libraries, playlists and history stay in the database, and Chat returns to the phone tab bar.

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `MUSIC_ENABLED` | Enable Music and `/api/hub/music/*`. | `false` | No |
| `MUSIC_SONG_CACHE` | Keep played songs on the server's disk. | `false` | No |
| `MUSIC_SONG_CACHE_MAX_MB` | Song cache limit in MB (`64..=102400`). | `5120` | No |
| `MUSIC_SONG_CACHE_DIR` | Where to keep the song cache. McHub creates the folder `mchub-music-cache` in it. | `$MCHUB_DATA_DIR/music-cache` | No |

### Inbound Webhooks

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `MCHUB_SEERR_WEBHOOK_SECRET` | Shared secret for `POST /api/hub/webhooks/seerr`. Fails closed (`503`) when unset; rate-limited per IP. | — (disabled) | **Yes** |
| `MCHUB_INGEST_WEBHOOK_SECRET` | Shared secret for batched "Just Added" posts at `POST /api/hub/webhooks/just-added`. Fails closed (`503`) when unset; rate-limited per IP. | — (disabled) | **Yes** |
| `MCHUB_INGEST_DEBOUNCE_SECS` | Debounce window in seconds before flushing batched "Just Added" Library Bot posts (clamped `1..=300`). | `12` | No |
| `MCHUB_UPDATE_WEBHOOK_SECRET` | Optional HMAC-SHA256 secret for GitHub `release` webhooks at `POST /api/hub/webhooks/github-release`. Fails closed (`503`) when unset. | — (disabled) | **Yes** |

#### Configuring Inbound Webhooks

Both `POST /api/hub/webhooks/seerr` and `POST /api/hub/webhooks/just-added` verify secrets in constant time and reject `?secret=` query parameters (`401 Unauthorized`) so secrets are never logged by reverse proxies. Both enforce per-IP sliding-window limits (`60` requests / `60s` and `10` failed auth attempts / `60s`).

Send the secret using **any one** of:
- `X-McHub-Secret: <secret>` header
- `X-McHub-Webhook-Secret: <secret>` header
- `Authorization: Bearer <secret>` header
- HTTP Basic authentication password (`Authorization: Basic ...`, username ignored)

Quick setup by service:

- **Seerr (or Jellyseerr):**
  - **Endpoint:** `POST https://hub.example.com/api/hub/webhooks/seerr`
  - **Setup:** **Settings → Notifications → Webhook**
  - **Auth:** Set **Authorization Header** to `Bearer <MCHUB_SEERR_WEBHOOK_SECRET>`.
- **Jellyfin Webhook Plugin:**
  - **Endpoint:** `POST https://hub.example.com/api/hub/webhooks/just-added`
  - **Event:** Add a **Generic Destination** and enable **Item Added** for Movies and Episodes.
  - **Auth:** Add custom request header `X-McHub-Webhook-Secret` (or `X-McHub-Secret`) set to `<MCHUB_INGEST_WEBHOOK_SECRET>`.
- **Sonarr & Radarr:**
  - **Endpoint:** `POST https://hub.example.com/api/hub/webhooks/just-added` (`POST`)
  - **Event:** **Settings → Connect → Add → Webhook** → enable **On Import** / **On File Import** (or **On Download**).
  - **Auth:** Enter any placeholder **Username** (e.g., `mchub`) and paste `<MCHUB_INGEST_WEBHOOK_SECRET>` into **Password** (sent via HTTP Basic auth).
- **GitHub Release Webhook (Internal Updater):**
  - **Endpoint:** `POST https://hub.example.com/api/hub/webhooks/github-release`
  - **Event:** `release` events for the repository matching `MCHUB_UPDATE_REPO`.
  - **Auth:** Verified via `X-Hub-Signature-256` against `MCHUB_UPDATE_WEBHOOK_SECRET`, rate-limited per IP, deduplicated by `X-GitHub-Delivery`, and triggers a coalesced background update check (`202 Accepted`).

### Outbound Admin Alert Webhooks

Alerts fire on new issues, `Outage` severity reports, when an issue's `Me too` votes reach `MCHUB_ALERT_VOTE_THRESHOLD`, when YouTube signs out McHub's shared account (once per dead session), and when a `systemd` update fails, is undone automatically, or needs a manual rollback. An update stopped by its checks before anything changed sends no alert.

- **Durable queue & dedupe:** Every outbound alert (including test alerts from `POST /api/hub/admin/alerts/test`) is queued in SQLite's `alert_outbox` table per configured channel and deduplicated while pending.
- **Concurrency & backoff:** Delivered independently with bounded concurrency (`4` concurrent requests, `10s` per-request timeout), deterministic exponential backoff (`30s`, `2m`, `8m`, `30m`, `2h`, capped at `6` attempts), and HTTP `429 Retry-After` handling.
- **Redaction & pruning:** `last_error` strips URLs and secrets; delivered rows are pruned after `30` days (each channel keeps its newest one) and failed rows after `90` days. Alerts still waiting to retry are never pruned. The last error clears once its channel delivers again.
- **Ops visibility:** Pending queue depth, 24h failures, and last sanitized error appear in the Admin Operations drawer (`GET /api/hub/admin/ops-status`).

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `MCHUB_ALERT_DISCORD_WEBHOOK_URL` | Discord incoming webhook URL. | — | **Yes** |
| `MCHUB_ALERT_NTFY_URL` | ntfy topic URL. Treat public `ntfy.sh` topic URLs as secret (use a long random topic or self-hosted ntfy). | — | No |
| `MCHUB_ALERT_NTFY_TOKEN` | Optional Bearer token for authenticated ntfy servers. | — | **Yes** |
| `MCHUB_ALERT_PUSHOVER_TOKEN` | Pushover application API token (requires `MCHUB_ALERT_PUSHOVER_USER`). | — | **Yes** |
| `MCHUB_ALERT_PUSHOVER_USER` | Pushover user or group key. | — | **Yes** |
| `MCHUB_PUSHOVER_API_URL` | Optional override for the Pushover API endpoint. | `https://api.pushover.net/1/messages.json` | No |
| `MCHUB_ALERT_GOTIFY_URL` | Gotify base URL (requires `MCHUB_ALERT_GOTIFY_TOKEN`). | — | No |
| `MCHUB_ALERT_GOTIFY_TOKEN` | Gotify application token (`X-Gotify-Key`). | — | **Yes** |
| `MCHUB_ALERT_TELEGRAM_BOT_TOKEN` | Telegram Bot API token (requires `MCHUB_ALERT_TELEGRAM_CHAT_ID`). | — | **Yes** |
| `MCHUB_ALERT_TELEGRAM_CHAT_ID` | Telegram target chat or channel ID. | — | No |
| `MCHUB_TELEGRAM_API_BASE` | Optional override for the Telegram Bot API base URL. | `https://api.telegram.org` | No |
| `MCHUB_ALERT_VOTE_THRESHOLD` | `Me too` vote count that triggers a one-shot vote-spike alert (clamped `2..=100`). | `3` | No |

### Rate Limits

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `MCHUB_CHAT_RATE_LIMIT_MAX` | Max chat messages per non-admin user per window (clamped `1..=120`). | `8` | No |
| `MCHUB_CHAT_RATE_LIMIT_WINDOW_SECS` | Chat rate-limit sliding window in seconds (clamped `1..=3600`). | `15` | No |
| `MCHUB_ISSUE_RATE_LIMIT_MAX` | Max new issue reports per non-admin user per window (clamped `1..=100`). | `10` | No |
| `MCHUB_ISSUE_RATE_LIMIT_WINDOW_SECS` | Issue creation rate-limit window in seconds (clamped `10..=86400`). | `600` | No |

### Scheduled & Off-Site S3 Backups

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `MCHUB_BACKUP_ENABLED` | Enable automatic online SQLite `VACUUM INTO` backups. | `true` | No |
| `MCHUB_BACKUP_INTERVAL_HOURS` | Hours between scheduled backups (clamped `1..=168`). | `6` | No |
| `MCHUB_BACKUP_RETAIN_COUNT` | Number of most recent local backup files retained before pruning (clamped `1..=365`). | `14` | No |
| `MCHUB_BACKUP_S3_ENDPOINT` | Optional S3-compatible endpoint URL for AWS SigV4 uploads (AWS S3, R2, B2, MinIO). | — (disabled) | No |
| `MCHUB_BACKUP_S3_BUCKET` | Target bucket name (`3..=63` lowercase ASCII letters, digits, `-`, or `.`). | — | No |
| `MCHUB_BACKUP_S3_REGION` | AWS SigV4 signing region for S3 uploads. | `us-east-1` | No |
| `MCHUB_BACKUP_S3_PREFIX` | Optional object key prefix prepended to uploaded backup filenames. | `mchub-backups/` | No |
| `MCHUB_BACKUP_S3_ACCESS_KEY_ID` | Access key ID used to sign off-site S3 requests. | — | **Yes** |
| `MCHUB_BACKUP_S3_SECRET_ACCESS_KEY` | Secret access key used to sign off-site S3 requests. | — | **Yes** |
| `MCHUB_BACKUP_S3_PATH_STYLE` | Use path-style S3 URLs (`true` for MinIO/R2/B2/IP endpoints; `false` for virtual-hosted style). | `true` | No |
| `MCHUB_BACKUP_S3_RETAIN_COUNT` | Number of most recent remote `mchub-backup-*.sqlite` objects kept in S3 (clamped `1..=365`). | `MCHUB_BACKUP_RETAIN_COUNT` (`14`) | No |

- **S3 all-or-nothing rule & local fallback:** When any of `ENDPOINT`, `BUCKET`, `ACCESS_KEY_ID`, and `SECRET_ACCESS_KEY` is set, all four are required. Local snapshots are always preserved if a remote upload fails.
- **Pre-migration safety:** `MCHUB_BACKUP_RETAIN_COUNT` and `MCHUB_BACKUP_S3_RETAIN_COUNT` never remove `pre-migration-*` snapshots, and S3 rotation leaves health probes and out-of-prefix keys alone. Local `pre-migration-*` snapshots have their own fixed limit; see [How Backups Work](#how-backups-work).

### Browser Web Push (VAPID)

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `MCHUB_WEB_PUSH_ENABLED` | Enable RFC 8291 (`aes128gcm`) / RFC 8292 (VAPID ES256) background push under **Account → Notifications** (requires HTTPS; subscriptions encrypted at rest and pruned on HTTP `404`/`410`). | `false` | No |
| `MCHUB_VAPID_PUBLIC_KEY` | Optional unpadded base64url 65-byte P-256 public key (must pair with `MCHUB_VAPID_PRIVATE_KEY`; auto-generates `$MCHUB_DATA_DIR/vapid.key`, mode `0600`, if both omitted). | Auto-generated | No |
| `MCHUB_VAPID_PRIVATE_KEY` | Optional unpadded base64url 32-byte P-256 private scalar paired with `MCHUB_VAPID_PUBLIC_KEY`. | Auto-generated | **Yes** |
| `MCHUB_VAPID_SUBJECT` | Contact URI included in VAPID JWT `sub` (`mailto:...` or `https://...`). | HTTPS `MCHUB_PUBLIC_URL` or `mailto:admin@localhost` | No |

### Data Retention

Daily bounded-batch pruning windows (in days):

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `MCHUB_RETENTION_NOTIF_READ_DAYS` | Days to retain read in-app notifications (clamped `1..=3650`). | `90` | No |
| `MCHUB_RETENTION_NOTIF_UNREAD_DAYS` | Days to retain unread in-app notifications (clamped `1..=3650`). | `180` | No |
| `MCHUB_RETENTION_AUDIT_DAYS` | Days to retain admin audit log entries (clamped `7..=3650`). | `365` | No |
| `MCHUB_RETENTION_DRAFT_DAYS` | Days to retain inactive unsent drafts (clamped `1..=365`). | `30` | No |
| `MCHUB_RETENTION_DEVICE_DAYS` | Days to retain stale connected-device presence rows (clamped `1..=3650`). | `90` | No |

### Internal Updater

| Variable | Description | Default | Secret |
| :--- | :--- | :--- | :--- |
| `MCHUB_UPDATE_MODE` | Execution mode: `systemd`, `container`, `managed`, `notify`, or `off`. The shipped unit sets `systemd` and the images set `container`. | Detected (`container`, `systemd`, else `notify`) | No |
| `MCHUB_UPDATE_REPO` | GitHub repository (`owner/repo`) queried for Stable and Nightly releases. | `McEveritts/McHub` | No |
| `MCHUB_UPDATE_CHANNEL` | Channel `release apply` uses without `--channel` or `--tag`: `stable` or `nightly`. The channel picked in Admin Operations is saved separately. | `stable` | No |
| `MCHUB_UPDATE_ALLOWED_AUTHORS` | Comma-separated GitHub logins permitted as release authors. | `McEveritts,github-actions[bot]` | No |
| `MCHUB_UPDATE_GITHUB_TOKEN` | Optional GitHub token for authenticated release checks/downloads (avoids anonymous API rate limits). | — | **Yes** |
| `MCHUB_UPDATE_CHECK_INTERVAL_HOURS` | Hours between background GitHub release checks (clamped `1..=168`). | `12` | No |
| `MCHUB_UPDATE_ROOT_DIR` | Installation root holding release slots plus `current`/`previous` symlinks (`systemd` mode). | `/opt/mchub` | No |
| `MCHUB_UPDATE_STATE_DIR` | Privileged worker state directory for locks, history, and logs (`systemd` mode). | `/var/lib/mchub-updater` | No |
| `MCHUB_UPDATE_SERVICE_NAME` | `systemd` unit name restarted on update or rollback (without `.service`). | `mchub` | No |
| `MCHUB_UPDATE_SERVICE_USER` | Account McHub runs as. Only the updater worker and the `mchub-server release` commands read it. | `mchub` | No |
| `MCHUB_UPDATE_ALLOW_UI_DOWNGRADE` | Reserved setting for UI downgrades; to go back to an older version, use the CLI (`release rollback` or `release apply --tag <tag>`, see [Upgrading](#upgrading)). | `false` | No |
| `MCHUB_UPDATE_REQUIRE_PROVENANCE` | Require GitHub build provenance attestation verification before applying a downloaded release. | `false` | No |
| `MCHUB_UPDATE_REQUIRE_PASSWORD` | Require re-entering the admin password when triggering an update or rollback from the UI. | `false` | No |
| `MCHUB_UPDATE_AUTO_WINDOW` | Optional daily UTC maintenance window (`HH:MM-HH:MM`, overnight wrap supported e.g. `23:00-02:00`) for automatic upgrades in `systemd` mode. See rules below. | — (manual) | No |
| `MCHUB_UPDATE_SIGNATURE` | Minisign verification policy over `sha256sums.txt`: `auto`, `required`, or `off`. See Minisign details below. | `auto` | No |
| `MCHUB_UPDATE_TRUSTED_KEYS` | Optional comma- or newline-separated base64 Minisign public keys for forks or custom `MCHUB_UPDATE_REPO`. | Built-in Slot 1 | No |
| `MCHUB_UPDATE_CONTAINER_HOOK_URL` | Optional env-only HTTP(S) webhook URL enabling one-click updates in `container` mode. See hook security below. | — (disabled) | **Yes** |
| `MCHUB_UPDATE_CONTAINER_HOOK_TOKEN` | Optional secret token for `MCHUB_UPDATE_CONTAINER_HOOK_URL` (auth format depends on `MCHUB_UPDATE_CONTAINER_HOOK_KIND`). | — | **Yes** |
| `MCHUB_UPDATE_CONTAINER_HOOK_KIND` | Container update hook format: `watchtower`, `portainer`, or `generic`. | `generic` | No |
| `MCHUB_UPDATE_API_BASE` | GitHub API base URL. Leave unset; only HTTPS URLs on GitHub's own hosts are accepted. | `https://api.github.com` | No |
| `MCHUB_UPDATE_DOWNLOAD_BASE` | Release download base URL. Leave unset; same rule. | `https://github.com` | No |

#### Where the Updater Worker Reads Its Settings (`systemd` mode)
- `mchub-updater.service` runs as root, so it doesn't take update settings from McHub's own environment. It reads `/etc/mchub/updater.env`, or `/etc/mchub/mchub.env` if the first file doesn't exist. The file must belong to `root` and must not be writable by group or others.
- The two files are not merged. If you create `updater.env`, put every `MCHUB_UPDATE_*` setting the worker needs in it. Add `MCHUB_BIND` too if you changed the port: the worker checks `/api/hub/ready` there after an update and undoes the update if it gets no answer.

#### Automatic Maintenance Window (`MCHUB_UPDATE_AUTO_WINDOW`)
- Schedules the checker wake shortly after window start and bypasses stale release cache.
- Upgrade-only on the active channel in `systemd` mode; automatically skips downgrades, channel switches, non-additive schema changes, and tags whose previous `Apply` failed or rolled back.
- Displayed read-only with the next UTC start time in **Admin Operations → Updates**.

#### Container Update Hooks (`MCHUB_UPDATE_CONTAINER_HOOK_*`)
- Environment-only (never editable from or exposed to the UI beyond `host[:port]`) and ignored in `managed` mode.
- Allows private Docker/LAN IPs while blocking cloud IMDS (`169.254.0.0/16`, `fd00:ec2::254`), link-local (`fe80::/10`), multicast, unspecified ranges, and HTTP redirects.

| `MCHUB_UPDATE_CONTAINER_HOOK_KIND` | Token Authentication Sent |
| :--- | :--- |
| `watchtower` | `Authorization: Bearer <token>` |
| `portainer` | `X-API-Key: <token>` |
| `generic` | `X-McHub-Timestamp` + `X-McHub-Signature-256: sha256=<hex>` (HMAC-SHA256 over `"{timestamp}.{body}"`) |

---

## Health, Readiness & Metrics Probes

| Endpoint | Check | Auth | Default |
| :--- | :--- | :--- | :--- |
| `GET /api/hub/health` | Liveness (process HTTP loop; no disk/SQLite touch) | None | Enabled |
| `GET /api/hub/ready` | Readiness (SQLite `SELECT 1` + `$MCHUB_DIST_DIR/index.html`) | None | Enabled |
| `GET /metrics` | Prometheus text metrics | Direct loopback or `MCHUB_METRICS_TOKEN` | Disabled (`404`) |

- **`GET /api/hub/health` (Liveness):** Returns `200 OK` with `{"status":"ok","demo_mode":false}`. Use for liveness probes that only verify the server loop is alive.
- **`GET /api/hub/ready` (Readiness):** Returns `200 OK` with `{"status":"ready","checks":{"database":"ok","frontend":"ok"}}`, or `503 Service Unavailable` with `{"status":"not_ready","reason":"...","checks":{...}}` when degraded. Container `HEALTHCHECK` runs `mchub-server healthcheck` against `/api/hub/ready` (no `curl` required; [`docker-compose.yml`](../docker-compose.yml) inherits the image's `HEALTHCHECK`).
- **`GET /metrics` (Prometheus, opt-in):** Enable with `MCHUB_METRICS_ENABLED=true`. Exports build metadata (`mchub_build_info`), in-flight/total HTTP request counters by normalized route group and status class, request duration histograms, active WebSocket connections (`mchub_ws_connections_active`), `alert_outbox` row counts, native-player active handles/negotiations/errors, S3 backup uploads, Web Push delivery counters, and YouTube engine gauges (`mchub_tube_*`).

### If Something Crashes

A bug that crashes one request or background job does not stop McHub. The request gets a `500`, and a crashed background worker is restarted after a second, or later if it keeps crashing (at most 5 minutes). Look for `crashed` in the log (`journalctl -u mchub | grep -i crashed`); the line before it, starting with `thread`, names the place in the code. McHub still exits, and `systemd` restarts it, when it cannot start or its main loop itself crashes.

---

## Backup & Restore

### How Backups Work

- **Scheduled local snapshots:** When `MCHUB_BACKUP_ENABLED=true` (the default), McHub writes consistent online SQLite `VACUUM INTO` snapshots to `$MCHUB_DATA_DIR/backups/mchub-backup-<YYYYMMDD-HHMMSS>-<id>.sqlite` (directory `0700`, files `0600`). On startup, McHub checks the newest backup timestamp and runs immediately or waits the remaining `MCHUB_BACKUP_INTERVAL_HOURS` so restarts neither starve nor duplicate backups.
- **On-demand & Admin UI downloads:** Trigger snapshots on demand (`POST /api/hub/admin/backups/run`) or download any listed snapshot from **Admin Operations → Backups** (`GET /api/hub/admin/backups/:name/download`, streamed with `Cache-Control: no-store` and audited).
- **Pre-migration snapshots:** Before any SQLite schema upgrade, McHub writes `$MCHUB_DATA_DIR/backups/pre-migration-v<from>-to-v<to>-<YYYYMMDD-HHMMSS>-<id>.sqlite` (`0600`). Scheduled rotation never prunes these, but each new one removes the oldest beyond a fixed number (`PRE_MIGRATION_RETAIN_COUNT` in [`db.rs`](../crates/mchub-server/src/db.rs)). They are not uploaded to S3, so copy one off the server if you want to keep it.
- **Off-site S3 sync:** When configured, scheduled and on-demand snapshots upload via AWS SigV4 with `MCHUB_BACKUP_S3_RETAIN_COUNT` remote retention, round-trip test probes, and streamed Admin UI downloads. Snapshots over `512 MiB` stay local only.
- **Not in the snapshots:** `tube-cache.sqlite` and `tube-thumbs/` in `$MCHUB_DATA_DIR` are YouTube caches. McHub rebuilds them, so they need no backup.

> [!IMPORTANT]
> For complete disaster recovery, also back up off-host:
> - `$MCHUB_DATA_DIR/master.key` (if `MCHUB_SESSION_SECRET` is unset — without it, active encrypted tokens and Seerr links are invalidated and users simply sign in again, and an admin has to sign in the YouTube account again). With a passphrase, keep the passphrase itself; McHub restores a missing `passphrase.salt` from the database
> - `$MCHUB_DATA_DIR/vapid.key` (if Web Push is on and you didn't set the `MCHUB_VAPID_*` keys — without it, users must turn on browser notifications again)
> - `$MCHUB_DATA_DIR/uploads/issues/` (sanitized screenshot attachments)
> - Your `.env` or `/etc/mchub/mchub.env` configuration file

### Restoring a SQLite Backup

Use this procedure for either a scheduled backup (`mchub-backup-*.sqlite`) or a pre-migration rollback snapshot (`pre-migration-v<from>-to-v<to>-*.sqlite`). Prefix `cp`/`rm`/`chmod` commands with `sudo` when restoring under `/var/lib/mchub` on `systemd` installs.

1. **Stop the McHub server** cleanly so no writes are in flight:
   ```bash
   # systemd:
   sudo systemctl stop mchub
   # or Docker Compose:
   docker compose stop mchub
   ```
2. **Copy the current database aside** and remove WAL/SHM sidecar files:
   ```bash
   DATA_DIR=/var/lib/mchub  # or your Docker volume mount / ./data
   sudo cp "$DATA_DIR/mchub.sqlite" "$DATA_DIR/mchub.sqlite.pre-restore"
   sudo rm -f "$DATA_DIR/mchub.sqlite-wal" "$DATA_DIR/mchub.sqlite-shm"
   ```
3. **Replace `mchub.sqlite` with the chosen snapshot** (for a rollback that needs one, see [Upgrading](#upgrading) for which `pre-migration-v<from>-to-v<to>-*.sqlite` file to pick, and revert to the older binary/image) and preserve `0600` permissions:
   ```bash
   sudo cp "$DATA_DIR/backups/mchub-backup-YYYYMMDD-HHMMSS-xxxxxx.sqlite" "$DATA_DIR/mchub.sqlite"
   # Or for an upgrade rollback:
   # sudo cp "$DATA_DIR/backups/pre-migration-v<from>-to-v<to>-YYYYMMDD-HHMMSS-xxxxxx.sqlite" "$DATA_DIR/mchub.sqlite"
   sudo chmod 0600 "$DATA_DIR/mchub.sqlite"
   # On systemd, ensure ownership matches the service user:
   sudo chown mchub:mchub "$DATA_DIR/mchub.sqlite"
   ```
   If you use a passphrase and McHub then refuses to start because `passphrase.salt` doesn't match the database, move `passphrase.salt` away. McHub restores the right one from the database.
4. **Start McHub** and confirm `/api/hub/ready` returns `200`:
   ```bash
   sudo systemctl start mchub
   # or: docker compose start mchub
   curl -fsS http://127.0.0.1:8080/api/hub/ready
   ```

---

## Upgrading

SQLite schema changes are versioned with `PRAGMA user_version` and apply automatically on startup inside a transaction. To see the current numbers:

- **Your install:** `mchub-server build-info` prints `db_schema_version` (the schema this version uses) and `db_min_reader_version` (the oldest schema a McHub version may use and still open that database). Run `/opt/mchub/current/mchub-server build-info` on `systemd`, or `docker compose exec mchub /app/mchub-server build-info` with Docker Compose.
- **The code:** `LATEST_SCHEMA_VERSION` and `MIN_READER_SCHEMA_VERSION` in [`crates/mchub-server/src/db.rs`](../crates/mchub-server/src/db.rs), with a comment on what each version added.
- **A release:** its entry in [`CHANGELOG.md`](../CHANGELOG.md).

What happens on an upgrade or a downgrade:

- **Automatic pre-migration backup:** Before migrating an existing database, McHub writes a consistent `VACUUM INTO` snapshot to `$MCHUB_DATA_DIR/backups/pre-migration-v<from>-to-v<to>-<YYYYMMDD-HHMMSS>-<id>.sqlite` (`0600`).
- **Going back without a restore:** Since `v0.1.8`, an older McHub opens a newer database if its own schema version is at least the minimum reader version recorded in that database. Migrations that only add things leave that minimum alone, so most rollbacks need no restore. The database stays on the newer schema and the older version ignores what it doesn't know; `CHANGELOG.md` lists any side effects.
- **Downgrade refusal:** Otherwise `mchub-server` refuses to start rather than corrupt data. `v0.1.7` and older refuse every newer database. To go back that far, pick a `pre-migration-v<from>-to-v<to>-*.sqlite` snapshot whose `<from>` is no higher than the older version's schema, and restore it with [Restoring a SQLite Backup](#restoring-a-sqlite-backup) before starting the older release. Anything saved after that snapshot is lost.

Upgrade steps:

1. Review [`CHANGELOG.md`](../CHANGELOG.md) for any breaking configuration or deployment changes.
2. *(Optional)* Trigger an on-demand SQLite backup from **Admin Operations → Backups** (McHub also takes an automatic pre-migration snapshot whenever a schema migration runs).
3. Update **both** `mchub-server` and `./dist/` together so the frontend matches the server API contract:
   - **Admin Operations → Updates (in-app):** Check the **Update readiness** checklist (`GET /api/hub/admin/updates/readiness`) and **Minisign signature** badge. Trigger one-click apply on `systemd` release-slot installs or `container` installs with `MCHUB_UPDATE_CONTAINER_HOOK_URL` (with optional step-up password confirmation); container installs also show a copyable rollback `docker pull` command.
   - **Docker Compose:** Pull or rebuild and recreate the container (`docker compose pull && docker compose up -d`, or `docker compose up -d --build`). Your `/data` volume is preserved automatically.
   - **`systemd` from the command line:** Run `sudo /opt/mchub/current/mchub-server release apply --channel stable` (or `nightly`). It verifies the download, takes a snapshot, switches `/opt/mchub/current`, restarts `mchub`, and switches back if the new version isn't ready.
   - **`systemd` with your own build:** Stop `mchub`, replace `mchub-server` and `dist` inside `/opt/mchub/current/`, and start `mchub`. Replacing the copies directly under `/opt/mchub` does nothing, because the unit doesn't run them.
4. Verify `GET /api/hub/ready` returns `200` and inspect logs (`journalctl -u mchub -n 50` or `docker compose logs --tail 50 mchub`).

To go back to an older version:

- **`systemd`:** Use **Rollback** in **Admin Operations → Updates**, or run `sudo /opt/mchub/current/mchub-server release rollback` for the previous version. Your current data stays, unless the older version can't open it or you add `--restore-snapshot`; then McHub restores the snapshot taken before that update. For any other version, run `release apply --tag <tag>`. If that version can't open the database, it stops and changes nothing until you add `--allow-schema-restore`, which restores a recent snapshot that version can open. Anything saved after that snapshot is lost.
- **Docker:** Start the older image tag. If it refuses the database, restore a snapshot first as described above.

### Release Signature Verification (Minisign)

Official McHub releases from `>= 0.1.9-0` onward ship a detached classic Minisign v1 signature (`sha256sums.txt.minisig`, capped at `4 KiB`) over the exact raw bytes of `sha256sums.txt`. Signatures are created in GitHub Actions with `minisign 0.12` and a trusted comment binding `tag` and `channel` (`mchub release tag=... channel=...`).

| Slot | Key ID | Public Key |
| :--- | :--- | :--- |
| Slot 1 (Production) | `9CFA27F557C005AA` | `RWSqBcBX9Sf6nFKNRkWKNes3zZc0W15Lk48DEgkgoy+1lNo6x639EIjt` |
| Slot 2 | — | Reserved for future key rotation |

- **Upgrade transition:** `v0.1.8` binaries ignore `.minisig` assets (`UPDATER_PROTOCOL_VERSION = 1`). Under `MCHUB_UPDATE_SIGNATURE=auto`, official-repo releases `>= 0.1.9-0` (including `0.1.9-nightly.*`) must carry a valid signature matching a trusted key and trusted comment, while legacy `< 0.1.9-0` releases remain SHA-256 verified. Optional GitHub build provenance verification (`MCHUB_UPDATE_REQUIRE_PROVENANCE=true`) is available as an additional layer.

---

## Security Architecture Notes

### Fail-Closed Auth & Demo Mode Guard
- **Fail closed:** When `MCHUB_DEMO_MODE=false` (default) and `JELLYFIN_URL` is unset or unreachable, sign-in fails closed (`503`/`502`).
- **Demo Mode guard:** `MCHUB_DEMO_MODE=true` refuses to start on any non-loopback `MCHUB_BIND` unless `MCHUB_DEMO_ALLOW_PUBLIC=true` is explicitly set.

### Credential Encryption & File Permissions
- **Encrypted upstream tokens:** Plaintext passwords are used strictly in memory during sign-in and discarded immediately. Jellyfin tokens, Seerr cookies and the YouTube account's cookies are encrypted at rest with AES-256-GCM (random 96-bit nonce per write) using a 64-hex key, an Argon2id passphrase (`>= 32` chars + persisted `$MCHUB_DATA_DIR/passphrase.salt`; legacy HKDF-SHA256 and SHA-256 ciphertexts still decrypt on read), or auto-generated `$MCHUB_DATA_DIR/master.key`.
- **Strict Unix permissions:** `$MCHUB_DATA_DIR`, `backups/`, and `uploads/issues/` are tightened to `0700`; `mchub.sqlite` (`-wal`/`-shm`), `master.key`, `passphrase.salt`, backups, and screenshots are tightened to `0600`.

### Trusted Proxies, CSRF/CSWSH & Strict CSP
- **Trusted-proxy CIDR handling:** When `MCHUB_TRUST_PROXY=true`, McHub honors `X-Forwarded-*`, `X-Real-IP`, and `Forwarded` headers only from direct peers matching `MCHUB_TRUSTED_PROXIES` (default `127.0.0.0/8,::1/128`), strips them from untrusted peers, and walks `X-Forwarded-For` right-to-left to select the right-most untrusted client hop.
- **CSRF & CSWSH protection:** State-changing `/api/hub/*` routes and `/api/hub/ws` upgrades validate `Origin`/`Referer` against `MCHUB_PUBLIC_URL` and request `Host` (plus `X-Forwarded-Host` from trusted proxies).
- **Strict CSP:** Every route serves `style-src 'self'`, `script-src 'self' 'wasm-unsafe-eval'`, `frame-src 'none'`, `frame-ancestors 'none'`, `X-Frame-Options: DENY`, `img-src 'self' data: blob:`, and origin-scoped `connect-src 'self' ws(s)://<public_origin>` (no bare `ws:`/`wss:` wildcards and zero `'unsafe-inline'` exceptions).

### Session Revalidation, Revocation & Upstream Isolation
- **Periodic Jellyfin revalidation:** Active sessions are revalidated against Jellyfin `/Users/Me` every 15 minutes (on `/api/hub/auth/me`, `/api/hub/auth/sessions*`, WebSocket upgrades, and `/api/hub/admin/*`), revoking disabled/expired accounts and syncing admin role changes. Operations using `JELLYFIN_API_KEY` force a fresh caller token revalidation first so a revoked user or demoted admin can never be masked by the service key.
- **Self-service session management:** Users can inspect active sessions (device label, throttled last-seen time, and `/24` or `/48` truncated IP prefix — never raw tokens) and revoke individual sessions or sign out all other devices under **Account → Signed-in sessions** (`GET /api/hub/auth/sessions`, `DELETE /api/hub/auth/sessions/:id`, `POST /api/hub/auth/sessions/revoke-others`). Revoked sessions lose WebSockets immediately (close code `4001`) and receive `401 Unauthorized` on their next request.
- **Per-user token isolation:** Native Library, Play on TV, Live TV EPG Guide, and Remote Subtitle endpoints authenticate upstream strictly with the caller's own Jellyfin token (never `JELLYFIN_API_KEY`) so Jellyfin parental controls, library permissions, and subtitle policies are enforced upstream.
- **Zero-iframe Native Requests & TMDB proxy:** `/requests` renders natively in Leptos WASM over same-origin `/api/hub/requests/*` and `/api/hub/seerr/*` endpoints with zero iframes or third-party scripts. McHub's session cookie is never forwarded upstream, each user's Seerr `connect.sid` jar (including rotated cookies and `XSRF-TOKEN`) is encrypted per session in SQLite, upstream Seerr URLs are never leaked in errors, and TMDB artwork is served through an allowlisted, magic-byte-verified raster-only proxy (`GET /api/hub/requests/image/{size}/{file}`, `4 MiB` cap, `CORP: same-origin`, `nosniff`, SVG rejected).

### Multi-Bucket Rate Limiting & Moderation
- **Auth & webhook rate limits:** Login, Seerr connect, and Quick Connect enforce three independent sliding-window buckets (per IP, per IP+account, and per account across IPs) with per-IP distinct-account caps and fail-closed eviction protection. Inbound webhooks enforce per-IP request and auth-failure limits; chat send/edit, message reporting (`POST /api/hub/chat/messages/:id/report`), issue creation, reporter severity changes, and screenshot uploads enforce per-user limits.
- **Timeouts, bans & audited moderation:** Active timeouts (`ensure_not_muted`) block chat messages, thread replies, edits, reactions, issue creation, issue comments, and screenshot uploads. Admins can review/resolve reported messages (`GET /api/hub/admin/reports`, `POST /api/hub/admin/reports/:id/resolve`), suspend/unban accounts (`GET`/`POST /api/hub/admin/bans`, `DELETE /api/hub/admin/bans/:user_id`, immediately revoking all sessions and closing WebSockets with `4001`), and bulk-purge a user's messages (`POST /api/hub/admin/users/:id/purge-messages`), with every action audited.

To report a security issue privately, see [`SECURITY.md`](../SECURITY.md).
