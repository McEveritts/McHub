// Thin JS bridge for McHub's native YouTube frontend (`crates/mchub-web/src/tube/bridge.rs`).
//
// Strict CSP: no eval, no new Function, no inline style writes, no innerHTML, no blob: workers.
// Shaka Player 5.3.8 is loaded lazily through a same-origin <script> element (`script-src 'self'`).
//
// `player.setVideoContainer()` is deliberately NEVER called, so Shaka keeps its
// NativeTextDisplayer: captions are native <video> TextTrack/VTTCue cues (styled via `video::cue`)
// that keep rendering in iPhone native fullscreen and Picture-in-Picture.

export const API_VERSION = 2;

const SHAKA_URL = "/player/vendor/shaka-player-5.3.8/shaka-player.compiled.js";
const REEXTRACT_HEADER = "x-tube-reextract";
const HTTP_GONE = 410;
const SHAKA_BAD_HTTP_STATUS = 1001;
const SHAKA_LOAD_INTERRUPTED = 7000;
const LOAD_MODE_MEDIA_SOURCE = 2;
const MEDIA_ACTIONS = ["play", "pause", "seekbackward", "seekforward", "seekto", "previoustrack", "nexttrack"];

let shakaPromise = null;
let polyfillsInstalled = false;
let webkitPipVideo = null;
let webkitFullscreenVideo = null;
// Per-player bridge state (`onExpired` callback + once-per-load latch). Never exposed to Rust.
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

function fireExpired(player, reason) {
  const state = playerState.get(player);
  if (!state || state.expiredFired) {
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
      return ["vp09", "vp9"];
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
  await player.attach(video);
  playerState.set(player, { onExpired, expiredFired: false });
  player.configure({
    abr: { enabled: true, restrictToElementSize: true },
    streaming: { retryParameters: { maxAttempts: 4 } },
  });

  const net = player.getNetworkingEngine();
  net.registerResponseFilter((_type, response) => {
    const status = Number(response?.status || 0);
    if (status === HTTP_GONE) {
      fireExpired(player, "gone");
    } else if (headerValue(response?.headers, REEXTRACT_HEADER) === "1") {
      fireExpired(player, "reextract");
    }
  });
  // Shaka only runs response filters on 2xx responses; a 410 surfaces as a cancelable retry.
  // Cancel it so an expired googlevideo URL is re-extracted instead of retried 4 times.
  net.addEventListener("retry", (event) => {
    if (isExpiryError(event?.error)) {
      event.preventDefault();
      fireExpired(player, "gone");
    }
  });

  player.addEventListener("error", (event) => {
    const err = event?.detail;
    if (isExpiryError(err)) {
      fireExpired(player, "gone");
      return;
    }
    safeCall(onError, Number(err?.code ?? 0), Number(err?.severity ?? 2), describeError(err));
  });
  player.addEventListener("buffering", (event) => safeCall(onBuffering, Boolean(event?.buffering)));
  const variantChanged = () => safeCall(onVariantChanged, activeVariantJson(player));
  player.addEventListener("variantchanged", variantChanged);
  player.addEventListener("adaptation", variantChanged);
  return player;
}

export async function loadShaka(player, manifestUrl, startSec, maxHeight, preferredCodec, preferredAudioLang, preferredAudioLabel) {
  const state = playerState.get(player);
  if (state) {
    state.expiredFired = false;
  }
  try {
    if (Number(player.getLoadMode?.()) >= LOAD_MODE_MEDIA_SOURCE) {
      await player.unload();
    }
  } catch {
    /* load() unloads again on its own */
  }
  const codecs = codecPrefixes(preferredCodec);
  player.configure({
    abr: { enabled: true, restrictions: { maxHeight: heightCap(maxHeight) } },
    preferredAudio: buildPreferredAudio(preferredAudioLang, preferredAudioLabel),
    preferredVideo: (codecs.length ? codecs : [""]).map((codec) => ({
      label: "", role: "", language: "", codec, hdrLevel: "AUTO", layout: "",
    })),
  });
  const start = Number(startSec);
  try {
    await player.load(manifestUrl, Number.isFinite(start) && start > 0 ? start : null);
  } catch (err) {
    if (err?.code === SHAKA_LOAD_INTERRUPTED) {
      return; // superseded by a newer load
    }
    if (isExpiryError(err)) {
      fireExpired(player, "gone");
    }
    throw new Error(describeError(err));
  }
}

export async function unloadShaka(player) {
  const state = playerState.get(player);
  if (state) {
    state.expiredFired = false;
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
    player.selectVariantTrack(track, /* clearBuffer= */ true);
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
      ms.setActionHandler(action, handlers[action]);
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
