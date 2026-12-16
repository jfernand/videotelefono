# videotelefono-protocol

The JSON signaling messages exchanged between the `<video-call>` browser
component and a [videotelefono](https://crates.io/crates/videotelefono-room)
signaling backend: joining a room (optionally with a ticket), relaying WebRTC
descriptions and ICE candidates, and membership notifications.

Most users want `videotelefono-room` instead, which re-exports this crate.
