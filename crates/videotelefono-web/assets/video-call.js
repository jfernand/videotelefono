// <video-call>: a WebRTC mesh video call as a custom element.
//
// Usage:
//   <script type="module" src="video-call.js"></script>
//   <video-call room="plan/T-12" name="ana" ticket="…"
//               signaling="wss://signal.example.org/"></video-call>
//
// The call starts when the element is attached to the document and ends when
// it is removed (or the user presses Leave, which fires `vc-left`).
//
// Attributes:
//   signaling  WebSocket URL of the signaling backend. Default: wss://<this host>/ws
//   room       Room name (letters, digits, -_.:/). Default: "default"
//   name       Display name; ignored if the backend takes names from tickets.
//   ticket     Join ticket minted by the embedding application, if required.
//   labels     JSON object overriding interface texts (see DEFAULT_LABELS).
//              Also settable as the `labels` property.
//
// Properties:
//   ticketProvider  Optional async function returning a fresh ticket. It is
//                   called before every connection attempt, so the call
//                   survives signaling reconnects after the `ticket`
//                   attribute's ticket has expired. Set it before attaching
//                   the element.
//
// Events (bubble, composed; details in `event.detail`):
//   vc-joined {id, name}, vc-peer-joined {id, name}, vc-peer-left {id},
//   vc-muted {id, muted}, vc-left, vc-full {max}, vc-denied {reason},
//   vc-error {message}
//
// Muting others: when the backend allows it (VT_MUTE_OTHERS, default
// everyone), each remote camera tile has a button that mutes or unmutes
// that person's microphone for the whole call. Their own mic switches off
// or on, and every page also silences them, so a modified page can't talk
// over a mute. Anyone can unmute themselves with their mic button.
//
// Styling: the component reads only its own CSS custom properties, which
// inherit through the shadow root, so set them on `video-call` (or any
// ancestor) and map your site's design tokens onto them:
//
//   video-call {
//     --vc-bg: var(--my-page-bg);
//     --vc-accent: var(--my-brand);
//   }
//
//   --vc-bg          call background
//   --vc-surface     labels, status line, buttons
//   --vc-text        text
//   --vc-muted       status text
//   --vc-border      button borders
//   --vc-accent      active button fill (screen share on)
//   --vc-on-accent   text on --vc-accent
//   --vc-danger      Leave text and "off" borders
//   --vc-danger-bg   Leave background
//   --vc-radius      corner radius
//   --vc-font        font family
//   --vc-gap         spacing
//
// Unset properties fall back to neutral colours that follow the page's
// light/dark `color-scheme`. For anything else, style the parts:
//   grid, tile, local, remote, camera, screen, video, label, status,
//   controls, button, mic, cam, screen-share, leave, off, on, mute-other,
//   muted (on tiles of muted people)
// e.g. `video-call::part(leave) { background: crimson; color: white; }`.

const DEFAULT_LABELS = {
  mute: 'Mute',
  unmute: 'Unmute',
  stopCamera: 'Stop camera',
  startCamera: 'Start camera',
  shareScreen: 'Share screen',
  stopSharing: 'Stop sharing',
  leave: 'Leave',
  muteOther: 'Mute {name}',
  unmuteOther: 'Unmute {name}',
  peerMuted: '{name} (muted)',
  you: '{name} (you)',
  yourScreen: 'Your screen',
  peerScreen: '{name} (screen)',
  reconnecting: 'Connection lost; reconnecting…',
  full: 'The room is full ({max} participants).',
  denied: 'Could not join: {reason}',
  noCamera: 'No camera; joined with audio only.',
  noMedia: 'No camera or microphone; joined as a viewer.',
  screenFailed: 'Screen sharing failed.',
};

// Server message types that are re-emitted as DOM events with their fields.
const EVENTS = {
  'peer-joined': 'vc-peer-joined',
  'peer-left': 'vc-peer-left',
  muted: 'vc-muted',
  full: 'vc-full',
  denied: 'vc-denied',
};

const RECONNECT_DELAY_MS = 2000;
// Under API Gateway's 10-minute idle timeout for WebSockets.
const KEEPALIVE_MS = 60_000;
// A connection still not up this long after negotiating gets an ICE restart.
const STUCK_MS = 10_000;

// In a mesh every participant uploads one copy of each video per other
// participant, so as the room grows each copy gets a smaller share of the
// uplink, then a lower resolution and frame rate.
const MESH_UPLOAD_KBPS = 2500;
const MIN_STREAM_KBPS = 150;

/** Sender limits for camera video when sending to `others` participants. */
export function cameraBudget(others) {
  const kbps = Math.max(MIN_STREAM_KBPS, Math.floor(MESH_UPLOAD_KBPS / Math.max(1, others)));
  if (kbps >= 800) return { maxBitrate: kbps * 1000, scaleResolutionDownBy: 1, maxFramerate: 30 };
  if (kbps >= 450) return { maxBitrate: kbps * 1000, scaleResolutionDownBy: 1.333, maxFramerate: 30 };
  if (kbps >= 250) return { maxBitrate: kbps * 1000, scaleResolutionDownBy: 2, maxFramerate: 24 };
  return { maxBitrate: kbps * 1000, scaleResolutionDownBy: 2.666, maxFramerate: 15 };
}

/** Screen shares keep full resolution (text must stay legible) and give up frame rate. */
export function screenBudget(others) {
  const kbps = Math.max(MIN_STREAM_KBPS * 2, Math.floor(MESH_UPLOAD_KBPS / Math.max(1, others)));
  return { maxBitrate: kbps * 1000, scaleResolutionDownBy: 1, maxFramerate: others > 3 ? 5 : 15 };
}

const STYLE = `
:host {
  color-scheme: inherit;
  --_bg: var(--vc-bg, light-dark(#f4f4f5, #14161a));
  --_surface: var(--vc-surface, light-dark(#e4e4e7, #23262d));
  --_text: var(--vc-text, light-dark(#18181b, #e8e8ea));
  --_muted: var(--vc-muted, light-dark(#52525b, #a0a3ab));
  --_border: var(--vc-border, light-dark(#d4d4d8, #3a3e47));
  --_accent: var(--vc-accent, light-dark(#2f7a50, #3a8f60));
  --_on-accent: var(--vc-on-accent, #fff);
  --_danger: var(--vc-danger, light-dark(#b01e00, #f0876a));
  --_danger-bg: var(--vc-danger-bg, light-dark(#f3d9cf, #3a1d14));
  --_radius: var(--vc-radius, 6px);
  --_font: var(--vc-font, system-ui, sans-serif);
  --_gap: var(--vc-gap, 8px);
  display: flex;
  flex-direction: column;
  min-height: 240px;
  height: 100%;
  background: var(--_bg);
  color: var(--_text);
  font-family: var(--_font);
}
[hidden] { display: none !important; }
.grid {
  flex: 1;
  min-height: 0;
  display: grid;
  gap: var(--_gap);
  padding: var(--_gap);
  grid-template-columns: repeat(var(--cols, 1), 1fr);
  grid-auto-rows: 1fr;
}
.grid.focused { grid-template-columns: 1fr; }
.grid.focused .tile:not(.focus) { display: none; }
.tile {
  position: relative;
  min-height: 0;
  background: #000;
  border-radius: var(--_radius);
  overflow: hidden;
  cursor: pointer;
}
video { width: 100%; height: 100%; object-fit: contain; display: block; }
.tile.local.camera video { transform: scaleX(-1); }
.label {
  position: absolute;
  left: var(--_gap);
  bottom: var(--_gap);
  padding: 2px 8px;
  border-radius: var(--_radius);
  background: var(--_surface);
  color: var(--_text);
  font-size: 0.85em;
}
.mute-other {
  position: absolute;
  top: var(--_gap);
  right: var(--_gap);
  padding: 2px 8px;
  font-size: 0.85em;
}
.status {
  padding: 6px var(--_gap);
  text-align: center;
  color: var(--_muted);
  background: var(--_surface);
}
.controls {
  display: flex;
  justify-content: center;
  flex-wrap: wrap;
  gap: var(--_gap);
  padding: var(--_gap);
}
button {
  font: inherit;
  color: var(--_text);
  background: var(--_surface);
  border: 1px solid var(--_border);
  border-radius: var(--_radius);
  padding: 8px 14px;
  cursor: pointer;
}
button:disabled { opacity: 0.5; cursor: default; }
button.off { border-color: var(--_danger); }
button.on { background: var(--_accent); border-color: var(--_accent); color: var(--_on-accent); }
/* Danger is text on a tinted background, never a solid fill. */
button.leave {
  background: var(--_danger-bg);
  color: var(--_danger);
  border-color: color-mix(in srgb, var(--_danger) 40%, var(--_danger-bg));
}
button.leave:hover:not(:disabled) { border-color: var(--_danger); }
`;

const TEMPLATE = `
<style>${STYLE}</style>
<div class="grid" part="grid"></div>
<div class="status" part="status" role="status" hidden></div>
<nav class="controls" part="controls">
  <button type="button" class="mic" part="button mic"></button>
  <button type="button" class="cam" part="button cam"></button>
  <button type="button" class="screen" part="button screen-share"></button>
  <button type="button" class="leave" part="button leave"></button>
</nav>
`;

function format(template, values) {
  return template.replace(/\{(\w+)\}/g, (_, key) => values[key] ?? '');
}

export class VideoCall extends HTMLElement {
  /** Optional `async () => string`; see the header comment. */
  ticketProvider = null;
  #labels = { ...DEFAULT_LABELS };
  #ui = null;
  #session = null;

  constructor() {
    super();
    this.attachShadow({ mode: 'open' });
  }

  static get observedAttributes() {
    return ['labels'];
  }

  attributeChangedCallback(name, _old, value) {
    if (name === 'labels' && value) {
      try {
        this.labels = JSON.parse(value);
      } catch {
        console.warn('<video-call>: labels attribute is not valid JSON');
      }
    }
  }

  /** Interface texts; unknown keys are ignored, missing keys keep defaults. */
  get labels() {
    return { ...this.#labels };
  }

  set labels(value) {
    this.#labels = { ...DEFAULT_LABELS, ...(value || {}) };
    this.#session?.refreshLabels();
    this.#session?.updateButtons();
  }

  connectedCallback() {
    if (!this.#ui) {
      this.shadowRoot.innerHTML = TEMPLATE;
      const $ = (selector) => this.shadowRoot.querySelector(selector);
      this.#ui = {
        grid: $('.grid'),
        status: $('.status'),
        mic: $('.mic'),
        cam: $('.cam'),
        screen: $('.screen'),
        leave: $('.leave'),
      };
      this.#ui.mic.onclick = () => this.#session?.toggle('audio');
      this.#ui.cam.onclick = () => this.#session?.toggle('video');
      this.#ui.screen.onclick = () => this.#session?.toggleScreen();
      this.#ui.leave.onclick = () => this.leave();
    }
    if (!this.#session) {
      this.#session = new Session(this, this.#ui, () => this.#labels);
      this.#session.start();
    }
  }

  disconnectedCallback() {
    this.#session?.end();
    this.#session = null;
  }

  /** Ends the call and fires `vc-left`. The element stays in the page. */
  leave() {
    if (!this.#session) return;
    this.#session.end();
    this.#session = null;
    this.emit('vc-left');
  }

  emit(type, detail = {}) {
    this.dispatchEvent(new CustomEvent(type, { detail, bubbles: true, composed: true }));
  }
}

class Session {
  constructor(host, ui, labels) {
    this.host = host;
    this.ui = ui;
    this.labels = labels;
    this.ended = false;
    this.ws = null;
    this.reconnectTimer = null;
    this.keepaliveTimer = null;
    this.myId = null;
    this.pending = []; // messages that arrived before our welcome
    this.pickingScreen = false;
    this.myName = '';
    this.iceServers = [];
    this.cameraStream = null;
    this.screenStream = null;
    this.peers = new Map();
    this.canMuteOthers = false; // the backend lets us mute other people
    this.mutedPeers = new Set(); // other people whose mic is muted
    this.status = null; // {key, values} so it can be re-rendered on label change
  }

  // --- lifecycle -------------------------------------------------------------

  async start() {
    this.ui.grid.replaceChildren();
    this.setStatus(null);
    this.updateButtons();
    await this.startLocalMedia();
    if (!this.ended) this.connect();
  }

  end() {
    if (this.ended) return;
    this.ended = true;
    clearTimeout(this.reconnectTimer);
    clearInterval(this.keepaliveTimer);
    if (this.ws) this.ws.close();
    for (const id of [...this.peers.keys()]) this.removePeer(id);
    this.stopScreen({ notify: false });
    this.stopTracks(this.cameraStream);
    this.cameraStream = null;
    this.ui.grid.replaceChildren();
    this.updateButtons();
  }

  stopTracks(stream) {
    if (stream) for (const track of stream.getTracks()) track.stop();
  }

  async startLocalMedia() {
    const audio = { echoCancellation: true, noiseSuppression: true, autoGainControl: true };
    let stream = null;
    try {
      stream = await navigator.mediaDevices.getUserMedia({ video: true, audio });
    } catch {
      try {
        stream = await navigator.mediaDevices.getUserMedia({ audio });
        this.setStatus('noCamera');
      } catch {
        this.setStatus('noMedia');
      }
    }
    if (this.ended) {
      this.stopTracks(stream);
      return;
    }
    this.cameraStream = stream;
    if (stream) this.addTile('local-camera', stream, 'you', ['local', 'camera']);
    this.updateButtons();
  }

  // --- signaling -------------------------------------------------------------

  signalingUrl() {
    const attr = this.host.getAttribute('signaling');
    if (attr) return attr;
    const scheme = location.protocol === 'https:' ? 'wss' : 'ws';
    return `${scheme}://${location.host}/ws`;
  }

  /** A ticket for this (re)connection: tickets are short-lived. */
  async ticket() {
    const provider = this.host.ticketProvider;
    if (typeof provider !== 'function') return this.host.getAttribute('ticket');
    try {
      return await provider();
    } catch (err) {
      this.host.emit('vc-error', { message: `ticketProvider: ${err}` });
      return null;
    }
  }

  async connect() {
    const ticket = await this.ticket();
    if (this.ended) return;
    const ws = new WebSocket(this.signalingUrl());
    this.ws = ws;
    this.pending = [];
    ws.onopen = () => this.sendJoin(ws, ticket);
    ws.onmessage = (event) => this.onFrame(event.data);
    ws.onclose = () => this.onClosed(ws);
  }

  sendJoin(ws, ticket) {
    const join = {
      type: 'join',
      room: this.host.getAttribute('room') || 'default',
      name: this.host.getAttribute('name') || '',
    };
    if (ticket) join.ticket = ticket;
    ws.send(JSON.stringify(join));
    clearInterval(this.keepaliveTimer);
    this.keepaliveTimer = setInterval(() => {
      if (ws.readyState === WebSocket.OPEN) ws.send('{"type":"ping"}');
    }, KEEPALIVE_MS);
  }

  onFrame(data) {
    let msg;
    try {
      msg = JSON.parse(data);
    } catch {
      return;
    }
    // Another peer's join or first signal can overtake our own welcome;
    // hold those until we know our id and ICE servers.
    const needsWelcome = ['peer-joined', 'peer-left', 'signal'].includes(msg.type);
    if (needsWelcome && this.myId === null) {
      this.pending.push(msg);
      return;
    }
    this.onServerMessage(msg);
    if (msg.type === 'welcome') {
      for (const held of this.pending.splice(0)) this.onServerMessage(held);
    }
  }

  onClosed(ws) {
    if (this.ws !== ws) return;
    clearInterval(this.keepaliveTimer);
    // Peer ids are only valid within one signaling session.
    for (const id of [...this.peers.keys()]) this.removePeer(id);
    this.myId = null;
    if (this.ended) return;
    this.setStatus('reconnecting');
    this.reconnectTimer = setTimeout(() => this.connect(), RECONNECT_DELAY_MS);
  }

  onServerMessage(msg) {
    const handlers = {
      welcome: () => this.onWelcome(msg),
      'peer-joined': () => this.expectPeer(msg.id, msg.name),
      'peer-left': () => this.removePeer(msg.id),
      muted: () => this.onMuted(msg.id, !!msg.muted),
      signal: () => this.queueSignal(msg),
      full: () => this.endWith('full', { max: msg.max }),
      denied: () => this.endWith('denied', { reason: msg.reason }),
    };
    if (!Object.hasOwn(handlers, msg.type)) return;
    handlers[msg.type]();
    const { type, ...detail } = msg;
    if (EVENTS[type]) this.host.emit(EVENTS[type], detail);
  }

  onWelcome(msg) {
    this.myId = msg.id;
    this.myName = msg.name;
    this.canMuteOthers = !!msg.muteOthers;
    this.mutedPeers = new Set(msg.muted || []);
    // A new session starts unmuted on the backend: say so if we are not.
    if (!this.micOn()) this.sendMute(msg.id, true);
    this.iceServers = msg.iceServers || [];
    if (this.status?.key === 'reconnecting') this.setStatus(null);
    this.refreshLabels();
    this.host.emit('vc-joined', { id: msg.id, name: msg.name });
    // The newcomer makes every offer; members answer (see addPeer).
    for (const peer of msg.peers) this.addPeer(peer.id, peer.name, { offering: true });
  }

  /** Someone joined: they will send us an offer. */
  expectPeer(id, name) {
    const peer = this.peers.get(id);
    if (peer) peer.name = name;
    else this.addPeer(id, name, { offering: false });
  }

  /** One signal at a time per peer; handling each is async. */
  queueSignal(msg) {
    // An offer may overtake the news that its sender joined.
    if (!this.peers.has(msg.from) && msg.data?.description?.type === 'offer') {
      this.addPeer(msg.from, '', { offering: false });
    }
    const peer = this.peers.get(msg.from);
    if (!peer) return;
    peer.queue = peer.queue
      .then(() => this.onSignal(peer, msg.data || {}))
      .catch((err) => this.host.emit('vc-error', { message: String(err) }));
  }

  endWith(key, values) {
    this.end();
    this.setStatus(key, values);
  }

  sendMute(id, muted) {
    if (this.ws && this.ws.readyState === WebSocket.OPEN) {
      this.ws.send(JSON.stringify({ type: 'mute', id, muted }));
    }
  }

  /** Someone's microphone was muted or unmuted for the room. */
  onMuted(id, muted) {
    if (id === this.myId) {
      for (const track of this.cameraStream?.getAudioTracks() || []) track.enabled = !muted;
      this.updateButtons();
      return;
    }
    if (muted) this.mutedPeers.add(id);
    else this.mutedPeers.delete(id);
    for (const tile of this.peerTiles(id)) this.renderLabel(tile);
  }

  peerTiles(id) {
    return [...this.ui.grid.querySelectorAll(`[data-peer="${CSS.escape(id)}"]`)];
  }

  sendSignal(to, data) {
    if (this.ws && this.ws.readyState === WebSocket.OPEN) {
      this.ws.send(JSON.stringify({ type: 'signal', to, data }));
    }
  }

  // --- peer connections (WebRTC "perfect negotiation") ------------------------
  //
  // When someone joins, only they make offers: if both sides offered at
  // once, the polite side would roll its offer back, and Chrome then never
  // gathers ICE candidates for that connection, which stays "new" forever.
  // So members add their media only once the newcomer's offer has arrived.
  // Later renegotiation (screen share) can still collide; perfect
  // negotiation resolves that, and by then ICE is already running.

  addPeer(id, name, { offering }) {
    if (this.peers.has(id) || this.ended) return;
    const pc = new RTCPeerConnection({ iceServers: this.iceServers });
    const peer = {
      id,
      name,
      pc,
      polite: this.myId > id, // the side with the larger id yields on glare
      makingOffer: false,
      ignoreOffer: false,
      queue: Promise.resolve(),
      screenId: null, // which of the peer's streams is its screen share
      screenSenders: [],
      sending: false, // our media is attached to this connection
      watchdog: null,
    };
    this.peers.set(id, peer);
    this.wirePeer(peer);
    if (offering) this.attachMedia(peer, { receiveAnyway: true });
  }

  /**
   * Adds our camera (and screen) to a connection. With nothing to send, an
   * offering side still asks to receive, or no offer would ever be made.
   */
  attachMedia(peer, { receiveAnyway }) {
    peer.sending = true;
    const tracks = this.cameraStream?.getTracks() ?? [];
    for (const track of tracks) peer.pc.addTrack(track, this.cameraStream);
    if (receiveAnyway) {
      for (const kind of ['audio', 'video']) {
        if (!tracks.some((track) => track.kind === kind)) {
          peer.pc.addTransceiver(kind, { direction: 'recvonly' });
        }
      }
    }
    if (this.screenStream) this.sendScreenTo(peer);
    this.applyBudgets();
  }

  /** Re-divides the uplink among all connections after the room changed. */
  applyBudgets() {
    const others = this.peers.size;
    for (const peer of this.peers.values()) {
      for (const sender of peer.pc.getSenders()) {
        if (sender.track?.kind !== 'video') continue;
        const isScreen = peer.screenSenders.includes(sender);
        this.limitSender(sender, isScreen ? screenBudget(others) : cameraBudget(others));
      }
    }
  }

  limitSender(sender, budget) {
    const params = sender.getParameters();
    if (!params.encodings?.length) return; // not negotiated yet; applied again later
    params.encodings = params.encodings.map((encoding) => ({ ...encoding, ...budget }));
    sender.setParameters(params).catch(() => {}); // e.g. mid-negotiation; next change retries
  }

  /** Restarts ICE on a connection that negotiated but never came up. */
  checkStuck(peer) {
    const { pc } = peer;
    if (pc.connectionState === 'connected' || pc.signalingState === 'closed') {
      clearInterval(peer.watchdog);
      return;
    }
    // One side restarts, so the two restarts cannot collide.
    if (!peer.polite && pc.signalingState === 'stable' && pc.remoteDescription) pc.restartIce();
  }

  wirePeer(peer) {
    const { pc, id } = peer;
    pc.onnegotiationneeded = () => this.offer(peer);
    peer.watchdog = setInterval(() => this.checkStuck(peer), STUCK_MS);
    pc.onicecandidate = ({ candidate }) => this.sendSignal(id, { candidate });
    pc.onconnectionstatechange = () => {
      if (pc.connectionState === 'failed') pc.restartIce();
      if (pc.connectionState === 'connected') this.applyBudgets();
    };
    pc.ontrack = ({ streams }) => {
      const stream = streams[0];
      if (!stream) return;
      this.showRemoteStream(peer, stream);
      stream.onremovetrack = () => {
        if (stream.getTracks().length === 0) this.removeTile(this.remoteTileId(peer, stream.id));
      };
    };
  }

  async offer(peer) {
    try {
      peer.makingOffer = true;
      await peer.pc.setLocalDescription();
      this.sendSignal(peer.id, { description: peer.pc.localDescription });
    } catch (err) {
      this.host.emit('vc-error', { message: String(err) });
    } finally {
      peer.makingOffer = false;
    }
  }

  async onSignal(peer, { description, candidate, screen }) {
    const pc = peer.pc;
    if (description) {
      const collision =
        description.type === 'offer' && (peer.makingOffer || pc.signalingState !== 'stable');
      peer.ignoreOffer = !peer.polite && collision;
      if (peer.ignoreOffer) return;
      await pc.setRemoteDescription(description);
      if (description.type === 'offer') {
        // Adding tracks now reuses the offer's transceivers: no new offer.
        if (!peer.sending) this.attachMedia(peer, { receiveAnyway: false });
        await pc.setLocalDescription();
        this.sendSignal(peer.id, { description: pc.localDescription });
      }
    } else if (candidate !== undefined) {
      try {
        await pc.addIceCandidate(candidate);
      } catch (err) {
        if (!peer.ignoreOffer) throw err;
      }
    } else if (screen !== undefined) {
      const previous = peer.screenId;
      peer.screenId = screen;
      if (previous && previous !== screen) this.removeTile(this.remoteTileId(peer, previous));
      if (screen) this.markScreenTile(peer, screen);
    }
  }

  removePeer(id) {
    const peer = this.peers.get(id);
    if (!peer) return;
    clearInterval(peer.watchdog);
    peer.pc.close();
    this.peers.delete(id);
    this.mutedPeers.delete(id);
    this.applyBudgets();
    for (const tile of this.peerTiles(id)) this.removeTile(tile.id);
  }

  // --- local controls --------------------------------------------------------

  toggle(kind) {
    const tracks =
      kind === 'audio' ? this.cameraStream?.getAudioTracks() : this.cameraStream?.getVideoTracks();
    for (const track of tracks || []) track.enabled = !track.enabled;
    if (kind === 'audio' && this.myId) this.sendMute(this.myId, !this.micOn());
    this.updateButtons();
  }

  micOn() {
    return (this.cameraStream?.getAudioTracks() || []).some((track) => track.enabled);
  }

  async toggleScreen() {
    if (this.screenStream) {
      this.stopScreen({ notify: true });
      return;
    }
    if (this.pickingScreen) return; // the browser's picker is already open
    this.pickingScreen = true;
    let stream;
    try {
      stream = await navigator.mediaDevices.getDisplayMedia({ video: true });
    } catch (err) {
      if (err.name !== 'NotAllowedError') this.setStatus('screenFailed');
      return;
    } finally {
      this.pickingScreen = false;
    }
    if (this.ended) {
      this.stopTracks(stream);
      return;
    }
    this.screenStream = stream;
    // Fires when sharing is stopped from the browser's own UI.
    stream.getVideoTracks()[0]?.addEventListener('ended', () => this.stopScreen({ notify: true }));
    this.addTile('local-screen', stream, 'yourScreen', ['local', 'screen']);
    // Members not yet answered get the screen along with their camera.
    for (const peer of this.peers.values()) if (peer.sending) this.sendScreenTo(peer);
    this.applyBudgets();
    this.updateButtons();
  }

  sendScreenTo(peer) {
    this.sendSignal(peer.id, { screen: this.screenStream.id });
    peer.screenSenders = this.screenStream
      .getTracks()
      .map((track) => peer.pc.addTrack(track, this.screenStream));
  }

  stopScreen({ notify }) {
    if (!this.screenStream) return;
    this.stopTracks(this.screenStream);
    this.screenStream = null;
    for (const peer of this.peers.values()) {
      for (const sender of peer.screenSenders) {
        if (peer.pc.signalingState !== 'closed') peer.pc.removeTrack(sender);
      }
      peer.screenSenders = [];
      if (notify) this.sendSignal(peer.id, { screen: null });
    }
    this.removeTile('local-screen');
    this.updateButtons();
  }

  updateButtons() {
    const t = this.labels();
    const { mic, cam, screen, leave } = this.ui;
    const audio = this.cameraStream?.getAudioTracks() || [];
    const video = this.cameraStream?.getVideoTracks() || [];
    const micOn = audio.some((track) => track.enabled);
    const camOn = video.some((track) => track.enabled);
    const live = !this.ended;

    mic.disabled = !live || audio.length === 0;
    cam.disabled = !live || video.length === 0;
    screen.disabled = !live || !navigator.mediaDevices?.getDisplayMedia;
    leave.disabled = !live;

    mic.textContent = micOn || mic.disabled ? t.mute : t.unmute;
    cam.textContent = camOn || cam.disabled ? t.stopCamera : t.startCamera;
    screen.textContent = this.screenStream ? t.stopSharing : t.shareScreen;
    leave.textContent = t.leave;

    setState(mic, !micOn && !mic.disabled ? 'off' : null, 'mic');
    setState(cam, !camOn && !cam.disabled ? 'off' : null, 'cam');
    setState(screen, this.screenStream ? 'on' : null, 'screen-share');
  }

  // --- tiles -----------------------------------------------------------------

  remoteTileId(peer, streamId) {
    return `remote-${peer.id}-${streamId}`;
  }

  findTile(id) {
    return [...this.ui.grid.children].find((tile) => tile.id === id);
  }

  showRemoteStream(peer, stream) {
    const id = this.remoteTileId(peer, stream.id);
    if (this.findTile(id)) return;
    const isScreen = stream.id === peer.screenId;
    const tile = this.addTile(id, stream, isScreen ? 'peerScreen' : null, [
      'remote',
      isScreen ? 'screen' : 'camera',
    ]);
    tile.dataset.peer = peer.id;
    tile.dataset.name = peer.name;
    const muteOther = document.createElement('button');
    muteOther.type = 'button';
    muteOther.className = 'mute-other';
    muteOther.setAttribute('part', 'button mute-other');
    muteOther.addEventListener('click', (event) => {
      event.stopPropagation(); // not a click on the tile (focus)
      this.sendMute(peer.id, !this.mutedPeers.has(peer.id));
    });
    tile.append(muteOther);
    this.renderLabel(tile);
  }

  markScreenTile(peer, streamId) {
    const tile = this.findTile(this.remoteTileId(peer, streamId));
    if (!tile) return;
    tile.dataset.labelKey = 'peerScreen';
    tile.classList.replace('camera', 'screen');
    tile.setAttribute('part', tile.className);
    this.renderLabel(tile);
  }

  addTile(id, stream, labelKey, classes) {
    const tile = document.createElement('div');
    tile.id = id;
    tile.className = ['tile', ...classes].join(' ');
    tile.setAttribute('part', tile.className);
    if (labelKey) tile.dataset.labelKey = labelKey;

    const video = document.createElement('video');
    video.autoplay = true;
    video.playsInline = true;
    video.muted = classes.includes('local'); // never play our own audio
    video.srcObject = stream;
    video.setAttribute('part', 'video');

    const label = document.createElement('div');
    label.className = 'label';
    label.setAttribute('part', 'label');

    tile.append(video, label);
    tile.addEventListener('click', () => {
      const focus = !tile.classList.contains('focus');
      for (const other of this.ui.grid.children) other.classList.remove('focus');
      tile.classList.toggle('focus', focus);
      this.ui.grid.classList.toggle('focused', focus);
    });
    this.ui.grid.append(tile);
    this.renderLabel(tile);
    this.layout();
    return tile;
  }

  renderLabel(tile) {
    const t = this.labels();
    const camera = tile.classList.contains('camera');
    const muted = camera && this.mutedPeers.has(tile.dataset.peer);
    const key = muted ? 'peerMuted' : tile.dataset.labelKey;
    const name = tile.dataset.name ?? this.myName ?? '';
    const text = key ? format(t[key] ?? '', { name: name || this.host.getAttribute('name') || '' }) : name;
    tile.querySelector('.label').textContent = text;

    const button = tile.querySelector('.mute-other');
    if (!button) return;
    // Every page silences a muted person, whatever their own page does.
    tile.querySelector('video').muted = muted;
    tile.classList.toggle('muted', muted);
    tile.setAttribute('part', tile.className.replace('focus', '').trim());
    button.hidden = !camera || !this.canMuteOthers;
    button.textContent = format(muted ? t.unmuteOther : t.muteOther, { name });
  }

  refreshLabels() {
    for (const tile of this.ui.grid.children) this.renderLabel(tile);
    if (this.status) this.setStatus(this.status.key, this.status.values);
  }

  removeTile(id) {
    const tile = this.findTile(id);
    if (!tile) return;
    if (tile.classList.contains('focus')) this.ui.grid.classList.remove('focused');
    tile.remove();
    this.layout();
  }

  layout() {
    const count = this.ui.grid.children.length;
    this.ui.grid.style.setProperty('--cols', Math.max(1, Math.ceil(Math.sqrt(count))));
  }

  // --- status line -----------------------------------------------------------

  setStatus(key, values = {}) {
    this.status = key ? { key, values } : null;
    this.ui.status.hidden = !key;
    this.ui.status.textContent = key ? format(this.labels()[key] ?? key, values) : '';
  }
}

function setState(button, state, base) {
  button.classList.toggle('off', state === 'off');
  button.classList.toggle('on', state === 'on');
  button.setAttribute('part', ['button', base, state].filter(Boolean).join(' '));
}

if (!customElements.get('video-call')) customElements.define('video-call', VideoCall);
