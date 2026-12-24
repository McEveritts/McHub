import fs from 'node:fs';
import path from 'node:path';
import { defineConfig, devices } from '@playwright/test';
import type { SmokeOptions } from './tests/fixtures';

const port = Number(process.env.MCHUB_E2E_PORT ?? 28620);
const baseURL = `http://127.0.0.1:${port}`;

// What the tests run against. Build both first; see README.md.
const server = process.env.MCHUB_E2E_SERVER
  ? path.resolve(process.env.MCHUB_E2E_SERVER)
  : path.resolve(import.meta.dirname, '../target/debug/mchub-server');
const dist = path.resolve(import.meta.dirname, '../dist');
if (!fs.existsSync(server)) {
  throw new Error(`No server at ${server}. Build it with: cargo build --locked -p mchub-server`);
}
if (!fs.existsSync(path.join(dist, 'index.html'))) {
  throw new Error(`No web app in ${dist}. Build it with: trunk build --release`);
}
const dataDir = path.join(import.meta.dirname, '.data');

export default defineConfig<SmokeOptions>({
  testDir: './tests',
  // One server and three demo accounts are shared by every test, so they run one at a time.
  workers: 1,
  fullyParallel: false,
  // No retries: a test that only passes the second time is a bug in the test or in McHub.
  retries: 0,
  forbidOnly: !!process.env.CI,
  timeout: 60_000,
  expect: { timeout: 15_000 },
  reporter: 'list',
  use: {
    ...devices['Desktop Chrome'],
    baseURL,
    trace: 'retain-on-failure',
    screenshot: 'only-on-failure',
  },
  webServer: {
    // Every run starts from an empty database, so nothing carries over from the last one.
    command: `rm -rf "${dataDir}" && exec "${server}"`,
    url: `${baseURL}/api/hub/health`,
    reuseExistingServer: false,
    gracefulShutdown: { signal: 'SIGTERM', timeout: 5_000 },
    stdout: 'ignore',
    stderr: 'pipe',
    env: {
      MCHUB_DEMO_MODE: 'true',
      MCHUB_BIND: `127.0.0.1:${port}`,
      MCHUB_PUBLIC_URL: baseURL,
      MCHUB_TRUST_PROXY: 'false',
      MCHUB_DATA_DIR: dataDir,
      MCHUB_DIST_DIR: dist,
      // Demo data is only served while no real media server is configured.
      JELLYFIN_URL: '',
      JELLYSEERR_URL: '',
    },
  },
});
