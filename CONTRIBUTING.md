# Contributing to McHub

Thanks for your interest in contributing to **McHub**! This guide covers the local toolchain, development workflow, required checks, and the AetherFlow UI v2 design contract.

## Code of Conduct

All contributors and participants are expected to uphold our [Code of Conduct](CODE_OF_CONDUCT.md).

## Toolchain & Prerequisites

McHub is a Rust workspace with a native Axum server (`mchub-server`), shared models (`mchub-models`), and a Leptos 0.8 WebAssembly SPA (`mchub-web`).

Install the following tools:

1. **Rust stable** via [rustup](https://rustup.rs/) with `rustfmt` and `clippy`:
   ```bash
   rustup toolchain install stable --component rustfmt,clippy
   ```
2. **WebAssembly target**:
   ```bash
   rustup target add wasm32-unknown-unknown
   ```
3. **Trunk** (WASM bundler for `mchub-web`):
   ```bash
   cargo install --locked trunk
   # or download a prebuilt binary from https://github.com/trunk-rs/trunk/releases
   ```
4. **Python 3** (used by Trunk's post-build hook [`scripts/finalize_dist.py`](scripts/finalize_dist.py) to externalize inline boot scripts for strict CSP compliance).

## Local Development Loop

### Quickest Start (Demo Mode — No Jellyfin Required)

```bash
./scripts/dev.sh --demo
```

This builds `./dist` if missing and launches `mchub-server` at `http://127.0.0.1:8080`. Demo Mode ships a deterministic mock Jellyfin catalog, embedded sample playback clips, Live TV EPG fixtures, a stateful Native Requests store at `/requests`, seeded chat channels, and sample Help & Fixes reports.

Demo accounts:
- **Members:** `alex` / `demo` (`Alex Rivera`), `sam` / `demo` (`Sam Chen`)
- **Admin:** `admin` / `admin` (`Taylor (Admin)`)

### Full Release Build

```bash
./scripts/build.sh
```

Runs `trunk build --release` (producing `./dist/`) and `cargo build --release -p mchub-server` (producing `./target/release/mchub-server`).

If you have not changed the web app, `python3 scripts/web_dist.py` puts the bundle that CI built into `dist/` in seconds. It needs `glab`, logged in to GitLab, and builds when CI has none.

### Iterating on Frontend Code

When editing `crates/mchub-web/` or `styles/mchub.css`, use either:

- **One-off release rebuild:**
  ```bash
  trunk build --release
  ```
- **Live-reload dev server:** Run `mchub-server` on `127.0.0.1:8080` in one terminal and `trunk serve` in another (`Trunk.toml` serves on `127.0.0.1:1420` and proxies `/api/` to `http://127.0.0.1:8080`). It uses the quick profile from [`docs/BUILDING.md`](docs/BUILDING.md), so don't judge speed or size by it:
  ```bash
  trunk serve
  ```

## Required Checks Before Opening a Pull Request

CI runs all of the checks below. Please run them locally before pushing:

```bash
# 1. Formatting
cargo fmt --all -- --check

# 2. Lints (warnings are denied)
cargo clippy --all-targets -- -D warnings

# 3. Shared models + server unit & integration tests, and the AetherFlow UI v2 design contract
cargo test

# 4. Web app: unit tests, and lints for WebAssembly (`cargo test` and Clippy above leave it out)
cargo test -p mchub-web --lib
cargo clippy -p mchub-web --target wasm32-unknown-unknown --all-targets -- -D warnings

# 5. Release bundle and its size limit (needs `brotli` installed)
trunk build --release
python3 scripts/check_wasm_size.py
```

`scripts/gate.py` runs all of these and the other checks of CI with one command. It shows the first failure at once and does not repeat what has passed on the same files.

To run only what your change needs, use `scripts/lean.py changed`. It also works in front of a single command, such as `scripts/lean.py cargo test -p mchub-server`: the build then waits its turn when others already fill the machine. [`docs/BUILDING.md`](docs/BUILDING.md) explains it.

The size limits are in [`scripts/wasm-size-limits.json`](scripts/wasm-size-limits.json). If your change makes the web app bigger on purpose, raise them in the same pull request and say what the extra size is for.

CI also runs a short browser suite against a demo-mode server. It needs Node.js; [`e2e/README.md`](e2e/README.md) explains how to run it, how to check something once, and how to take pictures.

To run these checks on another machine, see [`docs/BUILD_CAPACITY.md`](docs/BUILD_CAPACITY.md).

## AetherFlow UI v2 Design Contract

McHub's UI follows **AetherFlow UI v2 ("Softened A")**. Key visual, accessibility, and security invariants are mechanically enforced by [`crates/mchub-web/tests/design_contract.rs`](crates/mchub-web/tests/design_contract.rs).

> [!TIP]
> Run `cargo test -p mchub-design` after any CSS, template, or static-asset edit to verify compliance in seconds.

### CSS & Theme Rules

| Rule | Requirement |
| :--- | :--- |
| **Dark/light parity** | Every `--af-*` custom property in `:root` must have an exact 1:1 counterpart in `html[data-theme="light"]`. Never use `.light` selectors. |
| **Flat surfaces** | `styles/mchub.css` forbids `linear-gradient(`, `radial-gradient(`, `conic-gradient(`, `backdrop-filter`, `text-shadow`, and `drop-shadow(`. |
| **Overlay-only shadows** | `box-shadow` may only be `none` or `var(--af-v2-shadow-popover)`. |
| **Radius scale** | `border-radius` values must come strictly from `0`, `0px`, `4px`, `6px`, `8px`, `12px`, `50%`, or `--af-radius-{sm,md,lg,control}`. |
| **Typography** | Maximum `font-weight` is `600` (no `700` or `bold`); minimum `font-size` is `12px`; no `display: ... !important`. |
| **Overflow & resets** | Use `overflow-x: clip` (never `overflow-x: hidden`) on `html`/`body` so sticky headers keep working. Preserve `dl, dd { margin: 0; }` and `100dvh`. |
| **Comfort & foldables** | Preserve `--af-ts-base` / `data-text-size="large"` scaling and dual-screen foldable queries (`horizontal-viewport-segments: 2`, `vertical-viewport-segments: 2`). |

### Rust Templates & Strict CSP

- Never write inline `style="..."` attributes in `crates/mchub-web/src/**/*.rs`; use CSS classes in `styles/mchub.css` or single-property Leptos `style:...=` bindings.
- Never introduce `<iframe>` elements or `inner_html` in Rust templates.

### Self-Hosted Assets & PWA Integrity

Keep these self-hosted assets intact:
- Inter variable fonts (`public/fonts/Inter-latin.woff2`, `public/fonts/Inter-latin-ext.woff2`)
- Third-party license files (`public/fonts/LICENSE-Inter.txt`, `public/LICENSE-Lucide.txt`)
- Service worker, PWA manifest, and icons (`public/sw.js`, `public/pwa-register.js`, `public/manifest.webmanifest`, `public/apple-touch-icon.png`, `public/icons/*.png`)

## Pull Request Guidelines

- Keep PRs focused on a single feature, fix, or refactor.
- Update [`ARCHITECTURE.md`](ARCHITECTURE.md) if you add or change HTTP/WebSocket routes or workspace module boundaries.
- Update [`.env.example`](.env.example), [`README.md`](README.md), and [`docs/OPERATIONS.md`](docs/OPERATIONS.md) if you add, rename, or change environment variables.
- Add or update tests under [`crates/mchub-server/tests/`](crates/mchub-server/tests) (`integration.rs`, `security_hardening.rs`, `reliability.rs`), crate unit tests, or [`crates/mchub-web/tests/design_contract.rs`](crates/mchub-web/tests/design_contract.rs).
- Never commit `.env` files, real hostnames, tokens, API keys, or personal information.

## Reporting Security Issues

> [!CAUTION]
> Do **not** open a public issue or pull request for security vulnerabilities. Follow [`SECURITY.md`](SECURITY.md) to report them privately via GitHub Security Advisories.
