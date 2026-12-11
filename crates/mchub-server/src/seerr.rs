use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
    body::Body,
    extract::{ConnectInfo, Path, Query, Request, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures::TryStreamExt;
use mchub_models::{SeerrAuthType, SeerrConnectRequest, WsServerEvent};
use serde::Deserialize;
use tracing::{error, warn};
use url::Url;

use crate::{
    auth::{self, AuthUser},
    error::{ApiError, ApiResult},
    state::AppState,
};

const MAX_PROXY_REQ_BYTES: usize = 16 * 1024 * 1024;
const MAX_PROXY_HTML_BYTES: usize = 10 * 1024 * 1024;
const SEERR_EXPIRED_MSG: &str = "Jellyseerr session expired — reconnect to resume.";

const DEMO_SEERR_CSS: &str = r##"@font-face {
  font-family: "AF Inter";
  font-style: normal;
  font-weight: 100 900;
  font-display: swap;
  src: url("/fonts/Inter-latin-ext.woff2") format("woff2");
  unicode-range: U+0100-02BA, U+02BD-02C5, U+02C7-02CC, U+02CE-02D7, U+02DD-02FF,
    U+0304, U+0308, U+0329, U+1D00-1DBF, U+1E00-1E9F, U+1EF2-1EFF, U+2020,
    U+20A0-20AB, U+20AD-20C0, U+2113, U+2C60-2C7F, U+A720-A7FF;
}
@font-face {
  font-family: "AF Inter";
  font-style: normal;
  font-weight: 100 900;
  font-display: swap;
  src: url("/fonts/Inter-latin.woff2") format("woff2");
  unicode-range: U+0000-00FF, U+0131, U+0152-0153, U+02BB-02BC, U+02C6, U+02DA,
    U+02DC, U+0304, U+0308, U+0329, U+2000-206F, U+20AC, U+2122, U+2191, U+2193,
    U+2212, U+2215, U+FEFF, U+FFFD;
}

/* McHub AetherFlow UI v2 tokens, mirrored 1:1 for dark (:root) and light. */
:root {
  color-scheme: dark;
  --af-bg-canvas: #07090e;
  --af-fg-primary: #f1f5f9;
  --af-fg-secondary: #cbd5e1;
  --af-fg-muted: #94a3b8;
  --af-v2-surface-1: #0c1018;
  --af-v2-surface-2: #121826;
  --af-v2-surface-3: #182032;
  --af-v2-surface-sunken: #090c13;
  --af-v2-border-subtle: #161d2b;
  --af-v2-border-default: #1f2839;
  --af-v2-border-strong: #2c3850;
  --af-v2-fg-body: #d5dbe5;
  --af-v2-fg-faint: #78869c;
  --af-v2-accent: #818cf8;
  --af-v2-accent-fg: #c7d2fe;
  --af-v2-accent-soft: rgba(99, 102, 241, 0.14);
  --af-v2-accent-soft-hover: rgba(99, 102, 241, 0.22);
  --af-v2-accent-rule: #818cf8;
  --af-v2-ok-tint: rgba(52, 211, 153, 0.16);
  --af-v2-ok-tint-hover: rgba(52, 211, 153, 0.24);
  --af-v2-ok-fg: #a7f3d0;
  --af-v2-ok-rule: #34d399;
  --af-v2-warn-soft: rgba(251, 191, 36, 0.07);
  --af-v2-warn-rule: #fbbf24;
  --af-v2-sky-soft: rgba(56, 189, 248, 0.10);
  --af-v2-sky-rule: #38bdf8;
  --af-v2-bad-soft: rgba(251, 113, 133, 0.10);
  --af-v2-bad-rule: #fb7185;
  --af-radius-sm: 6px;
  --af-radius-md: 8px;
  --af-font-ui: "AF Inter", ui-sans-serif, system-ui, -apple-system, "Segoe UI", Roboto, sans-serif;
}
html[data-theme="light"] {
  color-scheme: light;
  --af-bg-canvas: #f4f6fa;
  --af-fg-primary: #0f172a;
  --af-fg-secondary: #334155;
  --af-fg-muted: #475569;
  --af-v2-surface-1: #ffffff;
  --af-v2-surface-2: #eef1f6;
  --af-v2-surface-3: #e5e9f1;
  --af-v2-surface-sunken: #f7f8fb;
  --af-v2-border-subtle: #e6eaf1;
  --af-v2-border-default: #dbe1ea;
  --af-v2-border-strong: #c3ccd9;
  --af-v2-fg-body: #1e293b;
  --af-v2-fg-faint: #5b6b82;
  --af-v2-accent: #4f46e5;
  --af-v2-accent-fg: #3730a3;
  --af-v2-accent-soft: rgba(79, 70, 229, 0.09);
  --af-v2-accent-soft-hover: rgba(79, 70, 229, 0.15);
  --af-v2-accent-rule: #4f46e5;
  --af-v2-ok-tint: rgba(5, 150, 105, 0.14);
  --af-v2-ok-tint-hover: rgba(5, 150, 105, 0.22);
  --af-v2-ok-fg: #065f46;
  --af-v2-ok-rule: #059669;
  --af-v2-warn-soft: rgba(245, 158, 11, 0.08);
  --af-v2-warn-rule: #b45309;
  --af-v2-sky-soft: rgba(2, 132, 199, 0.08);
  --af-v2-sky-rule: #0284c7;
  --af-v2-bad-soft: rgba(225, 29, 72, 0.08);
  --af-v2-bad-rule: #be123c;
  --af-radius-sm: 6px;
  --af-radius-md: 8px;
  --af-font-ui: "AF Inter", ui-sans-serif, system-ui, -apple-system, "Segoe UI", Roboto, sans-serif;
}

*, *::before, *::after { box-sizing: border-box; }
html, body {
  margin: 0;
  padding: 0;
  min-height: 100%;
  overflow-x: clip;
  background-color: var(--af-bg-canvas);
  color: var(--af-fg-primary);
  font-family: var(--af-font-ui);
  font-feature-settings: "cv11", "ss01";
  font-size: 14px;
  line-height: 1.5;
  -webkit-font-smoothing: antialiased;
  -moz-osx-font-smoothing: grayscale;
}
h1, h2, h3, p { margin: 0; }
strong, b, h1, h2, h3 { font-weight: 600; }
button, input { font: inherit; color: inherit; }
:focus-visible {
  outline: 2px solid var(--af-v2-accent);
  outline-offset: 2px;
}
.seerr-sr {
  position: absolute;
  width: 1px;
  height: 1px;
  padding: 0;
  margin: -1px;
  overflow: hidden;
  clip: rect(0, 0, 0, 0);
  white-space: nowrap;
  border: 0;
}

.seerr-demo-wrap {
  max-width: 1120px;
  min-height: 100dvh;
  margin: 0 auto;
  padding:
    max(20px, env(safe-area-inset-top))
    max(clamp(16px, 2.5vw, 32px), env(safe-area-inset-right))
    max(48px, env(safe-area-inset-bottom))
    max(clamp(16px, 2.5vw, 32px), env(safe-area-inset-left));
  display: grid;
  align-content: start;
  gap: 20px;
}

/* Flat banner: one leading accent rule, no frame. */
.seerr-demo-banner {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 14px 16px;
  background-color: var(--af-v2-surface-1);
  border: 0;
  border-left: 2px solid var(--af-v2-accent-rule);
  border-radius: 0;
}
html[data-embedded="true"] .seerr-demo-banner {
  padding: 8px 12px;
  gap: 6px;
}
html[data-embedded="true"] .seerr-demo-title,
html[data-embedded="true"] .seerr-demo-user {
  display: none;
}
.seerr-demo-brand { display: grid; gap: 2px; min-width: 0; }
.seerr-demo-title {
  font-size: 18px;
  line-height: 1.3;
  color: var(--af-fg-primary);
}
.seerr-demo-sub { font-size: 13px; color: var(--af-fg-muted); }
.seerr-demo-user {
  display: inline-flex;
  align-items: center;
  gap: 8px;
  min-height: 30px;
  padding: 0 10px;
  background-color: var(--af-v2-surface-2);
  border-radius: var(--af-radius-sm);
  font-size: 13px;
  color: var(--af-fg-secondary);
}
.seerr-demo-user strong { color: var(--af-fg-primary); font-weight: 600; }
.seerr-demo-dot {
  width: 8px;
  height: 8px;
  border-radius: 50%;
  background-color: var(--af-v2-ok-rule);
  flex: none;
}

.seerr-demo-section { display: grid; gap: 12px; }
.seerr-demo-head {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 10px 16px;
}
.seerr-demo-head h2 { font-size: 15px; color: var(--af-fg-primary); }

.seerr-demo-toolbar {
  display: flex;
  flex: 1 1 480px;
  flex-wrap: wrap;
  align-items: center;
  justify-content: flex-end;
  gap: 10px;
  min-width: 0;
}
.seerr-demo-search {
  position: relative;
  display: block;
  flex: 1 1 260px;
  min-width: 0;
}
.seerr-demo-search-icon {
  position: absolute;
  left: 10px;
  top: 50%;
  transform: translateY(-50%);
  width: 16px;
  height: 16px;
  color: var(--af-v2-fg-faint);
  pointer-events: none;
}
.seerr-demo-search input {
  width: 100%;
  min-height: 36px;
  padding: 8px 11px 8px 34px;
  border: 1px solid var(--af-v2-border-strong);
  border-radius: var(--af-radius-sm);
  background-color: var(--af-v2-surface-1);
  color: var(--af-fg-primary);
  font-size: 13px;
  transition: border-color 140ms ease;
}
:where(html[data-theme="light"]) .seerr-demo-search input {
  border-color: var(--af-v2-border-strong);
}
.seerr-demo-search input::placeholder { color: var(--af-v2-fg-faint); }
.seerr-demo-search input:hover { border-color: var(--af-v2-accent); }
.seerr-demo-search input:focus { outline: none; border-color: var(--af-v2-accent); }

.seerr-demo-seg {
  display: inline-flex;
  align-items: center;
  gap: 2px;
  padding: 2px;
  border-radius: var(--af-radius-sm);
  background-color: var(--af-v2-surface-1);
}
html[data-theme="light"] .seerr-demo-seg { background-color: var(--af-v2-surface-2); }
.seerr-demo-seg-btn {
  min-height: 30px;
  padding: 0 10px;
  border: 0;
  border-radius: 4px;
  background-color: transparent;
  color: var(--af-fg-muted);
  font-size: 12px;
  font-weight: 500;
  cursor: pointer;
  transition: background-color 140ms ease, color 140ms ease;
}
.seerr-demo-seg-btn:hover { color: var(--af-fg-primary); }
.seerr-demo-seg-btn[aria-pressed="true"] {
  background-color: var(--af-v2-surface-2);
  color: var(--af-fg-primary);
}
html[data-theme="light"] .seerr-demo-seg-btn[aria-pressed="true"] {
  background-color: var(--af-v2-surface-1);
}

.seerr-demo-grid {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(min(220px, 100%), 1fr));
  gap: 12px;
}
html[data-fold="dual"] .seerr-demo-grid {
  grid-template-columns: repeat(2, minmax(0, 1fr));
}
.seerr-demo-card {
  display: grid;
  grid-template-rows: auto 1fr auto;
  background-color: var(--af-v2-surface-1);
  border: 1px solid var(--af-v2-border-subtle);
  border-radius: var(--af-radius-md);
  overflow: hidden;
}
.seerr-demo-card[hidden], .seerr-demo-empty[hidden] { display: none; }

/* Flat media header band: semantic icon + kind badge + year/rating, no gradients. */
.seerr-demo-band {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  height: 48px;
  padding: 0 14px;
  background-color: var(--af-v2-accent-soft);
  border-bottom: 1px solid var(--af-v2-border-subtle);
  color: var(--af-v2-accent-fg);
  font-size: 12px;
  font-weight: 500;
}
.seerr-demo-band-kind {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  font-weight: 600;
}
.seerr-demo-band-year {
  font-variant-numeric: tabular-nums;
  color: var(--af-fg-secondary);
}
.seerr-demo-band[data-hue="sky"] {
  background-color: var(--af-v2-sky-soft);
  color: var(--af-v2-sky-rule);
}
.seerr-demo-band[data-hue="ok"] {
  background-color: var(--af-v2-ok-tint);
  color: var(--af-v2-ok-fg);
}
.seerr-demo-band[data-hue="warn"] {
  background-color: var(--af-v2-warn-soft);
  color: var(--af-v2-warn-rule);
}
.seerr-demo-band[data-hue="bad"] {
  background-color: var(--af-v2-bad-soft);
  color: var(--af-v2-bad-rule);
}

.seerr-demo-body {
  display: grid;
  align-content: start;
  gap: 6px;
  padding: 12px 14px 4px;
}
.seerr-demo-card-title {
  font-size: 15px;
  line-height: 1.3;
  color: var(--af-fg-primary);
}
.seerr-demo-card-meta {
  font-size: 12px;
  font-variant-numeric: tabular-nums;
  color: var(--af-v2-fg-faint);
}
.seerr-demo-card-overview {
  font-size: 13px;
  line-height: 1.5;
  color: var(--af-v2-fg-body);
  overflow: hidden;
  display: -webkit-box;
  -webkit-line-clamp: 2;
  -webkit-box-orient: vertical;
}
.seerr-demo-card-foot { padding: 10px 14px 14px; }

/* Borderless tonal request toggle: accent at rest, ok once requested. */
.seerr-demo-btn {
  appearance: none;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 100%;
  min-height: 34px;
  padding: 0 12px;
  border: 0;
  border-radius: var(--af-radius-sm);
  background-color: var(--af-v2-accent-soft);
  color: var(--af-v2-accent-fg);
  font-size: 13px;
  font-weight: 500;
  cursor: pointer;
  transition: background-color 140ms ease, color 140ms ease;
}
.seerr-demo-btn:hover { background-color: var(--af-v2-accent-soft-hover); }
.seerr-demo-btn[aria-pressed="true"] {
  background-color: var(--af-v2-ok-tint);
  color: var(--af-v2-ok-fg);
}
.seerr-demo-btn[aria-pressed="true"]:hover { background-color: var(--af-v2-ok-tint-hover); }
.seerr-demo-btn:focus-visible,
.seerr-demo-seg-btn:focus-visible {
  outline: 2px solid var(--af-v2-accent);
  outline-offset: 2px;
}

.seerr-demo-empty {
  padding: 32px 16px;
  text-align: center;
  font-size: 13px;
  color: var(--af-fg-muted);
  background-color: var(--af-v2-surface-1);
  border: 1px solid var(--af-v2-border-subtle);
  border-radius: var(--af-radius-md);
}

html[data-text-size="large"] body { font-size: 16px; }
html[data-text-size="large"] .seerr-demo-sub { font-size: 15px; }
html[data-text-size="large"] .seerr-demo-head h2 { font-size: 17px; }
html[data-text-size="large"] .seerr-demo-card-title { font-size: 17px; }
html[data-text-size="large"] .seerr-demo-card-overview { font-size: 16px; }
html[data-text-size="large"] .seerr-demo-card-meta,
html[data-text-size="large"] .seerr-demo-band,
html[data-text-size="large"] .seerr-demo-seg-btn,
html[data-text-size="large"] .seerr-demo-btn,
html[data-text-size="large"] .seerr-demo-search input { font-size: 14px; }
html[data-text-size="large"] .seerr-demo-btn,
html[data-text-size="large"] .seerr-demo-seg-btn,
html[data-text-size="large"] .seerr-demo-search input { min-height: 44px; }

@media (max-width: 599px) {
  .seerr-demo-wrap {
    padding-top: max(12px, env(safe-area-inset-top));
    gap: 14px;
  }
}
@media (pointer: coarse) {
  .seerr-demo-btn,
  .seerr-demo-seg-btn,
  .seerr-demo-search input { min-height: 48px; }
  #seerr-demo-q { font-size: 16px; }
}
@media (max-width: 520px) {
  .seerr-demo-toolbar { flex-basis: 100%; justify-content: stretch; }
  .seerr-demo-search { flex: 1 1 100%; width: 100%; }
  .seerr-demo-seg {
    width: 100%;
    overflow-x: auto;
    -webkit-overflow-scrolling: touch;
    scrollbar-width: none;
  }
  .seerr-demo-seg::-webkit-scrollbar { display: none; }
  .seerr-demo-seg-btn { flex: 1 0 auto; white-space: nowrap; }
}
@media (prefers-reduced-motion: reduce) {
  *, *::before, *::after { transition-duration: 0.01ms; }
}
"##;

const DEMO_SEERR_JS: &str = r##"(function () {
  "use strict";
  var root = document.documentElement;

  function applyTheme(theme) {
    root.setAttribute("data-theme", theme === "light" ? "light" : "dark");
  }

  function applyFold(fold) {
    if (fold) {
      root.setAttribute("data-fold", fold);
    } else {
      root.removeAttribute("data-fold");
    }
  }

  function applyTextSize(sz) {
    if (sz === "large") {
      root.setAttribute("data-text-size", "large");
    } else {
      root.removeAttribute("data-text-size");
    }
  }

  // Mirror McHub's theme, fold posture & text size live when embedded; fall back to query params standalone.
  var parentRoot = null;
  try {
    if (window.parent && window.parent !== window) {
      parentRoot = window.parent.document.documentElement;
    }
  } catch (_) {
    parentRoot = null;
  }

  if (parentRoot) {
    root.setAttribute("data-embedded", "true");
    try {
      applyTheme(parentRoot.getAttribute("data-theme"));
      applyFold(parentRoot.getAttribute("data-fold"));
      applyTextSize(parentRoot.getAttribute("data-text-size"));
    } catch (_) {}
  } else {
    var match = /[?&]theme=(light|dark)(?:&|$)/.exec(window.location.search);
    if (match) {
      applyTheme(match[1]);
    } else if (window.matchMedia && window.matchMedia("(prefers-color-scheme: light)").matches) {
      applyTheme("light");
    } else {
      applyTheme("dark");
    }
    var szMatch = /[?&]text_size=(large|normal)(?:&|$)/.exec(window.location.search);
    if (szMatch) applyTextSize(szMatch[1]);
  }

  var observer = null;
  if (parentRoot && typeof window.MutationObserver === "function") {
    try {
      observer = new window.MutationObserver(function () {
        try {
          applyTheme(parentRoot.getAttribute("data-theme"));
          applyFold(parentRoot.getAttribute("data-fold"));
          applyTextSize(parentRoot.getAttribute("data-text-size"));
        } catch (_) {}
      });
      observer.observe(parentRoot, { attributes: true, attributeFilter: ["data-theme", "data-fold", "data-text-size"] });
    } catch (_) {
      observer = null;
    }
  }
  window.addEventListener("pagehide", function () {
    if (observer) {
      observer.disconnect();
      observer = null;
    }
  });

  function init() {
    var filter = "all";
    var input = document.getElementById("seerr-demo-q");
    var heading = document.getElementById("seerr-demo-trending");
    var empty = document.getElementById("seerr-demo-empty");
    var reqTab = document.querySelector('[data-filter="requested"]');
    var cards = Array.prototype.slice.call(document.querySelectorAll("[data-demo-card]"));
    var segs = Array.prototype.slice.call(document.querySelectorAll("[data-filter]"));

    function isRequested(card) {
      var btn = card.querySelector("[data-demo-request]");
      return !!btn && btn.getAttribute("aria-pressed") === "true";
    }

    function updateRequestedCount() {
      if (!reqTab) return;
      var count = 0;
      cards.forEach(function (card) {
        if (isRequested(card)) count += 1;
      });
      reqTab.textContent = count > 0 ? "Requested (" + count + ")" : "Requested";
    }

    function applyFilter() {
      var q = input ? input.value.trim().toLowerCase() : "";
      var shown = 0;
      cards.forEach(function (card) {
        var kind = card.getAttribute("data-kind");
        var hay = card.getAttribute("data-search") || "";
        var byKind = filter === "all" || filter === kind || (filter === "requested" && isRequested(card));
        var visible = byKind && (q === "" || hay.indexOf(q) !== -1);
        card.hidden = !visible;
        if (visible) shown += 1;
      });
      if (heading) {
        if (q !== "") {
          heading.textContent = "Search results";
        } else if (filter === "requested") {
          heading.textContent = "Your requests";
        } else if (filter === "movie") {
          heading.textContent = "Movies";
        } else if (filter === "series") {
          heading.textContent = "TV shows";
        } else {
          heading.textContent = "Trending now";
        }
      }
      if (empty) {
        if (filter === "requested" && q === "") {
          empty.textContent = "You haven't requested any titles yet. Select Request on any movie or show to add it here.";
        } else {
          empty.textContent = "No titles match. Try another search or filter.";
        }
        empty.hidden = shown !== 0;
      }
    }

    document.addEventListener("click", function (ev) {
      var target = ev.target;
      if (!target || !target.closest) return;
      var btn = target.closest("[data-demo-request]");
      if (btn) {
        var next = btn.getAttribute("aria-pressed") !== "true";
        btn.setAttribute("aria-pressed", next ? "true" : "false");
        btn.textContent = next ? "\u2713 Requested" : "Request";
        updateRequestedCount();
        // Keep focus stable: only re-filter outside the Requested view.
        if (filter !== "requested") applyFilter();
        return;
      }
      var seg = target.closest("[data-filter]");
      if (seg) {
        filter = seg.getAttribute("data-filter") || "all";
        segs.forEach(function (s) {
          s.setAttribute("aria-pressed", s === seg ? "true" : "false");
        });
        applyFilter();
      }
    });

    if (input) input.addEventListener("input", applyFilter);
    updateRequestedCount();
    applyFilter();
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", init);
  } else {
    init();
  }
})();
"##;

#[derive(Clone)]
pub struct SeerrAuthOutcome {
    pub cookie_header: String,
    pub username: Option<String>,
    pub email: Option<String>,
}

impl std::fmt::Debug for SeerrAuthOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SeerrAuthOutcome")
            .field("cookie_header", &"[REDACTED]")
            .field("username", &self.username)
            .field("email", &self.email)
            .finish()
    }
}

#[derive(Debug, Deserialize)]
struct StatusQuery {
    #[serde(default)]
    verify: bool,
}

/// Authenticate a user against Jellyseerr using Jellyfin credentials.
pub async fn authenticate_with_jellyfin(
    state: &AppState,
    username: &str,
    password: &str,
) -> Result<SeerrAuthOutcome, String> {
    let trimmed_user = username.trim();
    if trimmed_user.is_empty() || password.is_empty() {
        return Err("Username and password are required.".to_string());
    }

    let Some(seerr_base) = state.config.jellyseerr_url.as_deref() else {
        if state.config.demo_mode {
            return Ok(SeerrAuthOutcome {
                cookie_header: "mchub_demo_seerr=1".to_string(),
                username: Some(trimmed_user.to_string()),
                email: Some(format!("{trimmed_user}@hub.example.com")),
            });
        }
        return Err("Jellyseerr URL is not configured.".to_string());
    };

    let endpoint = format!("{seerr_base}/api/v1/auth/jellyfin");
    let payload = serde_json::json!({
        "username": trimmed_user,
        "password": password,
    });
    authenticate_seerr_endpoint(state, &endpoint, payload, Some(trimmed_user), None).await
}

/// Authenticate a user against Jellyseerr using local Jellyseerr email/password credentials.
pub async fn authenticate_local(
    state: &AppState,
    email: &str,
    password: &str,
) -> Result<SeerrAuthOutcome, String> {
    let trimmed_email = email.trim();
    if trimmed_email.is_empty() || password.is_empty() {
        return Err("Email and password are required.".to_string());
    }

    let Some(seerr_base) = state.config.jellyseerr_url.as_deref() else {
        if state.config.demo_mode {
            let local_name = trimmed_email
                .split('@')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(trimmed_email);
            return Ok(SeerrAuthOutcome {
                cookie_header: "mchub_demo_seerr=1".to_string(),
                username: Some(local_name.to_string()),
                email: Some(trimmed_email.to_string()),
            });
        }
        return Err("Jellyseerr URL is not configured.".to_string());
    };

    let endpoint = format!("{seerr_base}/api/v1/auth/local");
    let payload = serde_json::json!({
        "email": trimmed_email,
        "password": password,
    });
    authenticate_seerr_endpoint(state, &endpoint, payload, None, Some(trimmed_email)).await
}

async fn authenticate_seerr_endpoint(
    state: &AppState,
    endpoint: &str,
    payload: serde_json::Value,
    fallback_username: Option<&str>,
    fallback_email: Option<&str>,
) -> Result<SeerrAuthOutcome, String> {
    let resp = state
        .http
        .post(endpoint)
        .json(&payload)
        .send()
        .await
        .map_err(|err| {
            let safe = err.without_url();
            warn!(error = %safe, "Unable to reach Jellyseerr during authentication");
            format!("Unable to reach Jellyseerr: {safe}")
        })?;

    let status = resp.status();
    let set_cookie_values: Vec<String> = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok().map(str::to_string))
        .collect();
    let body_bytes = resp
        .bytes()
        .await
        .map_err(|err| format!("Failed reading Jellyseerr response: {}", err.without_url()))?;

    if !status.is_success() {
        let detail = serde_json::from_slice::<serde_json::Value>(&body_bytes)
            .ok()
            .and_then(|v| {
                v.get("message")
                    .or_else(|| v.get("error"))
                    .and_then(|m| m.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| format!("Jellyseerr returned HTTP {}", status.as_u16()));
        return Err(detail);
    }

    let set_cookie_refs: Vec<&str> = set_cookie_values.iter().map(String::as_str).collect();
    let cookie_header = merge_cookies(None, &set_cookie_refs)
        .ok_or_else(|| "Jellyseerr did not return a session cookie.".to_string())?;

    let json = serde_json::from_slice::<serde_json::Value>(&body_bytes).ok();
    let username = json
        .as_ref()
        .and_then(|v| extract_non_empty_str(v, &["jellyfinUsername", "username", "displayName"]))
        .or_else(|| fallback_username.map(str::to_string));
    let email = json
        .as_ref()
        .and_then(|v| extract_non_empty_str(v, &["email"]))
        .or_else(|| fallback_email.map(str::to_string));

    Ok(SeerrAuthOutcome {
        cookie_header,
        username,
        email,
    })
}

fn extract_non_empty_str(val: &serde_json::Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(s) = val.get(*key).and_then(|v| v.as_str()) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Merge incoming `Set-Cookie` headers into an existing `Cookie` jar string.
/// Updates rotated cookie values, drops empty or `Max-Age=0` cookies, and
/// preserves unaffected existing cookies.
pub fn merge_cookies(existing: Option<&str>, set_cookies: &[&str]) -> Option<String> {
    let mut jar: Vec<(String, String)> = Vec::new();

    if let Some(raw) = existing {
        for part in raw.split(';') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some((name, val)) = trimmed.split_once('=') {
                let name = name.trim();
                let val = val.trim();
                if !name.is_empty() && !val.is_empty() {
                    upsert_cookie(&mut jar, name, val);
                }
            }
        }
    }

    for raw_set_cookie in set_cookies {
        let mut segments = raw_set_cookie.split(';');
        let Some(first) = segments.next() else {
            continue;
        };
        let Some((raw_name, raw_val)) = first.split_once('=') else {
            continue;
        };
        let name = raw_name.trim();
        let val = raw_val.trim();
        if name.is_empty() {
            continue;
        }

        let mut expired = val.is_empty();
        for attr in segments {
            let attr = attr.trim();
            if let Some((k, v)) = attr.split_once('=') {
                let key_lc = k.trim().to_ascii_lowercase();
                let val_trimmed = v.trim();
                if key_lc == "max-age" {
                    if let Ok(secs) = val_trimmed.parse::<i64>() {
                        if secs <= 0 {
                            expired = true;
                        }
                    }
                } else if key_lc == "expires" && val_trimmed.contains("1970") {
                    expired = true;
                }
            }
        }

        if expired {
            jar.retain(|(existing_name, _)| existing_name != name);
        } else {
            upsert_cookie(&mut jar, name, val);
        }
    }

    if jar.is_empty() {
        None
    } else {
        Some(
            jar.into_iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; "),
        )
    }
}

fn upsert_cookie(jar: &mut Vec<(String, String)>, name: &str, val: &str) {
    if let Some(entry) = jar.iter_mut().find(|(k, _)| k == name) {
        entry.1 = val.to_string();
    } else {
        jar.push((name.to_string(), val.to_string()));
    }
}

pub fn api_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/status", get(get_status))
        .route("/connect", post(connect_seerr))
        .route("/disconnect", post(disconnect_seerr))
}

async fn get_status(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Query(query): Query<StatusQuery>,
) -> ApiResult<Response> {
    let mut session = auth.session.clone();

    if query.verify {
        if let (Some(seerr_base), Some(cookies)) = (
            state.config.jellyseerr_url.as_deref(),
            auth.seerr_cookies.as_deref(),
        ) {
            let me_url = format!("{seerr_base}/api/v1/auth/me");
            match state
                .http
                .get(&me_url)
                .header(reqwest::header::COOKIE, cookies)
                .send()
                .await
            {
                Ok(resp) => {
                    let status_code = resp.status();
                    if status_code == StatusCode::UNAUTHORIZED
                        || status_code == StatusCode::FORBIDDEN
                    {
                        state.db.update_session_seerr(
                            &session.token_hash,
                            None,
                            None,
                            None,
                            Some(SEERR_EXPIRED_MSG),
                        )?;
                        session.seerr_cookies_enc = None;
                        session.seerr_username = None;
                        session.seerr_email = None;
                        session.seerr_last_error = Some(SEERR_EXPIRED_MSG.to_string());
                    } else if status_code.is_success() {
                        let set_cookie_values: Vec<String> = resp
                            .headers()
                            .get_all(header::SET_COOKIE)
                            .iter()
                            .filter_map(|v| v.to_str().ok().map(str::to_string))
                            .collect();
                        if !set_cookie_values.is_empty() {
                            let refs: Vec<&str> =
                                set_cookie_values.iter().map(String::as_str).collect();
                            if let Some(merged) = merge_cookies(Some(cookies), &refs) {
                                let enc = state.crypto.encrypt_str(&merged).map_err(|e| {
                                    error!(error = %e, "Failed encrypting refreshed Seerr cookies");
                                    ApiError::Internal("Internal server error".to_string())
                                })?;
                                state.db.update_session_seerr(
                                    &session.token_hash,
                                    Some(&enc),
                                    session.seerr_username.as_deref(),
                                    session.seerr_email.as_deref(),
                                    None,
                                )?;
                                session.seerr_cookies_enc = Some(enc);
                                session.seerr_last_error = None;
                            }
                        }
                    }
                }
                Err(err) => {
                    warn!(error = %err.without_url(), "Failed verifying Jellyseerr session");
                }
            }
        }
    }

    let status = auth::build_seerr_status(&state.config, &session);
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(status)).into_response())
}

async fn connect_seerr(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    auth: AuthUser,
    Json(req): Json<SeerrConnectRequest>,
) -> ApiResult<Response> {
    let peer = remote.0;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, peer)?;

    let username = req.username.trim();
    if username.is_empty() || req.password.is_empty() {
        return Err(ApiError::BadRequest(
            "Username and password are required.".to_string(),
        ));
    }
    if username.chars().count() > 256 || req.password.chars().count() > 512 {
        return Err(ApiError::BadRequest(
            "Credentials exceed maximum allowed length.".to_string(),
        ));
    }

    let ip = auth::client_ip_key(&state.config, &headers, peer);
    let account_key = format!("{}:{}", auth.session.user.id, username.to_ascii_lowercase());
    if let Err(retry_after) = state
        .seerr_connect_limiter
        .check_and_record(&ip, &account_key)
    {
        return Err(ApiError::TooManyRequests(format!(
            "Too many Jellyseerr sign-in attempts. Try again in {retry_after}s."
        )));
    }

    if !state.config.demo_mode && state.config.jellyseerr_url.is_none() {
        return Err(ApiError::ServiceUnavailable(
            "Jellyseerr is not configured on this server.".to_string(),
        ));
    }

    let outcome = match req.auth_type {
        SeerrAuthType::Jellyfin => {
            authenticate_with_jellyfin(&state, username, &req.password).await
        }
        SeerrAuthType::Local => authenticate_local(&state, username, &req.password).await,
    }
    .map_err(ApiError::Unauthorized)?;

    let enc = state
        .crypto
        .encrypt_str(&outcome.cookie_header)
        .map_err(|e| {
            error!(error = %e, "Failed encrypting Jellyseerr cookies");
            ApiError::Internal("Internal server error".to_string())
        })?;

    state.db.update_session_seerr(
        &auth.session.token_hash,
        Some(&enc),
        outcome.username.as_deref(),
        outcome.email.as_deref(),
        None,
    )?;

    let mut updated_session = auth.session.clone();
    updated_session.seerr_cookies_enc = Some(enc);
    updated_session.seerr_username = outcome.username;
    updated_session.seerr_email = outcome.email;
    updated_session.seerr_last_error = None;

    let status = auth::build_seerr_status(&state.config, &updated_session);
    state.chat.send_to_session(
        &auth.session.user.id,
        &auth.session.token_hash,
        WsServerEvent::SeerrStatusUpdated {
            seerr: status.clone(),
        },
    );
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(status)).into_response())
}

async fn disconnect_seerr(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    auth: AuthUser,
) -> ApiResult<Response> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    state
        .db
        .update_session_seerr(&auth.session.token_hash, None, None, None, None)?;

    let mut updated_session = auth.session.clone();
    updated_session.seerr_cookies_enc = None;
    updated_session.seerr_username = None;
    updated_session.seerr_email = None;
    updated_session.seerr_last_error = None;

    let status = auth::build_seerr_status(&state.config, &updated_session);
    state.chat.send_to_session(
        &auth.session.user.id,
        &auth.session.token_hash,
        WsServerEvent::SeerrStatusUpdated {
            seerr: status.clone(),
        },
    );
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(status)).into_response())
}

pub async fn proxy_root(State(state): State<Arc<AppState>>, req: Request) -> Response {
    handle_proxy(state, "", req, false).await
}

pub async fn proxy_subpath(
    State(state): State<Arc<AppState>>,
    Path(path): Path<String>,
    req: Request,
) -> Response {
    let raw_slice = req
        .uri()
        .path()
        .strip_prefix("/seerr-proxy/")
        .unwrap_or(&path)
        .to_string();
    handle_proxy(state, &raw_slice, req, false).await
}

pub async fn root_passthrough(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let raw_path = req.uri().path().to_string();
    handle_proxy(state, &raw_path, req, true).await
}

async fn handle_proxy(
    state: Arc<AppState>,
    raw_path: &str,
    req: Request,
    is_passthrough: bool,
) -> Response {
    let auth = match auth::load_auth_user(&state, req.headers()) {
        Ok(auth) => auth,
        Err(err) => {
            if !is_passthrough && accepts_html(req.method(), req.headers()) {
                return unauthenticated_html_response();
            }
            return err.into_response();
        }
    };

    if !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        let peer = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0);
        if let Err(err) = auth::verify_csrf_origin_for_peer(&state.config, req.headers(), peer) {
            return err.into_response();
        }
    }

    if req.uri().path().contains("//") || (!is_passthrough && raw_path.starts_with('/')) {
        return ApiError::BadRequest("Invalid double slash in proxy path.".to_string())
            .into_response();
    }

    let clean_path = match sanitize_proxy_path(raw_path) {
        Ok(p) => p,
        Err(err) => return err.into_response(),
    };

    if state.config.jellyseerr_url.is_none() {
        if !is_passthrough && state.config.demo_mode {
            return serve_demo_seerr(&auth, &clean_path);
        }
        return ApiError::NotFound("Jellyseerr is not configured.".to_string()).into_response();
    }

    let seerr_base = state
        .config
        .jellyseerr_url
        .as_deref()
        .expect("checked is_some above");

    let target_url = match build_target_url(seerr_base, &clean_path, req.uri().query()) {
        Ok(u) => u,
        Err(err) => return err.into_response(),
    };

    forward_to_seerr(&state, &auth, seerr_base, target_url, req, is_passthrough).await
}

fn accepts_html(method: &Method, headers: &HeaderMap) -> bool {
    *method == Method::GET
        && headers
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|a| a.contains("text/html"))
}

/// Static, script-free 401 notice for the embedded frame. The inline `<style>`
/// is a fixed literal (no interpolation), allowed only on this response.
fn unauthenticated_html_response() -> Response {
    let html = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover">
<title>Sign in required</title>
<style>
:root { color-scheme: dark light; }
html, body { margin: 0; min-height: 100%; overflow-x: clip; background: #07090e; color: #f1f5f9;
  font: 14px/1.5 ui-sans-serif, system-ui, -apple-system, "Segoe UI", Roboto, sans-serif; }
main { min-height: 100dvh; display: flex; align-items: center; justify-content: center;
  padding: max(24px, env(safe-area-inset-top)) max(24px, env(safe-area-inset-right)) max(24px, env(safe-area-inset-bottom)) max(24px, env(safe-area-inset-left));
  box-sizing: border-box; }
section { max-width: 420px; width: 100%; padding: 16px 18px; background: #0c1018; border-left: 2px solid #818cf8; }
h1 { margin: 0 0 4px; font-size: 15px; font-weight: 600; }
p { margin: 0 0 12px; color: #94a3b8; font-size: 13px; }
a { display: inline-flex; align-items: center; min-height: 32px; padding: 0 12px; border-radius: 6px;
  background: rgba(99, 102, 241, 0.14); color: #c7d2fe; font-size: 13px; font-weight: 500; text-decoration: none; }
a:hover { background: rgba(99, 102, 241, 0.22); }
a:focus-visible { outline: 2px solid #818cf8; outline-offset: 2px; }
@media (prefers-color-scheme: light) {
  html, body { background: #f4f6fa; color: #0f172a; }
  section { background: #ffffff; border-left-color: #4f46e5; }
  p { color: #475569; }
  a { background: rgba(79, 70, 229, 0.09); color: #3730a3; }
  a:hover { background: rgba(79, 70, 229, 0.15); }
  a:focus-visible { outline-color: #4f46e5; }
}
</style>
</head>
<body>
<main>
<section>
<h1>Sign in to McHub</h1>
<p>Your McHub session has ended. Sign in again to see movie and show requests.</p>
<a href="/login" target="_top">Sign in</a>
</section>
</main>
</body>
</html>"##;
    let mut resp = (StatusCode::UNAUTHORIZED, html).into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    h.insert(
        header::X_FRAME_OPTIONS,
        HeaderValue::from_static("SAMEORIGIN"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; script-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'; frame-ancestors 'self'",
        ),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn serve_demo_seerr(auth: &AuthUser, clean_path: &str) -> Response {
    if clean_path == "demo.css" {
        let mut resp = (StatusCode::OK, DEMO_SEERR_CSS).into_response();
        let h = resp.headers_mut();
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/css; charset=utf-8"),
        );
        h.insert(
            header::X_FRAME_OPTIONS,
            HeaderValue::from_static("SAMEORIGIN"),
        );
        h.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("frame-ancestors 'self'"),
        );
        h.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        return resp;
    }

    if clean_path == "demo.js" {
        let mut resp = (StatusCode::OK, DEMO_SEERR_JS).into_response();
        let h = resp.headers_mut();
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/javascript; charset=utf-8"),
        );
        h.insert(
            header::X_FRAME_OPTIONS,
            HeaderValue::from_static("SAMEORIGIN"),
        );
        h.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("frame-ancestors 'self'"),
        );
        h.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        return resp;
    }

    let escaped_username = html_escape(&auth.session.user.username);
    let escaped_display = html_escape(&auth.session.user.display_name);

    let html = format!(
        r#"<!doctype html>
<html lang="en" data-theme="dark">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover">
<title>Request preview — McHub</title>
<link rel="stylesheet" href="/seerr-proxy/demo.css">
<script src="/seerr-proxy/demo.js"></script>
</head>
<body>
<main class="seerr-demo-wrap">
  <header class="seerr-demo-banner">
    <div class="seerr-demo-brand">
      <h1 class="seerr-demo-title">Request preview</h1>
      <p class="seerr-demo-sub">Preview mode &mdash; sample catalog; requests aren't sent.</p>
    </div>
    <div class="seerr-demo-user">
      <span class="seerr-demo-dot" aria-hidden="true"></span>
      <span>Signed in as <strong>{escaped_display}</strong> (@{escaped_username})</span>
    </div>
  </header>

  <section class="seerr-demo-section" aria-labelledby="seerr-demo-trending">
    <div class="seerr-demo-head">
      <h2 id="seerr-demo-trending">Trending now</h2>
      <div class="seerr-demo-toolbar">
        <label class="seerr-demo-search">
          <span class="seerr-sr">Search titles</span>
          <svg class="seerr-demo-search-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="11" cy="11" r="8"/><path d="m21 21-4.3-4.3"/></svg>
          <input id="seerr-demo-q" type="search" placeholder="Search titles" autocomplete="off" spellcheck="false">
        </label>
        <div class="seerr-demo-seg" role="group" aria-label="Filter titles">
          <button type="button" class="seerr-demo-seg-btn" data-filter="all" aria-pressed="true">All</button>
          <button type="button" class="seerr-demo-seg-btn" data-filter="movie" aria-pressed="false">Movies</button>
          <button type="button" class="seerr-demo-seg-btn" data-filter="series" aria-pressed="false">TV shows</button>
          <button type="button" class="seerr-demo-seg-btn" data-filter="requested" aria-pressed="false">Requested</button>
        </div>
      </div>
    </div>
    <div class="seerr-demo-grid">
      <article class="seerr-demo-card" data-demo-card data-kind="series" data-search="severance">
        <div class="seerr-demo-band" data-hue="accent">
          <span class="seerr-demo-band-kind"><svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect width="20" height="15" x="2" y="7" rx="2" ry="2"/><polyline points="17 2 12 7 7 2"/></svg>Series</span>
          <span class="seerr-demo-band-year">2022 &middot; TV-MA</span>
        </div>
        <div class="seerr-demo-body">
          <h3 class="seerr-demo-card-title">Severance</h3>
          <p class="seerr-demo-card-meta">Sci-Fi &middot; Drama</p>
          <p class="seerr-demo-card-overview">Office workers split their memories between work and home, until the line starts to blur.</p>
        </div>
        <div class="seerr-demo-card-foot">
          <button type="button" class="seerr-demo-btn" data-demo-request aria-pressed="false" aria-label="Request Severance">Request</button>
        </div>
      </article>
      <article class="seerr-demo-card" data-demo-card data-kind="movie" data-search="dune: part two dune part two">
        <div class="seerr-demo-band" data-hue="warn">
          <span class="seerr-demo-band-kind"><svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect width="18" height="18" x="3" y="3" rx="2"/><path d="M7 3v18"/><path d="M3 7.5h4"/><path d="M3 12h18"/><path d="M3 16.5h4"/><path d="M17 3v18"/><path d="M17 7.5h4"/><path d="M17 16.5h4"/></svg>Movie</span>
          <span class="seerr-demo-band-year">2024 &middot; PG-13</span>
        </div>
        <div class="seerr-demo-body">
          <h3 class="seerr-demo-card-title">Dune: Part Two</h3>
          <p class="seerr-demo-card-meta">Sci-Fi &middot; Adventure</p>
          <p class="seerr-demo-card-overview">Paul Atreides joins the Fremen and faces a choice between love and the fate of the known universe.</p>
        </div>
        <div class="seerr-demo-card-foot">
          <button type="button" class="seerr-demo-btn" data-demo-request aria-pressed="false" aria-label="Request Dune: Part Two">Request</button>
        </div>
      </article>
      <article class="seerr-demo-card" data-demo-card data-kind="series" data-search="the bear">
        <div class="seerr-demo-band" data-hue="bad">
          <span class="seerr-demo-band-kind"><svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect width="20" height="15" x="2" y="7" rx="2" ry="2"/><polyline points="17 2 12 7 7 2"/></svg>Series</span>
          <span class="seerr-demo-band-year">2022 &middot; TV-MA</span>
        </div>
        <div class="seerr-demo-body">
          <h3 class="seerr-demo-card-title">The Bear</h3>
          <p class="seerr-demo-card-meta">Drama &middot; Comedy</p>
          <p class="seerr-demo-card-overview">A fine-dining chef comes home to run his family's struggling Chicago sandwich shop.</p>
        </div>
        <div class="seerr-demo-card-foot">
          <button type="button" class="seerr-demo-btn" data-demo-request aria-pressed="false" aria-label="Request The Bear">Request</button>
        </div>
      </article>
      <article class="seerr-demo-card" data-demo-card data-kind="movie" data-search="arrival">
        <div class="seerr-demo-band" data-hue="sky">
          <span class="seerr-demo-band-kind"><svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect width="18" height="18" x="3" y="3" rx="2"/><path d="M7 3v18"/><path d="M3 7.5h4"/><path d="M3 12h18"/><path d="M3 16.5h4"/><path d="M17 3v18"/><path d="M17 7.5h4"/><path d="M17 16.5h4"/></svg>Movie</span>
          <span class="seerr-demo-band-year">2016 &middot; PG-13</span>
        </div>
        <div class="seerr-demo-body">
          <h3 class="seerr-demo-card-title">Arrival</h3>
          <p class="seerr-demo-card-meta">Sci-Fi &middot; Mystery</p>
          <p class="seerr-demo-card-overview">A linguist races to understand visitors whose language reshapes how she sees time.</p>
        </div>
        <div class="seerr-demo-card-foot">
          <button type="button" class="seerr-demo-btn" data-demo-request aria-pressed="false" aria-label="Request Arrival">Request</button>
        </div>
      </article>
      <article class="seerr-demo-card" data-demo-card data-kind="series" data-search="shōgun shogun">
        <div class="seerr-demo-band" data-hue="ok">
          <span class="seerr-demo-band-kind"><svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect width="20" height="15" x="2" y="7" rx="2" ry="2"/><polyline points="17 2 12 7 7 2"/></svg>Series</span>
          <span class="seerr-demo-band-year">2024 &middot; TV-MA</span>
        </div>
        <div class="seerr-demo-body">
          <h3 class="seerr-demo-card-title">Shōgun</h3>
          <p class="seerr-demo-card-meta">Historical &middot; Drama</p>
          <p class="seerr-demo-card-overview">A shipwrecked English navigator is drawn into a power struggle in feudal Japan.</p>
        </div>
        <div class="seerr-demo-card-foot">
          <button type="button" class="seerr-demo-btn" data-demo-request aria-pressed="false" aria-label="Request Shōgun">Request</button>
        </div>
      </article>
      <article class="seerr-demo-card" data-demo-card data-kind="movie" data-search="past lives">
        <div class="seerr-demo-band" data-hue="accent">
          <span class="seerr-demo-band-kind"><svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect width="18" height="18" x="3" y="3" rx="2"/><path d="M7 3v18"/><path d="M3 7.5h4"/><path d="M3 12h18"/><path d="M3 16.5h4"/><path d="M17 3v18"/><path d="M17 7.5h4"/><path d="M17 16.5h4"/></svg>Movie</span>
          <span class="seerr-demo-band-year">2023 &middot; PG-13</span>
        </div>
        <div class="seerr-demo-body">
          <h3 class="seerr-demo-card-title">Past Lives</h3>
          <p class="seerr-demo-card-meta">Drama &middot; Romance</p>
          <p class="seerr-demo-card-overview">Two childhood friends reconnect across decades and continents for a few fateful days.</p>
        </div>
        <div class="seerr-demo-card-foot">
          <button type="button" class="seerr-demo-btn" data-demo-request aria-pressed="false" aria-label="Request Past Lives">Request</button>
        </div>
      </article>
    </div>
    <p id="seerr-demo-empty" class="seerr-demo-empty" role="status" hidden>No titles match. Try another search or filter.</p>
  </section>
</main>
</body>
</html>"#
    );

    let mut resp = (StatusCode::OK, html).into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    h.insert(
        header::X_FRAME_OPTIONS,
        HeaderValue::from_static("SAMEORIGIN"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; style-src 'self'; script-src 'self'; img-src 'self' data:; font-src 'self'; base-uri 'self'; form-action 'none'; frame-ancestors 'self'",
        ),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Strictly validate and normalize a proxy subpath to prevent path traversal,
/// scheme injection, and host override attacks.
pub fn sanitize_proxy_path(raw: &str) -> ApiResult<String> {
    if raw.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(ApiError::BadRequest(
            "Invalid control characters in proxy path.".to_string(),
        ));
    }
    if raw.contains('\\') {
        return Err(ApiError::BadRequest(
            "Backslashes are not allowed in proxy path.".to_string(),
        ));
    }
    if raw.starts_with("//") {
        return Err(ApiError::BadRequest(
            "Protocol-relative proxy path is not allowed.".to_string(),
        ));
    }

    let decoded = urlencoding::decode(raw)
        .map_err(|_| ApiError::BadRequest("Invalid percent-encoding in proxy path.".to_string()))?;

    if decoded.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) || decoded.contains('\\') {
        return Err(ApiError::BadRequest(
            "Invalid encoded characters in proxy path.".to_string(),
        ));
    }
    if decoded.starts_with("//") {
        return Err(ApiError::BadRequest(
            "Encoded protocol-relative proxy path is not allowed.".to_string(),
        ));
    }

    // Also guard against double-encoded traversal (%252e%252e) or single-dot segments
    if let Ok(decoded_twice) = urlencoding::decode(&decoded) {
        if decoded_twice.contains('\\')
            || decoded_twice.split('/').any(|seg| {
                seg == "."
                    || seg == ".."
                    || seg.eq_ignore_ascii_case("%2e")
                    || seg.eq_ignore_ascii_case("%2e%2e")
            })
        {
            return Err(ApiError::BadRequest(
                "Path traversal is not allowed.".to_string(),
            ));
        }
    }

    let trimmed_raw = raw.trim_start_matches('/');
    let trimmed_decoded = decoded.trim_start_matches('/');

    // Reject if raw started with multiple leading slashes (`//host`)
    if raw.len() - trimmed_raw.len() > 1 || decoded.len() - trimmed_decoded.len() > 1 {
        return Err(ApiError::BadRequest(
            "Leading double slash is not allowed in proxy path.".to_string(),
        ));
    }

    for candidate in [trimmed_raw, trimmed_decoded] {
        let lower = candidate.to_ascii_lowercase();
        if lower.starts_with("http:") || lower.starts_with("https:") {
            return Err(ApiError::BadRequest(
                "Scheme prefixes are not allowed in proxy path.".to_string(),
            ));
        }
        let first_seg = candidate.split('/').next().unwrap_or("");
        if first_seg.contains('@') || first_seg.contains(':') {
            return Err(ApiError::BadRequest(
                "Authority or scheme delimiter is not allowed before first slash.".to_string(),
            ));
        }
        for seg in candidate.split('/') {
            if seg == "." || seg == ".." {
                return Err(ApiError::BadRequest(
                    "Dot segments are not allowed in proxy path.".to_string(),
                ));
            }
        }
    }

    // Verify canonicalization does not escape root.
    let _ = canonicalize_proxy_path(trimmed_raw)?;

    Ok(trimmed_raw.to_string())
}

/// Percent-decodes (up to two passes) and resolves dot segments on a proxy path,
/// rejecting any path that contains control chars, backslashes, or escapes root.
pub fn canonicalize_proxy_path(raw: &str) -> ApiResult<String> {
    let mut current = raw.to_string();
    for _ in 0..2 {
        let decoded = urlencoding::decode(&current)
            .map_err(|_| ApiError::BadRequest("Invalid percent-encoding in proxy path.".into()))?;
        if decoded.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) || decoded.contains('\\') {
            return Err(ApiError::BadRequest(
                "Invalid characters in proxy path.".into(),
            ));
        }
        if decoded.as_ref() == current {
            break;
        }
        current = decoded.into_owned();
    }

    let mut segments: Vec<&str> = Vec::new();
    for seg in current.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if segments.pop().is_none() {
                return Err(ApiError::BadRequest(
                    "Proxy path escapes root prefix.".into(),
                ));
            }
            continue;
        }
        segments.push(seg);
    }

    if segments.is_empty() {
        Ok("/".to_string())
    } else {
        Ok(format!("/{}", segments.join("/")))
    }
}

/// Evaluates whether a proxy path targets Jellyseerr's `/imageproxy` or `/avatarproxy`
/// after full percent-decoding, dot-segment resolution, and ASCII lowercasing.
pub fn is_media_proxy_path(path: &str) -> bool {
    let Ok(canonical) = canonicalize_proxy_path(path) else {
        return true;
    };
    let lc = canonical.to_ascii_lowercase();
    lc == "/imageproxy"
        || lc.starts_with("/imageproxy/")
        || lc == "/avatarproxy"
        || lc.starts_with("/avatarproxy/")
        || lc == "/seerr-proxy/imageproxy"
        || lc.starts_with("/seerr-proxy/imageproxy/")
        || lc == "/seerr-proxy/avatarproxy"
        || lc.starts_with("/seerr-proxy/avatarproxy/")
}

fn build_target_url(seerr_base: &str, clean_path: &str, query: Option<&str>) -> ApiResult<Url> {
    let base_url = Url::parse(seerr_base)
        .map_err(|_| ApiError::Internal("Invalid configured Jellyseerr URL.".to_string()))?;

    let base_with_slash = if seerr_base.ends_with('/') {
        base_url.clone()
    } else {
        let mut s = seerr_base.to_string();
        s.push('/');
        Url::parse(&s)
            .map_err(|_| ApiError::Internal("Invalid configured Jellyseerr URL.".to_string()))?
    };

    let mut target_url = if clean_path.is_empty() {
        base_with_slash.clone()
    } else {
        base_with_slash
            .join(clean_path)
            .map_err(|_| ApiError::BadRequest("Invalid proxy path.".to_string()))?
    };

    target_url.set_query(query);

    if target_url.scheme() != base_url.scheme()
        || target_url.host_str() != base_url.host_str()
        || target_url.port_or_known_default() != base_url.port_or_known_default()
        || !target_url.username().is_empty()
        || target_url.password().is_some()
    {
        return Err(ApiError::BadRequest(
            "Proxy target URL origin mismatch.".to_string(),
        ));
    }

    Ok(target_url)
}

async fn forward_to_seerr(
    state: &AppState,
    auth: &AuthUser,
    seerr_base: &str,
    target_url: Url,
    req: Request,
    is_passthrough: bool,
) -> Response {
    let (parts, body) = req.into_parts();

    let method = match reqwest::Method::from_bytes(parts.method.as_str().as_bytes()) {
        Ok(m) => m,
        Err(_) => {
            return ApiError::BadRequest("Unsupported HTTP method.".to_string()).into_response()
        }
    };

    let req_bytes = match axum::body::to_bytes(body, MAX_PROXY_REQ_BYTES).await {
        Ok(b) => b,
        Err(_) => {
            return ApiError::PayloadTooLarge(
                "Request body exceeds 16 MiB proxy limit.".to_string(),
            )
            .into_response();
        }
    };

    let target_path_raw = target_url.path().to_string();
    let canonical_target_path = match canonicalize_proxy_path(&target_path_raw) {
        Ok(p) => p,
        Err(err) => return err.into_response(),
    };

    let mut builder = state.proxy_http.request(method, target_url);

    for (name, value) in parts.headers.iter() {
        if is_stripped_request_header(name.as_str()) {
            continue;
        }
        if let (Ok(rname), Ok(rval)) = (
            reqwest::header::HeaderName::from_bytes(name.as_str().as_bytes()),
            reqwest::header::HeaderValue::from_bytes(value.as_bytes()),
        ) {
            builder = builder.header(rname, rval);
        }
    }

    if let Some(cookies) = auth.seerr_cookies.as_deref().filter(|s| !s.is_empty()) {
        builder = builder.header(reqwest::header::COOKIE, cookies);
    }

    if !req_bytes.is_empty() {
        builder = builder.body(req_bytes);
    }

    let upstream = match builder.send().await {
        Ok(resp) => resp,
        Err(err) => {
            warn!(error = %err.without_url(), "Jellyseerr upstream proxy error");
            return ApiError::BadGateway("Failed to reach Jellyseerr upstream.".to_string())
                .into_response();
        }
    };

    // Capture and persist any refreshed/rotated Set-Cookie headers back into SQLite.
    let set_cookie_values: Vec<String> = upstream
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok().map(str::to_string))
        .collect();

    if !set_cookie_values.is_empty() {
        let latest_session = match state.db.get_session(&auth.session.token_hash) {
            Ok(Some(sess)) => sess,
            Ok(None) => {
                return ApiError::Unauthorized("Session expired or invalid".into()).into_response();
            }
            Err(err) => return err.into_response(),
        };
        let latest_cookies = latest_session
            .seerr_cookies_enc
            .as_deref()
            .and_then(|enc| state.crypto.decrypt_str(enc).ok())
            .filter(|s| !s.trim().is_empty());

        if !(auth.seerr_cookies.is_some() && latest_cookies.is_none()) {
            let refs: Vec<&str> = set_cookie_values.iter().map(String::as_str).collect();
            let merged = merge_cookies(latest_cookies.as_deref(), &refs);
            let enc_opt = match merged.as_deref() {
                Some(jar) => match state.crypto.encrypt_str(jar) {
                    Ok(enc) => Some(enc),
                    Err(e) => {
                        error!(error = %e, "Failed encrypting rotated Seerr cookies");
                        return ApiError::Internal("Internal server error".to_string())
                            .into_response();
                    }
                },
                None => None,
            };
            let (next_user, next_email) = if enc_opt.is_some() {
                (
                    latest_session.seerr_username.as_deref(),
                    latest_session.seerr_email.as_deref(),
                )
            } else {
                (None, None)
            };
            if let Err(err) = state.db.update_session_seerr(
                &auth.session.token_hash,
                enc_opt.as_deref(),
                next_user,
                next_email,
                None,
            ) {
                return err.into_response();
            }
        }
    }

    let status =
        StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);

    let mut out_headers = HeaderMap::new();
    let mut is_html = false;

    for (name, value) in upstream.headers().iter() {
        let name_lc = name.as_str().to_ascii_lowercase();
        if is_stripped_response_header(&name_lc) {
            continue;
        }
        if name_lc == "location" {
            let Ok(loc_str) = value.to_str() else {
                return ApiError::BadGateway("Invalid upstream redirect header.".to_string())
                    .into_response();
            };
            match rewrite_location(
                loc_str,
                seerr_base,
                state.config.jellyseerr_public_url.as_deref(),
                is_passthrough,
            ) {
                Ok(rewritten) => {
                    if let Ok(hv) = HeaderValue::from_str(&rewritten) {
                        out_headers.insert(header::LOCATION, hv);
                    }
                }
                Err(err) => return err.into_response(),
            }
            continue;
        }
        if name_lc == "content-type" {
            if let Ok(ct) = value.to_str() {
                if ct.to_ascii_lowercase().starts_with("text/html") {
                    is_html = true;
                }
            }
        }
        if let (Ok(hname), Ok(hval)) = (
            HeaderName::from_bytes(name.as_str().as_bytes()),
            HeaderValue::from_bytes(value.as_bytes()),
        ) {
            out_headers.append(hname, hval);
        }
    }

    let is_media_proxy =
        is_media_proxy_path(&canonical_target_path) || is_media_proxy_path(parts.uri.path());
    let is_active_xml = out_headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| {
            ct.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .is_some_and(|mime| {
            matches!(
                mime.as_str(),
                "image/svg+xml" | "application/xhtml+xml" | "text/xml" | "application/xml"
            )
        });
    if is_media_proxy {
        is_html = false;
    }

    out_headers.insert(
        header::X_FRAME_OPTIONS,
        HeaderValue::from_static("SAMEORIGIN"),
    );
    let csp_value = if is_media_proxy || is_active_xml {
        "default-src 'none'; sandbox; frame-ancestors 'self'"
    } else {
        "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; font-src 'self' data:; connect-src 'self'; frame-ancestors 'self'; object-src 'none'; base-uri 'self'; form-action 'self'"
    };
    out_headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(csp_value),
    );

    // Prevent shared/browser caching of authenticated SSR HTML, /api/v1/* JSON, and
    // proxied media while keeping Next.js content-hashed /_next/static/* assets cacheable.
    let canonical_target_lc = canonical_target_path.to_ascii_lowercase();
    let is_immutable_static = canonical_target_lc.starts_with("/_next/static/");
    if !is_immutable_static {
        out_headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
    }

    if is_html {
        if let Some(len) = upstream.content_length() {
            if len as usize > MAX_PROXY_HTML_BYTES {
                return ApiError::PayloadTooLarge(
                    "Upstream HTML document exceeds 10 MiB limit.".to_string(),
                )
                .into_response();
            }
        }

        let mut buf: Vec<u8> = Vec::new();
        let mut stream = upstream.bytes_stream();
        while let Some(chunk) = match stream.try_next().await {
            Ok(c) => c,
            Err(err) => {
                warn!(error = %err.without_url(), "Failed reading upstream HTML stream");
                return ApiError::BadGateway("Failed reading Jellyseerr response.".to_string())
                    .into_response();
            }
        } {
            if buf.len().saturating_add(chunk.len()) > MAX_PROXY_HTML_BYTES {
                return ApiError::PayloadTooLarge(
                    "Upstream HTML document exceeds 10 MiB limit.".to_string(),
                )
                .into_response();
            }
            buf.extend_from_slice(&chunk);
        }

        let html = String::from_utf8_lossy(&buf);
        let rewritten = rewrite_html(&html);
        let bytes = rewritten.into_bytes();

        out_headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        if let Ok(len_val) = HeaderValue::from_str(&bytes.len().to_string()) {
            out_headers.insert(header::CONTENT_LENGTH, len_val);
        }

        let mut resp = Response::new(Body::from(bytes));
        *resp.status_mut() = status;
        *resp.headers_mut() = out_headers;
        resp
    } else {
        let stream = upstream.bytes_stream().map_err(std::io::Error::other);
        let mut resp = Response::new(Body::from_stream(stream));
        *resp.status_mut() = status;
        *resp.headers_mut() = out_headers;
        resp
    }
}

fn is_stripped_request_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "host"
            | "content-length"
            | "cookie"
            | "accept-encoding"
            | "forwarded"
            | "x-forwarded-host"
            | "x-forwarded-for"
            | "x-forwarded-proto"
            | "x-real-ip"
    )
}

fn is_stripped_response_header(name_lc: &str) -> bool {
    matches!(
        name_lc,
        "set-cookie"
            | "x-frame-options"
            | "content-security-policy"
            | "content-security-policy-report-only"
            | "content-encoding"
            | "content-length"
            | "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

fn validate_redirect_path(path_and_query: &str) -> ApiResult<()> {
    let path_only = path_and_query
        .split(['?', '#'])
        .next()
        .unwrap_or(path_and_query);
    if path_only.contains('\\') || path_only.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(ApiError::BadGateway(
            "Blocked unsafe upstream redirect.".to_string(),
        ));
    }

    let mut current = path_only.to_string();
    for _ in 0..2 {
        if current.split('/').any(|seg| seg == "..") {
            return Err(ApiError::BadGateway(
                "Blocked path-traversal upstream redirect.".to_string(),
            ));
        }
        let Ok(decoded) = urlencoding::decode(&current) else {
            return Err(ApiError::BadGateway(
                "Blocked malformed upstream redirect.".to_string(),
            ));
        };
        if decoded.contains('\\') || decoded.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
            return Err(ApiError::BadGateway(
                "Blocked unsafe upstream redirect.".to_string(),
            ));
        }
        if decoded.as_ref() == current {
            break;
        }
        current = decoded.into_owned();
    }
    if current.split('/').any(|seg| seg == "..") {
        return Err(ApiError::BadGateway(
            "Blocked path-traversal upstream redirect.".to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn rewrite_location(
    loc: &str,
    seerr_base: &str,
    seerr_public_url: Option<&str>,
    is_passthrough: bool,
) -> ApiResult<String> {
    let trimmed = loc.trim();
    if trimmed.starts_with('/') && !trimmed.starts_with("//") {
        validate_redirect_path(trimmed)?;
        if trimmed == "/seerr-proxy" || trimmed.starts_with("/seerr-proxy/") {
            return Ok(trimmed.to_string());
        }
        return Ok(format!("/seerr-proxy{trimmed}"));
    }

    if trimmed.starts_with("//") {
        return Err(ApiError::BadGateway(
            "Blocked protocol-relative upstream redirect.".to_string(),
        ));
    }

    if let Ok(parsed) = Url::parse(trimmed) {
        let same_as_base = Url::parse(seerr_base)
            .ok()
            .is_some_and(|b| same_origin(&parsed, &b));
        let same_as_public = seerr_public_url
            .and_then(|u| Url::parse(u).ok())
            .is_some_and(|b| same_origin(&parsed, &b));

        if same_as_base || same_as_public {
            // Validate the raw pre-normalization path so `Url::parse` cannot silently
            // collapse `/%2e%2e/api/hub/...` before traversal checks run.
            if let Some(after_scheme) = trimmed.split_once("://").map(|(_, rest)| rest) {
                if let Some(slash_idx) = after_scheme.find('/') {
                    validate_redirect_path(&after_scheme[slash_idx..])?;
                }
            }
            let mut path_and_query = parsed.path().to_string();
            if let Some(q) = parsed.query() {
                path_and_query.push('?');
                path_and_query.push_str(q);
            }
            if let Some(frag) = parsed.fragment() {
                path_and_query.push('#');
                path_and_query.push_str(frag);
            }
            validate_redirect_path(&path_and_query)?;
            if path_and_query == "/seerr-proxy" || path_and_query.starts_with("/seerr-proxy/") {
                return Ok(path_and_query);
            }
            return Ok(format!("/seerr-proxy{path_and_query}"));
        }

        return Err(ApiError::BadGateway(
            "Blocked external redirect from Jellyseerr upstream.".to_string(),
        ));
    }

    if !is_passthrough && !trimmed.contains(':') {
        validate_redirect_path(trimmed)?;
        return Ok(format!("/seerr-proxy/{}", trimmed.trim_start_matches('/')));
    }

    Err(ApiError::BadGateway(
        "Blocked unsafe upstream redirect.".to_string(),
    ))
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

fn rewrite_html(html: &str) -> String {
    let rewritten_attrs = rewrite_root_relative_attrs(html);
    inject_bridge_script(&rewritten_attrs)
}

fn rewrite_root_relative_attrs(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len() + 256);
    let mut i = 0;

    while i < bytes.len() {
        let rest_lc = &lower[i..];
        let matched_len = if rest_lc.starts_with("href=\"") || rest_lc.starts_with("href='") {
            Some(6)
        } else if rest_lc.starts_with("src=\"") || rest_lc.starts_with("src='") {
            Some(5)
        } else if rest_lc.starts_with("action=\"") || rest_lc.starts_with("action='") {
            Some(8)
        } else {
            None
        };

        if let Some(prefix_len) = matched_len {
            let boundary_ok = i == 0 || bytes[i - 1].is_ascii_whitespace();
            if boundary_ok && i + prefix_len <= bytes.len() {
                let quote = bytes[i + prefix_len - 1] as char;
                let after = &html[i + prefix_len..];
                if after.starts_with('/')
                    && !after.starts_with("//")
                    && !is_already_prefixed_or_hub(after, quote)
                {
                    out.push_str(&html[i..i + prefix_len]);
                    out.push_str("/seerr-proxy");
                    i += prefix_len;
                    continue;
                }
            }
        }

        if let Some(ch) = html[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    out
}

fn is_already_prefixed_or_hub(after: &str, quote: char) -> bool {
    let val = after.split(quote).next().unwrap_or("");
    // Leave `/_next/*` asset URLs root-relative: Turbopack keys chunk
    // registration on the literal `<script src>` attribute, and the server's
    // authenticated `/_next/*` root passthrough already serves these assets.
    val == "/seerr-proxy"
        || val.starts_with("/seerr-proxy/")
        || val.starts_with("/seerr-proxy?")
        || val == "/seerr-bridge.js"
        || val.starts_with("/api/hub/")
        || val.starts_with("/_next/")
}

fn inject_bridge_script(html: &str) -> String {
    let bridge_tag = r#"<script src="/seerr-bridge.js"></script>"#;
    if html.contains(bridge_tag) {
        return html.to_string();
    }

    let lower = html.to_ascii_lowercase();
    let mut search_from = 0;
    while let Some(rel_idx) = lower[search_from..].find("<head") {
        let idx = search_from + rel_idx;
        let after_head = &lower[idx + 5..];
        let is_head_tag = after_head
            .chars()
            .next()
            .is_some_and(|c| c == '>' || c.is_ascii_whitespace());
        if is_head_tag {
            if let Some(close_rel) = html[idx..].find('>') {
                let insert_pos = idx + close_rel + 1;
                let mut out = String::with_capacity(html.len() + bridge_tag.len());
                out.push_str(&html[..insert_pos]);
                out.push_str(bridge_tag);
                out.push_str(&html[insert_pos..]);
                return out;
            }
        }
        search_from = idx + 5;
    }

    format!("{bridge_tag}{html}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_cookies_updates_rotates_and_expires() {
        let initial = merge_cookies(
            None,
            &["connect.sid=abc; Path=/; HttpOnly", "theme=dark; Path=/"],
        )
        .unwrap();
        assert_eq!(initial, "connect.sid=abc; theme=dark");

        let rotated = merge_cookies(
            Some(&initial),
            &["connect.sid=xyz; Path=/; HttpOnly", "theme=; Max-Age=0"],
        )
        .unwrap();
        assert_eq!(rotated, "connect.sid=xyz");
    }

    #[test]
    fn sanitize_proxy_path_blocks_traversal_dot_segments_and_schemes() {
        assert_eq!(sanitize_proxy_path("discover").unwrap(), "discover");
        assert_eq!(sanitize_proxy_path("/movie/123").unwrap(), "movie/123");
        assert!(sanitize_proxy_path("./imageproxy/foo").is_err());
        assert!(sanitize_proxy_path("a/./b").is_err());
        assert!(sanitize_proxy_path("%2e/imageproxy/foo").is_err());
        assert!(sanitize_proxy_path("../etc/passwd").is_err());
        assert!(sanitize_proxy_path("%2e%2e/secret").is_err());
        assert!(sanitize_proxy_path("..%2fetc").is_err());
        assert!(sanitize_proxy_path("//evil.com/x").is_err());
        assert!(sanitize_proxy_path("http://evil.com").is_err());
        assert!(sanitize_proxy_path("user@evil.com/foo").is_err());
        assert!(sanitize_proxy_path("a\\b").is_err());
        assert!(sanitize_proxy_path("a\0b").is_err());
    }

    #[test]
    fn canonicalize_and_media_proxy_detection_handles_case_encoding_and_dots() {
        assert!(is_media_proxy_path("/imageproxy/abc"));
        assert!(is_media_proxy_path("/seerr-proxy/./imageproxy/abc"));
        assert!(is_media_proxy_path("/seerr-proxy/ImageProxy/abc"));
        assert!(is_media_proxy_path("/seerr-proxy/%69mageproxy/abc"));
        assert!(is_media_proxy_path("/seerr-proxy/%2569mageproxy/abc"));
        assert!(is_media_proxy_path("/seerr-proxy/AVATARPROXY/user1"));
        assert!(is_media_proxy_path("/seerr-proxy/./%61vatarproxy/user1"));
        assert!(!is_media_proxy_path("/seerr-proxy/discover"));
        assert!(!is_media_proxy_path("/_next/static/chunk.js"));
        assert!(canonicalize_proxy_path("/seerr-proxy/../../api/hub/me").is_err());
    }

    #[test]
    fn rewrite_location_blocks_dotdot_escapes_onto_hub_api() {
        let base = "http://127.0.0.1:5055";
        assert_eq!(
            rewrite_location("/discover?page=2", base, None, false).unwrap(),
            "/seerr-proxy/discover?page=2"
        );
        assert!(rewrite_location("/../api/hub/auth/logout", base, None, false).is_err());
        assert!(
            rewrite_location("/seerr-proxy/../api/hub/auth/logout", base, None, false).is_err()
        );
        assert!(rewrite_location("/%2e%2e/api/hub/auth/logout", base, None, false).is_err());
        assert!(rewrite_location("../api/hub/auth/logout", base, None, false).is_err());
        assert!(
            rewrite_location("http://127.0.0.1:5055/%2e%2e/api/hub/me", base, None, false).is_err()
        );
    }

    #[test]
    fn rewrite_html_injects_bridge_and_prefixes_attrs() {
        let raw = r#"<!doctype html><html><head lang="en"><title>Seerr</title></head><body><a href="/discover">D</a><img src="//cdn.example/x.png"><a href="/seerr-proxy/ok">OK</a></body></html>"#;
        let out = rewrite_html(raw);
        assert!(out.contains(r#"<head lang="en"><script src="/seerr-bridge.js"></script><title>"#));
        assert!(out.contains(r#"href="/seerr-proxy/discover""#));
        assert!(out.contains(r#"src="//cdn.example/x.png""#));
        assert!(out.contains(r#"href="/seerr-proxy/ok""#));
    }

    #[test]
    fn rewrite_html_preserves_next_assets_and_respects_boundary() {
        let raw = concat!(
            r#"<!doctype html><html><head>"#,
            r#"<link rel="preload" href="/_next/static/chunks/a.css" as="style"/>"#,
            r#"<link rel="stylesheet" href="/_next/static/chunks/a.css" data-n-g=""/>"#,
            r#"<script src="/_next/static/chunks/turbopack-abc.js" defer=""></script>"#,
            r#"<script src='/_next/static/chunks/entry-def.js' defer></script>"#,
            r#"</head><body>"#,
            r#"<a href="/discover">Discover</a>"#,
            r#"<a href="/_nextfoo">NextFoo</a>"#,
            r#"<a href="/_next">NextExact</a>"#,
            r#"<img src="//cdn.example/x.png"/>"#,
            r#"<a href="/seerr-proxy/ok">OK</a>"#,
            r#"<a href="/api/hub/health">Hub</a>"#,
            r#"</body></html>"#,
        );
        let out = rewrite_html(raw);

        assert!(out.contains(r#"<head><script src="/seerr-bridge.js"></script>"#));
        assert!(
            out.contains(r#"<link rel="preload" href="/_next/static/chunks/a.css" as="style"/>"#)
        );
        assert!(out
            .contains(r#"<link rel="stylesheet" href="/_next/static/chunks/a.css" data-n-g=""/>"#));
        assert!(out
            .contains(r#"<script src="/_next/static/chunks/turbopack-abc.js" defer=""></script>"#));
        assert!(out.contains(r#"<script src='/_next/static/chunks/entry-def.js' defer></script>"#));
        assert!(!out.contains("/seerr-proxy/_next/"));

        assert!(out.contains(r#"<a href="/seerr-proxy/discover">Discover</a>"#));
        assert!(out.contains(r#"<a href="/seerr-proxy/_nextfoo">NextFoo</a>"#));
        assert!(out.contains(r#"<a href="/seerr-proxy/_next">NextExact</a>"#));
        assert!(out.contains(r#"<img src="//cdn.example/x.png"/>"#));
        assert!(out.contains(r#"<a href="/seerr-proxy/ok">OK</a>"#));
        assert!(out.contains(r#"<a href="/api/hub/health">Hub</a>"#));
    }
}
