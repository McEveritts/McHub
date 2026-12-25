import { expect, expectPlaying, heading, test, youtubePlayer } from './fixtures';

test('a YouTube video plays, seeks, and hands over to the next one', async ({ page }) => {
  await page.goto('/youtube/watch?v=mcdAurora01');
  const video = youtubePlayer(page).locator('video');
  await expectPlaying(page, video);
  await expect(heading(page, 'How Auroras Actually Work (Filmed in 4K)')).toBeVisible();

  // Number keys jump to that tenth of the video.
  await page.keyboard.press('5');
  await expect
    .poll(() => video.evaluate((el: HTMLVideoElement) => el.currentTime / el.duration))
    .toBeGreaterThan(0.45);
  await expectPlaying(page, video);

  // Autoplay is on, so a related video follows the end of this one.
  await page.keyboard.press('9');
  await expect(page).toHaveURL(/\/youtube\/watch\?v=(?!mcdAurora01)/);
  await expect(heading(page, 'How Auroras Actually Work (Filmed in 4K)')).toBeHidden();
  await expectPlaying(page, video);
});

test('a YouTube broadcast plays live, rewinds, and returns to live', async ({ page }) => {
  await page.goto('/youtube/watch?v=mcdOrbit001');
  const player = youtubePlayer(page);
  const video = player.locator('video');
  await expectPlaying(page, video);
  const bar = player.getByRole('slider', { name: 'Seek' });
  await expect(bar).toHaveAttribute('aria-valuetext', 'Live');

  await page.keyboard.press('5');
  await expect(bar).toHaveAttribute('aria-valuetext', /behind live$/);
  await expectPlaying(page, video);

  await player.getByRole('button', { name: 'Go to live' }).click();
  await expect(bar).toHaveAttribute('aria-valuetext', 'Live');
  await expectPlaying(page, video);
});
