# AetherFlow Marketplace Listing (Draft)

> **Status:** Draft metadata pending the finalized AetherFlow Marketplace schema specification.

This directory contains [`listing.json`](listing.json), a generic draft manifest capturing McHub's container image metadata, exposed ports, persistent volume requirements, healthcheck endpoint, resource estimates, environment variables, and screenshot slots.

## Before Final Submission

1. **Conform to final Marketplace schema**: Update `schema_version`, field names, and category taxonomy once the AetherFlow Marketplace specification is published, and remove `"draft": true`.
2. **Replace repository & registry placeholders**: Substitute `OWNER` in `repository`, `documentation_url`, and `container.image` with the final public GitHub organization/account and released version tag.
3. **Add real screenshots**: Capture desktop (dark + light), mobile, and foldable screenshots under `docs/screenshots/`, verify aspect ratios/resolutions required by the Marketplace, and remove `"status": "placeholder"`.
4. **Confirm probe mapping**: `listing.json` uses `/api/hub/ready` (readiness probe returning `200` when SQLite and `dist/index.html` are healthy, or `503` when degraded) as the primary `healthcheck.path` and `/api/hub/health` as `liveness_path`. Adjust field names if the final Marketplace schema separates `liveness` and `readiness` blocks.
5. **Confirm compose/Helm packaging**: Determine whether AetherFlow Marketplace consumes `listing.json` + a `docker-compose.yml` template directly, or requires a separate installer manifest.
