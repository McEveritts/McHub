import { randomUUID } from 'node:crypto';
import type { Page } from '@playwright/test';
import { expect, heading, test } from './fixtures';

/** Opens the Movies channel and waits until the server's channels and messages have arrived. */
async function openMoviesChat(page: Page) {
  await page.goto('/discuss?channel=movies');
  const channels = page.getByRole('navigation', { name: 'Chat channels' });
  await expect(channels.getByRole('button', { name: 'Movies' })).toBeVisible();
  await expect(heading(page, 'Movies')).toBeVisible();
  await expect(page.getByRole('article').first()).toBeVisible();
}

test('a sent message is posted and still there after a reload', async ({ page }) => {
  const text = `Smoke test ${randomUUID()}`;
  await openMoviesChat(page);

  const composer = page.getByRole('textbox', { name: 'Write a message' });
  await composer.fill(text);
  await page.getByRole('button', { name: 'Send', exact: true }).click();
  const message = page.getByRole('article').filter({ hasText: text });
  await expect(message).toBeVisible();
  await expect(composer).toHaveValue('');

  await page.reload();
  await expect(message).toBeVisible();
});

test('a message reaches other people without a reload', async ({ page, openAs }) => {
  const text = `Smoke test ${randomUUID()}`;
  const sam = await openAs('sam');
  await openMoviesChat(sam);
  // Live messages arrive over the connection this button reports on.
  await expect(sam.getByRole('button', { name: 'Connected devices: synced' })).toBeVisible();

  await openMoviesChat(page);
  await page.getByRole('textbox', { name: 'Write a message' }).fill(text);
  await page.getByRole('button', { name: 'Send', exact: true }).click();

  await expect(sam.getByRole('article').filter({ hasText: text })).toBeVisible();
});
