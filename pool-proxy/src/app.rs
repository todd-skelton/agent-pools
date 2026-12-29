//! The Corten app in front of [`Service`]: client keys, request bodies and streamed answers.
//!
//! | Route | Who | Answer |
//! |---|---|---|
//! | `POST /v1/responses`, `POST /v1/messages` | a client key (Bearer or `x-api-key`) | the service's, as it streams |
//! | `POST /v1/messages/count_tokens`, `POST /v1/images/generations`, `POST /v1/images/edits` | a client key | the service's |
//! | `GET /v1/models` | a client key | [`LiveModels`]', or a 503 when Codex asks and its entries are missing |
//! | `/v0/management/..` | this machine, with the management key (Bearer) | [`Management`]'s |
//! | `GET /healthz` | anyone | `{"status":"ok"}` |
//!
//! Everything else is a 404. The Go proxy also takes keys from `x-goog-api-key` and the query,
//! which this one does not.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;
use std::io::Read;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use corten::extract::bytes_up_to;
use corten::http::{header, Body, HeaderMap, HeaderValue, Request, StatusCode};
use corten::prelude::*;
use corten::{Challenge, ClientIp, Relay};
use pool_proxy::compaction::CallerScope;
use pool_proxy::host::{LiveModels, TokioClock};
use pool_proxy::images::ImageEndpoint;
use pool_proxy::management::{Management, ManagementRequest, Reply};
use pool_proxy::service::{
    ClientRequest, Clock, Protocol, Service, ServiceBody, Transport, UpstreamBody,
};
use serde_json::{json, Value};
use subtle::{Choice, ConstantTimeEq};

use crate::session;

/// The most a management request's body may take. A recovery is three short fields.
const MANAGEMENT_BODY: usize = 64 << 10;

/// No `Debug`: it holds the client keys.
pub struct AppConfig {
    pub api_keys: Vec<String>,
    pub session_affinity: bool,
    /// See [`CallerScope::new`].
    pub caller_scope_aliases: BTreeMap<String, String>,
    /// The most a request body may take, sent or decompressed. Codex sends every image of a thread
    /// again each turn, compaction included, so a thread over the limit could not even be compacted.
    pub body_limit: usize,
    /// How long a body may take to arrive. The answer has no deadline.
    pub body_time: Duration,
    /// How long an answer still streaming when shutdown begins may go on.
    pub shutdown_grace: Duration,
}

impl AppConfig {
    pub fn new(api_keys: Vec<String>, session_affinity: bool) -> AppConfig {
        AppConfig {
            api_keys,
            session_affinity,
            caller_scope_aliases: BTreeMap::new(),
            // What OpenAI takes. Requests to Claude are fitted to its lower limit when translated.
            body_limit: 512 << 20,
            body_time: Duration::from_secs(300),
            // The port is free at once, so the next proxy serves while this one finishes.
            shutdown_grace: Duration::from_secs(300),
        }
    }
}

/// The app for `service`, or why it cannot start.
pub fn app<T: Transport + 'static>(
    service: Arc<Service<T>>,
    management: Arc<Management>,
    models: LiveModels,
    config: AppConfig,
) -> Result<App, String> {
    // The Go proxy lets everyone in without a key.
    if config.api_keys.is_empty() || config.api_keys.iter().any(|key| key.trim().is_empty()) {
        return Err("no client key is configured".into());
    }
    let grace = config.shutdown_grace;
    let sweeper = service.clone();
    let compactor = service.clone();
    let proxy = Proxy(Arc::new(Inner {
        service: Box::new(service),
        management,
        models,
        config,
    }));
    let managed = proxy.clone();
    Ok(App::new(url::router())
        // A model may think, and an outage hold may wait, for minutes before the answer starts.
        .deadline(None)
        .shutdown_grace(grace)
        // Codex sends its turn metadata in a header.
        .max_request_head(64 << 10)
        .task("sweep expired sessions", move |signal| async move {
            loop {
                tokio::select! {
                    _ = signal.aborted() => return,
                    _ = tokio::time::sleep(Duration::from_secs(300)) => sweeper.runtime().sweep(TokioClock.now()),
                }
            }
        })
        // One stopped by shutdown is lost: its conversation needs another GPT compaction to move
        // to Claude.
        .task("write compaction handoffs", move |signal| async move {
            tokio::select! {
                _ = signal.aborted() => {}
                _ = compactor.write_handoffs(|why| eprintln!("pool-proxy: {why}")) => {}
            }
        })
        .api(move |routes| v1::api(routes, proxy).deadline(None).errors(|status, message| Failure(status, message.into())))
        .api(move |routes| {
            v0::api(routes, managed).deadline(Duration::from_secs(30)).errors(|_, message| ManagementFailure(message.into()))
        }))
}

#[derive(Clone)]
pub struct Proxy(Arc<Inner>);

struct Inner {
    service: Box<dyn Serve>,
    management: Arc<Management>,
    models: LiveModels,
    config: AppConfig,
}

/// [`Service::handle`] whatever its transport, since the routes' state is one type.
trait Serve: Send + Sync {
    fn serve(&self, request: ClientRequest) -> Pin<Box<dyn Future<Output = Relay> + Send + '_>>;
    fn count_tokens(
        &self,
        request: ClientRequest,
    ) -> Pin<Box<dyn Future<Output = Relay> + Send + '_>>;
    fn images(
        &self,
        endpoint: ImageEndpoint,
        request: ClientRequest,
    ) -> Pin<Box<dyn Future<Output = Relay> + Send + '_>>;
    /// Blocks while a hashed key is checked or a credential file is written.
    fn manage(&self, management: &Management, request: &ManagementRequest<'_>) -> Option<Reply>;
}

impl<T: Transport + 'static> Serve for Arc<Service<T>> {
    fn serve(&self, request: ClientRequest) -> Pin<Box<dyn Future<Output = Relay> + Send + '_>> {
        Box::pin(async move {
            let answer = self.handle(request).await;
            Relay::new(answer.status, answer.headers, body(answer.body))
        })
    }

    fn count_tokens(
        &self,
        request: ClientRequest,
    ) -> Pin<Box<dyn Future<Output = Relay> + Send + '_>> {
        Box::pin(async move {
            let answer = Service::count_tokens(self, request).await;
            Relay::new(answer.status, answer.headers, body(answer.body))
        })
    }

    fn images(
        &self,
        endpoint: ImageEndpoint,
        request: ClientRequest,
    ) -> Pin<Box<dyn Future<Output = Relay> + Send + '_>> {
        Box::pin(async move {
            let answer = Service::images(self, endpoint, request).await;
            Relay::new(answer.status, answer.headers, body(answer.body))
        })
    }

    fn manage(&self, management: &Management, request: &ManagementRequest<'_>) -> Option<Reply> {
        management.reply(self, request, TokioClock.now())
    }
}

/// Dropping the body drops the provider's, which cancels its request.
fn body<B: UpstreamBody + 'static>(body: ServiceBody<B>) -> Body {
    match body {
        ServiceBody::Full(bytes) => Body::from(bytes.unwrap_or_default()),
        events => {
            let pieces = futures_util::stream::unfold(events, |mut events| async move {
                let piece = events.chunk().await?;
                Some((Ok::<_, Infallible>(piece), events))
            });
            // A model can be quiet for minutes, and no write fails meanwhile.
            Body::from_stream(pieces).ends_with_client()
        }
    }
}

#[corten::routes]
pub mod url {
    #[route("/healthz", get = healthz)]
    pub struct Healthz;
}

#[corten::routes(api = V1, state = Proxy, caller = Client)]
pub mod v1 {
    #[route("/v1")]
    pub struct V1;

    #[route("/v1/responses", post = codex)]
    pub struct Responses;

    #[route("/v1/messages", post = claude)]
    pub struct Messages;

    #[route("/v1/messages/count_tokens", post = count_tokens)]
    pub struct CountTokens;

    #[route("/v1/images/generations", post = image_generations)]
    pub struct ImageGenerations;

    #[route("/v1/images/edits", post = image_edits)]
    pub struct ImageEdits;

    #[route("/v1/models", get = list_models)]
    pub struct ModelList;
}

#[corten::routes(api = V0, state = Proxy)]
pub mod v0 {
    #[route("/v0/management")]
    pub struct V0;

    #[route("/v0/management/{*endpoint}", any = manage)]
    pub struct Endpoint<'a> {
        pub endpoint: &'a str,
    }
}

async fn healthz() -> Relay {
    answer(StatusCode::OK, &json!({"status": "ok"}))
}

/// Someone with one of the configured keys, and the name compaction checkpoints know it by.
#[derive(Clone, Hash)]
pub struct Client(Option<CallerScope>);

impl corten::Identify<Proxy> for Client {
    async fn identify(
        parts: &corten::http::request::Parts,
        proxy: &Proxy,
    ) -> Result<Client, corten::Refused> {
        let bearer = parts.headers.get(header::AUTHORIZATION).and_then(|value| {
            let (scheme, key) = value.as_bytes().split_at_checked(7)?;
            scheme.eq_ignore_ascii_case(b"bearer ").then_some(key)
        });
        let given = [
            bearer,
            parts.headers.get("x-api-key").map(HeaderValue::as_bytes),
        ];
        let known = given
            .into_iter()
            .flatten()
            .map(<[u8]>::trim_ascii)
            .find(|key| {
                let keys = proxy.0.config.api_keys.iter();
                keys.fold(Choice::from(0), |known, own| {
                    known | own.as_bytes().ct_eq(key)
                })
                .into()
            });
        if let Some(key) = known {
            let key = std::str::from_utf8(key).unwrap_or_default();
            return Ok(Client(CallerScope::new(
                key,
                &proxy.0.config.caller_scope_aliases,
            )));
        }
        Err(
            corten::Refused::unauthorized(Challenge::bearer("Agent Pools"))
                .message("Invalid API key"),
        )
    }
}

async fn codex(
    State(proxy): State<Proxy>,
    corten::Caller(client): corten::Caller<Client>,
    request: Request,
) -> Relay {
    infer(&proxy, client, Protocol::Codex, request).await
}

async fn claude(
    State(proxy): State<Proxy>,
    corten::Caller(client): corten::Caller<Client>,
    request: Request,
) -> Relay {
    infer(&proxy, client, Protocol::Claude, request).await
}

async fn count_tokens(
    State(proxy): State<Proxy>,
    _: corten::Caller<Client>,
    request: Request,
) -> Relay {
    special(&proxy, Protocol::Claude, request, |serve, request| {
        serve.count_tokens(request)
    })
    .await
}

async fn image_generations(
    State(proxy): State<Proxy>,
    _: corten::Caller<Client>,
    request: Request,
) -> Relay {
    special(&proxy, Protocol::Codex, request, |serve, request| {
        serve.images(ImageEndpoint::Generations, request)
    })
    .await
}

async fn image_edits(
    State(proxy): State<Proxy>,
    _: corten::Caller<Client>,
    request: Request,
) -> Relay {
    special(&proxy, Protocol::Codex, request, |serve, request| {
        serve.images(ImageEndpoint::Edits, request)
    })
    .await
}

async fn list_models(
    State(proxy): State<Proxy>,
    _: corten::Caller<Client>,
    request: Request,
) -> Relay {
    match proxy
        .0
        .models
        .answer(request.headers(), request.uri().query())
    {
        Some(list) => answer(StatusCode::OK, &list),
        None => {
            let status = StatusCode::SERVICE_UNAVAILABLE;
            answer(
                status,
                &Failure(status, "Codex's model entries are not configured".into()).json(),
            )
        }
    }
}

/// [`Management`] decides who may ask, from the connection's own address. A forwarded request is
/// not from this machine, and refusing it keeps a header from claiming to be: Corten follows
/// `X-Forwarded-For` from the proxies in its `PROXIES` variable.
async fn manage(
    State(proxy): State<Proxy>,
    Params(_): Params<v0::Endpoint<'_>>,
    mut request: Request,
) -> Relay {
    let refuse = |status: StatusCode, message: &str| answer(status, &json!({ "error": message }));
    let forwarded = request.headers().contains_key("x-forwarded-for");
    let peer = match ClientIp::of(&mut request) {
        Ok(Some(ClientIp(peer))) if !forwarded => peer,
        _ => return refuse(StatusCode::FORBIDDEN, "remote management disabled"),
    };
    let (parts, body) = request.into_parts();
    let body = match bytes_up_to(body, MANAGEMENT_BODY).await {
        Ok(Some(body)) => body,
        Ok(None) => {
            return refuse(
                StatusCode::PAYLOAD_TOO_LARGE,
                "the request body is too large",
            )
        }
        Err(_) => {
            return refuse(
                StatusCode::BAD_REQUEST,
                "the request body did not arrive whole",
            )
        }
    };
    let answered = tokio::task::spawn_blocking(move || {
        let request = ManagementRequest {
            peer,
            method: &parts.method,
            path: parts.uri.path_and_query().map_or("", |path| path.as_str()),
            headers: &parts.headers,
            body: &body,
        };
        proxy.0.service.manage(&proxy.0.management, &request)
    });
    let answered = match answered.await {
        Ok(Some(Reply::Answer(answered))) => answered,
        Ok(Some(Reply::Call(call))) => call.send().await,
        Ok(None) => return refuse(StatusCode::NOT_FOUND, "not found"),
        Err(_) => return refuse(StatusCode::INTERNAL_SERVER_ERROR, "the request failed"),
    };
    answer(answered.status, &answered.body)
}

async fn infer(proxy: &Proxy, client: Client, protocol: Protocol, request: Request) -> Relay {
    let config = &proxy.0.config;
    let request = match client_request(config, protocol, request).await {
        Ok(request) => ClientRequest {
            caller: client.0,
            ..request
        },
        Err(response) => return response,
    };
    proxy.0.service.serve(request).await
}

async fn special<F>(proxy: &Proxy, protocol: Protocol, request: Request, call: F) -> Relay
where
    F: FnOnce(&dyn Serve, ClientRequest) -> Pin<Box<dyn Future<Output = Relay> + Send + '_>>,
{
    let request = match client_request(&proxy.0.config, protocol, request).await {
        Ok(request) => request,
        Err(response) => return response,
    };
    call(proxy.0.service.as_ref(), request).await
}

async fn client_request(
    config: &AppConfig,
    protocol: Protocol,
    request: Request,
) -> Result<ClientRequest, Relay> {
    let (parts, body) = request.into_parts();
    let refuse =
        |status: StatusCode, message: &str| answer(status, &Failure(status, message.into()).json());
    let read = tokio::time::timeout(config.body_time, bytes_up_to(body, config.body_limit)).await;
    let body = match read {
        Ok(Ok(Some(bytes))) => Vec::from(bytes),
        Ok(Ok(None)) => {
            return Err(refuse(
                StatusCode::PAYLOAD_TOO_LARGE,
                "the request body is too large",
            ))
        }
        Ok(Err(_)) => {
            return Err(refuse(
                StatusCode::BAD_REQUEST,
                "the request body did not arrive whole",
            ))
        }
        Err(_) => {
            return Err(refuse(
                StatusCode::REQUEST_TIMEOUT,
                "the request body took too long to arrive",
            ))
        }
    };
    let body = decoded(&parts.headers, body, config.body_limit)
        .map_err(|(status, message)| refuse(status, message))?;
    let session = config
        .session_affinity
        .then(|| session::identify(protocol, &parts.headers, &body))
        .flatten();
    Ok(ClientRequest {
        protocol,
        headers: parts.headers,
        body,
        session,
        caller: None,
    })
}

/// The body without its encoding. The Go proxy reads zstd and no other.
fn decoded(
    headers: &HeaderMap,
    body: Vec<u8>,
    limit: usize,
) -> Result<Vec<u8>, (StatusCode, &'static str)> {
    let encoding = headers
        .get(header::CONTENT_ENCODING)
        .map_or(&b""[..], HeaderValue::as_bytes)
        .trim_ascii();
    if encoding.is_empty() || encoding.eq_ignore_ascii_case(b"identity") {
        return Ok(body);
    }
    if !encoding.eq_ignore_ascii_case(b"zstd") {
        return Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "the request body may only be encoded with zstd",
        ));
    }
    let mut out = Vec::new();
    let read = zstd::stream::read::Decoder::new(&body[..])
        .and_then(|decoder| decoder.take(limit as u64 + 1).read_to_end(&mut out));
    match read {
        Err(_) => Err((
            StatusCode::BAD_REQUEST,
            "the request body is not valid zstd",
        )),
        Ok(_) if out.len() > limit => Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "the request body is too large",
        )),
        Ok(_) => Ok(out),
    }
}

fn answer(status: StatusCode, value: &Value) -> Relay {
    let headers = HeaderMap::from_iter([(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    )]);
    Relay::new(status, headers, Body::from(value.to_string()))
}

/// A failure before the service has the request, in the shape the public gateway answers with:
/// Claude's, whose `error.message` Codex's errors have too.
struct Failure(StatusCode, String);

impl Failure {
    fn json(&self) -> Value {
        let kind = match self.0.as_u16() {
            401 => "authentication_error",
            403 => "permission_error",
            404 => "not_found_error",
            413 => "request_too_large",
            400..=499 => "invalid_request_error",
            _ => "api_error",
        };
        json!({"type": "error", "error": {"type": kind, "message": self.1}})
    }
}

impl corten::json::ToJson for Failure {
    fn write_json(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(self.json().to_string().as_bytes());
    }
}

/// A management request that did not reach [`Management`], in the shape it answers with.
struct ManagementFailure(String);

impl corten::json::ToJson for ManagementFailure {
    fn write_json(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(json!({ "error": self.0 }).to_string().as_bytes());
    }
}
