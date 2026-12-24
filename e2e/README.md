# Browser smoke tests

A short Playwright suite that opens McHub in Chromium and uses it the way a person would: signing
in and out, browsing, playing a sample clip, reading the TV guide, chatting, and being refused
admin pages. It runs the real server in demo mode, so it needs no Jellyfin. Any uncaught error in a
page fails the test that hit it.

It needs Node.js 20.11 or newer. Nothing outside this folder depends on it.

## Run it

```bash
# From the repository root: build what the tests run against.
trunk build --release                     # or unpack the dist/ artifact of a CI run
cargo build --locked -p mchub-server

cd e2e
npm ci --ignore-scripts
npx playwright install chromium           # once per machine
npx playwright test
```

If your builds go somewhere else, point `MCHUB_E2E_SERVER` at the server binary.

Each run starts its own server on port 28620 (`MCHUB_E2E_PORT` picks another) with an empty
database in `e2e/.data`, and stops it at the end. After a failure, open the recording of what the
browser did:

```bash
npx playwright show-trace test-results/<test>/trace.zip
```

In CI the same files are in the artifacts of the `browser-smoke` job.

## Writing tests

- Import `test` from `tests/fixtures.ts`, not from Playwright: it signs in and watches for page
  errors. Tests start as the member `alex`; `test.use({ account: 'admin' })` changes that, and
  `null` starts signed out.
- Find things by role and label, never by CSS class. If something has no usable label, give it one.
- Wait for what a person would see. No fixed sleeps, and no screenshot comparisons.
- Tests share one server, so expect earlier tests to have left messages and watch progress behind.
- There are no retries. A test that fails now and then needs fixing, not repeating.

## Updating Playwright

Each Playwright version drives one exact browser build, and CI uses the browsers already installed
on its machine. Run `npx playwright install chromium` there before merging a new version.
