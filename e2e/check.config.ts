// For checks that nobody needs tomorrow. See "Check something once" in README.md.
import { defineConfig } from '@playwright/test';
import base from './playwright.config';
import type { SmokeOptions } from './tests/fixtures';

export default defineConfig<SmokeOptions>({
  ...base,
  testDir: './checks',
  outputDir: './checks/results',
  // Recording every test takes half as much processor time again. `--trace on` does it when needed.
  use: { ...base.use, watched: true, trace: 'off' },
});
