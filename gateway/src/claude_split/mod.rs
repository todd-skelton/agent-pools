//! Claude's first-party control identity with pooled inference. The authenticated loopback
//! CONNECT listener and decrypted API are Corten apps; only api.anthropic.com is intercepted.
//! Control credentials/bodies and response streams pass through unchanged. Pooled requests
//! replace auth; the opt-in catalog also resolves explicit model/effort pairs and adds current
//! runtime identity to the system prompt without changing signed conversation blocks.
pub mod classifier;
pub mod policy;

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use base64::Engine;
use corten::extract::{FromRequestParts, bytes_up_to};
use corten::http::{
    Body, Bytes, HeaderMap, HeaderValue, IntoResponse, Method, Request, Response, StatusCode,
    header,
};
use corten::{
    App, Middleware, Next, Relay,
    upgrade::{Upgrade, tunnel},
};
use futures_util::{Stream, StreamExt, stream};
use policy::Route;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::{
    net::TcpStream,
    sync::{Semaphore, watch},
};
use tokio_rustls::TlsAcceptor;

use crate::intercept::{self, Tunnels, client_left};

pub const MAX_BODY: usize = 32 * 1024 * 1024;
pub type Observe = Arc<dyn Fn(Value) + Send + Sync>;

/// No control credentials are stored here: each request supplies its own first-party login.
#[derive(Clone)]
pub struct Config {
    pub pool_origin: String,
    pub pool_key: String,
    pub proxy_key: String,
    pub control_origin: String,
    pub tls: TlsAcceptor,
    /// Unix seconds; health and new CONNECTs fail closed after expiration.
    pub certificate_expires_at: i64,
    pub max_body_bytes: usize,
    pub header_timeout: Duration,
    pub idle_timeout: Duration,
    /// How long an answer still streaming when the process begins shutdown may go on.
    /// [`Handle::shutdown`] ends it at once.
    pub shutdown_grace: Duration,
    pub observe: Observe,
    /// Additional trust for offline fixture upstreams. Verification is never disabled.
    pub upstream_ca: Option<reqwest::Certificate>,
    /// Explicit opt-in: identity metadata from the sanitized pool model catalog. This is the
    /// starting catalog; [`Handle::replace_catalog`] swaps it while the splitter runs.
    pub model_catalog: Option<crate::model_catalog::Catalog>,
    /// Prototype opt-in: answer auto mode's server review for OpenAI-served models
    /// (classifier.rs). Off unless set.
    pub gpt_classifier: Option<Arc<classifier::Settings>>,
}

impl Config {
    pub fn new(pool_origin: &str, pool_key: &str, proxy_key: &str, tls: TlsAcceptor, certificate_expires_at: i64) -> Self {
        Self {
            pool_origin: pool_origin.into(),
            pool_key: pool_key.into(),
            proxy_key: proxy_key.into(),
            tls,
            certificate_expires_at,
            control_origin: "https://api.anthropic.com".into(),
            max_body_bytes: MAX_BODY,
            header_timeout: Duration::from_secs(180),
            idle_timeout: Duration::from_secs(300),
            shutdown_grace: crate::SHUTDOWN_GRACE,
            observe: Arc::new(|_| {}),
            upstream_ca: None,
            model_catalog: None,
            gpt_classifier: None,
        }
    }
}

struct Shared {
    cfg: Config,
    http: reqwest::Client,
    pool: String,
    control: String,
    auth_hash: [u8; 32],
    tls: RwLock<(TlsAcceptor, i64)>,
    /// Starts as `cfg.model_catalog`; the client's catalog refresh replaces it.
    catalog: RwLock<Option<Arc<crate::model_catalog::Catalog>>>,
    stop: watch::Sender<bool>,
    connections: Arc<Semaphore>,
    active: AtomicUsize,
    /// Model requests: how many are in flight, and when the last one ended.
    inference: Mutex<(usize, Option<Instant>)>,
    instance: String,
    reviewer_threads: classifier::Threads,
}

#[derive(Clone)]
pub struct Handle(Arc<Shared>);

impl Handle {
    pub fn instance_id(&self) -> &str {
        &self.0.instance
    }
    pub fn shutdown(&self) {
        self.0.stop.send_replace(true);
    }
    pub async fn stopped(&self) {
        stopped(self.0.stop.subscribe()).await;
    }
    /// How long no model request has been in flight: `None` while one is, the longest there is when
    /// none came since the start.
    pub fn quiet(&self) -> Option<Duration> {
        self.0.quiet()
    }
    pub fn replace_tls(&self, tls: TlsAcceptor, expires_at: i64) {
        *self.0.tls.write().unwrap_or_else(|e| e.into_inner()) = (tls, expires_at);
    }
    /// Swaps the model catalog for requests that start after this; requests in flight keep the
    /// one they read. An invalid catalog is refused and the current one stays.
    pub fn replace_catalog(&self, catalog: crate::model_catalog::Catalog) -> Result<(), &'static str> {
        catalog.validate()?;
        *self.0.catalog.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(catalog));
        Ok(())
    }
}

impl Shared {
    fn quiet(&self) -> Option<Duration> {
        let (active, ended) = *self.inference.lock().unwrap_or_else(|e| e.into_inner());
        (active == 0).then(|| ended.map_or(Duration::MAX, |at| at.elapsed()))
    }
    fn catalog(&self) -> Option<Arc<crate::model_catalog::Catalog>> {
        self.catalog.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

#[derive(Clone)]
pub struct Proxy(Arc<Shared>);
#[derive(Clone)]
struct Decrypted(Arc<Shared>);

fn origin(raw: &str) -> Result<String, String> {
    let u = reqwest::Url::parse(raw).map_err(|_| "Invalid splitter upstream origin")?;
    let loopback = u
        .host_str()
        .is_some_and(|h| h == "localhost" || h.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_ok_and(|a| a.is_loopback()));
    if !u.username().is_empty()
        || u.password().is_some()
        || u.path() != "/"
        || u.query().is_some()
        || u.fragment().is_some()
        || !(u.scheme() == "https" || (u.scheme() == "http" && loopback))
    {
        return Err("Use HTTPS or loopback HTTP origins without credentials, paths or queries".into());
    }
    Ok(u.origin().ascii_serialization())
}

/// The caller binds loopback only. The transport can also be run on a remote *client*
/// machine with an HTTPS public pool origin and that machine's registered key.
pub fn app(cfg: Config) -> Result<(App<Proxy>, Handle), String> {
    if let Some(catalog) = &cfg.model_catalog { catalog.validate().map_err(str::to_string)?; }
    if cfg.pool_key.is_empty() || cfg.proxy_key.len() < 32 || cfg.pool_key == cfg.proxy_key {
        return Err("Independent pool and local proxy credentials required".into());
    }
    let pool = origin(&cfg.pool_origin)?;
    let control = origin(&cfg.control_origin)?;
    let auth = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("probe:{}", cfg.proxy_key)));
    let mut http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(cfg.idle_timeout);
    if let Some(ca) = &cfg.upstream_ca {
        http = http.add_root_certificate(ca.clone());
    }
    let http = http.build().map_err(|_| "Could not initialize verified upstream TLS")?;
    let (stop, _) = watch::channel(false);
    let shared = Arc::new(Shared {
        tls: RwLock::new((cfg.tls.clone(), cfg.certificate_expires_at)),
        catalog: RwLock::new(cfg.model_catalog.clone().map(Arc::new)),
        cfg,
        http,
        pool,
        control,
        auth_hash: Sha256::digest(auth.as_bytes()).into(),
        stop,
        connections: Arc::new(Semaphore::new(128)),
        active: AtomicUsize::new(0),
        inference: Mutex::default(),
        reviewer_threads: classifier::Threads::default(),
        instance: format!("{:x}", Sha256::digest(format!("{}:{}", std::process::id(), crate::now_ms()).as_bytes())),
    });
    let grace = shared.cfg.shutdown_grace;
    let decrypted = App::new(corten::Routes::new())
        .policy(corten::security::Policy::new().host("api.anthropic.com"))
        .deadline(None)
        .shutdown_grace(grace)
        .max_request_head(64 * 1024)
        .middleware(Decrypted(shared.clone()));
    let (tunnels, incoming) = intercept::channel();
    let (opening, stopping) = (shared.clone(), shared.clone());
    // Every Claude session's tools inherit this proxy (git, gh, doctl, MCP servers), so any
    // destination is tunneled blind; only api.anthropic.com:443 is intercepted. Proxy
    // authorization is checked before anything else, which is what keeps a rebinding page out.
    let app = App::new(corten::Routes::new())
        .policy(corten::security::Policy::new().any_host())
        .deadline(None)
        .shutdown_grace(grace)
        .max_connections(256)
        .connect(move |req| open(opening.clone(), tunnels.clone(), req))
        .task("claude-split-decrypted", move |_| async move {
            intercept::serve(incoming, decrypted, stopped(stopping.stop.subscribe())).await;
        })
        .middleware(Proxy(shared.clone()));
    Ok((app, Handle(shared)))
}

async fn stopped(mut rx: watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    let _ = rx.wait_for(|s| *s).await;
}

fn emit(s: &Shared, event: Value) {
    // Observability must not interrupt transport or disclose a request/URL/credential.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (s.cfg.observe)(event)));
}

fn refuse(status: u16, message: &'static str) -> Response {
    let mut res = Response::new(Body::from(
        json!({"type":"error","error":{"type":"splitter_error","message":message}}).to_string(),
    ));
    *res.status_mut() = StatusCode::from_u16(status).unwrap();
    res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

impl Middleware for Proxy {
    async fn call(&self, req: Request, next: impl Next) -> Response {
        let shared = &self.0;
        let received = req
            .headers()
            .get(header::PROXY_AUTHORIZATION)
            .map(|h| h.as_bytes())
            .unwrap_or_default();
        let hash: [u8; 32] = Sha256::digest(received).into();
        if !bool::from(hash.ct_eq(&shared.auth_hash)) {
            let mut r = refuse(407, "Local proxy authentication required");
            r.headers_mut()
                .insert(header::PROXY_AUTHENTICATE, HeaderValue::from_static("Basic realm=\"Claude splitter\""));
            return r;
        }
        if req.method() == Method::GET && req.uri().path() == "/health" {
            let exp = shared.tls.read().unwrap_or_else(|e| e.into_inner()).1;
            let mut res = Response::new(Body::from(json!({"schema":"claude-splitter/v1","service":"agent-pools-claude-split","instanceId":shared.instance,
                "poolOrigin":shared.pool,"certificateExpiresAt":exp,"certificateValid":exp > (crate::now_ms()/1000.0) as i64,"activeRequests":shared.active.load(Ordering::Relaxed),"inferring":shared.quiet().is_none()}).to_string()));
            res.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            return res;
        }
        if req.method() == Method::POST
            && req.uri().path() == "/shutdown"
            && req
                .headers()
                .get("x-splitter-instance")
                .is_some_and(|v| v.as_bytes() == shared.instance.as_bytes())
        {
            let stop = shared.stop.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(25)).await;
                stop.send_replace(true);
            });
            return Response::new(Body::from("{\"stopping\":true}"));
        }
        if req.method() != Method::CONNECT {
            return refuse(405, "CONNECT only");
        }
        next.run(req).await
    }
}

/// Answers an authorized CONNECT: api.anthropic.com:443 is decrypted here and served by
/// [`Decrypted`]; any other destination is carried blind.
async fn open(shared: Arc<Shared>, tunnels: Tunnels, mut req: Request) -> Response {
    if req.uri().scheme().is_some() || req.uri().path_and_query().is_some() {
        return refuse(400, "CONNECT requires an authority");
    }
    let Some((host, port)) = req
        .uri()
        .authority()
        .and_then(|a| {
            Some((
                a.host().trim_matches(['[', ']']).to_ascii_lowercase(),
                a.port_u16().filter(|p| *p != 0)?,
            ))
        })
        .filter(|(h, _)| policy::tunnel_host(h))
    else {
        return refuse(400, "CONNECT requires host:port");
    };
    let intercept = host == "api.anthropic.com" && port == 443;
    let permit = match shared.connections.clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => return refuse(503, "Too many active tunnels"),
    };
    let tls = shared.tls.read().unwrap_or_else(|e| e.into_inner()).clone();
    if intercept && tls.1 <= (crate::now_ms() / 1000.0) as i64 {
        return refuse(
            503,
            "Splitter certificate expired; renew before reconnecting",
        );
    }
    let remote = if !intercept {
        match tokio::time::timeout(
            Duration::from_secs(15),
            TcpStream::connect((host.as_str(), port)),
        )
        .await
        {
            Ok(Ok(stream)) => Some(stream),
            _ => return refuse(502, "Tunnel upstream unavailable"),
        }
    } else {
        None
    };
    let accepted = tunnel(&mut req, move |mut io, signal| async move {
        let _permit = permit;
        let connected = async {
            if let Some(mut remote) = remote {
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut io, &mut remote) => {}
                    _ = signal.aborted() => {}
                }
            } else if let Ok(Ok(io)) =
                tokio::time::timeout(intercept::HANDSHAKE, tls.0.accept(io)).await
            {
                // Shutdown is the decrypted app's: it lets an answer in progress finish.
                tunnels.carry(io).await;
            }
        };
        tokio::select! { _ = connected => {}, _ = stopped(shared.stop.subscribe()) => {} }
    });
    accepted.unwrap_or_else(IntoResponse::into_response)
}

const HOP: &[&str] = &[
    "connection",
    "proxy-authorization",
    "proxy-authenticate",
    "proxy-connection",
    "keep-alive",
    "transfer-encoding",
    "te",
    "trailer",
    "upgrade",
    "host",
];
fn clean(h: &HeaderMap) -> HeaderMap {
    let mut out = h.clone();
    for name in h.get_all(header::CONNECTION).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')) {
        out.remove(name.trim());
    }
    for h in HOP {
        out.remove(*h);
    }
    out
}

impl Middleware for Decrypted {
    async fn call(&self, req: Request, _next: impl Next) -> Response {
        let s = &self.0;
        let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or_default();
        if !(host.eq_ignore_ascii_case("api.anthropic.com") || host.eq_ignore_ascii_case("api.anthropic.com:443"))
            || req.uri().scheme().is_some()
            || req.uri().authority().is_some()
            || !policy::canonical_path(req.uri().path())
        {
            return refuse(400, "Expected a canonical api.anthropic.com origin-form request");
        }
        let route = policy::classify(req.method(), req.uri().path());
        if route == Route::Unsupported {
            let method = match req.method().as_str() {
                "GET" => "GET", "POST" => "POST", "PUT" => "PUT", "DELETE" => "DELETE",
                "PATCH" => "PATCH", "HEAD" => "HEAD", "OPTIONS" => "OPTIONS", _ => "OTHER",
            };
            emit(s, json!({"route":"unsupported","status":501,"method":method,"endpoint":policy::diagnostic_endpoint(req.uri().path()),"endpointTags":policy::diagnostic_tags(req.uri().path(), &s.cfg.proxy_key)}));
            return refuse(501, "Unsupported API route; no control-account inference fallback");
        }
        let target = format!(
            "{}{}",
            if route == Route::Pool { &s.pool } else { &s.control },
            req.uri().path_and_query().map(|p| p.as_str()).unwrap_or("/")
        );
        if req.headers().contains_key(header::UPGRADE) {
            if route != Route::Control
                || req.method() != Method::GET
                || !req
                    .headers()
                    .get(header::UPGRADE)
                    .is_some_and(|h| h.as_bytes().eq_ignore_ascii_case(b"websocket"))
            {
                return refuse(501, "Only control WebSockets are supported");
            }
            return websocket(s.clone(), req, target).await;
        }
        let left = client_left(req.extensions());
        let (parts, body) = req.into_parts();
        let mut body = match tokio::time::timeout(
            Duration::from_secs(120),
            bytes_up_to(body, s.cfg.max_body_bytes),
        )
        .await
        {
            Ok(Ok(Some(b))) => b,
            Ok(Ok(None) | Err(_)) => return refuse(413, "Request exceeds splitter body limit"),
            Err(_) => return refuse(408, "Request body timed out"),
        };
        let mut identity = None;
        let mut rewritten = false;
        // The request, kept when the splitter must answer auto mode's review itself.
        let mut review: Option<Value> = None;
        if route == Route::Pool && parts.method == Method::POST {
            let catalog = s.catalog();
            let encoding = parts.headers.get(header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()).unwrap_or("identity");
            let mut parsed = match policy::decode(&body, encoding, s.cfg.max_body_bytes) {
                Ok(p) => p,
                Err((code, message)) => return refuse(code, message),
            };
            if let Some(catalog) = &catalog {
                let asked = parsed["model"].clone();
                identity = match catalog.annotate(&mut parsed) {
                    Ok(i) => i,
                    Err(message) => return refuse(422, message),
                };
                if identity.is_some() || parsed["model"] != asked {
                    let encoded = serde_json::to_vec(&parsed).unwrap_or_default();
                    if encoded.len() > s.cfg.max_body_bytes { return refuse(413, "Identity metadata exceeds splitter body limit"); }
                    body = encoded.into();
                    rewritten = true;
                }
            }
            if s.cfg.gpt_classifier.is_some()
                && parts.uri.path() == "/v1/messages"
                && classifier::wanted(&parsed, catalog.as_deref())
            {
                review = Some(parsed);
            }
        }
        let mut headers = clean(&parts.headers);
        if rewritten {
            headers.remove(header::CONTENT_ENCODING);
            headers.remove(header::CONTENT_LENGTH);
        }
        if route == Route::Pool {
            for name in ["authorization", "x-api-key", "cookie", "x-forwarded-for", "x-real-ip"] {
                headers.remove(name);
            }
            let Ok(auth) = HeaderValue::from_str(&format!("Bearer {}", s.cfg.pool_key)) else {
                return refuse(503, "Pool credential invalid");
            };
            headers.insert(header::AUTHORIZATION, auth);
            headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        }
        let inference = route == Route::Pool && parts.method == Method::POST;
        let mut tracker = Tracker::new(s.clone(), route, policy::control_endpoint(&parts.method, parts.uri.path()), inference);
        tracker.identity = identity;
        let side = review.map(|request| (request, target.clone(), headers.clone()));
        // Exactly one upstream attempt. Account failover is the pool's responsibility.
        let sent = s
            .http
            .request(parts.method, target)
            .headers(headers)
            .body(body)
            .send();
        let sent = tokio::select! {
            sent = tokio::time::timeout(s.cfg.header_timeout, sent) => sent,
            // The tracker reports the cancellation; nobody is left to read the answer.
            _ = left => return refuse(502, "Client left before the upstream answered"),
        };
        let response = match sent {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => {
                tracker.fail(502, "UPSTREAM_UNAVAILABLE");
                return refuse(502, "Splitter upstream unavailable; no fallback or replay attempted");
            }
            Err(_) => {
                tracker.fail(504, "HEADER_TIMEOUT");
                return refuse(504, "Splitter upstream timed out; no fallback or replay attempted");
            }
        };
        let status = response.status();
        let mut headers = clean(response.headers());
        if route == Route::Pool {
            headers.remove(header::SET_COOKIE);
        }
        let sse = route == Route::Pool
            && status == StatusCode::OK
            && parts.uri.path() == "/v1/messages"
            && headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.starts_with("text/event-stream"));
        let tracker = tracker.response(status.as_u16(), sse);
        let upstream: Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>> = match side {
            Some((request, url, headers)) if sse => Box::pin(reviewed(s.clone(), response, request, url, headers)),
            _ => Box::pin(response.bytes_stream().map(|r| r.map_err(std::io::Error::other))),
        };
        let out = stream::unfold((upstream, tracker, false), |(mut upstream, mut tracker, ended)| async move {
            if ended {
                return None;
            }
            match upstream.next().await {
                Some(Ok(chunk)) => {
                    tracker.observe(&chunk);
                    Some((Ok::<_, std::io::Error>(chunk), (upstream, tracker, false)))
                }
                Some(Err(_)) => {
                    tracker.finish(false, Some("UPSTREAM_STREAM_ERROR"));
                    Some((Err(std::io::Error::other("Splitter upstream stream interrupted")), (upstream, tracker, true)))
                }
                None => {
                    tracker.observe(b"\n");
                    let valid = !tracker.sse || tracker.terminal;
                    tracker.finish(
                        valid && !tracker.api_error,
                        if tracker.api_error {
                            Some("SSE_API_ERROR")
                        } else if !valid {
                            Some("INCOMPLETE_SSE")
                        } else {
                            None
                        },
                    );
                    if valid || tracker.api_error {
                        None
                    } else {
                        Some((Err(std::io::Error::other("Missing message_stop event")), (upstream, tracker, true)))
                    }
                }
            }
        });
        // The tunnel is over once its client closes its side, so a quiet answer ends there too.
        Relay::new(status, headers, Body::from_stream(out).ends_with_client()).into_response()
    }
}

/// The response stream with auto mode's verdicts added to its `message_delta` (classifier.rs).
fn reviewed(
    s: Arc<Shared>,
    response: reqwest::Response,
    request: Value,
    url: String,
    headers: HeaderMap,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send {
    struct State<U> {
        upstream: U,
        gate: classifier::Gate,
        s: Arc<Shared>,
        request: Value,
        url: String,
        headers: HeaderMap,
    }
    let state = State { upstream: response.bytes_stream(), gate: classifier::Gate::default(), s, request, url, headers };
    stream::unfold(Some(state), |state| async move {
        let mut st = state?;
        loop {
            match st.upstream.next().await {
                Some(Ok(chunk)) => {
                    let out = st.gate.push(&chunk);
                    if !out.is_empty() {
                        return Some((Ok(Bytes::from(out)), Some(st)));
                    }
                }
                Some(Err(e)) => return Some((Err(std::io::Error::other(e)), None)),
                None => {
                    let mut flagged = BTreeMap::new();
                    if st.gate.holding() {
                        let uses = st.gate.tool_uses();
                        let settings = st.s.cfg.gpt_classifier.clone();
                        if let Some(settings) = settings {
                            let o = classifier::review(&st.s.http, &st.url, st.headers.clone(), &settings, &st.s.reviewer_threads, &st.request, &uses).await;
                            // Counts, token usage, each call's id and verdict, the reviewer's reason for a
                            // flagged call, and content-free fingerprints; never the request or the calls.
                            emit(&st.s, json!({"route":"gpt-classifier","model":st.request["model"],"reviewer":settings.model.as_deref().or(st.request["model"].as_str()),"toolUses":uses.len(),
                                "flagged":o.flagged.values().filter(|f| **f).count(),"elapsedMs":o.elapsed_ms,"error":o.error,"usage":o.usage,"continued":o.continued,
                                "verdicts":o.flagged,"reasons":o.reasons,"shape":o.shape,"mode":classifier::permission_mode(&st.request),"skipped":o.skipped}));
                            flagged = o.flagged;
                        } else {
                            flagged = uses.iter().map(|u| (u.id.clone(), true)).collect();
                        }
                    }
                    let out = st.gate.release(&flagged);
                    return (!out.is_empty()).then(|| (Ok(Bytes::from(out)), None));
                }
            }
        }
    })
}

struct Tracker {
    shared: Arc<Shared>,
    route: Route,
    endpoint: Option<&'static str>,
    inference: bool,
    started: Instant,
    status: u16,
    sse: bool,
    terminal: bool,
    api_error: bool,
    line: Vec<u8>,
    reported: bool,
    identity: Option<Value>,
}
impl Tracker {
    fn new(shared: Arc<Shared>, route: Route, endpoint: Option<&'static str>, inference: bool) -> Self {
        shared.active.fetch_add(1, Ordering::Relaxed);
        if inference {
            shared.inference.lock().unwrap_or_else(|e| e.into_inner()).0 += 1;
        }
        Self {
            shared,
            route,
            endpoint,
            inference,
            started: Instant::now(),
            status: 502,
            sse: false,
            terminal: false,
            api_error: false,
            line: Vec::new(),
            reported: false,
            identity: None,
        }
    }
    fn response(mut self, status: u16, sse: bool) -> Self {
        self.status = status;
        self.sse = sse;
        self
    }
    fn fail(mut self, status: u16, error: &str) {
        self.status = status;
        self.finish(false, Some(error));
    }
    fn observe(&mut self, bytes: &[u8]) {
        if !self.sse {
            return;
        }
        for &b in bytes {
            if b != b'\n' {
                if self.line.len() < 1024 * 1024 {
                    self.line.push(b);
                }
                continue;
            }
            let line = String::from_utf8_lossy(&self.line);
            if let Some(event) = line.strip_prefix("event:").map(str::trim) {
                self.terminal |= event == "message_stop";
                self.api_error |= event == "error";
            }
            if let Some(data) = line.strip_prefix("data:").and_then(|v| serde_json::from_str::<Value>(v).ok()) {
                self.terminal |= data.get("type").and_then(Value::as_str) == Some("message_stop");
                self.api_error |= data.get("type").and_then(Value::as_str) == Some("error");
            }
            self.line.clear();
        }
    }
    fn finish(&mut self, complete: bool, error: Option<&str>) {
        if self.reported {
            return;
        }
        self.reported = true;
        emit(
            &self.shared,
            json!({"route":if self.route == Route::Pool {"pool-inference"} else {"anthropic-control"},"endpoint":self.endpoint,"status":self.status,"complete":complete,"elapsedMs":self.started.elapsed().as_millis() as u64,"error":error,"requestedIdentity":self.identity}),
        );
    }
}
impl Drop for Tracker {
    fn drop(&mut self) {
        self.finish(false, Some("CLIENT_CANCELLED"));
        self.shared.active.fetch_sub(1, Ordering::Relaxed);
        if self.inference {
            let mut inference = self.shared.inference.lock().unwrap_or_else(|e| e.into_inner());
            *inference = (inference.0 - 1, Some(Instant::now()));
        }
    }
}

async fn websocket(s: Arc<Shared>, req: Request, target: String) -> Response {
    let (mut parts, _) = req.into_parts();
    let upgrade = match Upgrade::from_request_parts(&mut parts, &()).await {
        Ok(u) => u,
        Err(r) => return r,
    };
    let mut headers = clean(&parts.headers);
    headers.remove(header::CONTENT_LENGTH);
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    let response = match tokio::time::timeout(s.cfg.header_timeout, s.http.get(target).headers(headers).send()).await {
        Ok(Ok(r)) => r,
        _ => return refuse(502, "Control WebSocket upstream unavailable"),
    };
    let status = response.status();
    let headers = clean(response.headers());
    if status != StatusCode::SWITCHING_PROTOCOLS {
        return Relay::new(
            status,
            headers,
            Body::from_stream(response.bytes_stream()).ends_with_client(),
        )
        .into_response();
    }
    let Ok(mut remote) = response.upgrade().await else {
        return refuse(502, "Control WebSocket upgrade failed");
    };
    let mut headers = headers;
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    upgrade
        .switch(headers, move |mut local, signal| async move {
            tokio::select! {
                _ = tokio::io::copy_bidirectional(&mut local, &mut remote) => {},
                _ = signal.aborted() => {},
                _ = stopped(s.stop.subscribe()) => {},
            }
            emit(&s, json!({"route":"anthropic-control-upgrade","status":101}));
        })
        .into_response()
}

/// Corten's server owns the listener and HTTP limits; the handle also stops upgraded sockets.
pub async fn serve(listener: tokio::net::TcpListener, config: Config) -> Result<(), std::io::Error> {
    if !listener.local_addr()?.ip().is_loopback() {
        return Err(std::io::Error::other("Claude splitter must bind loopback only"));
    }
    let (app, handle) = app(config).map_err(std::io::Error::other)?;
    tokio::select! { r = corten::serve_on(vec![listener], app) => r, _ = handle.stopped() => Ok(()) }
}
