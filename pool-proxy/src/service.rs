//! The serving boundary: one client request in, one provider's answer out.
//!
//! [`Service::handle`] takes a Codex Responses or Claude Messages request, picks an account
//! through [`AccountRuntime`], puts that account's credential on the request, translates when the
//! account belongs to the other provider, and relays the answer. It fails over between accounts,
//! runs the runtime's retry rounds and outage holds, and reports every result back to it.
//!
//! The network is behind [`Transport`] and time behind [`Clock`], so this module needs no async
//! runtime. The reference is the patched Go proxy (`proxy-build/pool.patch` on upstream
//! CLIProxyAPI 5b27856).
//!
//! # What the host must do
//!
//! 1. Authenticate the client. Nothing here checks a machine key, and no client credential,
//!    cookie or account header is ever forwarded.
//! 2. Send each route to its method: what [`Protocol::from_route`] recognizes to
//!    [`Service::handle`], what [`ImageEndpoint::from_route`] does to [`Service::images`], and
//!    `/v1/messages/count_tokens` to [`Service::count_tokens`]. Unsupported routes are refused
//!    rather than forwarded to a second runtime.
//! 3. Extract and bound the session identity ([`ClientRequest::session`]).
//! 4. Give each signed-in Codex account's ChatGPT account id to
//!    [`Service::set_chatgpt_account_id`]: the runtime's `Credential` does not expose it.
//! 5. Fill [`ServiceConfig::models`] from the live catalog.
//! 6. Run on more than one thread: shrinking a large image for Claude can take seconds of CPU time.
//! 7. Name the caller ([`ClientRequest::caller`]) and keep [`Service::write_handoffs`] running, for
//!    the compaction of Codex conversations.
//! 8. For `codex.optimize-multi-agent-v2`, keep [`Service::set_agent_models`] up to date.
//!
//! # Not here
//!
//! - Token refresh. After a 401 the host's [`RenewToken`] is asked for another token, and the
//!   account is tried once more. Without one, the 401 cools the account.
//! - Provider-specific caller identity headers are forwarded. Translated Claude OAuth requests
//!   add the credential-bound `metadata.user_id` and billing identity required by the provider;
//!   broader tool aliases and repair policies remain in the translation module.
//! - WebSockets, `/v1/responses/compact`, model aliases, thinking suffixes, reasoning replay and
//!   tool schema repair. Cache breakpoints are set only on requests translated for Claude.
//! - Token counts for GPT models, multipart image edits and streamed images. All are refused.
//! - Keeping image requests off accounts with a free ChatGPT plan.
//!
//! # Claude message threads
//!
//! A client can send only what is new (`thread.type: "continue"`) after an answer Claude keeps.
//! Only the account that gave the answer has it, so [`Service::handle`] remembers finished
//! answers for five minutes, by caller, account and model. A continuation of any other answer, or
//! one that changes the tools, gets the 404 `thread_not_found` that makes Claude Code send the
//! whole conversation again. The caller is the credential in [`ClientRequest::headers`]; without
//! one, nothing can be continued. Anthropic's own thread errors go to the client as they came,
//! and like the local one they neither cool the account nor try another.
//!
//! # Where it knowingly differs from the Go proxy
//!
//! - An answer cut off before any output moves on to the next account; Go returns a 408 for Codex.
//! - Every `/v1/responses` caller gets the error shapes Go reserves for official Codex clients.
//! - A Codex failure that arrives before any output fails over unless it is the request's fault;
//!   Go fails over only for overloads.
//! - Continuing a Claude thread on a Codex account gets the `thread_not_found` answer. Go does
//!   that only for quota fallback, and otherwise sends Codex the new messages alone.
//! - Of Anthropic's headers, a relayed thread error keeps only `request-id`, `retry-after` and
//!   `x-should-retry`.
//! - Claude clients get the `details` of every error. Go drops them from all but thread errors.
//! - Quota fallback, in several ways: see `service/quota_fallback.rs`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use http::header::{
    HeaderName, ACCEPT, ACCEPT_ENCODING, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, RETRY_AFTER,
    USER_AGENT,
};
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::account_runtime::{
    canonical_model, hold_turn_key, AccountRuntime, CredentialKind, Failure, Hold, HoldStep,
    Millis, RoundFailure, RouteQuery, RuntimeError, SelectError, SessionIdentity,
    CODE_CONNECTION_LIFECYCLE, CODE_REQUEST_SCOPED,
};
use crate::claude_image;
use crate::client_versions::ClientVersions;
use crate::compaction::CallerScope;
use crate::images::{self, ImageEndpoint};
use crate::routing_log::{self, RoutingLog};
use crate::token_count;
use crate::translation;
use crate::translation::{
    claude_request_to_responses, responses_request_to_claude, sse_frame, CacheLifetime,
    ClaudeTarget, ClaudeToResponses, CodexTarget, Event, ResponsesToClaude, ResponsesWriter,
    StreamError, Thinking, ThinkingLimits, TranslateError,
};
use crate::usage::UsageQueue;
use crate::{claude_limit, with_grace};

mod compacting;
mod identity;
mod metering;
mod multi_agent;
mod quota_fallback;
mod refusal;

use compacting::{Compaction, Watched};
use metering::{Asker, Meter};
pub use quota_fallback::QuotaFallback;
use quota_fallback::{Reason, Stays};
use refusal::Declined;

const CLAUDE_VERSION: &str = "2023-06-01";
const CLAUDE_OAUTH_BETA: &str = "oauth-2025-04-20";
const CLAUDE_FAST_BETA: &str = "fast-mode-2026-02-01";
const CLAUDE_CODE_BETA: &str = "claude-code-20250219";
const CLAUDE_INTERLEAVED_THINKING_BETA: &str = "interleaved-thinking-2025-05-14";
const CLAUDE_REDACT_THINKING_BETA: &str = "redact-thinking-2026-02-12";
const CLAUDE_THINKING_TOKEN_COUNT_BETA: &str = "thinking-token-count-2026-05-13";
const CLAUDE_CONTEXT_MANAGEMENT_BETA: &str = "context-management-2025-06-27";
const CLAUDE_PROMPT_CACHING_SCOPE_BETA: &str = "prompt-caching-scope-2026-01-05";
const CLAUDE_MID_CONVERSATION_SYSTEM_BETA: &str = "mid-conversation-system-2026-04-07";
const CLAUDE_EFFORT_BETA: &str = "effort-2025-11-24";
const CLAUDE_FALLBACK_CREDIT_BETA: &str = "fallback-credit-2026-06-01";
const CLAUDE_EXTENDED_CACHE_TTL_BETA: &str = "extended-cache-ttl-2025-04-11";
// The Go proxy supplies Claude's baseline CLI/device profile when the caller is not a native
// Claude Code request. Anthropic uses these headers for OAuth admission, not just diagnostics, and
// refuses newer models to an older Claude Code: the version is `ServiceConfig::client_versions`'.
const CLAUDE_FINGERPRINT_PACKAGE: &str = "0.112.1";
const CLAUDE_FINGERPRINT_RUNTIME: &str = "v26.3.0";
const CLAUDE_FINGERPRINT_OS: &str = "MacOS";
const CLAUDE_FINGERPRINT_ARCH: &str = "arm64";
const CLAUDE_CODE_IDENTITY: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
const PROXY_USER_AGENT: &str = concat!("pool-proxy/", env!("CARGO_PKG_VERSION"));
/// The Go proxy's limit for one line of a stream, here for one event or whole answer.
const MAX_ANSWER: usize = 52_428_800;
const MAX_ERROR_BODY: usize = 1 << 20;
const MAX_ERROR_TEXT: usize = 2048;
/// How many finished answers can be continued, and for how long. As in the Go proxy.
const MAX_THREADS: usize = 1024;
const THREAD_LIFE: Millis = 5 * 60 * 1000;
/// What a client gets of the headers of a relayed error. The others describe the account.
const RELAYED_HEADERS: [&str; 3] = ["request-id", "retry-after", "x-should-retry"];

// --- The network and time ---

/// A provider request, ready to send. `Debug` shows neither header values nor the body.
#[derive(Clone)]
pub struct UpstreamRequest {
    pub method: Method,
    pub url: String,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl fmt::Debug for UpstreamRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpstreamRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

pub struct UpstreamResponse<B> {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: B,
}

/// No answer, or no more of it. The message is recorded and shown, so it must hold no secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransportError(pub String);

/// Sends one request to a provider.
///
/// An implementation must not follow redirects, which would carry the credential elsewhere, and
/// must not retry. It hands the body over decoded; requests ask for `identity`. It must put no
/// overall time limit on a body, since a stream can be quiet for minutes. Dropping the future or
/// the body cancels the request.
pub trait Transport: Send + Sync {
    type Body: UpstreamBody;

    fn send(
        &self,
        request: UpstreamRequest,
    ) -> impl Future<Output = Result<UpstreamResponse<Self::Body>, TransportError>> + Send;
}

pub trait UpstreamBody: Send {
    /// The next bytes as they arrive, `None` at the end. Must be cancel-safe.
    fn chunk(&mut self) -> impl Future<Output = Result<Option<Vec<u8>>, TransportError>> + Send;
}

pub trait Clock: Send + Sync {
    /// Milliseconds since the epoch.
    fn now(&self) -> Millis;
    fn sleep(&self, wait: Millis) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

// --- Requests, answers and configuration ---

/// Replaces access tokens that a provider refused.
pub trait RenewToken: Send + Sync {
    /// Whether the account has another token than `refused` now. This can take as long as a
    /// refresh, which must go on when the future is dropped.
    fn renew<'a>(
        &'a self,
        account_id: &'a str,
        refused: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>>;
}

/// What a client or a provider speaks: Codex Responses or Claude Messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Codex,
    Claude,
}

impl Protocol {
    /// The protocol of a route this service answers; `None` for every other one.
    pub fn from_route(method: &Method, path: &str) -> Option<Protocol> {
        match path {
            "/v1/responses" if method == Method::POST => Some(Protocol::Codex),
            "/v1/messages" if method == Method::POST => Some(Protocol::Claude),
            _ => None,
        }
    }

    fn from_provider(provider: &str) -> Option<Protocol> {
        [Protocol::Codex, Protocol::Claude]
            .into_iter()
            .find(|p| provider.trim().eq_ignore_ascii_case(p.provider()))
    }

    fn provider(self) -> &'static str {
        match self {
            Protocol::Codex => "codex",
            Protocol::Claude => "claude",
        }
    }

    /// How many events without output are held back while the provider may still refuse.
    fn held_events(self) -> usize {
        match self {
            Protocol::Codex => 16,
            Protocol::Claude => 8,
        }
    }

    fn error_kind(self, status: u16) -> &'static str {
        match (self, status) {
            (Protocol::Codex, 500..) => "server_error",
            (Protocol::Codex, _) => "invalid_request_error",
            (_, 401) => "authentication_error",
            (_, 402) => "billing_error",
            (_, 403) => "permission_error",
            (_, 404) => "not_found_error",
            (_, 413) => "request_too_large",
            (_, 429) => "rate_limit_error",
            (_, 504) => "timeout_error",
            (_, 529) => "overloaded_error",
            (_, 500..) => "api_error",
            _ => "invalid_request_error",
        }
    }
}

/// An authenticated client request.
pub struct ClientRequest {
    pub protocol: Protocol,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
    pub session: Option<SessionIdentity>,
    /// Whose key the host accepted. Only its own compaction checkpoints open for a caller, and
    /// without one none do.
    pub caller: Option<CallerScope>,
}

pub struct ServiceResponse<B> {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: ServiceBody<B>,
}

pub enum ServiceBody<B> {
    /// Taken by the first [`ServiceBody::chunk`].
    Full(Option<Vec<u8>>),
    Events(Box<EventStream<B>>),
}

impl<B: UpstreamBody> ServiceBody<B> {
    /// The next bytes for the client, `None` at the end. A provider that fails midway ends the
    /// stream with an error event in the client's protocol. Cancel-safe.
    pub async fn chunk(&mut self) -> Option<Vec<u8>> {
        match self {
            ServiceBody::Full(bytes) => bytes.take(),
            ServiceBody::Events(events) => events.chunk().await,
        }
    }
}

/// The catalog's `thinking` entry; see [`Thinking`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ModelThinking {
    #[default]
    Unknown,
    Unsupported,
    Supported {
        levels: Vec<String>,
        min_budget: u64,
        max_budget: u64,
        zero_allowed: bool,
        dynamic_allowed: bool,
    },
}

impl ModelThinking {
    fn limits(&self) -> Thinking<'_> {
        match self {
            ModelThinking::Unknown => Thinking::Unknown,
            ModelThinking::Unsupported => Thinking::Unsupported,
            ModelThinking::Supported {
                levels,
                min_budget,
                max_budget,
                zero_allowed,
                dynamic_allowed,
            } => Thinking::Supported(ThinkingLimits {
                levels,
                min_budget: *min_budget,
                max_budget: *max_budget,
                zero_allowed: *zero_allowed,
                dynamic_allowed: *dynamic_allowed,
            }),
        }
    }
}

/// What the model catalog says about a model. Only translation needs it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelInfo {
    pub output_limit: Option<u64>,
    pub thinking: ModelThinking,
}

#[derive(Clone, Debug)]
pub struct ServiceConfig {
    pub claude_base_url: String,
    pub codex_base_url: String,
    pub models: BTreeMap<String, ModelInfo>,
    /// Added to a reset time Claude announces. The Go proxy adds a random 1 to 30 seconds.
    pub claude_reset_grace: Duration,
    /// The keyring for compaction checkpoints, with the stored handoffs beside it. Without it
    /// Claude does not compact, and only GPT goes on from a checkpoint, and only from its own.
    pub compaction_key_file: Option<PathBuf>,
    /// Tell the model of a `/v1/responses` request which model and effort it was asked for as.
    pub inject_runtime_identity: bool,
    /// How many accounts one round may try; 0 for all of them. A retry round starts anew, and an
    /// account that is tried again with a renewed token counts once.
    pub max_retry_credentials: usize,
    /// Optional redacted routing evidence consumed by model admission.
    pub routing_log_path: Option<PathBuf>,
    /// The most bytes its files may take together, 0 for no limit.
    pub routing_log_limit: u64,
    /// Who goes to the other provider while every account for a model is out of quota.
    pub quota_fallback: Option<QuotaFallback>,
    /// The Claude Code that a request from another client is presented as.
    pub client_versions: ClientVersions,
}

impl Default for ServiceConfig {
    fn default() -> ServiceConfig {
        ServiceConfig {
            claude_base_url: "https://api.anthropic.com".into(),
            codex_base_url: "https://chatgpt.com/backend-api/codex".into(),
            models: BTreeMap::new(),
            claude_reset_grace: Duration::from_secs(1),
            compaction_key_file: None,
            inject_runtime_identity: false,
            max_retry_credentials: 0,
            routing_log_path: None,
            routing_log_limit: 0,
            quota_fallback: None,
            client_versions: ClientVersions::new("", "", 0),
        }
    }
}
// --- Errors ---

/// An error as a client is told it.
#[derive(Clone, Debug)]
struct ApiError {
    status: u16,
    detail: Box<StreamError>,
    retry_after: Option<Millis>,
    /// The headers and body a Claude client gets instead of an error written here.
    relayed: Option<Box<(HeaderMap, Vec<u8>)>>,
}

impl ApiError {
    fn new(client: Protocol, status: u16, code: &str, message: impl Into<String>) -> ApiError {
        let detail = StreamError {
            kind: client.error_kind(status).into(),
            code: Some(code.into()),
            message: message.into(),
            extra: Map::new(),
        };
        ApiError {
            status,
            detail: Box::new(detail),
            retry_after: None,
            relayed: None,
        }
    }

    fn no_account(client: Protocol, model: &str, error: SelectError) -> ApiError {
        let status = error.http_status().unwrap_or(503);
        let message = match error {
            SelectError::Cooldown { .. } => format!("every account for {model} is cooling down"),
            SelectError::NotFound => format!("no account offers {model}"),
            SelectError::Unavailable => format!("no account can serve {model} now"),
            SelectError::Unauthorized => format!("every account for {model} must sign in again"),
        };
        let mut out = ApiError::new(client, status, error.code(), message);
        if let SelectError::Cooldown { reset_in } = error {
            out.retry_after = Some(reset_in);
            out.detail
                .extra
                .insert("reset_seconds".into(), json!(whole_seconds(reset_in)));
        }
        out
    }

    /// A `response.failed` event, shaped so that Codex retries what is worth retrying.
    fn codex_event(&self, sequence: u64) -> Value {
        let mut detail = self.detail.clone();
        if self.status == 429 && !is_usage_limit(&detail) {
            detail.kind = "rate_limit_error".into();
        }
        let plain = json!({"type": detail.kind, "code": detail.code, "message": detail.message});
        let written = ResponsesWriter::new(&json!({}), 0)
            .and_then(|mut writer| writer.write(&Event::Failed(*detail)));
        let mut event = written.ok().and_then(|events| events.into_iter().next()).unwrap_or_else(
            || json!({"type": "response.failed", "response": {"status": "failed", "error": plain}}),
        );
        event["sequence_number"] = json!(sequence);
        event
    }

    fn claude_event(&self) -> Value {
        let mut event = json!({"type": "error", "error": {"type": self.detail.kind, "message": self.detail.message}});
        // Claude Code reads what to do from `details.error_code`.
        if let Some(details) = self.detail.extra.get("details") {
            event["error"]["details"] = details.clone();
        }
        event
    }

    fn response<B>(&self, client: Protocol) -> ServiceResponse<B> {
        let relayed = self
            .relayed
            .as_deref()
            .filter(|_| client == Protocol::Claude);
        let (status, body) = match client {
            Protocol::Claude => (self.status, self.claude_event()),
            Protocol::Codex => {
                let error = self.codex_event(0)["response"]["error"].take();
                let retryable = error["code"] == "internal_server_error" && self.status < 500;
                (
                    if retryable { 503 } else { self.status },
                    json!({"error": error}),
                )
            }
        };
        let mut headers =
            HeaderMap::from_iter([(CONTENT_TYPE, HeaderValue::from_static("application/json"))]);
        if let Some(wait) = self.retry_after {
            headers.insert(RETRY_AFTER, HeaderValue::from(whole_seconds(wait)));
        }
        let body = match relayed {
            Some((kept, body)) => {
                headers.extend(kept.clone());
                body.clone()
            }
            None => body.to_string().into_bytes(),
        };
        ServiceResponse {
            status: StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            headers,
            body: ServiceBody::Full(Some(body)),
        }
    }
}

fn whole_seconds(wait: Millis) -> i64 {
    wait.max(0).saturating_add(999) / 1000
}

/// A failed attempt: what the client is told if it was the last, and what the account is told.
struct Failed {
    error: ApiError,
    failure: Failure,
}

impl Failed {
    /// The request cannot succeed on any account.
    fn request(error: ApiError) -> Failed {
        let failure = RuntimeError {
            http_status: error.status,
            ..RuntimeError::with_code(CODE_REQUEST_SCOPED, error.detail.message.clone())
        };
        Failed {
            error,
            failure: Failure {
                error: failure,
                ..Default::default()
            },
        }
    }

    fn untranslatable(client: Protocol, status: u16, what: &str, error: &TranslateError) -> Failed {
        Failed::request(ApiError::new(
            client,
            status,
            "translation_failed",
            format!("{what}: {error}"),
        ))
    }

    /// Asks a Claude client to send the whole conversation again, in the Go proxy's words.
    fn thread_unknown() -> Failed {
        let message = "Thread tool state is unavailable; replay the full conversation in a new create request.";
        let mut error = ApiError::new(Protocol::Claude, 404, "thread_not_found", message);
        error
            .detail
            .extra
            .insert("details".into(), json!({"error_code": "thread_not_found"}));
        Failed::request(error)
    }

    /// The answer broke off. That says nothing about the account.
    fn cut_off(client: Protocol, why: &str) -> Failed {
        let message = format!("upstream answer broke off: {why}");
        let failure = RuntimeError::with_code(CODE_CONNECTION_LIFECYCLE, message.clone());
        Failed {
            error: ApiError::new(client, 502, "upstream_disconnected", message),
            failure: Failure {
                error: failure,
                ..Default::default()
            },
        }
    }

    fn is_request_fault(&self) -> bool {
        self.failure.error.code == CODE_REQUEST_SCOPED
    }
}

/// How a round over the accounts ended without an answer.
struct RoundEnd {
    error: ApiError,
    failure: RoundFailure,
}

fn is_usage_limit(detail: &StreamError) -> bool {
    detail.kind.eq_ignore_ascii_case("usage_limit_reached")
}

/// Whether Claude cannot continue the thread the request names. The client then sends the whole
/// conversation, or waits for its other request; the account is fine.
fn is_thread_error(from: Protocol, status: u16, detail: &StreamError) -> bool {
    let code = detail
        .extra
        .get("details")
        .and_then(|details| details["error_code"].as_str())
        .unwrap_or_default();
    from == Protocol::Claude
        && matches!(
            (status, code),
            (404, "thread_not_found")
                | (
                    400,
                    "thread_already_continued" | "thread_continue_in_flight"
                )
        )
}

/// A refusal to hand on byte for byte, unless it shows a secret.
fn relayed(headers: &HeaderMap, body: Vec<u8>, token: &str) -> (HeaderMap, Vec<u8>) {
    let given: Value = serde_json::from_slice(&body).unwrap_or_default();
    let mut shown = given.clone();
    redact(&mut shown, token);
    let kept = RELAYED_HEADERS
        .iter()
        .filter_map(|name| Some((HeaderName::from_static(name), headers.get(*name)?.clone())));
    (
        kept.collect(),
        if shown == given {
            body
        } else {
            shown.to_string().into_bytes()
        },
    )
}

/// The error object of a refusal body or a stream's error event, without the account's secrets.
fn error_detail(from: Protocol, status: u16, mut root: Value, token: &str) -> StreamError {
    redact(&mut root, token);
    let nested = [root.pointer("/response/error"), root.get("error")]
        .into_iter()
        .flatten()
        .find(|e| e.is_object());
    let source = nested.unwrap_or(&root);
    let text = |key: &str| {
        source
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let kind = match nested {
        Some(_) => text("type"),
        // The `type` of a bare stream event names the event.
        None => text("error_type")
            .or_else(|| text("type").filter(|t| !matches!(*t, "error" | "response.failed"))),
    };
    let code = text("code");
    let whole = root
        .as_str()
        .or_else(|| root.get("error")?.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let message = [text("message"), text("detail"), whole, code, kind]
        .into_iter()
        .flatten()
        .next()
        .map(String::from);
    let reason = || {
        StatusCode::from_u16(status)
            .ok()
            .and_then(|s| s.canonical_reason())
            .unwrap_or("upstream error")
    };
    let mut extra = source.as_object().cloned().unwrap_or_default();
    extra.retain(|key, _| {
        !matches!(
            key.as_str(),
            "type"
                | "error_type"
                | "code"
                | "message"
                | "detail"
                | "error"
                | "response"
                | "sequence_number"
        )
    });
    StreamError {
        kind: kind.unwrap_or(from.error_kind(status)).into(),
        code: code.map(String::from),
        message: message.unwrap_or_else(|| reason().into()),
        extra,
    }
}

/// Removes the account's token and anything after `Bearer`, and bounds each text.
fn redact(value: &mut Value, token: &str) {
    match value {
        Value::String(text) => {
            let shown = if token.is_empty() {
                text.clone()
            } else {
                text.replace(token, "[redacted]")
            };
            let (mut out, mut hide) = (String::with_capacity(shown.len()), false);
            for word in shown.split_inclusive(char::is_whitespace) {
                let bare = word.trim_end();
                if std::mem::take(&mut hide) && !bare.is_empty() {
                    out.push_str("[redacted]");
                    out.push_str(&word[bare.len()..]);
                } else {
                    out.push_str(word);
                }
                hide = bare
                    .trim_matches(|c: char| !c.is_ascii_alphanumeric())
                    .eq_ignore_ascii_case("bearer");
            }
            *text = out.chars().take(MAX_ERROR_TEXT).collect();
        }
        Value::Array(items) => items.iter_mut().for_each(|item| redact(item, token)),
        Value::Object(fields) => fields.values_mut().for_each(|item| redact(item, token)),
        _ => {}
    }
}

/// Decides whether a refusal is about the request, the model on this account, or the whole
/// account, and how long it lasts.
fn classify(
    from: Protocol,
    status: u16,
    headers: &HeaderMap,
    detail: StreamError,
    now: Millis,
    grace: Duration,
) -> Failed {
    let mut status = if (400..=599).contains(&status) {
        status
    } else {
        502
    };
    let message = detail.message.to_lowercase();
    let (mut retry_after, mut credential_scope) = (None, false);
    match from {
        Protocol::Codex => {
            let usage_limit = is_usage_limit(&detail);
            if usage_limit {
                let number = |key: &str| {
                    detail
                        .extra
                        .get(key)
                        .and_then(Value::as_i64)
                        .filter(|n| *n > 0)
                };
                retry_after = number("resets_at")
                    .map(|at| at.saturating_mul(1000).saturating_sub(now))
                    .filter(|wait| *wait > 0)
                    .or_else(|| number("resets_in_seconds").map(|s| s.saturating_mul(1000)));
                credential_scope = true;
            }
            let at_capacity = message.contains("model_at_capacity")
                || message.contains("model_is_at_capacity")
                || (message.contains("model") && message.contains("at capacity"));
            if usage_limit || at_capacity {
                status = 429;
            }
        }
        Protocol::Claude => {
            retry_after = claude_limit(headers, now / 1000).map(|limit| {
                with_grace(limit, grace)
                    .reset_at
                    .saturating_mul(1000)
                    .saturating_sub(now)
            });
            credential_scope = status == 429 && claude_limits_credential(headers, now / 1000);
        }
    }

    let code = detail
        .code
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let challenge = message.contains("cf-mitigated")
        || message.contains("challenge-platform")
        || (message.contains("just a moment") && message.contains("cloudflare"));
    // A refusal of fast mode is about this request's option, not the account's limits.
    let fast_refused = from == Protocol::Claude
        && status == 429
        && !credential_scope
        && (message.contains("fast request rejected")
            || (message.contains("fast")
                && (message.contains("usage credits")
                    || message.contains("credits are required"))));
    let runtime_code = if matches!(code.as_str(), "model_not_found" | "model_not_found_error") {
        "model_not_found"
    } else if fast_refused
        || is_thread_error(from, status, &detail)
        || (!challenge && is_request_fault(status, &code, &detail.kind, &message))
    {
        CODE_REQUEST_SCOPED
    } else {
        ""
    };
    let recorded =
        json!({"error": {"type": detail.kind, "code": detail.code, "message": detail.message}})
            .to_string();
    let error = RuntimeError {
        http_status: status,
        ..RuntimeError::with_code(runtime_code, recorded)
    };
    Failed {
        error: ApiError {
            status,
            detail: Box::new(detail),
            retry_after,
            relayed: None,
        },
        failure: Failure {
            error,
            retry_after,
            credential_scope,
        },
    }
}

/// Whether the request itself is at fault, so that no other account would do better.
fn is_request_fault(status: u16, code: &str, kind: &str, message: &str) -> bool {
    const CODES: [&str; 9] = [
        "cyber_policy",
        "context_length_exceeded",
        "message_too_big",
        "string_above_max_length",
        "invalid_prompt",
        "invalid_value",
        "unsupported_value",
        "invalid_request_error",
        "previous_response_not_found",
    ];
    const KINDS: [&str; 4] = [
        "invalid_request",
        "invalid_request_error",
        "bad_request_error",
        "invalid_prompt",
    ];
    // As in `RuntimeError`, which keeps its list private: another account may offer the model.
    const MODEL_UNSUPPORTED: [&str; 10] = [
        "model_not_supported",
        "requested model is not supported",
        "requested model is unsupported",
        "requested model is unavailable",
        "model is not supported",
        "model not supported",
        "unsupported model",
        "model unavailable",
        "not available for your plan",
        "not available for your account",
    ];
    if matches!(status, 401 | 402 | 429)
        || code.contains("invalid_grant")
        || message.contains("invalid_grant")
        || MODEL_UNSUPPORTED.iter().any(|text| message.contains(text))
    {
        return false;
    }
    let item_not_stored = message.contains("item with id")
        && message.contains("not found")
        && message.contains("items are not persisted when `store` is set to false");
    CODES.contains(&code)
        || KINDS.contains(&kind.to_ascii_lowercase().as_str())
        || item_not_stored
        || matches!(status, 400 | 409 | 413 | 422)
}

/// Whether Claude's headers reject the whole credential, and not one model family's window.
fn claude_limits_credential(headers: &HeaderMap, now: i64) -> bool {
    let rejected = |window: &str| {
        let value = headers
            .get(format!("anthropic-ratelimit-unified-{window}"))
            .and_then(|v| v.to_str().ok());
        value.is_some_and(|v| v.trim().eq_ignore_ascii_case("rejected"))
    };
    if rejected("5h-status") || rejected("7d-status") {
        return true;
    }
    // `claude_limit` tells the scope only together with a reset time, which may be missing.
    let mut timed = headers.clone();
    timed.insert(RETRY_AFTER, HeaderValue::from_static("1"));
    rejected("status") && !claude_limit(&timed, now).is_some_and(|limit| limit.model_scoped)
}

/// The status a provider uses for the same error outside a stream.
fn event_status(from: Protocol, event: &Value) -> u16 {
    let error = [event.pointer("/response/error"), event.get("error")]
        .into_iter()
        .flatten()
        .find(|e| e.is_object());
    let holder = error.unwrap_or(event);
    let text = |key: &str| {
        holder
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
    };
    let kind = text(if error.is_some() {
        "type"
    } else {
        "error_type"
    });
    if from == Protocol::Claude {
        return match kind.as_str() {
            "overloaded_error" => 529,
            "rate_limit_error" => 429,
            "invalid_request_error" => 400,
            "authentication_error" => 401,
            "billing_error" => 402,
            "permission_error" => 403,
            "not_found_error" => 404,
            "request_too_large" => 413,
            _ => 500,
        };
    }
    let stated = ["status_code", "status"]
        .iter()
        .find_map(|key| error?.get(*key)?.as_u64());
    if let Some(status) = stated
        .and_then(|s| u16::try_from(s).ok())
        .filter(|s| (400..=599).contains(s))
    {
        return status;
    }
    let (code, message) = (text("code"), text("message"));
    let too_long = ["context window", "context length", "too many tokens"]
        .iter()
        .any(|t| message.contains(t));
    match (kind.as_str(), code.as_str()) {
        (_, "cyber_policy" | "context_length_exceeded" | "context_too_large") => 400,
        ("not_found_error", _) | (_, "not_found" | "model_not_found") => 404,
        ("authentication_error", _) | (_, "invalid_api_key" | "unauthorized") => 401,
        ("permission_error", _) | (_, "forbidden" | "permission_denied") => 403,
        ("rate_limit_error", _) | (_, "rate_limit_exceeded") => 429,
        ("service_unavailable_error", _) | (_, "server_is_overloaded" | "slow_down") => 503,
        ("invalid_request_error" | "bad_request_error", _) => 400,
        _ if too_long => 400,
        _ => 502,
    }
}

// --- Claude message threads ---

/// The finished answers that can be continued, each a hash and the end of its life. The least
/// recently used comes first.
#[derive(Default)]
struct Threads(VecDeque<([u8; 32], Millis)>);

impl Threads {
    /// Being continued keeps an answer from being pushed out, but does not prolong its life.
    fn can_continue(&mut self, key: [u8; 32], now: Millis) -> bool {
        let at = self.0.iter().position(|(known, _)| *known == key);
        let Some(entry) = at
            .and_then(|at| self.0.remove(at))
            .filter(|(_, end)| now < *end)
        else {
            return false;
        };
        self.0.push_back(entry);
        true
    }

    fn add(&mut self, key: [u8; 32], now: Millis) {
        self.0.retain(|(known, end)| now < *end && *known != key);
        while self.0.len() >= MAX_THREADS {
            self.0.pop_front();
        }
        self.0.push_back((key, now + THREAD_LIFE));
    }
}

/// The caller, account and model a message id belongs to, as a hash: no credential is kept.
#[derive(Clone, Copy)]
struct ThreadScope([u8; 32]);

impl ThreadScope {
    /// `None` when nothing tells the caller from others.
    fn new(call: &Call, account_id: &str) -> Option<ThreadScope> {
        let sent = |name: &str| {
            call.headers
                .get(name)
                .map_or(&b""[..], HeaderValue::as_bytes)
        };
        let caller = [sent("authorization"), sent("x-api-key")];
        if caller.concat().is_empty() {
            return None;
        }
        let mut hash = Sha256::new();
        for part in caller
            .into_iter()
            .chain([account_id.as_bytes(), call.query.model.as_bytes()])
        {
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part);
        }
        Some(ThreadScope(hash.finalize().into()))
    }

    fn key(self, message_id: &str) -> [u8; 32] {
        Sha256::new()
            .chain_update(self.0)
            .chain_update(message_id)
            .finalize()
            .into()
    }
}

/// Whether a request adds or removes tools. A tool's own arguments and schema can hold anything.
fn has_tool_changes(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(has_tool_changes),
        Value::Object(fields) => fields.iter().any(|(key, value)| match key.as_str() {
            "input" | "input_schema" => false,
            "tool_changes" => {
                !value.is_null() && value.as_array().is_none_or(|changes| !changes.is_empty())
            }
            _ => has_tool_changes(value),
        }),
        _ => false,
    }
}

// --- The dispatcher ---

struct Shared {
    runtime: Mutex<AccountRuntime>,
    clock: Arc<dyn Clock>,
    claude_reset_grace: Duration,
    threads: Mutex<Threads>,
    compaction: Option<Compaction>,
    routing_log: Option<RoutingLog>,
    declined: Mutex<Declined>,
    /// Without one, nothing is recorded.
    usage: OnceLock<Arc<UsageQueue>>,
}

impl Shared {
    fn runtime(&self) -> MutexGuard<'_, AccountRuntime> {
        self.runtime.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn record(&self, account_id: &str, query: &RouteQuery, result: Result<(), &Failure>) {
        // An account removed while it was serving has no state left to update.
        let _ = self
            .runtime()
            .record_result(account_id, query, result, self.clock.now());
    }

    fn declined(&self) -> MutexGuard<'_, Declined> {
        self.declined.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn threads(&self) -> MutexGuard<'_, Threads> {
        self.threads.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Let a finished answer be continued. Call it before the client can see that it is finished.
    fn remember_answer(&self, scope: ThreadScope, message_id: &str) {
        if !message_id.is_empty() {
            self.threads().add(scope.key(message_id), self.clock.now());
        }
    }
}

/// What a call asks a provider to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
    Generate,
    CountTokens,
    Image(ImageEndpoint),
}

/// A client request after its first checks.
struct Call {
    operation: Operation,
    client: Protocol,
    headers: HeaderMap,
    raw: Vec<u8>,
    body: Value,
    stream: bool,
    query: RouteQuery,
    caller: Option<CallerScope>,
    /// What the client asked for, when another model was put in its place.
    selected: Option<String>,
    /// What the user is told ahead of the answer.
    announce: Option<String>,
    asker: Arc<Asker>,
}

impl Call {
    fn parse(request: ClientRequest) -> Result<Call, ApiError> {
        let ClientRequest {
            protocol: client,
            headers,
            body: raw,
            session,
            caller,
        } = request;
        let refuse = |code, message: String| Err(ApiError::new(client, 400, code, message));
        let body = match serde_json::from_slice::<Value>(&raw) {
            Ok(body) if body.is_object() => body,
            Ok(_) => {
                return refuse(
                    "invalid_json",
                    "the request body must be a JSON object".into(),
                )
            }
            Err(error) => {
                return refuse(
                    "invalid_json",
                    format!("the request body is not JSON: {error}"),
                )
            }
        };
        let model = body["model"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_string();
        if model.is_empty() {
            return refuse("missing_model", "the request names no model".into());
        }
        if canonical_model(&model) != model {
            return refuse(
                "unsupported_model_suffix",
                format!("thinking suffixes are not supported: {model}"),
            );
        }
        let providers = vec![
            Protocol::Codex.provider().into(),
            Protocol::Claude.provider().into(),
        ];
        let stream = body["stream"] == true;
        let path = match client {
            Protocol::Codex => "/v1/responses",
            Protocol::Claude => "/v1/messages",
        };
        let asker = Asker::new(format!("POST {path}"), &headers, session.as_ref());
        let query = RouteQuery {
            providers,
            model,
            session,
            ..Default::default()
        };
        Ok(Call {
            operation: Operation::Generate,
            client,
            headers,
            raw,
            body,
            stream,
            query,
            caller,
            selected: None,
            announce: None,
            asker,
        })
    }

    fn image(endpoint: ImageEndpoint, request: ClientRequest) -> Result<Call, ApiError> {
        let ClientRequest {
            headers,
            body,
            session,
            caller,
            ..
        } = request;
        let client = Protocol::Codex;
        let content_type = headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok());
        let prepared = images::prepare(endpoint, content_type, body)
            .map_err(|refusal| ApiError::new(client, 400, refusal.code, refusal.message))?;
        let asker = Asker::new(
            format!("POST /v1{}", endpoint.upstream_path()),
            &headers,
            session.as_ref(),
        );
        let query = RouteQuery {
            providers: vec![Protocol::Codex.provider().into()],
            model: prepared.model,
            tool_route: true,
            session,
            ..Default::default()
        };
        let operation = Operation::Image(endpoint);
        Ok(Call {
            operation,
            client,
            headers,
            raw: prepared.body,
            body: Value::Null,
            stream: false,
            query,
            caller,
            selected: None,
            announce: None,
            asker,
        })
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name)?.to_str().ok()
    }
}

/// The account chosen for an attempt. It holds the token, so it has no `Debug`.
struct Picked {
    id: String,
    /// The account's name in the management API and in usage records.
    auth_index: String,
    provider: Protocol,
    kind: CredentialKind,
    token: Option<String>,
    chatgpt_account_id: Option<String>,
    claude_account_uuid: Option<String>,
    claude_device_id: Option<String>,
}

/// An outage hold that ends however the request does, also when the client goes away.
struct HeldRequest<'a> {
    shared: &'a Shared,
    hold: Option<Hold>,
}

impl HeldRequest<'_> {
    fn finish(&mut self, recovered: bool) {
        if let Some(hold) = self.hold.take() {
            self.shared.runtime().finish_hold(hold, recovered);
        }
    }
}

impl Drop for HeldRequest<'_> {
    fn drop(&mut self) {
        self.finish(false);
    }
}

pub struct Service<T> {
    transport: T,
    shared: Arc<Shared>,
    config: ServiceConfig,
    models: Mutex<Arc<BTreeMap<String, ModelInfo>>>,
    /// `None` while Codex's agent tools are left alone.
    agent_models: Mutex<Option<Arc<str>>>,
    chatgpt_account_ids: Mutex<BTreeMap<String, String>>,
    renewer: OnceLock<Box<dyn RenewToken>>,
}

impl<T: Transport> Service<T> {
    pub fn new(
        transport: T,
        clock: Arc<dyn Clock>,
        runtime: AccountRuntime,
        mut config: ServiceConfig,
    ) -> Service<T> {
        let shared = Shared {
            runtime: Mutex::new(runtime),
            clock,
            claude_reset_grace: config.claude_reset_grace,
            threads: Mutex::default(),
            compaction: config.compaction_key_file.take().map(Compaction::new),
            routing_log: config.routing_log_path.take().map(|path| {
                RoutingLog::new(path, routing_log::FILE_LIMIT, config.routing_log_limit)
            }),
            declined: Mutex::default(),
            usage: OnceLock::new(),
        };
        Service {
            transport,
            shared: Arc::new(shared),
            models: Mutex::new(Arc::new(std::mem::take(&mut config.models))),
            config,
            agent_models: Mutex::default(),
            chatgpt_account_ids: Mutex::default(),
            renewer: OnceLock::new(),
        }
    }

    /// The account state, for the management API, refreshes and persistence. Do not keep the
    /// guard while waiting for anything: every request needs it.
    pub fn runtime(&self) -> MutexGuard<'_, AccountRuntime> {
        self.shared.runtime()
    }

    /// The `account_id` of a Codex credential file, sent as `Chatgpt-Account-Id`.
    pub fn set_chatgpt_account_id(&self, account_id: &str, chatgpt_account_id: Option<String>) {
        let mut ids = self
            .chatgpt_account_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match chatgpt_account_id {
            Some(id) => ids.insert(account_id.into(), id),
            None => ids.remove(account_id),
        };
    }

    /// Replace [`ServiceConfig::models`]. Requests under way may still use the earlier ones.
    pub fn set_models(&self, models: BTreeMap<String, ModelInfo>) {
        *self.models.lock().unwrap_or_else(PoisonError::into_inner) = Arc::new(models);
    }

    /// Adapt the agent tools of Codex's own clients to the pool, which is
    /// `codex.optimize-multi-agent-v2` in `proxy.yaml`. `spawn_agent` will list `models`, as
    /// [`Models::agent_list`](crate::models::Models::agent_list) writes them.
    pub fn set_agent_models(&self, models: &str) {
        *self
            .agent_models
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(models.into());
    }

    fn agent_models(&self) -> Option<Arc<str>> {
        self.agent_models
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Ask `renewer` for another token when a provider refuses one. Only the first call counts.
    pub fn set_token_renewer(&self, renewer: Box<dyn RenewToken>) {
        let _ = self.renewer.set(renewer);
    }

    /// Record in `queue` what every attempt used. Only the first call counts.
    pub fn set_usage_queue(&self, queue: Arc<UsageQueue>) {
        let _ = self.shared.usage.set(queue);
    }

    /// Answer a request. Failures are answers too, in the client's protocol. Dropping the future
    /// or the answer's body abandons the request upstream.
    pub async fn handle(&self, request: ClientRequest) -> ServiceResponse<T::Body> {
        let client = request.protocol;
        let mut call = Call::parse(request);
        if let (Some(models), Ok(call)) = (self.agent_models(), &mut call) {
            call.prepare_agent_tools(&models);
        }
        if let (true, Protocol::Codex, Ok(call)) =
            (self.config.inject_runtime_identity, client, &mut call)
        {
            call.add_runtime_identity();
        }
        self.answer(client, call).await
    }

    /// Answer `POST /v1/messages/count_tokens`, whatever the request's `protocol` says. Only
    /// Claude models can be counted.
    pub async fn count_tokens(&self, request: ClientRequest) -> ServiceResponse<T::Body> {
        let client = Protocol::Claude;
        let call = Call::parse(ClientRequest {
            protocol: client,
            ..request
        })
        .and_then(|mut call| {
            let model = &call.query.model;
            if !self.offers(Protocol::Claude, model) && self.offers(Protocol::Codex, model) {
                let message =
                    format!("tokens can only be counted for Claude models, not for {model}");
                return Err(ApiError::new(client, 400, "unsupported_model", message));
            }
            call.operation = Operation::CountTokens;
            call.query.providers = vec![Protocol::Claude.provider().into()];
            Ok(call)
        });
        self.answer(client, call).await
    }

    /// Answer an image request, whatever its `protocol` says. Any signed-in Codex account may
    /// take it.
    pub async fn images(
        &self,
        endpoint: ImageEndpoint,
        request: ClientRequest,
    ) -> ServiceResponse<T::Body> {
        self.answer(Protocol::Codex, Call::image(endpoint, request))
            .await
    }

    /// Whether an enabled account of the provider lists the model.
    fn offers(&self, provider: Protocol, model: &str) -> bool {
        let runtime = self.runtime();
        let mut profiles = runtime.accounts().map(|account| &account.profile);
        profiles.any(|p| {
            !p.disabled
                && Protocol::from_provider(&p.provider) == Some(provider)
                && p.models.contains(model)
        })
    }

    async fn answer(
        &self,
        client: Protocol,
        call: Result<Call, ApiError>,
    ) -> ServiceResponse<T::Body> {
        let answer = match call {
            Ok(call) => self.dispatch(&call).await,
            Err(error) => Err(error),
        };
        answer.unwrap_or_else(|error| error.response(client))
    }

    async fn dispatch(&self, call: &Call) -> Result<ServiceResponse<T::Body>, ApiError> {
        if self.was_declined(call) {
            return self.ask_other(self.second_opinion(call, None)?).await;
        }
        let answer = self.dispatch_to_own(call).await;
        let Err(error) = &answer else { return answer };
        // Codex has seen nothing of this answer yet.
        let code = refusal::openai_refusal(error);
        let key = code.and_then(|_| self.refusal_key(call));
        if self.shared.decline(key.as_deref(), code) || self.was_declined(call) {
            return self.ask_other(self.second_opinion(call, code)?).await;
        }
        answer
    }

    async fn ask_other(&self, moved: Call) -> Result<ServiceResponse<T::Body>, ApiError> {
        let mut response = self.dispatch_to_own(&moved).await?;
        quota_fallback::mark(&mut response.headers, &moved);
        Ok(response)
    }

    async fn dispatch_to_own(&self, call: &Call) -> Result<ServiceResponse<T::Body>, ApiError> {
        let clock = &self.shared.clock;
        // A count is no turn worth holding, and its success does not show that an outage is over.
        let counts = call.operation == Operation::CountTokens;
        let mut held = HeldRequest {
            shared: &self.shared,
            hold: None,
        };
        let mut attempt = 0;
        // Where the call went because its own model is out of quota, and how that one ended.
        let mut moved: Option<(Call, RoundEnd)> = None;
        let mut stays: Option<Stays> = None;
        loop {
            let current = moved.as_ref().map_or(call, |(moved, _)| moved);
            let mut tried = BTreeSet::new();
            let mut end = match self.round(current, &mut tried).await {
                Ok(mut response) => {
                    if !counts {
                        self.runtime()
                            .note_request_started(&current.query.model, clock.now());
                    }
                    held.finish(true);
                    if moved.is_some() {
                        quota_fallback::mark(&mut response.headers, current);
                    }
                    return Ok(response);
                }
                Err(end) => end,
            };
            let wait = self.runtime().retry_wait(
                &current.query,
                &end.failure,
                attempt,
                &tried,
                clock.now(),
            );
            if let Some(wait) = wait {
                clock.sleep(wait).await;
                attempt += 1;
                continue;
            }
            let spent = match (&moved, &stays) {
                (None, None) => self.spent(call, clock.now()),
                _ => None,
            };
            let waits = !counts && spent.is_none_or(|wait| wait < quota_fallback::PATIENCE);
            if waits && self.wait_out(&mut held, current, &end.failure).await {
                attempt = 0;
                continue;
            }
            let refused = if spent.is_some() {
                held.finish(false);
                match self.moved(call, Reason::Spent) {
                    Ok(other) => {
                        moved = Some((other, end));
                        attempt = 0;
                        continue;
                    }
                    Err(why) => Some(why),
                }
            } else if let Some((other, first)) = moved.take() {
                held.finish(false);
                let error = std::mem::replace(&mut end, first).error;
                let why = format!("{}: {}", other.query.model, error.detail.message);
                Some(Stays::Because(why))
            } else {
                None
            };
            if let Some(why) = refused {
                // Its own model may still be back in time.
                let waits = matches!(why, Stays::Because(_));
                stays = Some(why);
                if waits && self.wait_out(&mut held, call, &end.failure).await {
                    attempt = 0;
                    continue;
                }
            }
            let error = compacting::switch_error(call, end);
            return Err(match stays {
                Some(why) => why.explain(error),
                None => error,
            });
        }
    }

    /// Hold the request through an outage. `true` means another round is due.
    async fn wait_out(
        &self,
        held: &mut HeldRequest<'_>,
        call: &Call,
        failure: &RoundFailure,
    ) -> bool {
        let now = self.shared.clock.now();
        if let Some(hold) = held.hold.as_mut() {
            if self
                .runtime()
                .hold_probe_failed(hold, failure, now)
                .is_some()
            {
                return false;
            }
        } else {
            let session = call.query.session.as_ref().map(|s| s.id.as_str());
            let turn = hold_turn_key(call.header("x-codex-turn-metadata"), session);
            let agent = call.header("user-agent").unwrap_or_default();
            held.hold = self
                .runtime()
                .begin_hold(&call.query, turn, agent, failure, now);
        }
        let Some(hold) = held.hold.as_mut() else {
            return false;
        };
        loop {
            let step = self.runtime().next_hold_step(hold, self.shared.clock.now());
            match step {
                HoldStep::Probe => return true,
                HoldStep::Sleep(wait) => self.shared.clock.sleep(wait).await,
                HoldStep::End(_) => return false,
            }
        }
    }

    /// Try each account that can serve the request once, up to the configured number of them.
    async fn round(
        &self,
        call: &Call,
        tried: &mut BTreeSet<String>,
    ) -> Result<ServiceResponse<T::Body>, RoundEnd> {
        let mut last: Option<RoundEnd> = None;
        loop {
            let picked = match self.pick(call, tried) {
                Ok(picked) => picked,
                Err(error) => {
                    return Err(last.unwrap_or_else(|| RoundEnd {
                        error: ApiError::no_account(call.client, &call.query.model, error),
                        failure: RoundFailure::NoAccount(error),
                    }))
                }
            };
            tried.insert(picked.id.clone());
            let refused = match self.attempt(call, &picked).await {
                Ok(response) => {
                    self.log_routing(call, &picked, response.status.as_u16());
                    return Ok(response);
                }
                Err(failed) => failed,
            };
            self.log_routing(call, &picked, refused.error.status);
            let failed = match self.renewed(&picked, &refused).await {
                None => refused,
                Some(renewed) => match self.attempt(call, &renewed).await {
                    Ok(response) => {
                        self.log_routing(call, &renewed, response.status.as_u16());
                        return Ok(response);
                    }
                    Err(failed) => {
                        self.log_routing(call, &renewed, failed.error.status);
                        failed
                    }
                },
            };
            self.shared
                .record(&picked.id, &call.query, Err(&failed.failure));
            let stop = failed.is_request_fault();
            let end = RoundEnd {
                error: failed.error,
                failure: RoundFailure::Upstream(failed.failure),
            };
            // At least one was tried, so a limit of 0 is never met.
            if stop || tried.len() == self.config.max_retry_credentials {
                return Err(end);
            }
            last = Some(end);
        }
    }

    fn pick(&self, call: &Call, tried: &BTreeSet<String>) -> Result<Picked, SelectError> {
        let mut runtime = self.runtime();
        let id = runtime
            .select(&call.query, tried, self.shared.clock.now())?
            .account_id;
        self.picked(&runtime, id).ok_or(SelectError::Unavailable)
    }

    /// Keep the probe's routing evidence compatible with the existing admission parser while
    /// writing only account index, provider, model, request id and status.
    fn log_routing(&self, call: &Call, picked: &Picked, status: u16) {
        let Some(log) = &self.shared.routing_log else {
            return;
        };
        let Some((method, route)) = call.asker.route().split_once(' ') else {
            return;
        };
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        let id = call.asker.request_id();
        let line = format!(
            "[{now}] [{id}] [info ] [selector.rs:1] session-affinity: selected account | session=rust auth={} provider={} model={}\n[{now}] [{id}] [info ] [gin_logger.rs:1] {status} |        0.000s |       127.0.0.1 | {method:<7} \"{route}\"\n",
            picked.auth_index,
            picked.provider.provider(),
            call.query.model,
        );
        let _ = log.append(&line);
    }

    /// The account with its current token.
    fn picked(&self, runtime: &AccountRuntime, id: String) -> Option<Picked> {
        let profile = &runtime.account(&id)?.profile;
        let ids = self
            .chatgpt_account_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Some(Picked {
            provider: Protocol::from_provider(&profile.provider)?,
            auth_index: profile.auth_index.clone(),
            kind: profile.credential.kind(),
            token: profile.credential.token().map(String::from),
            chatgpt_account_id: ids.get(&id).cloned(),
            claude_account_uuid: profile.credential.claude_account_uuid().map(String::from),
            claude_device_id: profile.credential.claude_device_id().map(String::from),
            id,
        })
    }

    /// The same account with another token, after its provider refused the one in `picked`.
    async fn renewed(&self, picked: &Picked, failed: &Failed) -> Option<Picked> {
        let renewer = self.renewer.get()?;
        if failed.failure.error.http_status != 401 || picked.kind != CredentialKind::Oauth {
            return None;
        }
        if !renewer
            .renew(&picked.id, picked.token.as_deref().unwrap_or_default())
            .await
        {
            return None;
        }
        let runtime = self.runtime();
        if runtime.account(&picked.id)?.profile.disabled {
            return None;
        }
        self.picked(&runtime, picked.id.clone())
    }

    /// What the answer is remembered under if the request is part of a message thread. Fails when
    /// it continues an answer that this account did not lately give this caller.
    fn thread_scope(&self, call: &Call, picked: &Picked) -> Result<Option<ThreadScope>, Failed> {
        if call.operation != Operation::Generate || call.client != Protocol::Claude {
            return Ok(None);
        }
        let thread = &call.body["thread"];
        let kind = thread["type"].as_str().unwrap_or_default();
        if !matches!(kind, "create" | "continue") {
            return Ok(None);
        }
        let scope =
            ThreadScope::new(call, &picked.id).filter(|_| picked.provider == Protocol::Claude);
        if kind == "continue" {
            let previous = thread["previous_message_id"].as_str().unwrap_or_default();
            let now = self.shared.clock.now();
            let known = !has_tool_changes(&call.body)
                && scope.is_some_and(|scope| {
                    self.shared.threads().can_continue(scope.key(previous), now)
                });
            if !known {
                return Err(Failed::thread_unknown());
            }
        }
        Ok(scope)
    }

    async fn attempt(
        &self,
        call: &Call,
        picked: &Picked,
    ) -> Result<ServiceResponse<T::Body>, Failed> {
        let opened = self.opened(call, picked.provider).await?;
        let call = opened.as_ref().unwrap_or(call);
        match self.compacted(call, picked).await? {
            Some(response) => Ok(response),
            None => self.send(call, picked).await,
        }
    }

    /// Ask the account's provider, with any checkpoints already opened.
    async fn send(&self, call: &Call, picked: &Picked) -> Result<ServiceResponse<T::Body>, Failed> {
        let from = picked.provider;
        let thread = self.thread_scope(call, picked)?;
        let Prepared {
            body,
            translator,
            fast,
            effort,
            renamed,
        } = self.upstream_body(call, picked)?;
        let session_id = claude_session_id(
            &picked.auth_index,
            call.query
                .session
                .as_ref()
                .map(|session| session.id.as_str()),
            &body,
        );
        // Anthropic refuses `metadata`, where the identity goes, in a count.
        let body = if from == Protocol::Claude
            && picked.kind == CredentialKind::Oauth
            && call.operation != Operation::CountTokens
        {
            claude_identity_body(body, picked, &session_id)
        } else {
            body
        };
        let claude_code = self
            .config
            .client_versions
            .claude_code(self.shared.clock.now());
        let body = if call.client != Protocol::Claude
            && from == Protocol::Claude
            && picked.kind == CredentialKind::Oauth
            && picked.claude_account_uuid.is_some()
            && picked.claude_device_id.is_some()
        {
            claude_code_identity_body(body, &claude_code)
        } else {
            body
        };
        let whole = match call.operation {
            // Only Claude answers without a stream, and only its own clients can read that.
            Operation::Generate => !call.stream && translator.is_none() && from == Protocol::Claude,
            Operation::CountTokens | Operation::Image(_) => true,
        };
        let (base, path) = match (call.operation, from) {
            (Operation::Image(endpoint), _) => {
                (&self.config.codex_base_url, endpoint.upstream_path())
            }
            (Operation::CountTokens, _) => {
                (&self.config.claude_base_url, token_count::UPSTREAM_PATH)
            }
            (Operation::Generate, Protocol::Claude) => {
                (&self.config.claude_base_url, "/v1/messages?beta=true")
            }
            (Operation::Generate, Protocol::Codex) => (&self.config.codex_base_url, "/responses"),
        };
        let url = format!("{}{path}", base.trim_end_matches('/'));
        let mut headers = upstream_headers(call, picked, !whole, fast, &session_id, &claude_code)?;
        if call.operation == Operation::CountTokens {
            token_count::set_betas(&mut headers, &call.body);
        }
        let request = UpstreamRequest {
            method: Method::POST,
            url,
            headers,
            body,
        };
        let token = picked.token.clone().unwrap_or_default();
        let mut meter = Meter::start(&self.shared, call, picked, effort);
        let UpstreamResponse {
            status,
            headers,
            mut body,
        } = self.transport.send(request).await.map_err(|error| {
            let mut message = Value::String(error.0);
            redact(&mut message, &token);
            let message = message.as_str().unwrap_or_default();
            meter.failed(Failed {
                error: ApiError::new(
                    call.client,
                    502,
                    "upstream_unreachable",
                    format!("upstream unreachable: {message}"),
                ),
                failure: Failure {
                    error: RuntimeError {
                        message: message.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            })
        })?;
        meter.answered(&headers);

        if !status.is_success() {
            // What arrived of the explanation is still worth showing.
            let (bytes, _) = read_up_to(&mut body, MAX_ERROR_BODY).await;
            let root = serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
            let detail = error_detail(from, status.as_u16(), root, &token);
            let relay = call.operation == Operation::Generate
                && is_thread_error(from, status.as_u16(), &detail);
            let now = self.shared.clock.now();
            let spares_account = call.operation == Operation::CountTokens
                && status == StatusCode::NOT_FOUND
                && !token_count::names_model(
                    &detail.kind,
                    detail.code.as_deref(),
                    &detail.message,
                    &call.query.model,
                );
            let mut failed = classify(
                from,
                status.as_u16(),
                &headers,
                detail,
                now,
                self.shared.claude_reset_grace,
            );
            if spares_account {
                failed.failure.error.code = CODE_CONNECTION_LIFECYCLE.into();
            }
            if relay {
                failed.error.relayed = Some(Box::new(relayed(&headers, bytes, &token)));
            }
            return Err(meter.failed(failed));
        }
        if whole {
            let (bytes, cut) = read_up_to(&mut body, MAX_ANSWER).await;
            if let Some(why) = cut {
                return Err(meter.failed(Failed::cut_off(call.client, &why)));
            }
            let expected = match call.operation {
                Operation::Generate => true,
                Operation::CountTokens => token_count::is_answer(&bytes),
                Operation::Image(_) => images::is_answer(&bytes),
            };
            if !expected {
                return Err(meter.failed(Failed::cut_off(
                    call.client,
                    "it is not the answer this endpoint gives",
                )));
            }
            if let Some(scope) = thread {
                let answer: Value = serde_json::from_slice(&bytes).unwrap_or_default();
                self.shared
                    .remember_answer(scope, answer["id"].as_str().unwrap_or_default());
            }
            meter.finished(&bytes);
            self.shared.record(&picked.id, &call.query, Ok(()));
            return Ok(json_response(bytes));
        }

        let mut source = Source {
            shared: self.shared.clone(),
            body,
            frames: Frames::default(),
            from,
            client: call.client,
            translator,
            renamed,
            headers,
            token,
            sequence: 0,
            thread,
            message_id: String::new(),
            compaction: Watched::new(&self.shared, call, picked),
            meter,
            refusal_key: self.refusal_key(call),
            goes_on: call.stream,
            response_id: String::new(),
        };
        if !call.stream {
            let answer = source.collect().await?;
            self.shared.record(&picked.id, &call.query, Ok(()));
            return Ok(json_response(answer.to_string().into_bytes()));
        }
        let mut events = EventStream {
            source,
            account_id: picked.id.clone(),
            query: call.query.clone(),
            ready: VecDeque::new(),
            done: false,
        };
        events.open().await?;
        Ok(ServiceResponse {
            status: StatusCode::OK,
            headers: stream_headers(),
            body: ServiceBody::Events(Box::new(events)),
        })
    }

    fn upstream_body(&self, call: &Call, picked: &Picked) -> Result<Prepared, Failed> {
        let to = picked.provider;
        let own = |body: Vec<u8>, fast: bool, effort: Option<String>| Prepared {
            body,
            translator: None,
            fast,
            effort,
            renamed: false,
        };
        match call.operation {
            Operation::Generate => {}
            Operation::CountTokens => {
                return Ok(own(
                    token_count::upstream_body(&call.raw, &call.body),
                    call.body["speed"] == "fast",
                    None,
                ));
            }
            Operation::Image(_) => return Ok(own(call.raw.clone(), false, None)),
        }
        let model = call.query.model.as_str();
        let models = self
            .models
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let info = models.get(model);
        let thinking = info.map_or(Thinking::Unknown, |info| info.thinking.limits());
        let translated = match (call.client, to) {
            (Protocol::Claude, Protocol::Claude) => {
                return Ok(own(
                    call.raw.clone(),
                    call.body["speed"] == "fast",
                    metering::effort(to, &call.body),
                ));
            }
            (Protocol::Codex, Protocol::Codex) => {
                let mut body = codex_body(&call.body);
                let renamed = self.agent_models().is_some()
                    && call.is_from_codex()
                    && multi_agent::rename(&mut body);
                // Untouched bytes keep the client's key order.
                let bytes = if body == call.body {
                    call.raw.clone()
                } else {
                    body.to_string().into_bytes()
                };
                return Ok(Prepared {
                    renamed,
                    ..own(bytes, false, metering::effort(to, &body))
                });
            }
            (Protocol::Codex, Protocol::Claude) => {
                let output_limit = info.and_then(|info| info.output_limit);
                responses_request_to_claude(
                    &call.body,
                    ClaudeTarget {
                        model,
                        output_limit,
                        thinking,
                        stream: true,
                    },
                )
                .map(|mut body| {
                    // Sessions often pause for longer than five minutes. Only OAuth requests
                    // carry the beta that allows the longer lifetime.
                    let lifetime = match picked.kind {
                        CredentialKind::Oauth => CacheLifetime::OneHour,
                        CredentialKind::ApiKey => CacheLifetime::FiveMinutes,
                    };
                    // First, since a breakpoint may go on an image.
                    claude_image::fit_request(&mut body);
                    translation::ensure_claude_cache_control(&mut body, lifetime);
                    if refusal::can_fall_back(model) {
                        body["fallbacks"] = json!("default");
                    }
                    body
                })
                .and_then(|body| {
                    let mut way_back =
                        ClaudeToResponses::new(&call.body, self.shared.clock.now() / 1000)?;
                    way_back.announce(call.announce.clone());
                    Ok((body, Translator::ToCodex(Box::new(way_back))))
                })
            }
            (Protocol::Claude, Protocol::Codex) => {
                claude_request_to_responses(&call.body, CodexTarget { model, thinking }).and_then(
                    |body| {
                        // Claude's clients know only the model they asked for.
                        let way_back = ResponsesToClaude::new(&call.body, call.selected.clone())?;
                        Ok((body, Translator::ToClaude(Box::new(way_back))))
                    },
                )
            }
        };
        let (body, translator) = translated.map_err(|error| {
            Failed::untranslatable(
                call.client,
                400,
                &format!("cannot serve this request with {model}"),
                &error,
            )
        })?;
        Ok(Prepared {
            fast: body["speed"] == "fast",
            effort: metering::effort(to, &body),
            body: body.to_string().into_bytes(),
            translator: Some(translator),
            renamed: false,
        })
    }
}

/// A call as its provider gets it.
struct Prepared {
    body: Vec<u8>,
    /// The way back for the answer.
    translator: Option<Translator>,
    /// Whether it asks for fast mode.
    fast: bool,
    effort: Option<String>,
    /// Whether the answer needs [`multi_agent::restore`].
    renamed: bool,
}

/// The edits the Codex backend needs on its own clients' requests.
fn codex_body(body: &Value) -> Value {
    /// The backend refuses this one field of the clients' bookkeeping.
    fn drop_token_counts(value: &mut Value) {
        match value {
            Value::Array(items) => items.iter_mut().for_each(drop_token_counts),
            Value::Object(fields) => {
                if let Some(Value::Object(kept)) =
                    fields.get_mut("internal_chat_message_metadata_passthrough")
                {
                    kept.remove("content_token_count");
                }
                fields.values_mut().for_each(drop_token_counts);
            }
            _ => {}
        }
    }
    let mut body = body.clone();
    drop_token_counts(&mut body);
    drop_foreign_reasoning(&mut body);
    if let Some(fields) = body.as_object_mut() {
        for key in [
            "previous_response_id",
            "generate",
            "prompt_cache_retention",
            "safety_identifier",
            "stream_options",
        ] {
            fields.remove(key);
        }
        fields.insert("stream".into(), json!(true));
        if fields.get("instructions").is_none_or(Value::is_null) {
            fields.insert("instructions".into(), json!(""));
        }
    }
    body
}

/// Another provider's reasoning, from before the conversation came to GPT, keeps only its visible
/// summary. Without `encrypted_content` its id would name an item the backend did not store.
fn drop_foreign_reasoning(body: &mut Value) {
    let items = body.get_mut("input").and_then(Value::as_array_mut);
    for item in items.into_iter().flatten() {
        let own = match item.get("encrypted_content") {
            Some(Value::String(text)) => translation::is_codex_reasoning(text),
            _ => false,
        };
        if item["type"] != "reasoning" || own {
            continue;
        }
        if let Some(fields) = item.as_object_mut() {
            fields.shift_remove("encrypted_content");
            fields.shift_remove("id");
        }
    }
}

/// Whether a provider gets this header from its own client. All others stay here.
fn forwarded(provider: Protocol, name: &str) -> bool {
    match provider {
        Protocol::Claude => {
            const PREFIXES: [&str; 4] = [
                "anthropic-",
                "x-stainless-",
                "x-claude-code-",
                "x-claude-remote-",
            ];
            PREFIXES.iter().any(|prefix| name.starts_with(prefix))
                || matches!(
                    name,
                    "user-agent"
                        | "x-app"
                        | "x-client-request-id"
                        | "x-client-app"
                        | "x-anthropic-additional-protection"
                )
        }
        Protocol::Codex => matches!(
            name,
            "user-agent"
                | "originator"
                | "version"
                | "x-codex-beta-features"
                | "x-codex-turn-metadata"
                | "x-codex-window-id"
                | "x-client-request-id"
                | "thread-id"
                | "session-id"
                | "x-openai-internal-codex-responses-lite"
        ),
    }
}

/// A stable UUID-shaped session identifier for one Claude conversation. Prefer the caller's
/// bounded session identity; when there is none, bind the request body so retries of the same
/// request remain stable without persisting a credential or inventing one account-wide ID.
fn claude_session_id(auth_index: &str, session: Option<&str>, body: &[u8]) -> String {
    let mut bytes: [u8; 16] = Sha256::new()
        .chain_update(b"pool-proxy:claude-session:v1\0")
        .chain_update(auth_index.as_bytes())
        .chain_update(session.unwrap_or_default().as_bytes())
        .chain_update(body)
        .finalize()[..16]
        .try_into()
        .expect("a SHA-256 prefix has 16 bytes");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

/// Add the credential-bound Claude OAuth identity that the Go executor puts in
/// `metadata.user_id`. Account UUID and device ID must already be present in the
/// credential file; this function never generates or persists either value.
fn claude_identity_body(body: Vec<u8>, picked: &Picked, session_id: &str) -> Vec<u8> {
    let (Some(account_uuid), Some(device_id)) = (
        picked.claude_account_uuid.as_deref(),
        picked.claude_device_id.as_deref(),
    ) else {
        return body;
    };
    let Ok(mut root) = serde_json::from_slice::<Value>(&body) else {
        return body;
    };
    let Some(object) = root.as_object_mut() else {
        return body;
    };
    let metadata = object
        .entry("metadata")
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(metadata) = metadata.as_object_mut() else {
        return body;
    };
    let mut identity = metadata
        .get("user_id")
        .and_then(Value::as_str)
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    identity.insert("device_id".into(), Value::String(device_id.into()));
    identity.insert("account_uuid".into(), Value::String(account_uuid.into()));
    identity.insert("session_id".into(), Value::String(session_id.into()));
    let Ok(encoded) = serde_json::to_string(&Value::Object(identity)) else {
        return body;
    };
    metadata.insert("user_id".into(), Value::String(encoded));
    serde_json::to_vec(&root).unwrap_or(body)
}

/// The Go proxy's OAuth cloak starts translated Codex turns with the two stable
/// Claude Code system blocks. The short fingerprint is derived from the first
/// user text exactly as the installed client does; no credential is involved.
fn claude_code_identity_body(body: Vec<u8>, version: &str) -> Vec<u8> {
    let Ok(mut root) = serde_json::from_slice::<Value>(&body) else {
        return body;
    };
    let Some(object) = root.as_object_mut() else {
        return body;
    };
    let message_text = object
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| messages.iter().find(|message| message["role"] == "user"))
        .and_then(|message| match &message["content"] {
            Value::String(text) => Some(text.as_str()),
            Value::Array(parts) => parts.iter().rev().find_map(|part| {
                (part["type"] == "text")
                    .then(|| part["text"].as_str())
                    .flatten()
            }),
            _ => None,
        })
        .unwrap_or_default();
    let selected: String = [4, 7, 20]
        .into_iter()
        .map(|index| message_text.chars().nth(index).unwrap_or('0'))
        .collect();
    let hash =
        hex_lower(&Sha256::digest(format!("59cf53e54c78{selected}{version}").as_bytes())[..3]);
    let billing = json!({
        "type": "text",
        "text": format!("x-anthropic-billing-header: cc_version={version}.{hash}; cc_entrypoint=cli;")
    });
    let identity = json!({
        "type": "text",
        "text": CLAUDE_CODE_IDENTITY,
        "cache_control": CacheLifetime::OneHour.marker()
    });
    let system = object
        .entry("system")
        .or_insert_with(|| Value::Array(Vec::new()));
    let Some(blocks) = system.as_array_mut() else {
        return body;
    };
    blocks.insert(0, identity);
    blocks.insert(0, billing);
    serde_json::to_vec(&root).unwrap_or(body)
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// A UUID-shaped request id for Anthropic's first-party client fingerprint. It is derived from
/// the request rather than a credential, so retries do not expose or persist a secret.
fn claude_request_id(auth_index: &str, body: &[u8]) -> String {
    let mut bytes: [u8; 16] = Sha256::new()
        .chain_update(b"pool-proxy:claude-request:v1\0")
        .chain_update(auth_index.as_bytes())
        .chain_update(body)
        .finalize()[..16]
        .try_into()
        .expect("a SHA-256 prefix has 16 bytes");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

fn upstream_headers(
    call: &Call,
    picked: &Picked,
    stream: bool,
    fast: bool,
    session_id: &str,
    claude_code: &str,
) -> Result<HeaderMap, Failed> {
    let provider = picked.provider;
    let mut headers = HeaderMap::new();
    if call.client == provider {
        for (name, value) in call
            .headers
            .iter()
            .filter(|(name, _)| forwarded(provider, name.as_str()))
        {
            headers.append(name.clone(), value.clone());
        }
    }
    let oauth = picked.kind == CredentialKind::Oauth;
    let by_key = provider == Protocol::Claude && !oauth;
    let credential = picked.token.as_deref().and_then(|token| {
        HeaderValue::from_str(&if by_key {
            token.to_string()
        } else {
            format!("Bearer {token}")
        })
        .ok()
    });
    let Some(mut credential) = credential else {
        let message = "the account has no usable access token";
        return Err(Failed {
            error: ApiError::new(call.client, 503, "auth_unavailable", message),
            failure: Failure {
                error: RuntimeError::http(401, message),
                ..Default::default()
            },
        });
    };
    credential.set_sensitive(true);
    headers.insert(
        if by_key {
            HeaderName::from_static("x-api-key")
        } else {
            AUTHORIZATION
        },
        credential,
    );
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(
        ACCEPT,
        HeaderValue::from_static(if stream {
            "text/event-stream"
        } else {
            "application/json"
        }),
    );
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    headers
        .entry(USER_AGENT)
        .or_insert(HeaderValue::from_static(PROXY_USER_AGENT));
    match provider {
        Protocol::Claude => {
            // Go's ApplyClaudeLegacyDeviceHeaders path supplies this profile for translated
            // Codex requests and for callers that did not provide a complete native profile.
            if headers
                .get(USER_AGENT)
                .is_some_and(|value| value.as_bytes() == PROXY_USER_AGENT.as_bytes())
            {
                let agent = format!("claude-cli/{claude_code} (external, cli)");
                headers.insert(
                    USER_AGENT,
                    HeaderValue::from_str(&agent).expect("a version is digits and dots"),
                );
            }
            headers
                .entry("anthropic-dangerous-direct-browser-access")
                .or_insert(HeaderValue::from_static("true"));
            headers
                .entry("x-app")
                .or_insert(HeaderValue::from_static("cli"));
            headers
                .entry("x-stainless-retry-count")
                .or_insert(HeaderValue::from_static("0"));
            headers
                .entry("x-stainless-runtime")
                .or_insert(HeaderValue::from_static("node"));
            headers
                .entry("x-stainless-lang")
                .or_insert(HeaderValue::from_static("js"));
            headers
                .entry("x-stainless-package-version")
                .or_insert(HeaderValue::from_static(CLAUDE_FINGERPRINT_PACKAGE));
            headers
                .entry("x-stainless-runtime-version")
                .or_insert(HeaderValue::from_static(CLAUDE_FINGERPRINT_RUNTIME));
            headers
                .entry("x-stainless-os")
                .or_insert(HeaderValue::from_static(CLAUDE_FINGERPRINT_OS));
            headers
                .entry("x-stainless-arch")
                .or_insert(HeaderValue::from_static(CLAUDE_FINGERPRINT_ARCH));
            if call.operation != Operation::CountTokens {
                headers
                    .entry("x-stainless-timeout")
                    .or_insert(HeaderValue::from_static("600"));
            }
            if !headers.contains_key("x-claude-code-session-id") {
                headers.insert(
                    "x-claude-code-session-id",
                    HeaderValue::from_str(&session_id).expect("session UUID is a valid header"),
                );
            }
            headers.entry("x-client-request-id").or_insert_with(|| {
                HeaderValue::from_str(&claude_request_id(&picked.auth_index, &call.raw))
                    .expect("request UUID is a valid header")
            });
            // api.anthropic.com uses JSON negotiation even when the response body is an SSE
            // stream. The Go proxy advertises compression and keeps the HTTP connection alive.
            headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
            headers.insert(
                ACCEPT_ENCODING,
                HeaderValue::from_static("gzip, deflate, br, zstd"),
            );
            headers.insert("connection", HeaderValue::from_static("keep-alive"));
            headers
                .entry("anthropic-version")
                .or_insert(HeaderValue::from_static(CLAUDE_VERSION));
            let given: Vec<&str> = headers
                .get_all("anthropic-beta")
                .iter()
                .filter_map(|v| v.to_str().ok())
                .collect();
            let mut betas: Vec<&str> = given
                .iter()
                .flat_map(|v| v.split(','))
                .map(str::trim)
                .filter(|b| !b.is_empty())
                .collect();
            // A Codex request translated to Claude is an unconfirmed caller in the Go proxy. It
            // receives the measured Claude Code baseline rather than an empty beta header.
            if call.client != Protocol::Claude {
                betas.clear();
                betas.extend([
                    CLAUDE_CODE_BETA,
                    CLAUDE_INTERLEAVED_THINKING_BETA,
                    CLAUDE_REDACT_THINKING_BETA,
                    CLAUDE_THINKING_TOKEN_COUNT_BETA,
                    CLAUDE_CONTEXT_MANAGEMENT_BETA,
                    CLAUDE_PROMPT_CACHING_SCOPE_BETA,
                    CLAUDE_MID_CONVERSATION_SYSTEM_BETA,
                    CLAUDE_EFFORT_BETA,
                ]);
            }
            for (wanted, beta) in [(oauth, CLAUDE_OAUTH_BETA), (fast, CLAUDE_FAST_BETA)] {
                if wanted && !betas.contains(&beta) {
                    betas.push(beta);
                }
            }
            if call.client != Protocol::Claude
                && oauth
                && !betas.contains(&CLAUDE_FALLBACK_CREDIT_BETA)
            {
                betas.push(CLAUDE_FALLBACK_CREDIT_BETA);
            }
            if call.client != Protocol::Claude && refusal::can_fall_back(&call.query.model) {
                betas.push(refusal::FALLBACK_BETA);
            }
            if call.client != Protocol::Claude
                && oauth
                && !betas.contains(&CLAUDE_EXTENDED_CACHE_TTL_BETA)
            {
                betas.push(CLAUDE_EXTENDED_CACHE_TTL_BETA);
            }
            if let Some(value) = HeaderValue::from_str(&betas.join(","))
                .ok()
                .filter(|v| !v.is_empty())
            {
                headers.insert("anthropic-beta", value);
            }
        }
        Protocol::Codex => {
            let id = picked.chatgpt_account_id.as_deref().filter(|_| oauth);
            if let Some(id) = id.and_then(|id| HeaderValue::from_str(id).ok()) {
                headers.insert("chatgpt-account-id", id);
            }
        }
    }
    Ok(headers)
}

fn json_response<B>(body: Vec<u8>) -> ServiceResponse<B> {
    ServiceResponse {
        status: StatusCode::OK,
        headers: HeaderMap::from_iter([(
            CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )]),
        body: ServiceBody::Full(Some(body)),
    }
}

fn stream_headers() -> HeaderMap {
    HeaderMap::from_iter([
        (CONTENT_TYPE, HeaderValue::from_static("text/event-stream")),
        (CACHE_CONTROL, HeaderValue::from_static("no-cache")),
    ])
}

/// The body, and why it is incomplete if it is.
async fn read_up_to<B: UpstreamBody>(body: &mut B, limit: usize) -> (Vec<u8>, Option<String>) {
    let mut out = Vec::new();
    loop {
        match body.chunk().await {
            Ok(Some(bytes)) if out.len() + bytes.len() > limit => {
                out.extend_from_slice(&bytes[..limit - out.len()]);
                return (out, Some(format!("it is larger than {limit} bytes")));
            }
            Ok(Some(bytes)) => out.extend(bytes),
            Ok(None) => return (out, None),
            Err(error) => return (out, Some(error.0)),
        }
    }
}

// --- Streams ---

/// Cuts a byte stream into server-sent events, each with its closing blank line.
#[derive(Default)]
struct Frames {
    buffer: Vec<u8>,
    /// No event ends before this.
    scanned: usize,
}

impl Frames {
    fn next(&mut self) -> Option<Vec<u8>> {
        while let Some(found) = self.buffer[self.scanned..].iter().position(|b| *b == b'\n') {
            let line_end = self.scanned + found + 1;
            let blank = match &self.buffer[line_end..] {
                [b'\n', ..] => 1,
                [b'\r', b'\n', ..] => 2,
                // The rest of a blank line may be in the next chunk.
                [] | [b'\r'] => {
                    self.scanned = line_end - 1;
                    return None;
                }
                _ => {
                    self.scanned = line_end;
                    continue;
                }
            };
            self.scanned = 0;
            let rest = self.buffer.split_off(line_end + blank);
            return Some(std::mem::replace(&mut self.buffer, rest));
        }
        self.scanned = self.buffer.len();
        None
    }
}

/// The JSON payload of an event: `Ok(None)` for a comment, a keep-alive or `[DONE]`.
fn payload(frame: &[u8]) -> Result<Option<Value>, serde_json::Error> {
    let text = String::from_utf8_lossy(frame);
    let data: Vec<&str> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .collect();
    match data.join("\n").as_str() {
        "" | "[DONE]" => Ok(None),
        data => serde_json::from_str(data).map(Some),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// Carries no output, so the attempt can still be replaced without the client noticing.
    Handshake,
    Output,
    Done,
}

fn stage(from: Protocol, event: &Value) -> Stage {
    let empty = |holder: &Value, key: &str| match holder.get(key) {
        None | Some(Value::Null) => true,
        Some(value) => value.as_array().is_some_and(Vec::is_empty),
    };
    let holdable = match (from, event["type"].as_str().unwrap_or_default()) {
        (Protocol::Claude, "message_stop")
        | (Protocol::Codex, "response.completed" | "response.incomplete") => {
            return Stage::Done;
        }
        (Protocol::Claude, kind) => matches!(kind, "message_start" | "ping" | ""),
        (_, "response.created" | "response.in_progress" | "response.metadata") => true,
        (_, "codex.rate_limits" | "codex.response.metadata") => true,
        // Reasoning models open an empty item, think, and may only then be refused.
        (_, "response.output_item.added") => match event["item"]["type"].as_str() {
            Some("reasoning") => {
                empty(&event["item"], "summary") && empty(&event["item"], "content")
            }
            Some("message") => empty(&event["item"], "content"),
            _ => false,
        },
        (_, "response.reasoning_summary_part.added" | "response.content_part.added") => event
            ["part"]["text"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .is_empty(),
        _ => false,
    };
    if holdable {
        Stage::Handshake
    } else {
        Stage::Output
    }
}

enum Translator {
    ToCodex(Box<ClaudeToResponses>),
    ToClaude(Box<ResponsesToClaude>),
}

impl Translator {
    fn push(&mut self, event: &Value) -> Result<Vec<Value>, TranslateError> {
        match self {
            Translator::ToCodex(stream) => stream.push(event),
            Translator::ToClaude(stream) => stream.push(event),
        }
    }
}

fn frames_of(events: &[Value]) -> Vec<u8> {
    events
        .iter()
        .map(sse_frame)
        .collect::<String>()
        .into_bytes()
}

/// One upstream event, ready for the client.
struct Piece {
    events: Vec<Value>,
    /// The event as it came, when it needs no translation.
    raw: Option<Vec<u8>>,
    stage: Stage,
}

/// A provider's stream, read event by event.
struct Source<B> {
    shared: Arc<Shared>,
    body: B,
    frames: Frames,
    from: Protocol,
    client: Protocol,
    translator: Option<Translator>,
    /// See [`Prepared::renamed`].
    renamed: bool,
    headers: HeaderMap,
    token: String,
    /// The last sequence number Codex sent.
    sequence: u64,
    thread: Option<ThreadScope>,
    /// The id of a Claude answer that is part of a thread.
    message_id: String,
    compaction: Option<Watched>,
    meter: Meter,
    /// See [`Call::refusal_key`].
    refusal_key: Option<String>,
    /// Whether Codex can be told to ask again.
    goes_on: bool,
    /// The id of a GPT answer.
    response_id: String,
}

impl<B: UpstreamBody> Source<B> {
    async fn step(&mut self) -> Result<Piece, Failed> {
        let read = self.read().await;
        read.map_err(|failed| self.meter.failed(failed))
    }

    async fn read(&mut self) -> Result<Piece, Failed> {
        let frame = self.next_frame().await?;
        let mut event = match payload(&frame) {
            Ok(Some(event)) => event,
            Ok(None) => {
                let raw = self.translator.is_none().then_some(frame);
                return Ok(Piece {
                    events: Vec::new(),
                    raw,
                    stage: Stage::Handshake,
                });
            }
            Err(_) => return Err(self.cut_off("it holds an event that is not JSON")),
        };
        self.sequence = event["sequence_number"].as_u64().unwrap_or(self.sequence);
        if matches!(event["type"].as_str(), Some("error" | "response.failed")) {
            let status = event_status(self.from, &event);
            let detail = error_detail(self.from, status, event, &self.token);
            let now = self.shared.clock.now();
            return Err(classify(
                self.from,
                status,
                &self.headers,
                detail,
                now,
                self.shared.claude_reset_grace,
            ));
        }
        let stage = stage(self.from, &event);
        if let Some(scope) = self.thread {
            if event["type"] == "message_start" {
                self.message_id = event["message"]["id"].as_str().unwrap_or_default().into();
            }
            if stage == Stage::Done {
                self.shared.remember_answer(scope, &self.message_id);
            }
        }
        if let Some(watched) = &mut self.compaction {
            watched.observe(&self.shared, &event);
        }
        self.meter.observe(&event);
        if event["type"] == "response.created" {
            self.response_id = event["response"]["id"].as_str().unwrap_or_default().into();
        }
        if let Some(category) =
            refusal::claude_refusal(&event).filter(|_| self.from == Protocol::Claude)
        {
            let moves = self.shared.decline(self.refusal_key.as_deref(), category);
            if let Some(Translator::ToCodex(way_back)) = &mut self.translator {
                way_back.declined(category, moves && self.goes_on);
            }
        }
        let Some(translator) = &mut self.translator else {
            let changed = self.renamed && multi_agent::restore(&mut event);
            return Ok(Piece {
                events: vec![event],
                raw: (!changed).then_some(frame),
                stage,
            });
        };
        match translator.push(&event) {
            Ok(events) => Ok(Piece {
                events,
                raw: None,
                stage,
            }),
            Err(error) => Err(Failed::untranslatable(
                self.client,
                502,
                "cannot translate the upstream answer",
                &error,
            )),
        }
    }

    async fn next_frame(&mut self) -> Result<Vec<u8>, Failed> {
        loop {
            if let Some(frame) = self.frames.next() {
                return Ok(frame);
            }
            match self.body.chunk().await {
                Ok(Some(bytes)) if self.frames.buffer.len() + bytes.len() <= MAX_ANSWER => {
                    self.frames.buffer.extend(bytes)
                }
                Ok(Some(_)) => return Err(self.cut_off("one event is too large")),
                // The last event may lack its blank line.
                Ok(None) if !self.frames.buffer.trim_ascii().is_empty() => {
                    let mut frame = std::mem::take(&mut self.frames).buffer;
                    frame.extend_from_slice(b"\n\n");
                    return Ok(frame);
                }
                Ok(None) => return Err(self.cut_off("it ended before its last event")),
                Err(error) => return Err(self.cut_off(&error.0)),
            }
        }
    }

    fn cut_off(&mut self, why: &str) -> Failed {
        // The error event this becomes is one the provider never numbered.
        self.sequence += 1;
        Failed::cut_off(self.client, why)
    }

    /// The error event that ends the client's stream.
    fn failure_frame(&mut self, error: &ApiError) -> Vec<u8> {
        if let Some(translator) = &mut self.translator {
            let mut detail = error.detail.extra.clone();
            detail.insert("type".into(), json!(error.detail.kind));
            detail.insert("message".into(), json!(error.detail.message));
            if let Some(code) = &error.detail.code {
                detail.insert("code".into(), json!(code));
            }
            // The translator numbers the event and writes it in the client's protocol.
            if let Ok(events) = translator.push(&json!({"type": "error", "error": detail})) {
                return frames_of(&events);
            }
        }
        let event = match self.client {
            Protocol::Codex => error.codex_event(self.sequence),
            Protocol::Claude => error.claude_event(),
        };
        frames_of(&[event])
    }

    /// Read the stream to its end and give the whole answer, for a client that did not ask for
    /// a stream.
    async fn collect(&mut self) -> Result<Value, Failed> {
        let mut message = MessageBuilder::default();
        let mut response = None;
        // Finished Codex output items, which the final event may leave out.
        let mut items = BTreeMap::new();
        loop {
            let piece = self.step().await?;
            for mut event in piece.events {
                if self.client == Protocol::Claude {
                    message.add(&event);
                    continue;
                }
                match event["type"].as_str() {
                    Some("response.output_item.done") => {
                        let index = event["output_index"].as_u64().unwrap_or(items.len() as u64);
                        items.insert(index, event["item"].take());
                    }
                    Some("response.completed" | "response.incomplete" | "response.failed") => {
                        response = Some(event["response"].take())
                    }
                    _ => {}
                }
            }
            if piece.stage == Stage::Done {
                break;
            }
        }
        let answer = match self.client {
            Protocol::Claude => message.finish(),
            Protocol::Codex => response.filter(Value::is_object).map(|mut response| {
                if response["output"].as_array().is_none_or(Vec::is_empty) {
                    response["output"] = items.into_values().collect();
                }
                response
            }),
        };
        answer.ok_or_else(|| self.cut_off("it holds no complete response"))
    }
}

/// Builds a Claude message from the events of its stream.
#[derive(Default)]
struct MessageBuilder {
    message: Value,
    content: Vec<Value>,
    tool_input: String,
}

impl MessageBuilder {
    fn add(&mut self, event: &Value) {
        match event["type"].as_str().unwrap_or_default() {
            "message_start" => self.message = event["message"].clone(),
            "content_block_start" => {
                self.content.push(event["content_block"].clone());
                self.tool_input.clear();
            }
            "content_block_delta" => {
                let Some(block) = self.content.last_mut() else {
                    return;
                };
                let delta = &event["delta"];
                for key in ["text", "thinking", "signature"] {
                    if let Some(more) = delta[key].as_str() {
                        let text = block[key].as_str().unwrap_or_default();
                        block[key] = json!(format!("{text}{more}"));
                    }
                }
                self.tool_input
                    .push_str(delta["partial_json"].as_str().unwrap_or_default());
            }
            "content_block_stop" => {
                if let (Some(block), Ok(input)) = (
                    self.content.last_mut(),
                    serde_json::from_str::<Value>(&self.tool_input),
                ) {
                    block["input"] = input;
                }
                self.tool_input.clear();
            }
            "message_delta" => {
                for (key, value) in event["delta"].as_object().into_iter().flatten() {
                    self.message[key.as_str()] = value.clone();
                }
                for (key, value) in event["usage"].as_object().into_iter().flatten() {
                    self.message["usage"][key.as_str()] = value.clone();
                }
            }
            _ => {}
        }
    }

    fn finish(mut self) -> Option<Value> {
        self.message.get("id")?;
        self.message["content"] = self.content.into();
        Some(self.message)
    }
}

/// An answer on its way to a streaming client. It reports how the stream ended to the account;
/// one the client abandons reports nothing.
pub struct EventStream<B> {
    source: Source<B>,
    account_id: String,
    query: RouteQuery,
    ready: VecDeque<Vec<u8>>,
    done: bool,
}

impl<B: UpstreamBody> EventStream<B> {
    /// Hold events back until the first with output. A failure before it can go to another
    /// account, because the client has seen nothing yet.
    async fn open(&mut self) -> Result<(), Failed> {
        for held in 0.. {
            match self.source.step().await {
                Ok(piece) => {
                    let handshake = piece.stage == Stage::Handshake;
                    self.accept(piece);
                    if !handshake || held >= self.source.from.held_events() {
                        break;
                    }
                }
                // Codex reads some of these, such as a full context window, only from a stream.
                Err(failed)
                    if self.source.from == Protocol::Codex
                        && failed.is_request_fault()
                        // It may go to another model instead.
                        && (self.source.refusal_key.is_none()
                            || refusal::openai_refusal(&failed.error).is_none())
                        && !self.ready.is_empty() =>
                {
                    self.fail(failed);
                    break;
                }
                Err(failed) => return Err(failed),
            }
        }
        Ok(())
    }

    async fn chunk(&mut self) -> Option<Vec<u8>> {
        loop {
            if let Some(bytes) = self.ready.pop_front() {
                return Some(bytes);
            }
            if self.done {
                return None;
            }
            match self.source.step().await {
                Ok(piece) => self.accept(piece),
                Err(failed) => self.fail(failed),
            }
        }
    }

    fn accept(&mut self, piece: Piece) {
        let bytes = piece.raw.unwrap_or_else(|| frames_of(&piece.events));
        if !bytes.is_empty() {
            self.ready.push_back(bytes);
        }
        if piece.stage == Stage::Done {
            self.finish(Ok(()));
        }
    }

    fn fail(&mut self, failed: Failed) {
        let source = &self.source;
        let frame = match refusal::openai_refusal(&failed.error) {
            Some(code)
                if refusal::ends_unfinished(source.from, source.client)
                    && source
                        .shared
                        .decline(source.refusal_key.as_deref(), Some(code)) =>
            {
                frames_of(&refusal::unfinished(
                    &source.response_id,
                    code,
                    source.sequence,
                ))
            }
            _ => self.source.failure_frame(&failed.error),
        };
        self.ready.push_back(frame);
        self.finish(Err(&failed.failure));
    }

    fn finish(&mut self, result: Result<(), &Failure>) {
        self.done = true;
        self.source
            .shared
            .record(&self.account_id, &self.query, result);
    }
}
