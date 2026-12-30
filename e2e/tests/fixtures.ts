import path from 'node:path';
import { test as base, expect, type BrowserContext, type Page } from '@playwright/test';
import { scratchFolder } from '../lib/guard.mjs';
import { startServer } from '../lib/server.mjs';
import { finished, watchContext } from '../lib/settled.mjs';

/**
 * The port of the first worker. The parallel jobs of CI get neighbouring numbers here, so every
 * other port of a run is whole hundreds away: then no run ever takes the port of another one.
 */
const firstPort = Number(process.env.MCHUB_E2E_PORT || 28600);

/** The accounts every demo-mode server has. */
export const accounts = {
  alex: { password: 'demo', firstName: 'Alex' },
  sam: { password: 'demo', firstName: 'Sam' },
  admin: { password: 'admin', firstName: 'Taylor' },
} as const;

export type Account = keyof typeof accounts;
type Session = Awaited<ReturnType<BrowserContext['storageState']>>;

export type SmokeOptions = {
  /** Who `page` is signed in as when the test starts; `null` is a signed-out visitor. */
  account: Account | null;
  /** Lets `settled` work. The smoke tests go without, so that McHub runs exactly as it is. */
  watched: boolean;
};

type Fixtures = SmokeOptions & {
  /** Uncaught errors from every page of the test. Anything left in it fails the test. */
  pageErrors: string[];
  /** Opens a second browser, signed in as someone else, next to `page`. */
  openAs: (account: Account) => Promise<Page>;
};

type WorkerFixtures = {
  /** This worker's own McHub, started with an empty database. No other worker uses it. */
  server: { url: string };
  /** Signs in once per account and hands out that session, to stay clear of the sign-in limit. */
  sessionFor: (account: Account) => Promise<Session>;
};

function collectErrors(context: BrowserContext, errors: string[]) {
  context.on('weberror', (webError) => {
    const error = webError.error();
    errors.push(`${webError.page()?.url() ?? 'unknown page'}: ${error.stack ?? error.message}`);
  });
}

export const test = base.extend<Fixtures, WorkerFixtures>({
  account: ['alex', { option: true }],
  watched: [false, { option: true }],

  server: [
    async ({}, use, { parallelIndex, config }) => {
      const server = await startServer({
        firstPort: firstPort + parallelIndex * 100,
        step: config.workers * 100,
        dataDir: scratchFolder(path.join(import.meta.dirname, '../.data')),
      });
      await use(server);
      await server.stop();
    },
    { scope: 'worker', timeout: 90_000 },
  ],

  baseURL: async ({ server }, use) => {
    await use(server.url);
  },

  sessionFor: [
    async ({ playwright, server }, use) => {
      const baseURL = server.url;
      const sessions = new Map<Account, Session>();
      await use(async (account) => {
        const known = sessions.get(account);
        if (known) return known;
        // McHub refuses a sign-in that doesn't come from its own pages.
        const api = await playwright.request.newContext({
          baseURL,
          extraHTTPHeaders: { Origin: baseURL },
        });
        const response = await api.post('/api/hub/auth/login', {
          data: { username: account, password: accounts[account].password },
        });
        expect(response.status(), `signing in as ${account}`).toBe(200);
        const session = await api.storageState();
        await api.dispose();
        sessions.set(account, session);
        return session;
      });
    },
    { scope: 'worker' },
  ],

  storageState: async ({ account, sessionFor }, use) => {
    await use(account ? await sessionFor(account) : undefined);
  },

  pageErrors: [
    async ({}, use) => {
      const errors: string[] = [];
      await use(errors);
      expect(errors, 'uncaught errors in the page').toEqual([]);
    },
    { auto: true },
  ],

  context: async ({ context, pageErrors, watched }, use) => {
    collectErrors(context, pageErrors);
    if (watched) await watchContext(context);
    await use(context);
  },

  openAs: async ({ browser, contextOptions, sessionFor, pageErrors, watched }, use) => {
    const opened: BrowserContext[] = [];
    await use(async (account) => {
      const context = await browser.newContext({
        ...contextOptions,
        storageState: await sessionFor(account),
      });
      opened.push(context);
      collectErrors(context, pageErrors);
      if (watched) await watchContext(context);
      return context.newPage();
    });
    for (const context of opened) await context.close();
  },
});

export { expect };

/** Fills in and submits the sign-in form. */
export async function signIn(page: Page, username: string, password: string) {
  await page.getByLabel('Username').fill(username);
  await page.getByLabel('Password', { exact: true }).fill(password);
  await page.getByRole('button', { name: 'Sign in', exact: true }).click();
}

/** Waits until the page has loaded everything and nothing on it moves. Only in checks/. */
export async function settled(page: Page) {
  expect(await finished(page), 'what the page is still waiting for').toBeNull();
}

/** The page's main heading, which only appears once the page itself has rendered. */
export function heading(page: Page, name: string | RegExp) {
  return page.getByRole('heading', { level: 1, name, exact: typeof name === 'string' });
}

/** Home greets people by first name, so this also proves who is signed in. */
export function homeGreeting(page: Page, account: Account) {
  return heading(page, new RegExp(`, ${accounts[account].firstName}$`));
}

/** The player's video. The YouTube player keeps a hidden one of its own outside the main area. */
export function playerVideo(page: Page) {
  return page.getByRole('main').locator('video');
}

/** The YouTube player, which stays on the page while people browse. */
export function youtubePlayer(page: Page) {
  return page.getByLabel('YouTube player');
}

/** Passes once the clip is really moving, not merely loaded. */
export async function expectPlaying(page: Page, video = playerVideo(page)) {
  const position = () => video.evaluate((el: HTMLVideoElement) => el.currentTime);
  await expect(video).toHaveJSProperty('paused', false);
  const start = await position();
  await expect.poll(position, { message: 'the clip should move forward' }).toBeGreaterThan(start + 1);
}
