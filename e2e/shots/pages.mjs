// The pages and states that `npm run shots` photographs. A new page needs one line here.
//
// The value is the address, or an object if it takes more to get there:
//   path     the address
//   account  who looks at it: 'alex' (if left out), 'sam', 'admin', or null for signed out
//   steps    clicks and typing that lead to the state, written like in the tests: find things by
//            role and label, and never wait. `await picture('name')` takes an extra picture.
//   sizes    take it only in these sizes
//   hold     requests that never get an answer, to see the page while it loads
//   fail     requests that the server cannot answer, to see what the page says then
//   expect   problems that belong to this state and are not worth reporting

export const sizes = {
  desktop: { width: 1440, height: 900 },
  tablet: { width: 820, height: 1180, touch: true },
  phone: { width: 390, height: 844, touch: true },
};

export const themes = ['dark', 'light'];

/** A state that is one click away. */
const click = (name) => (page) => page.getByRole('button', { name }).first().click();

/** Edits an answer of the server, for text that differs from machine to machine or build to build. */
const edit = (page, address, change) => page.route(address, async (route) => {
  const response = await route.fetch();
  await route.fulfill({ response, body: change(await response.text()) });
});

export const pages = {
  // The bar at the top and what opens from it
  'account-menu': { path: '/', steps: click('Account and display settings') },
  notifications: { path: '/', steps: click(/^Notifications/) },
  devices: { path: '/', steps: click(/^Connected devices/) },
  'connect-tv': { path: '/', steps: click('Connect TV') },
  search: {
    path: '/',
    steps: async (page, picture) => {
      await page.getByRole('button', { name: 'Search McHub' }).click();
      const field = page.getByRole('combobox', { name: /^Search movies/ });
      await field.fill('zzqxv');
      await picture('nothing');
      await field.fill('dune');
    },
  },
  'admin-operations': {
    path: '/',
    account: 'admin',
    steps: async (page, picture) => {
      await edit(page, /admin\/updates/, (text) => text
        .replace(/"git_sha":"\w+"/, '"git_sha":"0123456789"')
        .replace(/[\d.]+ GB free/, '100 GB free')
        .replace(/"detail":"\/[^"]*"/, '"detail":"/data"'));
      await page.getByRole('button', { name: 'Account and display settings' }).click();
      await page.getByRole('menuitem', { name: /^Admin Operations/ }).click();
      for (const tab of ['Insights', 'Channels', 'Moderation', 'Backups', 'Updates']) {
        await page.getByRole('tab', { name: tab }).click();
        await picture(tab.toLowerCase());
      }
      await page.getByRole('tab', { name: 'Pulse' }).click();
    },
  },
  login: { path: '/login', account: null, expect: /auth\/me answered 401/ },
  'login-refused': {
    path: '/login',
    account: null,
    steps: async (page) => {
      await page.getByLabel('Username').fill('alex');
      await page.getByLabel('Password', { exact: true }).fill('not-the-password');
      await page.getByRole('button', { name: 'Sign in', exact: true }).click();
      await page.getByText('Unable to sign in').waitFor();
    },
    expect: /auth\/(me|login) answered 401/,
  },

  // Home and the library
  home: '/',
  'library-movies': '/library/movies',
  'library-compact': { path: '/library/movies', steps: click('Compact'), sizes: ['desktop', 'tablet'] },
  'library-shows': '/library/shows',
  'library-collections': '/library/collections',
  'library-favorites': '/library/favorites',
  'title-movie': '/library/title/demo-movie-dune2',
  'title-show': '/library/title/demo-show-severance',

  // The player
  'watch-movie': '/watch/demo-movie-wildrobot',
  'watch-settings': { path: '/watch/demo-movie-wildrobot', steps: click('Settings') },
  'watch-live': '/watch/demo-live-espn',

  // Requests
  requests: '/requests',
  'requests-browse': '/requests/browse/trending',
  'requests-search': '/requests/search?q=dune',
  'requests-mine': '/requests/mine',
  'requests-queue': { path: '/requests/queue', account: 'admin' },
  'requests-movie': '/requests/movie/693134',
  'requests-tv': '/requests/tv/95396',

  // TV guide
  'tv-guide': '/epg',
  'tv-guide-program': { path: '/epg', steps: click(/Dune: Part Two/) },

  // Chat, problems and setup
  chat: '/discuss?channel=movies',
  'chat-thread': { path: '/discuss?channel=movies', steps: click(/^1 reply/) },
  issues: '/issues',
  'issues-details': { path: '/issues', steps: click(/^Severance/) },
  'issues-report': { path: '/issues', steps: click('Report a problem') },
  setup: '/guide',

  // YouTube
  youtube: '/youtube',
  'youtube-for-you': '/youtube/for-you',
  'youtube-search': '/youtube/search?q=aurora',
  'youtube-channels': '/youtube/channels',
  'youtube-channel': '/youtube/channel/UCmcDemoAuroraLabs000001',
  'youtube-channel-playlists': '/youtube/channel/UCmcDemoAuroraLabs000001/playlists',
  'youtube-playlists': '/youtube/playlists',
  'youtube-playlist': '/youtube/playlist?list=PLmcDemoAuroraBest01',
  'youtube-history': '/youtube/history',
  'youtube-settings': '/youtube/settings',
  'youtube-import': '/youtube/import',
  'youtube-watch': '/youtube/watch?v=mcdAurora01',
  'youtube-watch-settings': {
    path: '/youtube/watch?v=mcdAurora01',
    steps: (page) => page.getByLabel('YouTube player').getByRole('button', { name: 'Settings' }).click(),
  },
  'youtube-live': '/youtube/watch?v=mcdOrbit001',
  'youtube-short': '/youtube/shorts/mcdSynth001',
};

/** These pages also get a picture while their data loads, and one when it cannot be loaded. */
const data = {
  home: /media\/home/,
  'library-movies': /hub\/library\//,
  'title-movie': /library\/items\//,
  requests: /requests\/(bootstrap|discover)/,
  'tv-guide': /epg\/guide/,
  chat: /channels\/movies\/messages/,
  issues: /issues\?sort/,
  youtube: /tube\/feed/,
  'youtube-watch': /tube\/(play|watch)\//,
};
for (const [name, requests] of Object.entries(data)) {
  pages[`${name}-loading`] = { path: pages[name], hold: requests };
  pages[`${name}-failed`] = { path: pages[name], fail: requests };
}
