import { devices, type Page } from '@playwright/test';
import { accounts, expect, expectPlaying, heading, homeGreeting, signIn, test } from './fixtures';

const { defaultBrowserType: _, ...phone } = devices['Pixel 7'];
test.use({ ...phone, account: null });

async function expectFitsScreen(page: Page) {
  const overflow = () =>
    page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
  await expect.poll(overflow, { message: 'the page should not scroll sideways' }).toBeLessThanOrEqual(0);
}

test('the main pages work on a phone', async ({ page }) => {
  await page.goto('/');
  await signIn(page, 'sam', accounts.sam.password);
  await expect(homeGreeting(page, 'sam')).toBeVisible();
  await expect(page.getByRole('navigation', { name: 'Primary' })).toBeHidden();
  await expectFitsScreen(page);
  const tabs = page.getByRole('navigation', { name: 'Mobile navigation' });

  await test.step('library', async () => {
    await tabs.getByRole('button', { name: 'Library' }).tap();
    await expect(heading(page, 'Library')).toBeVisible();
    await expect(page.getByRole('link', { name: 'Arrival' })).toBeVisible();
    await expectFitsScreen(page);
  });

  await test.step('chat', async () => {
    await tabs.getByRole('button', { name: 'Chat' }).tap();
    await expect(page.getByRole('article').first()).toBeVisible();
    await expect(page.getByRole('textbox', { name: 'Write a message' })).toBeVisible();
    await expectFitsScreen(page);
  });

  await test.step('TV guide', async () => {
    await page.getByRole('button', { name: 'Account and display settings' }).tap();
    await page.getByRole('menuitem', { name: 'TV Guide' }).tap();
    await expect(heading(page, 'TV Guide')).toBeVisible();
    await expect(page.getByRole('region', { name: 'Channel schedule cards' })).toBeVisible();
    await expectFitsScreen(page);
  });

  await test.step('playback', async () => {
    await page.getByRole('link', { name: 'Watch CBS Local HD' }).tap();
    await expect(page).toHaveURL('/watch/demo-live-cbs');
    await expectPlaying(page);
  });
});
