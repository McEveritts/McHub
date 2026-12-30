// Strict-CSP JavaScript bridge for McHub Music playback, dual-deck crossfade/gapless engine,
// lazy Web Audio 10-band EQ + Sound Check (never on iOS/iPadOS), iOS gesture unlock,
// Media Session, unload beacons, storage cleanup, and reading a cover's pixels.
//
// Invariants enforced by `design_contract.rs`:
// - No eval / Function constructor
// - No inline style attribute writes / cssText
// - No innerHTML

const API_VERSION = 2;
const MUSIC_STORAGE_PREFIX = "mchub.music.";
const EQ_FREQUENCIES = [32, 64, 125, 250, 500, 1000, 2000, 4000, 8000, 16000];
const SOUND_CHECK_TARGET_LUFS = -16.0;
const SOUND_CHECK_MIN_DB = -12.0;
const SOUND_CHECK_MAX_DB = 6.0;
const CROSSFADE_CURVE_STEPS = 64;
const GAPLESS_LOOKAHEAD_SECS = 0.035;
const MEDIA_ACTIONS = [
  "play",
  "pause",
  "previoustrack",
  "nexttrack",
  "seekto",
  "seekbackward",
  "seekforward",
  "stop",
];

function safeCall(fn, ...args) {
  if (typeof fn !== "function") {
    return;
  }
  try {
    fn(...args);
  } catch (err) {
    console.warn("[mchub-music] bridge callback failed:", err);
  }
}

export function apiVersion() {
  return API_VERSION;
}

// Detects iPhone, iPad, and iPod (including iPadOS reporting desktop MacIntel UA).
export function isAppleMobile() {
  try {
    const ua = String(navigator?.userAgent || "");
    if (/iPhone|iPad|iPod/i.test(ua)) {
      return true;
    }
    const platform = String(navigator?.platform || "");
    const maxTouch = Number(navigator?.maxTouchPoints || 0);
    return platform === "MacIntel" && maxTouch > 1;
  } catch {
    return false;
  }
}

function clamp(v, lo, hi) {
  return Math.max(lo, Math.min(hi, v));
}

function soundCheckLinearGain(loudnessCentiDb, enabled) {
  if (!enabled || !Number.isFinite(loudnessCentiDb)) {
    return 1.0;
  }
  const rawDb = loudnessCentiDb / 100.0;
  const delta = rawDb <= -10.5 ? SOUND_CHECK_TARGET_LUFS - rawDb : -rawDb;
  const clampedDb = clamp(delta, SOUND_CHECK_MIN_DB, SOUND_CHECK_MAX_DB);
  if (Math.abs(clampedDb) < 0.001) {
    return 1.0;
  }
  return Math.pow(10, clampedDb / 20.0);
}

// Builds a valid 46-byte silent mono 8-bit PCM WAV Blob URL (CSP `media-src 'self' blob:`).
let cachedSilentBlobUrl = "";
function getSilentWavBlobUrl() {
  if (cachedSilentBlobUrl) {
    return cachedSilentBlobUrl;
  }
  try {
    const buf = new Uint8Array([
      0x52, 0x49, 0x46, 0x46, // "RIFF"
      0x26, 0x00, 0x00, 0x00, // chunk size (38)
      0x57, 0x41, 0x56, 0x45, // "WAVE"
      0x66, 0x6d, 0x74, 0x20, // "fmt "
      0x10, 0x00, 0x00, 0x00, // subchunk1 size (16)
      0x01, 0x00,             // PCM format
      0x01, 0x00,             // mono
      0x40, 0x1f, 0x00, 0x00, // 8000 Hz
      0x40, 0x1f, 0x00, 0x00, // byte rate 8000
      0x01, 0x00,             // block align 1
      0x08, 0x00,             // 8 bits/sample
      0x64, 0x61, 0x74, 0x61, // "data"
      0x02, 0x00, 0x00, 0x00, // 2 silent samples
      0x80, 0x80,             // silence midpoint for 8-bit unsigned PCM
    ]);
    const blob = new Blob([buf], { type: "audio/wav" });
    cachedSilentBlobUrl = URL.createObjectURL(blob);
  } catch {
    cachedSilentBlobUrl = "";
  }
  return cachedSilentBlobUrl;
}

// ---------------------------------------------------------------------------
// Dual-deck audio engine (single plain <audio> on iPhone/iPad; dual-deck +
// lazy Web Audio EQ/Sound Check + equal-power crossfade + gapless elsewhere)
// ---------------------------------------------------------------------------

const engine = {
  initialized: false,
  ios: false,
  decks: [null, null],
  activeIdx: 0,
  callbacks: null,
  cleanupFns: [],

  // User/playback settings
  masterVolume: 1.0,
  muted: false,
  playbackRate: 1.0,
  crossfadeMs: 0,
  gapless: true,
  soundCheck: true,
  eqEnabled: false,
  eqBandsTenths: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
  inParty: false,

  // Web Audio graph (created lazily on non-iOS only when EQ or Sound Check needs it)
  audioCtx: null,
  eqFilters: [],
  masterGain: null,
  limiter: null,

  // iOS gesture unlock & single-element next-track cache
  unlocked: false,
  pendingIosNext: null,

  // Active crossfade / gapless / sleep-fade / wake timers
  crossfadeTimer: null,
  crossfadeRaf: null,
  crossfadeActive: false,
  crossfadeStartMs: 0,
  crossfadeDurationMs: 0,
  crossfadeOutIdx: -1,
  crossfadeInIdx: -1,
  gaplessTimer: null,
  gaplessClearTimer: null,
  sleepFadeTimer: null,
  wakeInterval: null,
  lastTickWallMs: 0,
  lastTransitionOutMs: -1,

  // Telemetry for diagnostics & automated gap measurement
  metrics: {
    transitionCount: 0,
    lastTransitionKind: "",
    lastTransitionGapMs: 0,
    lastCrossfadeMs: 0,
  },
};

function makeDeck(el, idx) {
  return {
    idx,
    el,
    src: "",
    trackRef: "",
    entryId: "",
    loudnessCentiDb: null,
    pendingSeekSecs: 0,
    isUnlocking: false,
    internalPauseCount: 0,
    loadSeq: 0,
    sourceNode: null,
    gainNode: null,
  };
}

function pauseDeckInternally(deck) {
  if (!deck || !deck.el) {
    return;
  }
  if (!deck.el.paused) {
    deck.internalPauseCount += 1;
    try {
      deck.el.pause();
    } catch {
      deck.internalPauseCount = Math.max(0, deck.internalPauseCount - 1);
    }
  }
}

function activeDeck() {
  return engine.decks[engine.activeIdx];
}

function standbyDeck() {
  return engine.decks[1 - engine.activeIdx];
}

function isUnlockEvent(deck) {
  if (!deck || !deck.el) {
    return true;
  }
  if (deck.isUnlocking) {
    return true;
  }
  const curSrc = deck.el.currentSrc || deck.el.getAttribute("src") || "";
  return Boolean(cachedSilentBlobUrl && curSrc === cachedSilentBlobUrl);
}

function effectiveSoundCheckGain(deck) {
  if (engine.ios || !deck) {
    return 1.0;
  }
  return soundCheckLinearGain(deck.loudnessCentiDb, engine.soundCheck);
}

function needsWebAudioNow() {
  if (engine.ios) {
    return false;
  }
  if (engine.eqEnabled) {
    return true;
  }
  if (engine.soundCheck) {
    const a = activeDeck();
    const b = standbyDeck();
    if (
      (a && Number.isFinite(a.loudnessCentiDb)) ||
      (b && Number.isFinite(b.loudnessCentiDb))
    ) {
      return true;
    }
  }
  return false;
}

function ensureWebAudioGraph() {
  if (engine.ios || !engine.initialized) {
    return false;
  }
  if (engine.audioCtx) {
    return true;
  }
  const Ctor = window.AudioContext || window.webkitAudioContext;
  if (typeof Ctor !== "function") {
    return false;
  }
  try {
    const ctx = new Ctor();
    const masterGain = ctx.createGain();
    masterGain.gain.value = engine.muted ? 0 : engine.masterVolume;

    const limiter = ctx.createDynamicsCompressor();
    limiter.threshold.value = -1.0;
    limiter.knee.value = 6.0;
    limiter.ratio.value = 12.0;
    limiter.attack.value = 0.003;
    limiter.release.value = 0.1;

    const filters = EQ_FREQUENCIES.map((freq, idx) => {
      const f = ctx.createBiquadFilter();
      if (idx === 0) {
        f.type = "lowshelf";
      } else if (idx === EQ_FREQUENCIES.length - 1) {
        f.type = "highshelf";
      } else {
        f.type = "peaking";
        f.Q.value = 1.41;
      }
      f.frequency.value = freq;
      f.gain.value = engine.eqEnabled ? engine.eqBandsTenths[idx] / 10.0 : 0.0;
      return f;
    });

    for (let i = 0; i < filters.length - 1; i += 1) {
      filters[i].connect(filters[i + 1]);
    }
    filters[filters.length - 1].connect(masterGain);
    masterGain.connect(limiter);
    limiter.connect(ctx.destination);

    for (const deck of engine.decks) {
      if (!deck || !deck.el) {
        continue;
      }
      deck.el.volume = 1.0;
      deck.el.muted = false;
      deck.sourceNode = ctx.createMediaElementSource(deck.el);
      deck.gainNode = ctx.createGain();
      deck.gainNode.gain.value =
        deck.idx === engine.activeIdx ? effectiveSoundCheckGain(deck) : 0.0;
      deck.sourceNode.connect(deck.gainNode);
      deck.gainNode.connect(filters[0]);
    }

    engine.audioCtx = ctx;
    engine.eqFilters = filters;
    engine.masterGain = masterGain;
    engine.limiter = limiter;
    return true;
  } catch (err) {
    console.warn("[mchub-music] Web Audio initialization skipped:", err);
    return false;
  }
}

function resumeAudioContextIfNeeded() {
  const ctx = engine.audioCtx;
  if (!ctx) {
    return;
  }
  if (ctx.state === "suspended" || ctx.state === "interrupted") {
    try {
      ctx.resume().catch(() => {});
    } catch {
      /* ignore */
    }
  }
}

function applyGainAndEqNow() {
  if (!engine.initialized) {
    return;
  }
  if (engine.ios) {
    const a = activeDeck();
    if (a && a.el) {
      a.el.muted = engine.muted;
    }
    return;
  }

  if (!engine.audioCtx && needsWebAudioNow()) {
    ensureWebAudioGraph();
  }

  if (engine.audioCtx) {
    const now = engine.audioCtx.currentTime;
    if (engine.masterGain) {
      const targetMaster = engine.muted ? 0.0 : engine.masterVolume;
      engine.masterGain.gain.cancelScheduledValues(now);
      engine.masterGain.gain.setTargetAtTime(targetMaster, now, 0.015);
    }
    for (let i = 0; i < engine.eqFilters.length; i += 1) {
      const db = engine.eqEnabled ? clamp(engine.eqBandsTenths[i] / 10.0, -12.0, 12.0) : 0.0;
      engine.eqFilters[i].gain.setTargetAtTime(db, now, 0.015);
    }
    if (!engine.crossfadeActive) {
      const a = activeDeck();
      const b = standbyDeck();
      if (a && a.gainNode) {
        a.gainNode.gain.cancelScheduledValues(now);
        a.gainNode.gain.setTargetAtTime(effectiveSoundCheckGain(a), now, 0.015);
      }
      if (b && b.gainNode) {
        b.gainNode.gain.cancelScheduledValues(now);
        b.gainNode.gain.setValueAtTime(0.0, now);
      }
    }
    return;
  }

  // Direct HTML <audio> path (zero AudioContext created).
  if (!engine.crossfadeActive) {
    const a = activeDeck();
    const b = standbyDeck();
    if (a && a.el) {
      a.el.volume = clamp(engine.masterVolume, 0.0, 1.0);
      a.el.muted = engine.muted;
    }
    if (b && b.el) {
      b.el.volume = 0.0;
      b.el.muted = engine.muted;
    }
  }
}

// Returns true when a fade was running; the caller then has to restore the volume.
function stopSleepFadeTimer() {
  if (engine.sleepFadeTimer === null) {
    return false;
  }
  clearInterval(engine.sleepFadeTimer);
  engine.sleepFadeTimer = null;
  return true;
}

function cancelSleepFade() {
  if (stopSleepFadeTimer()) {
    applyGainAndEqNow();
  }
}

function cancelGaplessClearTimer(clearStandby) {
  if (engine.gaplessClearTimer !== null) {
    clearTimeout(engine.gaplessClearTimer);
    engine.gaplessClearTimer = null;
    if (clearStandby && !engine.ios) {
      const standby = standbyDeck();
      if (standby && standby.src) {
        clearDeckElement(standby);
      }
    }
  }
}

function cancelGaplessMonitor() {
  if (engine.gaplessTimer !== null) {
    clearInterval(engine.gaplessTimer);
    engine.gaplessTimer = null;
  }
}

function cancelCrossfade(clearOutgoing) {
  if (engine.crossfadeTimer !== null) {
    clearInterval(engine.crossfadeTimer);
    engine.crossfadeTimer = null;
  }
  if (engine.crossfadeRaf !== null) {
    cancelAnimationFrame(engine.crossfadeRaf);
    engine.crossfadeRaf = null;
  }
  const wasActive = engine.crossfadeActive;
  const outIdx = engine.crossfadeOutIdx;
  engine.crossfadeActive = false;
  engine.crossfadeOutIdx = -1;
  engine.crossfadeInIdx = -1;

  if (wasActive && clearOutgoing && outIdx >= 0 && outIdx !== engine.activeIdx) {
    clearDeckElement(engine.decks[outIdx]);
  }
  if (wasActive) {
    applyGainAndEqNow();
  }
}

function clearDeckElement(deck) {
  if (!deck || !deck.el) {
    return;
  }
  deck.loadSeq += 1;
  deck.isUnlocking = false;
  deck.src = "";
  deck.trackRef = "";
  deck.entryId = "";
  deck.loudnessCentiDb = null;
  deck.pendingSeekSecs = 0;
  pauseDeckInternally(deck);
  try {
    deck.el.removeAttribute("src");
    deck.el.load();
  } catch {
    /* ignore */
  }
}

function applySeekSafely(deck, targetSecs) {
  if (!deck || !deck.el || !Number.isFinite(targetSecs) || targetSecs < 0) {
    return;
  }
  const dur = deck.el.duration;
  const clamped =
    Number.isFinite(dur) && dur > 1.0
      ? Math.min(targetSecs, dur - 0.5)
      : Math.max(0, targetSecs);
  try {
    deck.el.currentTime = Math.max(0, clamped);
    deck.pendingSeekSecs = 0;
  } catch {
    deck.pendingSeekSecs = Math.max(0, targetSecs);
  }
}

function playDeckElement(deck, onBlocked) {
  if (!deck || !deck.el) {
    return;
  }
  const reqEntryId = deck.entryId;
  const reqLoadSeq = deck.loadSeq;
  resumeAudioContextIfNeeded();
  try {
    const promise = deck.el.play();
    if (promise && typeof promise.then === "function") {
      promise.catch((err) => {
        if (deck.loadSeq !== reqLoadSeq || deck.entryId !== reqEntryId) {
          return;
        }
        const name = String(err?.name || "");
        if (name === "AbortError") {
          return;
        }
        if (name === "NotAllowedError") {
          if (typeof onBlocked === "function") {
            onBlocked();
          } else {
            safeCall(engine.callbacks?.onAutoplayBlocked, reqEntryId);
          }
          return;
        }
        if (deck.idx === engine.activeIdx) {
          safeCall(
            engine.callbacks?.onError,
            reqEntryId,
            0,
            String(err?.message || name || "play_failed")
          );
        }
      });
    }
  } catch (err) {
    if (String(err?.name || "") === "NotAllowedError") {
      safeCall(engine.callbacks?.onAutoplayBlocked, reqEntryId);
    }
  }
}

function effectiveCrossfadeSecs(outDur, inDur) {
  if (engine.ios || engine.inParty || engine.crossfadeMs <= 0) {
    return 0;
  }
  let secs = Math.min(engine.crossfadeMs, 12000) / 1000.0;
  if (Number.isFinite(outDur) && outDur > 0) {
    secs = Math.min(secs, outDur / 3.0);
  }
  if (Number.isFinite(inDur) && inDur > 0) {
    secs = Math.min(secs, inDur / 3.0);
  }
  return secs >= 0.25 ? secs : 0;
}

function startEqualPowerCrossfade(fadeSecs) {
  const outDeck = activeDeck();
  const inDeck = standbyDeck();
  if (!outDeck || !inDeck || !inDeck.src || !inDeck.trackRef) {
    return false;
  }

  cancelGaplessMonitor();
  cancelCrossfade(false);

  if (needsWebAudioNow()) {
    ensureWebAudioGraph();
  }
  resumeAudioContextIfNeeded();

  const outGainBase = effectiveSoundCheckGain(outDeck);
  const inGainBase = effectiveSoundCheckGain(inDeck);

  try {
    inDeck.el.currentTime = 0;
  } catch {
    /* ignore */
  }
  inDeck.el.playbackRate = engine.playbackRate;

  const newActiveIdx = inDeck.idx;
  const oldActiveIdx = outDeck.idx;
  engine.lastTransitionOutMs = Number.isFinite(outDeck.el.currentTime)
    ? Math.max(0, Math.round(outDeck.el.currentTime * 1000))
    : -1;
  engine.activeIdx = newActiveIdx;
  engine.crossfadeActive = true;
  engine.crossfadeStartMs = performance.now();
  engine.crossfadeDurationMs = fadeSecs * 1000.0;
  engine.crossfadeOutIdx = oldActiveIdx;
  engine.crossfadeInIdx = newActiveIdx;

  engine.metrics.transitionCount += 1;
  engine.metrics.lastTransitionKind = "crossfade";
  engine.metrics.lastTransitionGapMs = 0;
  engine.metrics.lastCrossfadeMs = Math.round(fadeSecs * 1000);

  if (engine.audioCtx && outDeck.gainNode && inDeck.gainNode) {
    const outCurve = new Float32Array(CROSSFADE_CURVE_STEPS);
    const inCurve = new Float32Array(CROSSFADE_CURVE_STEPS);
    for (let i = 0; i < CROSSFADE_CURVE_STEPS; i += 1) {
      const t = i / (CROSSFADE_CURVE_STEPS - 1);
      const angle = t * (Math.PI / 2);
      outCurve[i] = Math.cos(angle) * outGainBase;
      inCurve[i] = Math.sin(angle) * inGainBase;
    }
    const now = engine.audioCtx.currentTime;
    try {
      outDeck.gainNode.gain.cancelScheduledValues(now);
      inDeck.gainNode.gain.cancelScheduledValues(now);
      inDeck.gainNode.gain.setValueAtTime(0.0, now);
      outDeck.gainNode.gain.setValueCurveAtTime(outCurve, now, fadeSecs);
      inDeck.gainNode.gain.setValueCurveAtTime(inCurve, now, fadeSecs);
    } catch {
      outDeck.gainNode.gain.linearRampToValueAtTime(0.0, now + fadeSecs);
      inDeck.gainNode.gain.linearRampToValueAtTime(inGainBase, now + fadeSecs);
    }
  } else {
    inDeck.el.volume = 0.0;
    inDeck.el.muted = engine.muted;
    outDeck.el.muted = engine.muted;
  }

  playDeckElement(inDeck);
  safeCall(engine.callbacks?.onDeckTransition, inDeck.entryId, inDeck.trackRef, "crossfade");

  const finishCrossfade = () => {
    if (!engine.crossfadeActive || engine.crossfadeInIdx !== newActiveIdx) {
      return;
    }
    cancelCrossfade(false);
    clearDeckElement(engine.decks[oldActiveIdx]);
    applyGainAndEqNow();
  };

  const stepDirectVolumes = (inFrame) => {
    if (!engine.crossfadeActive || engine.crossfadeInIdx !== newActiveIdx) {
      return;
    }
    const elapsed = performance.now() - engine.crossfadeStartMs;
    const t = clamp(elapsed / engine.crossfadeDurationMs, 0.0, 1.0);
    if (!engine.audioCtx) {
      const angle = t * (Math.PI / 2);
      const vol = engine.muted ? 0.0 : clamp(engine.masterVolume, 0.0, 1.0);
      if (outDeck.el) {
        outDeck.el.volume = clamp(Math.cos(angle) * vol, 0.0, 1.0);
      }
      if (inDeck.el) {
        inDeck.el.volume = clamp(Math.sin(angle) * vol, 0.0, 1.0);
      }
    }
    if (t >= 1.0) {
      finishCrossfade();
      return;
    }
    // Only a frame asks for the next one: the timer below would start a chain on every tick.
    if (inFrame && !document.hidden && !engine.audioCtx) {
      engine.crossfadeRaf = requestAnimationFrame(() => stepDirectVolumes(true));
    }
  };

  // Timer ensures crossfade finishes accurately even when tab is backgrounded (`rAF` paused).
  engine.crossfadeTimer = setInterval(() => {
    stepDirectVolumes(false);
  }, 50);
  if (!document.hidden && !engine.audioCtx) {
    engine.crossfadeRaf = requestAnimationFrame(() => stepDirectVolumes(true));
  }
  return true;
}

function executeGaplessSwap(kind, startedFromEndedAt) {
  const outDeck = activeDeck();
  const inDeck = standbyDeck();
  if (!outDeck || !inDeck || !inDeck.src || !inDeck.trackRef) {
    return false;
  }

  cancelGaplessMonitor();
  cancelCrossfade(false);

  const swapMark = startedFromEndedAt || performance.now();
  try {
    inDeck.el.currentTime = 0;
  } catch {
    /* ignore */
  }
  inDeck.el.playbackRate = engine.playbackRate;

  const oldIdx = outDeck.idx;
  engine.lastTransitionOutMs = Number.isFinite(outDeck.el.currentTime)
    ? Math.max(0, Math.round(outDeck.el.currentTime * 1000))
    : -1;
  engine.activeIdx = inDeck.idx;

  if (needsWebAudioNow()) {
    ensureWebAudioGraph();
  }
  if (kind === "gapless") {
    // Keep outgoing deck audible for its remaining ~35ms while incoming deck starts cleanly.
    if (engine.audioCtx && inDeck.gainNode) {
      const now = engine.audioCtx.currentTime;
      inDeck.gainNode.gain.cancelScheduledValues(now);
      inDeck.gainNode.gain.setTargetAtTime(effectiveSoundCheckGain(inDeck), now, 0.01);
    } else if (inDeck.el) {
      inDeck.el.volume = clamp(engine.masterVolume, 0.0, 1.0);
      inDeck.el.muted = engine.muted;
    }
  } else {
    applyGainAndEqNow();
  }

  const onIncomingPlaying = () => {
    const gap = Math.max(0, Math.round(performance.now() - swapMark));
    engine.metrics.lastTransitionGapMs = gap;
  };
  inDeck.el.addEventListener("playing", onIncomingPlaying, { once: true });

  engine.metrics.transitionCount += 1;
  engine.metrics.lastTransitionKind = kind;
  engine.metrics.lastCrossfadeMs = 0;

  const oldLoadSeq = outDeck.loadSeq;
  playDeckElement(inDeck);
  safeCall(engine.callbacks?.onDeckTransition, inDeck.entryId, inDeck.trackRef, kind);

  // Let the final ~40ms of the outgoing deck finish naturally if swapped via lookahead,
  // then pause & clear the old deck cleanly.
  if (kind === "gapless") {
    cancelGaplessClearTimer(false);
    if (engine.activeIdx !== oldIdx && engine.decks[oldIdx]?.loadSeq === oldLoadSeq) {
      engine.gaplessClearTimer = setTimeout(() => {
        engine.gaplessClearTimer = null;
        // The next song may already be loading into this deck (its loadSeq would have advanced).
        if (engine.activeIdx !== oldIdx && engine.decks[oldIdx]?.loadSeq === oldLoadSeq) {
          clearDeckElement(engine.decks[oldIdx]);
          applyGainAndEqNow();
        }
      }, 80);
    }
  } else {
    cancelGaplessClearTimer(false);
    if (engine.activeIdx !== oldIdx && engine.decks[oldIdx]?.loadSeq === oldLoadSeq) {
      clearDeckElement(engine.decks[oldIdx]);
    }
  }
  return true;
}

function armGaplessMonitorIfNeeded() {
  if (
    engine.ios ||
    engine.crossfadeActive ||
    !engine.gapless ||
    engine.crossfadeMs > 0 ||
    engine.gaplessTimer !== null
  ) {
    return;
  }
  const outDeck = activeDeck();
  const inDeck = standbyDeck();
  if (!outDeck || !inDeck || !inDeck.src || !inDeck.trackRef) {
    return;
  }
  engine.gaplessTimer = setInterval(() => {
    const a = activeDeck();
    const b = standbyDeck();
    if (!a || !b || !b.src || !b.trackRef || a.el.paused || engine.crossfadeActive) {
      cancelGaplessMonitor();
      return;
    }
    const dur = a.el.duration;
    const cur = a.el.currentTime;
    if (!Number.isFinite(dur) || dur <= 0) {
      return;
    }
    const remaining = (dur - cur) / Math.max(0.5, engine.playbackRate);
    if (remaining <= GAPLESS_LOOKAHEAD_SECS && b.el.readyState >= 3) {
      executeGaplessSwap("gapless", performance.now());
    }
  }, 20);
}

function handleActiveTimeUpdate(deck) {
  const cur = deck.el.currentTime;
  const dur = deck.el.duration;
  safeCall(
    engine.callbacks?.onTimeUpdate,
    deck.entryId,
    Number.isFinite(cur) ? cur : 0,
    Number.isFinite(dur) ? dur : 0
  );

  if (engine.ios || deck.el.paused || engine.crossfadeActive) {
    return;
  }
  const standby = standbyDeck();
  if (!standby || !standby.src || !standby.trackRef) {
    return;
  }
  if (!Number.isFinite(dur) || dur <= 0 || !Number.isFinite(cur)) {
    return;
  }
  const remaining = (dur - cur) / Math.max(0.5, engine.playbackRate);
  const fadeSecs = effectiveCrossfadeSecs(dur, standby.el.duration);
  if (fadeSecs > 0) {
    if (remaining <= fadeSecs && standby.el.readyState >= 2) {
      startEqualPowerCrossfade(fadeSecs);
    }
  } else if (engine.gapless && remaining <= 1.2) {
    armGaplessMonitorIfNeeded();
  }
}

function handleActiveEnded(deck) {
  cancelGaplessMonitor();
  const endedAt = performance.now();

  // iOS/iPadOS: single plain <audio> element; swap src synchronously inside `ended` so
  // lock-screen background playback continues without waiting on a network round-trip.
  if (engine.ios) {
    const next = engine.pendingIosNext;
    if (next && next.url && next.trackRef) {
      engine.lastTransitionOutMs = Number.isFinite(deck.el.currentTime)
        ? Math.max(0, Math.round(deck.el.currentTime * 1000))
        : -1;
      engine.pendingIosNext = null;
      deck.loadSeq += 1;
      deck.isUnlocking = false;
      deck.src = next.url;
      deck.trackRef = next.trackRef;
      deck.entryId = next.entryId;
      deck.loudnessCentiDb = next.loudnessCentiDb;
      deck.pendingSeekSecs = 0;
      deck.el.src = next.url;
      deck.el.playbackRate = engine.playbackRate;
      deck.el.load();

      const onPlaying = () => {
        engine.metrics.lastTransitionGapMs = Math.max(0, Math.round(performance.now() - endedAt));
      };
      deck.el.addEventListener("playing", onPlaying, { once: true });
      engine.metrics.transitionCount += 1;
      engine.metrics.lastTransitionKind = "ios_swap";
      engine.metrics.lastCrossfadeMs = 0;

      playDeckElement(deck);
      safeCall(engine.callbacks?.onDeckTransition, next.entryId, next.trackRef, "ios_swap");
      return;
    }
    safeCall(engine.callbacks?.onEnded, deck.entryId);
    return;
  }

  // Non-iOS: if a preloaded standby deck is waiting, hand over immediately.
  const standby = standbyDeck();
  if (standby && standby.src && standby.trackRef && !engine.crossfadeActive) {
    const kind = engine.gapless ? "gapless_ended" : "ended_swap";
    if (executeGaplessSwap(kind, endedAt)) {
      return;
    }
  }
  safeCall(engine.callbacks?.onEnded, deck.entryId);
}

function attachDeckListeners(deck) {
  const el = deck.el;
  const add = (evName, handler) => {
    el.addEventListener(evName, handler);
    engine.cleanupFns.push(() => el.removeEventListener(evName, handler));
  };

  add("loadedmetadata", () => {
    if (isUnlockEvent(deck)) {
      return;
    }
    if (deck.pendingSeekSecs > 0) {
      applySeekSafely(deck, deck.pendingSeekSecs);
    }
    if (deck.idx === engine.activeIdx) {
      const dur = Number.isFinite(el.duration) ? el.duration : 0;
      const cur = Number.isFinite(el.currentTime) ? el.currentTime : 0;
      safeCall(engine.callbacks?.onTimeUpdate, deck.entryId, cur, dur);
    }
  });

  add("play", () => {
    if (isUnlockEvent(deck) || deck.idx !== engine.activeIdx) {
      return;
    }
    safeCall(engine.callbacks?.onPlay, deck.entryId);
  });

  add("playing", () => {
    deck.internalPauseCount = 0;
    if (isUnlockEvent(deck) || deck.idx !== engine.activeIdx) {
      return;
    }
    safeCall(engine.callbacks?.onPlaying, deck.entryId);
  });

  add("pause", () => {
    const wasInternal = deck.internalPauseCount > 0;
    if (deck.internalPauseCount > 0) {
      deck.internalPauseCount -= 1;
    }
    if (isUnlockEvent(deck) || deck.idx !== engine.activeIdx) {
      return;
    }
    // Ignore natural pause fired right as the track ends.
    if (el.ended) {
      return;
    }
    safeCall(engine.callbacks?.onPause, deck.entryId, !wasInternal);
  });

  add("waiting", () => {
    if (isUnlockEvent(deck) || deck.idx !== engine.activeIdx) {
      return;
    }
    safeCall(engine.callbacks?.onWaiting, deck.entryId);
  });

  add("stalled", () => {
    if (isUnlockEvent(deck) || deck.idx !== engine.activeIdx) {
      return;
    }
    // Browsers also send this while the song keeps playing from what is already loaded.
    if (!el.paused && el.readyState < 3) {
      safeCall(engine.callbacks?.onWaiting, deck.entryId);
    }
  });

  add("timeupdate", () => {
    if (isUnlockEvent(deck) || deck.idx !== engine.activeIdx) {
      return;
    }
    handleActiveTimeUpdate(deck);
  });

  add("ended", () => {
    if (isUnlockEvent(deck)) {
      return;
    }
    if (deck.idx !== engine.activeIdx) {
      // Outgoing deck finished during or right after crossfade.
      if (engine.crossfadeActive && deck.idx === engine.crossfadeOutIdx) {
        cancelCrossfade(true);
      }
      return;
    }
    handleActiveEnded(deck);
  });

  add("error", () => {
    if (isUnlockEvent(deck)) {
      return;
    }
    if (deck.idx !== engine.activeIdx) {
      // Standby preload failed; clear silently so active playback is unaffected.
      clearDeckElement(deck);
      return;
    }
    const code = Number(el.error?.code || 0);
    const msg = String(el.error?.message || "");
    safeCall(engine.callbacks?.onError, deck.entryId, code, msg);
  });
}

export function initMusicEngine(
  deckAEl,
  deckBEl,
  onPlay,
  onPlaying,
  onPause,
  onWaiting,
  onTimeUpdate,
  onEnded,
  onError,
  onAutoplayBlocked,
  onDeckTransition,
  onWakeFromSleep
) {
  destroyMusicEngine();
  engine.ios = isAppleMobile();
  engine.activeIdx = 0;
  engine.decks = [makeDeck(deckAEl, 0), deckBEl ? makeDeck(deckBEl, 1) : null];
  engine.callbacks = {
    onPlay,
    onPlaying,
    onPause,
    onWaiting,
    onTimeUpdate,
    onEnded,
    onError,
    onAutoplayBlocked,
    onDeckTransition,
    onWakeFromSleep,
  };
  engine.initialized = true;
  engine.lastTickWallMs = Date.now();

  if (engine.decks[0]) {
    attachDeckListeners(engine.decks[0]);
  }
  if (!engine.ios && engine.decks[1]) {
    attachDeckListeners(engine.decks[1]);
  }

  // Wake-from-sleep & visibility recovery (resumes interrupted AudioContext and notifies Rust
  // to refresh expired URLs and restore Media Session state).
  const onVisChange = () => {
    if (document.visibilityState === "visible") {
      resumeAudioContextIfNeeded();
      safeCall(engine.callbacks?.onWakeFromSleep, false);
    }
  };
  document.addEventListener("visibilitychange", onVisChange);
  engine.cleanupFns.push(() => document.removeEventListener("visibilitychange", onVisChange));

  engine.wakeInterval = setInterval(() => {
    const now = Date.now();
    const jumped = now - engine.lastTickWallMs > 60000;
    engine.lastTickWallMs = now;
    if (jumped) {
      resumeAudioContextIfNeeded();
      safeCall(engine.callbacks?.onWakeFromSleep, true);
    }
  }, 10000);

  applyGainAndEqNow();
  return true;
}

export function destroyMusicEngine() {
  cancelSleepFade();
  cancelGaplessMonitor();
  cancelGaplessClearTimer(false);
  cancelCrossfade(false);
  if (engine.wakeInterval !== null) {
    clearInterval(engine.wakeInterval);
    engine.wakeInterval = null;
  }
  for (const fn of engine.cleanupFns) {
    try {
      fn();
    } catch {
      /* ignore */
    }
  }
  engine.cleanupFns = [];
  for (const deck of engine.decks) {
    if (deck) {
      clearDeckElement(deck);
    }
  }
  if (engine.audioCtx) {
    try {
      engine.audioCtx.close().catch(() => {});
    } catch {
      /* ignore */
    }
  }
  engine.audioCtx = null;
  engine.eqFilters = [];
  engine.masterGain = null;
  engine.limiter = null;
  engine.decks = [null, null];
  engine.callbacks = null;
  engine.pendingIosNext = null;
  engine.lastTransitionOutMs = -1;
  engine.initialized = false;
  engine.unlocked = false;
}

// Synchronously unlocks `<audio>` inside a user tap/click gesture so iOS Safari allows playback
// after the async `/tracks/{ref}/play` network request resolves.
export function unlockAudioForGesture(willReplaceSrc) {
  resumeAudioContextIfNeeded();
  const deck = activeDeck();
  if (!deck || !deck.el || engine.unlocked) {
    return;
  }
  // Never interrupt an active real stream.
  if (deck.src && !deck.el.paused) {
    engine.unlocked = true;
    return;
  }
  // When resuming an already-loaded paused track synchronously, `enginePlay()` itself runs
  // inside the gesture; do not disturb its `src`.
  if (deck.src && !willReplaceSrc) {
    return;
  }
  const silentUrl = getSilentWavBlobUrl();
  if (!silentUrl) {
    return;
  }
  try {
    deck.isUnlocking = true;
    deck.src = "";
    deck.el.src = silentUrl;
    const p = deck.el.play();
    if (p && typeof p.then === "function") {
      p.then(() => {
        engine.unlocked = true;
        if (deck.isUnlocking && (deck.el.currentSrc === silentUrl || deck.el.getAttribute("src") === silentUrl)) {
          try {
            pauseDeckInternally(deck);
            deck.el.removeAttribute("src");
            deck.el.load();
          } catch {
            /* ignore */
          }
          deck.isUnlocking = false;
        }
      }).catch(() => {
        if (deck.isUnlocking) {
          deck.isUnlocking = false;
        }
      });
    } else {
      engine.unlocked = true;
      deck.isUnlocking = false;
    }
  } catch {
    deck.isUnlocking = false;
  }
}

export function engineLoadTrack(
  url,
  trackRef,
  entryId,
  startPosSecs,
  loudnessCentiDb,
  hasLoudness,
  autoplay,
  playbackRate
) {
  const deck = activeDeck();
  if (!deck || !deck.el) {
    return;
  }
  cancelSleepFade();
  cancelGaplessMonitor();
  cancelGaplessClearTimer(false);
  cancelCrossfade(true);

  if (!engine.ios) {
    const standby = standbyDeck();
    if (standby && standby.src) {
      clearDeckElement(standby);
    }
  } else {
    engine.pendingIosNext = null;
  }

  // Pause any currently playing stream internally BEFORE swapping `entryId`/`src` so the HTML
  // media element `load()` algorithm never emits an uncounted external `pause` for the new entry.
  pauseDeckInternally(deck);

  engine.playbackRate = clamp(Number.isFinite(playbackRate) ? playbackRate : 1.0, 0.5, 2.0);
  deck.loadSeq += 1;
  deck.isUnlocking = false;
  deck.src = url || "";
  deck.trackRef = trackRef || "";
  deck.entryId = entryId || "";
  deck.loudnessCentiDb = hasLoudness && Number.isFinite(loudnessCentiDb) ? loudnessCentiDb : null;
  deck.pendingSeekSecs = Number.isFinite(startPosSecs) && startPosSecs > 0 ? startPosSecs : 0;

  if (needsWebAudioNow()) {
    ensureWebAudioGraph();
  }
  applyGainAndEqNow();

  deck.el.src = deck.src;
  deck.el.playbackRate = engine.playbackRate;
  deck.el.load();

  if (deck.pendingSeekSecs > 0 && deck.el.readyState >= 1) {
    applySeekSafely(deck, deck.pendingSeekSecs);
  }

  if (autoplay) {
    playDeckElement(deck);
  }
}

export function enginePlay() {
  cancelSleepFade();
  const deck = activeDeck();
  if (!deck || !deck.el || !deck.src) {
    return false;
  }
  deck.el.playbackRate = engine.playbackRate;
  if (deck.pendingSeekSecs > 0 && deck.el.readyState >= 1) {
    applySeekSafely(deck, deck.pendingSeekSecs);
  }
  playDeckElement(deck);
  return true;
}

export function enginePause() {
  const wasFading = stopSleepFadeTimer();
  cancelGaplessMonitor();
  cancelGaplessClearTimer(true);
  cancelCrossfade(true);
  const deck = activeDeck();
  if (deck) {
    pauseDeckInternally(deck);
  }
  // Only after the pause, or the faded song would be heard at full volume for a moment.
  if (wasFading) {
    applyGainAndEqNow();
  }
}

export function engineActiveEntryId() {
  const deck = activeDeck();
  return deck && deck.entryId ? deck.entryId : "";
}

export function engineCurrentTimeMs() {
  const deck = activeDeck();
  if (!deck || !deck.el || !deck.src || !Number.isFinite(deck.el.currentTime)) {
    return -1;
  }
  return Math.max(0, Math.round(deck.el.currentTime * 1000));
}

export function engineLastTransitionOutMs() {
  return Number.isFinite(engine.lastTransitionOutMs) ? engine.lastTransitionOutMs : -1;
}

export function engineFadeOutAndPause(fadeMs) {
  cancelSleepFade();
  const deck = activeDeck();
  if (!deck || !deck.el || deck.el.paused) {
    enginePause();
    return;
  }
  if (engine.ios || !Number.isFinite(fadeMs) || fadeMs < 100) {
    enginePause();
    return;
  }
  const steps = 15;
  const intervalMs = Math.max(20, Math.round(fadeMs / steps));
  let step = 0;
  engine.sleepFadeTimer = setInterval(() => {
    step += 1;
    const factor = Math.max(0, 1 - step / steps);
    if (engine.audioCtx && engine.masterGain) {
      const now = engine.audioCtx.currentTime;
      const target = engine.muted ? 0 : engine.masterVolume * factor;
      engine.masterGain.gain.setTargetAtTime(target, now, 0.015);
    } else if (deck.el) {
      deck.el.volume = clamp(engine.masterVolume * factor, 0.0, 1.0);
    }
    if (step >= steps) {
      enginePause();
    }
  }, intervalMs);
}

export function engineSeek(posSecs) {
  cancelGaplessMonitor();
  cancelGaplessClearTimer(true);
  cancelCrossfade(true);
  const deck = activeDeck();
  if (!deck || !deck.el || !Number.isFinite(posSecs)) {
    return;
  }
  const clamped = Math.max(0, posSecs);
  if (deck.el.readyState >= 1) {
    applySeekSafely(deck, clamped);
  } else {
    deck.pendingSeekSecs = clamped;
  }
}

export function engineStopAndClear() {
  cancelSleepFade();
  cancelGaplessMonitor();
  cancelGaplessClearTimer(false);
  cancelCrossfade(false);
  engine.pendingIosNext = null;
  engine.lastTransitionOutMs = -1;
  for (const deck of engine.decks) {
    if (deck) {
      clearDeckElement(deck);
    }
  }
  engine.activeIdx = 0;
  engine.unlocked = false;
}

export function enginePreloadNext(url, trackRef, entryId, loudnessCentiDb, hasLoudness) {
  if (!engine.initialized || !url || !trackRef) {
    return;
  }
  const loudness = hasLoudness && Number.isFinite(loudnessCentiDb) ? loudnessCentiDb : null;
  if (engine.ios) {
    engine.pendingIosNext = {
      url,
      trackRef,
      entryId: entryId || "",
      loudnessCentiDb: loudness,
    };
    return;
  }
  if (engine.crossfadeActive) {
    return;
  }
  const standby = standbyDeck();
  if (!standby || !standby.el) {
    return;
  }
  cancelGaplessClearTimer(true);
  if (
    standby.trackRef === trackRef &&
    standby.entryId === entryId &&
    standby.src === url &&
    standby.el.paused &&
    !standby.el.ended &&
    standby.el.currentTime < 0.05
  ) {
    return;
  }
  try {
    standby.el.pause();
  } catch {}
  standby.loadSeq += 1;
  standby.isUnlocking = false;
  standby.src = url;
  standby.trackRef = trackRef;
  standby.entryId = entryId || "";
  standby.loudnessCentiDb = loudness;
  standby.pendingSeekSecs = 0;
  standby.el.preload = "auto";
  if (!engine.audioCtx) {
    standby.el.volume = 0.0;
    standby.el.muted = engine.muted;
  } else if (standby.gainNode) {
    standby.gainNode.gain.setValueAtTime(0.0, engine.audioCtx.currentTime);
  }
  standby.el.src = url;
  standby.el.load();
}

export function engineClearPreload() {
  engine.pendingIosNext = null;
  cancelGaplessMonitor();
  cancelGaplessClearTimer(false);
  if (!engine.ios && !engine.crossfadeActive) {
    const standby = standbyDeck();
    if (standby && standby.src) {
      clearDeckElement(standby);
    }
  }
}

export function engineHasLoadedTrack(trackRef) {
  const deck = activeDeck();
  return Boolean(deck && deck.src && deck.trackRef === trackRef);
}

export function engineSetVolume(volume, muted) {
  engine.masterVolume = clamp(Number.isFinite(volume) ? volume : 1.0, 0.0, 1.0);
  engine.muted = Boolean(muted);
  applyGainAndEqNow();
}

export function engineSetPlaybackRate(rate) {
  engine.playbackRate = clamp(Number.isFinite(rate) ? rate : 1.0, 0.5, 2.0);
  const a = activeDeck();
  if (a && a.el) {
    a.el.playbackRate = engine.playbackRate;
  }
  if (engine.crossfadeActive) {
    const b = standbyDeck();
    if (b && b.el) {
      b.el.playbackRate = engine.playbackRate;
    }
  }
}

export function engineSetAudioPrefs(
  crossfadeMs,
  gapless,
  soundCheck,
  eqEnabled,
  eqBandsCsv,
  inParty
) {
  engine.crossfadeMs = clamp(Number.isFinite(crossfadeMs) ? crossfadeMs : 0, 0, 12000);
  engine.gapless = Boolean(gapless);
  engine.soundCheck = Boolean(soundCheck);
  engine.eqEnabled = Boolean(eqEnabled);
  engine.inParty = Boolean(inParty);

  if (typeof eqBandsCsv === "string" && eqBandsCsv.length > 0) {
    const parts = eqBandsCsv.split(",");
    for (let i = 0; i < EQ_FREQUENCIES.length; i += 1) {
      const val = Number(parts[i]);
      engine.eqBandsTenths[i] = Number.isFinite(val) ? clamp(Math.round(val), -120, 120) : 0;
    }
  }

  applyGainAndEqNow();
}

export function engineMetricsJson() {
  const a = activeDeck();
  const b = standbyDeck();
  try {
    return JSON.stringify({
      webAudioCreated: Boolean(engine.audioCtx),
      audioCtxState: engine.audioCtx ? engine.audioCtx.state : "none",
      isAppleMobile: engine.ios,
      activeDeck: engine.activeIdx,
      crossfadeActive: engine.crossfadeActive,
      crossfadeMs: engine.crossfadeMs,
      gapless: engine.gapless,
      soundCheck: engine.soundCheck,
      eqEnabled: engine.eqEnabled,
      transitionCount: engine.metrics.transitionCount,
      lastTransitionKind: engine.metrics.lastTransitionKind,
      lastTransitionGapMs: engine.metrics.lastTransitionGapMs,
      lastCrossfadeMs: engine.metrics.lastCrossfadeMs,
      activeTrackRef: a ? a.trackRef : "",
      activeCurrentTime: a && a.el && Number.isFinite(a.el.currentTime) ? a.el.currentTime : 0,
      activeDuration: a && a.el && Number.isFinite(a.el.duration) ? a.el.duration : 0,
      activePaused: a && a.el ? a.el.paused : true,
      standbyTrackRef: b ? b.trackRef : "",
      standbyReadyState: b && b.el ? b.el.readyState : 0,
    });
  } catch {
    return "{}";
  }
}

// ---------------------------------------------------------------------------
// Stream expiry probe & unload beacons
// ---------------------------------------------------------------------------

// Probes a stream URL with a tiny 1-byte Range GET to distinguish 410/403 expiry from
// generic network errors on native `<audio>` elements.
export async function probeStreamStatus(url) {
  if (!url) {
    return "empty";
  }
  try {
    const resp = await fetch(url, {
      method: "GET",
      credentials: "include",
      cache: "no-store",
      headers: { Range: "bytes=0-0" },
    });
    if (resp.headers.get("x-tube-reextract") === "1") {
      return "reextract";
    }
    return String(resp.status);
  } catch {
    return "network";
  }
}

// Sends a POST JSON beacon on unload (`navigator.sendBeacon` with keepalive fetch fallback).
export function sendMusicBeacon(url, jsonBody) {
  const body = String(jsonBody || "{}");
  try {
    if (navigator && typeof navigator.sendBeacon === "function") {
      const blob = new Blob([body], { type: "application/json" });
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
      body,
    }).catch(() => {});
  } catch {
    /* ignore unload errors */
  }
  return false;
}

// Browsers refuse keepalive requests with more than 64 KiB in flight.
const MAX_KEEPALIVE_BYTES = 60000;

// Persists queue state on pagehide via keepalive PUT. A larger body goes out as a normal request,
// which still arrives unless the browser drops the page at once.
export function sendMusicKeepalivePut(url, jsonBody) {
  const body = String(jsonBody || "{}");
  const keepalive = new TextEncoder().encode(body).length <= MAX_KEEPALIVE_BYTES;
  try {
    fetch(url, {
      method: "PUT",
      credentials: "include",
      keepalive,
      headers: { "Content-Type": "application/json" },
      body,
    }).catch(() => {});
  } catch {
    /* ignore unload errors */
  }
}

// ---------------------------------------------------------------------------
// Media Session
// ---------------------------------------------------------------------------

export function setMusicMediaSession(
  title,
  artist,
  album,
  artworkUrl,
  artworkThumbUrl,
  onPlay,
  onPause,
  onPrev,
  onNext,
  onSeekTo
) {
  const ms = navigator?.mediaSession;
  if (!ms) {
    return;
  }
  try {
    if (typeof window.MediaMetadata === "function") {
      const artwork = [];
      if (artworkThumbUrl && artworkThumbUrl !== artworkUrl) {
        artwork.push({
          src: new URL(artworkThumbUrl, window.location.origin).href,
          sizes: "120x120",
        });
      }
      if (artworkUrl) {
        const fullHref = new URL(artworkUrl, window.location.origin).href;
        if (artwork.length === 0) {
          artwork.push({ src: fullHref, sizes: "120x120" });
        }
        artwork.push({ src: fullHref, sizes: "544x544" });
      }
      ms.metadata = new window.MediaMetadata({
        title: title || "",
        artist: artist || "",
        album: album || "",
        artwork,
      });
    }
  } catch {
    /* ignore */
  }
  const optional = (fn, wrap) => (typeof fn === "function" ? wrap : null);
  const handlers = {
    play: optional(onPlay, () => safeCall(onPlay)),
    pause: optional(onPause, () => safeCall(onPause)),
    previoustrack: optional(onPrev, () => safeCall(onPrev)),
    nexttrack: optional(onNext, () => safeCall(onNext)),
    seekto: optional(onSeekTo, (d) => {
      if (Number.isFinite(d?.seekTime)) {
        safeCall(onSeekTo, d.seekTime);
      }
    }),
    // Never register seekbackward/seekforward for songs so iOS shows
    // previous/next track controls instead of skip-seconds buttons; clear any prior owner's.
    seekbackward: null,
    seekforward: null,
    stop: optional(onPause, () => safeCall(onPause)),
  };
  for (const action of MEDIA_ACTIONS) {
    try {
      ms.setActionHandler(action, handlers[action]);
    } catch {
      /* unsupported action on this browser */
    }
  }
}

export function setMusicPlaybackState(state) {
  const ms = navigator?.mediaSession;
  if (!ms) {
    return;
  }
  try {
    ms.playbackState = state || "none";
  } catch {
    /* ignore */
  }
}

export function updateMusicPositionState(duration, playbackRate, position) {
  const ms = navigator?.mediaSession;
  if (
    !ms ||
    typeof ms.setPositionState !== "function" ||
    !Number.isFinite(duration) ||
    duration <= 0 ||
    !Number.isFinite(position)
  ) {
    return;
  }
  const rate =
    Number.isFinite(playbackRate) && playbackRate > 0 ? playbackRate : 1;
  try {
    ms.setPositionState({
      duration,
      playbackRate: rate,
      position: Math.min(Math.max(0, position), duration),
    });
  } catch {
    /* ignore */
  }
}

export function clearMusicMediaSession() {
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

// ---------------------------------------------------------------------------
// Storage cleanup & cover pixels
// ---------------------------------------------------------------------------

export function clearMusicStorageKeys() {
  try {
    const storage = window?.localStorage;
    if (!storage) {
      return;
    }
    const keys = [];
    for (let i = 0; i < storage.length; i += 1) {
      const k = storage.key(i);
      if (k && k.startsWith(MUSIC_STORAGE_PREFIX)) {
        keys.push(k);
      }
    }
    for (const k of keys) {
      storage.removeItem(k);
    }
  } catch {
    /* ignore */
  }
}

// Draws a loaded same-origin HTMLImageElement on a 16x16 canvas and returns its RGBA pixels
// (empty if the image is not ready or tainted). `tint.rs` picks the colour.
export function imagePixels(img) {
  try {
    if (!img || !img.complete || !img.naturalWidth || !img.naturalHeight) {
      return new Uint8Array(0);
    }
    const canvas = document.createElement("canvas");
    canvas.width = 16;
    canvas.height = 16;
    const ctx = canvas.getContext("2d", { willReadFrequently: true });
    if (!ctx) {
      return new Uint8Array(0);
    }
    ctx.drawImage(img, 0, 0, 16, 16);
    return new Uint8Array(ctx.getImageData(0, 0, 16, 16).data.buffer);
  } catch {
    return new Uint8Array(0);
  }
}
