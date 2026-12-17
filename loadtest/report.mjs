// Turns raw per-second samples into one row per room size, with a verdict.

/** What a usable call needs; tune to taste. */
export const THRESHOLDS = {
  minReceiveFps: 15, // 5th percentile of received video frame rate
  minReceiveHeight: 360, // 5th percentile of received video height
  maxLossPercent: 2, // mean packet loss on received video
  maxCpuLimitedShare: 0.1, // share of samples where the encoder was starved of CPU
};

const values = (items, key) => items.map((item) => item[key]).filter((v) => v != null);
const mean = (xs) => (xs.length ? xs.reduce((a, b) => a + b, 0) / xs.length : NaN);
const share = (items, test) => (items.length ? items.filter(test).length / items.length : 0);

function percentile(xs, p) {
  if (!xs.length) return NaN;
  const sorted = [...xs].sort((a, b) => a - b);
  return sorted[Math.min(sorted.length - 1, Math.floor((p / 100) * sorted.length))];
}

const median = (xs) => percentile(xs, 50);

function verdict(row) {
  const t = THRESHOLDS;
  const problems = [];
  if (row.meshShare < 1) problems.push('mesh incomplete');
  if (!(row.recvFpsP5 >= t.minReceiveFps)) problems.push('low fps');
  if (!(row.recvHeightP5 >= t.minReceiveHeight)) problems.push('low resolution');
  if (!(row.lossPercent <= t.maxLossPercent)) problems.push('packet loss');
  if (!(row.cpuLimitedShare <= t.maxCpuLimitedShare)) problems.push('CPU-starved encoder');
  return problems.length ? problems.join(', ') : 'ok';
}

/**
 * `samples[b]` is browser b's list of per-second samples; `cpu` holds each
 * browser's CPU cores used on average, and the machine's.
 */
export function summarize(size, samples, cpu) {
  const all = samples.flat();
  const send = all.flatMap((s) => s.send);
  const recv = all.flatMap((s) => s.recv);
  const audio = all.flatMap((s) => s.audio);
  const row = {
    size,
    meshShare: share(all, (s) => s.connected === size - 1),
    sendFps: median(values(send, 'fps')),
    sendKbps: median(values(send, 'kbps')),
    sendHeight: median(values(send, 'height')),
    cpuLimitedShare: share(send, (s) => s.limit === 'cpu'),
    bandwidthLimitedShare: share(send, (s) => s.limit === 'bandwidth'),
    recvFps: median(values(recv, 'fps')),
    recvFpsP5: percentile(values(recv, 'fps'), 5),
    recvHeightP5: percentile(values(recv, 'height'), 5),
    lossPercent: mean(values(recv, 'loss')) * 100,
    freezes: values(recv, 'freezes').reduce((a, b) => a + b, 0),
    decodeMs: median(values(recv, 'decodeMs')),
    jitterP95Ms: percentile(values(audio, 'jitterMs'), 95),
    concealedPercent: mean(values(audio, 'concealed')) * 100,
    rttMs: median(all.flatMap((s) => s.rttMs)),
    coresPerBrowser: median(cpu.browsers),
    coresMaxBrowser: Math.max(...cpu.browsers),
    coresMachine: cpu.machine,
  };
  return { ...row, verdict: verdict(row) };
}

const COLUMNS = [
  ['N', (r) => r.size],
  ['mesh', (r) => `${Math.round(r.meshShare * 100)}%`],
  ['send fps', (r) => r.sendFps.toFixed(0)],
  ['send kbps', (r) => r.sendKbps.toFixed(0)],
  ['send px', (r) => r.sendHeight.toFixed(0)],
  ['cpu-lim', (r) => `${Math.round(r.cpuLimitedShare * 100)}%`],
  ['bw-lim', (r) => `${Math.round(r.bandwidthLimitedShare * 100)}%`],
  ['recv fps', (r) => `${r.recvFps.toFixed(0)} (p5 ${r.recvFpsP5.toFixed(0)})`],
  ['recv px p5', (r) => r.recvHeightP5.toFixed(0)],
  ['loss', (r) => `${r.lossPercent.toFixed(2)}%`],
  ['freezes', (r) => r.freezes],
  ['decode ms', (r) => r.decodeMs.toFixed(1)],
  ['jitter p95', (r) => `${r.jitterP95Ms.toFixed(0)} ms`],
  ['rtt', (r) => `${r.rttMs.toFixed(1)} ms`],
  ['cores/browser', (r) => `${r.coresPerBrowser.toFixed(2)} (max ${r.coresMaxBrowser.toFixed(2)})`],
  ['machine', (r) => r.coresMachine.toFixed(1)],
  ['verdict', (r) => r.verdict],
];

export function table(rows) {
  const cell = (r, [title, show]) => (!r.failed ? String(show(r)) : { N: String(r.size), verdict: r.verdict }[title] ?? '');
  const cells = [COLUMNS.map(([title]) => title), ...rows.map((r) => COLUMNS.map((column) => cell(r, column)))];
  const widths = COLUMNS.map((_, i) => Math.max(...cells.map((row) => row[i].length)));
  const line = (row) => row.map((cell, i) => cell.padEnd(widths[i])).join('  ');
  return [line(cells[0]), line(widths.map((w) => '-'.repeat(w))), ...cells.slice(1).map(line)].join('\n');
}
