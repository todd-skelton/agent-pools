//! The refresh cycle's I/O on a copy of the install (pool-service.mjs's `management`, `event`,
//! `sample`, `save`, `authFile`, `clientVersion` and `loadResetPolicies`), with the capacity
//! publisher's hooks. Desktop toasts are written to `logs/toasts.jsonl` instead of shown: a
//! copy never alerts the desktop.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pool_core::js;
use pool_core::refresh::{CyclePolicy, Failure, ForecastInput, Io};
use pool_core::resets::{ResetPolicy, reset_policies};
use serde_json::{Map, Value, json};

use super::publisher::{Owned, Publisher};
use crate::dash::fmt::Zone;

/// Log files rotate to `.1` past this size (events.mjs).
const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
const MANAGEMENT_TIMEOUT: Duration = Duration::from_secs(18);
const VERSIONS_TTL_MS: f64 = 5.0 * 60_000.0;

pub struct FileIo {
    pub root: PathBuf,
    proxy: String,
    key: String,
    http: reqwest::Client,
    claude_callback_port: u16,
    pub publisher: Arc<Publisher>,
    /// What the routes answer from: the state as last saved, the forecast as last
    /// published, the value report as last written.
    pub memory: Arc<super::memory::Memory>,
    zone: Zone,
    versions: Mutex<(f64, HashMap<String, String>)>,
    policies: Mutex<(Option<Vec<ResetPolicy>>, String)>,
    plan_weights: Mutex<Option<Value>>,
    /// Toasts are shown on the desktop (the service itself, on Windows), not only written to
    /// `logs/toasts.jsonl`.
    desktop_toasts: bool,
}

pub fn now_ms() -> f64 {
    crate::watch::now_ms()
}

/// One process's appends, so concurrent events never split or lose a line.
static APPEND: Mutex<()> = Mutex::new(());

// The proxy uses the same error when Windows reserves the port and when another
// process owns it. Do not offer a redirect to a known listener (or on timeout).
async fn callback_unserved(port: u16) -> bool {
    let refused = |ip| async move {
        let addr = std::net::SocketAddr::new(ip, port);
        matches!(tokio::time::timeout(Duration::from_secs(4), tokio::net::TcpStream::connect(addr)).await,
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused)
    };
    let (v4, v6) = tokio::join!(refused(std::net::Ipv4Addr::LOCALHOST.into()), refused(std::net::Ipv6Addr::LOCALHOST.into()));
    v4 && v6
}

/// events.mjs `createEventLog(file)(type, details)`: rotate past 5 MiB, then append one line.
pub fn append_event(file: &Path, kind: &str, details: Value) -> std::io::Result<()> {
    let _guard = APPEND.lock().unwrap_or_else(|e| e.into_inner());
    if std::fs::metadata(file).is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
        let _ = std::fs::rename(file, file.with_extension("jsonl.1"));
    }
    let mut line = Map::new();
    line.insert("at".into(), json!(js::iso(now_ms())));
    line.insert("type".into(), json!(kind));
    if let Value::Object(d) = details {
        line.extend(d);
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    use std::io::Write;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
        .and_then(|mut f| f.write_all(format!("{}\n", js::stringify(&Value::Object(line))).as_bytes()))
}

impl FileIo {
    pub fn new(root: PathBuf, proxy: String, key: String) -> FileIo {
        let http = reqwest::Client::builder().no_proxy().build().expect("an HTTP client with no TLS and no proxy builds");
        let memory = Arc::new(super::memory::Memory::load(&root));
        FileIo {
            publisher: Arc::new(Publisher::new(root.clone(), memory.clone())),
            memory,
            root,
            proxy: proxy.trim_end_matches('/').to_string(),
            key,
            http,
            claude_callback_port: 54545,
            zone: Zone::from_env(),
            versions: Mutex::new((f64::NEG_INFINITY, HashMap::new())),
            policies: Mutex::new((None, String::new())),
            plan_weights: Mutex::new(None),
            desktop_toasts: false,
        }
    }

    /// The same, showing toasts on the desktop as notifications.mjs `toast` does.
    pub fn with_desktop_toasts(mut self) -> FileIo {
        self.desktop_toasts = true;
        self
    }

    #[cfg(test)]
    pub fn with_claude_callback_port(mut self, port: u16) -> Self {
        self.claude_callback_port = port;
        self
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    /// The copy's install.json (a byte-order mark allowed), or `None` when it does not read.
    pub fn install(&self) -> Option<Value> {
        let text = std::fs::read_to_string(self.path("state/install.json")).ok()?;
        serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
    }

    /// One line in the copy's `logs/pool-events.jsonl`, for parts outside the refresh cycle; a
    /// failed write is dropped, as `event(...).catch(() => {})` does.
    pub fn log_event(&self, kind: &str, details: Value) {
        let _ = self.append("logs/pool-events.jsonl", kind, details);
    }

    /// One line in another of the copy's event logs (`logs/public-gateway-events.jsonl`, ...).
    pub fn log_to(&self, rel: &str, kind: &str, details: Value) {
        let _ = self.append(rel, kind, details);
    }

    /// `createEventLog(file)(type, details)` for one of the install's logs.
    fn append(&self, rel: &str, kind: &str, details: Value) -> Result<(), Failure> {
        append_event(&self.path(rel), kind, details).map_err(|e| Failure::new(e.to_string()))
    }

    /// pool-service.mjs `management(endpoint, body, method)`.
    pub async fn call(&self, endpoint: &str, body: Option<Value>, method: Option<String>) -> Result<Value, Failure> {
        let r = self.request(endpoint, body, method).await?;
        Self::management_json(endpoint, r).await
    }

    /// Prefer the automatic localhost redirect. If the Anthropic callback listener
    /// cannot start, the proxy can still accept the redirect via `oauth-callback`.
    pub async fn start_signin(&self, login: &str) -> Result<Value, Failure> {
        let endpoint = format!("{login}-auth-url");
        let r = self.request(&format!("{endpoint}?is_webui=true"), None, None).await?;
        if login == "anthropic" && r.status() == reqwest::StatusCode::INTERNAL_SERVER_ERROR {
            let error = Self::management_error(&endpoint, r.status());
            let detail = r.json::<Value>().await.ok();
            if detail.as_ref().and_then(|v| v["error"].as_str()) != Some("failed to start callback server")
                || !callback_unserved(self.claude_callback_port).await {
                return Err(error);
            }
            let mut result = self.call(&endpoint, None, None).await?;
            if let Some(obj) = result.as_object_mut() {
                obj.insert("manualCallback".into(), Value::Bool(true));
            }
            return Ok(result);
        }
        Self::management_json(&endpoint, r).await
    }

    async fn request(&self, endpoint: &str, body: Option<Value>, method: Option<String>) -> Result<reqwest::Response, Failure> {
        let url = format!("{}/v0/management/{endpoint}", self.proxy);
        let method = method.unwrap_or_else(|| if body.is_some() { "POST".into() } else { "GET".into() });
        let method = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| Failure::new(e.to_string()))?;
        let mut req = self
            .http
            .request(method, url)
            .bearer_auth(&self.key)
            .header("Content-Type", "application/json")
            .timeout(MANAGEMENT_TIMEOUT);
        if let Some(b) = &body {
            req = req.body(js::stringify(b));
        }
        req.send().await.map_err(transport)
    }

    fn management_error(endpoint: &str, status: reqwest::StatusCode) -> Failure {
        let name = endpoint.split('?').next().unwrap_or(endpoint);
        Failure::with_status(format!("Proxy management {name} returned HTTP {}", status.as_u16()), status.as_u16())
    }

    async fn management_json(endpoint: &str, r: reqwest::Response) -> Result<Value, Failure> {
        let status = r.status();
        if !status.is_success() {
            return Err(Self::management_error(endpoint, status));
        }
        let text = r.text().await.map_err(transport)?;
        serde_json::from_str(&text).map_err(|_| Failure { syntax: true, name: Some("SyntaxError".into()), ..Failure::new("Unexpected token in JSON") })
    }
}

/// A failed fetch as Node reports one: a timeout is a `TimeoutError`, anything else `fetch failed`.
fn transport(e: reqwest::Error) -> Failure {
    if e.is_timeout() {
        return Failure { name: Some("TimeoutError".into()), ..Failure::new("The operation was aborted due to timeout") };
    }
    Failure::new(format!("fetch failed ({e})"))
}

fn inside(path: &Path, dir: &Path) -> bool {
    super::copy::within(path, dir)
}

impl Io for FileIo {
    fn check_forecast_basis(&self, accounts: &[Value]) {
        self.publisher.check_basis(accounts);
    }

    fn plan_weights(&self) -> Option<Value> {
        let mut last = self.plan_weights.lock().unwrap();
        if let Some(settings) = self.install() {
            *last = Some(settings["capacityForecast"].get("planWeights").cloned().unwrap_or_else(|| json!({})));
        }
        Some(last.clone().unwrap_or(Value::Null))
    }

    fn now(&self) -> f64 {
        now_ms()
    }

    fn management(&self, endpoint: &str, body: Option<&Value>, method: Option<&str>) -> impl Future<Output = Result<Value, Failure>> + Send {
        self.call(endpoint, body.cloned(), method.map(str::to_string))
    }

    async fn event(&self, kind: &str, details: Value) -> Result<(), Failure> {
        self.append("logs/pool-events.jsonl", kind, details)
    }

    async fn sample(&self, kind: &str, details: Value) -> Result<(), Failure> {
        self.append("logs/usage-samples.jsonl", kind, details)
    }

    async fn save(&self, state: &Value) -> Result<(), Failure> {
        let file = self.path("state/pool-state.json");
        let tmp = self.path("state/pool-state.json.tmp");
        // The routes answer from the state the service holds, saved or not (pool-service.mjs
        // answers from `state`, which a failed save leaves as it is).
        self.memory.set_pool(state);
        std::fs::write(&tmp, js::stringify_pretty(state, 2))
            .and_then(|_| std::fs::rename(&tmp, &file))
            .map_err(|e| Failure::new(e.to_string()))
    }

    async fn toast(&self, title: &str, body: &str) -> Result<(), Failure> {
        // Written first: the gateway hands these to the machines `alertMachines` names.
        self.append("logs/toasts.jsonl", "toast", json!({ "title": title, "body": body }))?;
        if self.desktop_toasts && cfg!(windows) {
            return crate::live::notify::toast(title, body).await.map_err(Failure::new);
        }
        Ok(())
    }

    /// `loadResetPolicies()`: re-read each cycle; an unreadable file keeps the last good policy,
    /// and a change in problems is logged once.
    async fn load_policies(&self) -> Vec<ResetPolicy> {
        let config = match self.install() {
            Some(c) => c,
            None => {
                if let Some(p) = self.policies.lock().unwrap().0.clone() {
                    return p;
                }
                let _ = self.append("logs/pool-events.jsonl", "reset-policy-error", json!({ "message": "state/install.json did not read" }));
                json!({})
            }
        };
        let policies = reset_policies(&config);
        let problems = policies.iter().flat_map(|p| p.problems.iter().cloned()).collect::<Vec<_>>().join("; ");
        let report = {
            let mut last = self.policies.lock().unwrap();
            let changed = problems != last.1;
            *last = (Some(policies.clone()), problems.clone());
            changed && !problems.is_empty()
        };
        if report {
            let _ = self.append("logs/pool-events.jsonl", "reset-policy-invalid", json!({ "problems": problems }));
        }
        self.memory.set_policies(&policies);
        policies
    }

    /// `authFile(file)`: only a file inside the copy's `auth/` (after resolving links) is read.
    async fn auth_file(&self, file: &Value) -> Option<Value> {
        let dir = std::fs::canonicalize(self.path("auth")).ok()?;
        let path = std::fs::canonicalize(js::to_string(file.get("path"))).ok()?;
        if !inside(&path, &dir) {
            return None;
        }
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
    }

    /// The client versions the proxy presents upstream, read every five minutes; a failed read
    /// keeps the last answer.
    async fn client_version(&self, provider: &str) -> Option<String> {
        let id = match provider {
            "codex" => "codex",
            "claude" => "claude-code",
            _ => return None,
        };
        let stale = {
            let v = self.versions.lock().unwrap();
            now_ms() - v.0 >= VERSIONS_TTL_MS
        };
        if stale {
            let read = self.call("client-versions", None, None).await.ok();
            let fresh: HashMap<String, String> = read
                .as_ref()
                .and_then(|r| r.get("clients"))
                .and_then(Value::as_object)
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, c)| {
                            let v = c.get("effective")?.as_str()?;
                            let semver = v.split('.').count() == 3 && v.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
                            semver.then(|| (k.clone(), v.to_string()))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mut v = self.versions.lock().unwrap();
            v.0 = now_ms();
            if !fresh.is_empty() {
                v.1 = fresh;
            }
        }
        self.versions.lock().unwrap().1.get(id).cloned()
    }

    async fn sleep(&self, ms: f64) {
        tokio::time::sleep(Duration::from_millis(ms.max(0.0) as u64)).await
    }

    async fn timer(&self, ms: f64) {
        tokio::time::sleep(Duration::from_millis(ms.max(0.0) as u64)).await
    }

    fn random_uuid(&self) -> String {
        uuid::Uuid::new_v4().to_string()
    }

    fn local_offset_minutes(&self, ms: f64) -> f64 {
        f64::from(self.zone.offset_hours(ms)) * 60.0
    }

    fn forecast(&self, input: ForecastInput<'_>) -> impl Future<Output = Option<Result<Option<Value>, Failure>>> + Send {
        let owned = Owned::from(input);
        let publisher = self.publisher.clone();
        let install = self.install().unwrap_or_else(|| json!({}));
        async move {
            let now = now_ms();
            let work = tokio::task::spawn_blocking(move || publisher.update(&install, owned, now)).await;
            let (doc, logged) = match work {
                Ok(r) => r,
                Err(e) => (None, vec![("capacity-forecast-problem".to_string(), json!({ "problem": format!("error: {e}") }))]),
            };
            for (kind, details) in logged {
                let _ = self.append("logs/pool-events.jsonl", &kind, details);
            }
            Some(Ok(doc))
        }
    }

    fn credit_plan(&self, accounts: &[Value], policy: &CyclePolicy, now: f64) -> Option<Result<Option<HashSet<String>>, Failure>> {
        Some(Ok(self.publisher.plan(&policy.reset.provider, now, accounts, policy.reset.headroom_percent)))
    }

    fn refill_demand(&self, policy: &ResetPolicy, now: f64) -> Option<Result<Option<Value>, Failure>> {
        Some(Ok(self.publisher.refill_demand(&policy.provider, now)))
    }

    fn known_reset(&self, provider: &str, now: f64) -> Option<f64> {
        self.publisher.known_reset(provider, now)
    }

    /// `startCodexWindows`: a model, or a family of the model registry for its current one.
    fn window_start_model(&self) -> Option<String> {
        let settings = self.install()?;
        let named = settings.get("startCodexWindows")?.as_str().map(str::trim).filter(|m| !m.is_empty())?;
        let registry = crate::live::read_json(&self.path("state/model-registry.json")).unwrap_or(Value::Null);
        let family = &registry["families"][named];
        let current = family["current"].as_str().filter(|_| family["provider"] == "codex");
        Some(current.unwrap_or(named).to_string())
    }

    fn drain_first(&self, provider: &str, now: f64) -> Option<Result<Option<HashMap<String, f64>>, Failure>> {
        Some(Ok(self.publisher.drain_first(provider, now)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_family_starts_codex_weeks_with_its_current_model() {
        let root = std::env::temp_dir().join(format!("window-start-model-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(root.join("state")).unwrap();
        let put = |file: &str, v: Value| std::fs::write(root.join("state").join(file), v.to_string()).unwrap();
        put("install.json", json!({}));
        let io = FileIo::new(root.clone(), "http://127.0.0.1:1".into(), "key".into());
        assert_eq!(io.window_start_model(), None, "off unless asked for");
        put("model-registry.json", json!({ "families": {
            "luna": { "provider": "codex", "current": "gpt-6-luna" }, "opus": { "provider": "claude", "current": "claude-opus" },
        } }));
        for (named, model) in [("luna", Some("gpt-6-luna")), ("gpt-other", Some("gpt-other")), ("opus", Some("opus")), (" ", None)] {
            put("install.json", json!({ "startCodexWindows": named }));
            assert_eq!(io.window_start_model().as_deref(), model);
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
