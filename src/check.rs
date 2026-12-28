//! The check itself: settings, one API call per address through the official Rust SDK, and its outcome.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use email_validation::transport::{BoxFuture, HttpRequest, HttpResponse, Transport, TransportError};
use email_validation::{
    Action, Client, ErrorKind, Reason, Status, ValidateOptions, ValidationResult, DEFAULT_BASE_URL, EU_BASE_URL,
};

/// This crate's version, sent in the `User-Agent` header.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The statuses that refuse a request unless [`Builder::stop_statuses`] says otherwise: only a definite `invalid`.
pub const DEFAULT_STOP_STATUSES: &[Status] = &[Status::Invalid];

/// Seconds our API may spend on one check (sent as `timeout`; 5 to 15, as the API accepts).
pub const DEFAULT_API_TIMEOUT_SECS: u32 = 5;

// `unknown` results that mean our side could not finish the check, not something about the address: they never stop
// a request, even when `unknown` is in the stop list.
const OUR_SIDE_REASONS: &[&str] = &["timeout", "internal_error"];
// Clearly not an address: nothing is sent.
const MAX_ADDRESS_LENGTH: usize = 254;
// After a 429 or 503 (not `key_daily_cap`) without Retry-After no check is sent for this long; a longer Retry-After
// is cut to MAX_PAUSE_SECS.
const DEFAULT_PAUSE_SECS: u64 = 30;
const MAX_PAUSE_SECS: u64 = 300;

/// What to do with a request: let it through to the handler, or refuse it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// The handler runs.
    Next,
    /// The request is refused with HTTP 422 (a missing or malformed address) or 503 (fail closed).
    Refuse,
}

/// Why a check has no result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum NotCheckedReason {
    /// The request had no address (nothing sent).
    Missing,
    /// The value is clearly not an address (nothing sent).
    NotAnAddress,
    /// No API key (`EV_API_KEY` or [`Builder::api_key`]), or one with spaces.
    NoApiKey,
    /// `EV_BASE_URL` (or [`Builder::base_url`]) is not one of our two API origins (plain http only to this machine).
    BaseUrlNotAllowed,
    /// `EV_BASE_URL` (or [`Builder::base_url`]) is set but empty or blank: nothing is sent, never to the US default
    /// (only an absent one is the default), so an EU app whose variable is empty sends nothing to the US.
    BaseUrlEmpty,
    /// `EV_REGION` is neither `us` nor `eu`, or blank (nothing sent).
    BadRegion,
    /// No answer from our API in time.
    Timeout,
    /// No connection to our API.
    NetworkError,
    /// A 429 or 503 answer: checks pause until its Retry-After.
    RateLimited,
    /// A request during that pause (nothing sent).
    Paused,
    /// Any other error answer (`code` holds ours: `insufficient_credits`, `unauthorized`, `key_daily_cap`, ...).
    ApiError,
    /// A redirect, or an answer that is not a result.
    UnexpectedResponse,
}

impl NotCheckedReason {
    /// The reason in snake case, as logged.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::NotAnAddress => "not_an_address",
            Self::NoApiKey => "no_api_key",
            Self::BaseUrlNotAllowed => "base_url_not_allowed",
            Self::BaseUrlEmpty => "base_url_empty",
            Self::BadRegion => "bad_region",
            Self::Timeout => "timeout",
            Self::NetworkError => "network_error",
            Self::RateLimited => "rate_limited",
            Self::Paused => "paused",
            Self::ApiError => "api_error",
            Self::UnexpectedResponse => "unexpected_response",
        }
    }
}

impl fmt::Display for NotCheckedReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A check that has no result, and what our API said about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotChecked {
    /// Why.
    pub why: NotCheckedReason,
    /// Our API's error code, when it answered with one.
    pub code: Option<String>,
    /// The HTTP status of our API's answer, when there was one.
    pub http_status: Option<u16>,
    /// Our API's request id, when there was one.
    pub request_id: Option<String>,
    /// The Retry-After of a 429 or 503 answer, in seconds.
    pub retry_after_secs: Option<u64>,
}

impl NotChecked {
    fn new(why: NotCheckedReason) -> Self {
        Self {
            why,
            code: None,
            http_status: None,
            request_id: None,
            retry_after_secs: None,
        }
    }
}

/// What a check gives back (and what the extractors hand to the handler).
#[derive(Clone, Debug)]
pub struct Outcome {
    /// The API's result, or `None` when there is none.
    pub result: Option<ValidationResult>,
    /// Why there is no result, or `None` when there is one.
    pub not_checked: Option<NotChecked>,
    /// True when the request is refused.
    pub stopped: bool,
}

impl Outcome {
    /// True when our API answered with a result.
    pub fn checked(&self) -> bool {
        self.result.is_some()
    }
}

/// Where warning lines go (one per check that could not be made). They hold the reason, our error code, the HTTP
/// status and our request id: never the address or the key.
pub type Logger = Arc<dyn Fn(&str) + Send + Sync>;

/// Settings for [`EmailValidation`]. Start with [`EmailValidation::builder`].
pub struct Builder {
    api_key: Option<String>,
    base_url: Option<String>,
    stop: Vec<Status>,
    missing: Decision,
    malformed: Decision,
    fail_open: bool,
    api_timeout: u32,
    client_timeout: Option<Duration>,
    logger: Option<Logger>,
    transport: Option<Arc<dyn Transport>>,
}

impl Builder {
    /// The API key. Default: the `EV_API_KEY` environment variable. Keep it out of your code.
    pub fn api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into());
        self
    }

    /// Check through our EU API (`https://api-eu.email-validation.org`: same keys and credits). Default: the
    /// `EV_REGION` environment variable (`us` or `eu`; any other value, a blank one too, means no check, `bad_region`), else the US API.
    pub fn eu(mut self) -> Self {
        self.base_url = Some(EU_BASE_URL.to_owned());
        self
    }

    /// One of our two API origins, or a plain http URL on this machine (a local stand-in). Anything else means no
    /// check (`base_url_not_allowed`): the key goes nowhere else; an empty or blank one means no check either
    /// (`base_url_empty`). Default: `EV_BASE_URL` (set but empty or blank: `base_url_empty` too), else by `EV_REGION`.
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = Some(url.into());
        self
    }

    /// The statuses that refuse a request. Default: `invalid` only. `unknown` results caused by our side (reason
    /// `timeout` or `internal_error`) never refuse.
    pub fn stop_statuses(mut self, statuses: impl IntoIterator<Item = Status>) -> Self {
        self.stop = statuses.into_iter().collect();
        self
    }

    /// A request without an address: [`Decision::Next`] (default; your own validation decides) or
    /// [`Decision::Refuse`] (HTTP 422, `email_missing`). Nothing is sent either way.
    pub fn missing(mut self, decision: Decision) -> Self {
        self.missing = decision;
        self
    }

    /// A value that is clearly not an address (no `@`, spaces, over 254 characters): [`Decision::Refuse`] (default;
    /// HTTP 422, `email_not_an_address`) or [`Decision::Next`]. Nothing is sent either way.
    pub fn malformed(mut self, decision: Decision) -> Self {
        self.malformed = decision;
        self
    }

    /// `true` (default): when our API is slow, down, out of credits or rate limited, the request goes on. `false`:
    /// it is refused with HTTP 503 (`email_unavailable`).
    pub fn fail_open(mut self, fail_open: bool) -> Self {
        self.fail_open = fail_open;
        self
    }

    /// Seconds our API may spend on one check (5 to 15; default 5). A slower check comes back `unknown` (free).
    pub fn api_timeout(mut self, seconds: u32) -> Self {
        self.api_timeout = seconds.clamp(5, 15);
        self
    }

    /// How long to wait for our whole answer. Default: 8 s, or the API timeout + 3 s when that is more.
    pub fn client_timeout(mut self, timeout: Duration) -> Self {
        // zero would make the SDK refuse its settings: at least a millisecond
        self.client_timeout = Some(timeout.max(Duration::from_millis(1)));
        self
    }

    /// Where warning lines go. Default: standard error.
    pub fn logger(mut self, logger: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.logger = Some(Arc::new(logger));
        self
    }

    /// Replaces the HTTP stack (tests, a proxy). Requests still go only to the configured origin, with this crate's
    /// `User-Agent`, one attempt each.
    pub fn transport(mut self, transport: impl Transport + 'static) -> Self {
        self.transport = Some(Arc::new(transport));
        self
    }

    /// The checker. Never fails: a missing key or a refused base URL shows in each [`Outcome`] instead (and the
    /// request goes on, unless fail closed).
    pub fn build(self) -> EmailValidation {
        self.build_from(|name| std::env::var_os(name).map(env_text))
    }

    /// [`Builder::build`] with `var` as the environment (the tests give their own).
    fn build_from(self, var: impl Fn(&str) -> Option<String>) -> EmailValidation {
        let env = |name: &str| var(name).filter(|v| !v.trim().is_empty());
        let api_key = self
            .api_key
            .or_else(|| env("EV_API_KEY"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        // only an absent EV_BASE_URL takes the default: a present but empty or blank one is kept, and refused below
        // (base_url_empty), never the US origin
        let mut bad_region = false;
        let base_url = self.base_url.or_else(|| var("EV_BASE_URL")).unwrap_or_else(|| {
            match ev_region(var("EV_REGION").as_deref()) {
                Some("eu") => EU_BASE_URL.to_owned(),
                Some(_) => DEFAULT_BASE_URL.to_owned(),
                None => {
                    bad_region = true;
                    String::new()
                }
            }
        });
        let client_timeout = self
            .client_timeout
            .unwrap_or_else(|| Duration::from_secs(u64::from(self.api_timeout + 3).max(8)));
        let logger = self
            .logger
            .unwrap_or_else(|| Arc::new(|line: &str| eprintln!("{line}")));
        let client = match (
            valid_key(&api_key),
            base_url.trim().is_empty(),
            allowed_origin(&base_url),
        ) {
            (false, _, _) => Err(NotCheckedReason::NoApiKey),
            (true, true, _) if bad_region => Err(NotCheckedReason::BadRegion),
            (true, true, _) => Err(NotCheckedReason::BaseUrlEmpty),
            (true, false, None) => Err(NotCheckedReason::BaseUrlNotAllowed),
            (true, false, Some(origin)) => {
                let guarded = Guarded {
                    inner: self.transport,
                    origin: origin.clone(),
                };
                Client::builder(api_key.clone())
                    .base_url(origin)
                    .timeout(client_timeout)
                    .max_retries(0)
                    .transport(guarded)
                    .build()
                    // the default transport could not be created: as no connection
                    .map_err(|_| NotCheckedReason::NetworkError)
            }
        };
        EmailValidation {
            inner: Arc::new(Inner {
                client,
                api_key,
                stop: self.stop,
                missing: self.missing,
                malformed: self.malformed,
                fail_open: self.fail_open,
                api_timeout: self.api_timeout,
                logger,
                paused_until: AtomicU64::new(0),
            }),
        }
    }
}

/// The region a setting names. Not set is `us`; `us` and `eu` count in any case, with spaces around. `None` for any
/// other value, a blank one too: then nothing is checked.
fn ev_region(value: Option<&str>) -> Option<&'static str> {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        None | Some("us") => Some("us"),
        Some("eu") => Some("eu"),
        Some(_) => None,
    }
}

/// A variable as text. One that is not valid UTF-8 is set, so it stays a value (one that nothing can read), never none.
fn env_text(value: std::ffi::OsString) -> String {
    value.to_string_lossy().into_owned()
}

/// The checker: cheap to clone, one per app (`Router::layer(Extension(ev))`).
#[derive(Clone)]
pub struct EmailValidation {
    inner: Arc<Inner>,
}

struct Inner {
    client: Result<Client, NotCheckedReason>,
    /// The key, only to keep it out of what the API's answer hands on (never printed: `Inner` has no Debug).
    api_key: String,
    stop: Vec<Status>,
    missing: Decision,
    malformed: Decision,
    fail_open: bool,
    api_timeout: u32,
    logger: Logger,
    /// Unix milliseconds until which no check is sent (after a 429 or 503).
    paused_until: AtomicU64,
}

impl fmt::Debug for EmailValidation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // never the key
        f.debug_struct("EmailValidation")
            .field("stop", &self.inner.stop)
            .field("fail_open", &self.inner.fail_open)
            .finish_non_exhaustive()
    }
}

impl EmailValidation {
    /// Settings from scratch (the key from `EV_API_KEY` unless set).
    pub fn builder() -> Builder {
        Builder {
            api_key: None,
            base_url: None,
            stop: DEFAULT_STOP_STATUSES.to_vec(),
            missing: Decision::Next,
            malformed: Decision::Refuse,
            fail_open: true,
            api_timeout: DEFAULT_API_TIMEOUT_SECS,
            client_timeout: None,
            logger: None,
            transport: None,
        }
    }

    /// The defaults: key from `EV_API_KEY`, region from `EV_REGION`, refuse only `invalid`, fail open.
    pub fn from_env() -> Self {
        Self::builder().build()
    }

    /// Checks one address: at most one request to our API, no retries. `None` or an empty value is a missing
    /// address. Never returns an error (call it on a Tokio runtime, as axum's is): a check that could not be made is in
    /// [`Outcome::not_checked`].
    pub async fn check(&self, email: Option<&str>) -> Outcome {
        let cfg = &*self.inner;
        let email = email.map(str::trim).unwrap_or("");
        if email.is_empty() {
            return self.refusable(NotChecked::new(NotCheckedReason::Missing), cfg.missing);
        }
        if !looks_like_address(email) {
            return self.refusable(NotChecked::new(NotCheckedReason::NotAnAddress), cfg.malformed);
        }
        let client = match &cfg.client {
            Ok(client) => client,
            Err(why) => return self.unfinished(NotChecked::new(*why), false),
        };
        if now_ms() < cfg.paused_until.load(Ordering::Relaxed) {
            return self.unfinished(NotChecked::new(NotCheckedReason::Paused), true);
        }
        match client
            .validate_with(email, ValidateOptions::new().timeout(cfg.api_timeout))
            .await
        {
            // never a value that quotes the key (a broken or hostile proxy in front of our API)
            Ok(result) => {
                let Some(result) = key_free(result, &cfg.api_key) else {
                    let nc = NotChecked::new(NotCheckedReason::UnexpectedResponse);
                    return self.unfinished(nc, false);
                };
                let ours = result.status == Status::Unknown && OUR_SIDE_REASONS.contains(&result.reason.as_str());
                let stopped = !ours && cfg.stop.contains(&result.status);
                Outcome {
                    result: Some(result),
                    not_checked: None,
                    stopped,
                }
            }
            Err(err) => self.failed(&err),
        }
    }

    /// An SDK error as a check that could not be made.
    fn failed(&self, err: &email_validation::Error) -> Outcome {
        let status = err.status();
        let code = err.code();
        if code == "timeout" {
            return self.unfinished(NotChecked::new(NotCheckedReason::Timeout), false);
        }
        if status == 0 && err.kind() == ErrorKind::Connection {
            return self.unfinished(NotChecked::new(NotCheckedReason::NetworkError), false);
        }
        let mut nc = NotChecked::new(NotCheckedReason::ApiError);
        let key = &self.inner.api_key;
        nc.code = (code != "unexpected_response" && is_code(code) && !shares_key(code, key)).then(|| code.to_owned());
        nc.http_status = (status != 0).then_some(status);
        nc.request_id = err.request_id().filter(|id| is_request_id(id, key)).map(str::to_owned);
        if (status == 429 || status == 503) && code != "key_daily_cap" {
            let after = err.retry_after();
            let pause = after.unwrap_or(DEFAULT_PAUSE_SECS).min(MAX_PAUSE_SECS);
            self.inner
                .paused_until
                .store(now_ms() + pause * 1000, Ordering::Relaxed);
            nc.why = NotCheckedReason::RateLimited;
            nc.retry_after_secs = after;
        } else if status < 400 {
            // a redirect (never followed), or a 2xx answer that is not a result; an error page in front of our API
            // (status 400+, no envelope) stays an api_error without a code
            nc.why = NotCheckedReason::UnexpectedResponse;
        }
        self.unfinished(nc, false)
    }

    /// No address to check: nothing sent, nothing logged; `decision` says whether the request goes on.
    fn refusable(&self, nc: NotChecked, decision: Decision) -> Outcome {
        Outcome {
            result: None,
            not_checked: Some(nc),
            stopped: decision == Decision::Refuse,
        }
    }

    /// A check that could not be made: one warning line (not for `paused`); fail open decides.
    fn unfinished(&self, nc: NotChecked, quiet: bool) -> Outcome {
        let fail_open = self.inner.fail_open;
        if !quiet {
            let why = match nc.why {
                NotCheckedReason::BadRegion => "bad_region: EV_REGION is neither us nor eu",
                why => why.as_str(),
            };
            let line = format!(
                "email-validation: the address was not checked ({}); the request was {} [code={} http={} request_id={}]",
                why,
                if fail_open { "let through (fail open)" } else { "refused (fail closed)" },
                nc.code.as_deref().unwrap_or("none"),
                nc.http_status.map_or_else(|| "none".to_owned(), |s| s.to_string()),
                nc.request_id.as_deref().unwrap_or("none"),
            );
            // a logger that panics never breaks the request
            let logger = self.inner.logger.clone();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| logger(&line)));
        }
        Outcome {
            result: None,
            not_checked: Some(nc),
            stopped: !fail_open,
        }
    }
}

/// True when `text` holds 12 or more characters of the key in a row: such a value is never kept.
fn shares_key(text: &str, key: &str) -> bool {
    const RUN: usize = 12;
    let key: Vec<char> = key.chars().collect();
    if key.len() < RUN {
        return !key.is_empty() && text.contains(&key.iter().collect::<String>());
    }
    key.windows(RUN).any(|w| text.contains(&w.iter().collect::<String>()))
}

/// Our error code as sent: lowercase, digits and `_`.
fn is_code(value: &str) -> bool {
    let mut bytes = value.bytes();
    value.len() <= 64
        && bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// A request id of our shape (`req_` and 22 letters or digits) without a run of the key.
fn is_request_id(value: &str, key: &str) -> bool {
    value
        .strip_prefix("req_")
        .is_some_and(|rest| rest.len() == 22 && rest.bytes().all(|b| b.is_ascii_alphanumeric()))
        && !shares_key(value, key)
}

/// The API's result without anything that quotes the key: such a string is emptied or dropped, the reason kept only
/// in our shape and the request id only as ours. `None` when the status itself quotes it (not a result of ours).
fn key_free(mut result: ValidationResult, key: &str) -> Option<ValidationResult> {
    if matches!(&result.status, Status::Other(s) if shares_key(s, key)) {
        return None;
    }
    let keep = |v: &mut Option<String>| {
        if v.as_deref().is_some_and(|s| shares_key(s, key)) {
            *v = None;
        }
    };
    keep(&mut result.account);
    keep(&mut result.domain);
    keep(&mut result.did_you_mean);
    keep(&mut result.mx_record);
    for s in [&mut result.email, &mut result.processed_at] {
        if shares_key(s, key) {
            s.clear();
        }
    }
    if !is_request_id(&result.request_id, key) {
        result.request_id.clear();
    }
    let reason = result.reason.as_str();
    let shaped = (1..=64).contains(&reason.len()) && reason.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
    if !shaped || shares_key(reason, key) {
        result.reason = Reason::Other(String::new());
    }
    if matches!(&result.action, Action::Other(s) if shares_key(s, key)) {
        result.action = Action::Other(String::new());
    }
    if result
        .smtp_provider
        .as_ref()
        .is_some_and(|p| shares_key(p.as_str(), key))
    {
        result.smtp_provider = None;
    }
    Some(result)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Printable ASCII without spaces, as the `Authorization` header needs.
fn valid_key(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

/// One `@` with something on both sides, no whitespace, at most 254 characters.
pub(crate) fn looks_like_address(email: &str) -> bool {
    if email.chars().count() > MAX_ADDRESS_LENGTH || email.chars().any(char::is_whitespace) {
        return false;
    }
    let mut parts = email.split('@');
    matches!((parts.next(), parts.next(), parts.next()), (Some(l), Some(d), None) if !l.is_empty() && !d.is_empty())
}

/// Our two API origins, or plain http on this machine (a local stand-in); anything else is refused.
fn allowed_origin(url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches('/');
    if url == DEFAULT_BASE_URL || url == EU_BASE_URL {
        return Some(url.to_owned());
    }
    let rest = url.strip_prefix("http://")?;
    for host in ["localhost", "127.0.0.1", "[::1]"] {
        if let Some(tail) = rest.strip_prefix(host) {
            let ok = tail.is_empty()
                || tail
                    .strip_prefix(':')
                    .is_some_and(|p| (1..=5).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()));
            return ok.then(|| url.to_owned());
        }
    }
    None
}

/// The transport the SDK gets: the configured origin only (the key never goes elsewhere), this crate's
/// `User-Agent`. The SDK's default transport never follows redirects; a custom one must not either.
struct Guarded {
    inner: Option<Arc<dyn Transport>>,
    origin: String,
}

impl Transport for Guarded {
    fn send(&self, mut request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, TransportError>> {
        let same_origin = request
            .url
            .strip_prefix(&self.origin)
            .is_some_and(|rest| rest.starts_with('/'));
        if !same_origin {
            return Box::pin(async { Err(TransportError::connection()) });
        }
        let sdk = request
            .header("user-agent")
            .unwrap_or("email-validation-rust")
            .to_owned();
        request.headers.retain(|(name, _)| name != "user-agent");
        request
            .headers
            .push(("user-agent".into(), format!("email-validation-axum/{VERSION} ({sdk})")));
        match &self.inner {
            Some(inner) => inner.send(request),
            None => Box::pin(async move { default_transport()?.send(request).await }),
        }
    }
}

/// The SDK's own transport (reqwest with rustls, redirects never followed), made once.
fn default_transport() -> Result<&'static email_validation::transport::ReqwestTransport, TransportError> {
    static SHARED: std::sync::OnceLock<Option<email_validation::transport::ReqwestTransport>> =
        std::sync::OnceLock::new();
    SHARED
        .get_or_init(|| email_validation::transport::ReqwestTransport::new().ok())
        .as_ref()
        .ok_or_else(TransportError::connection)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_shape() {
        assert!(looks_like_address("a@b"));
        assert!(!looks_like_address("ab"));
        assert!(!looks_like_address("a@b@c"));
        assert!(!looks_like_address("@b"));
        assert!(!looks_like_address("a@"));
        assert!(!looks_like_address("a b@c"));
        assert!(!looks_like_address(&format!("{}@b.c", "a".repeat(251))));
    }

    /// Records each request it gets and answers 200 `{}`.
    #[derive(Clone, Default)]
    struct Recorder(Arc<std::sync::Mutex<Vec<HttpRequest>>>);

    impl Transport for Recorder {
        fn send(&self, request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, TransportError>> {
            self.0.lock().unwrap().push(request);
            Box::pin(async { Ok(HttpResponse::new(200, vec![], "{}")) })
        }
    }

    #[tokio::test]
    async fn the_guard_sends_nothing_outside_the_configured_origin() {
        // a real request from the SDK (its fields cannot be built outside it), then sent again to other URLs
        let recorder = Recorder::default();
        let ev = EmailValidation::builder()
            .api_key("ev_live_test-key-for-unit-tests")
            .base_url(DEFAULT_BASE_URL)
            .transport(recorder.clone())
            .logger(|_| {})
            .build();
        ev.check(Some("a@example.com")).await;
        let request = recorder.0.lock().unwrap()[0].clone();
        let guard = Guarded {
            inner: Some(Arc::new(recorder.clone())),
            origin: DEFAULT_BASE_URL.to_owned(),
        };
        for url in [
            "https://api.email-validation.org.evil.test/v1/validate",
            "https://api.email-validation.org@evil.test/v1/validate",
            "https://api-eu.email-validation.org/v1/validate",
            "https://evil.test/https://api.email-validation.org/v1/validate",
        ] {
            let mut moved = request.clone();
            moved.url = url.to_owned();
            assert!(guard.send(moved).await.is_err(), "{url}");
        }
        assert_eq!(
            recorder.0.lock().unwrap().len(),
            1,
            "nothing but the first request reached the transport"
        );
        assert!(guard.send(request).await.is_ok());
    }

    /// A set but empty or blank EV_BASE_URL or base_url(..) sends nothing
    /// and logs base_url_empty; only an absent one is the US origin (EV_REGION=eu the EU one).
    #[tokio::test]
    async fn an_empty_or_blank_base_url_sends_nothing() {
        let key = "ev_live_test-key-for-unit-tests";
        let run = |b: Builder, env: Vec<(&'static str, &'static str)>| {
            let recorder = Recorder::default();
            let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let log = lines.clone();
            let ev = b
                .api_key(key)
                .transport(recorder.clone())
                .logger(move |line| log.lock().unwrap().push(line.to_owned()))
                .build_from(move |name| env.iter().find(|(n, _)| *n == name).map(|(_, v)| (*v).to_owned()));
            (ev, recorder, lines)
        };
        for blank in ["", "  ", "\t"] {
            for (name, builder, env) in [
                ("base_url", EmailValidation::builder().base_url(blank), vec![]),
                ("EV_BASE_URL", EmailValidation::builder(), vec![("EV_BASE_URL", blank)]),
                (
                    "EV_BASE_URL with EV_REGION=eu",
                    EmailValidation::builder(),
                    vec![("EV_BASE_URL", blank), ("EV_REGION", "eu")],
                ),
                (
                    "base_url over EV_BASE_URL",
                    EmailValidation::builder().base_url(blank),
                    vec![("EV_BASE_URL", EU_BASE_URL)],
                ),
            ] {
                let (ev, recorder, lines) = run(builder, env);
                let outcome = ev.check(Some("a@example.com")).await;
                assert_eq!(
                    outcome.not_checked.unwrap().why,
                    NotCheckedReason::BaseUrlEmpty,
                    "{name} {blank:?}"
                );
                assert!(!outcome.stopped, "fail open by default");
                assert!(recorder.0.lock().unwrap().is_empty(), "{name} {blank:?}: nothing sent");
                let lines = lines.lock().unwrap();
                assert_eq!(lines.len(), 1, "{name} {blank:?}: one log line");
                assert!(lines[0].contains("(base_url_empty)"), "{}", lines[0]);
            }
        }
        // fail closed: refused, nothing sent
        let (ev, recorder, _) = run(EmailValidation::builder().base_url("").fail_open(false), vec![]);
        assert!(ev.check(Some("a@example.com")).await.stopped);
        assert!(recorder.0.lock().unwrap().is_empty());
        // a region it cannot read: nothing sent, one log line, and fail_open decides
        for (region, fail_open, stopped) in [
            ("mars", true, false),
            ("mars", false, true),
            ("", true, false),
            ("  ", false, true),
        ] {
            let (ev, recorder, lines) = run(
                EmailValidation::builder().fail_open(fail_open),
                vec![("EV_REGION", region)],
            );
            let outcome = ev.check(Some("a@example.com")).await;
            assert_eq!(outcome.not_checked.unwrap().why, NotCheckedReason::BadRegion);
            assert_eq!(outcome.stopped, stopped);
            assert!(recorder.0.lock().unwrap().is_empty());
            let lines = lines.lock().unwrap();
            assert_eq!(lines.len(), 1);
            assert!(
                lines[0].contains("(bad_region: EV_REGION is neither us nor eu)"),
                "{}",
                lines[0]
            );
        }
        // a variable that is not valid UTF-8 is a region it cannot read, not an absent one
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let region: &'static str =
                Box::leak(env_text(std::ffi::OsString::from_vec(b"eu\xa0".to_vec())).into_boxed_str());
            let (ev, recorder, _) = run(EmailValidation::builder(), vec![("EV_REGION", region)]);
            let outcome = ev.check(Some("a@example.com")).await;
            assert_eq!(outcome.not_checked.unwrap().why, NotCheckedReason::BadRegion);
            assert!(recorder.0.lock().unwrap().is_empty());
        }
        // absent: the US origin; EV_REGION=eu or EV_BASE_URL with the EU origin: the EU one
        for (env, want) in [
            (vec![], DEFAULT_BASE_URL),
            (vec![("EV_REGION", "eu")], EU_BASE_URL),
            (vec![("EV_REGION", " EU ")], EU_BASE_URL),
            (vec![("EV_REGION", " US ")], DEFAULT_BASE_URL),
            // a base URL decides alone
            (vec![("EV_REGION", "mars"), ("EV_BASE_URL", EU_BASE_URL)], EU_BASE_URL),
            (
                vec![("EV_BASE_URL", " https://api-eu.email-validation.org/ ")],
                EU_BASE_URL,
            ),
        ] {
            let (ev, recorder, _) = run(EmailValidation::builder(), env);
            ev.check(Some("a@example.com")).await;
            assert_eq!(recorder.0.lock().unwrap()[0].url, format!("{want}/v1/validate"));
        }
    }

    #[test]
    fn origins() {
        assert_eq!(
            allowed_origin("https://api.email-validation.org/").as_deref(),
            Some(DEFAULT_BASE_URL)
        );
        assert_eq!(allowed_origin(EU_BASE_URL).as_deref(), Some(EU_BASE_URL));
        assert_eq!(
            allowed_origin("http://127.0.0.1:8787").as_deref(),
            Some("http://127.0.0.1:8787")
        );
        assert_eq!(allowed_origin("http://localhost").as_deref(), Some("http://localhost"));
        for bad in [
            "https://api.email-validation.org.evil.test",
            "https://evil.test",
            "http://api.email-validation.org",
            "http://localhost.evil.test",
            "http://127.0.0.1:",
            "http://127.0.0.1:123456",
            "http://[::1]@evil.test",
        ] {
            assert_eq!(allowed_origin(bad), None, "{bad}");
        }
    }
}
