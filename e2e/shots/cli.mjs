#!/usr/bin/env node
// npm run shots: photographs McHub's pages. See README.md.
import path from 'node:path';
import { parseArgs } from 'node:util';
import { scratchFolder } from '../lib/guard.mjs';
import { fairShare, findBuild } from '../lib/server.mjs';
import { CannotRun, loadList, plan, run, SHOTS } from './run.mjs';
import { Studio } from './studio.mjs';

const HELP = `Photographs McHub's pages in demo mode, and compares them with an earlier run.

  npm run shots                                   every page, size and theme
  npm run shots -- --pages /epg,youtube*          some pages, by address or name
  npm run shots -- --sizes phone --themes dark    only these
  npm run shots -- --out before                   keep this run as e2e/.shots/before
  npm run shots -- --against before               what changed since then?

  --pages <list>     Names from shots/pages.mjs or addresses, with * for any text. An address that is
                     not in the list works too.
  --sizes <list>     desktop, tablet, phone (all of them)
  --themes <list>    dark, light (both)
  --out <folder>     Where the pictures go: a name for a folder in e2e/.shots, or a path (latest)
  --against <folder> Compare with that run. Lists what changed and draws it on a few sheets.
  --expect-same      With --against: fail if anything changed.
  --recheck          Look again 3 seconds after every picture and report pages that still changed. Use
                     it once for every new page.
  --from <file>      Use another page list than shots/pages.mjs.
  --at-once <n>      Pages open at the same time (a quarter of the processors, from 2 to 8)
  --list             Show the names of all pages.
  --self-test        Check this tool itself. Needs the browser, but no McHub.

Ends with 0 if every page is fine, with 1 if a page has errors, failed requests, or did not finish
within a minute, and with 2 if the pictures could not be taken.`;

const list = { type: 'string', default: '' };
const flag = { type: 'boolean', default: false };
const split = (text) => text.split(',').map((part) => part.trim()).filter(Boolean);
const say = (line) => console.log(line);

function readOptions() {
  const { values } = parseArgs({
    options: {
      pages: list, sizes: list, themes: list,
      out: { type: 'string', default: 'latest' }, against: { type: 'string' }, from: { type: 'string' },
      'at-once': { type: 'string' },
      'expect-same': flag, recheck: flag, list: flag, 'self-test': flag, help: { ...flag, short: 'h' },
    },
  });
  const atOnce = Number(values['at-once'] ?? fairShare);
  if (!Number.isInteger(atOnce) || atOnce < 1 || atOnce > 32) throw new CannotRun('--at-once takes a number from 1 to 32.');
  if (values['expect-same'] && !values.against) throw new CannotRun('--expect-same needs --against.');
  return {
    ...values,
    pages: split(values.pages),
    sizes: split(values.sizes),
    themes: split(values.themes),
    atOnce,
    expectSame: values['expect-same'],
    // npm starts us in e2e/, but remembers where the person was.
    cwd: process.env.INIT_CWD || process.cwd(),
  };
}

async function main() {
  const options = readOptions();
  if (options.help) return say(HELP);
  if (options.list) {
    const { pages } = await loadList(options.from && path.resolve(options.cwd, options.from));
    for (const [name, page] of Object.entries(pages)) say(`${name.padEnd(28)}${page.path ?? page}`);
    return 0;
  }
  if (options['self-test']) return (await import('./self-test.mjs')).selfTest(say);

  let build;
  try {
    build = findBuild();
  } catch (error) {
    throw new CannotRun(error.message);
  }
  await plan(options); // Tells about a mistake before anything starts.
  const studio = await Studio.open({ build, folder: scratchFolder(path.join(SHOTS, '.work')), atOnce: options.atOnce });
  try {
    return await run(studio, build, options, say);
  } finally {
    await studio.close();
  }
}

main().then(
  (code) => process.exit(code ?? 0),
  (error) => {
    const known = error instanceof CannotRun || error.code?.startsWith('ERR_PARSE_ARGS');
    console.error(known ? error.message : error.stack);
    process.exit(2);
  },
);
