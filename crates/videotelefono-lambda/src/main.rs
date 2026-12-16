use std::sync::Arc;

use lambda_runtime::{Error, LambdaEvent, service_fn};
use videotelefono_lambda::{
    WebSocketHandler, aws_lambda_events::apigw::ApiGatewayWebsocketProxyRequest,
};
use videotelefono_room::{DynamoStore, Signaling, aws_sdk_dynamodb, env};

#[tokio::main]
async fn main() -> Result<(), Error> {
    let config = env::config_from_env()?;
    let table = std::env::var("VT_DYNAMODB_TABLE")
        .map_err(|_| "VT_DYNAMODB_TABLE must name the rooms table")?;
    let sdk = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
    let store = DynamoStore::new(aws_sdk_dynamodb::Client::new(&sdk), table);
    let handler = Arc::new(
        WebSocketHandler::new(Signaling::new(store, config), sdk)
            .with_callback_url(std::env::var("VT_CALLBACK_URL").ok()),
    );

    lambda_runtime::run(service_fn(
        move |event: LambdaEvent<ApiGatewayWebsocketProxyRequest>| {
            let handler = handler.clone();
            async move { handler.handle(event.payload).await.map_err(Error::from) }
        },
    ))
    .await
}
