// One open page: watches for errors, waits until the page has finished, and takes its pictures.
import { finished, SHORT_TIMER_MS, watchContext } from '../lib/settled.mjs';
import { stopTime } from './stop-time.mjs';

/**
 * The longest wait for a page to finish. It is long because other work on the machine can make a
 * page ten times slower. The self-test shortens it.
 */
const FINISH_MS = Number(process.env.MCHUB_SHOTS_FINISH_MS || 60_000);
/** The longest wait for something to click on. */
const ACTION_MS = FINISH_MS / 2;
/** The longest wait for the next picture, whatever happens. */
const STUCK_MS = 180_000;
/** How much later `--recheck` looks again. */
const RECHECK_MS = 3000;
/** Some pages load more and more while one scrolls. */
const MAX_SCREENS = 6;

/** Playwright would hide the text cursor by changing every field, which looks like a page at work. */
const SCREENSHOT = { animations: 'disabled', caret: 'initial' };

const ERROR = { error: 'The answer did not arrive. Please try again.', code: 'upstream' };

const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const firstLine = (error) => String(error.message ?? error).split('\n')[0];
/** What went wrong with a click or a wait, and what it was looking for. */
const explain = (error) => {
  const target = String(error.message).match(/^ *- waiting for (.*)$/m)?.[1];
  return firstLine(error) + (target ? ` It was looking for ${target}` : '');
};
const withoutHost = (url) => url.replace(/^https?:\/\/[^/]+/, '');

export class Visit {
  problems = [];
  /** Text that does not fit, for every picture. */
  cutText = {};
  /** Pages that go on below their last picture. */
  endless = [];
  #entry;
  #limit;
  #page;
  #recheck;
  #save;

  constructor({ entry, save, recheck }) {
    this.#entry = entry;
    this.#save = save;
    this.#recheck = recheck;
  }

  async run(context, { now, theme }) {
    context.setDefaultTimeout(ACTION_MS);
    const { hold, fail } = this.#entry;
    await watchContext(context, { hold, still: true, first: [stopTime, { now, theme, longTimerMs: SHORT_TIMER_MS }] });
    if (hold) await context.route(hold, () => {});
    if (fail) await context.route(fail, (route) => route.fulfill({ status: 502, json: ERROR }));
    this.#page = await context.newPage();
    this.#watch();

    const stuck = new Promise((_, reject) => {
      this.#limit = setTimeout(() => reject(new Error(`gave up, no picture for ${STUCK_MS / 1000} s`)), STUCK_MS);
    });
    await Promise.race([this.#takePictures(), stuck]).catch((error) => this.#report(explain(error)));
    clearTimeout(this.#limit);
  }

  async #takePictures() {
    const { name, path, steps } = this.#entry;
    await this.#page.goto(path, { waitUntil: 'commit' });
    // If the page never gets ready, its picture shows more than a click that fails.
    if (steps && await this.#finished(name)) {
      await steps(this.#page, (part) => this.#pictures(`${name}-${part}`));
    }
    await this.#pictures(name);
  }

  /** Photographs the screen, and everything one has to scroll to. */
  async #pictures(name) {
    // The page behind a menu does not belong to the state, but a dialog may be longer than the screen.
    const options = { onlyDialog: !!this.#entry.steps };
    await this.#picture(name);
    for (let screen = 2; await this.#page.evaluate((o) => window.__watch.nextScreen(o), options); screen++) {
      if (screen > MAX_SCREENS) {
        this.endless.push(name);
        break;
      }
      await this.#picture(`${name}-${screen}`);
    }
    await this.#page.evaluate((o) => window.__watch.backToTop(o), options);
  }

  #report(problem) {
    if (!this.#entry.expect?.test(problem) && !this.problems.includes(problem)) this.problems.push(problem);
  }

  #watch() {
    const { fail } = this.#entry;
    const name = (request) => `${request.method()} ${withoutHost(request.url())}`;
    this.#page.on('pageerror', (error) => this.#report(`error in the page: ${firstLine(error)}`));
    this.#page.on('console', (message) => {
      if (message.type() !== 'error' || message.text().startsWith('Failed to load resource')) return;
      this.#report(`error in the console: ${message.text().split('\n')[0]}`);
    });
    this.#page.on('requestfailed', (request) => {
      const reason = request.failure()?.errorText;
      // The page itself gives up on requests it no longer needs.
      if (reason !== 'net::ERR_ABORTED') this.#report(`failed request: ${name(request)} (${reason})`);
    });
    this.#page.on('response', (response) => {
      if (response.status() < 400 || fail?.test(response.url())) return;
      this.#report(`failed request: ${name(response.request())} answered ${response.status()}`);
    });
  }

  /** Waits until the page has finished, and tells whether it has. If not, that is a problem to report. */
  async #finished(name) {
    const { hold, fail } = this.#entry;
    const why = await finished(this.#page, { limitMs: FINISH_MS, stillLoading: !!hold, noVideo: !!(hold || fail) });
    if (why) this.#report(`${name} did not finish: ${why.slice(0, 3).join(', ')}`);
    return !why;
  }

  async #picture(name) {
    let png;
    for (let attempt = 1; attempt <= 5; attempt++) {
      await this.#finished(name);
      const before = await this.#page.evaluate(() => window.__watch.changes());
      png = await this.#page.screenshot(SCREENSHOT);
      // If something moved while the picture was taken, take it again.
      if ((await this.#page.evaluate(() => window.__watch.changes())) === before) break;
    }
    await this.#save(name, png);
    this.#limit.refresh();
    this.cutText[name] = await this.#page.evaluate(() => window.__watch.cutText());
    if (!this.#recheck) return;
    await pause(RECHECK_MS);
    const later = await this.#page.screenshot(SCREENSHOT);
    if (!later.equals(png)) this.#report(`${name} still changed after its picture was taken`);
  }
}
