/**
 * Runs inside every page before McHub's own code, and makes time stand still, so that a picture does
 * not depend on the moment it is taken: the clock shows `now`, random numbers repeat, timers of more
 * than `longTimerMs` never fire, and videos stay at their first frame. It also picks the theme.
 *
 * Playwright sends this function to the browser as text, so it cannot use anything from outside.
 */
export function stopTime({ now, longTimerMs, theme }) {
  try {
    localStorage.setItem('mchub_theme', theme);
  } catch {
    return; // A blank page has no storage, and no time to stop.
  }

  const RealDate = Date;
  window.Date = new Proxy(RealDate, {
    construct: (target, args, made) =>
      Reflect.construct(target, args.length ? args : [now], made === window.Date ? target : made),
    apply: () => new RealDate(now).toString(),
    get: (target, key) => (key === 'now' ? () => now : Reflect.get(target, key)),
  });
  let seed = 1;
  Math.random = () => (seed = (seed * 48271) % 2147483647) / 2147483647;
  Crypto.prototype.getRandomValues = (array) => {
    const bytes = new Uint8Array(array.buffer, array.byteOffset, array.byteLength);
    for (let i = 0; i < bytes.length; i++) bytes[i] = Math.random() * 256;
    return array;
  };
  Crypto.prototype.randomUUID = () => {
    const hex = Array.from(crypto.getRandomValues(new Uint8Array(16)), (b) => b.toString(16).padStart(2, '0'));
    hex[6] = `4${hex[6][1]}`;
    hex[8] = `8${hex[8][1]}`;
    return hex.join('').replace(/^(.{8})(.{4})(.{4})(.{4})(.{12})$/, '$1-$2-$3-$4-$5');
  };

  // Videos and songs play, but stay where they started. McHub still sees the speed it asked for.
  const media = HTMLMediaElement.prototype;
  const speed = Object.getOwnPropertyDescriptor(media, 'playbackRate');
  const wanted = new WeakMap();
  const holdStill = (element) => {
    element.defaultPlaybackRate = 0;
    speed.set.call(element, 0);
  };
  Object.defineProperty(media, 'playbackRate', {
    ...speed,
    get() {
      return wanted.get(this) ?? 1;
    },
    set(value) {
      wanted.set(this, value);
      holdStill(this);
    },
  });
  const realPlay = media.play;
  media.play = function () {
    holdStill(this);
    return realPlay.call(this);
  };
  for (const event of ['loadstart', 'play']) {
    addEventListener(event, ({ target }) => target instanceof HTMLMediaElement && holdStill(target), true);
  }

  // Whether a long timer comes before the picture would depend on how fast the machine is.
  for (const name of ['setTimeout', 'setInterval']) {
    const real = window[name].bind(window);
    window[name] = (run, ms, ...args) => real(run, ms > longTimerMs ? 2 ** 31 - 1 : ms, ...args);
  }

  // A blinking text cursor is on every other picture.
  const noCursor = new CSSStyleSheet();
  noCursor.replaceSync('* { caret-color: transparent !important; }');
  document.adoptedStyleSheets = [noCursor];
}
