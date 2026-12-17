// Checks the path where a member is already sharing a screen when others
// join: each newcomer must receive that member's camera and screen.
import { spawn } from 'node:child_process';

import { Browser } from './browser.mjs';
import { sleep, waitFor } from './util.mjs';

const ROOT = new URL('..', import.meta.url).pathname;
const port = '18556';
const origin = `http://localhost:${port}`;
const clip = `${ROOT}loadtest/.cache/clip-640x480.y4m`;
const server = spawn(`${ROOT}target/release/videotelefono`, [port], {
  env: { ...process.env, VT_TLS: 'off' },
  stdio: 'ignore',
});
const browsers = [];
try {
  await waitFor(() => fetch(origin).then((r) => r.ok), 10_000, 'the server');
  for (let index = 0; index < 3; index++) browsers.push(await Browser.launch({ index, clip, origin }));
  await browsers[0].join('screen-first', 'p0');
  await sleep(2000);
  await browsers[0].shareScreen();
  await sleep(1000);
  await browsers[1].join('screen-first', 'p1');
  await browsers[2].join('screen-first', 'p2');
  const meshed = async () => (await Promise.all(browsers.map((b) => b.connected()))).every((c) => c === 2);
  await waitFor(meshed, 30_000, 'a full mesh');
  await sleep(5000);
  await Promise.all(browsers.map((b) => b.sample()));
  await sleep(2000);
  const samples = await Promise.all(browsers.map((b) => b.sample()));
  const flowing = samples.map((s) => s.recv.filter((r) => r.fps > 0).length);
  console.log('video streams received with frames, per participant:', flowing.join(', '));
  console.log(flowing.join() === '2,3,3' ? 'ok: newcomers get camera and screen' : 'UNEXPECTED');
} finally {
  await Promise.all(browsers.map((b) => b.close()));
  server.kill();
}
