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

    use std::sync::{Arc, Mutex as StdMutex};

    use aws_sdk_apigatewaymanagement::config::{
        BehaviorVersion, Credentials, Region, SharedCredentialsProvider,
    };
    use axum::{
        Router,
        http::{Method, StatusCode, Uri},
    };

    /// A stand-in for the API Gateway management API: connection "gone"
    /// has disconnected, "broken" fails; requests are logged.
    async fn fake_management_api() -> (String, Arc<StdMutex<Vec<String>>>) {
        let log = Arc::new(StdMutex::new(Vec::new()));
        let seen = log.clone();
        let app = Router::new().fallback(move |method: Method, uri: Uri| {
            let seen = seen.clone();
            async move {
                let path = uri.path().replace("%40", "@");
                seen.lock().unwrap().push(format!("{method} {path}"));
                let (status, kind) = match path.rsplit('/').next() {
                    Some("gone") => (StatusCode::GONE, "GoneException"),
                    Some("broken") => (StatusCode::FORBIDDEN, "ForbiddenException"),
                    _ => (StatusCode::OK, ""),
                };
                (status, [("x-amzn-errortype", kind)], "{}")
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, log)
    }

    fn local_gateway(url: &str) -> Gateway {
        let credentials = Credentials::new("test", "test", None, None, "test");
        let sdk = SdkConfig::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("eu-west-1"))
            .credentials_provider(SharedCredentialsProvider::new(credentials))
            .build();
        Gateway::new(sdk).with_callback_url(Some(url.to_owned()))
    }

    #[tokio::test]
    async fn posts_report_delivery_disconnection_and_failure() {
        let (url, log) = fake_management_api().await;
        let gateway = local_gateway(&url);
        let post = |id: &'static str| gateway.post(None, id, "{}".to_owned());
        assert_eq!(post("abc").await.unwrap(), Posted::Delivered);
        assert_eq!(post("gone").await.unwrap(), Posted::Gone);
        assert!(post("broken").await.is_err());
        gateway.close(None, "abc").await.unwrap();
        gateway.close(None, "broken").await.unwrap();
        assert_eq!(
            *log.lock().unwrap(),
            [
                "POST /@connections/abc",
                "POST /@connections/gone",
                "POST /@connections/broken",
                "DELETE /@connections/abc",
                "DELETE /@connections/broken",
            ]
        );
    }
}
