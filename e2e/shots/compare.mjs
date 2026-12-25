// Compares pictures of two runs, pixel by pixel. The browser reads the PNG files.
import fs from 'node:fs';

/** An address that only exists inside our own browser pages; it hands out files of this machine. */
const DESK = 'https://pictures.invalid/';
export const pictureUrl = (file) => `${DESK}?file=${encodeURIComponent(file)}`;

/** Runs `work(page, item)` for every item, on a few browser pages that can load pictures. */
export async function withPages(browser, items, work, atOnce = 4) {
  const results = [];
  const context = await browser.newContext({ viewport: { width: 1600, height: 1000 } });
  try {
    await context.route('**/*', (route) => {
      const file = new URL(route.request().url()).searchParams.get('file');
      if (file) return route.fulfill({ path: file, contentType: 'image/png' });
      return route.fulfill({ body: '<!doctype html><title>Pictures</title>', contentType: 'text/html' });
    });
    let next = 0;
    await Promise.all(Array.from({ length: Math.min(atOnce, items.length) }, async () => {
      const page = await context.newPage();
      await page.goto(DESK);
      while (next < items.length) {
        const index = next++;
        results[index] = await work(page, items[index]);
      }
    }));
  } finally {
    await context.close();
  }
  return results;
}

/**
 * Compares pairs of files. Returns for each pair its changed places as `{ x, y, width, height,
 * pixels, key }`, so an empty list means the same picture. The same change in another picture
 * has the same key, wherever it is.
 */
export async function comparePictures(browser, pairs) {
  const results = pairs.map(() => []);
  const different = pairs
    .map((pair, index) => ({ ...pair, index }))
    .filter(({ before, after }) => !fs.readFileSync(before).equals(fs.readFileSync(after)));
  await withPages(browser, different, async (page, { before, after, index }) => {
    results[index] = await page.evaluate(findChanges, [pictureUrl(before), pictureUrl(after)]);
  });
  return results;
}

/** Runs in the browser. */
async function findChanges(urls) {
  const [before, after] = await Promise.all(urls.map(async (url) => {
    const image = await createImageBitmap(await (await fetch(url)).blob());
    const { width, height } = image;
    const context = new OffscreenCanvas(width, height).getContext('2d', { willReadFrequently: true });
    context.drawImage(image, 0, 0);
    return { width, height, pixels: new Uint32Array(context.getImageData(0, 0, width, height).data.buffer) };
  }));
  const { width, height } = after;
  if (before.width !== width || before.height !== height) {
    return [{ x: 0, y: 0, width, height, pixels: width * height, key: `size ${Math.random()}` }];
  }

  // Which squares of 16 by 16 pixels contain a change, and where exactly?
  const across = Math.ceil(width / 16);
  const down = Math.ceil(height / 16);
  const squares = new Map();
  for (let i = 0; i < after.pixels.length; i++) {
    if (before.pixels[i] === after.pixels[i]) continue;
    const x = i % width;
    const y = (i - x) / width;
    const at = (y >> 4) * across + (x >> 4);
    const square = squares.get(at);
    if (!square) {
      squares.set(at, { left: x, right: x, top: y, bottom: y, pixels: 1 });
      continue;
    }
    square.left = Math.min(square.left, x);
    square.right = Math.max(square.right, x);
    square.bottom = y;
    square.pixels++;
  }

  // Squares that touch, or nearly do, are one change.
  const places = [];
  while (squares.size) {
    const [first] = squares.keys();
    const place = { left: width, right: 0, top: height, bottom: 0, pixels: 0 };
    const open = [first];
    while (open.length) {
      const at = open.pop();
      const square = squares.get(at);
      if (!square) continue;
      squares.delete(at);
      place.left = Math.min(place.left, square.left);
      place.right = Math.max(place.right, square.right);
      place.top = Math.min(place.top, square.top);
      place.bottom = Math.max(place.bottom, square.bottom);
      place.pixels += square.pixels;
      const column = at % across;
      const row = (at - column) / across;
      for (let r = Math.max(row - 2, 0); r <= Math.min(row + 2, down - 1); r++) {
        for (let c = Math.max(column - 2, 0); c <= Math.min(column + 2, across - 1); c++) open.push(r * across + c);
      }
    }
    places.push(place);
  }

  return Promise.all(places.map(async ({ left, right, top, bottom, pixels }) => {
    const box = { x: left, y: top, width: right - left + 1, height: bottom - top + 1 };
    const content = new Uint32Array(box.width * box.height * 2);
    let end = 0;
    for (const { pixels: from } of [before, after]) {
      for (let y = top; y <= bottom; y++) {
        content.set(from.subarray(y * width + left, y * width + right + 1), end);
        end += box.width;
      }
    }
    const hash = new Uint32Array(await crypto.subtle.digest('SHA-256', content));
    return { ...box, pixels, key: `${box.width}x${box.height} ${hash.slice(0, 4).join(' ')}` };
  }));
}
