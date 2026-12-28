//! Checks the email address of an [axum](https://docs.rs/axum/0.8) request with the
//! [email-validation.org](https://email-validation.org/) API before your handler runs.
//!
//! - [`CheckedJson`] and [`CheckedForm`]: extractors in place of `Json` / `Form`. They refuse the request (HTTP 422)
//!   only when the result's status is one you chose to stop (`invalid` by default) and hand the result to the
//!   handler, so it needs no second call.
//! - [`EmailValidation::check`]: the same check for an address you already have.
//!
//! If our API is slow, down, out of credits or rate limited, the request goes on (fail open). One request per
//! address, no retries, through the official Rust SDK.
//!
//! ```no_run
//! use axum::http::StatusCode;
//! use axum::routing::post;
//! use axum::{Extension, Json, Router};
//! use email_validation_axum::{CheckedJson, EmailField, EmailValidation};
//!
//! #[derive(serde::Deserialize)]
//! struct Signup { email: String }
//!
//! impl EmailField for Signup {
//!     fn email_field(&self) -> Option<&str> { Some(&self.email) }
//! }
//!
//! async fn signup(body: CheckedJson<Signup>) -> (StatusCode, Json<serde_json::Value>) {
//!     let status = body.outcome.result.as_ref().map(|r| r.status.as_str().to_owned());
//!     (StatusCode::CREATED, Json(serde_json::json!({ "created": true, "status": status })))
//! }
//!
//! # async fn run() -> std::io::Result<()> {
//! let app = Router::new()
//!     .route("/signup", post(signup))
//!     .layer(Extension(EmailValidation::from_env())); // EV_API_KEY from the environment
//! let listener = tokio::net::TcpListener::bind("127.0.0.1:3000").await?;
//! axum::serve(listener, app).await
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod check;
mod extract;

pub use check::{
    Builder, Decision, EmailValidation, Logger, NotChecked, NotCheckedReason, Outcome, DEFAULT_API_TIMEOUT_SECS,
    DEFAULT_STOP_STATUSES, VERSION,
};
pub use email_validation::{Status, ValidationResult};
pub use extract::{message, CheckedForm, CheckedJson, EmailField, Refused, Rejected};
