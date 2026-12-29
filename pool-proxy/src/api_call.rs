//! `POST api-call`: a provider call made for pool-core with an account's own token, which never
//! leaves this process otherwise. It changes nothing about the account here and leaves no usage
//! record, also when it is a turn (`/codex/responses`, with which pool-core starts an account's
//! weekly window): that goes to the account it names or fails.
//!
//! Ported from CLIProxyAPI `5b27856` (`internal/api/handlers/management/api_tools.go`).
//!
//! # Where the port knowingly differs
//!
//! - Only the calls pool-core makes are sent (`CALLS` and Claude's reset claim), each with an
//!   account of that provider. Go sends any account's token to any address.
//! - The account must be known. Go sends the call without a token otherwise.
//! - Only the headers pool-core sets are taken (`HEADERS`), and no `proxy_url`.
//! - Of the answer's headers only `Retry-After` is passed on, the one pool-core reads.
//! - There is no time limit here: the host has one for every management request, and dropping
//!   the future of [`ProviderCall::send`] cancels the call.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use http::header::{HeaderName, ACCEPT_ENCODING, AUTHORIZATION, RETRY_AFTER, USER_AGENT};
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use reqwest::Url;
use serde::Deserialize;
use serde_json::{json, Map};

use crate::management::Answer;
use crate::service::{Service, Transport, UpstreamBody, UpstreamRequest};

/// The most of an answer that is read. Usage documents take a few kilobytes.
const MAX_ANSWER: usize = 8 << 20;
const PROXY_USER_AGENT: &str = concat!("pool-proxy/", env!("CARGO_PKG_VERSION"));

/// Provider, method and address without its query, as pool-core's `refresh::adapters` calls them.
const CALLS: [(&str, &str, &str); 8] = [
    ("claude", "GET", "https://api.anthropic.com/api/oauth/usage"),
    (
        "claude",
        "GET",
        "https://api.anthropic.com/api/oauth/profile",
    ),
    ("codex", "GET", "https://chatgpt.com/backend-api/wham/usage"),
    (
        "codex",
        "GET",
        "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits",
    ),
    (
        "codex",
        "POST",
        "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume",
    ),
    (
        "codex",
        "GET",
        "https://chatgpt.com/backend-api/subscriptions",
    ),
    (
        "codex",
        "GET",
        "https://chatgpt.com/backend-api/checkout_pricing_config/configs/US",
    ),
    (
        "codex",
        "POST",
        "https://chatgpt.com/backend-api/codex/responses",
    ),
];
/// Claude's reset claim, with the organization's id between these.
const CLAUDE_CLAIM: (&str, &str) = (
    "https://api.anthropic.com/api/organizations/",
    "/reset_rate_limits",
);

const HEADERS: [&str; 9] = [
    "accept",
    "anthropic-beta",
    "authorization",
    "chatgpt-account-id",
    "content-type",
    "openai-beta",
    "originator",
    "user-agent",
    "x-app",
];

#[derive(Deserialize)]
struct ApiCall {
    #[serde(default)]
    auth_index: String,
    #[serde(default)]
    method: String,
    #[serde(default)]
    url: String,
    /// `$TOKEN$` in a value stands for the account's token.
    #[serde(default)]
    header: Option<BTreeMap<String, String>>,
    #[serde(default)]
    data: Option<String>,
    #[serde(default)]
    proxy_url: Option<String>,
}

/// Any [`Transport`], whose body type does not matter here.
pub(crate) trait Provider: Send + Sync {
    fn call(&self, request: UpstreamRequest) -> Pin<Box<dyn Future<Output = Answer> + Send + '_>>;
}

impl<T: Transport> Provider for T {
    fn call(&self, request: UpstreamRequest) -> Pin<Box<dyn Future<Output = Answer> + Send + '_>> {
        Box::pin(async move {
            let answer = exchange(self, request).await;
            answer.unwrap_or_else(|message| Answer::error(StatusCode::BAD_GATEWAY, message))
        })
    }
}

/// A checked call that still has to be sent.
pub struct ProviderCall {
    provider: Arc<dyn Provider>,
    request: UpstreamRequest,
}

impl ProviderCall {
    /// The provider's refusals are answers too; only one that never came, or not whole, is an
    /// error.
    pub async fn send(self) -> Answer {
        self.provider.call(self.request).await
    }
}

/// The call to send, or why it is refused. A refusal never quotes the request.
pub(crate) fn prepare<T: Transport>(
    provider: Arc<dyn Provider>,
    service: &Service<T>,
    body: &[u8],
) -> Result<ProviderCall, Answer> {
    let refuse = |message: &str| Answer::error(StatusCode::BAD_REQUEST, message);
    let call: ApiCall = serde_json::from_slice(body).map_err(|_| refuse("invalid body"))?;
    if call.proxy_url.is_some_and(|url| !url.trim().is_empty()) {
        return Err(refuse("proxy_url is not supported"));
    }
    let method = call.method.trim().to_ascii_uppercase();
    if method.is_empty() {
        return Err(refuse("missing method"));
    }
    let method = Method::from_bytes(method.as_bytes()).map_err(|_| refuse("invalid method"))?;
    if call.url.trim().is_empty() {
        return Err(refuse("missing url"));
    }
    let mut url = Url::parse(call.url.trim()).map_err(|_| refuse("invalid url"))?;
    url.set_fragment(None);

    let mut given = call.header.unwrap_or_default();
    {
        let runtime = service.runtime();
        let index = call.auth_index.trim();
        let account = runtime
            .accounts()
            .find(|account| !index.is_empty() && account.profile.auth_index == index);
        let account =
            account.ok_or_else(|| Answer::error(StatusCode::NOT_FOUND, "auth not found"))?;
        if !allowed(&account.profile.provider, &method, &url) {
            return Err(Answer::error(
                StatusCode::FORBIDDEN,
                "this provider call is not allowed",
            ));
        }
        runtime
            .substitute_token(index, &mut given)
            .map_err(|_| refuse("auth token not found"))?;
    }
    let mut headers = HeaderMap::new();
    for (name, value) in &given {
        let name =
            HeaderName::from_bytes(name.trim().as_bytes()).map_err(|_| refuse("invalid header"))?;
        if !HEADERS.contains(&name.as_str()) {
            return Err(refuse("a header is not allowed"));
        }
        let mut value =
            HeaderValue::from_str(value.trim()).map_err(|_| refuse("invalid header"))?;
        value.set_sensitive(name == AUTHORIZATION);
        headers.insert(name, value);
    }
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    headers
        .entry(USER_AGENT)
        .or_insert(HeaderValue::from_static(PROXY_USER_AGENT));
    let body = call.data.unwrap_or_default().into_bytes();
    // The address as parsed, so that what was checked is what is called.
    Ok(ProviderCall {
        provider,
        request: UpstreamRequest {
            method,
            url: url.into(),
            headers,
            body,
        },
    })
}

/// Compares whole addresses, so another scheme, port, user or path is another call.
fn allowed(provider: &str, method: &Method, url: &Url) -> bool {
    let mut address = url.clone();
    address.set_query(None);
    let address = address.as_str();
    if CALLS.contains(&(provider, method.as_str(), address)) {
        return true;
    }
    let organization = address
        .strip_prefix(CLAUDE_CLAIM.0)
        .and_then(|rest| rest.strip_suffix(CLAUDE_CLAIM.1));
    provider == "claude"
        && method == Method::POST
        && organization.is_some_and(|id| {
            id.len() == 36 && id.bytes().all(|b| b == b'-' || b.is_ascii_hexdigit())
        })
}

async fn exchange<T: Transport>(
    transport: &T,
    request: UpstreamRequest,
) -> Result<Answer, &'static str> {
    let mut answer = transport
        .send(request)
        .await
        .map_err(|_| "request failed")?;
    let mut body = Vec::new();
    while let Some(piece) = answer
        .body
        .chunk()
        .await
        .map_err(|_| "failed to read response")?
    {
        if body.len() + piece.len() > MAX_ANSWER {
            return Err("the response is too large");
        }
        body.extend_from_slice(&piece);
    }
    let mut header = Map::new();
    if let Some(wait) = answer
        .headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
    {
        header.insert("Retry-After".into(), json!([wait]));
    }
    Ok(Answer::ok(json!({
        "status_code": answer.status.as_u16(),
        "header": header,
        "body": String::from_utf8_lossy(&body),
    })))
}
