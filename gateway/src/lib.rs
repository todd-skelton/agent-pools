//! Agent Pools' public gateway (public-gateway.mjs at 5c696f6) on Corten: the entry for remote
//! machines, `https://<hostname>` through a Cloudflare tunnel to this app on loopback, then to the
//! pool proxy (inference) or the pool service (dashboard). Nothing reaches the pool without a
//! registered machine key.
//!
//! | Route | Who | Answer |
//! |---|---|---|
//! | `POST /v1/messages`, `/v1/messages/count_tokens`, `/v1/responses`, `/v1/responses/compact`, `/v1/chat/completions`, `/v1/images/generations`, `/v1/images/edits`; `GET /v1/models`, `/v1/models/{id}` | a machine key (`x-api-key` or Bearer) | the pool's answer, relayed as it streams, sent with the pool's own key; Codex's model list (`/v1/models?client_version=`) gains the pool's auto-compact limits and hides the families `visibleModelFamilies` leaves out |
//! | `GET /v1/agent-pools/models` | a machine key | the pool's model catalog; with `?autoCompact=1`, each model's auto-compact window too; with `?visibility=1`, which models pickers hide |
//! | `GET /v1/agent-pools/client`, `/v1/agent-pools/client/{version}` | a machine key | the signed manifest of the client release the pool approved, or of another it mirrors; 404 without one |
//! | `GET /v1/agent-pools/client/{version}/{file}` | a machine key | a file that manifest names |
//! | `/v1/agent-pools/bridge`, `/requests`, `/inbox`, `/inbox/{id}` | a machine key | messages between the agents on two registered machines ([`bridge`]) |
//! | `GET /v1/agent-pools/instructions` | a machine key | the owner's shared instructions, for the machines that get them ([`instructions`]) |
//! | `GET /v1/agent-pools/dashboard/{name}` | a machine key | the service's `/api/{name}`, for the names in [`DASHBOARD_DATA`]: a machine that knows only the public name reads the pool's advice and model guide here |
//! | `GET /login`, `POST /login` | anyone | the sign-in form; a machine key gives a signed session cookie (30 days) |
//! | `/logout` | anyone | clears the cookie |
//! | `GET /`, `/api/status`, `/api/capacity`, `/api/model-guide`, `/api/value`, `/api/summary`, `/api/health` | a session | the service's answer |
//! | `GET /accounts`, `/usage`, `/policy`, `/signin`, `/live` | a session (else to `/login`) | the dashboard's other pages and its live updates, from the service |
//! | `GET /assets/..`, `/corten/..` the gateway does not have | a session | the dashboard's stylesheets and scripts, from the service |
//! | `POST /refresh`, `/signin`, `/signin/finish`, `/signin/cancel` | a session, from the public origin, a form | the dashboard's own forms, to the service as a write from its own origin |
//! | `POST /api/refresh` | a session, from the public origin, JSON | the service's answer |
//!
//! Machine keys never reach the pool, and cookies never spend quota. Repeated failures from one
//! address are refused for a while (429).
//!
//! # Where it differs from public-gateway.mjs
//!
//! 1. Who is asking is Corten's `ClientIp`: behind the tunnel (a proxy on loopback, trusted), the
//!    nearest `X-Forwarded-For` address, where Agent Pools reads `CF-Connecting-IP`. cloudflared
//!    sets both.
//! 2. A request for a name that is not the gateway's gets Corten's 421 before routing, where
//!    Agent Pools answers 404 (`localhost` and IP addresses, which Corten answers, get the 404).
//! 3. Failures Corten answers itself under `/v1` (an unknown URL, a wrong method, a cross-site
//!    write) use the gateway's Anthropic-style shape (`Api::errors`, corten#163), with Corten's
//!    statuses: a wrong method is 405 where Agent Pools answers 404. Outside `/v1` they are the
//!    pages' (the HTML error page), and an unlisted host is Corten's 421 in plain text.
//! 4. `Referrer-Policy` is Corten's `strict-origin-when-cross-origin`, which, like Agent Pools'
//!    `same-origin`, keeps the real `Origin` on the sign-in form's POST.
//! 5. The machine key is Corten's `Caller<Machine>` (corten#177), looked up before the handler:
//!    a `/v1/models/{id}` with a malformed id is a 404 only once the key is good (Agent Pools
//!    answers it before the key), and the 429 for too many failures carries `Retry-After` (the
//!    seconds until the address's window ends), which Agent Pools does not send.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use corten::extract::bytes_up_to;
use corten::http::{
    Body, HeaderMap, HeaderName, HeaderValue, IntoResponse, Method, Request, Response, StatusCode,
    header,
};
use corten::prelude::*;
use corten::{Challenge, ClientIp, Relay};
use futures_util::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub mod alerts;
pub mod bridge;
pub mod client_release;
pub mod instructions;
pub mod claude_split;
pub mod desktop_picker;
mod intercept;
pub mod model_catalog;

// The sign-in page's stylesheet, compiled into the program.
corten::assets::embed!(pub struct Static = "static");

/// A registered machine (state/remote-clients.json): its name and the SHA-256 of its key.
#[derive(Clone, Debug, Hash)]
pub struct Client {
    pub name: String,
    pub key_sha256: String,
}

type Hook<T> = Arc<dyn Fn() -> T + Send + Sync>;
type Observe = Arc<dyn Fn(&str, Value) + Send + Sync>;

/// What the gateway is given (startPublicGateway's options).
#[derive(Clone)]
pub struct Config {
    pub hostname: String,
    /// Further names (a tailnet name, say) that serve the `/v1` machine API only, with any port.
    /// A registered machine key is still required there; sign-in, sessions and the dashboard
    /// stay on `hostname`.
    pub machine_hosts: Vec<String>,
    /// The pool proxy, `http://127.0.0.1:<port>`.
    pub pool: String,
    /// The pool service, `http://127.0.0.1:<port>`.
    pub service: String,
    /// The registered machines, read again on each request.
    pub clients: Hook<Vec<Client>>,
    /// The pool's own key, sent in place of a machine's.
    pub pool_key: Hook<Option<String>>,
    /// Sanitized capabilities, never the registry's account/probe records.
    pub model_catalog: Hook<model_catalog::Catalog>,
    /// When clients compact pooled conversations (`install.json` `autoCompactWindows`).
    pub auto_compact: Hook<model_catalog::AutoCompact>,
    /// Which model families clients list (`install.json` `visibleModelFamilies`).
    pub visibility: Hook<model_catalog::Visibility>,
    /// The signed client builds machines update from.
    pub client_releases: Hook<client_release::Releases>,
    /// The pool's alerts and the machines that show them (`install.json` `alertMachines`).
    pub alerts: Hook<alerts::Alerts>,
    /// The owner's shared instructions and the machines that get them (`install.json` `instructionMachines`).
    pub instructions: Hook<instructions::Instructions>,
    /// How long a machine may take to answer another machine's bridge request.
    pub bridge_timeout: std::time::Duration,
    /// The session cookie's signing secret.
    pub session_secret: Hook<Result<String, String>>,
    /// An event (`public-request`, `public-login`, `public-auth-rejected`, `public-gateway-problem`).
    pub observe: Observe,
    pub session_days: f64,
    pub max_failures: u32,
    pub failure_window_ms: f64,
    /// How long an answer still streaming when shutdown begins may go on.
    pub shutdown_grace: std::time::Duration,
    /// Milliseconds since the epoch.
    pub now: Hook<f64>,
}

/// How long the gateway and the splitter let streams in progress go on once shutdown begins, as
/// the dashboard's app does. Without it Corten closes them after 5 seconds, since these apps have
/// no deadline to extend it.
pub const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(20);

impl Config {
    /// The defaults public-gateway.mjs has: 30-day sessions, 30 failures in 15 minutes.
    pub fn new(hostname: &str, pool: &str, service: &str) -> Config {
        Config {
            hostname: hostname.into(),
            machine_hosts: Vec::new(),
            pool: pool.into(),
            service: service.into(),
            clients: Arc::new(Vec::new),
            pool_key: Arc::new(|| None),
            model_catalog: Arc::new(model_catalog::Catalog::empty),
            auto_compact: Arc::new(model_catalog::AutoCompact::default),
            visibility: Arc::new(model_catalog::Visibility::default),
            client_releases: Arc::new(client_release::Releases::default),
            alerts: Arc::new(alerts::Alerts::default),
            instructions: Arc::new(instructions::Instructions::default),
            bridge_timeout: std::time::Duration::from_secs(60),
            session_secret: Arc::new(|| Err("no session secret".into())),
            observe: Arc::new(|_, _| {}),
            session_days: 30.0,
            max_failures: 30,
            failure_window_ms: 15.0 * 60_000.0,
            shutdown_grace: SHUTDOWN_GRACE,
            now: Arc::new(now_ms),
        }
    }
}

pub fn now_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_millis() as f64)
}

/// The gateway's state, shared by its handlers.
#[derive(Clone)]
pub struct Gw(Arc<Inner>);

struct Inner {
    config: Config,
    public_origin: String,
    pool: Upstream,
    service: Upstream,
    http: reqwest::Client,
    failures: Mutex<HashMap<String, (f64, u32)>>,
    last_reject_log: Mutex<HashMap<String, f64>>,
    bridge: bridge::Bridge,
}

/// A loopback upstream: its origin (`http://127.0.0.1:8317`) and `host:port`.
struct Upstream {
    origin: String,
    host: String,
}

impl Upstream {
    fn parse(url: &str) -> Result<Upstream, String> {
        let rest = url.trim_end_matches('/').strip_prefix("http://").ok_or("Only loopback upstreams are allowed")?;
        let (host, port) = rest.split_once(':').ok_or("Only loopback upstreams are allowed")?;
        if host != "127.0.0.1" || port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return Err("Only loopback upstreams are allowed".into());
        }
        Ok(Upstream { origin: format!("http://{rest}"), host: rest.to_string() })
    }
}

/// The app for `config`, or why it cannot start.
pub fn app(config: Config) -> Result<App<Headers>, String> {
    let ok_name = |name: &str| !name.is_empty() && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-');
    if !ok_name(&config.hostname) {
        return Err("Public hostname required".into());
    }
    if !config.machine_hosts.iter().all(|h| ok_name(h) && *h != config.hostname) {
        return Err("Machine hosts must be lowercase names other than the public hostname".into());
    }
    let pool = Upstream::parse(&config.pool)?;
    let service = Upstream::parse(&config.service)?;
    // An upstream's redirect goes to the browser as it is (the dashboard's forms answer 303), as
    // public-gateway.mjs's http.request passes it on; following it here would leave the browser
    // at the form's address.
    let http = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).build().map_err(|e| e.to_string())?;
    let gw = Gw(Arc::new(Inner {
        public_origin: format!("https://{}", config.hostname),
        pool,
        service,
        http,
        failures: Mutex::default(),
        last_reject_log: Mutex::default(),
        bridge: bridge::Bridge::new(config.bridge_timeout),
        config: config.clone(),
    }));
    let policy = config.machine_hosts.iter().fold(corten::security::Policy::new().host(&config.hostname), |p, h| p.host(h)).proxy("127.0.0.0/8");
    Ok(App::new(url::router(gw.clone()))
        .assets(Static)
        .policy(policy)
        // Streams run for many minutes; a model may think long before its first byte.
        .deadline(None)
        .shutdown_grace(config.shutdown_grace)
        .middleware(Headers {
            hostname: config.hostname.clone(),
            machine_hosts: config.machine_hosts.clone(),
            gw: gw.clone(),
        })
        .api(move |routes| v1::api(routes, gw).deadline(None).errors(anthropic_error)))
}

/// The failures Corten answers itself under `/v1` (an unknown URL, a wrong method, a cross-site
/// write, a rejected input), in the Anthropic-style shape the gateway's own failures use, so a
/// CLI reads its `error.message` (corten#163).
pub struct AnthropicError(Value);

impl corten::json::ToJson for AnthropicError {
    fn write_json(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(self.0.to_string().as_bytes());
    }
}

fn anthropic_error(status: StatusCode, message: &str) -> AnthropicError {
    let kind = match status.as_u16() {
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 | 415 => "error",
        429 => "rate_limit_error",
        400..=499 => "invalid_request_error",
        _ => "api_error",
    };
    AnthropicError(json!({ "type": "error", "error": { "type": kind, "message": message } }))
}

/// Only the public hostname is served (Corten also answers `localhost` and IP addresses, which
/// reach only loopback here; Agent Pools refuses them with a 404, and so does the port). Then
/// Agent Pools' `securityHeaders` on every answer: never cached, never indexed. A machine host
/// answers `/v1` only.
pub struct Headers {
    hostname: String,
    machine_hosts: Vec<String>,
    gw: Gw,
}

impl Headers {
    /// On a machine host, the catalog and the client releases for a key the pool's proxy itself
    /// accepts (a workstation's splitter key, which already reaches inference there):
    /// the proxy is asked with `GET /v1/models`. Anything else, a locked-out address included,
    /// goes on to the registered machine check, which answers and counts the failure.
    async fn proxy_key_read(&self, req: Request) -> Result<Response, Request> {
        let (parts, body) = req.into_parts();
        let gw = &self.gw;
        let path = parts.uri.path();
        let client = path == CLIENT || path.strip_prefix(CLIENT).is_some_and(|rest| rest.starts_with('/'));
        let key = match presented_key(&parts.headers) {
            Some((key, _)) if parts.method == Method::GET && (client || path == "/v1/agent-pools/models") && gw.find_client(Some(&key)).is_none() => key,
            _ => return Err(Request::from_parts(parts, body)),
        };
        let mut own = parts.clone();
        let ip = ip_of(
            <ClientIp as corten::extract::OptionalFromRequestParts<Gw>>::from_request_parts(
                &mut own, gw,
            )
            .await
            .unwrap_or(None),
        );
        if gw.locked(&ip) {
            return Err(Request::from_parts(parts, body));
        }
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_str(&gw.0.pool.host).expect("checked host"));
        let Ok(auth) = HeaderValue::from_str(&format!("Bearer {key}")) else { return Err(Request::from_parts(parts, body)) };
        headers.insert(header::AUTHORIZATION, auth);
        let probe = gw.0.http.get(format!("{}/v1/models", gw.0.pool.origin)).headers(headers).timeout(std::time::Duration::from_secs(15)).send().await;
        match probe {
            Ok(r) if r.status() == StatusCode::OK && client => Ok(client_answer(gw, parts.uri.path()).await.into_response()),
            Ok(r) if r.status() == StatusCode::OK => Ok(catalog_answer(gw, parts.uri.query()).into_response()),
            _ => Err(Request::from_parts(parts, body)),
        }
    }

    fn machine_request(&self, host: &str, path: &str) -> bool {
        let name = host.rsplit_once(':').filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit())).map_or(host, |(name, _)| name);
        (path == "/v1" || path.starts_with("/v1/")) && self.machine_hosts.iter().any(|h| h.eq_ignore_ascii_case(name))
    }
}

impl corten::Middleware for Headers {
    async fn call(&self, req: Request, next: impl corten::Next) -> Response {
        let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
        let mut res = if self.machine_request(host, req.uri().path()) {
            match self.proxy_key_read(req).await {
                Ok(res) => res,
                Err(req) => next.run(req).await,
            }
        } else if !host.eq_ignore_ascii_case(&self.hostname) {
            error(StatusCode::NOT_FOUND, "Not found", "not_found_error").into_response()
        } else if shared_file(&req) {
            self.own_or_service_file(req, next).await
        } else {
            next.run(req).await
        };
        let h = res.headers_mut();
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        h.insert(HeaderName::from_static("x-robots-tag"), HeaderValue::from_static("noindex, nofollow"));
        res
    }
}

/// A `GET` under the paths where Corten serves an app's files: the gateway's own (the sign-in
/// page's stylesheet, Corten's runtime) or the service's (the dashboard's).
fn shared_file(req: &Request) -> bool {
    let path = req.uri().path();
    matches!(*req.method(), Method::GET | Method::HEAD) && (path.starts_with("/assets/") || path.starts_with("/corten/"))
}

impl Headers {
    /// The gateway's own file; else, for a session, the service's (the dashboard's stylesheets,
    /// and Corten's runtime should the two builds ever differ). Without a session a file the
    /// gateway does not have stays a 404.
    async fn own_or_service_file(&self, req: Request, next: impl corten::Next) -> Response {
        let (parts, body) = req.into_parts();
        let (method, headers) = (parts.method.clone(), parts.headers.clone());
        let path_q = parts.uri.path_and_query().map_or_else(|| parts.uri.path().to_string(), |p| p.as_str().to_string());
        let own = next.run(Request::from_parts(parts, body)).await;
        if own.status() != StatusCode::NOT_FOUND || !matches!(self.gw.session(&headers), Ok(Some(_))) {
            return own;
        }
        let gw = &self.gw;
        gw.forward(&gw.0.service, method, &path_q, gw.read_headers(&headers), reqwest::Body::from(""), |_| {}).await.into_response()
    }
}

#[corten::routes(state = Gw)]
pub mod url {
    #[route("/", get = dashboard_read)]
    pub struct Home;

    #[route("/accounts", get = dashboard_read)]
    pub struct Accounts;

    #[route("/usage", get = dashboard_read)]
    pub struct Usage;

    #[route("/policy", get = dashboard_read)]
    pub struct PolicyTab;

    #[route("/live", get = dashboard_read)]
    pub struct Live;

    #[route("/signin", get = dashboard_read, post = dashboard_write)]
    pub struct Signin;

    #[route("/signin/finish", post = dashboard_write)]
    pub struct SigninFinish;

    #[route("/signin/cancel", post = dashboard_write)]
    pub struct SigninCancel;

    #[route("/resets", get = dashboard_read, post = dashboard_write)]
    pub struct KnownResets;

    #[route("/resets/remove", post = dashboard_write)]
    pub struct KnownResetRemove;

    #[route("/promotions", post = dashboard_write)]
    pub struct PromotionAdd;

    #[route("/promotions/remove", post = dashboard_write)]
    pub struct PromotionRemove;

    #[route("/refresh", post = dashboard_write)]
    pub struct RefreshForm;

    #[route("/login", get = login_page, post = login)]
    pub struct Login;

    #[route("/logout", get = logout, post = logout)]
    pub struct Logout;

    #[route("/api/status", get = dashboard_read)]
    pub struct Status;

    #[route("/api/capacity", get = dashboard_read)]
    pub struct Capacity;

    #[route("/api/work", get = dashboard_read)]
    pub struct Work;

    #[route("/api/known-resets", get = dashboard_read)]
    pub struct KnownResetsJson;

    #[route("/api/promotions", get = dashboard_read)]
    pub struct PromotionsJson;

    #[route("/api/model-guide", get = dashboard_read)]
    pub struct ModelGuide;

    #[route("/api/value", get = dashboard_read)]
    pub struct ValueReport;

    #[route("/api/summary", get = dashboard_read)]
    pub struct Summary;

    #[route("/api/health", get = dashboard_read)]
    pub struct Health;

    #[route("/api/refresh", post = refresh)]
    pub struct Refresh;
}

/// A registered machine, found by the key it presents (`x-api-key` or Bearer). Every `/v1` route
/// takes one (`caller = Machine`), so nothing reaches the pool without it.
#[derive(Clone, Hash)]
pub struct Machine(pub Client);

impl corten::Identify<Gw> for Machine {
    /// public-gateway.mjs's `inference` checks: an address with too many failures is refused
    /// before its key is looked at (429); a missing or unknown key is a 401 and a failure counted
    /// against the address.
    async fn identify(
        parts: &corten::http::request::Parts,
        gw: &Gw,
    ) -> Result<Machine, corten::Refused> {
        let mut own = parts.clone();
        let ip = ip_of(
            <ClientIp as corten::extract::OptionalFromRequestParts<Gw>>::from_request_parts(
                &mut own, gw,
            )
            .await
            .unwrap_or(None),
        );
        if let Some(wait) = gw.locked_for(&ip) {
            return Err(corten::Refused::too_many(wait).message("Too many failed attempts; try again later"));
        }
        let presented = presented_key(&parts.headers);
        match gw.find_client(presented.as_ref().map(|p| p.0.as_str())) {
            Some(client) => Ok(Machine(client)),
            None => {
                gw.fail(
                    &ip,
                    parts.uri.path(),
                    if presented.is_some() {
                        "unknown-key"
                    } else {
                        "no-key"
                    },
                );
                Err(
                    corten::Refused::unauthorized(Challenge::bearer("Agent Pools"))
                        .message("Invalid API key"),
                )
            }
        }
    }
}

#[corten::routes(api = V1, state = Gw, caller = Machine)]
pub mod v1 {
    #[route("/v1")]
    pub struct V1;

    #[route("/v1/messages", post = inference)]
    pub struct Messages;

    #[route("/v1/messages/count_tokens", post = inference)]
    pub struct CountTokens;

    #[route("/v1/responses", post = inference)]
    pub struct Responses;

    #[route("/v1/responses/compact", post = inference)]
    pub struct Compact;

    #[route("/v1/chat/completions", post = inference)]
    pub struct ChatCompletions;

    /// Codex's hosted image tool uses the images endpoints beside the responses endpoint.
    #[route("/v1/images/generations", post = inference)]
    pub struct ImageGenerations;

    #[route("/v1/images/edits", post = inference)]
    pub struct ImageEdits;

    #[route("/v1/models", get = inference)]
    pub struct Models;

    #[route("/v1/agent-pools/models", get = catalog)]
    pub struct PoolModels;

    #[route("/v1/agent-pools/client", get = client_approved)]
    pub struct ClientApproved;

    #[route("/v1/agent-pools/client/{version}", get = client_version)]
    pub struct ClientVersion<'a> {
        pub version: &'a str,
    }

    #[route("/v1/agent-pools/client/{version}/{file}", get = client_file)]
    pub struct ClientFile<'a> {
        pub version: &'a str,
        pub file: &'a str,
    }

    #[route("/v1/agent-pools/alerts", get = alerts_after)]
    pub struct AlertsAfter;

    #[route("/v1/agent-pools/instructions", get = shared_instructions)]
    pub struct SharedInstructions;

    #[route("/v1/agent-pools/dashboard/{name}", get = dashboard_data)]
    pub struct DashboardData<'a> {
        pub name: &'a str,
    }

    #[route("/v1/agent-pools/bridge", get = bridge_peers)]
    pub struct BridgePeers;

    #[route("/v1/agent-pools/bridge/requests", post = bridge_request)]
    pub struct BridgeRequest;

    #[route("/v1/agent-pools/bridge/inbox", get = bridge_inbox)]
    pub struct BridgeInbox;

    #[route("/v1/agent-pools/bridge/inbox/{id}", post = bridge_answer)]
    pub struct BridgeAnswer<'a> {
        pub id: &'a str,
    }

    #[route("/v1/models/{id}", get = inference_model)]
    pub struct Model<'a> {
        pub id: &'a str,
    }
}

async fn catalog(State(gw): State<Gw>, _: corten::Caller<Machine>, req: Request) -> Out {
    catalog_answer(&gw, req.uri().query())
}

const CLIENT: &str = "/v1/agent-pools/client";

async fn client_approved(State(gw): State<Gw>, _: corten::Caller<Machine>, req: Request) -> Out {
    client_answer(&gw, req.uri().path()).await
}

async fn client_version(_: Params<v1::ClientVersion<'_>>, State(gw): State<Gw>, _: corten::Caller<Machine>, req: Request) -> Out {
    client_answer(&gw, req.uri().path()).await
}

async fn client_file(_: Params<v1::ClientFile<'_>>, State(gw): State<Gw>, _: corten::Caller<Machine>, req: Request) -> Out {
    client_answer(&gw, req.uri().path()).await
}

/// The signed manifest or file a `/v1/agent-pools/client` path names. The path is read as it
/// was sent: an escaped segment is no release's name.
async fn client_answer(gw: &Gw, path: &str) -> Out {
    let releases = (gw.0.config.client_releases)();
    let segments: Vec<String> = path.strip_prefix(CLIENT).unwrap_or_default().split('/').skip(1).map(str::to_string).collect();
    // A build is tens of megabytes, read off the runtime's threads.
    let found = tokio::task::spawn_blocking(move || match segments.as_slice() {
        [] => releases.envelope(None).map(|v| ("application/json", v.to_string().into_bytes())),
        [version] => releases.envelope(Some(version)).map(|v| ("application/json", v.to_string().into_bytes())),
        [version, file] => releases.file(version, file).map(|b| ("application/octet-stream", b)),
        _ => None,
    })
    .await;
    match found {
        Ok(Some((kind, bytes))) => Out::Own(Response::builder().header(header::CONTENT_TYPE, kind).body(Body::from(bytes)).unwrap()),
        _ => error(StatusCode::NOT_FOUND, "No such client release", "not_found_error"),
    }
}

fn json_answer(value: &Value) -> Out {
    Out::Own(Response::builder().header(header::CONTENT_TYPE, "application/json").body(Body::from(value.to_string())).unwrap())
}

/// The pool's alerts after `after`, for a machine that shows them ([`alerts::Alerts::answer`]).
async fn alerts_after(State(gw): State<Gw>, corten::Caller(Machine(client)): corten::Caller<Machine>, req: Request) -> Out {
    let alerts = (gw.0.config.alerts)();
    let after = req.uri().query().and_then(|q| form_urlencoded::parse(q.as_bytes()).find(|(k, _)| k == "after").map(|(_, v)| v.into_owned()));
    match tokio::task::spawn_blocking(move || alerts.answer(&client.name, after.as_deref())).await {
        Ok(Some(Ok(answer))) => json_answer(&answer),
        Ok(None) => error(StatusCode::NOT_FOUND, "This machine does not show the pool's alerts", "not_found_error"),
        Ok(Some(Err(_))) | Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "The alerts did not read", "api_error"),
    }
}

async fn bridge_body(body: Body) -> Option<Value> {
    serde_json::from_slice(&bytes_up_to(body, bridge::MAX_BODY).await.ok()??).ok()
}

/// The owner's shared instructions, for a machine that gets them ([`instructions::Instructions::answer`]).
async fn shared_instructions(State(gw): State<Gw>, corten::Caller(Machine(client)): corten::Caller<Machine>, _: Request) -> Out {
    let shared = (gw.0.config.instructions)();
    match tokio::task::spawn_blocking(move || shared.answer(&client.name)).await {
        Ok(Some(Ok(document))) => json_answer(&document),
        Ok(None) => error(StatusCode::NOT_FOUND, "This machine gets no shared instructions", "not_found_error"),
        Ok(Some(Err(_))) | Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "The shared instructions did not read", "api_error"),
    }
}

/// What a machine may read of the dashboard with its key. It is no more than the key shows after
/// signing in at `/login`; everything that writes still needs that session.
pub const DASHBOARD_DATA: &[&str] = &["capacity", "model-guide", "status", "summary", "value", "work"];
const DASHBOARD: &str = "/v1/agent-pools/dashboard/";

async fn dashboard_data(_: Params<v1::DashboardData<'_>>, State(gw): State<Gw>, _: corten::Caller<Machine>, req: Request) -> Out {
    let name = req.uri().path().strip_prefix(DASHBOARD).unwrap_or_default();
    if !DASHBOARD_DATA.contains(&name) {
        return error(StatusCode::NOT_FOUND, "Not found", "not_found_error");
    }
    let headers = gw.read_headers(req.headers());
    gw.forward(&gw.0.service, Method::GET, &format!("/api/{name}"), headers, reqwest::Body::from(""), |_| {}).await
}

/// This machine's registered name and the machines that take requests from it now.
async fn bridge_peers(State(gw): State<Gw>, corten::Caller(Machine(client)): corten::Caller<Machine>, _: Request) -> Out {
    json_answer(&json!({ "machine": client.name, "online": gw.0.bridge.online_for(&client.name) }))
}

/// `{ "to", "request" }` to another machine; the answer is that machine's own.
async fn bridge_request(State(gw): State<Gw>, corten::Caller(Machine(client)): corten::Caller<Machine>, req: Request) -> Out {
    let body = bridge_body(req.into_body()).await;
    let Some((to, request)) = body.as_ref().and_then(|b| Some((b["to"].as_str()?, b.get("request")?))) else {
        return error(StatusCode::BAD_REQUEST, "A bridge request is JSON with `to` and `request`", "invalid_request_error");
    };
    let started = (gw.c().now)();
    let answer = gw.0.bridge.ask(&client.name, to, request.clone()).await;
    let status = answer.as_ref().map_or_else(|e| e.status(), |_| StatusCode::OK);
    // Who asked whom, never what; `to` is the caller's text, so no more of it than a name takes.
    let to: String = to.chars().take(48).collect();
    gw.emit("bridge-request", json!({ "from": client.name, "to": to, "status": status.as_u16(), "ms": (gw.c().now)() - started }));
    match answer {
        Ok(answer) => json_answer(&json!({ "answer": answer })),
        Err(e) => error(status, e.message(), "api_error"),
    }
}

/// The next request for this machine, or 204 after `wait` seconds. `accept`, repeated, names the
/// machines it takes requests from.
async fn bridge_inbox(State(gw): State<Gw>, corten::Caller(Machine(client)): corten::Caller<Machine>, req: Request) -> Out {
    let query: Vec<(String, String)> = form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes()).into_owned().collect();
    let accepts = query.iter().filter(|(k, _)| k == "accept").map(|(_, v)| v.clone()).collect();
    let wait = query.iter().find(|(k, _)| k == "wait").and_then(|(_, v)| v.parse().ok()).map_or(bridge::MAX_WAIT, std::time::Duration::from_secs);
    match gw.0.bridge.next(&client.name, accepts, wait.min(bridge::MAX_WAIT)).await {
        Some(r) => json_answer(&json!({ "id": r.id, "from": r.from, "request": r.request })),
        None => Out::Own(StatusCode::NO_CONTENT.into_response()),
    }
}

async fn bridge_answer(_: Params<v1::BridgeAnswer<'_>>, State(gw): State<Gw>, corten::Caller(Machine(client)): corten::Caller<Machine>, req: Request) -> Out {
    let id = req.uri().path().rsplit('/').next().unwrap_or_default().to_string();
    let Some(answer) = bridge_body(req.into_body()).await else {
        return error(StatusCode::BAD_REQUEST, "A bridge answer is JSON", "invalid_request_error");
    };
    if gw.0.bridge.answer(&client.name, &id, answer) {
        Out::Own(StatusCode::NO_CONTENT.into_response())
    } else {
        error(StatusCode::NOT_FOUND, "Nobody is waiting for that answer", "not_found_error")
    }
}

/// Whether a query names `key=1`.
fn query_flag(query: Option<&str>, key: &str) -> bool {
    query.is_some_and(|q| form_urlencoded::parse(q.as_bytes()).any(|(k, v)| k == key && v == "1"))
}

/// The catalog; each model's auto-compact window (`?autoCompact=1`) and whether it is hidden
/// from pickers (`?visibility=1`) only when asked, since clients that predate a field refuse a
/// catalog that has it.
fn catalog_answer(gw: &Gw, query: Option<&str>) -> Out {
    let mut catalog = (gw.0.config.model_catalog)();
    if query_flag(query, "autoCompact") {
        catalog = catalog.with_auto_compact(&(gw.0.config.auto_compact)());
    }
    if query_flag(query, "visibility") {
        catalog = catalog.with_visibility(&(gw.0.config.visibility)());
    }
    if catalog.validate().is_err() { return error(StatusCode::SERVICE_UNAVAILABLE, "Model capabilities unavailable", "api_error"); }
    Out::Own(Response::builder().header(header::CONTENT_TYPE, "application/json").header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(serde_json::to_vec(&catalog).unwrap_or_default())).unwrap())
}

/// What a gateway handler answers: a relayed upstream answer, a page, or an answer of its own
/// (an Anthropic-style JSON error, a redirect). Corten's own failures under it are JSON.
pub enum Out {
    Relay(Relay),
    Page(corten::HtmlResponse),
    Own(Response),
}

impl IntoResponse for Out {
    fn into_response(self) -> Response {
        match self {
            Out::Relay(r) => r.into_response(),
            Out::Page(p) => p.into_response(),
            Out::Own(r) => r,
        }
    }
}

impl corten::answer::Answer for Out {
    const FORMAT: corten::answer::Format = corten::answer::Format::Json;
    type Inputs = corten::answer::AnyInputs;
    type Rows = corten::answer::NotAFeed;
    type Kind = corten::answer::AnyAnswer;
}

/// Agent Pools' `json(res, status, error, type)`: `{"type":"error","error":{"type","message"}}`.
fn error(status: StatusCode, message: &str, kind: &str) -> Out {
    let body = json!({ "type": "error", "error": { "type": kind, "message": message } }).to_string();
    let mut res = Response::new(Body::from(body));
    *res.status_mut() = status;
    res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    Out::Own(res)
}

fn see_other(to: &str, cookie: Option<String>) -> Out {
    let mut res = Response::new(Body::empty());
    *res.status_mut() = StatusCode::SEE_OTHER;
    res.headers_mut().insert(header::LOCATION, HeaderValue::from_str(to).unwrap_or(HeaderValue::from_static("/")));
    if let Some(c) = cookie.and_then(|c| HeaderValue::from_str(&c).ok()) {
        res.headers_mut().insert(header::SET_COOKIE, c);
    }
    Out::Own(res)
}

pub fn sha256(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// `sameText`: equal strings, compared in time that does not depend on where they differ.
fn same_text(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn b64(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn hmac(secret: &str, payload: &str) -> String {
    use hmac::Mac;
    let mut mac = hmac::Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes any key");
    mac.update(payload.as_bytes());
    b64(&mac.finalize().into_bytes())
}

/// `sessionToken(secret, client, expiresAt)`: the same bytes as Agent Pools', so a cookie it
/// signed stays valid here with the same secret.
pub fn session_token(secret: &str, client: &Client, expires_at: f64) -> String {
    let k: String = client.key_sha256.chars().take(16).collect();
    let payload = b64(pool_core::js::stringify(&json!({ "n": client.name, "k": k, "e": pool_core::js::number_value(expires_at) })).as_bytes());
    let sig = hmac(secret, &payload);
    format!("{payload}.{sig}")
}

fn read_session(secret: &str, token: &str, clients: &[Client], now: f64) -> Option<Client> {
    use base64::Engine;
    let mut parts = token.split('.');
    let (payload, sig) = (parts.next()?, parts.next()?);
    if payload.is_empty() || sig.is_empty() || parts.next().is_some() {
        return None;
    }
    if !same_text(sig, &hmac(secret, payload)) {
        return None;
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    let data: Value = serde_json::from_slice(&bytes).ok()?;
    let e = data.get("e")?.as_f64()?;
    if e <= now {
        return None;
    }
    let (n, k) = (data.get("n")?.as_str()?, data.get("k")?.as_str()?);
    clients.iter().find(|c| c.name == n && c.key_sha256.starts_with(k)).cloned()
}

fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|part| part.split_once('='))
        .find(|(k, _)| k.trim() == name)
        .map(|(_, v)| v.trim())
}

/// `presentedKey(req)`: the key and how it came (`x-api-key`, or Bearer). An `x-api-key` may carry
/// a `Bearer ` prefix: Codex's gateway credential delivery always sends a scheme, and leaves
/// `Authorization` to the machine's own ChatGPT sign-in. A key never contains whitespace.
fn presented_key(headers: &HeaderMap) -> Option<(String, bool)> {
    if let Some(k) = headers.get("x-api-key").and_then(|v| v.to_str().ok()).map(str::trim).filter(|k| !k.is_empty()) {
        let k = match k.split_at_checked(7) {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("bearer ") => rest.trim_start(),
            _ => k,
        };
        return (!k.is_empty()).then(|| (k.to_string(), false));
    }
    let auth = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, rest) = auth.split_at_checked(6)?;
    let key = rest.trim_start();
    (scheme.eq_ignore_ascii_case("bearer") && rest.len() > key.len() && !key.is_empty() && !key.contains(char::is_whitespace))
        .then(|| (key.to_string(), true))
}

const COOKIE: &str = "ap_session";
const HOP_BY_HOP: [&str; 9] =
    ["connection", "keep-alive", "proxy-connection", "transfer-encoding", "upgrade", "te", "trailer", "proxy-authorization", "proxy-authenticate"];
/// Client identity and edge headers the pool has no use for.
const DROP_REQUEST: [&str; 10] =
    ["host", "cookie", "x-api-key", "authorization", "cdn-loop", "true-client-ip", "x-forwarded-for", "x-forwarded-proto", "x-forwarded-host", "x-real-ip"];

impl Gw {
    fn c(&self) -> &Config {
        &self.0.config
    }

    fn emit(&self, kind: &str, data: Value) {
        let observe = self.c().observe.clone();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| observe(kind, data)));
    }

    fn locked(&self, ip: &str) -> bool {
        self.locked_for(ip).is_some()
    }

    /// `locked(ip)`, and how long until its window ends and the address may try again.
    fn locked_for(&self, ip: &str) -> Option<std::time::Duration> {
        let now = (self.c().now)();
        let mut failures = self.0.failures.lock().unwrap();
        match failures.get(ip) {
            None => None,
            Some((first, _)) if now - first > self.c().failure_window_ms => {
                failures.remove(ip);
                None
            }
            Some((first, count)) if *count >= self.c().max_failures => {
                let left = (first + self.c().failure_window_ms - now).max(0.0);
                Some(std::time::Duration::from_millis(left as u64))
            }
            Some(_) => None,
        }
    }

    fn fail(&self, ip: &str, path: &str, reason: &str) {
        let now = (self.c().now)();
        {
            let mut failures = self.0.failures.lock().unwrap();
            match failures.get_mut(ip) {
                Some((first, count)) if now - *first <= self.c().failure_window_ms => *count += 1,
                _ => {
                    failures.insert(ip.to_string(), (now, 1));
                }
            }
            if failures.len() > 10_000 {
                failures.clear();
            }
        }
        // One log line per address per minute keeps scanners from filling the log.
        let log = {
            let mut last = self.0.last_reject_log.lock().unwrap();
            let due = last.get(ip).copied().unwrap_or(0.0) + 60_000.0 < now;
            if due {
                last.insert(ip.to_string(), now);
                if last.len() > 10_000 {
                    last.clear();
                }
            }
            due
        };
        if log {
            self.emit("public-auth-rejected", json!({ "ip": ip, "path": path, "reason": reason }));
        }
    }

    fn find_client(&self, key: Option<&str>) -> Option<Client> {
        let hash = sha256(key.filter(|k| !k.is_empty())?);
        (self.c().clients)().into_iter().find(|c| same_text(&c.key_sha256, &hash))
    }

    fn session(&self, headers: &HeaderMap) -> Result<Option<Client>, String> {
        let Some(token) = cookie(headers, COOKIE) else { return Ok(None) };
        let secret = (self.c().session_secret)()?;
        Ok(read_session(&secret, token, &(self.c().clients)(), (self.c().now)()))
    }

    /// The headers a read of the dashboard sends the service: its own `Host`, and what the page
    /// and Corten's runtime ask with (`corten: nav`/`action`, a live stream's `Last-Event-ID`, a
    /// cached file's validators). Never the cookie or the edge's headers.
    fn read_headers(&self, from: &HeaderMap) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_str(&self.0.service.host).expect("checked host"));
        headers.insert(header::ACCEPT, from.get(header::ACCEPT).cloned().unwrap_or(HeaderValue::from_static("*/*")));
        for name in ["corten", "last-event-id", "if-none-match", "if-modified-since", "accept-language"] {
            if let Some(v) = from.get(name) {
                headers.insert(HeaderName::from_static(name), v.clone());
            }
        }
        headers
    }

    /// `forward`: the request to `target`, its answer relayed as it arrives, less hop-by-hop
    /// headers and `Set-Cookie`. `done` gets the status once the answer has been read to its end
    /// (502 when the upstream cannot be reached).
    async fn forward(&self, target: &Upstream, method: Method, path: &str, headers: HeaderMap, body: reqwest::Body, done: impl FnOnce(u16) + Send + 'static) -> Out {
        let url = format!("{}{path}", target.origin);
        let sent = self.0.http.request(method, url).headers(headers).body(body).send().await;
        let res = match sent {
            Ok(res) => res,
            Err(_) => {
                done(502);
                return error(StatusCode::BAD_GATEWAY, "Pool unreachable", "api_error");
            }
        };
        let status = res.status();
        let mut out = res.headers().clone();
        for h in HOP_BY_HOP {
            out.remove(h);
        }
        out.remove(header::SET_COOKIE);
        let events = out
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/event-stream"));
        let mut done = Some(done);
        let mut stream = res.bytes_stream();
        let body = async_stream(move |yield_| async move {
            while let Some(piece) = stream.next().await {
                let failed = piece.is_err();
                if yield_.send(piece).await.is_err() || failed {
                    return;
                }
            }
            if let Some(done) = done.take() {
                done(status.as_u16());
            }
        });
        let body = Body::from_stream(body);
        // An event stream can be quiet for minutes, so the client's leaving has to end it: no
        // write would fail in the meantime.
        Out::Relay(Relay::new(
            status,
            out,
            if events {
                body.ends_with_client()
            } else {
                body
            },
        ))
    }

    /// Codex's model list from the pool, with the pool's auto-compact limit set on each model
    /// that has none of its own, and, under `visibleModelFamilies`, only the current versions of
    /// the listed families left visible (the rest hidden, still usable by name). A compressed,
    /// failed or unexpected answer is passed on as it came.
    async fn codex_models(&self, path: &str, mut headers: HeaderMap, done: impl FnOnce(u16) + Send + 'static) -> Out {
        // An identity answer, so the list can be read and changed here.
        headers.remove(header::ACCEPT_ENCODING);
        let sent = self.0.http.get(format!("{}{path}", self.0.pool.origin)).headers(headers).send().await;
        let Ok(res) = sent else {
            done(502);
            return error(StatusCode::BAD_GATEWAY, "Pool unreachable", "api_error");
        };
        let status = res.status();
        let mut out = res.headers().clone();
        for h in HOP_BY_HOP {
            out.remove(h);
        }
        out.remove(header::SET_COOKIE);
        let Ok(bytes) = res.bytes().await else {
            done(502);
            return error(StatusCode::BAD_GATEWAY, "Pool unreachable", "api_error");
        };
        let body = if status == StatusCode::OK && !out.contains_key(header::CONTENT_ENCODING) {
            let bytes = (self.c().auto_compact)().codex_model_list(&bytes).map_or(bytes, Into::into);
            let catalog = (self.c().model_catalog)().with_visibility(&(self.c().visibility)());
            catalog.codex_visibility(&bytes).map_or(bytes, Into::into)
        } else {
            bytes
        };
        out.remove(header::CONTENT_LENGTH);
        done(status.as_u16());
        let mut response = Response::new(Body::from(body));
        *response.status_mut() = status;
        *response.headers_mut() = out;
        Out::Own(response)
    }
}

/// A stream fed by `produce` through a channel of one, so each piece goes on as it arrives and
/// `produce` stops (dropping the upstream) when the client's side is dropped.
pub(crate) fn async_stream<T: Send + 'static, F: std::future::Future<Output = ()> + Send + 'static>(
    produce: impl FnOnce(tokio::sync::mpsc::Sender<T>) -> F,
) -> impl futures_util::Stream<Item = T> + Send + 'static {
    let (send, receive) = tokio::sync::mpsc::channel(1);
    let task = tokio::spawn(produce(send));
    let guard = AbortOnDrop(task);
    futures_util::stream::unfold((receive, guard), |(mut receive, guard)| async move { receive.recv().await.map(|item| (item, (receive, guard))) })
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn ip_of(ip: Option<ClientIp>) -> String {
    ip.map_or_else(|| "unknown".into(), |ClientIp(ip): ClientIp| ip_text(ip))
}

fn ip_text(ip: IpAddr) -> String {
    ip.to_string()
}

/// Model ids `GET /v1/models/{id}` may name: `[\w.:-]{1,128}`.
fn model_id_ok(id: &str) -> bool {
    (1..=128).contains(&id.chars().count()) && id.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.' || c == ':' || c == '-')
}

/// `inference` for one model: the id is checked from the path itself (`model_id_ok`), as
/// public-gateway.mjs checks it, so `Params` is only taken.
async fn inference_model(_: Params<v1::Model<'_>>, gw: State<Gw>, caller: corten::Caller<Machine>, req: Request) -> Out {
    inference(gw, caller, req).await
}

async fn inference(State(gw): State<Gw>, corten::Caller(Machine(client)): corten::Caller<Machine>, req: Request) -> Out {
    let (parts, body) = req.into_parts();
    let path = parts.uri.path().to_string();
    if let Some(id) = path.strip_prefix("/v1/models/")
        && !model_id_ok(id)
    {
        return error(StatusCode::NOT_FOUND, "Not found", "not_found_error");
    }
    let presented = presented_key(&parts.headers);
    let Some(key) = (gw.c().pool_key)().filter(|k| !k.is_empty()) else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "Pool key unavailable", "api_error");
    };
    let mut headers = HeaderMap::new();
    for (name, value) in &parts.headers {
        let n = name.as_str();
        if !HOP_BY_HOP.contains(&n) && !DROP_REQUEST.contains(&n) && !n.starts_with("cf-") {
            headers.append(name.clone(), value.clone());
        }
    }
    headers.insert(header::HOST, HeaderValue::from_str(&gw.0.pool.host).expect("checked host"));
    let bearer = presented.is_some_and(|p| p.1);
    if bearer {
        headers.insert(header::AUTHORIZATION, HeaderValue::from_str(&format!("Bearer {key}")).unwrap_or(HeaderValue::from_static("")));
    } else {
        headers.insert("x-api-key", HeaderValue::from_str(&key).unwrap_or(HeaderValue::from_static("")));
    }
    let started = (gw.c().now)();
    let path_q = parts
        .uri
        .path_and_query()
        .map_or(path.clone(), |p| p.as_str().to_string());
    let content_type = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or_default()
        .to_string();
    let (g2, method) = (gw.clone(), parts.method.clone());
    let done = move |status: u16| {
        let ms = (g2.c().now)() - started;
        g2.emit("public-request", json!({ "client": client.name, "method": method.as_str(), "path": path, "content_type": content_type, "status": status, "ms": ms }));
    };
    if parts.method == Method::GET && parts.uri.path() == "/v1/models" && parts.uri.query().is_some_and(|q| form_urlencoded::parse(q.as_bytes()).any(|(k, _)| k == "client_version")) {
        return gw.codex_models(&path_q, headers, done).await;
    }
    let body = reqwest::Body::wrap_stream(body.into_data_stream());
    gw.forward(&gw.0.pool, parts.method, &path_q, headers, body, done).await
}

#[component]
fn LoginPage<'a>(req: &'a Req, message: Option<&'a str>) -> impl Document {
    html! {
        <!DOCTYPE html>
        <html lang="en">
            <head>
                <meta charset="utf-8">
                <meta name="viewport" content="width=device-width,initial-scale=1">
                <link rel="stylesheet" href={req.asset(Static::LOGIN_CSS)}>
                <title>"Agent Pools"</title>
                <Corten />
            </head>
            <body>
                <main>
                <form method="post" action={url::Login}>
                    <h1>"Agent Pools"</h1>
                    <p>"Enter this machine's pool key."</p>
                    if let Some(m) = message { <p class="err">{m}</p> }
                    <input type="password" name="key" autocomplete="current-password" autofocus required>
                    <button type="submit">"Sign in"</button>
                </form>
                </main>
            </body>
        </html>
    }
}

async fn login_page(req: Req) -> Out {
    match req.page(html! { <LoginPage req={&req} message={None} /> }) {
        Ok(page) => Out::Page(page),
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "Gateway unavailable", "api_error"),
    }
}

async fn login(
    req: Req,
    State(gw): State<Gw>,
    ip: Option<ClientIp>,
    headers: HeaderMap,
    body: corten::http::Bytes,
) -> Out {
    let ip = ip_of(ip);
    if headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) != Some(gw.0.public_origin.as_str()) {
        return error(StatusCode::FORBIDDEN, "Same-origin form required", "permission_error");
    }
    if gw.locked(&ip) {
        return error(StatusCode::TOO_MANY_REQUESTS, "Too many failed attempts; try again later", "rate_limit_error");
    }
    if body.len() > 4096 {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "Body too large", "error");
    }
    let key = form_urlencoded::parse(&body).find(|(k, _)| k == "key").map(|(_, v)| v.trim().to_string());
    let Some(client) = gw.find_client(key.as_deref()) else {
        gw.fail(&ip, "/login", "unknown-key");
        return match req.page(html! { <LoginPage req={&req} message={Some("That key is not registered.")} /> }) {
            Ok(mut page) => {
                *page.status_mut() = StatusCode::UNAUTHORIZED;
                Out::Page(page)
            }
            Err(_) => error(StatusCode::UNAUTHORIZED, "That key is not registered.", "authentication_error"),
        };
    };
    let secret = match (gw.c().session_secret)() {
        Ok(s) => s,
        Err(e) => return unavailable(&gw, &e),
    };
    let max_age = gw.c().session_days * 86400.0;
    let token = session_token(&secret, &client, (gw.c().now)() + max_age * 1000.0);
    gw.emit("public-login", json!({ "client": client.name, "ip": ip }));
    see_other("/", Some(format!("{COOKIE}={token}; Max-Age={}; Path=/; HttpOnly; Secure; SameSite=Strict", pool_core::js::number_to_string(max_age))))
}

async fn logout() -> Out {
    see_other("/login", Some(format!("{COOKIE}=; Max-Age=0; Path=/; HttpOnly; Secure; SameSite=Strict")))
}

fn unavailable(gw: &Gw, problem: &str) -> Out {
    let message: String = problem.chars().take(200).collect();
    gw.emit("public-gateway-problem", json!({ "message": message }));
    error(StatusCode::SERVICE_UNAVAILABLE, "Gateway unavailable", "api_error")
}

async fn dashboard_read(State(gw): State<Gw>, req: Request) -> Out {
    let (parts, _) = req.into_parts();
    let client = match gw.session(&parts.headers) {
        Ok(c) => c,
        Err(e) => return unavailable(&gw, &e),
    };
    let path = parts.uri.path();
    if client.is_none() {
        // A page goes to the sign-in form; the JSON reads answer 401.
        if !path.starts_with("/api/") {
            return see_other("/login", None);
        }
        return error(StatusCode::UNAUTHORIZED, "Sign in at /login", "authentication_error");
    }
    let headers = gw.read_headers(&parts.headers);
    let path_q = parts.uri.path_and_query().map_or(path.to_string(), |p| p.as_str().to_string());
    gw.forward(&gw.0.service, parts.method, &path_q, headers, reqwest::Body::from(""), |_| {}).await
}

/// The dashboard's own forms (Refresh, and the sign-in steps: open, finish with a pasted link,
/// cancel), for a session and only from the public origin. The service gets them as a write from
/// its own origin, so they act as they do on this PC; the session is what admits them here.
async fn dashboard_write(State(gw): State<Gw>, req: Request) -> Out {
    let (parts, body) = req.into_parts();
    match gw.session(&parts.headers) {
        Ok(Some(_)) => {}
        Ok(None) => return see_other("/login", None),
        Err(e) => return unavailable(&gw, &e),
    }
    if parts.headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) != Some(gw.0.public_origin.as_str()) {
        return error(StatusCode::FORBIDDEN, "Same-origin request required", "permission_error");
    }
    let kind = parts.headers.get(header::CONTENT_TYPE).cloned();
    let form = kind.as_ref().and_then(|v| v.to_str().ok()).is_some_and(|t| {
        let t = t.to_ascii_lowercase();
        t.starts_with("application/x-www-form-urlencoded") || t.starts_with("multipart/form-data")
    });
    let Some(kind) = kind.filter(|_| form) else {
        return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Form required", "error");
    };
    let Ok(Some(body)) = bytes_up_to(body, 64 * 1024).await else {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "Body too large", "error");
    };
    let s = &gw.0.service;
    let mut headers = gw.read_headers(&parts.headers);
    headers.insert(header::ORIGIN, HeaderValue::from_str(&s.origin).expect("checked origin"));
    headers.insert(header::CONTENT_TYPE, kind);
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(body.len()));
    let path_q = parts.uri.path_and_query().map_or_else(|| parts.uri.path().to_string(), |p| p.as_str().to_string());
    gw.forward(s, Method::POST, &path_q, headers, reqwest::Body::from(body), |_| {}).await
}

async fn refresh(State(gw): State<Gw>, req: Request) -> Out {
    let (parts, body) = req.into_parts();
    match gw.session(&parts.headers) {
        Ok(Some(_)) => {}
        Ok(None) => return error(StatusCode::UNAUTHORIZED, "Sign in at /login", "authentication_error"),
        Err(e) => return unavailable(&gw, &e),
    }
    if parts.headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) != Some(gw.0.public_origin.as_str()) {
        return error(StatusCode::FORBIDDEN, "Same-origin request required", "permission_error");
    }
    if !parts.headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").starts_with("application/json") {
        return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "JSON required", "error");
    }
    let Ok(Some(body)) = bytes_up_to(body, 64 * 1024).await else {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "Body too large", "error");
    };
    let mut headers = HeaderMap::new();
    let s = &gw.0.service;
    headers.insert(header::HOST, HeaderValue::from_str(&s.host).expect("checked host"));
    headers.insert(header::ORIGIN, HeaderValue::from_str(&s.origin).expect("checked origin"));
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(body.len()));
    headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
    gw.forward(s, Method::POST, "/api/refresh", headers, reqwest::Body::from(body), |_| {}).await
}
