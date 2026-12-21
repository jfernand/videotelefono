# videotelefono

Small private video calls in the browser: video, audio with echo
cancellation, and screen sharing, for small rooms (8 people by default,
set with `VT_MAX_PEERS`). Browsers
connect to each other directly over WebRTC (a full mesh); the backend only
relays the connection-setup messages ("signaling") and never sees media.

## Crates

| Crate | What it is |
|---|---|
| [`videotelefono-protocol`](crates/videotelefono-protocol) | The JSON signaling messages |
| [`videotelefono-room`](crates/videotelefono-room) | Framework-agnostic room logic; storage in memory or DynamoDB; join tickets; TURN credentials |
| [`videotelefono-web`](crates/videotelefono-web) | The `<video-call>` web component (one JS file, no build step) and a standalone page |
| [`videotelefono-server`](crates/videotelefono-server) | axum WebSocket signaling, and the `videotelefono` standalone server binary |
| [`videotelefono-lambda`](crates/videotelefono-lambda) | AWS Lambda signaling behind an API Gateway WebSocket API, rooms in DynamoDB |

## Running the standalone server

```sh
cargo run -p videotelefono-server --release
```

Open `https://localhost:8443` (or the LAN address it prints) and accept the
self-signed certificate once. Browsers only allow camera and microphone on
secure origins, so plain HTTP works only on `localhost` or behind a
TLS-terminating proxy (`VT_TLS=off`).

## Embedding in another application

1. Serve `videotelefono_web::VIDEO_CALL_JS` as a JavaScript module.
2. Run signaling: mount `videotelefono_server::router` (axum), deploy
   `videotelefono-lambda`, or call `videotelefono_room::Signaling` from your own
   WebSocket handler.
3. When an authenticated user opens a call, mint a ticket with
   `videotelefono_room::ticket::mint(secret, room, username, ttl)` and render
   ```html
   <script type="module" src="/assets/video-call.js"></script>
   <video-call room="plan/T-12" ticket="…" signaling="wss://call.example.org/"
               labels='{"mute":"Silenciar","leave":"Salir"}'></video-call>
   ```
   with the signaling backend configured with the same `VT_TICKET_SECRET`.

   Tickets should be short-lived, so for calls that must survive a signaling
   reconnect set `call.ticketProvider = async () => (await fetch('/ticket')).text()`
   before attaching the element; it is asked for a fresh ticket on every
   connection attempt. A ticket admits whoever holds it until it expires.

### Styling

The component has neutral defaults that follow the page's light/dark
`color-scheme`. To match a site, map its design tokens onto the component's
`--vc-*` custom properties in the site's own stylesheet:

```css
video-call {
  --vc-bg: var(--bg);
  --vc-surface: var(--bg-sunken);
  --vc-text: var(--text);
  --vc-muted: var(--text-muted);
  --vc-border: var(--border);
  --vc-accent: var(--brand);
  --vc-on-accent: var(--on-brand);
  --vc-danger: var(--danger);
  --vc-danger-bg: var(--danger-bg);
  --vc-radius: var(--radius-md);
  --vc-font: var(--font-body);
}
```

Anything else can be restyled through `::part()`, e.g.
`video-call::part(leave) { … }`. The full list of properties and parts is
in the header of
[`video-call.js`](crates/videotelefono-web/assets/video-call.js).

## Presence

The same signalling also tells a site who is online, without a call.
[`presence.js`](crates/videotelefono-web/assets/presence.js) (served as
`videotelefono_web::PRESENCE_JS`) is a UI-less module:

```js
import { Presence } from '/presence.js';
const presence = new Presence({
  signaling: 'wss://signal.example.org/', space: 'operar', where: location.pathname,
  ticketProvider: async () => (await fetch('/presence/ticket')).text(),
});
presence.addEventListener('change', (e) => render(e.detail.members));
// members: [{name, connections, where: ["/plan/T-12", …]}]
```

Tickets for presence are minted for room `presence:<space>`; call joins to
`presence:` rooms are refused, so the two kinds of ticket can't be swapped.
A person stays listed while any of their connections is open, plus a short
grace period (`graceMs`, default 5 s) so page loads don't flicker.

People in a space can ring each other: `presence.ring('bea', {room: 'sala'})`
pops up in all of Bea's tabs (event `ring`); `presence.answer(id, true)` or
`presence.cancel(id)` end it, and every tab of both people gets the outcome
(`ring-update`). A ring rings for 40 s; one per caller at a time, at most one
every 5 s. The caller's name always comes from their presence ticket.

## Configuration (server and Lambda binaries)

| Variable | Meaning |
|---|---|
| `VT_MAX_PEERS` | Room capacity (default 8) |
| `VT_PRESENCE_MAX` | Connections per presence space (default 256) |
| `VT_MUTE_OTHERS` | Who may mute and unmute other people in a call: `everyone` (default) or `nobody` |
| `VT_TICKET_SECRET` | Require join tickets signed with this secret (at least 16 bytes). Unset: anyone may join |
| `VT_STUN_URLS` | Comma-separated `stun:` URLs |
| `VT_TURN_URLS`, `VT_TURN_SECRET`, `VT_TURN_TTL_SECS` | TURN relay with coturn-style shared-secret credentials; requires `VT_TICKET_SECRET` |
| `VT_DYNAMODB_TABLE` | Rooms table (Lambda: required; server: feature `dynamodb`) |
| `VT_CALLBACK_URL` | Lambda only: API Gateway management endpoint, needed with custom domains |
| `VT_TLS=off` | Server only: plain HTTP behind a reverse proxy |

On a single LAN no STUN or TURN is needed. Across the internet, STUN lets
most peers connect directly; TURN relays media for the rest (mobile
carriers, strict firewalls). Relayed media stays end-to-end encrypted.

A variable that is set but blank is an error, so a deployment that fails to
fill in a secret does not silently run without authentication.

## Testing

```sh
cargo test --workspace --all-features          # unit, model and WebSocket tests
CARGO_BUILD_BUILD_DIR=target/mutants-build cargo mutants -j 1   # mutation testing
cd fuzz && cargo +nightly fuzz run signaling    # also: client_msg, names, ticket
```

The signaling state machine is checked against a small reference model
(`crates/videotelefono-room/tests/model`) by a property test and by the
`signaling` fuzz target. The DynamoDB store needs a database:

```sh
docker run --rm -p 8000:8000 amazon/dynamodb-local
VT_TEST_DYNAMODB_ENDPOINT=http://localhost:8000 \
    cargo test -p videotelefono-room --features dynamodb --test dynamodb -- --ignored
```

Those tests force each race (a join overtaken by a leave or another join, a
leave or ping overtaken by a leave) with an SDK interceptor that runs the
other operation just before the first commit is sent. With DynamoDB Local
running, the store can be mutation-tested too:

```sh
VT_TEST_DYNAMODB_ENDPOINT=http://localhost:8000 CARGO_BUILD_BUILD_DIR=target/mutants-build \
    cargo mutants -j 1 --test-package videotelefono-room \
    -f crates/videotelefono-room/src/dynamodb.rs -- -- --include-ignored
```

(`.cargo/mutants.toml` excludes that file by default; drop the exclusion
for this run.)

## Limits

- Mesh: each participant uploads one stream per other participant. The
  component splits a 2.5 Mbps uplink across them, so quality steps down as
  the room grows: full 480p up to 4 people, 360p at 5–6, 240p at 7–12, then
  180p at 15 fps. Screen shares keep full resolution and drop frame rate.
  The room cap (`VT_MAX_PEERS`) decides where that stops.
- With the DynamoDB store, a member that stops pinging loses its seat after
  5 minutes (`DynamoStore::with_ttl`); the component pings every minute.
- API Gateway closes WebSockets after 2 hours; the component reconnects
  automatically, which briefly drops and re-establishes the call.

## Licence

Dual-licensed under MIT or Apache-2.0, at your option.
