import path from 'node:path';
import type { Page } from '@playwright/test';
import { scratchFolder } from '../lib/guard.mjs';
import { startServer } from '../lib/server.mjs';
import {
  accounts,
  expect,
  expectPlaying,
  heading,
  homeGreeting,
  signIn,
  test as baseTest,
  youtubePlayer,
} from './fixtures';

const firstPort = Number(process.env.MCHUB_E2E_PORT || 28600);

function serverWithMusic(enabled: boolean) {
  return [
    async ({}, use: (server: { url: string }) => Promise<void>, workerInfo: { parallelIndex: number; config: { workers: number } }) => {
      const server = await startServer({
        firstPort: firstPort + workerInfo.parallelIndex * 100,
        step: workerInfo.config.workers * 100,
        dataDir: scratchFolder(path.join(import.meta.dirname, '../.data')),
        env: { MUSIC_ENABLED: enabled ? 'true' : 'false' },
      });
      await use(server);
      await server.stop();
    },
    { scope: 'worker' as const, timeout: 90_000 },
  ] as const;
}

/** Test fixture with `MUSIC_ENABLED=true`. Does not modify `fixtures.ts`. */
export const musicTest = baseTest.extend({
  server: serverWithMusic(true),
});

/** Test fixture with `MUSIC_ENABLED=false` explicitly set. */
export const musicOffTest = baseTest.extend({
  server: serverWithMusic(false),
});

export { accounts, expect, expectPlaying, heading, homeGreeting, signIn, youtubePlayer };

/** Empties the worker server's persisted Music queue so tests start clean. */
export async function clearMusicQueue(page: Page, baseURL: string) {
  const res = await page.request.get('/api/hub/music/queue');
  expect(res.status()).toBe(200);
  const queue = await res.json();
  const emptied = await page.request.put('/api/hub/music/queue', {
    headers: { Origin: baseURL },
    data: { ...queue, items: [], current: undefined },
  });
  expect(emptied.status()).toBe(200);
}

/** The persistent Music mini player bar at the bottom of the shell. */
export function miniPlayer(page: Page) {
  return page.getByRole('region', { name: 'Music mini player' });
}

/** The full-screen Now Playing dialog. */
export function nowPlaying(page: Page) {
  return page.getByRole('dialog', { name: 'Now Playing' });
}

/** Current playback time of whichever `<audio>` deck is actively playing (or -1 if all paused). */
async function activeAudioTime(page: Page): Promise<number> {
  return page.evaluate(() => {
    const decks = Array.from(document.querySelectorAll('audio'));
    for (const el of decks) {
      if (!el.paused && el.readyState >= 2) {
        return el.currentTime;
      }
    }
    return -1;
  });
}

/** Passes once a Music `<audio>` deck is unpaused and advancing. */
export async function expectMusicPlaying(page: Page) {
  let start = -1;
  await expect
    .poll(
      async () => {
        start = await activeAudioTime(page);
        return start;
      },
      { message: 'music audio should start playing' },
    )
    .toBeGreaterThanOrEqual(0);
  await expect
    .poll(() => activeAudioTime(page), { message: 'music audio should move forward' })
    .toBeGreaterThan(start + 0.5);
}

/** Passes once all Music `<audio>` decks are paused. */
export async function expectMusicPaused(page: Page) {
  await expect
    .poll(
      () =>
        page.evaluate(() =>
          Array.from(document.querySelectorAll('audio')).every((el) => el.paused),
        ),
      { message: 'music audio should be paused' },
    )
    .toBe(true);
}
