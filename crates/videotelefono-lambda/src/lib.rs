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
//! [`DynamoStore`]: videotelefono_room::DynamoStore

#![forbid(unsafe_code)]

use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
};

use aws_config::SdkConfig;
use aws_lambda_events::apigw::{ApiGatewayProxyResponse, ApiGatewayWebsocketProxyRequest};
use aws_sdk_apigatewaymanagement::{
    Client, operation::post_to_connection::PostToConnectionError, primitives::Blob,
};
pub use videotelefono_room as room;
use videotelefono_room::{Outgoing, RoomStore, Signaling, StoreError};

pub use aws_lambda_events;

/// Handles API Gateway WebSocket events.
pub struct WebSocketHandler<S> {
    signaling: Signaling<S>,
    sdk: SdkConfig,
    callback_url: Option<String>,
    clients: Mutex<HashMap<String, Client>>,
}

fn response(status: i64) -> ApiGatewayProxyResponse {
    let mut response = ApiGatewayProxyResponse::default();
    response.status_code = status;
    response
}

impl<S: RoomStore> WebSocketHandler<S> {
    pub fn new(signaling: Signaling<S>, sdk: SdkConfig) -> Self {
        Self {
            signaling,
            sdk,
            callback_url: None,
            clients: Mutex::default(),
        }
    }

    /// Management API endpoint to post to. By default it is derived from
    /// each event's domain and stage, which is only right when clients
    /// connect to the `execute-api` hostname.
    pub fn with_callback_url(mut self, url: Option<String>) -> Self {
        self.callback_url = url.filter(|u| !u.is_empty());
        self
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
        let outgoing = match ctx.route_key.as_deref() {
            Some("$connect") => return Ok(response(200)),
            Some("$disconnect") => self.signaling.disconnect(connection).await?,
            _ => match event.body.as_deref() {
                Some(text) => self.signaling.handle_text(connection, text).await?,
                None => Vec::new(),
            },
        };
        if !outgoing.is_empty() {
            let client = self.client(ctx.domain_name.as_deref(), ctx.stage.as_deref())?;
            self.deliver(&client, outgoing).await?;
        }
        Ok(response(200))
    }

    fn client(&self, domain: Option<&str>, stage: Option<&str>) -> Result<Client, StoreError> {
        let endpoint = match (&self.callback_url, domain, stage) {
            (Some(url), _, _) => url.clone(),
            (None, Some(domain), Some(stage)) => format!("https://{domain}/{stage}"),
            _ => {
                return Err(StoreError::new(
                    "event has no domain/stage; set VT_CALLBACK_URL",
                ));
            }
        };
        let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        Ok(clients
            .entry(endpoint.clone())
            .or_insert_with(|| {
                let config = aws_sdk_apigatewaymanagement::config::Builder::from(&self.sdk)
                    .endpoint_url(endpoint)
                    .build();
                Client::from_conf(config)
            })
            .clone())
    }

    async fn deliver(&self, client: &Client, outgoing: Vec<Outgoing>) -> Result<(), StoreError> {
        let mut queue = VecDeque::from(outgoing);
        while let Some(out) = queue.pop_front() {
            let sent = client
                .post_to_connection()
                .connection_id(&out.to)
                .data(Blob::new(out.msg.to_json()))
                .send()
                .await;
            match sent {
                Ok(_) => {
                    if out.closes_connection() {
                        let _ = client.delete_connection().connection_id(&out.to).send().await;
                    }
                }
                Err(err)
                    if matches!(
                        err.as_service_error(),
                        Some(PostToConnectionError::GoneException(_))
                    ) =>
                {
                    // The browser went away without a $disconnect reaching
                    // us yet: clean up now and tell the rest of its room.
                    queue.extend(self.signaling.disconnect(&out.to).await?);
                }
                Err(err) => eprintln!("videotelefono: posting to {}: {err}", out.to),
            }
        }
        Ok(())
    }
}
