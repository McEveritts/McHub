import { expect, homeGreeting, test } from './fixtures';

// Two of the calls behind the admin-only screens below.
const adminCalls = ['/api/hub/admin/pulse', '/api/hub/requests/queue'];

test('a member is refused the admin pages', async ({ page }) => {
  await page.goto('/requests/queue');
  await expect(page.getByText('Permission required')).toBeVisible();
  await expect(page.getByRole('link', { name: 'My requests' })).toBeVisible();
  await expect(page.getByRole('link', { name: 'Approval queue' })).toBeHidden();
  await expect(page.getByRole('button', { name: 'Admin Operations' })).toBeHidden();

  // Hiding a button is not protection: the server has to say no as well.
  for (const path of adminCalls) {
    expect((await page.request.get(path)).status(), path).toBe(403);
  }
});

test.describe('as an admin', () => {
  test.use({ account: 'admin' });

  test('the same admin pages open', async ({ page }) => {
    await page.goto('/requests/queue');
    await expect(page.getByRole('link', { name: 'Approval queue' })).toBeVisible();
    await expect(page.getByRole('button', { name: /^Approve request for / }).first()).toBeVisible();
    for (const path of adminCalls) {
      expect((await page.request.get(path)).status(), path).toBe(200);
    }

    await page.goto('/');
    await expect(homeGreeting(page, 'admin')).toBeVisible();
    await page.getByRole('button', { name: 'Admin Operations' }).click();
    const drawer = page.getByRole('dialog', { name: 'Admin Operations' });
    await expect(drawer.getByRole('tab', { selected: true })).toBeVisible();
  });
});
