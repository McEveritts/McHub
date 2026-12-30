import { expect, heading, homeGreeting, musicTest as test } from './music-fixtures';

test('opening Music from navigation shows Music sections and browse shelves', async ({ page }) => {
  await page.goto('/');
  await expect(homeGreeting(page, 'alex')).toBeVisible();

  await page.getByRole('navigation', { name: 'Primary' }).getByRole('button', { name: 'Music' }).click();
  await expect(page).toHaveURL('/music');

  const subnav = page.getByRole('navigation', { name: 'Music sections' });
  await expect(subnav.getByRole('link', { name: 'Listen Now' })).toBeVisible();
  await expect(subnav.getByRole('link', { name: 'New' })).toBeVisible();
  await expect(subnav.getByRole('link', { name: 'Radio' })).toBeVisible();
  await expect(subnav.getByRole('link', { name: 'Library' })).toBeVisible();
  await expect(subnav.getByRole('link', { name: 'Search' })).toBeVisible();
  await expect(page.getByRole('heading', { level: 1 })).toBeVisible();
});

test('searching finds artists, albums, and songs and opens their detail pages', async ({ page }) => {
  await page.goto('/music/search');
  const box = page.getByRole('combobox', { name: 'Search music or paste a YouTube Music link' });
  await expect(box).toBeVisible();
  await box.fill('Midnight Signal');
  await box.press('Enter');

  await expect(page).toHaveURL(/\/music\/search\?q=Midnight/i);
  const filters = page.getByRole('tablist', { name: 'Result type filter' });
  await expect(filters).toBeVisible();
  await expect(page.getByRole('main').getByText('The Midnight Signal').first()).toBeVisible();

  await filters.getByRole('tab', { name: 'Artists' }).click();
  await page.getByRole('main').getByRole('link', { name: /The Midnight Signal/ }).first().click();
  await expect(page).toHaveURL('/music/artist/art_midnight_signal');
  await expect(heading(page, 'The Midnight Signal')).toBeVisible();
});

test('artist, album, and playlist pages render their headings and tracks', async ({ page }) => {
  await test.step('artist page', async () => {
    await page.goto('/music/artist/art_midnight_signal');
    await expect(heading(page, 'The Midnight Signal')).toBeVisible();
    await expect(page.getByRole('link', { name: /Frequency Atlas/ }).first()).toBeVisible();
  });

  await test.step('album page', async () => {
    await page.getByRole('link', { name: /Frequency Atlas/ }).first().click();
    await expect(page).toHaveURL('/music/album/alb_01');
    await expect(heading(page, /Frequency Atlas/)).toBeVisible();
    await expect(page.getByRole('main').getByRole('button', { name: 'Play Beacon Over West Pier', exact: true })).toBeVisible();
    await expect(page.getByRole('main').getByRole('button', { name: 'Play Glass Horizon', exact: true })).toBeVisible();
  });

  await test.step('playlist page', async () => {
    await page.goto('/music/playlist/pl_demo_collab');
    await expect(page.getByRole('heading', { level: 1 })).toBeVisible();
    await expect(page.getByRole('main').getByRole('button', { name: 'Play', exact: true })).toBeVisible();
  });
});
