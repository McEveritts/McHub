import { test as base, expect, type BrowserContext, type Page } from '@playwright/test';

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
};

type Fixtures = SmokeOptions & {
  /** Uncaught errors from every page of the test. Anything left in it fails the test. */
  pageErrors: string[];
  /** Opens a second browser, signed in as someone else, next to `page`. */
  openAs: (account: Account) => Promise<Page>;
};

type WorkerFixtures = {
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

  sessionFor: [
    async ({ playwright }, use, workerInfo) => {
      const baseURL = workerInfo.project.use.baseURL!;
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

  context: async ({ context, pageErrors }, use) => {
    collectErrors(context, pageErrors);
    await use(context);
  },

  openAs: async ({ browser, contextOptions, sessionFor, pageErrors }, use) => {
    const opened: BrowserContext[] = [];
    await use(async (account) => {
      const context = await browser.newContext({
        ...contextOptions,
        storageState: await sessionFor(account),
      });
      opened.push(context);
      collectErrors(context, pageErrors);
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
