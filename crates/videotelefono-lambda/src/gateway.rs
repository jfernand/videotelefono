//! Delivery to browsers through the API Gateway management API.

use std::{collections::HashMap, future::Future, sync::Mutex};

use aws_config::SdkConfig;
use aws_sdk_apigatewaymanagement::{
    Client, operation::post_to_connection::PostToConnectionError, primitives::Blob,
};
use videotelefono_room::StoreError;

/// What became of a message posted to a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Posted {
    Delivered,
    /// The connection no longer exists.
    Gone,
}

/// The connections held by the gateway. `endpoint` is the management
/// endpoint derived from the event being handled, if it had one.
pub trait Connections: Send + Sync {
    fn post(
        &self,
        endpoint: Option<&str>,
        connection: &str,
        text: String,
    ) -> impl Future<Output = Result<Posted, StoreError>> + Send;

    fn close(
        &self,
        endpoint: Option<&str>,
        connection: &str,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;
}

/// The management endpoint for clients that connected to the `execute-api`
/// hostname. Wrong for custom domains, which need an explicit callback URL.
pub(crate) fn endpoint_of(domain: Option<&str>, stage: Option<&str>) -> Option<String> {
    Some(format!("https://{}/{}", domain?, stage?))
}

/// [`Connections`] backed by API Gateway.
pub struct Gateway {
    sdk: SdkConfig,
    callback_url: Option<String>,
    clients: Mutex<HashMap<String, Client>>,
}

impl Gateway {
    pub fn new(sdk: SdkConfig) -> Self {
        Self {
            sdk,
            callback_url: None,
            clients: Mutex::default(),
        }
    }

    /// Management API endpoint to post to, overriding the one derived from
    /// each event. Blank means unset.
    pub fn with_callback_url(mut self, url: Option<String>) -> Self {
        self.callback_url = url.filter(|u| !u.trim().is_empty());
        self
    }

    /// The configured callback URL wins over the event's own endpoint.
    fn resolve<'a>(&'a self, endpoint: Option<&'a str>) -> Result<&'a str, StoreError> {
        self.callback_url
            .as_deref()
            .or(endpoint)
            .ok_or_else(|| StoreError::new("event has no domain/stage; set VT_CALLBACK_URL"))
    }

    fn client(&self, endpoint: Option<&str>) -> Result<Client, StoreError> {
        let endpoint = self.resolve(endpoint)?;
        let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        let client = clients.entry(endpoint.to_owned()).or_insert_with(|| {
            let config = aws_sdk_apigatewaymanagement::config::Builder::from(&self.sdk)
                .endpoint_url(endpoint)
                .build();
            Client::from_conf(config)
        });
        Ok(client.clone())
    }
}

impl Connections for Gateway {
    async fn post(
        &self,
        endpoint: Option<&str>,
        connection: &str,
        text: String,
    ) -> Result<Posted, StoreError> {
        let sent = self
            .client(endpoint)?
            .post_to_connection()
            .connection_id(connection)
            .data(Blob::new(text))
            .send()
            .await;
        match sent {
            Ok(_) => Ok(Posted::Delivered),
            Err(err) => match err.as_service_error() {
                Some(PostToConnectionError::GoneException(_)) => Ok(Posted::Gone),
                _ => Err(StoreError::new(err)),
            },
        }
    }

    async fn close(&self, endpoint: Option<&str>, connection: &str) -> Result<(), StoreError> {
        // Best effort: the client closes on a refusal anyway.
        let client = self.client(endpoint)?;
        let _ = client
            .delete_connection()
            .connection_id(connection)
            .send()
            .await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gateway(callback: Option<&str>) -> Gateway {
        let sdk = SdkConfig::builder().build();
        Gateway::new(sdk).with_callback_url(callback.map(str::to_owned))
    }

    #[test]
    fn endpoint_needs_domain_and_stage() {
        assert_eq!(
            endpoint_of(
                Some("abc.execute-api.eu-west-1.amazonaws.com"),
                Some("prod")
            )
            .as_deref(),
            Some("https://abc.execute-api.eu-west-1.amazonaws.com/prod")
        );
        assert_eq!(endpoint_of(None, Some("prod")), None);
        assert_eq!(endpoint_of(Some("d"), None), None);
    }

    #[test]
    fn callback_url_overrides_the_event_endpoint() {
        let event = Some("https://event/prod");
        assert_eq!(gateway(None).resolve(event).unwrap(), "https://event/prod");
        assert_eq!(
            gateway(Some("https://cb")).resolve(event).unwrap(),
            "https://cb"
        );
        assert_eq!(
            gateway(Some("https://cb")).resolve(None).unwrap(),
            "https://cb"
        );
        assert_eq!(
            gateway(Some("  ")).resolve(event).unwrap(),
            "https://event/prod"
        );
        assert!(gateway(None).resolve(None).is_err());
    }
}
