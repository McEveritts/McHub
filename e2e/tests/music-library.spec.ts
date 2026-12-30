import { expect, heading, miniPlayer, musicTest as test, nowPlaying } from './music-fixtures';

test('adding an album to the Library makes it appear in Library Albums', async ({ page }) => {
  await page.goto('/music/library/albums');
  await expect(heading(page, 'Albums')).toBeVisible();
  await expect(page.getByRole('main').getByText('Neon Overpass')).toHaveCount(0);

  await page.goto('/music/album/alb_09');
  await expect(heading(page, /Neon Overpass/)).toBeVisible();
  await page.getByRole('button', { name: 'Add album to Library', exact: true }).click();
  await expect(page.getByRole('button', { name: 'Remove album from Library', exact: true })).toBeVisible();

  await page.goto('/music/library/albums');
  await expect(page.getByRole('main').getByText('Neon Overpass').first()).toBeVisible();

  // Remove the album again so repeated runs on the same worker start clean.
  await page.goto('/music/album/alb_09');
  await page.getByRole('button', { name: 'Remove album from Library', exact: true }).click();
  await expect(page.getByRole('button', { name: 'Add album to Library', exact: true })).toBeVisible();
});

test('favoriting a song updates its favorite state and lists it in Favorites', async ({ page }) => {
  await page.goto('/music/album/alb_11');
  await expect(heading(page, 'Sunlit Brass')).toBeVisible();

  // Play the first track and favorite it in Now Playing.
  await page.getByRole('main').getByRole('button', { name: 'Play', exact: true }).click();
  await expect(miniPlayer(page)).toBeVisible();
  await miniPlayer(page).getByRole('button', { name: 'Playing Next queue' }).click();

  const np = nowPlaying(page);
  const title = (await np.getByRole('heading', { level: 1 }).textContent())!.trim();
  const favSaved = page.waitForResponse(
    (r) =>
      r.url().includes('/api/hub/music/tracks/') &&
      r.url().endsWith('/favorite') &&
      r.request().method() === 'PUT' &&
      r.ok(),
  );
  await np.getByRole('button', { name: 'Favorite song', exact: true }).click();
  await favSaved;
  await expect(np.getByRole('button', { name: 'Remove from Favorites', exact: true })).toHaveAttribute(
    'aria-pressed',
    'true',
  );
  await np.getByRole('button', { name: 'Close Now Playing' }).click();

  await page.goto('/music/playlist/favorites');
  await expect(page.getByRole('main').getByText(title).first()).toBeVisible();

  // Clean up by unfavoriting from the mini player and waiting for persistence.
  const unfavSaved = page.waitForResponse(
    (r) =>
      r.url().includes('/api/hub/music/tracks/') &&
      r.url().endsWith('/favorite') &&
      r.request().method() === 'PUT' &&
      r.ok(),
  );
  await miniPlayer(page).getByRole('button', { name: 'Remove from Favorites', exact: true }).click();
  await unfavSaved;
  await expect(miniPlayer(page).getByRole('button', { name: 'Favorite song', exact: true })).toHaveAttribute(
    'aria-pressed',
    'false',
  );
});

test('making, adding songs to, renaming, and removing songs from a playlist', async ({ page }) => {
  await page.goto('/music/library');
  await expect(heading(page, 'Your Library')).toBeVisible();

  await page.getByRole('button', { name: 'New Playlist' }).click();
  const createDlg = page.getByRole('dialog', { name: 'New Playlist' });
  await expect(createDlg).toBeVisible();
  await createDlg.getByLabel('Title').fill('Road Trip Mix');
  await createDlg.getByLabel('Description').fill('Songs for testing playlists');
  await createDlg.getByRole('button', { name: 'Create Playlist' }).click();

  await expect(page).toHaveURL(/\/music\/playlist\//);
  await expect(heading(page, 'Road Trip Mix')).toBeVisible();

  // Add a song via the inline Add Songs panel.
  await page.getByRole('button', { name: 'Add Songs' }).first().click();
  const addPanel = page.getByRole('region', { name: 'Add songs to playlist' });
  await expect(addPanel).toBeVisible();
  await addPanel.getByRole('tab', { name: 'YouTube Music' }).click();
  await addPanel.getByRole('searchbox', { name: 'Search songs to add' }).fill('Beacon Over West Pier');
  await expect(addPanel.getByText('Beacon Over West Pier').first()).toBeVisible();
  await addPanel.getByRole('button', { name: /^Add/ }).first().click();
  await addPanel.getByRole('button', { name: 'Close Add Songs' }).click();

  const trackList = page.getByRole('list', { name: 'Playlist tracks' });
  await expect(trackList.getByText('Beacon Over West Pier')).toBeVisible();

  // Rename the playlist via Edit Details.
  await page.getByRole('button', { name: 'More actions for Road Trip Mix' }).click();
  await page.getByRole('menuitem', { name: 'Edit Details' }).click();
  const editDlg = page.getByRole('dialog', { name: 'Edit Playlist Details' });
  await expect(editDlg).toBeVisible();
  await editDlg.getByLabel('Title').fill('Night Drive Mix');
  await editDlg.getByRole('button', { name: 'Save', exact: true }).click();
  await expect(heading(page, 'Night Drive Mix')).toBeVisible();

  // Enter Edit mode from the playlist toolbar and remove the song.
  await page
    .getByRole('combobox', { name: 'Sort playlist' })
    .locator('..')
    .getByRole('button', { name: 'Edit', exact: true })
    .click();
  await trackList.getByRole('button', { name: 'Remove Beacon Over West Pier from playlist' }).click();
  await expect(trackList.getByText('Beacon Over West Pier')).toHaveCount(0);
});
