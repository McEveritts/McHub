import { expect, homeGreeting, test } from './fixtures';

const lost = "Can't reach the server";

test('a server hiccup keeps the page and recovers without signing out', async ({ page }) => {
  let down = true;
  await page.route('**/api/hub/auth/me', (route) =>
    down ? route.fulfill({ status: 502, body: 'Bad gateway' }) : route.fallback(),
  );
  await page.goto('/library/movies');
  await expect(page.getByText(lost)).toBeVisible();
  await expect(page).toHaveURL('/library/movies');

  down = false;
  await page.getByRole('button', { name: 'Retry' }).click();
  await expect(page.getByRole('heading', { level: 1, name: 'Library' })).toBeVisible();
  await expect(page).toHaveURL('/library/movies');
});

test('an app that cannot load says so and offers a reload', async ({ page, pageErrors }) => {
  await page.route('**/*.wasm', (route) => route.fulfill({ status: 404 }));
  await page.goto('/');
  await expect(page.getByText("McHub couldn't load")).toBeVisible();
  pageErrors.length = 0; // The failed download is the point of this test.

  await page.unroute('**/*.wasm');
  await page.getByRole('link', { name: 'Reload' }).click();
  await expect(homeGreeting(page, 'alex')).toBeVisible();
});
