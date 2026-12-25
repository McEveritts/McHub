#!/usr/bin/env node
// Stands in for the McHub server in the self-test: a few pages that are slow or broken on purpose.
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';

const later = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
/** The self-test changes this file to play a new build. */
const color = fs.readFileSync(path.join(process.env.MCHUB_DIST_DIR, 'index.html'), 'utf8').trim();

// Every page ends up looking exactly like "done", each in its own slow way.
const pages = {
  done: '',
  'late-answer': `text.textContent = 'Loading';
    fetch('/api/slow').then((r) => r.text()).then(() => fetch('/api/slow')).then((r) => r.text())
      .then((answer) => (text.textContent = answer));`,
  'late-image': `image.src = '/image?slow';`,
  transition: `box.style.cssText = 'transition: margin-left 900ms; margin-left: 500px';
    requestAnimationFrame(() => requestAnimationFrame(() => (box.style.marginLeft = '0')));`,
  'short-timer': `text.textContent = 'Loading'; setTimeout(() => (text.textContent = 'Ready'), 700);`,
  'long-timer': `setTimeout(() => (text.textContent = 'Too late'), 1200);
    setInterval(() => (text.textContent = 'Too late'), 1100);`,
  placeholder: `box.setAttribute('aria-busy', 'true'); box.style.opacity = 0.5; let rounds = 0;
    const id = setInterval(() => { if (++rounds < 6) return; clearInterval(id); box.removeAttribute('aria-busy');
      box.style.opacity = 1; }, 100);`,
  'silent-connection': `new WebSocket('ws://' + location.host + '/live');`,
  'asks-every-second': `const ask = () => setTimeout(() => fetch('/api/slow').then(ask), 1000); ask();`,
  starting: `const boot = document.createElement('div'); boot.id = 'mh-boot'; document.body.append(boot);
    let left = 40; const step = () => (left-- ? requestAnimationFrame(step) : boot.remove()); step();`,

  // These have their own looks.
  clock: `text.textContent = [new Date().toISOString(), Math.random(), crypto.randomUUID()].join(' ');
    fetch('/api/time').then((r) => r.text()).then((t) => text.append(' ' + t));`,
  color: `box.style.background = '${color}';`,
  tall: `main.innerHTML += '<div style="height: 400px"></div><p>The end</p>';`,
  'tall-but-empty': `main.innerHTML += '<div style="height: 400px"></div>';`,
  'cut-off': `text.style.cssText = 'width: 90px; overflow: hidden; white-space: nowrap'; text.textContent = 'Too long for this place';`,
  button: `text.innerHTML = '<button>Open</button>'; text.firstChild.onclick = () =>
    fetch('/api/slow').then((r) => r.text()).then((answer) => (text.textContent = answer + ' after a click'));`,

  // And these are broken.
  'throws-error': `setTimeout(() => { throw new Error('broken on purpose'); });`,
  'failed-request': `fetch('/api/broken');`,
  'never-finishes': `fetch('/api/never');`,
  'cannot-start': `Object.assign(box, { className: 'mh-boot--failed', id: 'mh-boot' });`,
};

const html = (script) => `<!doctype html><style>
  body { margin: 0; font: 20px sans-serif; } #main { height: 100vh; overflow: auto; }
  #box { width: 90px; height: 90px; background: #14b8a6; } img { width: 90px; height: 90px; display: block; }
</style><main id="main"><p id="text">Ready</p><img id="image" src="/image"><div id="box"></div></main>
<script>${script}</script>`;
const image = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 9 9"><circle cx="4.5" cy="4.5" r="4" fill="#f59e0b"/></svg>';

const [host, port] = process.env.MCHUB_BIND.split(':');
const server = http.createServer(async (request, response) => {
  const { pathname, search } = new URL(request.url, 'http://localhost');
  const send = (body, type = 'text/plain', status = 200) => response.writeHead(status, { 'content-type': type }).end(body);
  if (pathname === '/api/hub/auth/login') response.setHeader('set-cookie', 'session=1; Path=/');
  if (pathname.startsWith('/api/hub/')) return send('{"announcements":[]}', 'application/json');
  if (pathname === '/api/slow') return later(250).then(() => send('Ready'));
  if (pathname === '/api/time') return send(new Date().toISOString().slice(0, 19));
  if (pathname === '/api/broken') return send('broken', 'text/plain', 500);
  if (pathname === '/api/never') return undefined;
  if (pathname === '/image') return later(search ? 400 : 0).then(() => send(image, 'image/svg+xml'));
  const script = pages[pathname.slice(1)];
  return script === undefined ? send('no such page', 'text/plain', 404) : send(html(script), 'text/html');
});
server.on('upgrade', () => {}); // Leaves the live connection without an answer.
server.listen(Number(port), host, () => console.log('McHub server listening'));
