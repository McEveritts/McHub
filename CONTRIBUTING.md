# Contributing to McHub

Thanks for your interest in contributing to **McHub**! This guide covers the local toolchain, development workflow, required checks, and UI design contract.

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

### Quickest start (Demo Mode — no Jellyfin required)

```bash
./scripts/dev.sh --demo
```

This builds `./dist` if missing and launches `mchub-server` at `http://127.0.0.1:8080` with deterministic mock Jellyfin data, a preview `/seerr-proxy/` page, seeded chat channels, and sample Help & Fixes reports.

Demo accounts:
- Members: `alex` / `demo` (`Alex Rivera`), `sam` / `demo` (`Sam Chen`)
- Administrator: `admin` / `admin` (display name `Taylor (Admin)`)

### Full release build

```bash
./scripts/build.sh
```

This runs `trunk build --release` (producing `./dist/`) and `cargo build --release -p mchub-server` (producing `./target/release/mchub-server`).

### Iterating on frontend code

When editing `crates/mchub-web/` or `styles/mchub.css`, rebuild the bundle with:

```bash
trunk build --release
```

Or run `trunk serve` on `127.0.0.1:1420` (configured in `Trunk.toml` to proxy `/api/` and `/seerr-proxy/` to `http://127.0.0.1:8080`) while running `mchub-server` in another terminal.

## Required Checks Before Opening a Pull Request

CI runs all of the checks below. Please run them locally before pushing:

```bash
# 1. Formatting
cargo fmt --all -- --check

# 2. Lints (warnings are denied)
cargo clippy --all-targets -- -D warnings

# 3. Shared models + server unit & integration tests
cargo test

# 4. AetherFlow UI v2 static design-contract tests
cargo test -p mchub-web --test design_contract

# 5. WebAssembly compilation check
cargo check -p mchub-web --target wasm32-unknown-unknown
```

## AetherFlow UI v2 Design Contract

McHub's UI follows **AetherFlow UI v2 ("Softened A")**, and key visual, accessibility, and security invariants are mechanically enforced by [`crates/mchub-web/tests/design_contract.rs`](crates/mchub-web/tests/design_contract.rs):

- **Exact dark/light token parity**: Every `--af-*` CSS custom property declared in `:root` must have a matching declaration in `html[data-theme="light"]`, and vice versa. Never use `.light` selectors.
- **Flat fill-first surfaces**: `styles/mchub.css` forbids `linear-gradient(`, `radial-gradient(`, `conic-gradient(`, `backdrop-filter`, `text-shadow`, and `drop-shadow(`.
- **Overlay-only shadows**: `box-shadow` may only be `none` or `var(--af-v2-shadow-popover)`.
- **Strict radius scale**: `border-radius` values must come strictly from `0`, `0px`, `4px`, `6px`, `8px`, `12px`, `50%`, or the `--af-radius-{sm,md,lg,control}` tokens.
- **Typography & layout guardrails**:
  - No `font-weight: 700` or `bold` (maximum weight is `600`).
  - No sub-`12px` font sizes.
  - No `display: ... !important`.
  - No `overflow-x: hidden` on `html` or `body` (use `overflow-x: clip` so sticky headers keep working).
  - Preserve the `dl, dd { margin: 0; }` reset, `100dvh`, `--af-ts-base` / `data-text-size="large"` comfort text scaling, and dual-screen foldable media queries (`horizontal-viewport-segments: 2`, `vertical-viewport-segments: 2`).
- **Strict CSP in Rust templates**: Never write inline `style="..."` attributes in `crates/mchub-web/src/**/*.rs`. Use CSS classes in `styles/mchub.css` or single-property Leptos `style:...=` bindings.
- **Self-hosted assets & PWA integrity**: Keep the self-hosted `Inter` variable fonts, third-party license files (`public/fonts/LICENSE-Inter.txt`, `public/LICENSE-Lucide.txt`), `public/seerr-bridge.js`, `public/sw.js`, `public/pwa-register.js`, `public/manifest.webmanifest`, and PNG icons intact.

## Pull Request Guidelines

- Keep PRs focused on a single feature, fix, or refactor.
- Update [`ARCHITECTURE.md`](ARCHITECTURE.md) if you add or change HTTP/WebSocket routes or workspace module boundaries.
- Update [`.env.example`](.env.example) and [`README.md`](README.md) if you add, rename, or change environment variables.
- Add or update tests in `crates/mchub-server/tests/` (`integration.rs`, `security_hardening.rs`, `reliability.rs`), crate unit tests, or `crates/mchub-web/tests/design_contract.rs`.
- Never commit `.env` files, real hostnames, tokens, API keys, or personal information.

## Reporting Security Issues

Do **not** open a public issue or pull request for security vulnerabilities. Follow [SECURITY.md](SECURITY.md) to report them privately via GitHub Security Advisories.
