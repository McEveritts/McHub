// Puts many pictures on a few sheets: an overview of a run, and what changed since an earlier one.
import { pictureUrl, withPages } from './compare.mjs';

/** Big enough to see a layout, small enough to be looked at without being scaled down. */
const WIDTH = 1600;
const HEIGHT = 1600;
const GAP = 16;

/** Parts of a "what changed" card. */
const MAP_WIDTH = 200;
const CROP_WIDTH = (WIDTH - MAP_WIDTH - 4 * GAP) / 2;
const CROP_HEIGHT = 860;
const MARGIN = 24;
const TEXT_HEIGHT = 56;
/** Room for the title of a small change. */
const MIN_CARD_WIDTH = (WIDTH - 3 * GAP) / 2;

const STYLE = `
  * { box-sizing: border-box; margin: 0; }
  body { width: ${WIDTH}px; padding: ${GAP}px; background: #f4f4f5; color: #18181b; font: 14px/20px sans-serif; }
  h1 { font-size: 18px; line-height: 24px; margin-bottom: ${GAP}px; }
  .overview { display: grid; gap: ${GAP}px; }
  .overview div { overflow: hidden; white-space: nowrap; text-overflow: ellipsis; font-size: 16px; }
  .overview img { display: block; width: 100%; outline: 1px solid #a1a1aa; }
  .change { position: absolute; }
  .change p { height: 24px; overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }
  .change section { display: flex; gap: ${GAP}px; align-items: flex-start; }
  canvas { outline: 1px solid #a1a1aa; }`;

async function photographSheet(page, { file, html, draw }) {
  await page.setViewportSize({ width: WIDTH, height: 1000 });
  await page.setContent(`<!doctype html><style>${STYLE}</style>${html}`, { waitUntil: 'load' });
  if (draw) await page.evaluate(drawChanges, draw);
  await page.screenshot({ path: file, fullPage: true });
  return file;
}

const escape = (text) => String(text).replace(/[&<>"]/g, (c) => `&#${c.charCodeAt(0)};`);

/**
 * `pictures` are `{ file, name, size, theme }`, `sizes` tells how large each size is, and
 * `sheetFile(title)` where to write a sheet. Returns the files.
 */
export function drawOverview(browser, pictures, sizes, sheetFile) {
  const groups = new Map();
  for (const picture of pictures) {
    const title = `${picture.size} ${picture.theme}`;
    groups.set(title, [...(groups.get(title) ?? []), picture]);
  }
  const sheets = [];
  for (const [title, group] of groups) {
    const { width, height } = sizes[group[0].size];
    // As few columns as possible, as long as a dozen pictures fit on a sheet.
    let columns = 1;
    let perSheet = 0;
    while (perSheet < 12) {
      columns++;
      const rowHeight = (((WIDTH - GAP) / columns - GAP) * height) / width + 20 + GAP;
      perSheet = columns * Math.floor((HEIGHT - 56) / rowHeight);
    }
    const count = Math.ceil(group.length / perSheet);
    for (let i = 0; i < count; i++) {
      const part = group.slice(i * perSheet, (i + 1) * perSheet);
      sheets.push({
        file: sheetFile(`${title}${count > 1 ? ` ${i + 1}` : ''}`),
        html: `<h1>${escape(title)}${count > 1 ? `, sheet ${i + 1} of ${count}` : ''}</h1>
          <div class="overview" style="grid-template-columns: repeat(${columns}, 1fr)">
          ${part.map((p) => `<div>${escape(p.name)}<img src="${escape(pictureUrl(p.file))}"></div>`).join('')}</div>`,
      });
    }
  }
  return withPages(browser, sheets, photographSheet);
}

/**
 * `changes` are `{ title, places, before, after, size }`: two files, and the changed places in
 * them. Returns the files and how many changes had no room.
 */
export async function drawChanged(browser, changes, sheetFile, maxSheets) {
  const sheets = [];
  let shown = 0;
  let row; // Where the next card goes: beside the last one if there is room, or below.
  for (const change of changes) {
    const card = measure(change);
    if (!row || row.x + card.width > WIDTH - GAP) row = { x: GAP, y: row ? row.y + row.height + GAP : HEIGHT, height: 0 };
    if (row.y + card.height > HEIGHT - GAP) {
      if (sheets.length === maxSheets) break;
      sheets.push([]);
      row = { x: GAP, y: GAP, height: 0 };
    }
    sheets.at(-1).push({ ...card, x: row.x, y: row.y });
    row.x += card.width + GAP;
    row.height = Math.max(row.height, card.height);
    shown++;
  }
  const files = await withPages(browser, sheets.map((cards, i) => ({
    file: sheetFile(i + 1),
    html: `<div style="height: ${Math.max(...cards.map(({ y, height }) => y + height)) - GAP}px"></div>
      ${cards.map(({ title, x, y, width }) => `<article class="change" style="left: ${x}px; top: ${y}px; width: ${width}px">
        <p><b>${escape(title)}</b></p><p>before, after, and where on the page</p>
        <section><canvas></canvas><canvas></canvas><canvas></canvas></section></article>`).join('')}`,
    draw: cards,
  })), photographSheet);
  return { files, hidden: changes.length - shown };
}

/** How large the parts of a card are. */
function measure({ title, places, before, after, size }) {
  const x = Math.max(Math.min(...places.map((p) => p.x)) - MARGIN, 0);
  const y = Math.max(Math.min(...places.map((p) => p.y)) - MARGIN, 0);
  const right = Math.min(Math.max(...places.map((p) => p.x + p.width)) + MARGIN, size.width);
  const bottom = Math.min(Math.max(...places.map((p) => p.y + p.height)) + MARGIN, size.height);
  const crop = { x, y, width: right - x, height: bottom - y };
  const scale = Math.min(1, CROP_WIDTH / crop.width, CROP_HEIGHT / crop.height);
  const mapScale = MAP_WIDTH / size.width;
  return {
    title, places, crop, scale, mapScale, size,
    width: Math.ceil(Math.max(2 * crop.width * scale + MAP_WIDTH + 2 * GAP, MIN_CARD_WIDTH)),
    height: Math.ceil(TEXT_HEIGHT + Math.max(crop.height * scale, size.height * mapScale)),
    before: pictureUrl(before),
    after: pictureUrl(after),
  };
}

/** Runs in the browser: draws every card's before, after, and map of the page. */
async function drawChanges(cards) {
  const load = async (url) => createImageBitmap(await (await fetch(url)).blob());
  const articles = document.querySelectorAll('article');
  await Promise.all(cards.map(async ({ before, after, crop, scale, mapScale, size, places }, i) => {
    const canvases = articles[i].querySelectorAll('canvas');
    const images = await Promise.all([load(before), load(after)]);
    images.forEach((image, side) => {
      canvases[side].width = crop.width * scale;
      canvases[side].height = crop.height * scale;
      const context = canvases[side].getContext('2d');
      context.imageSmoothingQuality = 'high';
      context.drawImage(image, crop.x, crop.y, crop.width, crop.height, 0, 0, crop.width * scale, crop.height * scale);
    });
    const map = canvases[2];
    map.width = size.width * mapScale;
    map.height = size.height * mapScale;
    const context = map.getContext('2d');
    context.imageSmoothingQuality = 'high';
    context.filter = 'grayscale(1) opacity(0.45)';
    context.drawImage(images[1], 0, 0, map.width, map.height);
    context.filter = 'none';
    context.strokeStyle = '#dc2626';
    context.lineWidth = 2;
    for (const { x, y, width, height } of places) {
      context.strokeRect(x * mapScale - 2, y * mapScale - 2, width * mapScale + 4, height * mapScale + 4);
    }
  }));
}
