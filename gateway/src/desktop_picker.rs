//! Agent Pools' OpenAI models in the signed-in Claude desktop app's Code model picker. The
//! splitter runs this as a second loopback listener when `splitter.json` enables it, and
//! nothing changes unless the desktop app is started with this listener's PAC URL. The listener accepts CONNECT for claude.ai:443 only and
//! terminates TLS there with a certificate from a CA constrained to claude.ai. Every request is
//! relayed to claude.ai with its own headers and body; the one change is that a JSON response
//! carrying `model_selector_config` gains the pool rows on the matching surfaces. Events hold
//! metadata only (selector rewrites and selection answers): no cookies, bodies, queries or
//! identifiers beyond a path shape.
use std::sync::{Arc, RwLock};
use std::time::Duration;

use corten::extract::{FromRequestParts, bytes_up_to};
use corten::http::{
    Body, Bytes, HeaderMap, HeaderValue, IntoResponse, Method, Request, Response, StatusCode,
    header,
};
use corten::{
    App, Middleware, Next, Relay,
    upgrade::{Upgrade, tunnel},
};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;

use crate::claude_split::{Observe, policy};
use crate::intercept::{self, Tunnels, client_left};

pub const HOST: &str = "claude.ai";
const REWRITE_LIMIT: usize = 16 * 1024 * 1024;
const STATE_LIMIT: usize = 1024 * 1024;
const MARKER: &[u8] = b"\"model_selector_config\"";

/// The effort levels Claude's effort control can send, in its order.
const CLAUDE_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// One picker row the listener adds: a raw pool model ID, so Claude's own effort control
/// picks the effort and the splitter passes it through (`output_config.effort`).
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub model: String,
    pub name: String,
    pub description: String,
    /// Admitted efforts Claude can send, in Claude's order.
    pub efforts: Vec<String>,
    pub default_effort: String,
}

/// `gpt-6.2-sol` -> `GPT-6.2 Sol`.
pub fn display_name(id: &str) -> String {
    let mut parts = id.split('-');
    let family = parts.next().unwrap_or_default().to_ascii_uppercase();
    let mut out = family;
    for (i, p) in parts.enumerate() {
        out.push(if i == 0 { '-' } else { ' ' });
        let mut c = p.chars();
        if let Some(first) = c.next() {
            out.extend(first.to_uppercase());
            out.push_str(c.as_str());
        }
    }
    out
}

impl Row {
    /// One row per current OpenAI model the pool shows, with at least one admitted effort Claude
    /// can send. Claude models are already in the account's own lineup, and only the Code tab's
    /// local sessions reach the splitter.
    pub fn openai(catalog: &crate::model_catalog::Catalog) -> Vec<Row> {
        catalog
            .shown()
            .filter(|m| m.provider == "openai")
            .filter_map(|m| {
                let efforts: Vec<String> =
                    CLAUDE_EFFORTS.iter().filter(|e| m.admitted_efforts.iter().any(|a| a == *e)).map(|e| (*e).into()).collect();
                let default_effort = if efforts.iter().any(|e| e == "high") { "high".into() } else { efforts.last()?.clone() };
                Some(Row {
                    model: m.id.clone(),
                    name: display_name(&m.id),
                    description: format!("OpenAI through Agent Pools; effort {}", efforts.join(", ")),
                    efforts,
                    default_effort,
                })
            })
            .collect()
    }
}

#[derive(Clone)]
pub struct Config {
    pub tls: TlsAcceptor,
    pub rows: Vec<Row>,
    /// `model_selector_config` entry ids that gain the rows. The desktop Code tab reads `code`
    /// and `ccd`; `ccr` (cloud sessions) cannot reach the local splitter, so it is left alone.
    pub surfaces: Vec<String>,
    /// The port the PAC script names (this listener's).
    pub port: u16,
    pub upstream_origin: String,
    /// Extra trust for offline fixture upstreams. Verification is never disabled.
    pub upstream_ca: Option<reqwest::Certificate>,
    pub header_timeout: Duration,
    pub idle_timeout: Duration,
    pub observe: Observe,
}

impl Config {
    pub fn new(tls: TlsAcceptor, rows: Vec<Row>, port: u16) -> Self {
        Self {
            tls,
            rows,
            surfaces: vec!["code".into(), "ccd".into()],
            port,
            upstream_origin: format!("https://{HOST}"),
            upstream_ca: None,
            header_timeout: Duration::from_secs(120),
            idle_timeout: Duration::from_secs(300),
            observe: Arc::new(|_| {}),
        }
    }
}

struct Shared {
    cfg: Config,
    /// Starts as `cfg.tls`; the splitter's renewal loop replaces it.
    tls: RwLock<TlsAcceptor>,
    /// Starts as `cfg.rows`; the splitter's catalog refresh replaces it.
    rows: RwLock<Arc<Vec<Row>>>,
    http: reqwest::Client,
    upstream: String,
    connections: Arc<Semaphore>,
}

#[derive(Clone)]
pub struct Proxy(Arc<Shared>);
#[derive(Clone)]
struct Decrypted(Arc<Shared>);

fn origin(raw: &str) -> Result<String, String> {
    let u = reqwest::Url::parse(raw).map_err(|_| "Invalid desktop picker upstream origin")?;
    let loopback = u
        .host_str()
        .is_some_and(|h| h == "localhost" || h.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_ok_and(|a| a.is_loopback()));
    if !u.username().is_empty()
        || u.password().is_some()
        || u.path() != "/"
        || u.query().is_some()
        || !(u.scheme() == "https" || (u.scheme() == "http" && loopback))
    {
        return Err("Use an HTTPS or loopback HTTP origin without credentials, paths or queries".into());
    }
    Ok(u.origin().ascii_serialization())
}

pub fn pac(port: u16) -> String {
    format!(
        "function FindProxyForURL(url, host) {{\n  if (host === \"{HOST}\") return \"PROXY 127.0.0.1:{port}; DIRECT\";\n  return \"DIRECT\";\n}}\n"
    )
}

/// The decrypted claude.ai surface on its own, for tests that skip the TLS hop.
pub fn decrypted(cfg: Config) -> Result<App<impl Middleware>, String> {
    Ok(build(cfg)?.1)
}

fn build(cfg: Config) -> Result<(Arc<Shared>, App<Decrypted>), String> {
    if cfg.rows.is_empty() {
        return Err("No pool rows to add; the catalog has no admitted OpenAI selections".into());
    }
    let upstream = origin(&cfg.upstream_origin)?;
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
    let tls = RwLock::new(cfg.tls.clone());
    let rows = RwLock::new(Arc::new(cfg.rows.clone()));
    let shared = Arc::new(Shared {
        cfg,
        tls,
        rows,
        http,
        upstream,
        connections: Arc::new(Semaphore::new(128)),
    });
    let decrypted = App::new(corten::Routes::new())
        .policy(corten::security::Policy::new().host(HOST))
        .deadline(None)
        .shutdown_grace(crate::SHUTDOWN_GRACE)
        .max_request_head(64 * 1024)
        .middleware(Decrypted(shared.clone()));
    Ok((shared, decrypted))
}

/// Replaces the claude.ai leaf for new tunnels (open tunnels keep theirs) and the pool rows.
#[derive(Clone)]
pub struct Handle(Arc<Shared>);
impl Handle {
    pub fn replace_tls(&self, tls: TlsAcceptor) {
        *self.0.tls.write().unwrap_or_else(|e| e.into_inner()) = tls;
    }
    /// Rows for responses that start after this. No rows is refused, as at startup.
    pub fn replace_rows(&self, rows: Vec<Row>) -> Result<(), &'static str> {
        if rows.is_empty() {
            return Err("No pool rows to add; the catalog has no admitted OpenAI selections");
        }
        *self.0.rows.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(rows);
        Ok(())
    }
}

impl Shared {
    fn rows(&self) -> Arc<Vec<Row>> {
        self.rows.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// The caller binds loopback only.
pub fn app(cfg: Config) -> Result<(App<Proxy>, Handle), String> {
    let (shared, decrypted) = build(cfg)?;
    let handle = Handle(shared.clone());
    let (tunnels, incoming) = intercept::channel();
    let opening = shared.clone();
    let app = App::new(corten::Routes::new())
        .policy(corten::security::Policy::new().any_host())
        .deadline(None)
        .shutdown_grace(crate::SHUTDOWN_GRACE)
        .max_connections(256)
        .connect(move |req| open(opening.clone(), tunnels.clone(), req))
        .task("desktop-picker-decrypted", move |_| {
            intercept::serve(incoming, decrypted, std::future::pending())
        })
        .middleware(Proxy(shared));
    Ok((app, handle))
}

pub async fn serve(listener: tokio::net::TcpListener, app: App<Proxy>) -> Result<(), std::io::Error> {
    if !listener.local_addr()?.ip().is_loopback() {
        return Err(std::io::Error::other("The desktop picker proxy must bind loopback only"));
    }
    corten::serve_on(vec![listener], app).await
}

fn emit(s: &Shared, event: Value) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (s.cfg.observe)(event)));
}

fn refuse(status: u16, message: &'static str) -> Response {
    let mut res = Response::new(Body::from(json!({"type":"error","error":{"type":"desktop_picker_error","message":message}}).to_string()));
    *res.status_mut() = StatusCode::from_u16(status).unwrap();
    res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

impl Middleware for Proxy {
    async fn call(&self, req: Request, next: impl Next) -> Response {
        let shared = &self.0;
        if req.method() == Method::GET && req.uri().path() == "/proxy.pac" {
            let mut res = Response::new(Body::from(pac(shared.cfg.port)));
            res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/x-ns-proxy-autoconfig"));
            res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            return res;
        }
        if req.method() == Method::GET && req.uri().path() == "/health" {
            let mut res = Response::new(Body::from(
                json!({"schema":"desktop-picker/v1","service":"agent-pools-desktop-picker","rows":shared.rows().len(),"surfaces":shared.cfg.surfaces}).to_string(),
            ));
            res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
            return res;
        }
        if req.method() != Method::CONNECT {
            return refuse(405, "CONNECT only");
        }
        next.run(req).await
    }
}

/// Answers a CONNECT for claude.ai:443, the only destination accepted, and hands the decrypted
/// connection to [`Decrypted`].
async fn open(shared: Arc<Shared>, tunnels: Tunnels, mut req: Request) -> Response {
    let target = req
        .uri()
        .authority()
        .map(|a| (a.host().to_ascii_lowercase(), a.port_u16()));
    if req.uri().path_and_query().is_some() || target != Some((HOST.into(), Some(443))) {
        return refuse(403, "Only claude.ai:443 is accepted");
    }
    let Ok(permit) = shared.connections.clone().try_acquire_owned() else {
        return refuse(503, "Too many active tunnels");
    };
    let tls = shared.tls.read().unwrap_or_else(|e| e.into_inner()).clone();
    // Shutdown is the decrypted app's: it lets an answer in progress finish.
    let accepted = tunnel(&mut req, move |io, _signal| async move {
        let _permit = permit;
        let Ok(Ok(io)) = tokio::time::timeout(intercept::HANDSHAKE, tls.accept(io)).await else {
            emit(&shared, json!({"route":"desktop-picker-tls-failed"}));
            return;
        };
        tunnels.carry(io).await;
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

/// A path with identifiers folded, for events: `/api/organizations/{id}/model_selector/code`.
pub fn shape(path: &str) -> String {
    path.split('/')
        .map(|s| {
            let digits = s.bytes().filter(u8::is_ascii_digit).count();
            if s.len() >= 16 && (digits >= 4 || s.contains('-')) { "{id}" } else { s }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// What a rewrite changed, per `model_selector_config` entry. Model IDs and key names only.
pub fn inject(doc: &mut Value, rows: &[Row], surfaces: &[String]) -> Vec<Value> {
    let mut report = Vec::new();
    walk(doc, rows, surfaces, &mut report);
    report
}

fn walk(v: &mut Value, rows: &[Row], surfaces: &[String], report: &mut Vec<Value>) {
    match v {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                if key == "model_selector_config" {
                    for entry in child.as_array_mut().into_iter().flatten() {
                        report.push(surface(entry, rows, surfaces));
                    }
                } else {
                    walk(child, rows, surfaces, report);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|x| walk(x, rows, surfaces, report)),
        _ => {}
    }
}

fn surface(entry: &mut Value, rows: &[Row], surfaces: &[String]) -> Value {
    let id = entry["id"].as_str().unwrap_or_default().to_string();
    let wanted = surfaces.iter().any(|s| id.eq_ignore_ascii_case(s));
    let Some(models) = entry.get_mut("models").and_then(Value::as_array_mut) else {
        return json!({"surface":id,"matched":wanted,"models":null,"added":0});
    };
    // Rows name their model by `id` (claude.ai today) or `model`; the app matches rows by it.
    let key = if models.iter().any(|m| m["id"].is_string()) { "id" } else { "model" };
    let ids: Vec<Value> = models.iter().map(|m| m[key].clone()).collect();
    let current = |m: &&Value| {
        m[key].as_str().is_some_and(|x| x.starts_with("claude-"))
            && !matches!(m["section"].as_str(), Some("deprecated" | "legacy"))
            && m.get("intro_allowance").is_none_or(Value::is_null)
    };
    let template = models.iter().find(current).or_else(|| models.first()).cloned();
    let keys: Vec<String> = template.as_ref().and_then(Value::as_object).map(|o| o.keys().cloned().collect()).unwrap_or_default();
    // Capability metadata only, so a mismatch with Claude's effort control can be diagnosed.
    let template_shape = template.as_ref().map(|t| json!({"id":t[key],"thinking":t["thinking"],"runtime":t["runtime"]})).unwrap_or(Value::Null);
    let mut added = 0;
    if let (true, Some(template)) = (wanted, template) {
        for row in rows {
            if models.iter().any(|m| m[key] == row.model.as_str()) {
                continue;
            }
            let mut r = template.clone();
            if let Some(o) = r.as_object_mut() {
                for (k, v) in o.iter_mut() {
                    match k.as_str() {
                        "name" | "display_name" | "label" | "title" | "short_name" if v.is_string() => *v = json!(row.name),
                        "description" if v.is_string() => *v = json!(row.description),
                        "supports_fast_mode" if v.is_boolean() => *v = json!(false),
                        _ => {}
                    }
                }
                o.insert(key.into(), json!(row.model));
                for k in ["intro_allowance", "notice", "notice_text", "fast_mode"] {
                    o.remove(k);
                }
                // Claude's effort control: the template's options, narrowed to the admitted ones.
                if let Some(options) = o.get_mut("thinking").and_then(|t| t.get_mut("effort_options")).and_then(Value::as_array_mut) {
                    options.retain(|e| e["id"].as_str().is_some_and(|id| row.efforts.iter().any(|x| x == id)));
                    for e in options.iter_mut() {
                        if let Some(e) = e.as_object_mut().filter(|e| e.contains_key("recommended")) {
                            e.insert("recommended".into(), json!(e["id"] == row.default_effort.as_str()));
                        }
                    }
                }
                if let Some(runtime) = o.get_mut("runtime").and_then(Value::as_object_mut) {
                    runtime.insert("default_effort".into(), json!(row.default_effort));
                }
            }
            models.push(r);
            added += 1;
        }
    }
    let shape = wanted.then(|| template_shape.clone());
    json!({"surface":id,"matched":wanted,"key":key,"models":ids,"templateKeys":keys,"templateEffort":shape,"added":added})
}

fn has_body(h: &HeaderMap) -> bool {
    h.contains_key(header::TRANSFER_ENCODING)
        || h.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok()).is_some_and(|n| n > 0)
}

fn json_identity(h: &HeaderMap) -> bool {
    h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|v| v.starts_with("application/json"))
        && h.get(header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()).is_none_or(|v| v.eq_ignore_ascii_case("identity"))
}

impl Middleware for Decrypted {
    async fn call(&self, req: Request, _next: impl Next) -> Response {
        let s = &self.0;
        let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or_default();
        if !(host.eq_ignore_ascii_case(HOST) || host.eq_ignore_ascii_case("claude.ai:443"))
            || req.uri().scheme().is_some()
            || req.uri().authority().is_some()
            || !policy::canonical_path(req.uri().path())
        {
            return refuse(400, "Expected a canonical claude.ai origin-form request");
        }
        let path = req.uri().path().to_string();
        let target = format!("{}{}", s.upstream, req.uri().path_and_query().map(|p| p.as_str()).unwrap_or("/"));
        if req.headers().contains_key(header::UPGRADE) {
            return websocket(s.clone(), req, target).await;
        }
        let state = matches!(*req.method(), Method::PUT | Method::POST | Method::PATCH)
            && path.contains("/model_selector_state/");
        let left = client_left(req.extensions());
        let (parts, body) = req.into_parts();
        let mut headers = clean(&parts.headers);
        // Identity everywhere, so any JSON response can be inspected wherever the list arrives.
        headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        let mut selection = None;
        let outgoing = if state {
            let Ok(Ok(Some(bytes))) =
                tokio::time::timeout(Duration::from_secs(30), bytes_up_to(body, STATE_LIMIT)).await
            else {
                return refuse(413, "Model selector state body unreadable or too large");
            };
            let ours = |id: &str| {
                let quoted = format!("\"{id}\"");
                bytes.windows(quoted.len()).any(|w| w == quoted.as_bytes())
            };
            selection = Some(s.rows().iter().any(|r| ours(&r.model)) || bytes.windows(6).any(|w| w == b"pool--"));
            Some(reqwest::Body::from(bytes))
        } else if has_body(&parts.headers) {
            Some(reqwest::Body::wrap_stream(body.into_data_stream()))
        } else {
            None
        };
        let mut request = s.http.request(parts.method.clone(), target).headers(headers);
        if let Some(b) = outgoing {
            request = request.body(b);
        }
        let sent = tokio::select! {
            sent = tokio::time::timeout(s.cfg.header_timeout, request.send()) => sent,
            _ = left => return refuse(502, "The client left before claude.ai answered"),
        };
        let response = match sent {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => return refuse(502, "claude.ai unavailable through the desktop picker proxy"),
            Err(_) => return refuse(504, "claude.ai timed out through the desktop picker proxy"),
        };
        let status = response.status();
        let mut headers = clean(response.headers());
        if let Some(pool) = selection {
            let bytes = response.bytes().await.unwrap_or_default();
            let error = (pool && !status.is_success()).then(|| String::from_utf8_lossy(&bytes[..bytes.len().min(400)]).into_owned());
            emit(s, json!({"route":"desktop-picker-selection","path":shape(&path),"status":status.as_u16(),"pooled":pool,"error":error}));
            return Relay::new(status, headers, Body::from(bytes)).into_response();
        }
        if !(status == StatusCode::OK && json_identity(&headers)) {
            return Relay::new(
                status,
                headers,
                Body::from_stream(response.bytes_stream()).ends_with_client(),
            )
            .into_response();
        }
        // Buffer up to the limit; a longer body is relayed as read so far plus the rest.
        let mut upstream = response.bytes_stream();
        let mut buffered = Vec::new();
        let mut complete = true;
        while let Some(chunk) = upstream.next().await {
            let Ok(chunk) = chunk else {
                return refuse(502, "claude.ai response interrupted");
            };
            buffered.extend_from_slice(&chunk);
            if buffered.len() > REWRITE_LIMIT {
                complete = false;
                break;
            }
        }
        if !complete {
            let rest = upstream.map(|c| c.map_err(std::io::Error::other));
            let body = stream::once(async move { Ok::<_, std::io::Error>(Bytes::from(buffered)) })
                .chain(rest);
            return Relay::new(status, headers, Body::from_stream(body).ends_with_client())
                .into_response();
        }
        if !buffered.windows(MARKER.len()).any(|w| w == MARKER) {
            return Relay::new(status, headers, Body::from(buffered)).into_response();
        }
        let Ok(mut doc) = serde_json::from_slice::<Value>(&buffered) else {
            emit(s, json!({"route":"desktop-picker-config","path":shape(&path),"error":"UNPARSED"}));
            return Relay::new(status, headers, Body::from(buffered)).into_response();
        };
        let report = inject(&mut doc, &s.rows(), &s.cfg.surfaces);
        emit(s, json!({"route":"desktop-picker-config","path":shape(&path),"surfaces":report}));
        if report.iter().all(|r| r["added"] == 0) {
            return Relay::new(status, headers, Body::from(buffered)).into_response();
        }
        for h in [header::CONTENT_LENGTH, header::ETAG, header::LAST_MODIFIED] {
            headers.remove(h);
        }
        Relay::new(status, headers, Body::from(serde_json::to_vec(&doc).unwrap_or(buffered))).into_response()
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
        _ => return refuse(502, "claude.ai WebSocket unavailable"),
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
        return refuse(502, "claude.ai WebSocket upgrade failed");
    };
    let mut headers = headers;
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    upgrade
        .switch(headers, move |mut local, signal| async move {
            tokio::select! {
                _ = tokio::io::copy_bidirectional(&mut local, &mut remote) => {},
                _ = signal.aborted() => {},
            }
        })
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows() -> Vec<Row> {
        vec![Row {
            model: "gpt-x".into(),
            name: "GPT-X".into(),
            description: "pooled".into(),
            efforts: vec!["medium".into(), "high".into()],
            default_effort: "high".into(),
        }]
    }

    #[test]
    fn display_names_read_like_the_lineup() {
        assert_eq!(display_name("gpt-6.2-sol"), "GPT-6.2 Sol");
        assert_eq!(display_name("gpt-6-luna"), "GPT-6 Luna");
        assert_eq!(display_name("gpt-7"), "GPT-7");
    }

    #[test]
    fn openai_rows_offer_only_admitted_efforts_claude_can_send() {
        let catalog: crate::model_catalog::Catalog = serde_json::from_value(json!({"schema":"model-catalog/v1","models":[
            {"provider":"openai","id":"gpt-a","efforts":["minimal","low","medium"],"admittedEfforts":["low","medium"]},
            {"provider":"openai","id":"gpt-b","efforts":["medium","high","xhigh"],"admittedEfforts":["xhigh","high"]},
            {"provider":"openai","id":"gpt-c","efforts":["minimal"],"admittedEfforts":["minimal"]},
            {"provider":"anthropic","id":"claude-z","efforts":["high"],"admittedEfforts":["high"]}
        ]}))
        .unwrap();
        let rows = Row::openai(&catalog);
        let got: Vec<_> = rows.iter().map(|r| (r.model.as_str(), r.efforts.join(","), r.default_effort.as_str())).collect();
        assert_eq!(got, [("gpt-a", "low,medium".into(), "medium"), ("gpt-b", "high,xhigh".into(), "high")]);
    }

    #[test]
    fn adds_rows_to_code_surfaces_only_by_cloning_a_current_row() {
        let mut doc = json!({"account":{"model_selector_config":[
            {"id":"code","models":[
                {"model":"claude-old-1","name":"Old 1","section":"legacy","description":"old"},
                {"model":"claude-new-2","name":"New 2","description":"newest","effort":{"levels":["low","high"]},"intro_allowance":null}
            ]},
            {"id":"chat","models":[{"model":"claude-new-2","name":"New 2"}]}
        ]}});
        let report = inject(&mut doc, &rows(), &["code".into()]);
        assert_eq!(report.len(), 2);
        assert_eq!(report[0]["added"], 1);
        assert_eq!(report[1]["added"], 0);
        let added = &doc["account"]["model_selector_config"][0]["models"][2];
        assert_eq!(added["model"], "gpt-x");
        assert_eq!(added["name"], "GPT-X");
        assert_eq!(added["description"], "pooled");
        assert_eq!(added["effort"]["levels"], json!(["low", "high"]));
        assert!(added.get("intro_allowance").is_none());
        assert_eq!(doc["account"]["model_selector_config"][1]["models"].as_array().unwrap().len(), 1);
        // Idempotent: a second pass adds nothing.
        assert_eq!(inject(&mut doc, &rows(), &["code".into()])[0]["added"], 0);
    }

    #[test]
    fn id_keyed_rows_get_their_own_id_and_effort_options_on_exact_surfaces() {
        let options = json!([{"id":"low","label":"Low"},{"id":"medium","label":"Medium"},{"id":"high","label":"High","recommended":true},
            {"id":"xhigh","label":"Extra high"},{"id":"max","label":"Max","recommended":false}]);
        let row = json!({"id":"claude-opus-5-5","name":"Opus 5.5","short_name":"Opus 5.5","description":"Most capable",
            "section":"primary","notice":"x","supports_fast_mode":true,"fast_mode":{"x":1},
            "thinking":{"effort_options":options},"runtime":{"default_effort":"xhigh","other":1}});
        let mut doc = json!({"model_selector_config":[
            {"id":"ccd","models":[row.clone()]},
            {"id":"code","models":[row.clone()]},
            {"id":"ccr","models":[row.clone()]},
            {"id":"code_projects_threads","models":[row]}
        ]});
        let report = inject(&mut doc, &rows(), &["code".into(), "ccd".into()]);
        let added: Vec<_> = report.iter().map(|r| (r["surface"].as_str().unwrap(), r["added"].as_u64().unwrap())).collect();
        assert_eq!(added, [("ccd", 1), ("code", 1), ("ccr", 0), ("code_projects_threads", 0)]);
        assert_eq!(report[0]["key"], "id");
        assert_eq!(report[0]["models"], json!(["claude-opus-5-5"]));
        let r = &doc["model_selector_config"][0]["models"][1];
        assert_eq!(r["id"], "gpt-x");
        assert!(r.get("model").is_none());
        assert_eq!((r["name"].as_str(), r["short_name"].as_str()), (Some("GPT-X"), Some("GPT-X")));
        assert!(r.get("notice").is_none() && r.get("fast_mode").is_none());
        assert_eq!(r["supports_fast_mode"], false);
        assert_eq!(
            r["thinking"]["effort_options"],
            json!([{"id":"medium","label":"Medium"},{"id":"high","label":"High","recommended":true}])
        );
        assert_eq!(r["runtime"], json!({"default_effort":"high","other":1}));
        let original = &doc["model_selector_config"][0]["models"][0];
        assert_eq!((original["id"].as_str(), original["runtime"]["default_effort"].as_str()), (Some("claude-opus-5-5"), Some("xhigh")));
        assert_eq!(original["thinking"]["effort_options"].as_array().unwrap().len(), 5);
    }

    #[test]
    fn shapes_fold_identifiers() {
        assert_eq!(
            shape("/api/organizations/cdc2561e-7baa-4645-bfe0-56b64d00aff8/model_selector/code"),
            "/api/organizations/{id}/model_selector/code"
        );
    }

    #[test]
    fn pac_routes_only_claude_ai() {
        let p = pac(8327);
        assert!(p.contains("host === \"claude.ai\"") && p.contains("PROXY 127.0.0.1:8327") && p.contains("return \"DIRECT\""));
    }
}
