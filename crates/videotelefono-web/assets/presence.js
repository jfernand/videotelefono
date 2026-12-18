// Presence: who is online in a space, live, over videotelefono signaling.
// No UI and no dependencies; draw the list yourself.
//
// Usage:
//   import { Presence } from './presence.js';
//   const presence = new Presence({
//     signaling: 'wss://signal.example.org/',
//     space: 'operar',
//     where: location.pathname,
//     ticketProvider: async () => (await fetch('/presence/ticket')).text(),
//   });
//   presence.addEventListener('change', (e) => render(e.detail.members));
//
// Options:
//   signaling       WebSocket URL of the signaling backend. Default: wss://<this host>/ws
//   space           Presence space (letters, digits, -_.:/). Default: "default"
//   where           Where this connection is, e.g. the page path. Optional.
//   name            Display name; ignored if the backend takes names from tickets.
//   ticket          Join ticket for room "presence:<space>", if required.
//   ticketProvider  Optional async function returning a fresh ticket, called
//                   before every connection attempt. Use it for anything
//                   that stays open longer than a ticket lasts.
//   graceMs         How long someone who disappears stays in the list, so
//                   moving between pages does not flicker them off and on.
//                   Default 5000.
//
// Members: [{name, connections, where: [...]}], sorted by name, including
// this connection's own person. `where` lists the distinct non-empty places
// of their connections.
//
// Events (on the Presence object, details in `event.detail`):
//   change {members}     the list changed
//   status {connected}   the connection opened (and was admitted) or dropped
//   denied {reason}      the backend refused (bad ticket, full space); no retry
//   error {message}      ticketProvider failed; it retries
//   ring {id, from, room}
//                        someone is ringing you (in every tab of yours);
//                        answer with answer(id, accept)
//   ring-update {id, from, to, room, status}
//                        what happened to a ring you made or received:
//                          ringing      your ring started (to every tab of yours)
//                          accepted, declined, cancelled, timeout
//                                       it ended (to every tab of both people;
//                                       drop the popup)
//                          unavailable  they are not online       \
//                          busy         you are already ringing    | to the tab
//                          too-soon     wait a few seconds         | that asked;
//                          invalid      yourself, or a bad room    | id is ""
//                          ended        it had already ended      /
//                        An incoming ring that hears nothing more for its
//                        whole ringing time ends with a local `timeout`.
//
// Methods: setWhere(place), ring(name, {room}), answer(id, accept),
// cancel(id), close(). Property: members.
//
// A ring rings for 40 s; the tab that rang cancels it with `timeout` then.
// One ring per caller at a time, and at most one every 5 s.

const KEEPALIVE_MS = 60_000;
const RECONNECT_MIN_MS = 2000;
const RECONNECT_MAX_MS = 30_000;
const RING_MS = 40_000;

export class Presence extends EventTarget {
  #options;
  #where;
  #ws = null;
  #closed = false;
  #connected = false;
  #delay = RECONNECT_MIN_MS;
  #reconnectTimer = null;
  #keepaliveTimer = null;
  /** The backend's latest list, by name. */
  #live = new Map();
  /** People who left the backend's list recently: name → {member, timer}. */
  #held = new Map();
  #members = [];
  /** The ring this tab asked for and is waiting on: {to, id, timer}. */
  #outgoing = null;
  /** Rings to us: id → {from, timer}. */
  #incoming = new Map();

  constructor(options = {}) {
    super();
    this.#options = { space: 'default', graceMs: 5000, ...options };
    this.#where = this.#options.where || '';
    this.#connect();
  }

  /** The current list; see the header comment. */
  get members() {
    return this.#members.map((m) => ({ ...m, where: [...m.where] }));
  }

  /** Whether the connection is open and admitted. */
  get connected() {
    return this.#connected;
  }

  /** Moves this connection, e.g. after client-side navigation. */
  setWhere(place) {
    this.#where = place || '';
    if (this.#connected) this.#send({ type: 'where', where: this.#where });
  }

  /** Rings person `name`, optionally inviting them to call room `room`. */
  ring(name, { room } = {}) {
    const msg = { type: 'ring', to: name };
    if (room) msg.room = room;
    this.#outgoing = { to: name, id: null, timer: null };
    this.#send(msg);
  }

  /** Accepts or declines incoming ring `id`. */
  answer(id, accept) {
    const ring = this.#incoming.get(id);
    if (ring) this.#send({ type: 'answer', id, from: ring.from, accept: !!accept });
  }

  /** Withdraws a ring you made. */
  cancel(id, { timeout = false } = {}) {
    this.#send({ type: 'cancel', id, timeout });
  }

  /** Disconnects for good. */
  close() {
    if (this.#closed) return;
    this.#closed = true;
    clearTimeout(this.#reconnectTimer);
    clearInterval(this.#keepaliveTimer);
    for (const { timer } of [...this.#held.values(), ...this.#incoming.values()]) {
      clearTimeout(timer);
    }
    this.#held.clear();
    this.#incoming.clear();
    clearTimeout(this.#outgoing?.timer);
    this.#outgoing = null;
    this.#ws?.close();
    this.#setConnected(false);
  }

  #emit(type, detail) {
    this.dispatchEvent(new CustomEvent(type, { detail }));
  }

  #url() {
    if (this.#options.signaling) return this.#options.signaling;
    const scheme = location.protocol === 'https:' ? 'wss' : 'ws';
    return `${scheme}://${location.host}/ws`;
  }

  async #ticket() {
    const provider = this.#options.ticketProvider;
    if (typeof provider !== 'function') return this.#options.ticket || null;
    try {
      return await provider();
    } catch (err) {
      this.#emit('error', { message: `ticketProvider: ${err}` });
      return undefined;
    }
  }

  async #connect() {
    const ticket = await this.#ticket();
    if (this.#closed) return;
    if (ticket === undefined) return this.#retry();
    const ws = new WebSocket(this.#url());
    this.#ws = ws;
    ws.onopen = () => {
      const present = {
        type: 'present',
        space: this.#options.space,
        where: this.#where,
        name: this.#options.name || '',
      };
      if (ticket) present.ticket = ticket;
      this.#send(present);
      clearInterval(this.#keepaliveTimer);
      this.#keepaliveTimer = setInterval(() => this.#send({ type: 'ping' }), KEEPALIVE_MS);
    };
    ws.onmessage = (event) => this.#onFrame(event.data);
    ws.onclose = () => {
      if (this.#ws !== ws) return;
      clearInterval(this.#keepaliveTimer);
      this.#setConnected(false);
      this.#retry();
    };
  }

  #retry() {
    if (this.#closed) return;
    this.#reconnectTimer = setTimeout(() => this.#connect(), this.#delay);
    this.#delay = Math.min(this.#delay * 2, RECONNECT_MAX_MS);
  }

  #send(msg) {
    if (this.#ws?.readyState === WebSocket.OPEN) this.#ws.send(JSON.stringify(msg));
  }

  #setConnected(connected) {
    if (this.#connected === connected) return;
    this.#connected = connected;
    this.#emit('status', { connected });
  }

  #onFrame(data) {
    let msg;
    try {
      msg = JSON.parse(data);
    } catch {
      return;
    }
    if (msg.type === 'presence' && Array.isArray(msg.members)) {
      this.#delay = RECONNECT_MIN_MS;
      this.#setConnected(true);
      this.#update(msg.members);
    } else if (msg.type === 'ring') {
      this.#onRing(msg);
    } else if (msg.type === 'ring-update') {
      this.#onRingUpdate(msg);
    } else if (msg.type === 'denied' || msg.type === 'full') {
      const reason = msg.type === 'full' ? `full (${msg.max})` : msg.reason;
      this.close();
      this.#emit('denied', { reason });
    }
  }

  #onRing({ id, from, room, ttlMs }) {
    if (this.#incoming.has(id)) return;
    // If the caller's timeout never arrives, stop ringing anyway.
    const timer = setTimeout(() => {
      if (!this.#incoming.delete(id)) return;
      this.#emit('ring-update', { id, from, to: '', room, status: 'timeout' });
    }, (ttlMs || 40_000) + 2000);
    this.#incoming.set(id, { from, timer });
    this.#emit('ring', { id, from, room });
  }

  #onRingUpdate(msg) {
    const { id, from, to, room, status } = msg;
    const mine = this.#outgoing;
    if (status === 'ringing') {
      // Every tab of the caller hears this; the one that asked keeps time.
      if (mine && mine.to === to && mine.id === null) {
        mine.id = id;
        mine.timer = setTimeout(() => this.cancel(id, { timeout: true }), RING_MS);
      }
    } else {
      const incoming = this.#incoming.get(id);
      if (incoming) {
        clearTimeout(incoming.timer);
        this.#incoming.delete(id);
      }
      if (mine && (mine.id === id || (mine.id === null && id === '' && mine.to === to))) {
        clearTimeout(mine.timer);
        this.#outgoing = null;
      }
    }
    this.#emit('ring-update', { id, from, to, room, status });
  }

  #update(members) {
    const next = new Map(members.map((m) => [m.name, m]));
    for (const [name, member] of this.#live) {
      if (!next.has(name) && !this.#held.has(name)) this.#hold(name, member);
    }
    for (const name of next.keys()) {
      const held = this.#held.get(name);
      if (held) {
        clearTimeout(held.timer);
        this.#held.delete(name);
      }
    }
    this.#live = next;
    this.#publish();
  }

  #hold(name, member) {
    const timer = setTimeout(() => {
      this.#held.delete(name);
      this.#publish();
    }, this.#options.graceMs);
    this.#held.set(name, { member, timer });
  }

  #publish() {
    const all = [...this.#live.values(), ...[...this.#held.values()].map((h) => h.member)];
    all.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
    const members = all.map((m) => ({
      name: m.name,
      connections: m.connections,
      where: [...(m.where || [])],
    }));
    if (JSON.stringify(members) === JSON.stringify(this.#members)) return;
    this.#members = members;
    this.#emit('change', { members: this.members });
  }
}
