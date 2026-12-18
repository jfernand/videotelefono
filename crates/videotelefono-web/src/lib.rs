//! Browser side of videotelefono, as static assets compiled into the crate.
//!
//! [`VIDEO_CALL_JS`] is the `<video-call>` custom element: a self-contained
//! ES module with no dependencies and no build step. Serve it from any web
//! framework with content type [`JS_CONTENT_TYPE`] and load it with
//! `<script type="module">`. Its attributes, events, CSS custom properties
//! and parts are documented at the top of the file.
//!
//! [`PRESENCE_JS`] is a UI-less ES module reporting who is online in a
//! presence space, live; its options and events are documented at the top
//! of the file.
//!
//! [`INDEX_HTML`] is a minimal standalone page (name + room lobby) around
//! the component; it expects the module at `video-call.js` next to it and
//! signaling at `/ws` on the same host.
//!
//! With feature `axum`, [`router`] and [`component_router`] serve them.

#![forbid(unsafe_code)]

/// The `<video-call>` ES module.
pub const VIDEO_CALL_JS: &str = include_str!("../assets/video-call.js");

/// The `Presence` ES module.
pub const PRESENCE_JS: &str = include_str!("../assets/presence.js");

/// A standalone page that loads `video-call.js` from the same directory.
pub const INDEX_HTML: &str = include_str!("../assets/index.html");

pub const JS_CONTENT_TYPE: &str = "text/javascript; charset=utf-8";
pub const HTML_CONTENT_TYPE: &str = "text/html; charset=utf-8";

#[cfg(feature = "axum")]
mod axum_routes {
    use axum::{Router, http::header, routing::get};

    use super::*;

    /// Serves only the modules, `/video-call.js` and `/presence.js`, for
    /// embedding.
    pub fn component_router() -> Router {
        Router::new()
            .route(
                "/video-call.js",
                get(|| async { ([(header::CONTENT_TYPE, JS_CONTENT_TYPE)], VIDEO_CALL_JS) }),
            )
            .route(
                "/presence.js",
                get(|| async { ([(header::CONTENT_TYPE, JS_CONTENT_TYPE)], PRESENCE_JS) }),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assets_are_the_component_and_a_page_that_loads_it() {
        assert!(VIDEO_CALL_JS.contains("customElements.define('video-call'"));
        assert!(PRESENCE_JS.contains("export class Presence extends EventTarget"));
        assert!(INDEX_HTML.contains(r#"<script type="module" src="video-call.js">"#));
    }

    #[cfg(feature = "axum")]
    mod routes {
        use axum::{
            Router,
            body::{Body, to_bytes},
            http::{Request, StatusCode, header::CONTENT_TYPE},
        };
        use tower::ServiceExt;

        use crate::*;

        async fn get(app: Router, path: &str) -> (StatusCode, String, String) {
            let request = Request::get(path).body(Body::empty()).unwrap();
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let kind = response
                .headers()
                .get(CONTENT_TYPE)
                .map(|v| v.to_str().unwrap().to_owned());
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            (
                status,
                kind.unwrap_or_default(),
                String::from_utf8(body.to_vec()).unwrap(),
            )
        }

        #[tokio::test]
        async fn full_router_serves_page_and_component() {
            let (status, kind, body) = get(router(), "/").await;
            assert_eq!((status, kind.as_str()), (StatusCode::OK, HTML_CONTENT_TYPE));
            assert_eq!(body, INDEX_HTML);
            let (status, kind, body) = get(router(), "/video-call.js").await;
            assert_eq!((status, kind.as_str()), (StatusCode::OK, JS_CONTENT_TYPE));
            assert_eq!(body, VIDEO_CALL_JS);
        }

        #[tokio::test]
        async fn component_router_serves_only_the_modules() {
            assert_eq!(
                get(component_router(), "/video-call.js").await.2,
                VIDEO_CALL_JS
            );
            let (status, kind, body) = get(component_router(), "/presence.js").await;
            assert_eq!((status, kind.as_str()), (StatusCode::OK, JS_CONTENT_TYPE));
            assert_eq!(body, PRESENCE_JS);
            assert_eq!(get(component_router(), "/").await.0, StatusCode::NOT_FOUND);
        }
    }
}
