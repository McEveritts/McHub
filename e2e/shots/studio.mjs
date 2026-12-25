// Where the pictures are taken: one browser, and a fresh McHub with the same data for every picture.
import { execFile } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { promisify } from 'node:util';
import { startServer } from '../lib/server.mjs';
import { Visit } from './visit.mjs';

/** The moment every picture is taken, a Wednesday evening. */
const NOW = Date.UTC(2026, 0, 14, 20, 10, 0);

/** The servers behind the pictures use this port and the 99 after it. */
const FIRST_PORT = Number(process.env.MCHUB_SHOTS_PORT || 28100);

/** The accounts of demo mode. */
const PASSWORDS = { alex: 'demo', sam: 'demo', admin: 'admin' };

/** Without these, a picture would depend a little on the machine's speed. */
const BROWSER_ARGS = [
  '--autoplay-policy=no-user-gesture-required',
  // Show an image only once it is decoded, and paint the same way every time.
  '--disable-checker-imaging',
  '--disable-partial-raster',
  '--disable-lcd-text',
  '--font-render-hinting=none',
  '--force-color-profile=srgb',
];

/** Builds the small library that stops the server's clock, or says why that did not work. */
async function buildClock(folder) {
  const mac = process.platform === 'darwin';
  const library = path.join(folder, mac ? 'fixed-clock.dylib' : 'fixed-clock.so');
  const source = path.join(import.meta.dirname, 'fixed-clock.c');
  try {
    await promisify(execFile)('cc', [mac ? '-dynamiclib' : '-shared', '-fPIC', '-O1', '-o', library, source]);
  } catch (error) {
    return { env: {}, problem: `no C compiler (${String(error.stderr || error.message).split('\n')[0]})` };
  }
  const load = mac ? 'DYLD_INSERT_LIBRARIES' : 'LD_PRELOAD';
  return { env: { [load]: library, MCHUB_FIXED_CLOCK: String(NOW / 1000) } };
}

/** Calls the server the way McHub's own pages do. */
async function call(url, method, address, cookie, body) {
  const response = await fetch(url + address, {
    method,
    headers: { Origin: url, 'Content-Type': 'application/json', ...(cookie && { Cookie: cookie }) },
    body: body && JSON.stringify(body),
  });
  if (!response.ok) throw new Error(`${method} ${address} answered ${response.status}`);
  return response;
}

export class Studio {
  #browser;
  #build;
  #clock;
  #cookies = {};
  #folder;
  /** The moment the pages show. The server runs a little behind, so nothing lies in the future. */
  #now = NOW + 30_000;
  /** Servers that were started in advance, so that no picture has to wait for one. */
  #ready = [];
  #servers = 0;
  #spare;

  /** `folder` is an empty folder for scratch files, `atOnce` how many pictures are taken at a time. */
  static async open({ build, folder, atOnce }) {
    const studio = new Studio();
    studio.#build = build;
    studio.#folder = folder;
    studio.#spare = Math.ceil(atOnce / 2);
    const browser = import('@playwright/test').then(({ chromium }) => chromium.launch({ args: BROWSER_ARGS }));
    browser.catch(() => {}); // Reported below, once the server is up.
    await studio.#prepareData();
    studio.#browser = await browser;
    return studio;
  }

  get browser() {
    return this.#browser;
  }

  /** Why the times in the pictures will differ from run to run, if they will. */
  get clockProblem() {
    return this.#clock.problem;
  }

  /** What every server starts with: demo data, everybody signed in, announcements read. */
  async #prepareData() {
    this.#clock = await buildClock(this.#folder);
    const server = await startServer({
      firstPort: FIRST_PORT,
      dataDir: path.join(this.#folder, 'data'),
      build: this.#build,
      env: this.#clock.env,
    });
    for (const [username, password] of Object.entries(PASSWORDS)) {
      const answer = await call(server.url, 'POST', '/api/hub/auth/login', null, { username, password });
      const cookie = answer.headers.getSetCookie()[0].split(';')[0];
      this.#cookies[username] = cookie;
      if (!this.#clock.problem && Math.abs(Date.parse(answer.headers.get('date')) - NOW) > 60_000) {
        this.#clock.problem = 'this server build ignores the stopped clock';
      }
      const { announcements } = await (await call(server.url, 'GET', '/api/hub/announcements', cookie)).json();
      for (const { id } of announcements) {
        await call(server.url, 'POST', `/api/hub/announcements/${id}/dismiss`, cookie, {});
      }
    }
    if (this.#clock.problem) this.#now = Date.now() + 30_000;
    await server.stop();
  }

  async #startServer() {
    const dataDir = path.join(this.#folder, `server-${++this.#servers}`);
    fs.cpSync(path.join(this.#folder, 'data'), dataDir, { recursive: true });
    const server = await startServer({
      firstPort: FIRST_PORT,
      dataDir,
      keepData: true,
      build: this.#build,
      env: this.#clock.env,
    });
    return {
      url: server.url,
      async stop() {
        await server.stop({ politely: false });
        fs.rmSync(dataDir, { recursive: true, force: true });
      },
    };
  }

  #takeServer() {
    while (this.#ready.length <= this.#spare) {
      const server = this.#startServer();
      server.catch(() => {}); // Whoever takes it sees the error.
      this.#ready.push(server);
    }
    return this.#ready.shift();
  }

  /**
   * Opens one page or state in one size and theme, and hands its pictures to `save(name, png)`.
   * Returns the visit with all it noticed.
   */
  async photograph({ entry, size, theme, recheck, save }) {
    const server = await this.#takeServer();
    const { touch = false, ...viewport } = size;
    const context = await this.#browser.newContext({
      baseURL: server.url,
      viewport,
      hasTouch: touch,
      isMobile: touch,
      colorScheme: theme,
      locale: 'en-US',
      timezoneId: 'UTC',
      serviceWorkers: 'block',
    });
    try {
      const cookie = this.#cookies[entry.account === undefined ? 'alex' : entry.account];
      if (cookie) {
        const [name, value] = cookie.split(/=(.*)/s);
        await context.addCookies([{ name, value, url: server.url }]);
        // The theme belongs to the account, and the server hands it to every device.
        const state = { device_id: 'pictures', device_label: 'Pictures', theme };
        await call(server.url, 'PUT', '/api/hub/sync/state', cookie, state);
      }
      const visit = new Visit({ entry, save, recheck });
      await visit.run(context, { now: this.#now, theme });
      return visit;
    } finally {
      await context.close();
      await server.stop();
    }
  }

  async close() {
    const waiting = await Promise.allSettled(this.#ready.splice(0));
    await Promise.all(waiting.map((server) => server.value?.stop()));
    await this.#browser?.close();
  }
}
