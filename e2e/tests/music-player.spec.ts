import {
  clearMusicQueue,
  expect,
  expectMusicPaused,
  expectMusicPlaying,
  expectPlaying,
  heading,
  homeGreeting,
  miniPlayer,
  musicTest as test,
  nowPlaying,
  youtubePlayer,
} from './music-fixtures';

test.use({
  // Tall enough for the full album track list so opening a track menu never scrolls the page.
  viewport: { width: 1280, height: 1600 },
});

test.beforeEach(async ({ page, baseURL }) => {
  await clearMusicQueue(page, baseURL!);
});

test('playing, pausing, skipping, repeat, and shuffle work in Now Playing', async ({ page }) => {
  await page.goto('/music/album/alb_01');
  await expect(heading(page, /Frequency Atlas/)).toBeVisible();

  await page.getByRole('main').getByRole('button', { name: 'Play Beacon Over West Pier', exact: true }).click();
  await expect(miniPlayer(page)).toBeVisible();
  await expectMusicPlaying(page);

  // Open Now Playing sheet from the mini player.
  await miniPlayer(page).getByRole('button', { name: 'Playing Next queue' }).click();
  const np = nowPlaying(page);
  await expect(np).toBeVisible();
  await expect(np.getByRole('heading', { level: 1, name: 'Beacon Over West Pier' })).toBeVisible();

  // Pause and resume.
  await np.getByRole('button', { name: 'Pause' }).click();
  await expectMusicPaused(page);
  await np.getByRole('button', { name: 'Play', exact: true }).click();
  await expectMusicPlaying(page);

  // Skip to next track and back to the first track.
  const secondTrackTitle =
    'Transmissions From the Northern Observatory During the Longest Winter Solstice Broadcast (Extended Tape Mix)';
  await np.getByRole('button', { name: 'Next track' }).click();
  await expect(np.getByRole('heading', { level: 1, name: secondTrackTitle })).toBeVisible();
  await expectMusicPlaying(page);

  await np.getByRole('slider', { name: 'Playback position' }).press('Home');
  await np.getByRole('button', { name: 'Previous track' }).click();
  await expect(np.getByRole('heading', { level: 1, name: 'Beacon Over West Pier' })).toBeVisible();
  await expectMusicPlaying(page);

  // Toggle shuffle on and off.
  await np.getByRole('button', { name: 'Turn on shuffle' }).click();
  await expect(np.getByRole('button', { name: 'Turn off shuffle' })).toHaveAttribute('aria-pressed', 'true');
  await np.getByRole('button', { name: 'Turn off shuffle' }).click();
  await expect(np.getByRole('button', { name: 'Turn on shuffle' })).toHaveAttribute('aria-pressed', 'false');

  // Cycle repeat: Off -> All -> One -> Off.
  await np.getByRole('button', { name: 'Repeat: Off' }).click();
  await expect(np.getByRole('button', { name: 'Repeat: All' })).toHaveAttribute('aria-pressed', 'true');
  await np.getByRole('button', { name: 'Repeat: All' }).click();
  await expect(np.getByRole('button', { name: 'Repeat: One' })).toHaveAttribute('aria-pressed', 'true');
  await np.getByRole('button', { name: 'Repeat: One' }).click();
  await expect(np.getByRole('button', { name: 'Repeat: Off' })).toHaveAttribute('aria-pressed', 'false');
});

test('the queue accepts Play Next and Play Last and removes queued songs', async ({ page }) => {
  // Start from a 2-track single so alb_01 tracks are not already in the queue.
  await page.goto('/music/album/alb_04');
  await page.getByRole('main').getByRole('button', { name: 'Play', exact: true }).click();
  await expectMusicPlaying(page);

  // Navigate in-app via the artist page to Frequency Atlas so Music keeps playing seamlessly.
  await page.getByRole('main').getByRole('link', { name: 'The Midnight Signal' }).first().click();
  await expect(heading(page, 'The Midnight Signal')).toBeVisible();
  await page.getByRole('main').getByRole('link', { name: /Frequency Atlas/ }).first().click();
  await expect(heading(page, /Frequency Atlas/)).toBeVisible();

  await page.getByRole('main').getByRole('button', { name: 'More actions for Glass Horizon' }).click();
  await page.getByRole('menuitem', { name: 'Play Next' }).click();

  await page.getByRole('main').getByRole('button', { name: 'More actions for Cobalt Rain' }).click();
  await page.getByRole('menuitem', { name: 'Play Last' }).click();

  await miniPlayer(page).getByRole('button', { name: 'Playing Next queue' }).click();
  const queueList = nowPlaying(page).getByRole('list', { name: 'Playing Next songs' });
  const rows = queueList.getByRole('listitem');
  await expect(rows.first().getByRole('button', { name: /Play Glass Horizon by/ })).toBeVisible();
  await expect(rows.last().getByRole('button', { name: /Play Cobalt Rain by/ })).toBeVisible();

  await queueList.getByRole('button', { name: 'Remove Glass Horizon from queue' }).click();
  await expect(queueList.getByRole('button', { name: /Play Glass Horizon by/ })).toHaveCount(0);
});

test('synced lyrics open for a demo song that has them', async ({ page }) => {
  await page.goto('/music/album/alb_01');
  await page.getByRole('main').getByRole('button', { name: 'Play Beacon Over West Pier', exact: true }).click();
  await expectMusicPlaying(page);

  await miniPlayer(page).getByRole('button', { name: 'Lyrics' }).click();
  const lyrics = nowPlaying(page).getByRole('region', { name: 'Lyrics' });
  await expect(lyrics).toBeVisible();
  await expect(lyrics.getByText('City lights hum low against the harbor glass')).toBeVisible();
  await expect(lyrics.getByText('Source: Demo Synced Lyrics')).toBeVisible();
});

test('the mini player stays visible and keeps playing while changing pages', async ({ page }) => {
  await page.goto('/music/album/alb_01');
  await page.getByRole('main').getByRole('button', { name: 'Play Beacon Over West Pier', exact: true }).click();
  await expect(miniPlayer(page)).toBeVisible();
  await expectMusicPlaying(page);

  await page.getByRole('navigation', { name: 'Primary' }).getByRole('button', { name: 'Home' }).click();
  await expect(homeGreeting(page, 'alex')).toBeVisible();
  await expect(miniPlayer(page)).toBeVisible();
  await expect(miniPlayer(page).getByText('Beacon Over West Pier')).toBeVisible();
  await expectMusicPlaying(page);

  await page.getByRole('navigation', { name: 'Primary' }).getByRole('button', { name: 'Library' }).click();
  await expect(heading(page, 'Library')).toBeVisible();
  await expect(miniPlayer(page)).toBeVisible();
  await expectMusicPlaying(page);
});

test('switching between a Music song and a YouTube video pauses the other player', async ({ page }) => {
  await page.goto('/music/album/alb_01');
  await page.getByRole('main').getByRole('button', { name: 'Play Beacon Over West Pier', exact: true }).click();
  await expectMusicPlaying(page);

  // Navigate in-app to YouTube so Music stays live until PlaybackArbiter pauses it.
  await page.getByRole('navigation', { name: 'Primary' }).getByRole('button', { name: 'YouTube' }).click();
  await expect(page.getByRole('navigation', { name: 'YouTube' })).toBeVisible();
  await page.getByRole('main').getByRole('link', { name: /How Auroras Actually Work/ }).first().click();
  const video = youtubePlayer(page).locator('video');
  await expectPlaying(page, video);
  await expectMusicPaused(page);

  // Resuming Music from the mini player pauses YouTube.
  await expect(miniPlayer(page)).toBeVisible();
  await miniPlayer(page).getByRole('button', { name: 'Play', exact: true }).click();
  await expectMusicPlaying(page);
  await expect(video).toHaveJSProperty('paused', true);
});
