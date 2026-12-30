import { expect, expectPlaying, heading, playerVideo, test } from './fixtures';

test('a movie plays, pauses, and returns to its page', async ({ page }) => {
  await page.goto('/library/movies');
  await page.getByRole('link', { name: 'The Wild Robot' }).click();
  await expect(heading(page, 'The Wild Robot')).toBeVisible();

  await page.getByRole('link', { name: /^(Play|Resume)/ }).click();
  await expect(page).toHaveURL(/\/watch\/demo-movie-wildrobot/);
  await expectPlaying(page);

  // The controls hide during playback, but stay while the movie is paused.
  await page.keyboard.press('Space');
  await expect(playerVideo(page)).toHaveJSProperty('paused', true);
  await page.getByRole('group', { name: 'Playback controls' }).getByRole('button', { name: 'Play', exact: true }).click();
  await expectPlaying(page);
  await page.keyboard.press('Space');
  await expect(playerVideo(page)).toHaveJSProperty('paused', true);

  await page.getByRole('button', { name: 'Back', exact: true }).click();
  await expect(heading(page, 'The Wild Robot')).toBeVisible();
});

test('a live channel plays from the TV guide', async ({ page }) => {
  await page.goto('/epg');
  await page.getByRole('link', { name: 'Watch channel ESPN HD' }).click();
  await expect(page).toHaveURL('/watch/demo-live-espn');
  await expectPlaying(page);
});
