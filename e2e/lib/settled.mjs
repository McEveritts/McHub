// Tells when a page has finished, so that nobody has to guess with a fixed wait.
import { watchPage } from './watch-page.mjs';

/** A page has finished when nothing changed for this long... */
const QUIET_MS = 100;
/** ...and no timer up to this long is running. */
export const SHORT_TIMER_MS = 1000;

/** The requests of every watched page that have no answer yet. */
const openRequests = new WeakMap();

/** A function with its options, as the text of a script. */
const script = (run, options) => `(${run})(${JSON.stringify(options)});\n`;

/**
 * Watches all pages of a context. Call it before the first page opens.
 *
 *   hold   requests that never get an answer, and that nobody should wait for
 *   first  a function and its options, to run in every page before anything else
 *   still  whether that function makes time stand still
 */
export async function watchContext(context, { hold, first, still = false } = {}) {
  context.on('page', (page) => {
    const open = new Set();
    openRequests.set(page, open);
    page.on('request', (request) => {
      const endless = ['media', 'websocket', 'eventsource'].includes(request.resourceType());
      if (!endless && !hold?.test(request.url())) open.add(request);
    });
    page.on('requestfinished', (request) => open.delete(request));
    page.on('requestfailed', (request) => open.delete(request));
  });
  const watch = script(watchPage, { quietMs: QUIET_MS, shortTimerMs: SHORT_TIMER_MS, held: hold?.source, still });
  // One script, because nothing promises the order of several.
  await context.addInitScript({ content: (first ? script(...first) : '') + watch });
}

/** What a page is waiting for, or null if it has finished. */
async function missing(page, open, options) {
  const requests = () => [...open].map((request) => `request ${request.url().replace(/^\w+:\/\/[^/]+/, '').slice(0, 120)}`);
  if (open.size) return requests();
  const why = await page.evaluate((o) => window.__watch?.finished(o) ?? ['a page to open'], options).catch((error) => {
    // Another page took the place of this one, for example after signing in.
    if (/context was destroyed|navigation/.test(error.message)) return ['a page to open'];
    throw error;
  });
  return why ?? (open.size ? requests() : null);
}

/**
 * Waits until a page has finished. Returns null, or what it was still waiting for after `limitMs`.
 * Some states never get that far: `stillLoading` keeps its placeholders, and `noVideo` has no
 * picture to show.
 */
export async function finished(page, { limitMs = 60_000, stillLoading = false, noVideo = false } = {}) {
  const open = openRequests.get(page);
  if (!open) throw new Error('Nobody watches this page, so nobody knows when it has finished.');
  const until = performance.now() + limitMs;
  for (;;) {
    const why = await missing(page, open, { limitMs: Math.max(until - performance.now(), 1), stillLoading, noVideo });
    if (!why || why[0] === 'McHub could not start' || performance.now() >= until) return why;
    await new Promise((resolve) => setTimeout(resolve, 15));
  }
}
