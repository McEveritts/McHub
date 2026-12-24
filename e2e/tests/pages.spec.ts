import { expect, heading, homeGreeting, test } from './fixtures';

test('Home shows the library shelves', async ({ page }) => {
  await page.goto('/');
  await expect(homeGreeting(page, 'alex')).toBeVisible();

  for (const shelf of ['Continue watching', 'Recently added movies', 'Recently added TV shows', 'Live TV']) {
    await expect(page.getByRole('heading', { level: 2, name: new RegExp(`^${shelf}`) })).toBeVisible();
  }
  await expect(page.getByRole('heading', { level: 3, name: 'Dune: Part Two' })).toBeVisible();
});

test('the library opens and leads to a title page', async ({ page }) => {
  await page.goto('/');
  await page.getByRole('navigation', { name: 'Primary' }).getByRole('button', { name: 'Library' }).click();
  await expect(heading(page, 'Library')).toBeVisible();

  const categories = page.getByRole('navigation', { name: 'Library categories' });
  await categories.getByRole('link', { name: 'Shows' }).click();
  await expect(page.getByRole('link', { name: 'Severance' })).toBeVisible();
  await categories.getByRole('link', { name: 'Movies' }).click();
  await page.getByRole('link', { name: 'Dune: Part Two' }).click();

  await expect(heading(page, 'Dune: Part Two')).toBeVisible();
  await expect(page.getByRole('region', { name: 'Cast and crew' })).toContainText('Zendaya');
});

test('the other sections open from the sidebar', async ({ page }) => {
  await page.goto('/');
  const sidebar = page.getByRole('navigation', { name: 'Primary' });
  for (const section of ['Requests', 'Help & Fixes', 'TV & App Setup']) {
    await sidebar.getByRole('button', { name: section }).click();
    await expect(heading(page, section)).toBeVisible();
  }
});

test('the TV guide lists channels and opens a program', async ({ page }) => {
  await page.goto('/epg');
  await expect(heading(page, 'TV Guide')).toBeVisible();

  const timetable = page.getByRole('region', { name: 'TV timetable' });
  await expect(timetable.getByRole('group', { name: 'BBC World News' })).toBeVisible();
  const channel = timetable.getByRole('group', { name: 'CBS Local HD' });
  await channel.getByRole('button', { name: 'On now' }).click();

  const details = page.getByRole('dialog');
  await expect(details.getByRole('link', { name: 'Watch channel CBS Local HD' })).toBeVisible();
  await details.getByRole('button', { name: 'Close program details' }).click();
  await expect(details).toBeHidden();
});
