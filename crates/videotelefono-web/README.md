# videotelefono-web

The `<video-call>` web component for videotelefono WebRTC video calls, as a
string constant you can serve from any Rust web framework: a single ES module
with no dependencies and no build step. Also a minimal standalone page.

```html
<script type="module" src="/video-call.js"></script>
<video-call room="plan/T-12" ticket="…" signaling="wss://call.example.org/"></video-call>
```

It reads only its own `--vc-*` custom properties (with neutral light/dark
defaults), so each site maps its own design tokens onto them, e.g.
`video-call { --vc-accent: var(--brand); }`, and can restyle further with
`::part()`. Attributes, events, properties and parts are listed at the top of
`assets/video-call.js`. Feature `axum` adds ready-made routers.

`PRESENCE_JS` is a second module, with no UI, that reports who is online in a
presence space; its options and events are at the top of `assets/presence.js`.
