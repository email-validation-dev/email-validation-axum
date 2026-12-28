//! axum extractors that check the address in a JSON or form body before the handler runs, and the refusal they
//! answer with.

use std::fmt;
use std::ops::Deref;

use axum::extract::{FromRequest, Request};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Form, Json};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::check::{EmailValidation, NotCheckedReason, Outcome};

/// The sentence each refusal answers with.
pub fn message(kind: &str) -> &'static str {
    match kind {
        "invalid" => "This address cannot receive email. Please check it for typos.",
        "disposable" => "Please use a permanent email address, not a disposable one.",
        "catch_all" => "We could not confirm that this address can receive email. Please use another address.",
        "unknown" => {
            "We could not confirm that this address can receive email. Please try again or use another address."
        }
        "missing" => "Please enter your email address.",
        "not_an_address" => "Please enter a valid email address.",
        "unavailable" => "We could not check this address right now. Please try again in a moment.",
        _ => "Please use a different email address.",
    }
}

/// The address field of a body type: implement it for the struct your handler takes.
///
/// ```
/// # use email_validation_axum::EmailField;
/// #[derive(serde::Deserialize)]
/// struct Signup { email: String, name: String }
///
/// impl EmailField for Signup {
///     fn email_field(&self) -> Option<&str> { Some(&self.email) }
/// }
/// ```
pub trait EmailField {
    /// The address to check, or `None` when the body has none.
    fn email_field(&self) -> Option<&str>;
}

/// A refused request: HTTP 422 with `{"error":{"code","message","status","did_you_mean"}}` (`email_<status>`,
/// `email_missing`, `email_not_an_address`), or 503 `email_unavailable` when fail closed.
#[derive(Clone, PartialEq, Eq)]
pub struct Refused {
    /// 422 or 503.
    pub http_status: StatusCode,
    /// `email_<status>`, `email_missing`, `email_not_an_address` or `email_unavailable`.
    pub code: String,
    /// The sentence for the visitor.
    pub message: String,
    /// The result's status, when there is a result.
    pub status: Option<String>,
    /// A suggested correction of a typo, when our API has one.
    pub did_you_mean: Option<String>,
}

impl Refused {
    /// The refusal for an outcome whose `stopped` is true.
    pub fn from_outcome(outcome: &Outcome) -> Self {
        if let Some(result) = &outcome.result {
            let status = result.status.as_str().to_owned();
            return Self {
                http_status: StatusCode::UNPROCESSABLE_ENTITY,
                code: format!("email_{status}"),
                message: message(&status).to_owned(),
                did_you_mean: result.did_you_mean.clone(),
                status: Some(status),
            };
        }
        let (http_status, kind) = match outcome.not_checked.as_ref().map(|nc| nc.why) {
            Some(NotCheckedReason::Missing) => (StatusCode::UNPROCESSABLE_ENTITY, "missing"),
            Some(NotCheckedReason::NotAnAddress) => (StatusCode::UNPROCESSABLE_ENTITY, "not_an_address"),
            _ => (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
        };
        Self {
            http_status,
            code: format!("email_{kind}"),
            message: message(kind).to_owned(),
            status: None,
            did_you_mean: None,
        }
    }
}

// By hand: `did_you_mean` is the visitor's address with a corrected domain, and a tracing layer or a log line may print
// a rejection's Debug form.
impl fmt::Debug for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Refused")
            .field("http_status", &self.http_status)
            .field("code", &self.code)
            .field("status", &self.status)
            .field("did_you_mean", &self.did_you_mean.as_ref().map(|_| "<hidden>"))
            .finish()
    }
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

#[derive(Serialize)]
struct Body<'a> {
    error: BodyError<'a>,
}

#[derive(Serialize)]
struct BodyError<'a> {
    code: &'a str,
    message: &'a str,
    status: Option<&'a str>,
    did_you_mean: Option<&'a str>,
}

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        let body = Json(Body {
            error: BodyError {
                code: &self.code,
                message: &self.message,
                status: self.status.as_deref(),
                did_you_mean: self.did_you_mean.as_deref(),
            },
        });
        let mut response = (self.http_status, body).into_response();
        if self.http_status == StatusCode::SERVICE_UNAVAILABLE {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("30"));
        }
        response
    }
}

const NO_CHECKER: &str =
    "email-validation: no EmailValidation in the request extensions (Router::layer(Extension(EmailValidation::from_env())))";

/// Why [`CheckedJson`] or [`CheckedForm`] did not let the request through. Its response is the answer the visitor
/// gets; take `Result<CheckedJson<T>, Rejected>` in a handler to answer differently.
pub enum Rejected {
    /// axum's own `Json` / `Form` rejection (a body that does not parse, a wrong content type), answered as axum
    /// answers it. Nothing was checked.
    Body(Response),
    /// The check refused the address.
    Refused(Refused),
    /// No [`EmailValidation`] in the request extensions: a setup mistake, answered with HTTP 500. Nothing was checked.
    NoChecker,
}

impl fmt::Debug for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Body(response) => f.debug_tuple("Body").field(&response.status()).finish(),
            Self::Refused(refused) => f.debug_tuple("Refused").field(refused).finish(),
            Self::NoChecker => f.write_str("NoChecker"),
        }
    }
}

impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Body(response) => write!(f, "the body was rejected ({})", response.status()),
            Self::Refused(refused) => fmt::Display::fmt(refused, f),
            Self::NoChecker => f.write_str(NO_CHECKER),
        }
    }
}

impl IntoResponse for Rejected {
    fn into_response(self) -> Response {
        match self {
            Self::Body(response) => response,
            Self::Refused(refused) => refused.into_response(),
            // as axum's own `Extension` extractor answers a missing extension
            Self::NoChecker => (StatusCode::INTERNAL_SERVER_ERROR, NO_CHECKER).into_response(),
        }
    }
}

impl From<Refused> for Rejected {
    fn from(refused: Refused) -> Self {
        Self::Refused(refused)
    }
}

/// The checker from the request extensions (`Router::layer(Extension(EmailValidation::from_env()))`).
fn checker(req: &Request) -> Option<EmailValidation> {
    req.extensions().get::<EmailValidation>().cloned()
}

/// Checks the address of a parsed body; `Err` when the outcome refuses the request. The address is owned here, so
/// the body type need not be `Sync` for the future to be `Send`.
async fn check(ev: &EmailValidation, email: Option<String>) -> Result<Outcome, Refused> {
    let outcome = ev.check(email.as_deref()).await;
    if outcome.stopped {
        return Err(Refused::from_outcome(&outcome));
    }
    Ok(outcome)
}

macro_rules! checked_extractor {
    ($(#[$doc:meta])* $name:ident, $inner:ident) => {
        $(#[$doc])*
        #[derive(Debug)]
        pub struct $name<T> {
            /// The body, as axum's `Json` / `Form` would give it.
            pub data: T,
            /// The check's outcome: the result (so the handler needs no second call), or why there is none.
            pub outcome: Outcome,
        }

        impl<T> $name<T> {
            /// The body.
            pub fn into_inner(self) -> T {
                self.data
            }
        }

        impl<T> Deref for $name<T> {
            type Target = T;
            fn deref(&self) -> &T {
                &self.data
            }
        }

        impl<S, T> FromRequest<S> for $name<T>
        where
            S: Send + Sync,
            T: DeserializeOwned + EmailField + Send,
        {
            type Rejection = Rejected;

            async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
                // the setup first, then axum's own extractor (its content type check and body limit), then the check
                let ev = checker(&req).ok_or(Rejected::NoChecker)?;
                let $inner(data) = $inner::<T>::from_request(req, state)
                    .await
                    .map_err(|rejection| Rejected::Body(rejection.into_response()))?;
                let outcome = check(&ev, data.email_field().map(str::to_owned)).await?;
                Ok(Self { data, outcome })
            }
        }
    };
}

checked_extractor!(
    /// A JSON body (axum's `Json<T>`) whose address is checked before the handler runs. A refused address answers
    /// 422 and the handler does not run; when our API cannot answer, the handler runs (fail open) and
    /// [`Outcome::not_checked`] says why.
    CheckedJson,
    Json
);

checked_extractor!(
    /// A form body (axum's `Form<T>`: `application/x-www-form-urlencoded`, or the query string of a `GET`) whose
    /// address is checked before the handler runs, as [`CheckedJson`] does.
    CheckedForm,
    Form
);
