# Security Policy

## Supported Versions

Security fixes are backported to the current minor release line. Older releases do not receive security patches.

| Version | Supported |
| :--- | :--- |
| `0.2.x` | Yes |
| `< 0.2.0` | No |

## Reporting a Vulnerability

> [!CAUTION]
> **Do not report security vulnerabilities through public GitHub issues, pull requests, or discussions.**
> Report vulnerabilities privately through **GitHub Security Advisories** (**Security → Report a vulnerability** in this repository).

Please include as much of the following as you can so we can reproduce and assess the issue quickly:

- Affected version, commit SHA, or container image tag
- Deployment topology (direct, behind Caddy/Nginx, Docker, `systemd`) and relevant non-secret configuration flags (e.g., `MCHUB_TRUST_PROXY`, `MCHUB_TRUSTED_PROXIES`, `MCHUB_DEMO_MODE`, `MCHUB_DEMO_ALLOW_PUBLIC`, upstream Jellyfin/Seerr versions)
- Clear step-by-step reproduction instructions or a minimal proof of concept
- Potential security impact and any suggested remediation

## Response Targets

We handle reports on a best-effort maintainer schedule with the following targets:

- **Initial acknowledgement:** within **3 business days**
- **Triage & severity assessment:** within **7 calendar days**
- **Status updates:** at least every **14 calendar days** while a fix is in progress
- **Coordinated disclosure:** once a patch is released (or after an agreed embargo window), we publish a GitHub Security Advisory crediting the reporter unless anonymity is requested

## Scope

### In scope

- **Authentication & credential vault:** Session handling and AES-256-GCM Jellyfin/Seerr credential encryption (`crates/mchub-server`).
- **Authorization boundaries:** Admin endpoints, moderation controls, and user-scoped sync, drafts, and notifications.
- **Native player & media proxies:** Opaque playback handles, stream proxies, SyncPlay Watch Together rooms, Play on TV session ownership checks, and per-user Jellyfin token isolation (Library, Live TV EPG Guide, Remote Subtitles).
- **Native Requests & TMDB proxy:** Upstream Seerr session/cookie vaulting and allowlisted raster-only TMDB image proxying (`GET /api/hub/requests/image/*`).
- **CSP, SSRF & header parsing:** Path canonicalization, SSRF defenses, header smuggling, and strict Content Security Policy enforcement (`frame-src 'none'`, `/api/hub/*`, WebSockets).
- **CSRF, CSWSH & rate limits:** Origin validation on mutations/WebSockets and multi-bucket rate-limiting bypasses.
- **Webhooks & uploads:** Inbound webhook authentication and EXIF-stripping screenshot sanitization.
- **Frontend XSS:** Unsafe DOM injection in the WebAssembly SPA (`crates/mchub-web`, `public/`).

### Out of scope

- **Demo Mode (`MCHUB_DEMO_MODE=true`):** Ships intentionally public mock accounts for local development, refuses non-loopback binds unless `MCHUB_DEMO_ALLOW_PUBLIC=true`, and must not be exposed on untrusted networks.
- **Misconfigured proxy trust:** Spoofing `X-Forwarded-*` / `X-Real-IP` / `Forwarded` headers when `MCHUB_TRUST_PROXY=true` uses an overly broad `MCHUB_TRUSTED_PROXIES` range (such as `0.0.0.0/0`) or allows direct client access bypassing the reverse proxy.
- **Upstream services:** Vulnerabilities solely inside Jellyfin, Seerr (or Jellyseerr), Sonarr, or Radarr — report those directly to their respective projects.
- **Volumetric DoS:** Flooding attacks without an amplification vector.
- **Non-exploitable findings:** Social engineering, phishing, or missing best-practice headers without demonstrable exploit impact.

## Hardening Guidance for Operators

- **Reverse proxy & TLS:** Keep `MCHUB_BIND=127.0.0.1:8080` (the default) and terminate TLS at a reverse proxy (see [`deploy/Caddyfile.example`](deploy/Caddyfile.example) and [`deploy/nginx.conf.example`](deploy/nginx.conf.example)).
- **Trusted proxy scope:** Enable `MCHUB_TRUST_PROXY=true` only when McHub is reachable exclusively through your own reverse proxy that overwrites forwarding headers. Keep `MCHUB_TRUSTED_PROXIES` scoped strictly to your proxy IP or bridge CIDR (default `127.0.0.0/8,::1/128`); forwarding headers from untrusted peers are stripped automatically.
- **Production mode:** Keep `MCHUB_DEMO_MODE=false` and `MCHUB_DEMO_ALLOW_PUBLIC=false` in production.
- **Session vault key:** Use a 64-character hex `MCHUB_SESSION_SECRET` (`openssl rand -hex 32`), a passphrase of at least 32 characters (derived via Argon2id with `$MCHUB_DATA_DIR/passphrase.salt` mirrored in SQLite `app_settings`; legacy HKDF-SHA256 and SHA-256 ciphertexts still decrypt on read), or let McHub auto-generate `$MCHUB_DATA_DIR/master.key` (`0600`).
- **Filesystem permissions (Unix):** McHub automatically tightens `$MCHUB_DATA_DIR`, `backups/`, and `uploads/issues/` to `0700`, and `mchub.sqlite` (`-wal`/`-shm`), `master.key`, `passphrase.salt`, backups, and uploaded screenshots to `0600`.
- **Inbound webhook auth:** Authenticate `/api/hub/webhooks/seerr` and `/api/hub/webhooks/just-added` via `X-McHub-Secret`, `X-McHub-Webhook-Secret`, `Authorization: Bearer <secret>`, or HTTP Basic password — never query parameters (`?secret=` is rejected).
- **Automatic session revalidation (built-in):** Keep `JELLYFIN_URL` reliably reachable; McHub revalidates active sessions against Jellyfin `/Users/Me` every 15 minutes (and immediately before any `JELLYFIN_API_KEY` escalation), revoking disabled/expired sessions and syncing administrator role changes automatically.

## Internal Updater Supply-Chain & Hook Security

### Minisign Release Verification

- **Format & key:** Official releases from `>= 0.1.9-0` onward sign `sha256sums.txt` with `minisign 0.12` (classic `.minisig` v1 prehashed Ed25519) in the `release` GitHub Actions environment using compiled-in Slot 1 key `9CFA27F557C005AA`:
  ```text
  RWSqBcBX9Sf6nFKNRkWKNes3zZc0W15Lk48DEgkgoy+1lNo6x639EIjt
  ```
- **Strict verification order:** McHub caps `.minisig` downloads at `4 KiB`, verifies the signature over the exact raw bytes of `sha256sums.txt` before parsing checksums, and requires the signed trusted comment to match the target `tag` and `channel`.
- **Rollout & provenance:** Under the default `MCHUB_UPDATE_SIGNATURE=auto` policy, signature stripping on `>= 0.1.9-0` official releases is blocked. `v0.1.8` binaries ignore `.minisig` (`UPDATER_PROTOCOL_VERSION = 1`), and enforcement begins on updates from `>= 0.1.9-0` onward. Optional GitHub build provenance verification (`MCHUB_UPDATE_REQUIRE_PROVENANCE=true`) is available as an extra layer.

### Container Update Hook Hardening

- **Secret isolation:** `MCHUB_UPDATE_CONTAINER_HOOK_URL` and `MCHUB_UPDATE_CONTAINER_HOOK_TOKEN` are environment-only (never UI-editable), redacted from logs and `Debug` output (the UI exposes `host[:port]` only), and ignored in `managed` mode.
- **Network & SSRF controls:** Outbound hook requests permit HTTP(S) only, forbid redirects, resolve and pin DNS addresses per request, and block cloud IMDS, link-local, multicast, and unspecified ranges (`169.254.0.0/16`, `fe80::/10`, `fd00:ec2::254`, `0.0.0.0/8`, `::`).
- **Timeouts, caps & signing:** Requests time out after `10s`, cap and discard up to `4 KiB` of response body without exposing it to the UI, and sign `generic` hook requests with `X-McHub-Timestamp` and `X-McHub-Signature-256` (HMAC-SHA256 over `"{timestamp}.{body}"`).
