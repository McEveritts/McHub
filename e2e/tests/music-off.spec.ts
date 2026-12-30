import { devices } from '@playwright/test';
import { expect, homeGreeting, musicOffTest as test } from './music-fixtures';

test('when Music is off, there is no Music tab and /music refuses', async ({ page }) => {
  await page.goto('/');
  await expect(homeGreeting(page, 'alex')).toBeVisible();
  await expect(
    page.getByRole('navigation', { name: 'Primary' }).getByRole('button', { name: 'Music' }),
  ).toHaveCount(0);

  // Direct API request is refused with 503.
  const apiRes = await page.request.get('/api/hub/music/for-you');
  expect(apiRes.status()).toBe(503);

  // Visiting /music redirects home and explains that Music is turned off.
  await page.goto('/music');
  await expect(page).toHaveURL('/');
  await expect(homeGreeting(page, 'alex')).toBeVisible();
  await expect(page.getByText('Music is turned off on this server.')).toBeVisible();
});

test.describe('phone layout with Music off', () => {
  const { defaultBrowserType: _, ...phone } = devices['Pixel 7'];
  test.use({ ...phone });

  test('phone tabs omit Music and keep Chat in the bottom bar', async ({ page }) => {
    await page.goto('/');
    await expect(homeGreeting(page, 'alex')).toBeVisible();

    const tabs = page.getByRole('navigation', { name: 'Mobile navigation' });
    await expect(tabs.getByRole('button', { name: 'Music' })).toHaveCount(0);
    await expect(tabs.getByRole('button', { name: 'Chat' })).toBeVisible();
  });
});
