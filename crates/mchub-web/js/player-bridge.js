// Thin JS bridge for McHub's native video player (`crates/mchub-web/src/player/bridge.rs`).
// Vendored runtimes are imported lazily from absolute `/player/vendor/...` paths only when a
// stream or subtitle track actually needs them. No `eval`, no `new Function`, no `blob:` workers.

const HLS_MODULE_URL = "/player/vendor/hls.js-1.7.5/hls.min.mjs";
const HLS_WORKER_URL = "/player/vendor/hls.js-1.7.5/hls.worker.js";

const JASSUB_BASE = "/player/vendor/jassub-2.5.38";
const JASSUB_MODULE_URL = `${JASSUB_BASE}/jassub.mjs`;
const JASSUB_WORKER_URL = `${JASSUB_BASE}/jassub-worker.js`;
const JASSUB_WASM_URL = `${JASSUB_BASE}/wasm/jassub-worker.wasm`;
const JASSUB_MODERN_WASM_URL = `${JASSUB_BASE}/wasm/jassub-worker-modern.wasm`;
const JASSUB_WASM_WORKER_URL = `${JASSUB_BASE}/wasm/jassub-worker.js`;
const JASSUB_MODERN_WASM_WORKER_URL = `${JASSUB_BASE}/wasm/jassub-worker-modern.js`;
const JASSUB_DEFAULT_FONT_URL = `${JASSUB_BASE}/default.woff2`;

const LIBBITSUB_MODULE_URL = "/player/vendor/libbitsub-1.13.3/libbitsub.mjs";
const IOS_TRACK_ATTR = "data-mchub-ios-track";

let hlsModulePromise = null;
let jassubModulePromise = null;
let libbitsubModulePromise = null;
let wakeLockSentinel = null;
let wakeLockWanted = false;
let wakeLockSeq = 0;
let wakeLockInFlight = false;

function absUrl(path) {
  return new URL(path, window.location.origin).href;
}

function checkCurrent(isCurrent) {
  if (typeof isCurrent !== "function") {
    return true;
  }
  try {
    return Boolean(isCurrent());
  } catch {
    return false;
  }
}

function loadHlsModule() {
  if (!hlsModulePromise) {
    hlsModulePromise = import(HLS_MODULE_URL)
      .then((m) => m.default ?? m)
      .catch((err) => {
        hlsModulePromise = null;
        throw err;
      });
  }
  return hlsModulePromise;
}

function loadJassubModule() {
  if (!jassubModulePromise) {
    jassubModulePromise = import(JASSUB_MODULE_URL)
      .then((m) => m.default ?? m)
      .catch((err) => {
        jassubModulePromise = null;
        throw err;
      });
  }
  return jassubModulePromise;
}

function loadLibbitsubModule() {
  if (!libbitsubModulePromise) {
    libbitsubModulePromise = import(LIBBITSUB_MODULE_URL).catch((err) => {
      libbitsubModulePromise = null;
      throw err;
    });
  }
  return libbitsubModulePromise;
}

function parseErrorCode(text) {
  if (typeof text !== "string" || !text.startsWith("{")) {
    return "";
  }
  try {
    const parsed = JSON.parse(text);
    return typeof parsed?.code === "string" ? parsed.code : "";
  } catch {
    return "";
  }
}

function extractHlsApiCode(data) {
  const candidates = [];
  if (typeof data?.response?.data === "string") {
    candidates.push(data.response.data);
  }
  try {
    const nd = data?.networkDetails;
    if (nd) {
      if (
        (!nd.responseType || nd.responseType === "text") &&
        typeof nd.responseText === "string"
      ) {
        candidates.push(nd.responseText);
      } else if (
        nd.response instanceof ArrayBuffer &&
        nd.response.byteLength > 0 &&
        nd.response.byteLength <= 4096
      ) {
        candidates.push(new TextDecoder().decode(nd.response));
      }
    }
  } catch {
    /* ignore InvalidStateError or decode failures */
  }
  if (typeof data?.response?.text === "string") {
    candidates.push(data.response.text);
  }
  for (const text of candidates) {
    const code = parseErrorCode(text);
    if (code) {
      return code;
    }
  }
  return "";
}

function swapFreshCanvas(canvas) {
  if (!canvas || !canvas.isConnected || !canvas.parentNode) {
    return null;
  }
  const fresh = canvas.cloneNode(false);
  fresh.removeAttribute("style");
  fresh.removeAttribute("width");
  fresh.removeAttribute("height");
  canvas.parentNode.insertBefore(fresh, canvas);
  return fresh;
}

export function replaceCanvas(canvas) {
  const fresh = swapFreshCanvas(canvas);
  if (fresh && canvas) {
    canvas.remove();
  }
  return fresh;
}

// ---------------------------------------------------------------------------
// Capability helpers
// ---------------------------------------------------------------------------

export function hasMediaSource() {
  return (
    typeof window !== "undefined" &&
    typeof window.MediaSource !== "undefined" &&
    typeof window.MediaSource.isTypeSupported === "function"
  );
}

export function hasManagedMediaSource() {
  return (
    typeof window !== "undefined" &&
    typeof window.ManagedMediaSource !== "undefined" &&
    typeof window.ManagedMediaSource.isTypeSupported === "function"
  );
}

export function mseIsTypeSupported(mime) {
  try {
    if (hasMediaSource()) {
      return Boolean(window.MediaSource.isTypeSupported(mime));
    }
    if (hasManagedMediaSource()) {
      return Boolean(window.ManagedMediaSource.isTypeSupported(mime));
    }
  } catch {
    return false;
  }
  return false;
}

export function hasAudioTracks(video) {
  return Boolean(video && "audioTracks" in video && video.audioTracks != null);
}

export function listNativeAudioTracksJson(video) {
  if (!hasAudioTracks(video)) {
    return "";
  }
  try {
    const tracks = video.audioTracks;
    if (!tracks || tracks.length <= 1) {
      return "";
    }
    const out = [];
    for (let i = 0; i < tracks.length; i += 1) {
      const t = tracks[i];
      out.push({
        language: typeof t?.language === "string" ? t.language : "",
        label: typeof t?.label === "string" ? t.label : "",
      });
    }
    return JSON.stringify(out);
  } catch {
    return "";
  }
}

export function selectNativeAudioTrack(video, ordinal, expectedCount) {
  if (!hasAudioTracks(video)) {
    return false;
  }
  const tracks = video.audioTracks;
  if (
    !tracks ||
    tracks.length <= 1 ||
    tracks.length !== expectedCount ||
    ordinal < 0 ||
    ordinal >= tracks.length
  ) {
    return false;
  }
  for (let i = 0; i < tracks.length; i += 1) {
    tracks[i].enabled = i === ordinal;
  }
  return true;
}

export async function decodingInfoSupported(configsJson, timeoutMs) {
  let configs;
  try {
    configs = JSON.parse(configsJson);
  } catch {
    return "[]";
  }
  if (!Array.isArray(configs) || configs.length === 0) {
    return "[]";
  }
  const mc = navigator?.mediaCapabilities;
  if (!mc || typeof mc.decodingInfo !== "function") {
    return JSON.stringify(configs.map(() => false));
  }
  const results = configs.map(() => false);
  const probes = Promise.all(
    configs.map(async (cfg, idx) => {
      try {
        const info = await mc.decodingInfo(cfg);
        results[idx] = Boolean(info?.supported);
      } catch {
        results[idx] = false;
      }
    }),
  );
  let timer = null;
  const timeout = new Promise((resolve) => {
    timer = window.setTimeout(resolve, Math.max(10, timeoutMs | 0));
  });
  await Promise.race([probes, timeout]);
  if (timer !== null) {
    window.clearTimeout(timer);
  }
  return JSON.stringify(results);
}

export function getUaChInfoJson() {
  try {
    const uad = navigator?.userAgentData;
    if (!uad) {
      return "";
    }
    const brands = Array.isArray(uad.brands)
      ? uad.brands.map((b) => String(b?.brand ?? "")).filter(Boolean)
      : [];
    return JSON.stringify({
      brands,
      mobile: Boolean(uad.mobile),
      platform: typeof uad.platform === "string" ? uad.platform : "",
    });
  } catch {
    return "";
  }
}

export function maxTouchPoints() {
  return Number(navigator?.maxTouchPoints || 0);
}

export function hasWebAssembly() {
  return (
    typeof WebAssembly === "object" &&
    typeof WebAssembly.validate === "function"
  );
}

export function hasOffscreenCanvas() {
  return (
    typeof Worker !== "undefined" &&
    typeof OffscreenCanvas !== "undefined" &&
    typeof HTMLCanvasElement !== "undefined" &&
    typeof HTMLCanvasElement.prototype.transferControlToOffscreen === "function"
  );
}

// ---------------------------------------------------------------------------
// hls.js lifecycle
// ---------------------------------------------------------------------------

export async function attachHls(
  video,
  url,
  startPosition,
  isLive,
  isCurrent,
  onManifestParsed,
  onLevelSwitched,
  onBandwidth,
  onError,
) {
  const Hls = await loadHlsModule().catch((err) => {
    if (!checkCurrent(isCurrent)) {
      return undefined;
    }
    throw err;
  });
  if (!checkCurrent(isCurrent)) {
    return null;
  }
  if (!Hls || typeof Hls.isSupported !== "function" || !Hls.isSupported()) {
    return null;
  }
  const hls = new Hls({
    enableWorker: true,
    workerPath: absUrl(HLS_WORKER_URL),
    startPosition: isLive ? -1 : startPosition >= 0 ? startPosition : -1,
    maxBufferLength: 30,
    backBufferLength: 90,
    // One 20 s manifest attempt with no internal retries: the engine owns manifest retries
    // (bounded `loadSource` backoff, then one renegotiation), so a slow or failing manifest
    // reaches it as a fatal error instead of being retried behind its load watchdog.
    manifestLoadPolicy: {
      default: {
        maxTimeToFirstByteMs: 20000,
        maxLoadTimeMs: 20000,
        timeoutRetry: { maxNumRetry: 0, retryDelayMs: 0, maxRetryDelayMs: 0 },
        errorRetry: { maxNumRetry: 0, retryDelayMs: 0, maxRetryDelayMs: 0 },
      },
    },
    fragLoadingTimeOut: 60000,
    lowLatencyMode: false,
    xhrSetup(xhr) {
      xhr.withCredentials = true;
    },
  });

  hls.on(Hls.Events.MANIFEST_PARSED, () => {
    try {
      onManifestParsed();
    } catch {
      /* ignore dropped listener */
    }
  });

  hls.on(Hls.Events.LEVEL_SWITCHED, (_event, data) => {
    try {
      const level = hls.levels?.[data?.level];
      const width = Number(level?.width || 0);
      const height = Number(level?.height || 0);
      const bitrate = Number(level?.bitrate || 0);
      onLevelSwitched(width, height, bitrate);
    } catch {
      /* ignore */
    }
  });

  hls.on(Hls.Events.FRAG_LOADED, () => {
    try {
      const bw = Number(hls.bandwidthEstimate);
      onBandwidth(Number.isFinite(bw) && bw > 0 ? bw : -1);
    } catch {
      /* ignore */
    }
  });

  hls.on(Hls.Events.ERROR, (_event, data) => {
    try {
      const fatal = Boolean(data?.fatal);
      const errType = String(data?.type ?? "");
      const details = String(data?.details ?? "");
      const statusCode = Number(data?.response?.code || 0);
      const apiCode = extractHlsApiCode(data);
      onError(fatal, errType, details, statusCode, apiCode);
    } catch {
      /* ignore */
    }
  });

  hls.loadSource(url);
  hls.attachMedia(video);
  return hls;
}

export function hlsLoadSource(hls, url) {
  try {
    hls?.loadSource(url);
  } catch {
    /* ignore */
  }
}

export function hlsStartLoad(hls) {
  try {
    hls?.startLoad();
  } catch {
    /* ignore */
  }
}

export function hlsRecoverMediaError(hls) {
  try {
    hls?.recoverMediaError();
  } catch {
    /* ignore */
  }
}

export function hlsSwapAudioCodec(hls) {
  try {
    hls?.swapAudioCodec();
  } catch {
    /* ignore */
  }
}

export function hlsLiveSyncPosition(hls) {
  try {
    const pos = Number(hls?.liveSyncPosition);
    return Number.isFinite(pos) && pos >= 0 ? pos : -1;
  } catch {
    return -1;
  }
}

export function destroyHls(hls) {
  try {
    hls?.destroy();
  } catch {
    /* ignore */
  }
}

// ---------------------------------------------------------------------------
// jassub (ASS/SSA subtitles)
// ---------------------------------------------------------------------------

export async function createJassub(video, canvas, subUrl, fontsJson, timeOffset, isCurrent) {
  const JASSUB = await loadJassubModule().catch((err) => {
    if (!checkCurrent(isCurrent)) {
      return undefined;
    }
    throw err;
  });
  if (!checkCurrent(isCurrent)) {
    return null;
  }
  let fontList = [];
  try {
    const parsed = JSON.parse(fontsJson);
    if (Array.isArray(parsed)) {
      fontList = parsed.filter((u) => typeof u === "string" && u.length > 0).map(absUrl);
    }
  } catch {
    fontList = [];
  }
  const defaultFontUrl = absUrl(JASSUB_DEFAULT_FONT_URL);
  if (!fontList.includes(defaultFontUrl)) {
    fontList.push(defaultFontUrl);
  }

  let activeCanvas = canvas;
  if (!activeCanvas || !activeCanvas.isConnected) {
    return null;
  }
  if (activeCanvas.__mchubTransferred) {
    const fresh = swapFreshCanvas(activeCanvas);
    if (!fresh) {
      return null;
    }
    activeCanvas.remove();
    activeCanvas = fresh;
  }
  activeCanvas.__mchubTransferred = true;

  const instance = new JASSUB({
    video,
    canvas: activeCanvas,
    subUrl: absUrl(subUrl),
    fonts: fontList,
    availableFonts: { "liberation sans": defaultFontUrl },
    defaultFont: "liberation sans",
    queryFonts: false,
    workerUrl: absUrl(JASSUB_WORKER_URL),
    wasmUrl: absUrl(JASSUB_WASM_URL),
    modernWasmUrl: absUrl(JASSUB_MODERN_WASM_URL),
    wasmWorkerUrl: absUrl(JASSUB_WASM_WORKER_URL),
    modernWasmWorkerUrl: absUrl(JASSUB_MODERN_WASM_WORKER_URL),
    timeOffset: Number.isFinite(timeOffset) ? timeOffset : 0,
  });

  try {
    await instance.ready;
  } catch (err) {
    const replacement = swapFreshCanvas(activeCanvas);
    if (replacement && activeCanvas) {
      activeCanvas.remove();
    }
    try {
      await instance.destroy();
    } catch {
      /* ignore cleanup error */
    }
    const wrapped = err instanceof Error ? err : new Error(String(err));
    wrapped.replacementCanvas = replacement;
    throw wrapped;
  }

  const handle = { instance, video, canvas: activeCanvas, destroyed: false };
  if (checkCurrent(isCurrent) && video.videoWidth > 0 && video.videoHeight > 0) {
    try {
      await instance.resize(true);
      if (checkCurrent(isCurrent)) {
        await instance.manualRender(
          {
            expectedDisplayTime: performance.now(),
            mediaTime: video.currentTime || 0,
            width: video.videoWidth,
            height: video.videoHeight,
          },
          true,
        );
      }
    } catch {
      /* ignore initial repaint race */
    }
  }
  return handle;
}

export function jassubCanvas(handle) {
  return handle?.canvas ?? null;
}

export function extractReplacementCanvas(err) {
  return err?.replacementCanvas ?? null;
}

export async function playVideo(video) {
  if (!video) {
    return "";
  }
  try {
    await video.play();
    return "";
  } catch (err) {
    return typeof err?.name === "string" ? err.name : "Error";
  }
}

export function setJassubTimeOffset(handle, timeOffset) {
  if (!handle || handle.destroyed || !handle.instance) {
    return;
  }
  handle.instance.timeOffset = Number.isFinite(timeOffset) ? timeOffset : 0;
  const video = handle.video;
  if (video && video.videoWidth > 0 && video.videoHeight > 0) {
    handle.instance
      .manualRender(
        {
          expectedDisplayTime: performance.now(),
          mediaTime: video.currentTime || 0,
          width: video.videoWidth,
          height: video.videoHeight,
        },
        true,
      )
      .catch(() => {});
  }
}

export function resizeJassub(handle, forceRepaint, left, top, width, height) {
  if (!handle || handle.destroyed || !handle.instance || !handle.canvas) {
    return;
  }
  const canvas = handle.canvas;
  const applyBox = () => {
    if (width > 0 && height > 0) {
      canvas.style.setProperty("left", `${left}px`);
      canvas.style.setProperty("top", `${top}px`);
      canvas.style.setProperty("width", `${Math.round(width)}px`);
      canvas.style.setProperty("height", `${Math.round(height)}px`);
    }
  };
  applyBox();
  const dpr = window.devicePixelRatio || 1;
  const rw = width > 0 ? Math.round(width * dpr) : 0;
  const rh = height > 0 ? Math.round(height * dpr) : 0;
  handle.instance
    .resize(Boolean(forceRepaint), rw, rh)
    .then(applyBox)
    .catch(() => {});
}

export function destroyJassub(handle) {
  if (!handle || handle.destroyed) {
    return null;
  }
  handle.destroyed = true;
  const oldCanvas = handle.canvas;
  const replacement = swapFreshCanvas(oldCanvas);
  if (replacement && oldCanvas) {
    oldCanvas.remove();
  }
  try {
    Promise.resolve(handle.instance?.destroy()).catch(() => {});
  } catch {
    /* ignore */
  }
  return replacement;
}

// ---------------------------------------------------------------------------
// libbitsub (PGS / VobSub / DVB bitmap subtitles)
// ---------------------------------------------------------------------------

async function sniffMatroskaSub(url) {
  try {
    const resp = await fetch(url, {
      method: "GET",
      credentials: "include",
      headers: { Range: "bytes=0-3" },
    });
    if (!resp.ok) {
      if (resp.body && typeof resp.body.cancel === "function") {
        resp.body.cancel().catch(() => {});
      }
      return false;
    }
    let buf;
    if (resp.status === 206) {
      buf = new Uint8Array(await resp.arrayBuffer());
    } else if (resp.body && typeof resp.body.getReader === "function") {
      const reader = resp.body.getReader();
      const bytes = new Uint8Array(4);
      let filled = 0;
      try {
        while (filled < 4) {
          const { value, done } = await reader.read();
          if (done || !value) {
            break;
          }
          const take = Math.min(4 - filled, value.byteLength);
          bytes.set(value.subarray(0, take), filled);
          filled += take;
        }
      } finally {
        reader.cancel().catch(() => {});
      }
      buf = bytes.subarray(0, filled);
    } else {
      if (resp.body && typeof resp.body.cancel === "function") {
        resp.body.cancel().catch(() => {});
      }
      return false;
    }
    return (
      buf.byteLength >= 4 &&
      buf[0] === 0x1a &&
      buf[1] === 0x45 &&
      buf[2] === 0xdf &&
      buf[3] === 0xa3
    );
  } catch {
    return false;
  }
}

export async function createBitmapSubtitle(
  format,
  video,
  canvas,
  subUrl,
  timeOffset,
  isCurrent,
  onLoaded,
  onError,
) {
  const lib = await loadLibbitsubModule().catch((err) => {
    if (!checkCurrent(isCurrent)) {
      return undefined;
    }
    throw err;
  });
  if (!checkCurrent(isCurrent) || !canvas || !canvas.isConnected) {
    return null;
  }
  const fullUrl = absUrl(subUrl);
  const opts = {
    video,
    canvas,
    timeOffset: Number.isFinite(timeOffset) ? timeOffset : 0,
    offscreenRender: false,
    onLoaded() {
      try {
        onLoaded();
      } catch {
        /* ignore */
      }
    },
    onError(err) {
      try {
        onError(String(err?.message ?? err ?? "bitmap subtitle error"));
      } catch {
        /* ignore */
      }
    },
  };

  let renderer;
  if (format === "vobsub") {
    const isMksSub = /\.sub($|\?)/i.test(fullUrl) && (await sniffMatroskaSub(fullUrl));
    if (!checkCurrent(isCurrent) || !canvas.isConnected) {
      return null;
    }
    if (isMksSub) {
      const resp = await fetch(fullUrl, { credentials: "include" });
      if (!checkCurrent(isCurrent) || !canvas.isConnected) {
        if (resp.body && typeof resp.body.cancel === "function") {
          resp.body.cancel().catch(() => {});
        }
        return null;
      }
      if (!resp.ok) {
        throw new Error(`HTTP ${resp.status} loading VobSub stream`);
      }
      opts.subContent = await resp.arrayBuffer();
      if (!checkCurrent(isCurrent) || !canvas.isConnected) {
        return null;
      }
      opts.fileName = "subtitle.mks";
    } else {
      opts.subUrl = fullUrl;
      if (/\.mks($|\?)/i.test(fullUrl)) {
        opts.fileName = "subtitle.mks";
      }
    }
    renderer = new lib.VobSubRenderer(opts);
  } else if (format === "dvb") {
    opts.subUrl = fullUrl;
    renderer = new lib.DvbRenderer(opts);
  } else {
    opts.subUrl = fullUrl;
    renderer = new lib.PgsRenderer(opts);
  }

  return { renderer, canvas, disposed: false };
}

export function setBitmapTimeOffset(handle, timeOffset) {
  if (!handle || handle.disposed || !handle.renderer) {
    return;
  }
  try {
    handle.renderer.timeOffset = Number.isFinite(timeOffset) ? timeOffset : 0;
  } catch {
    /* ignore */
  }
}

export function destroyBitmapSubtitle(handle) {
  if (!handle || handle.disposed) {
    return null;
  }
  handle.disposed = true;
  try {
    handle.renderer?.dispose();
  } catch {
    /* ignore */
  }
  const oldCanvas = handle.canvas;
  const replacement = swapFreshCanvas(oldCanvas);
  if (replacement && oldCanvas) {
    oldCanvas.remove();
  }
  return replacement;
}

// ---------------------------------------------------------------------------
// iOS native fullscreen <track> helper
// ---------------------------------------------------------------------------

export function setIosTextTrack(video, vttUrl, label, srclang, showing) {
  if (!video) {
    return;
  }
  const existing = video.querySelector(`track[${IOS_TRACK_ATTR}="1"]`);
  if (existing && existing.getAttribute("src") === vttUrl) {
    if (existing.track) {
      existing.track.mode = showing ? "showing" : "disabled";
    }
    return;
  }
  clearIosTextTracks(video);
  const track = document.createElement("track");
  track.kind = "subtitles";
  track.src = vttUrl;
  track.label = label || "Subtitles";
  if (srclang) {
    track.srclang = srclang;
  }
  track.setAttribute(IOS_TRACK_ATTR, "1");
  video.appendChild(track);
  if (track.track) {
    track.track.mode = showing ? "showing" : "disabled";
  }
}

export function updateIosTextTrackVisibility(video, showing) {
  if (!video) {
    return;
  }
  const tracks = video.querySelectorAll(`track[${IOS_TRACK_ATTR}="1"]`);
  for (const el of tracks) {
    if (el.track) {
      el.track.mode = showing ? "showing" : "disabled";
    }
  }
}

export function clearIosTextTracks(video) {
  if (!video) {
    return;
  }
  const tracks = video.querySelectorAll(`track[${IOS_TRACK_ATTR}="1"]`);
  for (const el of tracks) {
    if (el.track) {
      el.track.mode = "disabled";
    }
    el.remove();
  }
}

// ---------------------------------------------------------------------------
// Network / detach helpers
// ---------------------------------------------------------------------------

export function sendStopBeacon(url, jsonBody) {
  // Also hand the report to the controlling service worker (see public/sw.js): browsers without
  // service-worker static routing can drop keepalive requests a controlled page sends while it
  // unloads. A duplicate stop is a server-side no-op.
  try {
    const sw = navigator.serviceWorker && navigator.serviceWorker.controller;
    if (sw) {
      sw.postMessage({ type: "mchub-player-stop", url, body: jsonBody });
    }
  } catch {
    /* ignore */
  }
  try {
    if (navigator && typeof navigator.sendBeacon === "function") {
      const blob = new Blob([jsonBody], { type: "application/json" });
      if (navigator.sendBeacon(url, blob)) {
        return true;
      }
    }
  } catch {
    /* fall through to keepalive fetch */
  }
  try {
    fetch(url, {
      method: "POST",
      credentials: "include",
      keepalive: true,
      headers: { "Content-Type": "application/json" },
      body: jsonBody,
    }).catch(() => {});
  } catch {
    /* ignore unload network errors */
  }
  return false;
}

export async function probeMediaErrorJson(url) {
  try {
    const resp = await fetch(url, {
      method: "GET",
      credentials: "include",
      cache: "no-store",
      headers: { Range: "bytes=0-0" },
    });
    let code = "";
    if (!resp.ok) {
      const text = await resp.text();
      code = parseErrorCode(text);
    } else if (resp.body && typeof resp.body.cancel === "function") {
      resp.body.cancel().catch(() => {});
    }
    return JSON.stringify({ status: resp.status, code });
  } catch {
    return JSON.stringify({ status: 0, code: "network_error" });
  }
}

export function detachVideoElement(video) {
  if (!video) {
    return;
  }
  try {
    video.pause();
    video.removeAttribute("src");
    video.load();
  } catch {
    /* ignore */
  }
}

export function setDisableRemotePlayback(video, disabled) {
  if (!video) {
    return;
  }
  try {
    if ("disableRemotePlayback" in video) {
      video.disableRemotePlayback = Boolean(disabled);
    }
  } catch {
    /* ignore */
  }
}

export function readPlaybackQuality(video) {
  try {
    if (video && typeof video.getVideoPlaybackQuality === "function") {
      const q = video.getVideoPlaybackQuality();
      return [
        Number(q?.droppedVideoFrames || 0),
        Number(q?.totalVideoFrames || 0),
      ];
    }
  } catch {
    /* ignore */
  }
  return [0, 0];
}

// ---------------------------------------------------------------------------
// Media Session, wake lock, fullscreen, PiP, AirPlay
// ---------------------------------------------------------------------------

export function setMediaSessionMetadata(title, artist, album, artworkUrl) {
  const ms = navigator?.mediaSession;
  if (!ms || typeof window.MediaMetadata === "undefined") {
    return;
  }
  try {
    const artwork = artworkUrl ? [{ src: absUrl(artworkUrl) }] : [];
    ms.metadata = new window.MediaMetadata({
      title: title || "",
      artist: artist || "",
      album: album || "",
      artwork,
    });
  } catch {
    /* ignore */
  }
}

export function setMediaSessionPlaybackState(state) {
  const ms = navigator?.mediaSession;
  if (!ms) {
    return;
  }
  try {
    ms.playbackState = state;
  } catch {
    /* ignore */
  }
}

export function setMediaSessionPositionState(duration, playbackRate, position) {
  const ms = navigator?.mediaSession;
  if (!ms || typeof ms.setPositionState !== "function") {
    return;
  }
  if (!Number.isFinite(duration) || duration <= 0 || !Number.isFinite(position)) {
    return;
  }
  const rate = Number.isFinite(playbackRate) && playbackRate > 0 ? playbackRate : 1;
  const clampedPos = Math.min(Math.max(0, position), duration);
  try {
    ms.setPositionState({ duration, playbackRate: rate, position: clampedPos });
  } catch {
    /* ignore */
  }
}

export function setMediaSessionHandlers(
  onPlay,
  onPause,
  onSeekBackward,
  onSeekForward,
  onSeekTo,
  onPrevious,
  onNext,
  onStop,
) {
  const ms = navigator?.mediaSession;
  if (!ms || typeof ms.setActionHandler !== "function") {
    return;
  }
  const entries = [
    ["play", () => onPlay()],
    ["pause", () => onPause()],
    ["seekbackward", (d) => onSeekBackward(Number(d?.seekOffset || 0))],
    ["seekforward", (d) => onSeekForward(Number(d?.seekOffset || 0))],
    [
      "seekto",
      (d) => {
        if (typeof d?.seekTime === "number" && Number.isFinite(d.seekTime)) {
          onSeekTo(d.seekTime);
        }
      },
    ],
    ["previoustrack", () => onPrevious()],
    ["nexttrack", () => onNext()],
    ["stop", () => onStop()],
  ];
  for (const [action, handler] of entries) {
    try {
      ms.setActionHandler(action, handler);
    } catch {
      /* unsupported action on this browser */
    }
  }
}

export function clearMediaSession() {
  const ms = navigator?.mediaSession;
  if (!ms) {
    return;
  }
  const actions = [
    "play",
    "pause",
    "seekbackward",
    "seekforward",
    "seekto",
    "previoustrack",
    "nexttrack",
    "stop",
  ];
  for (const action of actions) {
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

export async function requestWakeLock() {
  const wl = navigator?.wakeLock;
  if (!wl || typeof wl.request !== "function" || document.visibilityState !== "visible") {
    return;
  }
  wakeLockWanted = true;
  if ((wakeLockSentinel && !wakeLockSentinel.released) || wakeLockInFlight) {
    return;
  }
  const seq = ++wakeLockSeq;
  wakeLockInFlight = true;
  try {
    const sentinel = await wl.request("screen");
    if (!wakeLockWanted || seq !== wakeLockSeq || document.visibilityState !== "visible") {
      sentinel.release().catch(() => {});
      return;
    }
    if (wakeLockSentinel && wakeLockSentinel !== sentinel && !wakeLockSentinel.released) {
      wakeLockSentinel.release().catch(() => {});
    }
    wakeLockSentinel = sentinel;
    sentinel.addEventListener(
      "release",
      () => {
        if (wakeLockSentinel === sentinel) {
          wakeLockSentinel = null;
        }
      },
      { once: true },
    );
  } catch {
    /* ignore policy/battery rejection */
  } finally {
    if (seq === wakeLockSeq) {
      wakeLockInFlight = false;
    }
  }
}

export function releaseWakeLock() {
  wakeLockWanted = false;
  wakeLockSeq += 1;
  wakeLockInFlight = false;
  const sentinel = wakeLockSentinel;
  wakeLockSentinel = null;
  if (sentinel && !sentinel.released) {
    sentinel.release().catch(() => {});
  }
}

export function isPipSupported(video) {
  return Boolean(
    typeof document !== "undefined" &&
      document.pictureInPictureEnabled &&
      video &&
      !video.disablePictureInPicture &&
      typeof video.requestPictureInPicture === "function",
  );
}

export function isInPip(video) {
  return Boolean(video && document.pictureInPictureElement === video);
}

export function requestPip(video) {
  if (video && typeof video.requestPictureInPicture === "function") {
    video.requestPictureInPicture().catch(() => {});
  }
}

export function exitPip() {
  if (typeof document.exitPictureInPicture === "function") {
    document.exitPictureInPicture().catch(() => {});
  }
}

export function webkitEnterFullscreen(video) {
  if (video && typeof video.webkitEnterFullscreen === "function") {
    try {
      video.webkitEnterFullscreen();
      return true;
    } catch {
      return false;
    }
  }
  return false;
}

export function webkitExitFullscreen(video) {
  if (video && typeof video.webkitExitFullscreen === "function") {
    try {
      video.webkitExitFullscreen();
      return true;
    } catch {
      return false;
    }
  }
  return false;
}

export function isWebkitDisplayingFullscreen(video) {
  return Boolean(video?.webkitDisplayingFullscreen);
}

export function lockLandscape() {
  try {
    const orientation = window.screen?.orientation;
    if (orientation && typeof orientation.lock === "function") {
      orientation.lock("landscape").catch(() => {});
    }
  } catch {
    /* ignore */
  }
}

export function unlockOrientation() {
  try {
    const orientation = window.screen?.orientation;
    if (orientation && typeof orientation.unlock === "function") {
      orientation.unlock();
    }
  } catch {
    /* ignore */
  }
}

export function attachAirplayListener(video, onAvailable) {
  if (!video || typeof window.WebKitPlaybackTargetAvailabilityEvent === "undefined") {
    return null;
  }
  const listener = (event) => {
    try {
      onAvailable(event?.availability === "available");
    } catch {
      /* ignore */
    }
  };
  video.addEventListener("webkitplaybacktargetavailabilitychanged", listener);
  return () => {
    video.removeEventListener("webkitplaybacktargetavailabilitychanged", listener);
  };
}

export function disposeCallback(fn) {
  if (typeof fn === "function") {
    try {
      fn();
    } catch {
      /* ignore */
    }
  }
}

export function showAirplayPicker(video) {
  if (video && typeof video.webkitShowPlaybackTargetPicker === "function") {
    try {
      video.webkitShowPlaybackTargetPicker();
    } catch {
      /* ignore */
    }
  }
}

export function setElementControllerApi(root, api) {
  if (!root) {
    return;
  }
  Object.defineProperty(root, "__mchubPlayer", {
    value: api,
    configurable: true,
    enumerable: false,
    writable: true,
  });
}

export function clearElementControllerApi(root) {
  if (!root) {
    return;
  }
  try {
    delete root.__mchubPlayer;
  } catch {
    /* ignore */
  }
}
