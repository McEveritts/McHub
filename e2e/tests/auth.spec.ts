import { accounts, expect, heading, homeGreeting, signIn, test } from './fixtures';

// These tests sign in and out by hand, so they start as a signed-out visitor.
test.use({ account: null });

test('a member signs in, lands on Home, and stays signed in after a reload', async ({ page }) => {
  await page.goto('/');
  await expect(heading(page, 'Sign in to McHub')).toBeVisible();

  await signIn(page, 'sam', accounts.sam.password);
  await expect(homeGreeting(page, 'sam')).toBeVisible();
  await expect(page).toHaveURL('/');

  await page.reload();
  await expect(homeGreeting(page, 'sam')).toBeVisible();
});

test('a wrong password is refused with an explanation', async ({ page }) => {
  await page.goto('/login');
  await signIn(page, 'sam', 'not-the-password');

  await expect(page.getByText('Unable to sign in')).toBeVisible();
  await expect(page.getByText(/Incorrect username or password/)).toBeVisible();
  await expect(page).toHaveURL('/login');
});

test('a signed-out visitor is sent to sign in, then on to the page they asked for', async ({ page }) => {
  await page.goto('/library/movies');
  await expect(heading(page, 'Sign in to McHub')).toBeVisible();

  await signIn(page, 'sam', accounts.sam.password);
  await expect(heading(page, 'Library')).toBeVisible();
  await expect(page).toHaveURL('/library/movies');
});

test('signing out ends the session', async ({ page, playwright, baseURL }) => {
  await page.goto('/login');
  await signIn(page, 'sam', accounts.sam.password);
  await expect(homeGreeting(page, 'sam')).toBeVisible();

  // A copy of the session, to check that the server ends it and this browser doesn't just forget it.
  const copy = await playwright.request.newContext({
    baseURL,
    storageState: await page.context().storageState(),
  });
  expect((await copy.get('/api/hub/auth/me')).status()).toBe(200);

  await page.getByRole('button', { name: 'Account and display settings' }).click();
  await page.getByRole('menuitem', { name: 'Sign out' }).click();
  await page.getByRole('menuitem', { name: 'Tap again to sign out' }).click();
  await expect(heading(page, 'Sign in to McHub')).toBeVisible();

  expect((await copy.get('/api/hub/auth/me')).status()).toBe(401);
  await copy.dispose();
  await page.goto('/library');
  await expect(heading(page, 'Sign in to McHub')).toBeVisible();
});

test('signing out and in again on the same page works without a reload', async ({ page }) => {
  await page.goto('/login');
  await signIn(page, 'sam', accounts.sam.password);
  await expect(homeGreeting(page, 'sam')).toBeVisible();

  await page.getByRole('button', { name: 'Account and display settings' }).click();
  await page.getByRole('menuitem', { name: 'Sign out' }).click();
  await page.getByRole('menuitem', { name: 'Tap again to sign out' }).click();
  await expect(heading(page, 'Sign in to McHub')).toBeVisible();

  // No reload in between: the app has to start over from what the last session left behind.
  await signIn(page, 'sam', accounts.sam.password);
  await expect(homeGreeting(page, 'sam')).toBeVisible();
  await expect(page).toHaveURL('/');
});
