# McHub in a browser

Tools that open McHub in Chromium. They run the real server in demo mode, so they need no Jellyfin.

- **Smoke tests** use McHub the way a person would: signing in and out, browsing, playing a sample
  clip, reading the TV guide, chatting, and being refused admin pages. Any uncaught error in a page
  fails the test that hit it.
- **Checks** answer a question once, with the same servers and sign-ins.
- **Pictures** show every page and many states in three sizes and both themes, and what changed since
  an earlier run.

They need Node.js 20.11 or newer. Nothing outside this folder depends on it.

## Build and install

```bash
# From the repository root: build what the browser opens.
python3 scripts/web_dist.py               # CI's web app if you have not changed it, else a build
cargo build --locked -p mchub-server

cd e2e
npm ci --ignore-scripts
npx playwright install chromium           # once per machine
```

If your builds are somewhere else, point `MCHUB_E2E_SERVER` at the server binary and
`MCHUB_E2E_DIST` at the web app's folder.

## Run the smoke tests

```bash
npx playwright test
npx playwright test --workers 2           # if the machine is needed for other things
```

The tests run on several workers at once: a quarter of the processors, from 2 to 8, and 2 in CI.
Every worker starts a server of its own with an empty database, and stops it at the end. The first
one takes port 28600 (`MCHUB_E2E_PORT` picks another), and the others follow in steps of 100. A port
that is in use is skipped.

After a failure, open the recording of what the browser did:

```bash
npx playwright show-trace test-results/<test>/trace.zip
```

In CI the same files are in the artifacts of the `browser-smoke` job.

### Writing tests

- Import `test` from `tests/fixtures.ts`, not from Playwright: it starts the server, signs in, and
  watches for page errors. Tests start as the member `alex`; `test.use({ account: 'admin' })`
  changes that, and `null` starts signed out.
- Find things by role and label, never by CSS class. If something has no usable label, give it one.
- Wait for what a person would see. No fixed sleeps, and no screenshot comparisons.
- Tests on the same worker share its server, and which tests those are changes from run to run. So
  expect other tests to have left messages and watch progress behind, but never rely on it.
- There are no retries. A test that fails now and then needs fixing, not repeating. Often it is too
  slow for something on the page, like player controls that hide after 3 seconds. Then it also fails
  with `MCHUB_E2E_SLOW=4000`, which adds 4 seconds to every step.

## Check something once

Does this menu fit on a small phone? Does anything stick out of a page? For questions that nobody
asks again tomorrow, write a test into `e2e/checks/`, which Git ignores:

```ts
// e2e/checks/fits.spec.ts
import { expect, settled, test } from '../tests/fixtures';

for (const width of [390, 820, 1440]) {
  for (const path of ['/', '/epg', '/youtube', '/requests']) {
    test(`${path} fits into ${width} pixels`, async ({ page }) => {
      await page.setViewportSize({ width, height: 900 });
      await page.goto(path);
      await settled(page);
      expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(width);
    });
  }
}
```

```bash
npm run check -- fits
```

That is all: each of the twelve gets a signed-in page, and they run side by side on servers of their
own. Make every case a test instead of writing one long script. Then the cases run at once, and one
that fails does not hide the others. `checks/results` has a picture of every page that failed.

`settled` waits until the page has everything and nothing on it moves. A fixed wait is too long on
most days, and too short on a busy machine.

To measure speed, add `--workers 1`, so that the checks don't slow each other down.

## Take pictures

```bash
npm run shots -- --pages /epg,youtube* --out before    # by address or by name, * is any text
# ... change something and build it ...
npm run shots -- --pages /epg,youtube* --against before
```

The second run lists the pages that changed, and draws every change once on a sheet: before, after,
and where on the page. Without `--against` you get overview sheets, about twelve pictures on each.
Look at the sheets first, and open single pictures only for details. Long pages are photographed
screen by screen, as `home`, `home-2` and so on. Runs are kept in `e2e/.shots`.

Name the pages that you changed. All pages in every size and theme are 700 pictures, which takes ten
minutes on a busy machine.

At the end the tool lists text that does not fit into its place, page errors, failed requests, and
pages that did not finish within a minute. It exits with 1 after a problem (cut text is none), and
with 2 if it could not take the pictures. `--help` explains all options; these are easy to miss:

- `--expect-same --against before` fails if anything changed. Use it for a change that must not be
  visible.
- `--from <file>` uses another page list, for states that you only need today.

### Add a page

Pages, states, sizes and themes are in [`shots/pages.mjs`](shots/pages.mjs); most need one line.
Then check once that the picture is not taken too early:

```bash
npm run shots -- --pages my-page --recheck
```

### Why two runs give identical files

- Every picture gets its own server, copied from one that was prepared at the start. Otherwise pages
  of one account change each other: read markers, "continue where you left off", the last theme.
- Time stands still on a Wednesday evening in January 2026, for the server (`shots/fixed-clock.c`,
  which needs a C compiler) and for the page (`shots/stop-time.mjs`). Random numbers repeat. Videos
  and songs play, but stay at their start. Timers of more than a second never fire, so a message that
  hides after 5 seconds is always there.
- A picture is taken when `settled` would return (`lib/watch-page.mjs`). There are no fixed waits.

So a difference means that McHub, the browser or the fonts of the machine changed. Compare only
pictures from the same machine.

After changing the tool, run `npm run shots -- --self-test`. It needs the browser, but no build.

## Updating Playwright

Each Playwright version drives one exact browser build, and CI uses the browsers already installed
on its machine. Run `npx playwright install chromium` there before merging a new version. Pictures
from before the update can look slightly different.
