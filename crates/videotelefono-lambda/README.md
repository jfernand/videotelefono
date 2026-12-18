# videotelefono-lambda

videotelefono signaling as an AWS Lambda function behind an API Gateway
WebSocket API, with rooms in DynamoDB.

Deployment outline:

- DynamoDB table with partition key `pk` and sort key `sk` (both String);
  enable TTL on attribute `expires`.
- WebSocket API with `$connect`, `$disconnect` and `$default` routes, all
  integrated with this function.
- Function environment: `VT_DYNAMODB_TABLE`, `VT_TICKET_SECRET` (16+ bytes), and
  `VT_CALLBACK_URL` (the `https://<api-id>.execute-api.<region>.amazonaws.com/<stage>`
  endpoint) when clients connect through a custom domain.
- Function permissions: read/write on the table and
  `execute-api:ManageConnections` on the API.

Build with `cargo lambda build --release -p videotelefono-lambda`.

To run it from your own binary, for example with the ticket secret read from
a secret store, call `videotelefono_lambda::run_with(lookup)`; `lookup` supplies
the `VT_*` settings by name.
