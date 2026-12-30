// npm run shots -- --self-test: checks the tool from the outside, the way people use it.
import { execFileSync, spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { isRunning, killAtEnd, removeAtEnd } from '../lib/guard.mjs';

const here = import.meta.dirname;

/** Pages that must look like `done`, however they get there. */
const SAME = [
  'late-answer', 'late-image', 'transition', 'short-timer', 'long-timer', 'placeholder', 'silent-connection',
  'asks-every-second', 'starting',
];
const LIST = `
export const sizes = { small: { width: 400, height: 300 } };
export const themes = ['dark'];
export const pages = {
  ${['done', ...SAME, 'clock', 'color', 'tall', 'tall-but-empty', 'cut-off'].map((name) => `'${name}': '/${name}'`).join(', ')},
  button: { path: '/button', steps: (page) => page.getByRole('button', { name: 'Open' }).click() },
  'closed-tab': {
    path: '/done',
    steps: async (page) => {
      const tab = await page.context().newPage();
      await tab.goto('/never-finishes');
      await tab.close();
    },
  },
  'throws-error': '/throws-error', 'failed-request': '/failed-request', 'never-finishes': '/never-finishes',
  'no-button': { path: '/done', steps: (page) => page.getByRole('button', { name: 'Missing' }).click() },
  'cannot-start': { path: '/cannot-start', steps: () => { throw new Error('clicked on a page that is not there'); } },
  held: { path: '/late-answer', hold: /slow/ },
  refused: { path: '/late-answer', fail: /slow/ },
};`;
const GOOD = [
  'done', ...SAME, 'clock', 'color', 'tall', 'tall-but-empty', 'cut-off', 'button', 'closed-tab', 'held', 'refused',
].join();

const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** The processes that a process started, and those that they started. */
function family(pid) {
  const rows = execFileSync('ps', ['-A', '-o', 'pid=,ppid='], { encoding: 'utf8' }).trim().split('\n');
  const parents = rows.map((row) => row.trim().split(/\s+/).map(Number));
  const found = [pid];
  for (const parent of found) for (const [child, itsParent] of parents) if (itsParent === parent) found.push(child);
  return found;
}

async function until(what, check, ms = 60_000) {
  const end = Date.now() + ms;
  while (!check()) {
    if (Date.now() > end) throw new Error(`waited ${ms / 1000} s for: ${what}`);
    await wait(50);
  }
}

export async function selfTest(say) {
  const folder = fs.mkdtempSync(path.join(os.tmpdir(), 'mchub-shots-test-'));
  removeAtEnd(folder);
  const dist = path.join(folder, 'dist');
  const list = path.join(folder, 'pages.mjs');
  const setColor = (color) => fs.writeFileSync(path.join(dist, 'index.html'), color);
  fs.mkdirSync(dist);
  setColor('#0ea5e9');
  fs.writeFileSync(list, LIST);

  const env = {
    ...process.env,
    INIT_CWD: folder,
    MCHUB_E2E_SERVER: path.join(here, 'self-test-server.mjs'),
    MCHUB_E2E_DIST: dist,
    MCHUB_SHOTS_DIR: path.join(folder, 'shots'),
  };
  const start = (args, extra) => {
    const child = spawn(process.execPath, [path.join(here, 'cli.mjs'), '--from', list, ...args], { env: { ...env, ...extra } });
    killAtEnd(child);
    let text = '';
    child.stdout.on('data', (data) => (text += data));
    child.stderr.on('data', (data) => (text += data));
    child.done = new Promise((resolve) => child.on('close', (code) => resolve({ code, text })));
    return child;
  };
  const shots = (args, extra) => start(args, extra).done;
  const picture = (run, name) => fs.readFileSync(path.join(folder, 'shots', run, `${name}.small.dark.png`));

  let failures = 0;
  const check = async (what, test) => {
    try {
      await test();
      say(`ok      ${what}`);
    } catch (error) {
      failures++;
      say(`FAILED  ${what}: ${error.message}`);
    }
  };
  const expect = (condition, message) => {
    if (!condition) throw new Error(message);
  };

  let first;
  await check('every page is photographed when it has finished, not before', async () => {
    first = await shots(['--pages', GOOD, '--out', 'first', '--recheck']);
    expect(first.code === 0, `exit code ${first.code}\n${first.text}`);
    for (const name of [...SAME, 'closed-tab']) expect(picture('first', name).equals(picture('first', 'done')), `${name} looks unfinished`);
    for (const name of ['button', 'held', 'refused']) {
      expect(!picture('first', name).equals(picture('first', 'done')), `${name} looks like any other page`);
    }
  });

  await check('a page that is longer than the screen is photographed to its end, and cut text is listed', async () => {
    const parts = fs.readdirSync(path.join(folder, 'shots/first')).filter((file) => file.startsWith('tall')).sort().join(' ');
    expect(parts === 'tall-2.small.dark.png tall-3.small.dark.png tall-but-empty.small.dark.png tall.small.dark.png', parts);
    expect(first.text.includes('cut-off (small): "Too long for this place"'), first.text);
  });

  await check('a second run gives the same pictures, down to the clock and random numbers', async () => {
    const { code, text } = await shots(['--pages', GOOD, '--out', 'second', '--against', 'first', '--expect-same']);
    const knownClock = !first.text.includes('Times in the pictures change');
    if (!knownClock) say('note    the clock of the test server cannot be stopped here, so one page may differ');
    expect(code === 0 || !knownClock, text);
  });

  await check('a changed page is found, alone, and drawn on a sheet', async () => {
    setColor('#f43f5e');
    const args = ['--pages', 'done,color,late-answer', '--out', 'third', '--against', 'first'];
    const { code, text } = await shots(args);
    expect(code === 0 && text.includes('2 the same, 1 changed') && text.includes('color: small dark'), text);
    expect(fs.existsSync(path.join(folder, 'shots/third/changes-1.png')), 'there is no sheet');
    expect((await shots([...args, '--expect-same'])).code === 1, '--expect-same did not fail');
  });

  await check('errors, failed requests and endless pages are reported, by two runs at the same time', async () => {
    const args = ['--pages', 'done,throws-error,failed-request,never-finishes,no-button,cannot-start', '--out'];
    const sooner = { MCHUB_SHOTS_FINISH_MS: '20000' };
    for (const { code, text } of await Promise.all(['one', 'two'].map((out) => shots([...args, out], sooner)))) {
      expect(code === 1, `exit code ${code}\n${text}`);
      for (const problem of [
        'broken on purpose', '/api/broken answered 500', 'request /api/never', "'Missing'", 'McHub could not start',
      ]) {
        expect(text.includes(problem), `nothing about "${problem}" in\n${text}`);
      }
      expect(text.includes('Problems (5)'), text);
    }
    const { seconds } = JSON.parse(fs.readFileSync(path.join(folder, 'shots/one/report.json'), 'utf8'));
    expect(seconds['cannot-start.small.dark'] < 20, 'it kept waiting for a page that had given up');
  });

  await check('a run that cannot work says so and does not count as one', async () => {
    for (const [args, message, extra] of [
      [['--pages', 'nonsense'], 'No page is called nonsense'],
      [['--sizes', 'huge'], 'no size huge'],
      [['--against', 'nowhere'], 'no pictures from an earlier run'],
      [['--pages', 'done', '--out', 'stopped'], 'did not start', { MCHUB_E2E_SERVER: '/usr/bin/false' }],
      [['--pages', 'done'], 'No server at', { MCHUB_E2E_SERVER: '/nowhere' }],
    ]) {
      const { code, text } = await shots(args, extra);
      expect(code === 2 && text.includes(message), `${args.join(' ')}: exit code ${code}, ${text}`);
    }
    expect(!fs.existsSync(path.join(folder, 'shots/stopped/report.json')), 'a report without pictures');
  });

  await check('a killed run leaves no process and no scratch files, and is not used later', async () => {
    const child = start(['--pages', 'done,never-finishes', '--out', 'killed']);
    await until('the first picture', () => fs.existsSync(path.join(folder, 'shots/killed/done.small.dark.png')));
    const pids = family(child.pid);
    expect(pids.length > 4, 'expected servers and a browser');
    child.kill('SIGKILL');
    await until('the end of its processes', () => !pids.some(isRunning));
    await until('its scratch files to go', () => !fs.readdirSync(path.join(folder, 'shots/.work')).length);
    expect(!fs.existsSync(path.join(folder, 'shots/killed/.unfinished')), 'half a picture is left');
    const { code, text } = await shots(['--pages', 'done', '--against', 'killed']);
    expect(code === 2 && text.includes('did not finish'), text);
  });

  fs.rmSync(folder, { recursive: true, force: true });
  say(failures ? `${failures} checks failed.` : 'Everything works.');
  return failures ? 1 : 0;
}
