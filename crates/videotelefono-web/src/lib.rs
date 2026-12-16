//! Browser side of videotelefono, as static assets compiled into the crate.
//!
//! [`VIDEO_CALL_JS`] is the `<video-call>` custom element: a self-contained
//! ES module with no dependencies and no build step. Serve it from any web
//! framework with content type [`JS_CONTENT_TYPE`] and load it with
//! `<script type="module">`. Its attributes, events, CSS custom properties
//! and parts are documented at the top of the file.
//!
//! [`INDEX_HTML`] is a minimal standalone page (name + room lobby) around
//! the component; it expects the module at `video-call.js` next to it and
//! signaling at `/ws` on the same host.
//!
//! With feature `axum`, [`router`] and [`component_router`] serve them.

#![forbid(unsafe_code)]

/// The `<video-call>` ES module.
pub const VIDEO_CALL_JS: &str = include_str!("../assets/video-call.js");

/// A standalone page that loads `video-call.js` from the same directory.
pub const INDEX_HTML: &str = include_str!("../assets/index.html");

pub const JS_CONTENT_TYPE: &str = "text/javascript; charset=utf-8";
pub const HTML_CONTENT_TYPE: &str = "text/html; charset=utf-8";

#[cfg(feature = "axum")]
mod axum_routes {
    use axum::{Router, http::header, routing::get};

    use super::*;

    /// Serves only `/video-call.js`, for embedding the component.
    pub fn component_router() -> Router {
        Router::new().route(
            "/video-call.js",
            get(|| async { ([(header::CONTENT_TYPE, JS_CONTENT_TYPE)], VIDEO_CALL_JS) }),
        )
    }

    /// Serves the standalone page at `/` and the component at
    /// `/video-call.js`.
    pub fn router() -> Router {
        component_router().route(
            "/",
            get(|| async { ([(header::CONTENT_TYPE, HTML_CONTENT_TYPE)], INDEX_HTML) }),
        )
    }
}

#[cfg(feature = "axum")]
pub use axum_routes::{component_router, router};
