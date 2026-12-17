// Injected into every page before its scripts run. Records each
// RTCPeerConnection the component creates, and exposes:
//   __vtConnected()  number of connected peer connections
//   __vtStates()     connection/ICE/signaling state of each peer connection
//   __vtSample()     stats for the interval since the previous call
(() => {
  const pcs = [];
  const Native = window.RTCPeerConnection;
  const logs = new WeakMap(); // pc -> recent negotiation events, for diagnosis
  const note = (pc, what) => logs.get(pc)?.push(`${(performance.now() / 1000).toFixed(2)} ${what}`);
  window.RTCPeerConnection = class extends Native {
    constructor(...args) {
      super(...args);
      pcs.push(this);
      logs.set(this, []);
      this.addEventListener('negotiationneeded', () => note(this, 'negotiationneeded'));
      this.addEventListener('signalingstatechange', () => note(this, `signaling ${this.signalingState}`));
      this.addEventListener('icecandidate', (e) => note(this, `local candidate ${e.candidate ? 'yes' : 'end'}`));
    }
  };
  for (const method of ['setLocalDescription', 'setRemoteDescription', 'addIceCandidate']) {
    const original = Native.prototype[method];
    Native.prototype[method] = async function (arg) {
      const what = `${method}(${arg?.type ?? (arg?.candidate !== undefined ? 'candidate' : '')})`;
      try {
        const result = await original.call(this, arg);
        note(this, `${what} ok`);
        return result;
      } catch (error) {
        note(this, `${what} FAILED ${error.name}`);
        throw error;
      }
    };
  }
  window.__vtLog = (index) => logs.get(pcs[index]) ?? [];

  const live = () => pcs.filter((pc) => pc.connectionState === 'connected');
  window.__vtConnected = () => live().length;
  window.__vtStates = () =>
    pcs.map((pc) => `${pc.connectionState}/${pc.iceConnectionState}/${pc.signalingState}`);

  const rate = (now, before, field, seconds) => ((now[field] - before[field]) * 8) / seconds / 1000;

  function sendVideo(now, before, seconds) {
    return {
      fps: now.framesPerSecond ?? 0,
      height: now.frameHeight ?? 0,
      kbps: rate(now, before, 'bytesSent', seconds),
      limit: now.qualityLimitationReason ?? 'none',
    };
  }

  function receiveVideo(now, before, seconds) {
    const frames = now.framesDecoded - before.framesDecoded;
    const received = now.packetsReceived - before.packetsReceived;
    const lost = Math.max(0, now.packetsLost - before.packetsLost);
    return {
      fps: now.framesPerSecond ?? 0,
      height: now.frameHeight ?? 0,
      kbps: rate(now, before, 'bytesReceived', seconds),
      loss: received + lost > 0 ? lost / (received + lost) : 0,
      freezes: (now.freezeCount ?? 0) - (before.freezeCount ?? 0),
      decodeMs: frames > 0 ? ((now.totalDecodeTime - before.totalDecodeTime) * 1000) / frames : null,
    };
  }

  function receiveAudio(now, before) {
    const samples = now.totalSamplesReceived - before.totalSamplesReceived;
    const concealed = now.concealedSamples - before.concealedSamples;
    return {
      jitterMs: (now.jitter ?? 0) * 1000,
      concealed: samples > 0 ? concealed / samples : 0,
    };
  }

  let previous = new Map();
  window.__vtSample = async () => {
    const sample = { connected: live().length, send: [], recv: [], audio: [], rttMs: [] };
    const current = new Map();
    for (const [index, pc] of pcs.entries()) {
      if (pc.connectionState !== 'connected') continue;
      for (const stat of (await pc.getStats()).values()) {
        const key = `${index}|${stat.id}`;
        current.set(key, stat);
        const before = previous.get(key);
        if (stat.type === 'candidate-pair' && stat.nominated && stat.currentRoundTripTime != null) {
          sample.rttMs.push(stat.currentRoundTripTime * 1000);
        }
        if (!before) continue;
        const seconds = (stat.timestamp - before.timestamp) / 1000;
        if (seconds <= 0) continue;
        if (stat.type === 'outbound-rtp' && stat.kind === 'video') sample.send.push(sendVideo(stat, before, seconds));
        if (stat.type === 'inbound-rtp' && stat.kind === 'video') sample.recv.push(receiveVideo(stat, before, seconds));
        if (stat.type === 'inbound-rtp' && stat.kind === 'audio') sample.audio.push(receiveAudio(stat, before));
      }
    }
    previous = current;
    return sample;
  };
})();
