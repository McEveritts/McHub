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
- Deployment topology (direct, behind Caddy/Nginx, Docker, systemd) and relevant non-secret configuration flags (for example `MCHUB_TRUST_PROXY`, `MCHUB_DEMO_MODE`, upstream Jellyfin/Jellyseerr versions)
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
- Reverse proxy isolation, path canonicalization, SSRF, header smuggling, and CSP enforcement (`/seerr-proxy/*`, `/api/hub/*`, WebSockets)
- CSRF / CSWSH protections and rate-limiting bypasses
- Inbound webhook authentication and screenshot upload sanitization
- XSS or unsafe DOM injection in the WebAssembly frontend (`crates/mchub-web`, `public/`)

### Out of scope

- Findings that rely on `MCHUB_DEMO_MODE=true` (demo mode ships intentionally public mock accounts for local development and must not be exposed on untrusted networks)
- Spoofing `X-Forwarded-*` / `X-Real-IP` headers when an operator sets `MCHUB_TRUST_PROXY=true` while exposing the McHub port directly without a trusted reverse proxy
- Vulnerabilities solely inside upstream Jellyfin, Jellyseerr / Seerr, Sonarr, or Radarr (please report those directly to their respective projects)
- Denial-of-service findings requiring volumetric flooding without an amplification vector
- Social engineering, phishing, or missing best-practice headers that have no demonstrable exploit impact

## Hardening Guidance for Operators

- Keep `MCHUB_BIND=127.0.0.1:8080` and terminate TLS at a reverse proxy (see `deploy/Caddyfile.example` and `deploy/nginx.conf.example`).
- Enable `MCHUB_TRUST_PROXY=true` **only** when McHub is reachable exclusively through your own reverse proxy that overwrites forwarding headers.
- Keep `MCHUB_DEMO_MODE=false` in production.
- Use a high-entropy 64-character hex `MCHUB_SESSION_SECRET` (`openssl rand -hex 32`) or let McHub generate `$MCHUB_DATA_DIR/master.key` (`0600`), and keep `$MCHUB_DATA_DIR` readable only by the McHub service user.
