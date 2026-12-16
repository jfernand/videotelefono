# videotelefono

Small private video calls in the browser: video, audio with echo
cancellation, and screen sharing, for up to 5 people per room. Browsers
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

## Configuration (server and Lambda binaries)

| Variable | Meaning |
|---|---|
| `VT_MAX_PEERS` | Room capacity (default 5) |
| `VT_TICKET_SECRET` | Require join tickets signed with this secret |
| `VT_STUN_URLS` | Comma-separated `stun:` URLs |
| `VT_TURN_URLS`, `VT_TURN_SECRET`, `VT_TURN_TTL_SECS` | TURN relay with coturn-style shared-secret credentials |
| `VT_DYNAMODB_TABLE` | Rooms table (Lambda: required; server: feature `dynamodb`) |
| `VT_CALLBACK_URL` | Lambda only: API Gateway management endpoint, needed with custom domains |
| `VT_TLS=off` | Server only: plain HTTP behind a reverse proxy |

On a single LAN no STUN or TURN is needed. Across the internet, STUN lets
most peers connect directly; TURN relays media for the rest (mobile
carriers, strict firewalls). Relayed media stays end-to-end encrypted.

## Limits

- Mesh: each participant uploads one stream per other participant, so 5 is
  the practical ceiling.
- API Gateway closes WebSockets after 2 hours; the component reconnects
  automatically, which briefly drops and re-establishes the call.

## Licence

Dual-licensed under MIT or Apache-2.0, at your option.
