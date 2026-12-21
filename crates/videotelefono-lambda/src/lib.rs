//! videotelefono signaling as an AWS Lambda function behind an API Gateway
//! WebSocket API.
//!
//! API Gateway holds the browsers' WebSocket connections and invokes the
//! function for `$connect`, `$disconnect` and every message (`$default`
//! route); room membership lives in DynamoDB ([`DynamoStore`]), and
//! messages are delivered through the API Gateway management API
//! (`execute-api:ManageConnections`). Peer ids are API Gateway connection
//! ids.
//!
//! The bundled `videotelefono-lambda` binary configures everything from the
//! environment: `VT_DYNAMODB_TABLE` (required), optionally `VT_CALLBACK_URL`
//! (the management endpoint, needed with custom domains, e.g.
//! `https://abc123.execute-api.eu-west-1.amazonaws.com/prod`), plus the
//! variables of `videotelefono_room::env` (tickets, STUN/TURN, capacity).
//!
//! To embed it in your own binary, for instance to read the ticket secret
//! from a secret store instead of the environment, call [`run_with`] with a
//! lookup that supplies those variables:
//!
//! ```no_run
//! # async fn f(secret: String) -> Result<(), lambda_runtime::Error> {
//! videotelefono_lambda::run_with(move |name| match name {
//!     "VT_TICKET_SECRET" => Some(secret.clone()),
//!     _ => std::env::var(name).ok(),
//! })
//! .await
//! # }
//! ```
//!
//! [`DynamoStore`]: videotelefono_room::DynamoStore

#![forbid(unsafe_code)]

use std::collections::VecDeque;

use aws_lambda_events::apigw::{ApiGatewayProxyResponse, ApiGatewayWebsocketProxyRequest};
pub use videotelefono_room as room;
use videotelefono_room::{Outgoing, RoomStore, Signaling, StoreError};

pub use aws_lambda_events;

mod gateway;
pub use gateway::{Connections, Gateway, Posted};

/// Runs the Lambda function until the runtime stops it, reading every
/// `VT_*` setting through `lookup` (the bundled binary passes
/// `std::env::var`). Fails at startup on a missing or invalid setting.
pub async fn run_with(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<(), lambda_runtime::Error> {
    use std::sync::Arc;

    use lambda_runtime::{Error, LambdaEvent, service_fn};
    use videotelefono_room::{DynamoStore, aws_sdk_dynamodb, env};

    let config = env::config_from(&lookup)?.config;
    let table = lookup("VT_DYNAMODB_TABLE").ok_or("VT_DYNAMODB_TABLE must name the rooms table")?;
    let sdk = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
    let store = DynamoStore::new(aws_sdk_dynamodb::Client::new(&sdk), table);
    let gateway = Gateway::new(sdk).with_callback_url(lookup("VT_CALLBACK_URL"));
    let handler = Arc::new(WebSocketHandler::new(
        Signaling::new(store, config),
        gateway,
    ));

    lambda_runtime::run(service_fn(
        move |event: LambdaEvent<ApiGatewayWebsocketProxyRequest>| {
            let handler = handler.clone();
            async move { handler.handle(event.payload).await.map_err(Error::from) }
        },
    ))
    .await
}

/// Handles API Gateway WebSocket events.
pub struct WebSocketHandler<S, C = Gateway> {
    signaling: Signaling<S>,
    connections: C,
}

fn response(status: i64) -> ApiGatewayProxyResponse {
    let mut response = ApiGatewayProxyResponse::default();
    response.status_code = status;
    response
}

impl<S: RoomStore, C: Connections> WebSocketHandler<S, C> {
    pub fn new(signaling: Signaling<S>, connections: C) -> Self {
        Self {
            signaling,
            connections,
        }
    }

    pub fn signaling(&self) -> &Signaling<S> {
        &self.signaling
    }

    pub async fn handle(
        &self,
        event: ApiGatewayWebsocketProxyRequest,
    ) -> Result<ApiGatewayProxyResponse, StoreError> {
        let ctx = &event.request_context;
        let Some(connection) = ctx.connection_id.as_deref() else {
            return Ok(response(400));
        };
        // `$connect` carries no body, so it falls through and sends nothing.
        let outgoing = match ctx.route_key.as_deref() {
            Some("$disconnect") => self.signaling.disconnect(connection).await?,
            _ => match event.body.as_deref() {
                Some(text) => self.signaling.handle_text(connection, text).await?,
                None => Vec::new(),
            },
        };
        if !outgoing.is_empty() {
            let endpoint = gateway::endpoint_of(ctx.domain_name.as_deref(), ctx.stage.as_deref());
            self.deliver(endpoint.as_deref(), outgoing).await?;
        }
        Ok(response(200))
    }

    /// Posts each message. A connection that turns out to be gone is
    /// removed from its room, and the resulting notices are delivered too.
    async fn deliver(
        &self,
        endpoint: Option<&str>,
        outgoing: Vec<Outgoing>,
    ) -> Result<(), StoreError> {
        let mut queue = VecDeque::from(outgoing);
        while let Some(out) = queue.pop_front() {
            let text = out.msg.to_json();
            match self.connections.post(endpoint, &out.to, text).await {
                Ok(Posted::Delivered) if out.closes_connection() => {
                    self.connections.close(endpoint, &out.to).await?;
                }
                Ok(Posted::Delivered) => {}
                Ok(Posted::Gone) => queue.extend(self.signaling.disconnect(&out.to).await?),
                // One undeliverable message must not starve the others.
                Err(err) => eprintln!("videotelefono: posting to {}: {err}", out.to),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use aws_lambda_events::apigw::ApiGatewayWebsocketProxyRequestContext;
    use videotelefono_room::{Config, MemoryStore, protocol::ServerMsg};

    use super::*;

    /// Records posts and closes; connections listed in `gone` have vanished.
    #[derive(Default)]
    struct Fake {
        gone: Vec<&'static str>,
        log: Mutex<Vec<String>>,
    }

    impl Connections for Fake {
        async fn post(
            &self,
            endpoint: Option<&str>,
            connection: &str,
            text: String,
        ) -> Result<Posted, StoreError> {
            assert_eq!(endpoint, Some("https://example.test/prod"));
            if self.gone.contains(&connection) {
                return Ok(Posted::Gone);
            }
            let kind = match ServerMsg::from_json(&text).unwrap() {
                ServerMsg::Welcome { peers, .. } => format!("welcome({})", peers.len()),
                ServerMsg::PeerJoined { id, .. } => format!("joined({id})"),
                ServerMsg::PeerLeft { id } => format!("left({id})"),
                ServerMsg::Signal { from, .. } => format!("signal({from})"),
                ServerMsg::Full { .. } => "full".to_owned(),
                ServerMsg::Denied { .. } => "denied".to_owned(),
                ServerMsg::Presence { members } => {
                    let names: Vec<_> = members.iter().map(|m| m.name.as_str()).collect();
                    format!("presence({})", names.join(","))
                }
                ServerMsg::Muted { id, muted } => format!("muted({id},{muted})"),
                ServerMsg::Ring { from, .. } => format!("ring({from})"),
                ServerMsg::RingUpdate { status, .. } => format!("ring-update({status:?})"),
            };
            self.log
                .lock()
                .unwrap()
                .push(format!("{connection}<-{kind}"));
            Ok(Posted::Delivered)
        }

        async fn close(&self, _endpoint: Option<&str>, connection: &str) -> Result<(), StoreError> {
            self.log
                .lock()
                .unwrap()
                .push(format!("{connection} closed"));
            Ok(())
        }
    }

    fn handler(gone: Vec<&'static str>) -> WebSocketHandler<MemoryStore, Fake> {
        let config = Config {
            max_peers: 2,
            ..Config::default()
        };
        let fake = Fake {
            gone,
            ..Fake::default()
        };
        WebSocketHandler::new(Signaling::new(MemoryStore::default(), config), fake)
    }

    fn event(
        route: &str,
        connection: Option<&str>,
        body: Option<&str>,
    ) -> ApiGatewayWebsocketProxyRequest {
        let mut ctx = ApiGatewayWebsocketProxyRequestContext::default();
        ctx.route_key = Some(route.to_owned());
        ctx.connection_id = connection.map(str::to_owned);
        ctx.domain_name = Some("example.test".to_owned());
        ctx.stage = Some("prod".to_owned());
        let mut event = ApiGatewayWebsocketProxyRequest::default();
        event.request_context = ctx;
        event.body = body.map(str::to_owned);
        event
    }

    async fn send(h: &WebSocketHandler<MemoryStore, Fake>, route: &str, conn: &str, body: &str) {
        let body = (!body.is_empty()).then_some(body);
        let response = h.handle(event(route, Some(conn), body)).await.unwrap();
        assert_eq!(response.status_code, 200);
    }

    fn log(h: &WebSocketHandler<MemoryStore, Fake>) -> Vec<String> {
        std::mem::take(&mut *h.connections.log.lock().unwrap())
    }

    const JOIN: &str = r#"{"type":"join","room":"r","name":"n"}"#;

    #[tokio::test]
    async fn routes_connect_messages_and_disconnect() {
        let h = handler(vec![]);
        send(&h, "$connect", "a", "").await;
        assert!(log(&h).is_empty(), "connecting alone sends nothing");

        send(&h, "$default", "a", JOIN).await;
        send(&h, "$default", "b", JOIN).await;
        assert_eq!(log(&h), ["a<-welcome(0)", "b<-welcome(1)", "a<-joined(b)"]);

        send(
            &h,
            "$default",
            "a",
            r#"{"type":"signal","to":"b","data":1}"#,
        )
        .await;
        send(&h, "$default", "a", "").await;
        send(&h, "$default", "a", "garbage").await;
        assert_eq!(log(&h), ["b<-signal(a)"]);

        send(&h, "$disconnect", "a", "").await;
        assert_eq!(log(&h), ["b<-left(a)"]);
    }

    #[tokio::test]
    async fn refusals_close_the_connection() {
        let h = handler(vec![]);
        send(&h, "$default", "a", JOIN).await;
        send(&h, "$default", "b", JOIN).await;
        log(&h);
        send(&h, "$default", "c", JOIN).await;
        assert_eq!(log(&h), ["c<-full", "c closed"]);
    }

    #[tokio::test]
    async fn a_vanished_member_is_removed_and_the_room_told() {
        let h = handler(vec!["a"]);
        send(&h, "$default", "a", JOIN).await;
        // The welcome could not be delivered, so "a" no longer holds a seat.
        assert!(log(&h).is_empty());
        assert_eq!(h.signaling().store().room_of("a").await.unwrap(), None);

        let h = handler(vec!["b"]);
        send(&h, "$default", "a", JOIN).await;
        send(&h, "$default", "b", JOIN).await;
        assert_eq!(log(&h), ["a<-welcome(0)", "a<-joined(b)", "a<-left(b)"]);
    }

    #[tokio::test]
    async fn presence_updates_reach_everyone_and_vanished_connections_leave() {
        let h = handler(vec!["gone"]);
        let present = |name: &str| {
            format!(r#"{{"type":"present","space":"s","name":"{name}","where":"/p"}}"#)
        };
        send(&h, "$default", "a", &present("ana")).await;
        send(&h, "$default", "b", &present("bea")).await;
        let mut got = log(&h);
        got.sort();
        assert_eq!(
            got,
            [
                "a<-presence(ana)",
                "a<-presence(ana,bea)",
                "b<-presence(ana,bea)"
            ]
        );

        // "gone" cannot be reached: it is removed, and the others are sent
        // the corrected list after the one that included it.
        send(&h, "$default", "gone", &present("cy")).await;
        let got = log(&h);
        assert_eq!(
            &got[got.len() - 2..],
            ["a<-presence(ana,bea)", "b<-presence(ana,bea)"]
        );
        assert_eq!(got.len(), 4);
        assert_eq!(h.signaling().store().room_of("gone").await.unwrap(), None);

        send(&h, "$disconnect", "a", "").await;
        assert_eq!(log(&h), ["b<-presence(bea)"]);
    }

    #[tokio::test]
    async fn events_without_a_connection_id_are_rejected() {
        let h = handler(vec![]);
        let response = h.handle(event("$default", None, Some(JOIN))).await.unwrap();
        assert_eq!(response.status_code, 400);
        assert!(log(&h).is_empty());
    }
}
