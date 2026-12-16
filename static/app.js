'use strict';

// LAN-only for now: with no ICE servers, peers connect over host candidates.
// To work across NATs later, add STUN/TURN entries here.
const RTC_CONFIG = { iceServers: [] };
const RECONNECT_DELAY_MS = 2000;

const $ = (id) => document.getElementById(id);
const grid = $('grid');

let ws = null;
let myId = null;
let myName = '';
let leaving = false;
let cameraStream = null; // local camera + microphone, may be null (watch-only)
let screenStream = null; // local screen share, when active
const peers = new Map(); // id -> { id, name, pc, polite, makingOffer, ignoreOffer, queue, screenId, senders }

// --- lobby -------------------------------------------------------------------

$('name').value = localStorage.getItem('name') || '';

$('join-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  myName = $('name').value.trim() || 'Guest';
  localStorage.setItem('name', myName);
  $('lobby').hidden = true;
  $('call').hidden = false;
  await startLocalMedia();
  connect();
});

async function startLocalMedia() {
  const audio = { echoCancellation: true, noiseSuppression: true, autoGainControl: true };
  try {
    cameraStream = await navigator.mediaDevices.getUserMedia({ video: true, audio });
  } catch (err) {
    try {
      cameraStream = await navigator.mediaDevices.getUserMedia({ audio });
      setStatus(`No camera (${err.name}); joining with audio only.`);
    } catch (err2) {
      cameraStream = null;
      setStatus(`No camera or microphone (${err2.name}); joining as a viewer.`);
    }
  }
  if (cameraStream) {
    addTile('local-camera', cameraStream, `${myName} (you)`, ['local', 'camera']);
  }
  $('mic').disabled = !cameraStream || cameraStream.getAudioTracks().length === 0;
  $('cam').disabled = !cameraStream || cameraStream.getVideoTracks().length === 0;
}

// --- signaling ---------------------------------------------------------------

function connect() {
  ws = new WebSocket(`wss://${location.host}/ws`);
  ws.onopen = () => ws.send(JSON.stringify({ type: 'join', name: myName }));
  ws.onmessage = (event) => onServerMessage(JSON.parse(event.data));
  ws.onclose = () => {
    // Peer ids are only valid for one signaling session, so start over.
    for (const id of [...peers.keys()]) removePeer(id);
    myId = null;
    if (leaving) return;
    setStatus('Connection to the server lost; reconnecting…');
    setTimeout(connect, RECONNECT_DELAY_MS);
  };
}

function onServerMessage(msg) {
  switch (msg.type) {
    case 'welcome':
      myId = msg.id;
      if (!leaving) clearReconnectStatus();
      for (const peer of msg.peers) addPeer(peer.id, peer.name);
      break;
    case 'peer-joined':
      addPeer(msg.id, msg.name);
      break;
    case 'peer-left':
      removePeer(msg.id);
      break;
    case 'signal': {
      const peer = peers.get(msg.from);
      if (!peer) break;
      // Handle one signal at a time per peer; the steps below are async.
      peer.queue = peer.queue
        .then(() => onSignal(peer, msg.data))
        .catch((err) => console.error(`signal from ${peer.name}:`, err));
      break;
    }
    case 'full':
      leaving = true;
      // Don't keep the camera and microphone on for a call we can't join.
      if (cameraStream) for (const track of cameraStream.getTracks()) track.stop();
      removeTile('local-camera');
      for (const button of document.querySelectorAll('#controls button:not(#leave)')) {
        button.disabled = true;
      }
      setStatus(`The room is full (${msg.max} participants). Reload to try again.`);
      break;
  }
}

function sendSignal(to, data) {
  if (ws && ws.readyState === WebSocket.OPEN) {
    ws.send(JSON.stringify({ type: 'signal', to, data }));
  }
}

// --- peer connections (WebRTC "perfect negotiation") -------------------------

function addPeer(id, name) {
  if (peers.has(id)) return;
  const pc = new RTCPeerConnection(RTC_CONFIG);
  const peer = {
    id, name, pc,
    polite: myId > id, // the later joiner yields when both sides offer at once
    makingOffer: false,
    ignoreOffer: false,
    queue: Promise.resolve(),
    screenId: null, // id of the remote stream that is this peer's screen share
    screenSenders: [],
  };
  peers.set(id, peer);

  pc.onnegotiationneeded = async () => {
    try {
      peer.makingOffer = true;
      await pc.setLocalDescription();
      sendSignal(id, { description: pc.localDescription });
    } catch (err) {
      console.error(`offer to ${name}:`, err);
    } finally {
      peer.makingOffer = false;
    }
  };
  pc.onicecandidate = ({ candidate }) => sendSignal(id, { candidate });
  pc.onconnectionstatechange = () => {
    if (pc.connectionState === 'failed') pc.restartIce();
  };
  pc.ontrack = ({ track, streams }) => {
    const stream = streams[0];
    if (!stream) return;
    showRemoteStream(peer, stream);
    stream.onremovetrack = () => {
      if (stream.getTracks().length === 0) removeTile(remoteTileId(peer, stream.id));
    };
  };

  if (cameraStream) {
    for (const track of cameraStream.getTracks()) pc.addTrack(track, cameraStream);
  }
  if (screenStream) sendScreenTo(peer);
}

async function onSignal(peer, { description, candidate, screen }) {
  const pc = peer.pc;
  if (description) {
    const collision = description.type === 'offer'
      && (peer.makingOffer || pc.signalingState !== 'stable');
    peer.ignoreOffer = !peer.polite && collision;
    if (peer.ignoreOffer) return;
    await pc.setRemoteDescription(description); // rolls back our own offer if needed
    if (description.type === 'offer') {
      await pc.setLocalDescription();
      sendSignal(peer.id, { description: pc.localDescription });
    }
  } else if (candidate) {
    try {
      await pc.addIceCandidate(candidate);
    } catch (err) {
      if (!peer.ignoreOffer) throw err;
    }
  } else if (screen !== undefined) {
    // The peer tells us which of its streams is a screen share (or null).
    const previous = peer.screenId;
    peer.screenId = screen;
    if (previous && previous !== screen) removeTile(remoteTileId(peer, previous));
    if (screen) relabelTile(remoteTileId(peer, screen), `${peer.name} (screen)`, true);
  }
}

function removePeer(id) {
  const peer = peers.get(id);
  if (!peer) return;
  peer.pc.close();
  peers.delete(id);
  for (const tile of [...grid.querySelectorAll(`[data-peer="${id}"]`)]) removeTile(tile.id);
}

// --- screen sharing ----------------------------------------------------------

async function startScreenShare() {
  try {
    screenStream = await navigator.mediaDevices.getDisplayMedia({ video: true });
  } catch (err) {
    if (err.name !== 'NotAllowedError') setStatus(`Screen share failed (${err.name}).`);
    return;
  }
  // Fires when sharing is stopped from the browser's own UI.
  screenStream.getVideoTracks()[0].addEventListener('ended', stopScreenShare);
  addTile('local-screen', screenStream, 'Your screen', ['local', 'screen']);
  for (const peer of peers.values()) sendScreenTo(peer);
  updateButtons();
}

function sendScreenTo(peer) {
  sendSignal(peer.id, { screen: screenStream.id });
  peer.screenSenders = screenStream.getTracks()
    .map((track) => peer.pc.addTrack(track, screenStream));
}

function stopScreenShare() {
  if (!screenStream) return;
  for (const track of screenStream.getTracks()) track.stop();
  screenStream = null;
  for (const peer of peers.values()) {
    for (const sender of peer.screenSenders) peer.pc.removeTrack(sender);
    peer.screenSenders = [];
    sendSignal(peer.id, { screen: null });
  }
  removeTile('local-screen');
  updateButtons();
}

// --- tiles -------------------------------------------------------------------

const remoteTileId = (peer, streamId) => `remote-${peer.id}-${streamId}`;

function showRemoteStream(peer, stream) {
  const id = remoteTileId(peer, stream.id);
  if ($(id)) return;
  const isScreen = stream.id === peer.screenId;
  const tile = addTile(id, stream, isScreen ? `${peer.name} (screen)` : peer.name,
    [isScreen ? 'screen' : 'camera']);
  tile.dataset.peer = peer.id;
}

function addTile(id, stream, label, classes) {
  const tile = document.createElement('div');
  tile.id = id;
  tile.className = ['tile', ...classes].join(' ');

  const video = document.createElement('video');
  video.autoplay = true;
  video.playsInline = true;
  video.muted = classes.includes('local'); // never play our own audio back
  video.srcObject = stream;

  const caption = document.createElement('div');
  caption.className = 'label';
  caption.textContent = label;

  tile.append(video, caption);
  tile.addEventListener('click', () => {
    const focus = !tile.classList.contains('focus');
    for (const other of grid.children) other.classList.remove('focus');
    tile.classList.toggle('focus', focus);
    grid.classList.toggle('focused', focus);
  });
  grid.append(tile);
  layout();
  return tile;
}

function relabelTile(id, label, isScreen) {
  const tile = $(id);
  if (!tile) return;
  tile.querySelector('.label').textContent = label;
  tile.classList.toggle('screen', isScreen);
  tile.classList.toggle('camera', !isScreen);
}

function removeTile(id) {
  const tile = $(id);
  if (!tile) return;
  if (tile.classList.contains('focus')) grid.classList.remove('focused');
  tile.remove();
  layout();
}

function layout() {
  const count = grid.children.length;
  grid.style.setProperty('--cols', Math.max(1, Math.ceil(Math.sqrt(count))));
}

// --- controls ----------------------------------------------------------------

$('mic').addEventListener('click', () => toggleTracks(cameraStream.getAudioTracks()));
$('cam').addEventListener('click', () => toggleTracks(cameraStream.getVideoTracks()));
$('screen').addEventListener('click', () => (screenStream ? stopScreenShare() : startScreenShare()));
$('leave').addEventListener('click', () => {
  leaving = true;
  stopScreenShare();
  if (cameraStream) for (const track of cameraStream.getTracks()) track.stop();
  if (ws) ws.close();
  location.reload();
});

function toggleTracks(tracks) {
  for (const track of tracks) track.enabled = !track.enabled;
  updateButtons();
}

function updateButtons() {
  const micOn = cameraStream?.getAudioTracks().some((t) => t.enabled);
  const camOn = cameraStream?.getVideoTracks().some((t) => t.enabled);
  $('mic').textContent = micOn ? 'Mute' : 'Unmute';
  $('mic').classList.toggle('off', !micOn && !$('mic').disabled);
  $('cam').textContent = camOn ? 'Stop camera' : 'Start camera';
  $('cam').classList.toggle('off', !camOn && !$('cam').disabled);
  $('screen').textContent = screenStream ? 'Stop sharing' : 'Share screen';
  $('screen').classList.toggle('on', Boolean(screenStream));
}

// --- status line -------------------------------------------------------------

let statusIsReconnect = false;

function setStatus(text) {
  statusIsReconnect = text.includes('reconnecting');
  $('status').textContent = text;
  $('status').hidden = false;
}

function clearReconnectStatus() {
  if (statusIsReconnect) $('status').hidden = true;
}
