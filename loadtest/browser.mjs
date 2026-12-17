// One headless Chrome participant, driven over the DevTools protocol.
import { spawn } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir, userInfo } from 'node:os';
import { join } from 'node:path';

import { Cdp } from './cdp.mjs';
import { sleep, waitFor } from './util.mjs';

const PROBE = readFileSync(new URL('./probe.js', import.meta.url), 'utf8');
const CHROME = process.env.CHROME ?? 'google-chrome';

/** Address of participant `index` inside its network namespace (see netns.sh). */
export const netnsAddress = (index) => `10.77.0.${10 + index}`;

function chromeArgs({ profile, clip, origin, netns }) {
  const args = [
    '--headless=new',
    '--mute-audio', // never play the fake microphone through the speakers
    '--use-fake-ui-for-media-stream',
    '--use-fake-device-for-media-stream',
    `--use-file-for-fake-video-capture=${clip}`,
    '--auto-accept-this-tab-capture',
    '--autoplay-policy=no-user-gesture-required',
    '--disable-background-timer-throttling',
    '--disable-renderer-backgrounding',
    '--disable-backgrounding-occluded-windows',
    '--no-first-run',
    '--no-default-browser-check',
    `--user-data-dir=${profile}`,
    '--remote-debugging-port=0',
  ];
  if (netns) {
    // Plain HTTP on a non-local address is not a secure context otherwise.
    args.push(`--unsafely-treat-insecure-origin-as-secure=${origin}`);
    args.push('--remote-debugging-address=0.0.0.0');
  }
  return [...args, 'about:blank'];
}

function command({ index, cpuQuota, netns }, args) {
  if (netns) {
    const { uid, gid, homedir } = userInfo();
    return ['sudo', ['-n', 'ip', 'netns', 'exec', `vt${index}`, 'setpriv', `--reuid=${uid}`,
      `--regid=${gid}`, '--init-groups', 'env', `HOME=${homedir}`, CHROME, ...args]];
  }
  if (cpuQuota) {
    return ['systemd-run', ['--user', '--scope', '--quiet', '-p', `CPUQuota=${cpuQuota}%`,
      '--', CHROME, ...args]];
  }
  return [CHROME, args];
}

async function devtoolsPort(profile) {
  const file = join(profile, 'DevToolsActivePort');
  const text = await waitFor(() => readFile(file, 'utf8'), 20_000, 'Chrome to start');
  return Number(text.split('\n')[0]);
}

export class Browser {
  constructor(options, process, profile, browserCdp, page) {
    this.options = options;
    this.process = process;
    this.profile = profile;
    this.browserCdp = browserCdp;
    this.page = page;
  }

  static async launch(options) {
    const profile = await mkdtemp(join(tmpdir(), 'vt-load-'));
    const [program, args] = command(options, chromeArgs({ ...options, profile }));
    const child = spawn(program, args, { stdio: 'ignore' });
    const host = options.netns ? netnsAddress(options.index) : '127.0.0.1';
    const port = await devtoolsPort(profile);
    const version = await (await fetch(`http://${host}:${port}/json/version`)).json();
    const targets = await (await fetch(`http://${host}:${port}/json/list`)).json();
    const target = targets.find((t) => t.type === 'page');
    const fix = (url) => url.replace(/\/\/[^/]+/, `//${host}:${port}`);
    const browserCdp = await Cdp.connect(fix(version.webSocketDebuggerUrl));
    const page = await Cdp.connect(fix(target.webSocketDebuggerUrl));
    return new Browser(options, child, profile, browserCdp, page);
  }

  async join(room, name, { media = true } = {}) {
    await this.page.send('Page.enable');
    await this.page.send('Page.addScriptToEvaluateOnNewDocument', { source: PROBE });
    if (!media) {
      const refuse = "navigator.mediaDevices.getUserMedia = () => Promise.reject(new DOMException('none', 'NotFoundError'));";
      await this.page.send('Page.addScriptToEvaluateOnNewDocument', { source: refuse });
    }
    await this.page.send('Page.navigate', { url: `${this.options.origin}/?room=${encodeURIComponent(room)}` });
    const ready = "document.readyState === 'complete' && !!document.getElementById('join')";
    await waitFor(() => this.page.evaluate(ready), 20_000, 'the lobby to load');
    await this.page.evaluate(`(() => {
      document.getElementById('name').value = ${JSON.stringify(name)};
      document.getElementById('join').requestSubmit();
      return true;
    })()`);
  }

  connected() {
    return this.page.evaluate('__vtConnected()');
  }

  states() {
    return this.page.evaluate('__vtStates()');
  }

  log(index) {
    return this.page.evaluate(`__vtLog(${index})`);
  }

  sample() {
    return this.page.evaluate('__vtSample()');
  }

  shareScreen() {
    const click = "document.querySelector('video-call').shadowRoot.querySelector('button.screen').click(), true";
    return this.page.evaluate(click, { userGesture: true });
  }

  async close() {
    await this.browserCdp.send('Browser.close').catch(() => {});
    const exited = new Promise((resolve) => this.process.once('exit', resolve));
    if (this.process.exitCode === null) await Promise.race([exited, sleep(5_000)]);
    if (this.process.exitCode === null) this.process.kill('SIGKILL');
    await rm(this.profile, { recursive: true, force: true }).catch(() => {});
  }
}
