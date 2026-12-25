// One run: works out what to photograph, takes the pictures, compares them, and writes a report.
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';
import { removeAtEnd } from '../lib/guard.mjs';
import { comparePictures } from './compare.mjs';
import { drawChanged, drawOverview } from './sheets.mjs';

/** Runs that are only given a name go here. The self-test uses a folder of its own. */
export const SHOTS = path.resolve(process.env.MCHUB_SHOTS_DIR || path.join(import.meta.dirname, '../.shots'));
const DEFAULT_LIST = path.join(import.meta.dirname, 'pages.mjs');
/** More sheets than this nobody looks at. */
const MAX_CHANGE_SHEETS = 10;

/** Something is wrong with the request itself, so nothing was photographed. */
export class CannotRun extends Error {}

const count = (number, what) => `${number} ${what}${number === 1 ? '' : 's'}`;
const secondsSince = (time) => Number(((performance.now() - time) / 1000).toFixed(1));
const readJson = (file) => JSON.parse(fs.readFileSync(file, 'utf8'));

/** A name means a folder in e2e/.shots; anything with a slash is a path. */
function resolveFolder(name, from) {
  return /[\\/]/.test(name) ? path.resolve(from, name) : path.join(SHOTS, name);
}

/** What a server binary and a web app are, so that we notice when one of them changes. */
export function describeBuild({ server, dist }) {
  const hash = createHash('sha256');
  const add = (file) => {
    const { mtimeMs, size } = fs.statSync(file);
    hash.update(`${file} ${mtimeMs} ${size}\n`);
  };
  add(server);
  for (const file of fs.readdirSync(dist, { recursive: true }).sort()) add(path.join(dist, file));
  return hash.digest('hex').slice(0, 16);
}

function pick(what, known, wanted) {
  if (!wanted.length) return known;
  const unknown = wanted.filter((name) => !known.includes(name));
  if (unknown.length) throw new CannotRun(`There is no ${what} ${unknown.join(', ')}. There is: ${known.join(', ')}`);
  return known.filter((name) => wanted.includes(name));
}

function pickPages(pages, wanted) {
  const all = Object.entries(pages).map(([name, page]) => ({ name, ...(typeof page === 'string' ? { path: page } : page) }));
  if (!wanted.length) return all;
  const chosen = new Set();
  const unknown = [];
  for (const pattern of wanted) {
    const isPath = pattern.startsWith('/');
    const wild = pattern.includes('*');
    const regex = new RegExp(`^${pattern.split('*').map((s) => s.replace(/[.+?^${}()|[\]\\]/g, '\\$&')).join('.*')}$`);
    // A plain path means the page itself, not the states that start from it.
    const found = all.filter((entry) => (isPath
      ? regex.test(entry.path) && (wild || !(entry.steps || entry.hold || entry.fail))
      : regex.test(entry.name)));
    if (!found.length && isPath && !wild) {
      found.push({ name: pattern.replace(/[^a-zA-Z0-9]+/g, '-').replace(/^-|-$/g, '') || 'start', path: pattern });
    }
    if (!found.length) unknown.push(pattern);
    for (const entry of found) chosen.add(entry);
  }
  if (unknown.length) throw new CannotRun(`No page is called ${unknown.join(', ')}. See all names with --list.`);
  return [...chosen];
}

/** The page list: ours, or the file somebody passes with --from. */
export async function loadList(file) {
  // The version makes sure that a changed file is read again.
  const load = (name) => import(`${pathToFileURL(name)}?version=${fs.statSync(name).mtimeMs}`);
  const own = await load(DEFAULT_LIST);
  if (!file) return own;
  if (!fs.existsSync(file)) throw new CannotRun(`There is no page list ${file}`);
  return { sizes: own.sizes, themes: own.themes, ...(await load(file)) };
}

/** Checks the request and turns it into a list of visits. Starts nothing yet. */
export async function plan(options) {
  const list = await loadList(options.from && path.resolve(options.cwd, options.from));
  const sizes = pick('size', Object.keys(list.sizes), options.sizes);
  const themes = pick('theme', list.themes, options.themes);
  const visits = [];
  for (const entry of pickPages(list.pages, options.pages)) {
    for (const size of sizes) {
      if (entry.sizes && !entry.sizes.includes(size)) continue;
      for (const theme of themes) visits.push({ entry, size, theme });
    }
  }
  if (!visits.length) throw new CannotRun('No page is left to photograph in these sizes.');
  const ids = visits.map(({ entry, size, theme }) => `${entry.name}.${size}.${theme}`);
  const twice = ids.find((id, i) => ids.indexOf(id) !== i);
  if (twice) throw new CannotRun(`Two pages are called ${twice.split('.')[0]}`);

  const out = resolveFolder(options.out, options.cwd);
  if (fs.existsSync(out) && fs.readdirSync(out).length && !fs.existsSync(path.join(out, 'report.json'))) {
    throw new CannotRun(`${out} contains files that are not from this tool. Pick another folder with --out.`);
  }
  let earlier;
  if (options.against) {
    const folder = resolveFolder(options.against, options.cwd);
    const report = path.join(folder, 'report.json');
    if (!fs.existsSync(report)) throw new CannotRun(`${folder} has no pictures from an earlier run.`);
    if (folder === out) throw new CannotRun('The new pictures would replace the ones to compare with. Pick another --out.');
    earlier = { ...readJson(report), folder };
    if (!earlier.finished) throw new CannotRun(`The earlier run in ${folder} did not finish. Take those pictures again.`);
  }
  return { list, visits, out, earlier };
}

/** Prepares the folder. What an earlier run left there is deleted, other files stay. */
function clear(out) {
  fs.mkdirSync(out, { recursive: true });
  fs.rmSync(path.join(out, 'report.json'), { force: true });
  for (const file of fs.readdirSync(out)) if (file.endsWith('.png')) fs.rmSync(path.join(out, file));
}

/** Files get their name when they are complete, so nobody ever finds half a picture. */
function writer(out) {
  const unfinished = path.join(out, '.unfinished');
  fs.mkdirSync(unfinished, { recursive: true });
  removeAtEnd(unfinished);
  return {
    write(name, content) {
      fs.writeFileSync(path.join(unfinished, name), content);
      fs.renameSync(path.join(unfinished, name), path.join(out, name));
    },
    close: () => fs.rmSync(unfinished, { recursive: true, force: true }),
  };
}

/** "home: desktop dark, phone light" for every page, so that a long list stays short. */
function byPage(pictures) {
  const pages = new Map();
  for (const { name, size, theme } of pictures) pages.set(name, [...(pages.get(name) ?? []), `${size} ${theme}`]);
  return [...pages].map(([name, where]) => `${name}: ${where.join(', ')}`);
}

const shorten = (lines, max = 20) => (lines.length > max + 1
  ? [...lines.slice(0, max), `and ${lines.length - max} more, see report.json`]
  : lines);

/** Takes the pictures. `say` gets the lines for the person who asked. Returns the exit code. */
export async function run(studio, build, options, say) {
  const started = performance.now();
  const { list, visits, out, earlier } = await plan(options);
  const buildBefore = describeBuild(build);
  clear(out);
  const files = writer(out);
  const report = {
    finished: false,
    taken: new Date().toISOString(),
    build: buildBefore,
    browser: studio.browser.version(),
    machine: `${process.platform} ${process.arch}`,
    pictures: {},
    problems: [],
    cutText: [],
    seconds: {},
  };
  const writeReport = () => files.write('report.json', `${JSON.stringify(report, null, 1)}\n`);
  writeReport();

  // Everything is reported in the order of the page list, whichever page was ready first.
  const order = new Map(visits.map(({ entry, size, theme }, i) => [`${entry.name} ${size} ${theme}`, i]));
  const inOrder = (items) => items.sort((a, b) => order.get(`${a.page} ${a.size} ${a.theme}`) - order.get(`${b.page} ${b.size} ${b.theme}`));
  const endless = [];
  try {
    let next = 0;
    await Promise.all(Array.from({ length: options.atOnce }, async () => {
      while (next < visits.length) {
        const { entry, size, theme } = visits[next++];
        const visitStarted = performance.now();
        const visit = await studio.photograph({
          entry,
          size: list.sizes[size],
          theme,
          recheck: options.recheck,
          save(name, png) {
            const file = `${name}.${size}.${theme}.png`;
            files.write(file, png);
            report.pictures[file] = { page: entry.name, name, size, theme };
          },
        });
        report.seconds[`${entry.name}.${size}.${theme}`] = secondsSince(visitStarted);
        for (const problem of visit.problems) report.problems.push({ page: entry.name, size, theme, problem });
        for (const name of visit.endless) endless.push({ page: entry.name, name, size, theme });
        for (const [name, texts] of Object.entries(visit.cutText)) {
          if (texts.length) report.cutText.push({ page: entry.name, name, size, theme, texts });
        }
      }
    }));
    const pictures = inOrder(Object.entries(report.pictures).map(([file, picture]) => ({ ...picture, file: path.join(out, file) })));
    report.pictures = Object.fromEntries(pictures.map(({ file, ...picture }) => [path.basename(file), picture]));
    inOrder(report.problems);
    inOrder(report.cutText);
    report.seconds.pictures = secondsSince(started);
    if (describeBuild(build) !== buildBefore) {
      throw new CannotRun('The build changed while the pictures were taken. Take them again.');
    }

    const sheetFile = (title) => path.join(out, `${String(title).replace(/\W+/g, '-')}.png`);
    const lines = [];
    if (earlier) {
      lines.push(...(await compare(studio, { list, visits, out, earlier, pictures, report, sheetFile })));
    } else if (pictures.length > 4) {
      const sheets = await drawOverview(studio.browser, pictures, list.sizes, (title) => sheetFile(`overview ${title}`));
      lines.push(sheets.length > 1 ? 'Overview sheets:' : 'Overview sheet:', ...sheets.map((file) => `  ${file}`));
    } else {
      lines.push(...pictures.map(({ file }) => `  ${file}`));
    }

    report.seconds.all = secondsSince(started);
    report.finished = true;
    writeReport();
    const pages = new Set(visits.map(({ entry }) => entry)).size;
    say(`${count(pictures.length, 'picture')} of ${count(pages, 'page')} in ${report.seconds.all} s, in ${out}`);
    for (const line of lines) say(line);
    for (const line of describeCutText(report.cutText, earlier?.cutText)) say(line);
    if (endless.length) {
      say('These pages go on below their last picture:');
      for (const line of shorten(byPage(inOrder(endless)))) say(`  ${line}`);
    }
    if (studio.clockProblem) say(`Times in the pictures change from run to run: ${studio.clockProblem}.`);
    if (report.problems.length) {
      say(`Problems (${report.problems.length}):`);
      const problems = report.problems.map(({ page, size, theme, problem }) => `  ${page} ${size} ${theme}: ${problem}`);
      for (const line of shorten(problems)) say(line);
    }
    return report.problems.length || (options.expectSame && report.compared.different) ? 1 : 0;
  } finally {
    files.close();
  }
}

/**
 * Text that does not fit: all of it, or what is new since the earlier run. Every text is mentioned
 * once, with the first page that shows it, because many pages share a part.
 */
function describeCutText(cutText, earlier) {
  const known = new Set(earlier?.flatMap(({ size, texts }) => texts.map((text) => `${size} ${text}`)));
  const found = new Map();
  for (const { name, size, texts } of cutText) {
    for (const text of texts) {
      if (known.has(`${size} ${text}`)) continue;
      if (!found.has(text)) found.set(text, { name, sizes: new Set() });
      found.get(text).sizes.add(size);
    }
  }
  const lines = [...found].map(([text, { name, sizes }]) => `  ${name} (${[...sizes].join(', ')}): "${text}"`);
  return lines.length ? [`Text that does not fit${earlier ? ', new since then' : ''}:`, ...shorten(lines, 10)] : [];
}

async function compare(studio, { list, visits, out, earlier, pictures, report, sheetFile }) {
  const known = new Set(Object.keys(earlier.pictures));
  const fileName = (picture) => path.basename(picture.file);
  const both = pictures.filter((picture) => known.has(fileName(picture)));
  const added = pictures.filter((picture) => !known.has(fileName(picture)));
  const visited = new Set(visits.map(({ entry, size, theme }) => `${entry.name} ${size} ${theme}`));
  const gone = Object.entries(earlier.pictures)
    .filter(([file, { page, size, theme }]) => visited.has(`${page} ${size} ${theme}`) && !report.pictures[file])
    .map(([, picture]) => picture);

  const pairs = both.map(({ file }) => ({ before: path.join(earlier.folder, path.basename(file)), after: file }));
  const places = await comparePictures(studio.browser, pairs);
  const changed = [];
  both.forEach((picture, i) => {
    if (places[i].length) changed.push({ ...picture, ...pairs[i], places: places[i] });
  });

  // A change that looks the same on many pages is shown once.
  const changes = new Map();
  for (const picture of changed) {
    const single = picture.places.length <= 4 ? picture.places.map((place) => [place]) : [picture.places];
    for (const group of single) {
      const key = `${picture.size} ${picture.theme} ${group.map((place) => place.key).join(' ')}`;
      const change = changes.get(key);
      if (change) change.also.push(picture.name);
      else changes.set(key, { ...picture, places: group, also: [] });
    }
  }
  const cards = [...changes.values()]
    .sort((a, b) => b.also.length - a.also.length)
    .map(({ name, size, theme, places: where, before, after, also }) => {
      const pixels = where.reduce((sum, place) => sum + place.pixels, 0);
      const others = also.length ? `, and the same in ${also.length} more: ${also.slice(0, 6).join(', ')}` : '';
      return { title: `${name}, ${size} ${theme}: ${pixels} pixels${others}`, places: where, before, after, size: list.sizes[size] };
    });
  const { files, hidden } = await drawChanged(studio.browser, cards, (n) => sheetFile(`changes ${n}`), MAX_CHANGE_SHEETS);

  report.compared = {
    against: earlier.folder,
    same: both.length - changed.length,
    different: changed.length + added.length + gone.length,
    changed: changed.map(({ file, places: where }) => ({ file: path.basename(file), places: where.map(({ key, ...box }) => box) })),
    added: added.map(fileName),
    gone,
  };

  const lines = [`Compared with ${earlier.folder}: ${report.compared.same} the same, ${changed.length} changed`
    + `${added.length ? `, ${added.length} new` : ''}${gone.length ? `, ${gone.length} gone` : ''}`];
  if (earlier.build === report.build) lines.push('Note: both runs used the very same build.');
  if (earlier.browser !== report.browser || earlier.machine !== report.machine) {
    lines.push('Note: the earlier run used another browser or machine, which alone can change pictures.');
  }
  const list_ = (title, items) => items.length && lines.push(title, ...shorten(byPage(items)).map((line) => `  ${line}`));
  list_('Changed:', changed);
  list_('New:', added);
  list_('Gone:', gone);
  if (files.length) lines.push(`${changes.size} different changes, on ${files.length === 1 ? 'this sheet' : 'these sheets'}:`, ...files.map((file) => `  ${file}`));
  if (hidden) lines.push(`${hidden} more changes are not on a sheet; compare the pictures in both folders.`);
  return lines;
}
