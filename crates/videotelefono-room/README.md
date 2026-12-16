# videotelefono-room

Room membership and signaling logic for videotelefono WebRTC video calls,
independent of any web framework. Feed it the text frames of your WebSocket
connections; it returns the messages to send and to whom.

```rust
use videotelefono_room::{Config, MemoryStore, Signaling};

let signaling = Signaling::new(MemoryStore::default(), Config::default());
for out in signaling.handle_text("peer-1", r#"{"type":"join","room":"r","name":"Ana"}"#).await? {
    // send out.msg.to_json() to connection out.to
}
```

Features:

- `memory` (default): rooms in process memory, for one long-running server.
- `dynamodb`: rooms in a DynamoDB table, for stateless handlers.
- `ticket`: HMAC-signed join tickets (`ticket::mint` for your application,
  `ticket::TicketAuthorizer` for signaling).
- `turn`: time-limited TURN credentials (coturn shared-secret scheme).
- `env`: build a `Config` from `VT_*` environment variables.
