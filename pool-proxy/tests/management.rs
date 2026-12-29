//! The management API as pool-core and the pool service call it. Every credential here is made up.

use std::collections::VecDeque;
use std::future::Future;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use account_runtime::*;
use http::{HeaderMap, Method, StatusCode};
use management::*;
use pool_proxy::client_versions::ClientVersions;
use pool_proxy::credential_store::CredentialStore;
use pool_proxy::usage::{UsageQueue, UsageRecord};
use pool_proxy::{account_runtime, config, management, service};
use serde_json::{json, Value};
use service::{
    Clock, Service, ServiceConfig, Transport, TransportError, UpstreamBody, UpstreamRequest,
    UpstreamResponse,
};

const NOW: Millis = 1_794_000_000_000;
const HOUR: Millis = 3_600_000;
const KEY: &str = "fixture-management-key";
const SECRET: &str = "fixture-secret-value";
const OPUS: &str = "claude-opus-5-5";

struct Offline;

impl Transport for Offline {
    type Body = Offline;

    async fn send(&self, _: UpstreamRequest) -> Result<UpstreamResponse<Offline>, TransportError> {
        panic!("the management API called a provider")
    }
}

impl UpstreamBody for Offline {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        Ok(None)
    }
}

struct Fixed;

/// A provider that gives one answer to everything and remembers what it was sent.
#[derive(Clone)]
struct Fake {
    sent: Arc<Mutex<Vec<UpstreamRequest>>>,
    /// Status, headers and the pieces of the body; `None` when nothing answers.
    reply: Option<(u16, HeaderMap, Vec<Result<Vec<u8>, TransportError>>)>,
}

impl Fake {
    fn new(
        status: u16,
        headers: &[(&'static str, &str)],
        body: Vec<Result<Vec<u8>, TransportError>>,
    ) -> Fake {
        let headers = headers
            .iter()
            .map(|(name, value)| (name.parse().unwrap(), value.parse().unwrap()))
            .collect();
        Fake {
            sent: Arc::default(),
            reply: Some((status, headers, body)),
        }
    }

    fn ok() -> Fake {
        Fake::new(200, &[], vec![Ok(b"{}".to_vec())])
    }

    fn sent(&self) -> Vec<UpstreamRequest> {
        std::mem::take(&mut *self.sent.lock().unwrap())
    }
}

struct Pieces(VecDeque<Result<Vec<u8>, TransportError>>);

impl UpstreamBody for Pieces {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        self.0.pop_front().transpose()
    }
}

impl Transport for Fake {
    type Body = Pieces;

    async fn send(
        &self,
        request: UpstreamRequest,
    ) -> Result<UpstreamResponse<Pieces>, TransportError> {
        self.sent.lock().unwrap().push(request);
        let (status, headers, body) = self
            .reply
            .clone()
            .ok_or_else(|| TransportError(format!("no route {SECRET}")))?;
        Ok(UpstreamResponse {
            status: StatusCode::from_u16(status).unwrap(),
            headers,
            body: Pieces(body.into()),
        })
    }
}

impl Clock for Fixed {
    fn now(&self) -> Millis {
        NOW
    }

    fn sleep(&self, _: Millis) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(std::future::ready(()))
    }
}

struct Pool {
    dir: PathBuf,
    management: Management,
    service: Service<Offline>,
}

impl Drop for Pool {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Pool {
    fn new() -> Pool {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "pool-proxy-management-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(dir.join("auth")).unwrap();
        let write = |name: &str, v: Value| std::fs::write(dir.join(name), v.to_string()).unwrap();
        write(
            "auth/a.json",
            json!({ "type": "claude", "access_token": SECRET, "refresh_token": SECRET,
            "email": "Todd@Example.test", "priority": 7, "pool_refill_route": { "family": "opus" } }),
        );
        write(
            "auth/c.json",
            json!({ "type": "codex", "access_token": SECRET, "id_token": SECRET, "account_id": "Acct-C" }),
        );
        write(
            "auth/d.json",
            json!({ "type": "claude", "access_token": SECRET, "disabled": true }),
        );
        write(
            "live-models.json",
            json!({ "format": 1, "lists": { "a.json": {
            "account": "claude|email=todd@example.test", "fetched_at": "2026-11-06T20:00:00Z", "models": [{ "id": OPUS }] } } }),
        );

        let hold = HoldConfig {
            enabled: true,
            ..Default::default()
        };
        let mut runtime = AccountRuntime::new(RuntimeConfig {
            hold,
            ..Default::default()
        });
        let (credentials, catalog) = load(&dir);
        for c in &credentials {
            runtime.upsert(c.profile.clone(), NOW - HOUR);
        }
        let management = Management::new(KEY);
        management.set_accounts(&credentials, &catalog).unwrap();
        let service = Service::new(Offline, Arc::new(Fixed), runtime, ServiceConfig::default());
        Pool {
            dir,
            management,
            service,
        }
    }

    fn ask(&self, method: Method, endpoint: &str, body: Value) -> (u16, Value) {
        let path = format!("/v0/management/{endpoint}");
        let auth = format!("Bearer {KEY}");
        let r = call(
            &self.management,
            &self.service,
            "127.0.0.1",
            method,
            &path,
            Some(&auth),
            &body.to_string(),
        )
        .unwrap();
        (r.status.as_u16(), r.body)
    }

    fn file(&self, id: &str) -> Value {
        let (status, listing) = self.ask(Method::GET, "auth-files", Value::Null);
        assert_eq!(status, 200);
        listing["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == id)
            .unwrap()
            .clone()
    }

    fn fail(&self, failure: &Failure) {
        self.service
            .runtime()
            .record_result("a.json", &route(), Err(failure), NOW - 2_000)
            .unwrap();
    }

    fn recovery(&self) -> Value {
        let file = self.file("a.json");
        json!({ "auth_index": file["auth_index"], "generation": file["routing"]["generation"], "observed_after": "2026-11-06T21:19:59Z" })
    }

    fn serve_fields(&self) {
        self.management
            .serve_fields(Arc::new(CredentialStore::new(&load(&self.dir).0)));
    }

    /// The credential file.
    fn saved(&self, name: &str) -> Value {
        serde_json::from_slice(&std::fs::read(self.dir.join("auth").join(name)).unwrap()).unwrap()
    }

    fn index(&self, id: &str) -> Value {
        self.file(id)["auth_index"].clone()
    }

    /// `POST api-call`, sent if it is not refused.
    fn call_provider(&self, body: &Value) -> (u16, Value) {
        let auth = format!("Bearer {KEY}");
        let answer = self.post_call(Some(&auth), body);
        assert!(!answer.body.to_string().contains(SECRET), "{answer:?}");
        (answer.status.as_u16(), answer.body)
    }

    fn post_call(&self, auth: Option<&str>, body: &Value) -> Answer {
        let mut headers = HeaderMap::new();
        if let Some(auth) = auth {
            headers.insert("authorization", auth.parse().unwrap());
        }
        let (peer, body) = (IpAddr::from([127, 0, 0, 1]), body.to_string());
        let path = "/v0/management/api-call";
        let request = ManagementRequest {
            peer,
            method: &Method::POST,
            path,
            headers: &headers,
            body: body.as_bytes(),
        };
        match self.management.reply(&self.service, &request, NOW).unwrap() {
            Reply::Answer(answer) => answer,
            Reply::Call(call) => tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(call.send()),
        }
    }
}

fn load(dir: &Path) -> (Vec<config::LoadedCredential>, config::ModelCatalog) {
    let mut credentials = config::load_credentials(&dir.join("auth"))
        .unwrap()
        .credentials;
    let catalog = config::load_model_catalog(&dir.join("live-models.json")).unwrap();
    catalog.apply(&mut credentials);
    (credentials, catalog)
}

fn route() -> RouteQuery {
    RouteQuery {
        providers: vec!["claude".into()],
        model: OPUS.into(),
        ..Default::default()
    }
}

fn http(status: u16) -> Failure {
    Failure {
        error: RuntimeError::http(status, "upstream"),
        ..Default::default()
    }
}

fn limit() -> Failure {
    Failure {
        retry_after: Some(HOUR),
        credential_scope: true,
        ..http(429)
    }
}

fn call(
    m: &Management,
    s: &Service<Offline>,
    peer: &str,
    method: Method,
    path: &str,
    auth: Option<&str>,
    body: &str,
) -> Option<Answer> {
    let mut headers = HeaderMap::new();
    if let Some(auth) = auth {
        headers.insert("authorization", auth.parse().unwrap());
    }
    let peer: IpAddr = peer.parse().unwrap();
    m.answer(
        s,
        &ManagementRequest {
            peer,
            method: &method,
            path,
            headers: &headers,
            body: body.as_bytes(),
        },
        NOW,
    )
}

#[test]
fn only_a_local_caller_with_the_key_gets_in() {
    let pool = Pool::new();
    let good = format!("Bearer {KEY}");
    let ask = |m: &Management, peer: &str, auth: Option<&str>| {
        let r = call(
            m,
            &pool.service,
            peer,
            Method::GET,
            "/v0/management/auth-files",
            auth,
            "",
        )
        .unwrap();
        (r.status.as_u16(), r.body.get("files").is_some())
    };
    for peer in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
        assert_eq!(ask(&pool.management, peer, Some(&good)), (200, true));
    }
    assert_eq!(
        ask(&pool.management, "192.168.1.9", Some(&good)),
        (403, false)
    );
    for auth in [
        None,
        Some(KEY),
        Some("Bearer "),
        Some("Bearer wrong"),
        Some("Basic fixture-management-key"),
    ] {
        assert_eq!(
            ask(&pool.management, "127.0.0.1", auth),
            (401, false),
            "{auth:?}"
        );
    }
    for blank in ["", "  "] {
        assert_eq!(
            ask(&Management::new(blank), "127.0.0.1", Some("Bearer ")),
            (403, false)
        );
    }
}

#[test]
fn a_hashed_key_admits_the_key_and_never_the_hash() {
    let pool = Pool::new();
    let ask = |management: &Management, key: &str| {
        let auth = format!("Bearer {key}");
        let path = "/v0/management/outage-holds";
        call(
            management,
            &pool.service,
            "127.0.0.1",
            Method::GET,
            path,
            Some(&auth),
            "",
        )
        .unwrap()
        .status
        .as_u16()
    };
    let parts = bcrypt::hash_with_result(KEY, 4).unwrap();
    for version in [
        bcrypt::Version::TwoA,
        bcrypt::Version::TwoB,
        bcrypt::Version::TwoY,
    ] {
        let hashed = parts.format_for_version(version);
        let management = Management::new(&hashed);
        // Before and after the key has matched once.
        for _ in 0..2 {
            assert_eq!(
                ["wrong", &hashed, "", KEY].map(|key| ask(&management, key)),
                [401, 401, 401, 200]
            );
        }
        // One that is cut short matches nothing.
        let cut = &hashed[..20];
        assert_eq!(
            [cut, KEY].map(|key| ask(&Management::new(cut), key)),
            [401, 401]
        );
    }
}

#[test]
fn a_listing_has_what_the_refresh_cycle_reads() {
    let pool = Pool::new();
    let a = pool.file("a.json");
    let path = std::path::absolute(pool.dir.join("auth").join("a.json")).unwrap();
    let index = config::auth_index("claude", &path).unwrap();
    assert_eq!(
        a,
        json!({
            "id": "a.json", "auth_index": index, "name": "a.json", "provider": "claude", "disabled": false, "priority": 7,
            "status_message": "", "path": path.display().to_string(), "email": "Todd@Example.test",
            "routing": { "generation": "1", "checked_at": "2026-11-06T21:20:00Z", "status": "ready", "quota_blocked": false,
                "models": { OPUS: { "status": "ready", "next_retry_after": "0001-01-01T00:00:00Z", "quota": false } } },
            "live_models": { "source": "live", "fetched_at": "2026-11-06T20:00:00Z", "checked_at": "0001-01-01T00:00:00Z", "models": 1 },
        })
    );
    let c = pool.file("c.json");
    assert_eq!(c["id_token"], json!({ "chatgpt_account_id": "Acct-C" }));
    assert_eq!(
        (&c["live_models"]["source"], &c["live_models"]["models"]),
        (&json!("pending"), &json!(0))
    );
    let d = pool.file("d.json");
    assert_eq!(
        (
            &d["disabled"],
            &d["routing"]["status"],
            d.get("live_models")
        ),
        (&json!(true), &json!("disabled"), None)
    );
}

#[test]
fn a_failed_refresh_is_listed_and_no_token_is() {
    let pool = Pool::new();
    let base = pool
        .service
        .runtime()
        .account("a.json")
        .unwrap()
        .profile
        .credential
        .clone();
    let refused = RuntimeError::http(500, "try later");
    pool.service
        .runtime()
        .record_refresh("a.json", &base, Err(refused), NOW)
        .unwrap();
    assert_eq!(
        pool.file("a.json")["refresh_error"],
        json!({ "code": "refresh_failed", "http_status": 500, "message": "try later",
        "since": "2026-11-06T21:20:00Z", "last_failed_at": "2026-11-06T21:20:00Z", "attempts": 1 })
    );
    let (_, listing) = pool.ask(Method::GET, "auth-files", Value::Null);
    assert!(!listing.to_string().contains(SECRET));
    let shown = format!("{:?}", pool.management);
    assert!(!shown.contains(KEY) && !shown.contains(SECRET));
}

#[test]
fn a_recovery_frees_the_account_it_observed() {
    let pool = Pool::new();
    pool.fail(&limit());
    assert_eq!(pool.file("a.json")["routing"]["status"], "blocked");
    let request = pool.recovery();
    let (status, answer) = pool.ask(Method::POST, "recover-quota", request.clone());
    assert_eq!(
        (status, &answer["changed"], &answer["routing"]["status"]),
        (200, &json!(true), &json!("ready"))
    );
    assert_eq!(
        pool.file("a.json")["routing"]["models"][OPUS]["status"],
        "ready"
    );
    // The same observation again is of a state that is gone.
    assert_eq!(
        pool.ask(Method::POST, "recover-quota", request),
        (
            409,
            json!({ "error": "routing changed; obtain fresh status" })
        )
    );
}

#[test]
fn a_recovery_that_cannot_be_right_changes_nothing() {
    let pool = Pool::new();
    pool.fail(&limit());
    let good = pool.recovery();
    let with = |key: &str, value: Value| {
        let mut request = good.clone();
        request[key] = value;
        request
    };
    for (request, status) in [
        (json!("text"), 400),
        (json!({}), 400),
        (with("generation", json!("x")), 400),
        (with("observed_after", json!("yesterday")), 400),
        (with("auth_index", json!("unknown")), 404),
        (with("generation", json!("1")), 409),
        (with("observed_after", json!("2026-11-06T21:00:00Z")), 409),
    ] {
        assert_eq!(
            pool.ask(Method::POST, "recover-quota", request.clone()).0,
            status,
            "{request}"
        );
    }
    assert_eq!(pool.file("a.json")["routing"]["status"], "blocked");
}

#[test]
fn held_requests_are_counted() {
    let pool = Pool::new();
    let holds = || pool.ask(Method::GET, "outage-holds", Value::Null).1;
    assert_eq!(holds(), json!({ "enabled": true, "active": 0, "turns": 0 }));
    pool.fail(&http(503));
    let hold = pool
        .service
        .runtime()
        .begin_hold(
            &route(),
            None,
            "test",
            &RoundFailure::Upstream(http(503)),
            NOW,
        )
        .unwrap();
    assert_eq!(holds()["active"], 1);
    pool.service.runtime().finish_hold(hold, true);
    assert_eq!(holds()["active"], 0);
}

#[test]
fn what_is_not_ported_or_not_attached_is_not_found() {
    let pool = Pool::new();
    for (method, endpoint) in [
        (Method::PATCH, "auth-files/fields"),
        (Method::POST, "api-call"),
        (Method::POST, "live-models/refresh"),
        (Method::GET, "client-versions"),
        (Method::GET, "usage-queue"),
        (Method::DELETE, "auth-files"),
        (Method::GET, "recover-quota"),
        (Method::GET, "anthropic-auth-url"),
        (Method::POST, "oauth-callback"),
    ] {
        assert_eq!(pool.ask(method, endpoint, Value::Null).0, 404, "{endpoint}");
    }
    assert_eq!(pool.file("a.json").get("pool_refill_route"), None);
    let outside = call(
        &pool.management,
        &pool.service,
        "127.0.0.1",
        Method::POST,
        "/v1/messages",
        None,
        "",
    );
    assert_eq!(outside, None);

    // Nor do the endpoints that can be attached bring others with them.
    pool.serve_fields();
    pool.management.serve_api_calls(Offline);
    pool.management
        .serve_client_versions(ClientVersions::new("", "", NOW));
    pool.management.serve_usage(Arc::new(UsageQueue::new(0)));
    for (method, endpoint) in [
        (Method::POST, "live-models/refresh"),
        (Method::DELETE, "auth-files"),
        (Method::GET, "recover-quota"),
        (Method::GET, "api-call"),
        (Method::PATCH, "auth-files"),
        (Method::POST, "usage-queue"),
    ] {
        assert_eq!(pool.ask(method, endpoint, Value::Null).0, 404, "{endpoint}");
    }
}

#[test]
fn settings_are_saved_and_used_at_once() {
    let pool = Pool::new();
    pool.serve_fields();
    assert_eq!(
        pool.file("a.json")["pool_refill_route"],
        json!({ "family": "opus" })
    );
    assert_eq!(pool.file("c.json").get("pool_refill_route"), None);
    // A refresh the file does not have.
    let base = pool
        .service
        .runtime()
        .account("a.json")
        .unwrap()
        .profile
        .credential
        .clone();
    let newer =
        json!({ "type": "claude", "access_token": "fixture-newer-token", "refresh_token": SECRET });
    let newer = Credential::from_metadata(newer.as_object().unwrap().clone());
    pool.service
        .runtime()
        .record_refresh("a.json", &base, Ok(newer), NOW)
        .unwrap();

    let route = json!({ "family": "sonnet", "until": 5 });
    let ok = (200, json!({ "status": "ok" }));
    let request = json!({ "name": "a.json", "priority": -3, "pool_refill_route": route });
    assert_eq!(pool.ask(Method::PATCH, "auth-files/fields", request), ok);
    let listed = pool.file("a.json");
    assert_eq!(
        (&listed["priority"], &listed["pool_refill_route"]),
        (&json!(-3), &route)
    );
    assert_eq!(
        pool.saved("a.json"),
        json!({ "type": "claude", "access_token": SECRET, "refresh_token": SECRET,
        "email": "Todd@Example.test", "priority": -3, "pool_refill_route": route })
    );
    let token = || {
        pool.service
            .runtime()
            .account("a.json")
            .unwrap()
            .profile
            .credential
            .token()
            .map(String::from)
    };
    assert_eq!(token().as_deref(), Some("fixture-newer-token"));

    // One setting leaves the other alone.
    let request = json!({ "name": "a.json", "pool_refill_route": null });
    assert_eq!(pool.ask(Method::PATCH, "auth-files/fields", request), ok);
    let listed = pool.file("a.json");
    assert_eq!(
        (&listed["priority"], &listed["pool_refill_route"]),
        (&json!(-3), &Value::Null)
    );
    assert_eq!(token().as_deref(), Some("fixture-newer-token"));
}

#[test]
fn a_setting_that_is_not_allowed_changes_nothing() {
    let pool = Pool::new();
    pool.serve_fields();
    let before = pool.saved("a.json");
    for (request, status) in [
        (json!("text"), 400),
        (json!({}), 400),
        (json!({ "priority": 1 }), 400),
        (json!({ "name": " ", "priority": 1 }), 400),
        (json!({ "name": "a.json" }), 400),
        (json!({ "name": "a.json", "priority": "1" }), 400),
        (json!({ "name": "a.json", "priority": 1.5 }), 400),
        (json!({ "name": "a.json", "priority": null }), 400),
        (
            json!({ "name": "a.json", "priority": 1, "pool_refill_route": "opus" }),
            400,
        ),
        (
            json!({ "name": "a.json", "priority": 1, "disabled": true }),
            400,
        ),
        (json!({ "name": "a.json", "access_token": "other" }), 400),
        (json!({ "name": "../a.json", "priority": 1 }), 404),
    ] {
        assert_eq!(
            pool.ask(Method::PATCH, "auth-files/fields", request.clone())
                .0,
            status,
            "{request}"
        );
    }
    assert_eq!(pool.saved("a.json"), before);
    assert_eq!(pool.file("a.json")["priority"], 7);

    let file = pool.dir.join("auth/a.json");
    let request = json!({ "name": "a.json", "priority": 1 });
    std::fs::write(&file, format!("{{\"{SECRET}")).unwrap();
    let (status, answer) = pool.ask(Method::PATCH, "auth-files/fields", request.clone());
    assert_eq!((status, answer.to_string().contains(SECRET)), (500, false));
    std::fs::remove_file(&file).unwrap();
    assert_eq!(pool.ask(Method::PATCH, "auth-files/fields", request).0, 404);
    assert!(!file.exists());
    assert_eq!(pool.file("a.json")["priority"], 7);
}

#[test]
fn a_provider_call_has_the_accounts_token_and_its_answer_does_not() {
    let pool = Pool::new();
    let fake = Fake::new(
        429,
        &[("retry-after", "30"), ("set-cookie", "a=b")],
        vec![Ok(b"{\"a\":".to_vec()), Ok(b"1}".to_vec())],
    );
    pool.management.serve_api_calls(fake.clone());
    let url = "https://api.anthropic.com/api/oauth/usage?cedar_ember=1&skip_spend=1";
    let request = json!({ "auth_index": pool.index("a.json"), "method": "get", "url": url,
        "header": { "Authorization": "Bearer $TOKEN$", "anthropic-beta": "oauth-2025-04-20", "x-app": "cli" } });
    // The provider's refusal is an answer.
    let answer =
        json!({ "status_code": 429, "header": { "Retry-After": ["30"] }, "body": "{\"a\":1}" });
    assert_eq!(pool.call_provider(&request), (200, answer));
    let sent = fake.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        (
            &sent[0].method,
            sent[0].url.as_str(),
            sent[0].body.as_slice()
        ),
        (&Method::GET, url, &b""[..])
    );
    let mut headers: Vec<(&str, &str)> = sent[0]
        .headers
        .iter()
        .map(|(n, v)| (n.as_str(), v.to_str().unwrap()))
        .collect();
    headers.sort();
    let (bearer, agent) = (
        format!("Bearer {SECRET}"),
        concat!("pool-proxy/", env!("CARGO_PKG_VERSION")),
    );
    assert_eq!(
        headers,
        [
            ("accept-encoding", "identity"),
            ("anthropic-beta", "oauth-2025-04-20"),
            ("authorization", bearer.as_str()),
            ("user-agent", agent),
            ("x-app", "cli")
        ]
    );

    // The key is needed as for everything else.
    for auth in [None, Some("Bearer wrong")] {
        assert_eq!(pool.post_call(auth, &request).status, 401);
    }
    assert!(fake.sent().is_empty());
}

#[test]
fn every_call_of_the_refresh_cycle_is_allowed() {
    let pool = Pool::new();
    let fake = Fake::ok();
    pool.management.serve_api_calls(fake.clone());
    let backend = "https://chatgpt.com/backend-api";
    for (id, method, url) in [
        ("a.json", "GET", "https://api.anthropic.com/api/oauth/usage".to_string()),
        ("a.json", "GET", "https://api.anthropic.com/api/oauth/profile".into()),
        ("a.json", "POST", "https://api.anthropic.com/api/organizations/01a07e72-c84d-7fd3-8207-d217b41cc649/reset_rate_limits".into()),
        ("c.json", "GET", format!("{backend}/wham/usage")),
        ("c.json", "GET", format!("{backend}/wham/rate-limit-reset-credits")),
        ("c.json", "POST", format!("{backend}/wham/rate-limit-reset-credits/consume")),
        ("c.json", "GET", format!("{backend}/subscriptions?account_id=Acct-C")),
        ("c.json", "GET", format!("{backend}/checkout_pricing_config/configs/US")),
        ("c.json", "POST", format!("{backend}/codex/responses")),
    ] {
        let request = json!({ "auth_index": pool.index(id), "method": method, "url": url, "data": "{\"n\":1}",
            "header": { "Accept": "application/json", "Content-Type": "application/json", "User-Agent": "codex_cli_rs/1.2.3",
                "Originator": "Codex Desktop", "Chatgpt-Account-Id": "Acct-C", "OpenAI-Beta": "x" } });
        assert_eq!(pool.call_provider(&request).0, 200, "{url}");
        let sent = fake.sent();
        assert_eq!((sent[0].url.as_str(), sent[0].body.as_slice()), (url.as_str(), &b"{\"n\":1}"[..]));
        assert_eq!(sent[0].headers["user-agent"], "codex_cli_rs/1.2.3");
    }
}

#[test]
fn no_other_call_is_sent() {
    let pool = Pool::new();
    let fake = Fake::ok();
    pool.management.serve_api_calls(fake.clone());
    let usage = "https://api.anthropic.com/api/oauth/usage";
    let good = json!({ "auth_index": pool.index("a.json"), "method": "GET", "url": usage, "header": { "Authorization": "Bearer $TOKEN$" } });
    let with = |key: &str, value: Value| {
        let mut request = good.clone();
        request[key] = value;
        request
    };
    for url in [
        "https://chatgpt.com/backend-api/wham/usage",
        "http://api.anthropic.com/api/oauth/usage",
        "https://api.anthropic.com:444/api/oauth/usage",
        "https://user@api.anthropic.com/api/oauth/usage",
        "https://api.anthropic.com.example.test/api/oauth/usage",
        "https://api.anthropic.com@example.test/api/oauth/usage",
        "https://api.anthropic.com/api/oauth/usage/",
        "https://api.anthropic.com/api/oauth/usage/../../../v1/messages",
        "https://api.anthropic.com/api/oauth/usage%2f..%2fprofile",
        "https://api.anthropic.com/v1/messages",
        "http://127.0.0.1:8317/v0/management/auth-files",
        "file:///etc/passwd",
    ] {
        assert_eq!(pool.call_provider(&with("url", json!(url))).0, 403, "{url}");
    }
    for method in ["POST", "DELETE", "CONNECT"] {
        assert_eq!(
            pool.call_provider(&with("method", json!(method))).0,
            403,
            "{method}"
        );
    }
    // A turn is Codex's alone, and no other address under its own.
    let responses = "https://chatgpt.com/backend-api/codex/responses";
    for (id, method, url) in [
        ("a.json", "POST", responses.to_string()),
        ("c.json", "GET", responses.into()),
        ("c.json", "POST", format!("{responses}/compact")),
    ] {
        let request = json!({ "auth_index": pool.index(id), "method": method, "url": url });
        assert_eq!(pool.call_provider(&request).0, 403, "{id} {method} {url}");
    }
    for organization in [
        "short",
        "01a07e72-c84d-7fd3-8207-d217b41cc64g",
        "aaaaaaaa/bbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "",
    ] {
        let mut request = with(
            "url",
            json!(format!(
                "https://api.anthropic.com/api/organizations/{organization}/reset_rate_limits"
            )),
        );
        request["method"] = json!("POST");
        assert_eq!(pool.call_provider(&request).0, 403, "{organization}");
    }
    for (request, status) in [
        (json!("text"), 400),
        (with("method", json!("")), 400),
        (with("method", json!("G T")), 400),
        (with("url", json!("")), 400),
        (with("url", json!("/api/oauth/usage")), 400),
        (with("header", json!({ "Host": "example.test" })), 400),
        (with("header", json!({ "X-Forwarded-For": "$TOKEN$" })), 400),
        (with("header", json!({ "Accept": "a\r\nHost: b" })), 400),
        (with("proxy_url", json!("http://example.test")), 400),
        (with("auth_index", json!("")), 404),
        (with("auth_index", json!("unknown")), 404),
    ] {
        assert_eq!(pool.call_provider(&request).0, status, "{request}");
    }
    // Rather than a call without a token.
    let base = pool
        .service
        .runtime()
        .account("a.json")
        .unwrap()
        .profile
        .credential
        .clone();
    let empty = Credential::from_metadata(json!({ "type": "claude" }).as_object().unwrap().clone());
    pool.service
        .runtime()
        .record_refresh("a.json", &base, Ok(empty), NOW)
        .unwrap();
    assert_eq!(
        pool.call_provider(&good),
        (400, json!({ "error": "auth token not found" }))
    );
    assert!(fake.sent().is_empty());
}

#[test]
fn an_answer_that_does_not_come_whole_is_an_error() {
    // A turn's events come back as they were, whole.
    let events = "event: response.created\ndata: {}\n\nevent: response.completed\ndata: {}\n\n";
    let (start, rest) = events.as_bytes().split_at(30);
    let fake = Fake::new(200, &[], vec![Ok(start.to_vec()), Ok(rest.to_vec())]);
    let pool = Pool::new();
    pool.management.serve_api_calls(fake.clone());
    let url = "https://chatgpt.com/backend-api/codex/responses";
    let request = json!({ "auth_index": pool.index("c.json"), "method": "POST", "url": url,
        "header": { "Accept": "text/event-stream" }, "data": "{\"stream\":true}" });
    let answer = json!({ "status_code": 200, "header": {}, "body": events });
    assert_eq!(pool.call_provider(&request), (200, answer));
    assert_eq!(fake.sent().len(), 1);

    let broken = || Err(TransportError(format!("reset {SECRET}")));
    for (fake, message) in [
        (
            Fake {
                sent: Arc::default(),
                reply: None,
            },
            "request failed",
        ),
        (
            Fake::new(200, &[], vec![Ok(b"{".to_vec()), broken()]),
            "failed to read response",
        ),
        (
            Fake::new(200, &[], vec![Ok(vec![b' '; 5 << 20]); 2]),
            "the response is too large",
        ),
    ] {
        let pool = Pool::new();
        pool.management.serve_api_calls(fake);
        let url = "https://chatgpt.com/backend-api/wham/usage";
        let request = json!({ "auth_index": pool.index("c.json"), "method": "GET", "url": url });
        assert_eq!(
            pool.call_provider(&request),
            (502, json!({ "error": message }))
        );
    }
}

#[test]
fn client_versions_are_read_again_when_they_are_old() {
    let pool = Pool::new();
    let runs = Arc::new(AtomicU32::new(0));
    let prints = Arc::new(Mutex::new(Ok("2.1.290 (Claude Code)\n".to_string())));
    let run = {
        let (runs, prints) = (runs.clone(), prints.clone());
        move |binary: &str| {
            assert_eq!(binary, "/opt/claude");
            runs.fetch_add(1, Ordering::SeqCst);
            prints.lock().unwrap().clone()
        }
    };
    pool.management
        .serve_client_versions(ClientVersions::with_runner(" /opt/claude ", "", run, NOW));
    let ask = |now: Millis| {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {KEY}").parse().unwrap());
        let (peer, path) = (
            IpAddr::from([127, 0, 0, 1]),
            "/v0/management/client-versions",
        );
        let request = ManagementRequest {
            peer,
            method: &Method::GET,
            path,
            headers: &headers,
            body: b"",
        };
        pool.management
            .answer(&pool.service, &request, now)
            .unwrap()
            .body["clients"]
            .clone()
    };
    // The version is read on another thread.
    let read_at = |now: Millis| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let clients = ask(now);
            if clients["claude-code"]["checked_at"] == json!(format_time(now)) {
                return clients;
            }
            assert!(Instant::now() < deadline, "{clients}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let claude = |version: &str, now| json!({ "binary": "/opt/claude", "version": version, "checked_at": format_time(now), "effective": version });
    assert_eq!(
        read_at(NOW),
        json!({ "claude-code": claude("2.1.290", NOW),
        "codex": { "checked_at": "0001-01-01T00:00:00Z", "effective": "0.154.0" } })
    );

    // A failure keeps the version, and is tried again sooner.
    *prints.lock().unwrap() = Err("busy".into());
    assert_eq!(
        ask(NOW + 6 * HOUR - 1)["claude-code"],
        claude("2.1.290", NOW)
    );
    let later = NOW + 6 * HOUR;
    let mut failed = claude("2.1.290", later);
    failed["error"] = json!("busy");
    assert_eq!(read_at(later)["claude-code"], failed);
    *prints.lock().unwrap() = Ok("2.1.291".into());
    assert_eq!(ask(later + 59_999)["claude-code"], failed);
    assert_eq!(
        read_at(later + 60_000)["claude-code"],
        claude("2.1.291", later + 60_000)
    );
    assert_eq!(runs.load(Ordering::SeqCst), 3);
}

#[test]
fn usage_records_are_taken_once_and_in_order() {
    let pool = Pool::new();
    let queue = Arc::new(UsageQueue::new(0));
    pool.management.serve_usage(queue.clone());
    let push = |id: &str, at: Millis| {
        queue.push(
            &UsageRecord {
                request_id: id.into(),
                ..Default::default()
            },
            at,
        )
    };
    let take = |query: &str| {
        let (status, body) = pool.ask(Method::GET, &format!("usage-queue{query}"), Value::Null);
        assert_eq!(status, 200, "{query}");
        body.as_array()
            .unwrap()
            .iter()
            .map(|r| r["request_id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    // Kept for 60 seconds.
    push("expired", NOW - 60_001);
    push("1", NOW - 60_000);
    for id in ["2", "3", "4", "5"] {
        push(id, NOW);
    }
    for query in ["?count=0", "?count=-1", "?count=x"] {
        assert_eq!(
            pool.ask(Method::GET, &format!("usage-queue{query}"), Value::Null)
                .0,
            400,
            "{query}"
        );
    }
    assert_eq!(take("?count=2"), ["1", "2"]);
    assert_eq!(take(""), ["3"]);
    assert_eq!(take("?count=500"), ["4", "5"]);
    assert!(take("?count=500").is_empty());
}

#[test]
fn a_file_that_changes_account_is_refused_and_the_old_listing_stays() {
    let pool = Pool::new();
    let (credentials, catalog) = load(&pool.dir);
    let path = credentials[0].path.clone();
    for text in [
        json!({ "type": "claude", "email": "other@example.test" }).to_string(),
        format!("{{\"{SECRET}"),
    ] {
        std::fs::write(&path, text).unwrap();
        let error = pool
            .management
            .set_accounts(&credentials, &catalog)
            .unwrap_err();
        assert_eq!(error, FileChanged { path: path.clone() });
        assert!(!format!("{error} {error:?}").contains(SECRET));
    }
    assert_eq!(pool.file("a.json")["email"], "Todd@Example.test");
}
