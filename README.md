# email-validation.org for axum

Extractors for [axum](https://docs.rs/axum/0.8) 0.8 that check the email address of a JSON or form body with the
[email-validation.org](https://email-validation.org/) API before your handler runs, and the same check for an address
you already have. A request is refused (HTTP 422) only when the result's status is one you chose to stop: **a definite
`invalid` by default**. The handler gets the result, so it needs no second call. **If our API is slow, down, out of
credits or rate limited, the request goes on** (fail open), and the handler can see why.

```rust
async fn signup(body: CheckedJson<Signup>) -> StatusCode { /* body.data, body.outcome */ }
```

It calls our API through our official Rust SDK (`email-validation-sdk` 1.2.2, from crates.io), one request per
address, no retries.
The crate needs Rust 1.88 or later (the Rust SDK's own minimum). Not yet tried in a real production app.

## Quickstart

1. Create an API key on the [API keys page](https://email-validation.org/app/api-keys/) (the default permission
   **Validate addresses** is enough; a daily credit cap is wise).
2. Add the crate, axum, serde and Tokio:

   ```bash
   cargo add email-validation-axum
   cargo add axum@0.8 serde_json
   cargo add serde --features derive
   cargo add tokio --features full
   ```

3. `src/main.rs`:

   ```rust
   use axum::http::StatusCode;
   use axum::routing::post;
   use axum::{Extension, Json, Router};
   use email_validation_axum::{CheckedJson, EmailField, EmailValidation};

   #[derive(serde::Deserialize)]
   struct Signup { email: String }

   impl EmailField for Signup {
       fn email_field(&self) -> Option<&str> { Some(&self.email) }
   }

   async fn signup(body: CheckedJson<Signup>) -> (StatusCode, Json<serde_json::Value>) {
       let status = body.outcome.result.as_ref().map(|r| r.status.as_str().to_owned());
       (StatusCode::CREATED, Json(serde_json::json!({ "created": true, "status": status })))
   }

   #[tokio::main]
   async fn main() -> std::io::Result<()> {
       let app = Router::new()
           .route("/signup", post(signup))
           .layer(Extension(EmailValidation::from_env()));
       let listener = tokio::net::TcpListener::bind("127.0.0.1:3000").await?;
       axum::serve(listener, app).await
   }
   ```

   Start it with your key in the environment (never in code): `EV_API_KEY=… cargo run`. `EV_REGION=eu` checks
   through our EU API (`https://api-eu.email-validation.org`, same keys and credits).

Try it with the free test addresses (they cost no credit and contact no mail server):

```bash
curl -s localhost:3000/signup -H 'content-type: application/json' -d '{"email":"accepted@sandbox.email-validation.org"}'
# {"created":true,"status":"valid"}
curl -s localhost:3000/signup -H 'content-type: application/json' -d '{"email":"no_mailbox@sandbox.email-validation.org"}'
# {"error":{"code":"email_invalid","message":"This address cannot receive email. Please check it for typos.","status":"invalid","did_you_mean":null}}
curl -s localhost:3000/signup -H 'content-type: application/json' -d '{"email":"disposable@sandbox.email-validation.org"}'
# {"created":true,"status":"disposable"}
```

The second answers with HTTP 422, and the handler does not run. The third goes on: only `invalid` refuses unless you
choose more (below).

## What it does

- **`CheckedJson<T>` / `CheckedForm<T>`** run axum's own `Json<T>` / `Form<T>` (their content type check and the
  router's body limit; a body they refuse is refused as before, and nothing is checked), then check the address that
  `T`'s `EmailField::email_field()` returns. `body.data` (or `*body`, or `into_inner()`) is the body; `body.outcome`
  is the check: `result` (the API's `ValidationResult`), or `not_checked` (why there is none). Like `Json`, either
  must be the handler's last argument (it reads the body).
- **`EmailValidation::check(Some(address))`** is the same check in a handler or any other code on a Tokio runtime
  (axum's is one); it never returns an error, and `outcome.stopped` says whether the extractors would refuse.
- **The checker** comes from the request extensions: `Router::layer(Extension(ev))` (it is cheap to clone). A layer
  covers only the routes added before it. Without it the extractors answer 500, as axum's own `Extension` does.
- **Refused** (`Rejected::Refused(Refused)`): HTTP 422 with `{"error":{"code","message","status","did_you_mean"}}`:
  `email_<status>`, `email_not_an_address`, `email_missing`; or 503 `email_unavailable` (with `Retry-After: 30`) when
  fail closed. For another shape, take `Result<CheckedJson<T>, Rejected>` in the handler and answer it your way:
  `Rejected::Body` is axum's own rejection of the body, `Rejected::NoChecker` the missing layer.

## Settings (`EmailValidation::builder()`)

| Setting | Default | |
|---|---|---|
| `api_key(..)` | `EV_API_KEY` | No key: nothing is sent, the request goes on (`no_api_key`). |
| `eu()` / `base_url(..)` | `EV_BASE_URL`, else `EV_REGION` (`us` or `eu`; nothing is checked with any other value, a blank one too), else the US API | Only our two API origins (or plain http on this machine, for a local stand-in): anything else means no check (`base_url_not_allowed`), so the key goes nowhere else. Set but empty or blank (`EV_BASE_URL=` included): no check either (`base_url_empty`), never the US default. |
| `stop_statuses([..])` | `[Status::Invalid]` | e.g. `[Status::Invalid, Status::Disposable]`. An `unknown` caused by our side (reason `timeout` or `internal_error`) never refuses. |
| `missing(..)` | `Decision::Next` | No address: your own validation decides; `Refuse` answers 422 `email_missing`. Nothing is sent. |
| `malformed(..)` | `Decision::Refuse` | Clearly not an address (no single `@`, spaces, over 254 characters): 422 `email_not_an_address`, nothing sent. |
| `fail_open(..)` | `true` | `false`: refuse with 503 when there is no result. |
| `api_timeout(..)` | 5 s | Seconds our API may spend (5 to 15); a slower check comes back `unknown`, free. |
| `client_timeout(..)` | 8 s | The whole answer; past it the request goes on (`timeout`). |
| `logger(..)` | standard error | One line per check that could not be made: the reason, our error code, HTTP status and request id; never the address or the key. |

**Fail open, one request per address:** no retries (the SDK's own are off). A 429 or 503 answer (not
`key_daily_cap`) pauses checks for its `Retry-After` (30 s without one, at most 300 s); requests during the pause go
on unchecked (`paused`) and send nothing. Every request carries `Authorization: Bearer <key>` and
`User-Agent: email-validation-axum/<version> (email-validation-rust/<version>)`; redirects are never followed.

**Where to put it:** only on routes where an address is entered (sign-up, invitations, contact forms), and after your
own checks that may refuse a request for free (auth, rate limits): a completed check costs a credit.

## Licence

Licence: MIT (see `LICENSE`).

Copyright Email Validation LLC.
