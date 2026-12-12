/* McHub Service Worker — navigation network-first with minimal offline fallback. */
"use strict";

const CACHE_NAME = "mchub-shell-v1";

const OFFLINE_HTML = `<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>McHub — Offline</title>
  <style>
    body {
      margin: 0;
      min-height: 100vh;
      display: grid;
      place-items: center;
      background: #07090e;
      color: #f1f5f9;
      font-family: system-ui, -apple-system, Segoe UI, Roboto, sans-serif;
      padding: 24px;
    }
    main {
      max-width: 380px;
      background: #0c1018;
      border: 1px solid #1f2839;
      border-radius: 12px;
      padding: 24px;
      text-align: center;
    }
    h1 { margin: 0 0 8px; font-size: 18px; font-weight: 600; }
    p { margin: 0 0 16px; font-size: 14px; color: #94a3b8; line-height: 1.5; }
    button {
      border: 0;
      border-radius: 6px;
      padding: 10px 16px;
      background: #5856eb;
      color: #ffffff;
      font-size: 13px;
      font-weight: 500;
      cursor: pointer;
    }
  </style>
</head>
<body>
  <main>
    <h1>McHub is offline</h1>
    <p>Check your network connection or try again once the server is reachable.</p>
    <button type="button" onclick="window.location.reload()">Retry</button>
  </main>
</body>
</html>`;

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
            .filter((k) => k.startsWith("mchub-") && k !== CACHE_NAME)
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
            headers: { "Content-Type": "text/html; charset=utf-8" },
          }),
      ),
    );
  }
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
