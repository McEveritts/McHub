// Thin JS bridge for McHub's native YouTube frontend (`crates/mchub-web/src/tube/bridge.rs`).
//
// Strict CSP: no eval, no new Function, no inline style writes, no innerHTML, no blob: workers.
// Shaka Player 5.3.8 is loaded lazily through a same-origin <script> element (`script-src 'self'`).
//
// `player.setVideoContainer()` is deliberately NEVER called, so Shaka keeps its
// NativeTextDisplayer: captions are native <video> TextTrack/VTTCue cues (styled via `video::cue`)
// that keep rendering in iPhone native fullscreen and Picture-in-Picture.

export const API_VERSION = 4;

const SHAKA_URL = "/player/vendor/shaka-player-5.3.8/shaka-player.compiled.js";
// Known YouTube enhanced-bitrate ("Premium") video itags:
//   356 = 1080p VP9 (DASH), 616 = 1080p VP9 (HLS), 721 = 1080p / 1080p60 AV1 (DASH).
const PREMIUM_VIDEO_ITAGS = new Set(["356", "616", "721"]);
const REEXTRACT_HEADER = "x-tube-reextract";
const STREAM_PATH = "/api/hub/tube/s/";
const HTTP_GONE = 410;
const SHAKA_BAD_HTTP_STATUS = 1001;
const SHAKA_VIDEO_ERROR = 3016;
const SHAKA_LOAD_INTERRUPTED = 7000;
const SHAKA_OPERATION_ABORTED = 7001;
const LOAD_MODE_MEDIA_SOURCE = 2;
const LOAD_MODE_SRC_EQUALS = 3;

// Bandwidth measured on this device, so the next visit doesn't start from a guess.
const BANDWIDTH_KEY = "mchub_tube_bandwidth";
const BANDWIDTH_MAX_AGE_MS = 48 * 3600 * 1000;
const UNKNOWN_BANDWIDTH = 8e6;
const SAVE_DATA_BANDWIDTH = 1e6;

// The first segment may use only this share of the bandwidth: a five second segment then
// arrives in about a second instead of four. Shaka's own thresholds apply once it plays.
const STARTUP_SHARE = 0.25;
const SETTLED_ABR = { bandwidthDowngradeTarget: 0.95, bandwidthUpgradeTarget: 0.85 };
// Start with the first frame there is; after a stall collect a little before going on.
const SETTLED_REBUFFER_SECS = 2;
// Kept when switching quality by hand, so the picture doesn't stop while the new one loads.
const QUALITY_SWITCH_MARGIN_SECS = 3;
// "stop" is never offered here; it is listed so Music's handler is cleared when YouTube takes over.
const MEDIA_ACTIONS = ["play", "pause", "seekbackward", "seekforward", "seekto", "previoustrack", "nexttrack", "stop"];

let shakaPromise = null;
let polyfillsInstalled = false;
let webkitPipVideo = null;
let webkitFullscreenVideo = null;
let emptyVttUrl = "";
// Per-player bridge state. Never exposed to Rust.
//   onExpired, expiredFired: callback and its once-per-load latch
//   starting: the startup thresholds are still in force
//   preload: { key, manager } of the video expected next
//   preloadUris: requests made for it, whose failures must not touch what is playing
const playerState = new WeakMap();

function safeCall(fn, ...args) {
  if (typeof fn === "function") {
    try {
      fn(...args);
    } catch {
      /* a dropped Rust closure must never break playback */
    }
  }
}

function readyShaka() {
  const shaka = window.shaka;
  if (!shaka || typeof shaka.Player !== "function") {
    return null;
  }
  if (!polyfillsInstalled) {
    polyfillsInstalled = true;
    try {
      shaka.polyfill.installAll();
    } catch {
      /* polyfills are best-effort */
    }
  }
  return shaka;
}

function loadShakaRuntime() {
  const ready = readyShaka();
  if (ready) {
    return Promise.resolve(ready);
  }
  if (!shakaPromise) {
    shakaPromise = new Promise((resolve, reject) => {
      const script = document.createElement("script");
      script.src = SHAKA_URL;
      script.async = true;
      script.dataset.mchubShaka = "1";
      script.addEventListener("load", () => {
        const shaka = readyShaka();
        if (shaka) {
          resolve(shaka);
        } else {
          script.remove();
          reject(new Error("shaka: runtime missing after load"));
        }
      }, { once: true });
      script.addEventListener("error", () => {
        script.remove();
        reject(new Error("shaka: failed to load runtime"));
      }, { once: true });
      document.head.appendChild(script);
    }).catch((err) => {
      shakaPromise = null;
      throw err;
    });
  }
  return shakaPromise;
}

function headerValue(headers, name) {
  if (!headers || typeof headers !== "object") {
    return "";
  }
  for (const key of Object.keys(headers)) {
    if (key.toLowerCase() === name) {
      return String(headers[key] ?? "").trim();
    }
  }
  return "";
}

// Shaka `BAD_HTTP_STATUS` data: [uri, status, responseText, headers, requestType, responseURL].
function isExpiryError(err) {
  if (!err || err.code !== SHAKA_BAD_HTTP_STATUS || !Array.isArray(err.data)) {
    return false;
  }
  return Number(err.data[1]) === HTTP_GONE || headerValue(err.data[3], REEXTRACT_HEADER) === "1";
}

// All segments of a format are ranges of one address, and while Chromium waits for the answer to
// one range it holds back requests for others at the same address, for up to 20 seconds. So each
// range gets an address of its own; the server ignores the parameter. Shaka runs request filters
// again before every retry.
function separateRanges(request) {
  const range = headerValue(request.headers, "range").replace("bytes=", "");
  if (range) {
    request.uris = request.uris.map((uri) =>
      uri.includes(STREAM_PATH) && !uri.includes("?") ? `${uri}?r=${range}` : uri);
  }
}

function fireExpired(player, reason, uri) {
  const state = playerState.get(player);
  if (!state || state.expiredFired || (uri && state.preloadUris.has(uri))) {
    return;
  }
  state.expiredFired = true;
  safeCall(state.onExpired, reason);
}

function describeError(err) {
  if (!err) {
    return "unknown";
  }
  if (typeof err.code === "number") {
    const status = err.code === SHAKA_BAD_HTTP_STATUS && Array.isArray(err.data) ? ` http=${err.data[1]}` : "";
    return `shaka code=${err.code} category=${err.category ?? 0}${status}`;
  }
  return String(err.message || err);
}

// HTTP status of a failed request, or the MediaError code of a failed <video>.
function errorStatus(err) {
  const at = err?.code === SHAKA_BAD_HTTP_STATUS ? 1 : err?.code === SHAKA_VIDEO_ERROR ? 0 : -1;
  return at >= 0 && Array.isArray(err.data) ? Number(err.data[at]) || 0 : 0;
}

// Whether McHub itself refused a request, rather than a proxy in front of it. Its errors are
// {"error": message, "code": name}.
function isAnswered(err) {
  if (err?.code !== SHAKA_BAD_HTTP_STATUS || !Array.isArray(err.data)) {
    return false;
  }
  try {
    return typeof JSON.parse(err.data[2]).code === "string";
  } catch {
    return false;
  }
}

function errorJson(err, captions = false) {
  return JSON.stringify({
    code: Number(err?.code) || 0,
    category: Number(err?.category) || 0,
    severity: Number(err?.severity) || 2,
    status: errorStatus(err),
    answered: isAnswered(err),
    detail: describeError(err),
    captions,
  });
}

// Whether this failed attempt was the last one at a caption file. `aborted` means that it took
// too long; without it, an abort only means that nobody wants the file any more.
function isMissingCaptions({ context, error, request, aborted }) {
  if (context?.stream?.type !== "text" || !error || (error.code === SHAKA_OPERATION_ABORTED && !aborted)) {
    return false;
  }
  const left = request.retryParameters.maxAttempts - request.attempt - 1;
  return left === 0 || (left > 0 && error.severity === 2);
}

function connectionType() {
  const link = navigator.connection;
  return String(link?.type || link?.effectiveType || "");
}

function startingBandwidth() {
  const link = navigator.connection;
  if (link?.saveData) {
    return SAVE_DATA_BANDWIDTH;
  }
  try {
    const saved = JSON.parse(window.localStorage.getItem(BANDWIDTH_KEY) || "null");
    const age = Date.now() - Number(saved?.at);
    if (saved?.link === connectionType() && age >= 0 && age < BANDWIDTH_MAX_AGE_MS && saved.bps > 0) {
      return Number(saved.bps);
    }
  } catch {
    /* storage may be blocked */
  }
  return Number(link?.downlink) > 0 ? link.downlink * 1e6 : UNKNOWN_BANDWIDTH;
}

// Shaka gives every caption <track> a `data:` placeholder as its source, which `media-src`
// refuses with a console error per track. A `blob:` with the same empty file is allowed.
function replaceTrackPlaceholders(video) {
  const append = video.appendChild;
  video.appendChild = (node) => {
    if (node instanceof HTMLTrackElement && node.src.startsWith("data:")) {
      emptyVttUrl ||= URL.createObjectURL(new Blob(["WEBVTT\n\n"], { type: "text/vtt" }));
      node.src = emptyVttUrl;
    }
    return append.call(video, node);
  };
}

function videoPreferences(codec) {
  const codecs = codecPrefixes(codec);
  return (codecs.length ? codecs : [""]).map((c) => ({
    label: "", role: "", language: "", codec: c, hdrLevel: "AUTO", layout: "",
  }));
}

function startupConfig(options) {
  const explicitCodec = codecPrefixes(options.codec).length > 0;
  return {
    abr: {
      enabled: true,
      restrictions: { maxHeight: heightCap(options.maxHeight) },
      bandwidthDowngradeTarget: STARTUP_SHARE,
      bandwidthUpgradeTarget: STARTUP_SHARE,
    },
    // Our own manifests declare a cautious minBufferTime that would delay the first frame. A
    // broadcast derives its distance from the edge from it, so there it stays.
    manifest: { dash: { ignoreMinBufferTime: !options.live } },
    // When codec is Auto, keep every browser-supported video codec family so Shaka's
    // lowest-bandwidth-per-resolution filter does not drop 1080p Premium VP9 (356)
    // when lower-bitrate standard AV1 (399) is present at the same resolution.
    streaming: { rebufferingGoal: 0, dontChooseCodecs: !explicitCodec },
    preferredAudio: buildPreferredAudio(options.audioLang, options.audioLabel),
    preferredVideo: videoPreferences(options.codec),
  };
}

function settle(player) {
  const state = playerState.get(player);
  if (!state?.starting) {
    return;
  }
  state.starting = false;
  player.configure({ abr: { ...SETTLED_ABR }, streaming: { rebufferingGoal: SETTLED_REBUFFER_SECS } });
}

function dropPreload(state) {
  const manager = state?.preload?.manager;
  if (state) {
    state.preload = null;
    state.preloadUris.clear();
  }
  manager?.then((m) => m?.destroy()).catch(() => {});
}

function isPremiumVideoTrack(t) {
  if (/\bpremium\b/i.test(String(t.videoLabel || ""))) {
    return true;
  }
  const origId = String(t.originalVideoId || "").trim();
  if (!origId) {
    return false;
  }
  // Matches DASH Representation ids ("356", "721", "356-deadbeef") and HLS
  // rendition URIs ("616/index.m3u8", "616-2/index.m3u8").
  return origId.split(",").some((part) => {
    const seg = part.trim().split("/")[0] || "";
    const itag = seg.split("-")[0] || "";
    return PREMIUM_VIDEO_ITAGS.has(itag);
  });
}

function toVariantInfo(t) {
  return {
    id: Number(t.id),
    width: Number(t.width || 0),
    height: Number(t.height || 0),
    frameRate: Number(t.frameRate || 0),
    videoCodec: String(t.videoCodec || ""),
    audioCodec: String(t.audioCodec || ""),
    bandwidth: Number(t.bandwidth || 0),
    language: String(t.language || ""),
    label: String(t.label || ""),
    videoLabel: String(t.videoLabel || ""),
    originalVideoId: String(t.originalVideoId || ""),
    isPremium: isPremiumVideoTrack(t),
    audioRoles: Array.isArray(t.audioRoles) ? t.audioRoles.map(String) : [],
    active: Boolean(t.active),
  };
}

function activeVariantJson(player) {
  try {
    const active = player.getVariantTracks().find((t) => t.active);
    return active ? JSON.stringify(toVariantInfo(active)) : "";
  } catch {
    return "";
  }
}

function codecPrefixes(raw) {
  switch (String(raw || "").trim().toLowerCase()) {
    case "h264":
    case "avc":
    case "avc1":
      return ["avc1", "avc3"];
    case "vp9":
    case "vp09":
      return ["vp9", "vp09"];
    case "av1":
    case "av01":
      return ["av01"];
    default:
      return [];
  }
}

function heightCap(maxHeight) {
  const h = Number(maxHeight);
  return Number.isFinite(h) && h > 0 ? h : Infinity;
}

function normLang(raw) {
  return String(raw || "").trim().toLowerCase().replace(/_/g, "-");
}

function normLabel(raw) {
  return String(raw || "").trim().toLowerCase();
}

function isEnglishLang(raw) {
  const base = normLang(raw).split("-")[0];
  return base === "en" || base === "eng";
}

function langMatches(candidate, wanted) {
  const c = normLang(candidate);
  return c === wanted || c.split("-")[0] === wanted.split("-")[0];
}

// Ordered Shaka `preferredAudio` priority list.
// Never passes an empty `{language: "", role: "", label: ""}` entry because Shaka
// matches that against every track and stops before checking `primary` / `main`.
// Order: requested (lang + label) -> requested lang (main, then any) ->
// English (main, then any) -> manifest `main` track fallback.
function buildPreferredAudio(preferredAudioLang, preferredAudioLabel) {
  const lang = normLang(preferredAudioLang);
  const label = String(preferredAudioLabel || "").trim();
  const list = [];
  const push = (language, role, lbl, channelCount) => {
    list.push({ language, role, label: lbl, channelCount, codec: "" });
  };
  if (lang && label) {
    push(lang, "", label, 2);
    push(lang, "", label, 0);
  }
  if (lang) {
    push(lang, "main", "", 2);
    push(lang, "main", "", 0);
    push(lang, "", "", 2);
    push(lang, "", "", 0);
  }
  if (!lang || !isEnglishLang(lang)) {
    push("en", "main", "", 2);
    push("en", "main", "", 0);
  }
  push("", "main", "", 2);
  push("", "main", "", 0);
  if (!lang || !isEnglishLang(lang)) {
    push("en", "", "", 2);
    push("en", "", "", 0);
  }
  return list;
}

export function apiVersion() {
  return API_VERSION;
}

export async function isShakaSupported() {
  const hasMse = Boolean(window.MediaSource || window.ManagedMediaSource);
  if (!hasMse && !document.createElement("video").canPlayType("application/x-mpegurl")) {
    return false;
  }
  try {
    const shaka = await loadShakaRuntime();
    return Boolean(shaka.Player.isBrowserSupported());
  } catch {
    return false;
  }
}

// Creates the ONE `shaka.Player` the dock keeps for its whole lifecycle.
export async function attachShaka(video, onError, onBuffering, onVariantChanged, onExpired) {
  const shaka = await loadShakaRuntime();
  const player = new shaka.Player();
  replaceTrackPlaceholders(video);
  await player.attach(video);
  playerState.set(player, { onExpired, expiredFired: false, starting: false, preload: null, preloadUris: new Set() });
  player.configure({
    abr: {
      enabled: true,
      restrictToElementSize: true,
      // `downlink` is capped at 10 Mbps and would replace what was really measured here.
      useNetworkInformation: false,
      defaultBandwidthEstimate: startingBandwidth(),
    },
    manifest: {
      // The server may still be reading the index of a video nobody has opened before.
      retryParameters: { maxAttempts: 3, baseDelay: 500, connectionTimeout: 20000 },
    },
    streaming: {
      // The server retries upstream itself, so a failed request here is mostly the viewer's own
      // connection: try again quickly, four times, then let the recovery ladder decide.
      retryParameters: { maxAttempts: 4, baseDelay: 400, stallTimeout: 8000 },
      failureCallback: (_error) => {},
      // Without captions there is still a video to watch.
      ignoreTextStreamFailures: true,
      // A pause longer than the rewindable window continues live, not at a vanished position.
      returnToEndOfLiveWindowWhenOutside: true,
      // Stay where playback is stable. Closing a gap after a stall is done gently elsewhere.
      lowLatencyMode: false,
      liveSync: { enabled: false },
    },
  });
  video.addEventListener("playing", () => settle(player));

  const net = player.getNetworkingEngine();
  net.registerRequestFilter((_type, request, context) => {
    separateRanges(request);
    if (context?.isPreload) {
      const state = playerState.get(player);
      request.uris.forEach((uri) => state?.preload && state.preloadUris.add(uri));
    }
  });
  net.registerResponseFilter((_type, response) => {
    const status = Number(response?.status || 0);
    if (status === HTTP_GONE) {
      fireExpired(player, "gone", response.originalUri);
    } else if (headerValue(response?.headers, REEXTRACT_HEADER) === "1") {
      fireExpired(player, "reextract", response.originalUri);
    }
  });
  // Shaka only runs response filters on 2xx responses; a 410 surfaces as a cancelable retry.
  // Cancel it so an expired googlevideo URL is re-extracted instead of retried 4 times.
  net.addEventListener("retry", (event) => {
    if (isExpiryError(event?.error)) {
      event.preventDefault();
      fireExpired(player, "gone", event.error.data[0]);
    }
  });

  player.addEventListener("error", (event) => {
    const err = event?.detail;
    if (isExpiryError(err)) {
      fireExpired(player, "gone", err.data[0]);
      return;
    }
    safeCall(onError, errorJson(err));
  });
  player.addEventListener("downloadfailed", (event) => {
    if (isMissingCaptions(event)) {
      safeCall(onError, errorJson(event.error, true));
    }
  });
  player.addEventListener("buffering", (event) => safeCall(onBuffering, Boolean(event?.buffering)));
  const variantChanged = () => safeCall(onVariantChanged, activeVariantJson(player));
  player.addEventListener("variantchanged", variantChanged);
  player.addEventListener("adaptation", variantChanged);
  return player;
}

// `optionsJson`: { url, mime, start, maxHeight, codec, audioLang, audioLabel, live, key }, where
// `key` is equal for loads that differ only in where they start.
// Resolves to "" once loaded, or to the error as JSON.
export async function loadShaka(player, optionsJson) {
  const options = JSON.parse(optionsJson);
  const state = playerState.get(player);
  let asset = options.url;
  if (state) {
    state.expiredFired = false;
    if (state.preload?.key === options.key) {
      const manager = state.preload.manager;
      state.preload = null;
      state.preloadUris.clear();
      asset = (await manager.catch(() => null)) || options.url;
    } else {
      dropPreload(state);
    }
    state.starting = true;
  }
  const start = Number(options.start);
  const startAt = Number.isFinite(start) && start > 0 ? start : null;
  try {
    if (Number(player.getLoadMode?.()) >= LOAD_MODE_MEDIA_SOURCE) {
      await player.unload();
    }
  } catch {
    /* load() unloads again on its own */
  }
  try {
    player.configure(startupConfig(options));
    await player.load(asset, startAt, options.mime || undefined);
    clampLiveEdge(player);
    return "";
  } catch (err) {
    if (err?.code !== SHAKA_LOAD_INTERRUPTED && isExpiryError(err)) {
      fireExpired(player, "gone");
    }
    return errorJson(err);
  }
}

// Shaka goes by the clock. Without this, "Live" leads to where there is nothing yet while a
// broadcast is late or interrupted, and playback stands still until it has caught up.
function clampLiveEdge(player) {
  try {
    if (player.isDynamic()) {
      player.getManifest().presentationTimeline.setClampLiveEdgeToSegments(true);
    }
  } catch {
    /* not a public part of Shaka */
  }
}

// Fetches manifest and first segments of the video expected next (same options as
// `loadShaka`). Starts at the quality that is playing now, since that is what fits.
export function preloadShaka(player, optionsJson) {
  const state = playerState.get(player);
  const options = JSON.parse(optionsJson);
  if (!state || state.preload?.key === options.key || Number(player.getLoadMode?.()) !== LOAD_MODE_MEDIA_SOURCE) {
    return;
  }
  dropPreload(state);
  const config = player.getConfiguration();
  const wanted = startupConfig(options);
  const playing = player.getVariantTracks().find((t) => t.active)?.height || 0;
  Object.assign(config.abr, wanted.abr);
  config.abr.restrictions = {
    ...player.getConfiguration().abr.restrictions,
    maxHeight: Math.min(wanted.abr.restrictions.maxHeight, playing || Infinity),
  };
  config.manifest.dash.ignoreMinBufferTime = wanted.manifest.dash.ignoreMinBufferTime;
  config.streaming.rebufferingGoal = 0;
  config.streaming.dontChooseCodecs = wanted.streaming.dontChooseCodecs;
  config.preferredAudio = wanted.preferredAudio;
  config.preferredVideo = wanted.preferredVideo;
  const start = Number(options.start);
  // The entry exists before the first request, so the request filter recognises it.
  state.preload = { key: options.key, manager: Promise.resolve(null) };
  state.preload.manager = player
    .preload(options.url, Number.isFinite(start) && start > 0 ? start : null, options.mime || undefined, config)
    .catch(() => null);
}

export function dropShakaPreload(player) {
  dropPreload(playerState.get(player));
}

// Continues a stream that stopped after an error, without loading it again.
export function resumeShaka(player) {
  try {
    return Boolean(player.retryStreaming(0));
  } catch {
    return false;
  }
}

export function setShakaBuffer(player, goalSecs, behindSecs) {
  try {
    player.configure({ streaming: { bufferingGoal: goalSecs, bufferBehind: behindSecs } });
  } catch {
    /* ignore */
  }
}

// { live, start, end, native } of the seekable window; "" while nothing is loaded.
export function shakaWindowJson(player) {
  try {
    const mode = Number(player.getLoadMode());
    if (mode !== LOAD_MODE_MEDIA_SOURCE && mode !== LOAD_MODE_SRC_EQUALS) {
      return "";
    }
    const live = Boolean(player.isDynamic());
    const range = player.seekRange();
    let end = range.end;
    if (!live && mode === LOAD_MODE_MEDIA_SOURCE) {
      // Infinite after a broadcast has ended, until the last segment is buffered.
      const duration = player.getMediaElement()?.duration;
      end = Number.isFinite(duration) ? Math.min(end, duration) : end;
    }
    return JSON.stringify({ live, start: range.start, end, native: mode === LOAD_MODE_SRC_EQUALS });
  } catch {
    return "";
  }
}

export function rememberBandwidth(player) {
  try {
    const bps = Number(player.getStats().estimatedBandwidth);
    if (Number(player.getLoadMode()) === LOAD_MODE_MEDIA_SOURCE && Number.isFinite(bps) && bps > 0) {
      const saved = { bps: Math.round(bps), at: Date.now(), link: connectionType() };
      window.localStorage.setItem(BANDWIDTH_KEY, JSON.stringify(saved));
    }
  } catch {
    /* storage may be blocked */
  }
}

export function linkHintsJson() {
  const link = navigator.connection;
  return JSON.stringify({ saveData: Boolean(link?.saveData), effectiveType: String(link?.effectiveType || "") });
}

// Runs `callback` when the browser has nothing better to do (Safari: after a short while).
export function whenIdle(callback) {
  if (typeof window.requestIdleCallback === "function") {
    window.requestIdleCallback(() => safeCall(callback), { timeout: 1500 });
  } else {
    window.setTimeout(() => safeCall(callback), 400);
  }
}

export async function unloadShaka(player) {
  const state = playerState.get(player);
  if (state) {
    state.expiredFired = false;
    dropPreload(state);
  }
  try {
    await player.unload();
  } catch {
    /* already unloaded */
  }
}

export function listShakaVariantsJson(player) {
  try {
    return JSON.stringify(player.getVariantTracks().map(toVariantInfo));
  } catch {
    return "[]";
  }
}

export function selectShakaVariant(player, variantId) {
  try {
    const track = player.getVariantTracks().find((t) => Number(t.id) === Number(variantId));
    if (!track) {
      return false;
    }
    player.configure({ abr: { enabled: false } });
    player.selectVariantTrack(track, /* clearBuffer= */ true, QUALITY_SWITCH_MARGIN_SECS);
    return true;
  } catch {
    return false;
  }
}

export function setShakaAbr(player, enabled, maxHeight) {
  try {
    player.configure({ abr: { enabled: Boolean(enabled), restrictions: { maxHeight: heightCap(maxHeight) } } });
  } catch {
    /* ignore */
  }
}

export function selectShakaAudioLang(player, lang, label) {
  const wantedLang = normLang(lang);
  const wantedLabel = normLabel(label);
  if (!wantedLang && !wantedLabel) {
    return false;
  }
  try {
    const tracks = player.getAudioTracks();
    if (!tracks.length) {
      return false;
    }
    const active = tracks.find((t) => t.active) || null;
    const activeCodec = active?.codecs || "";
    const pickBest = (candidates) => {
      if (!candidates.length) {
        return null;
      }
      if (activeCodec) {
        const sameCodec = candidates.find((t) => t.codecs === activeCodec);
        if (sameCodec) {
          return sameCodec;
        }
      }
      return candidates[0];
    };
    const isMain = (t) => Array.isArray(t.roles) && t.roles.includes("main");
    const labelEq = (t) => Boolean(wantedLabel) && normLabel(t.label) === wantedLabel;
    const exactLang = (t) => Boolean(wantedLang) && normLang(t.language) === wantedLang;
    const nearLang = (t) => Boolean(wantedLang) && langMatches(t.language, wantedLang);

    const tiers = wantedLabel
      ? [
          tracks.filter((t) => exactLang(t) && labelEq(t)),
          tracks.filter((t) => nearLang(t) && labelEq(t)),
          tracks.filter((t) => labelEq(t)),
          tracks.filter((t) => exactLang(t) && isMain(t)),
          tracks.filter((t) => exactLang(t)),
          tracks.filter((t) => nearLang(t) && isMain(t)),
          tracks.filter((t) => nearLang(t)),
        ]
      : [
          tracks.filter((t) => exactLang(t) && isMain(t)),
          tracks.filter((t) => exactLang(t)),
          tracks.filter((t) => nearLang(t) && isMain(t)),
          tracks.filter((t) => nearLang(t)),
        ];

    let chosen = null;
    for (const tier of tiers) {
      chosen = pickBest(tier);
      if (chosen) {
        break;
      }
    }
    if (!chosen) {
      return false;
    }
    if (chosen.active) {
      return true;
    }
    player.selectAudioTrack(chosen);
    return true;
  } catch {
    return false;
  }
}

export function listShakaTextTracksJson(player) {
  try {
    const tracks = player.getTextTracks().map((t) => ({
      id: Number(t.id),
      language: String(t.language || ""),
      label: String(t.label || ""),
      kind: String(t.kind || ""),
      active: Boolean(t.active),
      forced: Boolean(t.forced),
    }));
    return JSON.stringify(tracks);
  } catch {
    return "[]";
  }
}

// Side-loads a WebVTT caption track (`TubeCaptionTrack.vtt_url`) into the native displayer.
export async function addShakaTextTrack(player, vttUrl, lang, label) {
  try {
    await player.addTextTrackAsync(vttUrl, String(lang || "und"), "subtitles", "text/vtt", "", String(label || ""));
    return true;
  } catch {
    return false;
  }
}

// Empty `langOrEmpty` disables captions (`selectTextTrack(null)` hides the native track).
export function selectShakaTextTrack(player, langOrEmpty) {
  try {
    const wanted = normLang(langOrEmpty);
    if (!wanted) {
      player.selectTextTrack(null);
      return true;
    }
    const tracks = player.getTextTracks();
    const track = tracks.find((t) => normLang(t.language) === wanted) ?? tracks.find((t) => langMatches(t.language, wanted));
    if (!track) {
      return false;
    }
    player.selectTextTrack(track);
    return true;
  } catch {
    return false;
  }
}

export async function destroyShaka(player) {
  dropPreload(playerState.get(player));
  playerState.delete(player);
  try {
    await player.destroy();
  } catch {
    /* already destroyed */
  }
}

export async function requestVideoPip(video) {
  if (!video) {
    return false;
  }
  try {
    if (document.pictureInPictureEnabled && !video.disablePictureInPicture && typeof video.requestPictureInPicture === "function") {
      await video.requestPictureInPicture();
      return true;
    }
    if (typeof video.webkitSupportsPresentationMode === "function" && video.webkitSupportsPresentationMode("picture-in-picture")) {
      video.webkitSetPresentationMode("picture-in-picture");
      webkitPipVideo = video;
      return true;
    }
  } catch {
    /* user gesture required or PiP disallowed */
  }
  return false;
}

export async function exitVideoPip() {
  try {
    if (document.pictureInPictureElement && typeof document.exitPictureInPicture === "function") {
      await document.exitPictureInPicture();
      return true;
    }
    if (webkitPipVideo?.webkitPresentationMode === "picture-in-picture") {
      webkitPipVideo.webkitSetPresentationMode("inline");
      webkitPipVideo = null;
      return true;
    }
  } catch {
    /* ignore */
  }
  return false;
}

export function isInPip() {
  return Boolean(document.pictureInPictureElement) || webkitPipVideo?.webkitPresentationMode === "picture-in-picture";
}

// Element fullscreen on the dock container; falls back to iPhone `webkitEnterFullscreen` on <video>.
export async function enterFullscreen(container, video) {
  const target = container || video;
  try {
    if (target && typeof target.requestFullscreen === "function") {
      await target.requestFullscreen({ navigationUI: "hide" });
      return true;
    }
    if (target && typeof target.webkitRequestFullscreen === "function") {
      target.webkitRequestFullscreen();
      return true;
    }
  } catch {
    /* fall through to native video fullscreen */
  }
  if (video && typeof video.webkitEnterFullscreen === "function") {
    try {
      video.webkitEnterFullscreen();
      webkitFullscreenVideo = video;
      return true;
    } catch {
      return false;
    }
  }
  return false;
}

export async function exitFullscreen() {
  try {
    if (document.fullscreenElement && typeof document.exitFullscreen === "function") {
      await document.exitFullscreen();
      return true;
    }
    if (document.webkitFullscreenElement && typeof document.webkitExitFullscreen === "function") {
      document.webkitExitFullscreen();
      return true;
    }
    if (webkitFullscreenVideo?.webkitDisplayingFullscreen) {
      webkitFullscreenVideo.webkitExitFullscreen();
      webkitFullscreenVideo = null;
      return true;
    }
  } catch {
    /* ignore */
  }
  return false;
}

// `onPrev` / `onNext` may be `undefined` so the OS hides those transport buttons.
export function setTubeMediaSession(title, artist, artworkUrl, onPlay, onPause, onSeekBackward, onSeekForward, onPrev, onNext, onSeekTo) {
  const ms = navigator?.mediaSession;
  if (!ms) {
    return;
  }
  try {
    if (typeof window.MediaMetadata === "function") {
      const artwork = artworkUrl ? [{ src: new URL(artworkUrl, window.location.origin).href }] : [];
      ms.metadata = new window.MediaMetadata({ title: title || "", artist: artist || "", album: "", artwork });
    }
  } catch {
    /* ignore */
  }
  try {
    // Music and Jellyfin declare a state; YouTube lets the browser infer it from the element.
    // Without this reset a state they left behind would outlive YouTube's own pause.
    ms.playbackState = "none";
  } catch {
    /* ignore */
  }
  const optional = (fn, wrap) => (typeof fn === "function" ? wrap : null);
  const handlers = {
    play: optional(onPlay, () => safeCall(onPlay)),
    pause: optional(onPause, () => safeCall(onPause)),
    seekbackward: optional(onSeekBackward, (d) => safeCall(onSeekBackward, Number(d?.seekOffset) || 10)),
    seekforward: optional(onSeekForward, (d) => safeCall(onSeekForward, Number(d?.seekOffset) || 10)),
    seekto: optional(onSeekTo, (d) => {
      if (Number.isFinite(d?.seekTime)) {
        safeCall(onSeekTo, d.seekTime);
      }
    }),
    previoustrack: optional(onPrev, () => safeCall(onPrev)),
    nexttrack: optional(onNext, () => safeCall(onNext)),
  };
  for (const action of MEDIA_ACTIONS) {
    try {
      ms.setActionHandler(action, handlers[action] ?? null);
    } catch {
      /* unsupported action on this browser */
    }
  }
}

export function updateTubePositionState(duration, playbackRate, position) {
  const ms = navigator?.mediaSession;
  if (!ms || typeof ms.setPositionState !== "function" || !Number.isFinite(duration) || duration <= 0 || !Number.isFinite(position)) {
    return;
  }
  const rate = Number.isFinite(playbackRate) && playbackRate > 0 ? playbackRate : 1;
  try {
    ms.setPositionState({ duration, playbackRate: rate, position: Math.min(Math.max(0, position), duration) });
  } catch {
    /* ignore */
  }
}

// A broadcast has no length: the system player shows it as live instead of a made-up position.
export function setLivePositionState() {
  const ms = navigator?.mediaSession;
  if (!ms || typeof ms.setPositionState !== "function") {
    return;
  }
  try {
    ms.setPositionState({ duration: Infinity, playbackRate: 1, position: 0 });
  } catch {
    try {
      ms.setPositionState();
    } catch {
      /* ignore */
    }
  }
}

export function clearTubeMediaSession() {
  const ms = navigator?.mediaSession;
  if (!ms) {
    return;
  }
  for (const action of MEDIA_ACTIONS) {
    try {
      ms.setActionHandler(action, null);
    } catch {
      /* ignore */
    }
  }
  try {
    ms.metadata = null;
    ms.playbackState = "none";
  } catch {
    /* ignore */
  }
}

// Returns `true` when the browser queued the beacon; `false` when it fell back to keepalive fetch.
export function sendBeaconText(url, textPayload) {
  const body = String(textPayload ?? "");
  try {
    if (typeof navigator?.sendBeacon === "function" && navigator.sendBeacon(url, new Blob([body], { type: "text/plain;charset=UTF-8" }))) {
      return true;
    }
  } catch {
    /* fall through to keepalive fetch */
  }
  try {
    fetch(url, { method: "POST", body, keepalive: true, credentials: "same-origin" }).catch(() => {});
  } catch {
    /* ignore unload network errors */
  }
  return false;
}
