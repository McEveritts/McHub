import { defineConfig, devices } from '@playwright/test';
import { fairShare, findBuild } from './lib/server.mjs';
import type { SmokeOptions } from './tests/fixtures';

// Say at once what is missing, not once per test.
findBuild();

export default defineConfig<SmokeOptions>({
  testDir: './tests',
  // Every worker starts a server of its own (see tests/fixtures.ts), so tests can run at once.
  fullyParallel: true,
  // CI runs several jobs on one machine, so each gets by with two.
  workers: process.env.CI ? 2 : fairShare,
  // No retries: a test that only passes the second time is a bug in the test or in McHub.
  retries: 0,
  forbidOnly: !!process.env.CI,
  // Other work on the machine can make a page ten times slower. Long limits cost nothing while the
  // tests pass.
  timeout: 120_000,
  expect: { timeout: 30_000 },
  reporter: 'list',
  use: {
    ...devices['Desktop Chrome'],
    trace: 'retain-on-failure',
    screenshot: 'only-on-failure',
    // Slows down every step, to find tests that only pass if they are quick enough.
    launchOptions: { slowMo: Number(process.env.MCHUB_E2E_SLOW || 0) },
  },
});
