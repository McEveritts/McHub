/**
 * Runs inside every page before McHub's own code, and knows when the page has finished: McHub is
 * running, every answer has arrived, fonts and images are there, no timer is due, and nothing moves.
 *
 *   quietMs       a page has finished when nothing changed for this long
 *   shortTimerMs  and when no timer up to this long is running
 *   held          requests that never get an answer, as the source of a regular expression
 *   still         the page's time stands still, see shots/stop-time.mjs
 *
 * Playwright sends this function to the browser as text, so it cannot use anything from outside.
 */
export function watchPage({ quietMs, shortTimerMs, held, still }) {
  try {
    void localStorage;
  } catch {
    return; // A blank page has no storage, and nothing to watch.
  }
  // A test can stop the page's clock, but must not stop ours.
  const now = performance.now.bind(performance);
  const nextFrame = window.requestAnimationFrame.bind(window);

  const players = new Set();
  addEventListener('loadstart', ({ target }) => target instanceof HTMLMediaElement && players.add(target), true);
  const realPlay = HTMLMediaElement.prototype.play;
  HTMLMediaElement.prototype.play = function () {
    players.add(this); // Some are not part of the document, so their events don't come by here.
    return realPlay.call(this);
  };

  // --- What the page is waiting for ---
  const waiting = new Map();
  let changes = 0;
  let lastChange = '';
  const changed = (what) => {
    changes++;
    if (what) lastChange = what;
  };
  const wait = (what) => {
    const key = {};
    waiting.set(key, what);
    return () => {
      if (waiting.delete(key)) changed();
    };
  };
  const waitFor = (what, promise) => {
    const done = wait(what);
    promise.then(done, done);
    return promise;
  };
  const shorten = (url) => String(url).replace(location.origin, '').slice(0, 120);

  const realFetch = window.fetch;
  window.fetch = function (input, init) {
    const url = shorten(input?.url ?? input);
    const answer = realFetch.call(this, input, init);
    // A state like "still loading" holds back some answers for good.
    return held && new RegExp(held).test(url) ? answer : waitFor(`request ${url}`, answer);
  };
  for (const read of ['arrayBuffer', 'blob', 'formData', 'json', 'text']) {
    const real = Response.prototype[read];
    Response.prototype[read] = function () {
      return waitFor(`answer of ${shorten(this.url)}`, real.call(this));
    };
  }
  const realSend = XMLHttpRequest.prototype.send;
  XMLHttpRequest.prototype.send = function (body) {
    this.addEventListener('loadend', wait('a request'), { once: true });
    return realSend.call(this, body);
  };
  const RealWebSocket = window.WebSocket;
  window.WebSocket = class extends RealWebSocket {
    constructor(...args) {
      super(...args);
      // McHub's server greets every connection. Give up on that if it takes unusually long.
      const done = wait('the live connection');
      for (const event of ['message', 'error', 'close']) this.addEventListener(event, done, { once: true });
      this.addEventListener('message', () => changed());
      AbortSignal.timeout(3000).addEventListener('abort', done); // Also runs where long timers never do.
    }
  };

  // A short timer is about to do something, unless the same line of code keeps setting it again, like
  // a live stream that asks for news every second. That is counted from the last click, key or scroll.
  const realSetTimeout = window.setTimeout.bind(window);
  const realClearTimeout = window.clearTimeout.bind(window);
  const timers = new Map();
  const rounds = new Map();
  const input = () => rounds.clear();
  for (const event of ['pointerdown', 'keydown', 'input', 'scroll']) addEventListener(event, input, true);
  window.setTimeout = (run, ms = 0, ...args) => {
    const delay = Number(ms) || 0;
    if (delay > shortTimerMs || typeof run !== 'function') return realSetTimeout(run, delay, ...args);
    const place = `${delay} ${new Error().stack}`;
    const round = rounds.get(place) ?? 0;
    const id = realSetTimeout(() => {
      timers.delete(id);
      rounds.set(place, round + 1);
      run(...args);
    }, delay);
    if (round * Math.max(delay, 10) < 500) timers.set(id, `a timer of ${delay} ms`);
    return id;
  };
  window.clearTimeout = (id) => {
    timers.delete(id);
    realClearTimeout(id);
  };
  if (window.requestIdleCallback) {
    const real = window.requestIdleCallback.bind(window);
    window.requestIdleCallback = (run, options) => {
      const done = wait('work for a quiet moment');
      return real((deadline) => {
        done();
        run(deadline);
      }, { timeout: 200, ...options });
    };
  }

  // --- What moves ---
  const describe = (node) => {
    const element = node.nodeType === 1 ? node : node.parentElement;
    if (!element) return 'the document';
    const names = String(element.getAttribute('class') ?? '').trim().split(/\s+/).slice(0, 2).join('.');
    return element.tagName.toLowerCase() + (names && `.${names}`);
  };
  new MutationObserver((records) => {
    // Playwright adds a style to the root element while it takes a picture.
    const real = records.find((r) => r.type !== 'childList' || r.target !== document.documentElement);
    if (real) changed(describe(real.target));
  }).observe(document, { subtree: true, childList: true, attributes: true, characterData: true });
  new PerformanceObserver(() => changed('the layout')).observe({ type: 'layout-shift' });
  addEventListener('scroll', (event) => changed(`scrolling in ${describe(event.target)}`), true);

  // --- Has it finished? ---
  const onScreen = (element) => {
    const box = element.getBoundingClientRect();
    return box.width > 0 && box.height > 0 && box.bottom > 0 && box.right > 0
      && box.top < innerHeight && box.left < innerWidth;
  };
  /** Until its first frame is there. A still page also shows how much of the file has arrived. */
  const isLoading = (player) => {
    if (!player.currentSrc || player.error || (player.paused && player.preload === 'none')) return false;
    if (player instanceof HTMLVideoElement && !onScreen(player)) return false;
    if (player.readyState < player.HAVE_CURRENT_DATA) return true;
    return still && player.networkState === player.NETWORK_LOADING && !player.currentSrc.startsWith('blob:');
  };
  const reasons = ({ stillLoading, noVideo }) => {
    const boot = document.getElementById('mh-boot');
    if (boot) return [boot.classList.contains('mh-boot--failed') ? 'McHub could not start' : 'McHub is starting'];
    if (!document.body || document.readyState !== 'complete') return ['the page itself'];
    if (waiting.size) return [...waiting.values()];
    if (timers.size) return [...timers.values()];
    if (document.fonts.status !== 'loaded') return ['fonts'];
    const images = [...document.images].filter((i) => !i.complete && onScreen(i));
    if (images.length) return images.map((i) => `image ${shorten(i.currentSrc || i.src)}`);
    if (!noVideo && [...players].some(isLoading)) return ['a video or song'];
    if (stillLoading) return [];
    return [...document.querySelectorAll('[aria-busy="true"], [class*="skel"]')].filter(onScreen)
      .slice(0, 1).map((element) => `a loading placeholder, ${describe(element)}`);
  };
  /** Jumps to the end of everything that moves once. What moves forever is left to Playwright. */
  const endAnimations = () => {
    for (const animation of document.getAnimations()) {
      const end = animation.effect?.getComputedTiming().endTime;
      if (animation.playState !== 'running' || !Number.isFinite(end)) continue;
      if (animation.timeline !== document.timeline) continue;
      try {
        animation.finish();
        changed(`the animation of ${describe(animation.effect.target ?? document.body)}`);
      } catch {
        // It cannot be finished; then it counts as one that moves forever.
      }
    }
  };
  /** Pages update a player whenever its time moves on. On a still page, say that it did. */
  const updatePlayers = () => {
    const ready = [...players].filter((player) => player.readyState);
    for (const player of ready) for (const event of ['progress', 'timeupdate']) player.dispatchEvent(new Event(event));
    return ready.length > 0;
  };

  // --- What does not fit ---
  const isVisible = (element) => element.checkVisibility({ visibilityProperty: true });
  const scrolls = (element) => /auto|scroll/.test(getComputedStyle(element).overflowY)
    && element.scrollHeight > element.clientHeight + 1;
  /** The largest area that scrolls: of the open dialog, or of the page. */
  const scrollArea = (onlyDialog) => {
    const dialog = [...document.querySelectorAll('[role="dialog"], [role="alertdialog"]')].filter(onScreen).pop();
    if (!dialog && onlyDialog) return null;
    const size = (element) => element.clientWidth * element.clientHeight;
    const areas = [...(dialog ?? document).querySelectorAll('*')].filter((e) => onScreen(e) && scrolls(e));
    if (dialog && scrolls(dialog)) areas.push(dialog);
    if (!dialog && document.scrollingElement.scrollHeight > innerHeight + 1) areas.push(document.scrollingElement);
    return areas.sort((one, two) => size(two) - size(one))[0];
  };
  const showsSomething = (element) => element.matches('img, svg, video, canvas, button, input, select, textarea')
    || [...element.childNodes].some((node) => node.nodeType === Node.TEXT_NODE && node.data.trim());
  /** Whether an area has more to see further down than its padding. */
  const hidesBelow = (area) => {
    const bottom = area === document.scrollingElement ? innerHeight : area.getBoundingClientRect().top + area.clientHeight;
    return [...area.querySelectorAll('*')].some((element) => {
      const box = element.getBoundingClientRect();
      return box.bottom > bottom + 4 && box.width > 2 && box.height > 2 && showsSomething(element) && isVisible(element);
    });
  };
  /** Whether a box cuts something off that lies in it. Tiny boxes hide text for screen readers. */
  const cuts = (box, rects) => {
    const { overflowX, overflowY } = getComputedStyle(box);
    if (overflowX === 'visible' && overflowY === 'visible') return false;
    const { left, right, top, bottom, width, height } = box.getBoundingClientRect();
    if (width < 3 || height < 3) return false;
    return rects.some((r) => (overflowX !== 'visible' && (r.left < left - 1 || r.right > right + 1))
      || (overflowY !== 'visible' && (r.top < top - 1 || r.bottom > bottom + 1)));
  };

  window.__watch = {
    changes: () => changes,

    /**
     * Resolves to null once the page has finished, or to what it was still waiting for. Some states
     * never get that far: `stillLoading` keeps its placeholders, `noVideo` has no picture to show.
     */
    async finished({ limitMs, ...state }) {
      const start = now();
      let seen = -1;
      let quietSince = 0;
      let frames = 0;
      let updated = false;
      let why = [];
      for (;;) {
        await new Promise(nextFrame);
        endAnimations();
        const time = now();
        const open = reasons(state);
        if (open.length || changes !== seen) {
          why = open.length ? open : [`changes in ${lastChange || 'the page'}`];
          seen = changes;
          quietSince = time;
          frames = 0;
          if (open[0] === 'McHub could not start') return why;
        } else if (++frames >= 3 && time - quietSince >= quietMs) {
          await Promise.all([...document.images].filter(onScreen).map((i) => i.decode().catch(() => {})));
          if (changes === seen && (!still || updated || !updatePlayers())) return null;
          updated = true;
          seen = -1;
        }
        if (time - start > limitMs) return why;
      }
    },

    /** Goes down by most of a screen. False if there was nothing more to see. */
    nextScreen({ onlyDialog }) {
      const area = scrollArea(onlyDialog);
      if (!area || area.scrollHeight - area.clientHeight - area.scrollTop < 2 || !hidesBelow(area)) return false;
      area.scrollTop += area.clientHeight * 0.85;
      return true;
    },
    backToTop({ onlyDialog }) {
      scrollArea(onlyDialog)?.scrollTo(0, 0);
    },

    /**
     * Text on the screen of which people see only a part. What they can scroll to is fine, and so is
     * a number that turns into a dot.
     */
    cutText() {
      const found = new Set();
      const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
      while (walker.nextNode()) {
        const node = walker.currentNode;
        const text = node.data.trim();
        if (text.length < 3 || !onScreen(node.parentElement) || !isVisible(node.parentElement)) continue;
        const range = document.createRange();
        range.selectNodeContents(node);
        const rects = [...range.getClientRects()];
        for (let box = node.parentElement; box && box !== document.body; box = box.parentElement) {
          const { overflowX, overflowY } = getComputedStyle(box);
          if (/auto|scroll/.test(overflowX + overflowY)) break;
          if (!cuts(box, rects)) continue;
          found.add(text.slice(0, 80));
          break;
        }
      }
      return [...found];
    },
  };
}
