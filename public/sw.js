/* McHub Service Worker — navigation network-first, immutable cache-first for
 * content-hashed Trunk assets, stale-while-revalidate for self-hosted fonts,
 * and dual-theme CSP-safe offline fallback. */
"use strict";

const ASSET_CACHE = "mchub-assets-v2";
const FONT_CACHE = "mchub-fonts-v2";
const VENDOR_CACHE = "mchub-vendor-v1";
const KEEP_CACHES = new Set([ASSET_CACHE, FONT_CACHE, VENDOR_CACHE]);
const MAX_ASSET_ENTRIES = 64;
const MAX_FONT_ENTRIES = 8;
const MAX_VENDOR_ENTRIES = 24;

const HASHED_ASSET_RE =
  /^\/[^/]+-[0-9a-f]{16,64}(?:_bg\.wasm|\.(?:js|wasm|css))$/i;
const HASHED_SNIPPET_RE =
  /^\/snippets\/[^/]+\/js\/[^/]+-[0-9a-f]{16,64}\.(?:js|mjs)$/i;
const FONT_ASSET_RE = /^\/fonts\/[^/]+\.woff2$/i;
const VENDOR_ASSET_RE = /^\/player\/vendor\/.+\.(?:mjs|js|wasm|woff2)$/i;
const ORIGIN_API_PREFIX = `${self.location.origin}/api/`;

const OFFLINE_HEADERS = {
  "Content-Type": "text/html; charset=utf-8",
  "Cache-Control": "no-store",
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
    <h1>Can't reach the server</h1>
    <p>Check your network connection. McHub keeps trying and opens as soon as the server answers.</p>
    <a class="retry" href="">Retry</a>
  </main>
  <script nonce="__NONCE__">
    let delay = 2000;
    let timer = setTimeout(check, delay);
    let checking = false;
    async function check() {
      if (checking) return;
      checking = true;
      clearTimeout(timer);
      const options = { method: "HEAD", cache: "no-store" };
      if (AbortSignal.timeout) options.signal = AbortSignal.timeout(20000);
      const answered = await fetch(location.href, options).then((r) => r.status < 500, () => false);
      if (answered) {
        location.reload();
        return;
      }
      checking = false;
      delay = Math.min(delay * 2, 30000);
      timer = setTimeout(check, delay);
    }
    addEventListener("online", check);
    document.addEventListener("visibilitychange", () => {
      if (!document.hidden) check();
    });
  </script>
</body>
</html>`;

/* Stands in for a page the network could not deliver. The strict policy of the real pages does not
 * apply here, so its one script runs under a nonce made for this response. */
function offlineResponse() {
  const nonce = Array.from(crypto.getRandomValues(new Uint8Array(16)), (b) =>
    b.toString(16).padStart(2, "0"),
  ).join("");
  return new Response(OFFLINE_HTML.replace("__NONCE__", nonce), {
    status: 503,
    headers: {
      ...OFFLINE_HEADERS,
      "Content-Security-Policy": `default-src 'none'; style-src 'unsafe-inline'; script-src 'nonce-${nonce}'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'`,
    },
  });
}

function matchesExpectedContentType(pathname, contentType) {
  const ct = (contentType || "").toLowerCase();
  if (!ct || ct.includes("text/html")) {
    return false;
  }
  const lower = pathname.toLowerCase();
  if (lower.endsWith(".js") || lower.endsWith(".mjs")) {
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
  // Send same-origin API traffic straight to the network (Service Worker Static Routing API,
  // Chromium 123+). Besides skipping worker start-up for every API call, this stops keepalive
  // requests sent while a document unloads (the native player's `pagehide` stop beacon) from being
  // dropped in the fetch-event network fallback.
  const routes =
    typeof event.addRoutes === "function"
      ? Promise.resolve()
          .then(() => event.addRoutes([{ condition: { urlPattern: "/api/*" }, source: "network" }]))
          .catch(() => {})
      : Promise.resolve();
  event.waitUntil(routes.then(() => self.skipWaiting()));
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

  // Zero-alloc prefix fast-path for API/media stream requests (especially on Firefox/Safari
  // without Service Worker Static Routing).
  if (req.url.startsWith(ORIGIN_API_PREFIX)) {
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
  if (p.startsWith("/api/")) {
    return;
  }

  if (req.mode === "navigate") {
    // A proxy's own error page is a dead end in the installed app, which has no reload button.
    event.respondWith(
      fetch(req).then((resp) => (resp.status >= 500 ? offlineResponse() : resp), offlineResponse),
    );
    return;
  }

  if (!url.search && (HASHED_ASSET_RE.test(p) || HASHED_SNIPPET_RE.test(p))) {
    event.respondWith(handleCacheFirst(event, req, p, ASSET_CACHE, MAX_ASSET_ENTRIES));
    return;
  }

  if (!url.search && VENDOR_ASSET_RE.test(p)) {
    event.respondWith(handleCacheFirst(event, req, p, VENDOR_CACHE, MAX_VENDOR_ENTRIES));
    return;
  }

  if (!url.search && FONT_ASSET_RE.test(p)) {
    event.respondWith(
      handleStaleWhileRevalidate(event, req, p, FONT_CACHE, MAX_FONT_ENTRIES),
    );
  }
});

const DEFAULT_PUSH_TITLE = "McHub";
const DEFAULT_PUSH_BODY = "New update from McHub";
const DEFAULT_PUSH_TAG = "mchub-notification";
const PUSH_ICON = "/icons/icon-192.png";
const MAX_PUSH_TITLE_LEN = 160;
const MAX_PUSH_BODY_LEN = 280;
const MAX_PUSH_TAG_LEN = 64;

function clampPushField(raw, fallback, maxLen) {
  if (typeof raw !== "string") {
    return fallback;
  }
  const trimmed = raw.trim();
  return trimmed.length > 0 ? trimmed.slice(0, maxLen) : fallback;
}

function sanitizePushPath(raw) {
  if (typeof raw !== "string" || !raw.startsWith("/") || raw.startsWith("//") || raw.startsWith("/\\")) {
    return "/";
  }
  try {
    const resolved = new URL(raw, self.location.origin);
    return resolved.origin === self.location.origin ? raw : "/";
  } catch (_) {
    return "/";
  }
}

self.addEventListener("push", (event) => {
  let title = DEFAULT_PUSH_TITLE;
  let body = DEFAULT_PUSH_BODY;
  let url = "/";
  let tag = DEFAULT_PUSH_TAG;

  if (event.data) {
    let parsed = null;
    let parsedJson = false;
    try {
      parsed = event.data.json();
      parsedJson = true;
    } catch (_) {
      parsedJson = false;
    }

    if (parsedJson && parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
      title = clampPushField(parsed.title, DEFAULT_PUSH_TITLE, MAX_PUSH_TITLE_LEN);
      body = clampPushField(parsed.body, DEFAULT_PUSH_BODY, MAX_PUSH_BODY_LEN);
      url = sanitizePushPath(parsed.url);
      tag = clampPushField(parsed.tag, DEFAULT_PUSH_TAG, MAX_PUSH_TAG_LEN);
    } else {
      try {
        body = clampPushField(event.data.text(), DEFAULT_PUSH_BODY, MAX_PUSH_BODY_LEN);
      } catch (_) {
        body = DEFAULT_PUSH_BODY;
      }
    }
  }

  event.waitUntil(
    self.registration.showNotification(title, {
      body,
      icon: PUSH_ICON,
      badge: PUSH_ICON,
      tag,
      renotify: true,
      data: { url },
    }),
  );
});

self.addEventListener("notificationclick", (event) => {
  event.notification.close();

  const targetPath = sanitizePushPath(event.notification.data?.url);
  const target = new URL(targetPath, self.location.origin);
  const targetUrl = target.href;

  event.waitUntil(
    self.clients
      .matchAll({ type: "window", includeUncontrolled: true })
      .then(async (clientList) => {
        const client = clientList.find((item) => {
          try {
            return new URL(item.url).origin === self.location.origin;
          } catch (_) {
            return false;
          }
        });
        if (client) {
          let currentPath = "";
          try {
            const current = new URL(client.url);
            currentPath = `${current.pathname}${current.search}${current.hash}`;
          } catch (_) {
            currentPath = "";
          }
          const desiredPath = `${target.pathname}${target.search}${target.hash}`;
          if (typeof client.focus === "function") {
            await client.focus();
          }
          if (currentPath !== desiredPath && typeof client.navigate === "function") {
            try {
              await client.navigate(targetUrl);
            } catch (_) {
              // Best-effort navigation after focusing the existing same-origin tab.
            }
          }
          return client;
        }
        if (typeof self.clients.openWindow === "function") {
          return self.clients.openWindow(targetUrl);
        }
        return undefined;
      }),
  );
});

function bytesToBase64Url(buf) {
  const bytes = new Uint8Array(buf);
  let binary = "";
  for (let i = 0; i < bytes.length; i += 1) {
    binary += String.fromCharCode(bytes[i]);
  }
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/g, "");
}

self.addEventListener("pushsubscriptionchange", (event) => {
  if (!event.newSubscription && !self.registration?.pushManager) {
    return;
  }
  event.waitUntil(
    (async () => {
      let serverKeyBytes = null;
      try {
        const cfgResp = await fetch("/api/hub/notifications/push/config", {
          credentials: "same-origin",
          cache: "no-store",
        });
        if (cfgResp.ok) {
          const cfg = await cfgResp.json();
          if (cfg && cfg.enabled === false) {
            return undefined;
          }
          if (cfg && cfg.enabled && typeof cfg.public_key === "string" && cfg.public_key.trim()) {
            const b64 = cfg.public_key.trim().replace(/-/g, "+").replace(/_/g, "/");
            const pad = "=".repeat((4 - (b64.length % 4)) % 4);
            const raw = atob(b64 + pad);
            serverKeyBytes = Uint8Array.from(raw, (ch) => ch.charCodeAt(0));
          }
        }
      } catch (_) {
        serverKeyBytes = null;
      }

      const appServerKey =
        serverKeyBytes || event.oldSubscription?.options?.applicationServerKey || null;
      let nextSub = event.newSubscription || null;
      if (nextSub && serverKeyBytes) {
        const curKeyBuf = nextSub.options?.applicationServerKey;
        const curKey = curKeyBuf ? new Uint8Array(curKeyBuf) : null;
        const matches =
          !curKey ||
          (curKey.length === serverKeyBytes.length &&
            curKey.every((b, idx) => b === serverKeyBytes[idx]));
        if (!matches) {
          await nextSub.unsubscribe().catch(() => undefined);
          nextSub = null;
        }
      }
      if (!nextSub) {
        if (!appServerKey || !self.registration?.pushManager) {
          return undefined;
        }
        nextSub = await self.registration.pushManager.subscribe({
          userVisibleOnly: true,
          applicationServerKey: appServerKey,
        });
      }
      const p256dh = nextSub.getKey("p256dh");
      const auth = nextSub.getKey("auth");
      if (!nextSub.endpoint || !p256dh || !auth) {
        return undefined;
      }
      return fetch("/api/hub/notifications/push/subscribe", {
        method: "POST",
        credentials: "same-origin",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          endpoint: nextSub.endpoint,
          keys: {
            p256dh: bytesToBase64Url(p256dh),
            auth: bytesToBase64Url(auth),
          },
        }),
      });
    })().catch(() => undefined),
  );
});

// Relay for the native player's unload-time stop report. Browsers without static routing can
// drop keepalive requests that a controlled page sends while unloading, so the page also posts
// the payload here and the worker sends it under `waitUntil`. Only same-origin player event
// endpoints are relayed; duplicates are harmless because the server treats a stop for an
// already-retired handle as a no-op.
self.addEventListener("message", (event) => {
  const data = event.data;
  if (!data || data.type !== "mchub-player-stop") {
    return;
  }
  const source = event.source;
  if (!source || source.type !== "window" || typeof source.url !== "string") {
    return;
  }
  let sourceUrl;
  try {
    sourceUrl = new URL(source.url);
  } catch (_) {
    return;
  }
  if (
    sourceUrl.origin !== self.location.origin ||
    !sourceUrl.pathname.startsWith("/watch/")
  ) {
    return;
  }
  if (typeof data.url !== "string" || typeof data.body !== "string" || data.body.length > 4096) {
    return;
  }
  if (typeof TextEncoder !== "undefined" && new TextEncoder().encode(data.body).byteLength > 4096) {
    return;
  }
  let url;
  try {
    url = new URL(data.url, self.location.origin);
  } catch (_) {
    return;
  }
  if (
    url.origin !== self.location.origin ||
    url.search !== "" ||
    !/^\/api\/hub\/media\/[A-Za-z0-9_-]{1,64}\/playback\/[0-9a-f]{32}\/events$/.test(url.pathname)
  ) {
    return;
  }
  let parsed;
  try {
    parsed = JSON.parse(data.body);
  } catch (_) {
    return;
  }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed) || parsed.kind !== "stop") {
    return;
  }
  event.waitUntil(
    fetch(url.origin + url.pathname, {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json" },
      body: data.body,
    }).catch(() => {}),
  );
});
