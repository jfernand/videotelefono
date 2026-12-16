# videotelefono-server

WebSocket signaling for videotelefono on axum (`router()`), and the
`videotelefono` binary: a standalone HTTPS server for small private video
calls with video, audio and screen sharing.

```sh
cargo install videotelefono-server
videotelefono            # https://localhost:8443, self-signed certificate
```

Configuration is through `VT_*` environment variables: `VT_TICKET_SECRET`,
`VT_STUN_URLS`, `VT_TURN_URLS`/`VT_TURN_SECRET`, `VT_MAX_PEERS`, and
`VT_TLS=off` to serve plain HTTP behind a reverse proxy.
Use `default-features = false` to depend on the library without the binary's
TLS dependencies.
