# Security Policy

## Supported Versions

Security fixes are backported to the current minor release line. Older releases do not receive security patches.

| Version | Supported |
| :--- | :--- |
| `0.1.x` | Yes |
| `< 0.1.0` | No |

## Reporting a Vulnerability

**Please do not report security vulnerabilities through public GitHub issues, pull requests, or discussions.**

Instead, report vulnerabilities privately through **GitHub Security Advisories** (the **Security -> Report a vulnerability** button in this repository).

Please include as much of the following as you can so we can reproduce and assess the issue quickly:

- Affected version, commit SHA, or container image tag
- Deployment topology (direct, behind Caddy/Nginx, Docker, systemd) and relevant non-secret configuration flags (for example `MCHUB_TRUST_PROXY`, `MCHUB_TRUSTED_PROXIES`, `MCHUB_DEMO_MODE`, `MCHUB_DEMO_ALLOW_PUBLIC`, upstream Jellyfin/Jellyseerr versions)
- Clear step-by-step reproduction instructions or a minimal proof of concept
- Potential security impact and any suggested remediation

## Response Targets

We handle reports on a best-effort maintainer schedule with the following targets:

- **Initial acknowledgement:** within **3 business days**
- **Triage & severity assessment:** within **7 days**
- **Status updates:** at least every **14 days** while a fix is in progress
- **Coordinated disclosure:** once a patch is released (or after an agreed embargo window), we publish a GitHub Security Advisory crediting the reporter unless anonymity is requested

## Scope

### In scope

- Authentication, session handling, and Jellyfin / Jellyseerr credential vault encryption (`crates/mchub-server`)
- Authorization boundaries (admin endpoints, moderation controls, user-scoped sync/drafts/notifications)
- Native Requests isolation, upstream Seerr session/cookie handling, allowlisted TMDB image proxy (`GET /api/hub/requests/image/*`), SSRF/path canonicalization, header smuggling, and strict CSP enforcement (`frame-src 'none'`, `/api/hub/*`, WebSockets)
- CSRF / CSWSH protections and rate-limiting bypasses
- Inbound webhook authentication and screenshot upload sanitization
- XSS or unsafe DOM injection in the WebAssembly frontend (`crates/mchub-web`, `public/`)

### Out of scope

- Findings that rely on `MCHUB_DEMO_MODE=true` (demo mode ships intentionally public mock accounts for local development, refuses non-loopback binds unless `MCHUB_DEMO_ALLOW_PUBLIC=true` is explicitly set, and must not be exposed on untrusted networks)
- Spoofing `X-Forwarded-*` / `X-Real-IP` / `Forwarded` headers when an operator sets `MCHUB_TRUST_PROXY=true` with an overly broad `MCHUB_TRUSTED_PROXIES` range (for example `0.0.0.0/0`) or allows untrusted clients to bypass the reverse proxy
- Vulnerabilities solely inside upstream Jellyfin, Jellyseerr / Seerr, Sonarr, or Radarr (please report those directly to their respective projects)
- Denial-of-service findings requiring volumetric flooding without an amplification vector
- Social engineering, phishing, or missing best-practice headers that have no demonstrable exploit impact

## Hardening Guidance for Operators

- Keep `MCHUB_BIND=127.0.0.1:8080` (the default) and terminate TLS at a reverse proxy (see `deploy/Caddyfile.example` and `deploy/nginx.conf.example`).
- Enable `MCHUB_TRUST_PROXY=true` **only** when McHub is reachable exclusively through your own reverse proxy that overwrites forwarding headers, and keep `MCHUB_TRUSTED_PROXIES` scoped strictly to your reverse proxy IP or bridge CIDR (default `127.0.0.0/8,::1/128`). Forwarding headers from untrusted peers are stripped automatically.
- Keep `MCHUB_DEMO_MODE=false` and `MCHUB_DEMO_ALLOW_PUBLIC=false` in production.
- Use a high-entropy 64-character hex `MCHUB_SESSION_SECRET` (`openssl rand -hex 32`), a strong passphrase of at least 32 characters (derived via HKDF-SHA256), or let McHub generate `$MCHUB_DATA_DIR/master.key` (`0600`). McHub automatically tightens `$MCHUB_DATA_DIR` (and `backups/`, `uploads/issues/`) to `0700` and `mchub.sqlite` (`-wal`/`-shm`), `master.key`, backups, and uploaded screenshots to `0600` on Unix.
- Authenticate inbound webhooks (`/api/hub/webhooks/seerr`, `/api/hub/webhooks/just-added`) via `X-McHub-Secret`, `X-McHub-Webhook-Secret`, `Authorization: Bearer <secret>`, or HTTP Basic password — never query parameters (`?secret=` is rejected).
- Active sessions are periodically revalidated against Jellyfin `/Users/Me` every 15 minutes (and immediately before any `JELLYFIN_API_KEY` escalation), revoking disabled/expired Jellyfin sessions and syncing administrator role changes automatically.

## Internal Updater Supply-Chain & Hook Security

- **Minisign release verification:** Official McHub releases from `0.1.9-0` onward sign `sha256sums.txt` with `minisign 0.12` (classic `.minisig` v1 prehashed Ed25519 format) using the `release` GitHub Actions environment and compiled-in Slot 1 public key `RWSqBcBX9Sf6nFKNRkWKNes3zZc0W15Lk48DEgkgoy+1lNo6x639EIjt` (Key ID `9CFA27F557C005AA`). McHub caps `.minisig` fetches at 4 KiB, verifies the signature over the exact raw bytes of `sha256sums.txt` before parsing checksums, and checks that the cryptographically signed trusted comment matches the target `tag` and `channel`. Under the default `MCHUB_UPDATE_SIGNATURE=auto` policy, signature stripping on `>= 0.1.9-0` official releases is blocked; `v0.1.8` binaries ignore `.minisig` and enforcement begins on updates from `0.1.9+` onward (`UPDATER_PROTOCOL_VERSION = 1`). Optional GitHub artifact provenance attestation (`MCHUB_UPDATE_REQUIRE_PROVENANCE=true`) remains available as an additional layer.
- **Container update hook hardening:** `MCHUB_UPDATE_CONTAINER_HOOK_URL` and `MCHUB_UPDATE_CONTAINER_HOOK_TOKEN` are environment-only (never UI-editable), redacted in logs and `Debug` output (the UI only displays `host[:port]`), and ignored in `managed` mode. Outbound hook calls forbid non-HTTP(S) schemes and redirects, resolve and pin DNS addresses before connecting, block cloud IMDS and link-local/multicast/unspecified ranges (`169.254.0.0/16`, `fe80::/10`, `fd00:ec2::254`, `0.0.0.0/8`, `::`), time out after 10 seconds, cap and discard up to 4 KiB of response body without exposing it to the UI, and sign `generic` hook requests with `X-McHub-Timestamp` and `X-McHub-Signature-256` (HMAC-SHA256 over `"{timestamp}.{body}"`).
