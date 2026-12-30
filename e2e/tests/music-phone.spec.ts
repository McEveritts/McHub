import { devices, type Page } from '@playwright/test';
import {
  clearMusicQueue,
  expect,
  expectMusicPlaying,
  heading,
  homeGreeting,
  miniPlayer,
  musicTest as test,
  nowPlaying,
} from './music-fixtures';

const { defaultBrowserType: _, ...phone } = devices['Pixel 7'];
test.use({ ...phone });

async function expectFitsScreen(page: Page) {
  const overflow = () =>
    page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
  await expect.poll(overflow, { message: 'the page should not scroll sideways' }).toBeLessThanOrEqual(0);
}

test.beforeEach(async ({ page, baseURL }) => {
  await clearMusicQueue(page, baseURL!);
});

test('phone navigation shows the Music tab, moves Chat to Account menu, and Music fits the screen', async ({
  page,
}) => {
  await page.goto('/');
  await expect(homeGreeting(page, 'alex')).toBeVisible();
  await expectFitsScreen(page);

  const tabs = page.getByRole('navigation', { name: 'Mobile navigation' });
  await expect(tabs.getByRole('button', { name: 'Home' })).toBeVisible();
  await expect(tabs.getByRole('button', { name: 'Library' })).toBeVisible();
  await expect(tabs.getByRole('button', { name: 'Music' })).toBeVisible();
  await expect(tabs.getByRole('button', { name: 'YouTube' })).toBeVisible();
  await expect(tabs.getByRole('button', { name: 'Requests' })).toBeVisible();
  await expect(tabs.getByRole('button', { name: 'Chat' })).toHaveCount(0);

  // Chat moved into Account menu.
  await page.getByRole('button', { name: 'Account and display settings' }).tap();
  await expect(page.getByRole('menuitem', { name: 'Chat' })).toBeVisible();
  await page.keyboard.press('Escape');

  // Open Music from the bottom tab bar.
  await tabs.getByRole('button', { name: 'Music' }).tap();
  await expect(page).toHaveURL('/music');
  await expect(page.getByRole('navigation', { name: 'Music sections' })).toBeVisible();
  await expectFitsScreen(page);

  // Browse an album and play a song on the phone layout.
  await page.goto('/music/album/alb_01');
  await expect(heading(page, /Frequency Atlas/)).toBeVisible();
  await expectFitsScreen(page);

  await page.getByRole('main').getByRole('button', { name: 'Play Beacon Over West Pier', exact: true }).tap();
  await expect(miniPlayer(page)).toBeVisible();
  await expectMusicPlaying(page);
  await expectFitsScreen(page);

  // Open Now Playing on phone.
  await miniPlayer(page).getByRole('button', { name: /Open Now Playing|Beacon Over West Pier/ }).first().tap();
  await expect(nowPlaying(page)).toBeVisible();
  await expectFitsScreen(page);
});
