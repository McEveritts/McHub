// Starts McHub in demo mode for the browser tests and the picture tool, and leaves no server behind.
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { killAtEnd } from './guard.mjs';

/** How much runs at once if nobody says otherwise: a quarter of the processors, others need some too. */
export const fairShare = Math.max(2, Math.min(8, Math.floor(os.availableParallelism() / 4)));

const START_MS = 60_000;
const STOP_MS = 5_000;
const repo = path.resolve(import.meta.dirname, '../..');

/** The server and web app to run. Both have to be built first; see README.md. */
export function findBuild(env = process.env) {
  const server = path.resolve(env.MCHUB_E2E_SERVER || path.join(repo, 'target/debug/mchub-server'));
  const dist = path.resolve(env.MCHUB_E2E_DIST || path.join(repo, 'dist'));
  if (!fs.existsSync(server)) {
    throw new Error(`No server at ${server}. Build it with: cargo build --locked -p mchub-server`);
  }
  if (!fs.existsSync(path.join(dist, 'index.html'))) {
    throw new Error(`No web app in ${dist}. Build it with: trunk build --release`);
  }
  return { server, dist };
}

/** Only these pass from the caller's shell, so a test never picks up somebody's real settings. */
const PASSED_ON = ['PATH', 'HOME', 'TMPDIR', 'RUST_LOG', 'RUST_BACKTRACE'];

function environment(url, port, dist, dataDir, extra) {
  const env = {};
  for (const name of PASSED_ON) if (process.env[name] !== undefined) env[name] = process.env[name];
  return {
    ...env,
    // The start is recognized by a log line, so that line must be there.
    RUST_LOG: env.RUST_LOG ? `${env.RUST_LOG},mchub_server=info` : 'mchub_server=info,mchub_youtube=info',
    MCHUB_LOG_FORMAT: 'compact',
    NO_COLOR: '1',
    MCHUB_DEMO_MODE: 'true',
    MCHUB_BIND: `127.0.0.1:${port}`,
    MCHUB_PUBLIC_URL: url,
    MCHUB_TRUST_PROXY: 'false',
    MCHUB_DATA_DIR: dataDir,
    MCHUB_DIST_DIR: dist,
    // Nothing here needs a backup or a look at the release page.
    MCHUB_BACKUP_ENABLED: 'false',
    MCHUB_UPDATE_MODE: 'off',
    // Demo data is only served while no real media server is configured.
    JELLYFIN_URL: '',
    JELLYSEERR_URL: '',
    ...extra,
  };
}

/** Whether some program already answers on this port of the machine. */
function portInUse(port) {
  return new Promise((resolve) => {
    const socket = net.connect({ port, host: '127.0.0.1' });
    const answer = (used) => {
      socket.destroy();
      resolve(used);
    };
    socket.once('connect', () => answer(true));
    socket.once('error', () => answer(false));
  });
}

let turn = 0;
/**
 * Starts a server and waits until it listens: on `firstPort`, or if another program uses that, on
 * the next free one in steps of `step`.
 *
 * `dataDir` is deleted first, unless `keepData` says that it was prepared for this server.
 */
export async function startServer({ firstPort, step = 1, dataDir, keepData = false, build = findBuild(), env = {} }) {
  dataDir = path.resolve(dataDir);
  if (!keepData) fs.rmSync(dataDir, { recursive: true, force: true });
  fs.mkdirSync(dataDir, { recursive: true });
  const ports = Math.min(100, Math.floor((65_535 - firstPort) / step) + 1);
  for (let tries = 0; tries < ports; tries++) {
    const port = firstPort + (turn++ % ports) * step;
    if (await portInUse(port)) continue;
    try {
      return await launch({ port, dataDir, build, env });
    } catch (error) {
      // Another program was faster.
      if (!/address already in use/i.test(error.message)) throw error;
    }
  }
  throw new Error(`None of ${ports} ports from ${firstPort} on is free.`);
}

async function launch({ port, dataDir, build, env }) {
  const url = `http://127.0.0.1:${port}`;
  const child = spawn(build.server, [], {
    // McHub reads a .env file from its folder and all folders above it. There is none up here.
    cwd: '/',
    env: environment(url, port, build.dist, dataDir, env),
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  killAtEnd(child);

  let log = '';
  let stopping = false;
  const keep = (chunk) => (log = (log + chunk).slice(-20_000));
  child.stdout.setEncoding('utf8').on('data', keep);
  child.stderr.setEncoding('utf8').on('data', keep);
  const exited = new Promise((resolve) => child.once('error', resolve).once('exit', resolve));
  // Its last lines can arrive after it has exited.
  const closed = new Promise((resolve) => {
    child.once('error', (error) => resolve(error.message));
    child.once('close', (code, signal) => resolve(signal ? `ended by ${signal}` : `exit code ${code}`));
  });
  /** `politely: false` ends it at once, for a server whose data nobody will look at again. */
  const stop = async ({ politely = true } = {}) => {
    stopping = true;
    if (child.exitCode !== null || child.signalCode !== null || !child.pid) return;
    child.kill(politely ? 'SIGTERM' : 'SIGKILL');
    const force = setTimeout(() => child.kill('SIGKILL'), STOP_MS);
    await exited;
    clearTimeout(force);
  };

  let timer;
  const failed = await Promise.race([
    new Promise((resolve) => {
      const look = () => log.includes('McHub server listening') && resolve(null);
      child.stdout.on('data', look);
    }),
    closed.then((how) => `it stopped (${how})`),
    new Promise((resolve) => {
      timer = setTimeout(() => resolve(`it was not ready after ${START_MS / 1000} s`), START_MS);
    }),
  ]);
  clearTimeout(timer);
  if (failed) {
    stopping = true;
    child.kill('SIGKILL');
    throw new Error(`McHub did not start on port ${port}: ${failed}. Its last lines:\n${log}`);
  }
  closed.then((how) => {
    if (!stopping) console.error(`McHub on port ${port} stopped by itself (${how}). Its last lines:\n${log}`);
  });
  return { url, stop };
}
