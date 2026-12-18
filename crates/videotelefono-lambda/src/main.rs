use lambda_runtime::Error;

#[tokio::main]
async fn main() -> Result<(), Error> {
    videotelefono_lambda::run_with(|name| std::env::var(name).ok()).await
}
