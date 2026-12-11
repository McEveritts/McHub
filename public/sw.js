/* McHub Service Worker — navigation network-first, immutable cache-first for
 * content-hashed Trunk assets, stale-while-revalidate for self-hosted fonts,
 * and dual-theme CSP-safe offline fallback. */
"use strict";

const ASSET_CACHE = "mchub-assets-v2";
const FONT_CACHE = "mchub-fonts-v2";
const KEEP_CACHES = new Set([ASSET_CACHE, FONT_CACHE]);
const MAX_ASSET_ENTRIES = 64;
const MAX_FONT_ENTRIES = 8;

const HASHED_ASSET_RE =
  /^\/[^/]+-[0-9a-f]{16,64}(?:_bg\.wasm|\.(?:js|wasm|css))$/i;
const FONT_ASSET_RE = /^\/fonts\/[^/]+\.woff2$/i;

const OFFLINE_HEADERS = {
  "Content-Type": "text/html; charset=utf-8",
  "Cache-Control": "no-store",
  "Content-Security-Policy":
    "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'none'",
  "X-Content-Type-Options": "nosniff",
  "X-Frame-Options": "DENY",
};

const OFFLINE_HTML = `<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <meta name="color-scheme" content="dark light" />
  <title>McHub — Offline</title>
  <style>
    :root {
      --bg: #07090e;
      --card: #0c1018;
      --border: #1f2839;
      --ink: #f1f5f9;
      --muted: #94a3b8;
      --accent: #5856eb;
      --accent-ink: #ffffff;
      --ring: #818cf8;
    }
    @media (prefers-color-scheme: light) {
      :root {
        --bg: #f6f8fb;
        --card: #ffffff;
        --border: #cbd5e1;
        --ink: #0f172a;
        --muted: #475569;
        --accent: #4f46e5;
        --accent-ink: #ffffff;
        --ring: #4f46e5;
      }
    }
    body {
      margin: 0;
      min-height: 100vh;
      display: grid;
      place-items: center;
      background: var(--bg);
      color: var(--ink);
      font-family: system-ui, -apple-system, Segoe UI, Roboto, sans-serif;
      padding: 24px;
    }
    main {
      max-width: 380px;
      background: var(--card);
      border: 1px solid var(--border);
      border-radius: 12px;
      padding: 24px;
      text-align: center;
    }
    h1 { margin: 0 0 8px; font-size: 18px; font-weight: 600; }
    p { margin: 0 0 18px; font-size: 14px; color: var(--muted); line-height: 1.5; }
    a.retry {
      display: inline-flex;
      align-items: center;
      justify-content: center;
      min-height: 44px;
      padding: 0 18px;
      border-radius: 6px;
      background: var(--accent);
      color: var(--accent-ink);
      font-size: 14px;
      font-weight: 500;
      text-decoration: none;
    }
    a.retry:focus-visible {
      outline: 2px solid var(--ring);
      outline-offset: 2px;
    }
    @media (forced-colors: active) {
      main { border: 1px solid CanvasText; }
      a.retry { border: 1px solid LinkText; }
      a.retry:focus-visible { outline: 2px solid Highlight; }
    }
  </style>
</head>
<body>
  <main>
    <h1>McHub is offline</h1>
    <p>Check your network connection or try again once the server is reachable.</p>
    <a class="retry" href="">Retry</a>
  </main>
</body>
</html>`;

function matchesExpectedContentType(pathname, contentType) {
  const ct = (contentType || "").toLowerCase();
  if (!ct || ct.includes("text/html")) {
    return false;
  }
  const lower = pathname.toLowerCase();
  if (lower.endsWith(".js")) {
    return ct.includes("javascript");
  }
  if (lower.endsWith(".wasm")) {
    return ct.includes("application/wasm");
  }
  if (lower.endsWith(".css")) {
    return ct.includes("text/css");
  }
  if (lower.endsWith(".woff2")) {
    return ct.includes("font/woff2") || ct.includes("application/font-woff2");
  }
  return false;
}

function isCacheableAsset(resp, pathname) {
  if (!resp || resp.status !== 200 || resp.type !== "basic" || resp.redirected) {
    return false;
  }
  const cc = (resp.headers.get("Cache-Control") || "").toLowerCase();
  if (cc.includes("no-store")) {
    return false;
  }
  return matchesExpectedContentType(pathname, resp.headers.get("Content-Type"));
}

async function trimCache(cache, maxEntries) {
  const keys = await cache.keys();
  const excess = keys.length - maxEntries;
  for (let i = 0; i < excess; i += 1) {
    await cache.delete(keys[i]);
  }
}

async function handleCacheFirst(event, req, pathname, cacheName, maxEntries) {
  let cache = null;
  try {
    cache = await caches.open(cacheName);
    const cached = await cache.match(req);
    if (cached) {
      return cached;
    }
  } catch (_) {
    cache = null;
  }

  const resp = await fetch(req);
  if (cache && isCacheableAsset(resp, pathname)) {
    const copy = resp.clone();
    event.waitUntil(
      cache
        .put(req, copy)
        .then(() => trimCache(cache, maxEntries))
        .catch(() => {}),
    );
  }
  return resp;
}

async function handleStaleWhileRevalidate(event, req, pathname, cacheName, maxEntries) {
  let cache = null;
  let cached = null;
  try {
    cache = await caches.open(cacheName);
    cached = await cache.match(req);
  } catch (_) {
    cache = null;
  }

  const networkPromise = fetch(req).then((resp) => {
    if (cache && isCacheableAsset(resp, pathname)) {
      const copy = resp.clone();
      event.waitUntil(
        cache
          .put(req, copy)
          .then(() => trimCache(cache, maxEntries))
          .catch(() => {}),
      );
    }
    return resp;
  });

  if (cached) {
    event.waitUntil(networkPromise.catch(() => {}));
    return cached;
  }
  return networkPromise;
}

self.addEventListener("install", (event) => {
  event.waitUntil(self.skipWaiting());
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((keys) =>
        Promise.all(
          keys
            .filter((k) => k.startsWith("mchub-") && !KEEP_CACHES.has(k))
            .map((k) => caches.delete(k)),
        ),
      )
      .then(() => self.clients.claim()),
  );
});

self.addEventListener("fetch", (event) => {
  const req = event.request;
  if (req.method !== "GET") {
    return;
  }

  let url;
  try {
    url = new URL(req.url);
  } catch (_) {
    return;
  }

  if (url.origin !== self.location.origin) {
    return;
  }

  const p = url.pathname;
  if (
    p.startsWith("/api/") ||
    p === "/seerr-proxy" ||
    p.startsWith("/seerr-proxy/") ||
    p.startsWith("/_next/") ||
    p.startsWith("/imageproxy/") ||
    p.startsWith("/avatarproxy/") ||
    p.startsWith("/images/")
  ) {
    return;
  }

  if (req.mode === "navigate") {
    event.respondWith(
      fetch(req).catch(
        () =>
          new Response(OFFLINE_HTML, {
            status: 503,
            headers: OFFLINE_HEADERS,
          }),
      ),
    );
    return;
  }

  if (!url.search && HASHED_ASSET_RE.test(p)) {
    event.respondWith(handleCacheFirst(event, req, p, ASSET_CACHE, MAX_ASSET_ENTRIES));
    return;
  }

  if (!url.search && FONT_ASSET_RE.test(p)) {
    event.respondWith(
      handleStaleWhileRevalidate(event, req, p, FONT_CACHE, MAX_FONT_ENTRIES),
    );
  }
});
