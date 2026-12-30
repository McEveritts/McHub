//! Runs `crates/mchub-web/js/music-bridge.js` in QuickJS against a minimal `<audio>` stand-in
//! to test deck seeking and gapless cleanup races without a browser.

use rquickjs::{CatchResultExt, Context, Runtime};

use super::read_repo_file;

struct BridgeHarness(Context);

impl BridgeHarness {
    fn new() -> Self {
        let runtime = Runtime::new().expect("QuickJS runtime");
        let harness = Self(Context::full(&runtime).expect("QuickJS context"));
        harness.run(STAND_IN);
        let source = read_repo_file("crates/mchub-web/js/music-bridge.js")
            .replace("\nexport async function ", "\nasync function ")
            .replace("\nexport function ", "\nfunction ");
        harness.run(&source);
        harness
    }

    fn run(&self, script: &str) {
        self.0.with(|ctx| {
            ctx.eval::<(), _>(format!("{script}\n;undefined;"))
                .catch(&ctx)
                .unwrap_or_else(|e| panic!("script failed: {e}"));
            assert!(ctx.drain_jobs().is_ok(), "a promise callback failed");
        });
    }

    fn read(&self, expression: &str) -> String {
        self.0.with(|ctx| {
            ctx.eval::<String, _>(format!("String({expression})"))
                .catch(&ctx)
                .unwrap_or_else(|e| panic!("`{expression}` failed: {e}"))
        })
    }
}

const STAND_IN: &str = r#"
    let nowMs = 1000;
    let nextTimerId = 1;
    const timers = new Map();
    globalThis.performance = { now: () => nowMs };
    globalThis.setTimeout = (fn, delay) => {
      const id = nextTimerId++;
      timers.set(id, { fn, due: nowMs + Math.max(0, Number(delay) || 0), interval: null });
      return id;
    };
    globalThis.clearTimeout = (id) => {
      timers.delete(id);
    };
    globalThis.setInterval = (fn, delay) => {
      const id = nextTimerId++;
      const step = Math.max(1, Number(delay) || 1);
      timers.set(id, { fn, due: nowMs + step, interval: step });
      return id;
    };
    globalThis.clearInterval = (id) => {
      timers.delete(id);
    };
    globalThis.advanceTimers = (ms) => {
      const target = nowMs + ms;
      while (true) {
        let nextId = null;
        let nextEntry = null;
        for (const [id, entry] of timers.entries()) {
          if (entry.due <= target && (nextEntry === null || entry.due < nextEntry.due)) {
            nextId = id;
            nextEntry = entry;
          }
        }
        if (!nextEntry) {
          nowMs = target;
          break;
        }
        nowMs = nextEntry.due;
        if (nextEntry.interval !== null) {
          nextEntry.due = nowMs + nextEntry.interval;
        } else {
          timers.delete(nextId);
        }
        nextEntry.fn();
      }
    };
    globalThis.requestAnimationFrame = (fn) => globalThis.setTimeout(() => fn(nowMs), 16);
    globalThis.cancelAnimationFrame = (id) => globalThis.clearTimeout(id);
    globalThis.navigator = { userAgent: "TestAgent", maxTouchPoints: 0 };
    globalThis.window = globalThis;
    globalThis.addEventListener = () => {};
    globalThis.removeEventListener = () => {};
    const decks = [];
    class FakeAudio {
      constructor() {
        this._listeners = {};
        this._attrs = {};
        this.src = "";
        this.preload = "auto";
        this.crossOrigin = "";
        this.volume = 1;
        this.muted = false;
        this.playbackRate = 1;
        this.preservesPitch = true;
        this.paused = true;
        this.ended = false;
        this.readyState = 0;
        this.currentTime = 0;
        this.duration = NaN;
        this.buffered = { length: 0 };
        decks.push(this);
      }
      addEventListener(type, fn) {
        (this._listeners[type] ||= []).push(fn);
      }
      removeEventListener(type, fn) {
        this._listeners[type] = (this._listeners[type] || []).filter((other) => other !== fn);
      }
      emit(type) {
        for (const fn of (this._listeners[type] || []).slice()) {
          fn();
        }
      }
      getAttribute(name) {
        if (name === "src") return this.src;
        return this._attrs[name] ?? null;
      }
      setAttribute(name, value) {
        this._attrs[name] = value;
        if (name === "src") {
          this.src = String(value);
        }
      }
      removeAttribute(name) {
        delete this._attrs[name];
        if (name === "src") {
          this.src = "";
        }
      }
      load() {
        this.currentTime = 0;
        this.paused = true;
        this.ended = false;
      }
      play() {
        this.paused = false;
        this.ended = false;
        return Promise.resolve();
      }
      pause() {
        this.paused = true;
      }
    }
    globalThis.document = {
      createElement(tag) {
        if (tag === "audio") return new FakeAudio();
        return {};
      },
      visibilityState: "visible",
      addEventListener() {},
      removeEventListener() {},
    };
    globalThis.__decks = decks;
"#;

#[test]
fn engine_seek_to_zero_rewinds_loaded_track() {
    let bridge = BridgeHarness::new();
    bridge.run(
        r#"
        const noop = () => {};
        const deckA = document.createElement("audio");
        const deckB = document.createElement("audio");
        initMusicEngine(deckA, deckB, noop, noop, noop, noop, noop, noop, noop, noop, noop, noop);
        engineLoadTrack("/api/hub/music/stream/a", "t1", "q1", 0, 0, false, true, 1);
        deckA.readyState = 2;
        deckA.duration = 180;
        deckA.currentTime = 42;
        engineSeek(0);
        globalThis.__timeAfterSeek = deckA.currentTime;
        "#,
    );
    assert_eq!(bridge.read("globalThis.__timeAfterSeek"), "0");
}

#[test]
fn gapless_cleanup_does_not_wipe_same_url_preload() {
    let bridge = BridgeHarness::new();
    bridge.run(
        r#"
        const noop = () => {};
        let swapped = 0;
        const deckA = document.createElement("audio");
        const deckB = document.createElement("audio");
        initMusicEngine(
          deckA, deckB,
          noop, noop, noop, noop, noop, noop, noop, noop,
          () => {
            swapped += 1;
            // Repeat All on a short queue immediately preloads the previous URL back onto standby.
            setTimeout(() => {
              enginePreloadNext("/api/hub/music/stream/a", "t1", "q1", 0, false);
            }, 20);
          },
          noop,
        );
        engineLoadTrack("/api/hub/music/stream/a", "t1", "q1", 0, 0, false, true, 1);
        deckA.readyState = 4;
        deckA.duration = 100;
        deckA.currentTime = 99.98;
        deckA.paused = false;

        enginePreloadNext("/api/hub/music/stream/b", "t2", "q2", 0, false);
        deckB.readyState = 4;
        deckB.duration = 100;
        deckB.emit("canplay");

        deckA.emit("timeupdate");
        advanceTimers(200);

        globalThis.__swapped = swapped;
        globalThis.__standbySrc = deckA.src;
        globalThis.__activeSrc = deckB.src;
        globalThis.__standbyTime = deckA.currentTime;
        "#,
    );
    assert_eq!(bridge.read("globalThis.__swapped"), "1");
    assert_eq!(
        bridge.read("globalThis.__activeSrc"),
        "/api/hub/music/stream/b"
    );
    assert_eq!(
        bridge.read("globalThis.__standbySrc"),
        "/api/hub/music/stream/a"
    );
    assert_eq!(bridge.read("globalThis.__standbyTime"), "0");
}

#[test]
fn gapless_sync_preload_of_outgoing_track_rewinds_and_survives() {
    let bridge = BridgeHarness::new();
    bridge.run(
        r#"
        const noop = () => {};
        let swapped = 0;
        const deckA = document.createElement("audio");
        const deckB = document.createElement("audio");
        initMusicEngine(
          deckA, deckB,
          noop, noop, noop, noop, noop, noop, noop, noop,
          () => {
            swapped += 1;
            // Synchronous preload inside onDeckTransition for a short repeating queue.
            enginePreloadNext("/api/hub/music/stream/a", "t1", "q1", 0, false);
          },
          noop,
        );
        engineLoadTrack("/api/hub/music/stream/a", "t1", "q1", 0, 0, false, true, 1);
        deckA.readyState = 4;
        deckA.duration = 100;
        deckA.currentTime = 99.98;
        deckA.paused = false;

        enginePreloadNext("/api/hub/music/stream/b", "t2", "q2", 0, false);
        deckB.readyState = 4;
        deckB.duration = 100;
        deckB.emit("canplay");

        deckA.emit("timeupdate");
        advanceTimers(200);

        globalThis.__swapped = swapped;
        globalThis.__standbySrc = deckA.src;
        globalThis.__activeSrc = deckB.src;
        globalThis.__standbyTime = deckA.currentTime;
        "#,
    );
    assert_eq!(bridge.read("globalThis.__swapped"), "1");
    assert_eq!(
        bridge.read("globalThis.__activeSrc"),
        "/api/hub/music/stream/b"
    );
    assert_eq!(
        bridge.read("globalThis.__standbySrc"),
        "/api/hub/music/stream/a"
    );
    assert_eq!(bridge.read("globalThis.__standbyTime"), "0");
}
