#!/usr/bin/env node
// Load test: real headless Chrome participants in one room, for each room
// size, measuring what each one sends, receives and spends. See README.md.
import { spawn, spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, writeFileSync } from 'node:fs';
import { parseArgs } from 'node:util';

import { Browser } from './browser.mjs';
import { machineCpuSeconds, treeCpuSeconds } from './cpu.mjs';
import { summarize, table } from './report.mjs';
import { sleep, waitFor } from './util.mjs';

const ROOT = new URL('..', import.meta.url).pathname;
const HERE = new URL('.', import.meta.url).pathname;

const { values: opts } = parseArgs({
  options: {
    sizes: { type: 'string', default: '2,3,4,5,6' },
    warmup: { type: 'string', default: '15' },
    seconds: { type: 'string', default: '30' },
    cpu: { type: 'string' }, // CPUQuota percent per browser, e.g. 200 = two cores
    screen: { type: 'boolean', default: false },
    clip: { type: 'string' },
    netns: { type: 'boolean', default: false },
    port: { type: 'string', default: '18555' },
    'no-media': { type: 'string', default: '' }, // participant indexes with no camera or mic
  },
});

function log(message) {
  process.stderr.write(`${new Date().toISOString().slice(11, 19)} ${message}\n`);
}

/** A 640x480 clip (Chrome's default capture size) that is not trivial to encode. */
function ensureClip() {
  if (opts.clip) return opts.clip;
  const clip = `${HERE}.cache/clip-640x480.y4m`;
  if (existsSync(clip)) return clip;
  mkdirSync(`${HERE}.cache`, { recursive: true });
  log('generating test clip');
  const filter = 'testsrc2=size=640x480:rate=30,noise=alls=8:allf=t';
  const ffmpeg = spawnSync('ffmpeg', ['-loglevel', 'error', '-f', 'lavfi', '-i', filter,
    '-t', '10', '-pix_fmt', 'yuv420p', clip], { stdio: 'inherit' });
  if (ffmpeg.status !== 0) throw new Error('ffmpeg failed');
  return clip;
}

async function startServer(maxPeers) {
  const build = spawnSync('cargo', ['build', '--release', '-q', '-p', 'videotelefono-server'],
    { cwd: ROOT, stdio: 'inherit' });
  if (build.status !== 0) throw new Error('cargo build failed');
  const env = { ...process.env, VT_TLS: 'off', VT_MAX_PEERS: String(maxPeers) };
  const server = spawn(`${ROOT}target/release/videotelefono`, [opts.port], { env, stdio: 'ignore' });
  const host = opts.netns ? '10.77.0.1' : 'localhost';
  const origin = `http://${host}:${opts.port}`;
  await waitFor(() => fetch(origin).then((r) => r.ok), 10_000, 'the server');
  return { server, origin };
}

async function measure(browsers, seconds) {
  const samples = browsers.map(() => []);
  const pids = browsers.map((b) => b.process.pid);
  const [cpu0, machine0, t0] = [treeCpuSeconds(pids), machineCpuSeconds(), Date.now()];
  await Promise.all(browsers.map((b) => b.sample())); // reset the baseline
  for (let i = 0; i < seconds; i++) {
    await sleep(1000);
    const round = await Promise.all(browsers.map((b) => b.sample().catch(() => null)));
    round.forEach((sample, b) => sample && samples[b].push(sample));
  }
  const wall = (Date.now() - t0) / 1000;
  const cpu1 = treeCpuSeconds(pids);
  return {
    samples,
    cpu: {
      browsers: cpu1.map((c, i) => (c - cpu0[i]) / wall),
      machine: (machineCpuSeconds() - machine0) / wall,
    },
  };
}

async function runSize(size, { origin, clip }) {
  const room = `load-${size}-${Date.now()}`;
  log(`N=${size}: launching browsers`);
  const browsers = await Promise.all(Array.from({ length: size }, (_, index) =>
    Browser.launch({ index, clip, origin, cpuQuota: opts.cpu, netns: opts.netns })));
  try {
    const noMedia = new Set(opts['no-media'].split(',').filter(Boolean).map(Number));
    for (const [i, browser] of browsers.entries()) {
      await browser.join(room, `p${i}`, { media: !noMedia.has(i) });
    }
    const meshed = async () => (await Promise.all(browsers.map((b) => b.connected()))).every((c) => c === size - 1);
    try {
      await waitFor(meshed, 60_000, `a full mesh of ${size}`);
    } catch (error) {
      for (const [i, browser] of browsers.entries()) {
        const states = await browser.states().catch((e) => [e.message]);
        log(`  p${i}: ${states.join(', ')}`);
        const stuck = states.findIndex((state) => state.startsWith('new'));
        if (stuck >= 0 && process.env.VT_LOAD_DEBUG) {
          for (const line of await browser.log(stuck)) log(`    pc${stuck}: ${line}`);
        }
      }
      throw error;
    }
    if (opts.screen) await browsers[0].shareScreen();
    log(`N=${size}: meshed; warming up ${opts.warmup}s, measuring ${opts.seconds}s`);
    await sleep(Number(opts.warmup) * 1000);
    const { samples, cpu } = await measure(browsers, Number(opts.seconds));
    return summarize(size, samples, cpu);
  } finally {
    await Promise.all(browsers.map((b) => b.close()));
  }
}

function failed(size, error) {
  return { size, failed: true, verdict: `failed: ${error.message}` };
}

async function main() {
  const sizes = opts.sizes.split(',').map(Number);
  const clip = ensureClip();
  const { server, origin } = await startServer(Math.max(...sizes));
  const rows = [];
  try {
    for (const size of sizes) {
      const row = await runSize(size, { origin, clip }).catch((error) => failed(size, error));
      rows.push(row);
      log(`N=${size}: ${row.verdict}`);
    }
  } finally {
    server.kill();
  }
  mkdirSync(`${HERE}results`, { recursive: true });
  const file = `${HERE}results/${new Date().toISOString().replace(/[:.]/g, '-')}.json`;
  writeFileSync(file, JSON.stringify({ options: opts, rows }, null, 2));
  console.log(table(rows));
  log(`raw results: ${file}`);
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
