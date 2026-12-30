//! public-gateway.test.mjs (Agent Pools 5c696f6) on the Corten gateway, over real sockets: each
//! case starts recording upstreams (the pool and the service) and the gateway on loopback.
//! Where a status differs by design (README, `lib.rs`), the case says so.

use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use corten::extract::bytes_up_to;
use corten::http::{Body, HeaderMap, Request, Response};
use pools_gateway::{Client, Config, app, sha256};
use serde_json::{Value, json};

const HOST: &str = "pool.example.test";
const ORIGIN: &str = "https://pool.example.test";
const MACHINE_KEY: &str = "ap-machine-fixture-key";
const POOL_KEY: &str = "pool-fixture-key";

#[derive(Clone, Debug)]
struct Seen {
    path: String,
    headers: HeaderMap,
    body: String,
}

type Handler = Arc<dyn Fn(&Seen) -> Response + Send + Sync>;

struct Upstream {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

async fn upstream(handler: Handler) -> Upstream {
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let s = seen.clone();
    let service = tower::service_fn(move |req: Request| {
        let (s, handler) = (s.clone(), handler.clone());
        async move {
            let (parts, body) = req.into_parts();
            let body = bytes_up_to(body, 64 * 1024 * 1024)
                .await
                .ok()
                .flatten()
                .unwrap_or_default();
            let seen = Seen {
                path: parts.uri.path_and_query().map(|p| p.to_string()).unwrap_or_default(),
                headers: parts.headers,
                body: String::from_utf8_lossy(&body).into_owned(),
            };
            s.lock().unwrap().push(seen.clone());
            Ok::<_, Infallible>(handler(&seen))
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(corten::Server::default().serve_on(
        vec![listener],
        service,
        std::future::pending(),
    ));
    Upstream { url, seen }
}

struct Fixture {
    pool: Upstream,
    service: Upstream,
    events: Arc<Mutex<Vec<(String, Value)>>>,
    clients: Arc<Mutex<Vec<Client>>>,
    clock: Arc<AtomicU64>,
    port: u16,
    http: reqwest::Client,
}

fn sse_pool() -> Handler {
    Arc::new(|_| {
        Response::builder()
            .header("content-type", "text/event-stream")
            .header("set-cookie", "private=1")
            .header("connection", "close")
            .body(Body::from("data: one\n\ndata: two\n\n"))
            .unwrap()
    })
}

fn json_service() -> Handler {
    Arc::new(|s| Response::builder().header("content-type", "application/json").body(Body::from(serde_json::json!({ "path": s.path }).to_string())).unwrap())
}

async fn fixture_with(pool: Handler, service: Handler, tune: impl FnOnce(&mut Config)) -> Fixture {
    let (pool, service) = (upstream(pool).await, upstream(service).await);
    let events: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
    let clients = Arc::new(Mutex::new(vec![Client { name: "work-pc".into(), key_sha256: sha256(MACHINE_KEY) }]));
    let clock = Arc::new(AtomicU64::new(0));
    let mut config = Config::new(HOST, &pool.url, &service.url);
    let (c, e, k) = (clients.clone(), events.clone(), clock.clone());
    config.clients = Arc::new(move || c.lock().unwrap().clone());
    config.pool_key = Arc::new(|| Some(POOL_KEY.into()));
    config.session_secret = Arc::new(|| Ok("s".repeat(40)));
    config.observe = Arc::new(move |kind, data| e.lock().unwrap().push((kind.to_string(), data)));
    // A clock of 0 is the real one.
    config.now = Arc::new(move || match k.load(Ordering::SeqCst) {
        0 => pools_gateway::now_ms(),
        t => t as f64,
    });
    tune(&mut config);
    let app = app(config).expect("a valid config");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { corten::serve_on(vec![listener], app).await.unwrap() });
    let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).no_proxy().build().unwrap();
    Fixture { pool, service, events, clients, clock, port, http }
}

async fn fixture() -> Fixture {
    fixture_with(sse_pool(), json_service(), |_| {}).await
}

#[tokio::test]
async fn model_catalog_requires_machine_auth_and_never_relays_private_registry_data() {
    let f = fixture_with(sse_pool(), json_service(), |c| {
        c.model_catalog = Arc::new(|| pools_gateway::model_catalog::Catalog::from_registry(&json!({"models":{
            "gpt-fixture":{"role":"current","provider":"codex","efforts":["low"],"admittedEfforts":["low"],"accounts":["private-account"]},
            "gpt-retired":{"role":"historical","provider":"codex","efforts":["low"],"admittedEfforts":["low"]}
        }})));
    }).await;
    assert_eq!(f.call("GET", "/v1/agent-pools/models", &[], None).await.status, 401);
    let cookie = f.login().await;
    assert_eq!(f.call("GET", "/v1/agent-pools/models", &[("cookie", &cookie)], None).await.status, 401);
    let r = f.call("GET", "/v1/agent-pools/models", &[("x-api-key", MACHINE_KEY)], None).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.headers["cache-control"], "private, no-store");
    assert!(!r.body.contains("private-account"));
    assert!(!r.body.contains("gpt-retired"));
    let catalog: pools_gateway::model_catalog::Catalog = serde_json::from_str(&r.body).unwrap();
    catalog.validate().unwrap();
    assert_eq!(catalog.models[0].provider, "openai");
    assert!(f.pool_seen().is_empty() && f.service_seen().is_empty());
}

#[tokio::test]
async fn the_catalog_carries_auto_compact_windows_only_when_asked() {
    let f = fixture_with(sse_pool(), json_service(), |c| {
        c.model_catalog = Arc::new(|| pools_gateway::model_catalog::Catalog::from_registry(&json!({"models":{
            "gpt-fixture":{"role":"current","provider":"codex","efforts":["low"],"admittedEfforts":["low"]},
            "claude-fixture":{"role":"current","provider":"claude","efforts":["low"],"admittedEfforts":["low"]}
        }})));
        c.auto_compact = Arc::new(|| pools_gateway::model_catalog::AutoCompact { openai: 272_000, anthropic: 450_000 });
    }).await;
    // Clients that predate the field refuse unknown fields, so a plain request never gets it.
    let plain = f.call("GET", "/v1/agent-pools/models", &[("x-api-key", MACHINE_KEY)], None).await;
    assert_eq!(plain.status, 200);
    assert!(!plain.body.contains("autoCompactWindow"));
    let r = f.call("GET", "/v1/agent-pools/models?autoCompact=1", &[("x-api-key", MACHINE_KEY)], None).await;
    assert_eq!(r.status, 200);
    let catalog: pools_gateway::model_catalog::Catalog = serde_json::from_str(&r.body).unwrap();
    catalog.validate().unwrap();
    let window = |id: &str| catalog.models.iter().find(|m| m.id == id).unwrap().auto_compact_window;
    assert_eq!(window("gpt-fixture"), Some(272_000));
    assert_eq!(window("claude-fixture"), Some(450_000));
}

#[tokio::test]
async fn codex_model_lists_gain_the_pool_auto_compact_limits() {
    let pool: Handler = Arc::new(|s| {
        let codex = s.path.contains("client_version=");
        let body = if codex {
            json!({"models":[
                {"slug":"gpt-6.3-astra","context_window":272000,"auto_compact_token_limit":null},
                {"slug":"claude-opus-5-5","context_window":1000000,"auto_compact_token_limit":null},
                {"slug":"gpt-7-test","auto_compact_token_limit":123456}
            ]})
        } else {
            json!({"object":"list","data":[{"id":"gpt-6.3-astra"}]})
        };
        Response::builder().header("content-type", "application/json").header("set-cookie", "private=1").body(Body::from(body.to_string())).unwrap()
    });
    let f = fixture_with(pool, json_service(), |_| {}).await;
    let r = f.call("GET", "/v1/models?client_version=0.179.0", &[("x-api-key", MACHINE_KEY), ("accept-encoding", "gzip")], None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(!r.headers.contains_key("set-cookie"));
    let list: Value = serde_json::from_str(&r.body).unwrap();
    assert_eq!(list["models"][0]["auto_compact_token_limit"], 272000);
    assert_eq!(list["models"][1]["auto_compact_token_limit"], 400000);
    assert_eq!(list["models"][2]["auto_compact_token_limit"], 123456);
    let seen = f.pool_seen();
    assert_eq!(seen[0].path, "/v1/models?client_version=0.179.0");
    assert!(seen[0].headers.get("accept-encoding").is_none());
    assert_eq!(seen[0].headers.get("x-api-key").and_then(|v| v.to_str().ok()), Some(POOL_KEY));
    // Any other model list passes as it came.
    let other = f.call("GET", "/v1/models", &[("x-api-key", MACHINE_KEY)], None).await;
    assert_eq!(other.status, 200);
    assert_eq!(serde_json::from_str::<Value>(&other.body).unwrap(), json!({"object":"list","data":[{"id":"gpt-6.3-astra"}]}));
    let request = f.events.lock().unwrap().iter().filter(|(k, _)| k == "public-request").count();
    assert_eq!(request, 2);
}

#[tokio::test]
async fn the_pool_visibility_policy_hides_models_from_lists_only() {
    let pool: Handler = Arc::new(|s| {
        let body = if s.path.contains("client_version=") {
            json!({"models":[
                {"slug":"gpt-6.3-astra","visibility":"list"},
                {"slug":"gpt-6-luna","visibility":"list"},
                {"slug":"claude-opus-5-6","visibility":"list"},
                {"slug":"claude-opus-5-5","visibility":"list"},
                {"slug":"gpt-image-2","visibility":"list"}
            ]})
        } else {
            json!({"ok":true})
        };
        Response::builder().header("content-type", "application/json").body(Body::from(body.to_string())).unwrap()
    });
    let f = fixture_with(pool, json_service(), |c| {
        c.model_catalog = Arc::new(|| pools_gateway::model_catalog::Catalog::from_registry(&json!({"models":{
            "gpt-6.3-astra":{"role":"current","provider":"codex","efforts":["high"],"admittedEfforts":["high"]},
            "gpt-6-luna":{"role":"current","provider":"codex","efforts":["low"],"admittedEfforts":["low"]},
            "claude-opus-5-6":{"role":"current","provider":"claude","efforts":["high"],"admittedEfforts":["high"]}
        }})));
        c.visibility = Arc::new(|| pools_gateway::model_catalog::Visibility::families(["gpt-astra", "claude-opus"]));
    }).await;
    // Older clients refuse unknown fields, so only a client that asks learns what is hidden.
    let plain = f.call("GET", "/v1/agent-pools/models?autoCompact=1", &[("x-api-key", MACHINE_KEY)], None).await;
    assert!(!plain.body.contains("hidden"));
    let r = f.call("GET", "/v1/agent-pools/models?autoCompact=1&visibility=1", &[("x-api-key", MACHINE_KEY)], None).await;
    assert_eq!(r.status, 200);
    let catalog: pools_gateway::model_catalog::Catalog = serde_json::from_str(&r.body).unwrap();
    catalog.validate().unwrap();
    assert_eq!(catalog.shown().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["gpt-6.3-astra", "claude-opus-5-6"]);
    assert_eq!(catalog.models.len(), 3);
    // Codex lists the shown current models; the rest stay in its list, hidden.
    let codex = f.call("GET", "/v1/models?client_version=0.179.0", &[("x-api-key", MACHINE_KEY)], None).await;
    assert_eq!(codex.status, 200);
    let list: Value = serde_json::from_str(&codex.body).unwrap();
    let seen: Vec<(&str, &str)> = list["models"].as_array().unwrap().iter().map(|m| (m["slug"].as_str().unwrap(), m["visibility"].as_str().unwrap())).collect();
    assert_eq!(seen, [("gpt-6.3-astra", "list"), ("gpt-6-luna", "hide"), ("claude-opus-5-6", "list"), ("claude-opus-5-5", "hide"), ("gpt-image-2", "hide")]);
    // Hidden models are still served: a request for one goes to the pool as asked.
    let image_body = json!({"model":"gpt-image-2","prompt":"x"}).to_string();
    let image = f.call("POST", "/v1/images/generations", &[("x-api-key", MACHINE_KEY), ("content-type", "application/json")], Some(&image_body)).await;
    assert_eq!(image.status, 200, "{}", image.body);
    let luna_body = json!({"model":"gpt-6-luna","input":"x"}).to_string();
    let luna = f.call("POST", "/v1/responses", &[("x-api-key", MACHINE_KEY), ("content-type", "application/json")], Some(&luna_body)).await;
    assert_eq!(luna.status, 200, "{}", luna.body);
    let paths: Vec<String> = f.pool_seen().iter().map(|s| s.path.clone()).collect();
    assert!(paths.iter().any(|p| p == "/v1/images/generations") && paths.iter().any(|p| p == "/v1/responses"), "{paths:?}");
}

#[tokio::test]
async fn client_releases_are_handed_to_machines_only_and_only_as_the_manifest_names_them() {
    let dir = std::env::temp_dir().join(format!("client-releases-{}", std::process::id()));
    let release = dir.join("client-abc1234");
    std::fs::create_dir_all(&release).unwrap();
    let manifest = "{\"version\":\"client-abc1234\",\n \"builds\":{\"windows-x64\":{\"file\":\"pools-rs.exe\"}}}\n";
    std::fs::write(release.join("client-manifest.json"), manifest).unwrap();
    std::fs::write(release.join("client-manifest.json.sig"), "c2ln\n").unwrap();
    std::fs::write(release.join("pools-rs.exe"), "a build").unwrap();
    std::fs::write(release.join("notes.txt"), "not named").unwrap();
    std::fs::write(dir.join("outside.txt"), "outside").unwrap();
    let approved = Arc::new(Mutex::new(None::<String>));
    let proxy: Handler = Arc::new(|s| {
        let ok = s.headers.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer proxy-fixture-key");
        Response::builder().status(if ok { 200 } else { 401 }).body(Body::from("{}")).unwrap()
    });
    let (d, a) = (dir.clone(), approved.clone());
    let f = fixture_with(proxy, json_service(), move |c| {
        c.machine_hosts = vec!["pool.tailnet.test".into()];
        c.client_releases = Arc::new(move || pools_gateway::client_release::Releases { dir: Some(d.clone()), approved: a.lock().unwrap().clone() });
    })
    .await;
    let key = [("x-api-key", MACHINE_KEY)];
    // Nothing approved yet; a mirrored release can still be asked for by name, to try it first.
    assert_eq!(f.call("GET", "/v1/agent-pools/client", &key, None).await.status, 404);
    let named = f.call("GET", "/v1/agent-pools/client/client-abc1234", &key, None).await;
    assert_eq!(named.status, 200, "{}", named.body);
    *approved.lock().unwrap() = Some("client-abc1234".into());
    let r = f.call("GET", "/v1/agent-pools/client", &key, None).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.headers["cache-control"], "private, no-store");
    // The manifest travels as the exact text that was signed.
    let envelope: Value = serde_json::from_str(&r.body).unwrap();
    assert_eq!(envelope, json!({"schema":"agent-pools-client/v1","version":"client-abc1234","manifest":manifest,"signature":"c2ln"}));
    let file = f.call("GET", "/v1/agent-pools/client/client-abc1234/pools-rs.exe", &key, None).await;
    assert_eq!((file.status, file.body.as_str()), (200, "a build"));
    for path in ["client-zzz", "client-abc1234/notes.txt", "client-abc1234/client-manifest.json.sig", "client-abc1234/..%2Foutside.txt", "..%2F..", "client-abc1234/missing.exe"] {
        let r = f.call("GET", &format!("/v1/agent-pools/client/{path}"), &key, None).await;
        assert_eq!(r.status, 404, "{path}: {}", r.body);
    }
    for path in ["", "/client-abc1234", "/client-abc1234/pools-rs.exe"] {
        let path = format!("/v1/agent-pools/client{path}");
        assert_eq!(f.call("GET", &path, &[], None).await.status, 401, "{path}");
        // A workstation's proxy key reads them on a machine host, as it reads the catalog.
        let tailnet = ("host", "pool.tailnet.test:8330");
        assert_eq!(f.call("GET", &path, &[tailnet, ("authorization", "Bearer proxy-fixture-key")], None).await.status, 200, "{path}");
        assert_eq!(f.call("GET", &path, &[tailnet, ("authorization", "Bearer wrong")], None).await.status, 401, "{path}");
        assert_eq!(f.call("GET", &path, &[("authorization", "Bearer proxy-fixture-key")], None).await.status, 401, "{path}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_machine_host_serves_the_machine_api_only() {
    let f = fixture_with(sse_pool(), json_service(), |c| {
        c.machine_hosts = vec!["pool.tailnet.test".into()];
        c.model_catalog = Arc::new(|| pools_gateway::model_catalog::Catalog::from_registry(&json!({"models":{
            "gpt-fixture":{"role":"current","provider":"codex","efforts":["low"],"admittedEfforts":["low"]}
        }})));
    }).await;
    for host in ["pool.tailnet.test", "pool.tailnet.test:8330", "POOL.tailnet.test:8330"] {
        let r = f.call("GET", "/v1/agent-pools/models", &[("host", host), ("x-api-key", MACHINE_KEY)], None).await;
        assert_eq!(r.status, 200, "{host}");
        assert_eq!(f.call("GET", "/v1/agent-pools/models", &[("host", host)], None).await.status, 401, "{host}");
        // Sign-in, the dashboard and its files stay on the public name.
        for path in ["/", "/login", "/api/summary", "/assets/app.css", "/v1x"] {
            assert_eq!(f.call("GET", path, &[("host", host)], None).await.status, 404, "{host}{path}");
        }
    }
    assert_eq!(f.call("GET", "/v1/agent-pools/models", &[("host", "other.tailnet.test:8330"), ("x-api-key", MACHINE_KEY)], None).await.status, 421);
    assert!(f.service_seen().is_empty());
}

#[tokio::test]
async fn a_proxy_key_reads_the_catalog_on_a_machine_host_only() {
    let proxy: Handler = Arc::new(|s| {
        let ok = s.path == "/v1/models" && s.headers.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer proxy-fixture-key");
        Response::builder().status(if ok { 200 } else { 401 }).body(Body::from("{}")).unwrap()
    });
    let f = fixture_with(proxy, json_service(), |c| {
        c.machine_hosts = vec!["pool.tailnet.test".into()];
        c.model_catalog = Arc::new(|| pools_gateway::model_catalog::Catalog::from_registry(&json!({"models":{
            "gpt-fixture":{"role":"current","provider":"codex","efforts":["low"],"admittedEfforts":["low"]}
        }})));
    }).await;
    let tailnet = ("host", "pool.tailnet.test:8330");
    let r = f.call("GET", "/v1/agent-pools/models", &[tailnet, ("authorization", "Bearer proxy-fixture-key")], None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.headers["cache-control"], "private, no-store");
    assert!(r.body.contains("gpt-fixture"));
    assert_eq!(f.call("GET", "/v1/agent-pools/models", &[tailnet, ("x-api-key", "proxy-fixture-key")], None).await.status, 200);
    // A key the proxy refuses, the public hostname, and every other route still need a machine.
    assert_eq!(f.call("GET", "/v1/agent-pools/models", &[tailnet, ("authorization", "Bearer wrong")], None).await.status, 401);
    assert_eq!(f.call("GET", "/v1/agent-pools/models", &[("authorization", "Bearer proxy-fixture-key")], None).await.status, 401);
    assert_eq!(f.call("POST", "/v1/messages", &[tailnet, ("authorization", "Bearer proxy-fixture-key")], Some("{}")).await.status, 401);
    // A registered machine key never asks the proxy.
    let probes = f.pool_seen().len();
    assert_eq!(f.call("GET", "/v1/agent-pools/models", &[tailnet, ("x-api-key", MACHINE_KEY)], None).await.status, 200);
    assert_eq!(f.pool_seen().len(), probes);
    assert!(f.pool_seen().iter().all(|s| s.path == "/v1/models"));
    assert!(f.service_seen().is_empty());
}

#[test]
fn machine_hosts_must_be_other_lowercase_names() {
    for bad in ["pool.example.test", "Pool.Tailnet.test", "pool.tailnet.test:8330", ""] {
        let mut c = Config::new(HOST, "http://127.0.0.1:1", "http://127.0.0.1:2");
        c.machine_hosts = vec![bad.into()];
        assert!(app(c).is_err(), "{bad}");
    }
}

struct Answer {
    status: u16,
    headers: reqwest::header::HeaderMap,
    body: String,
}

impl Fixture {
    async fn call(&self, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> Answer {
        // One value per name: a case's own `host` replaces the public one.
        let mut map = reqwest::header::HeaderMap::new();
        map.insert("host", HOST.parse().unwrap());
        for (k, v) in headers {
            map.insert(reqwest::header::HeaderName::from_bytes(k.as_bytes()).unwrap(), v.parse().unwrap());
        }
        let mut req = self.http.request(method.parse().unwrap(), format!("http://127.0.0.1:{}{path}", self.port)).headers(map);
        if let Some(b) = body {
            req = req.body(b.to_string());
        }
        let res = req.send().await.unwrap();
        let (status, headers) = (res.status().as_u16(), res.headers().clone());
        Answer { status, headers, body: res.text().await.unwrap_or_default() }
    }

    async fn login(&self) -> String {
        let body = format!("key={MACHINE_KEY}");
        let r = self.call("POST", "/login", &[("origin", ORIGIN), ("content-type", "application/x-www-form-urlencoded")], Some(&body)).await;
        assert_eq!(r.status, 303, "{}", r.body);
        r.headers["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_string()
    }

    fn pool_seen(&self) -> Vec<Seen> {
        self.pool.seen.lock().unwrap().clone()
    }

    fn service_seen(&self) -> Vec<Seen> {
        self.service.seen.lock().unwrap().clone()
    }

    fn events(&self, kind: &str) -> Vec<Value> {
        self.events.lock().unwrap().iter().filter(|(k, _)| k == kind).map(|(_, v)| v.clone()).collect()
    }
}

/// Waits up to a second for `check`.
async fn eventually(mut check: impl FnMut() -> bool) -> bool {
    for _ in 0..100 {
        if check() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

#[tokio::test]
async fn inference_with_a_machine_key_reaches_the_pool_with_the_pool_key_only() {
    let f = fixture().await;
    let r = f
        .call(
            "POST",
            "/v1/messages?beta=true",
            &[
                ("x-api-key", MACHINE_KEY),
                ("content-type", "application/json"),
                ("anthropic-version", "2023-06-01"),
                ("cookie", "ap_session=x"),
                ("cf-connecting-ip", "203.0.113.9"),
                ("x-forwarded-for", "203.0.113.9"),
            ],
            Some(r#"{"model":"m"}"#),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.body, "data: one\n\ndata: two\n\n");
    assert!(!r.headers.contains_key("set-cookie"));
    let got = f.pool_seen().pop().unwrap();
    assert_eq!(got.path, "/v1/messages?beta=true");
    assert_eq!(got.body, r#"{"model":"m"}"#);
    assert_eq!(got.headers["x-api-key"], POOL_KEY);
    assert_eq!(got.headers["anthropic-version"], "2023-06-01");
    for h in ["cookie", "cf-connecting-ip", "x-forwarded-for", "authorization"] {
        assert!(!got.headers.contains_key(h), "{h} reached the pool");
    }
    assert!(
        eventually(|| f
            .events("public-request")
            .iter()
            .any(|e| e["client"] == "work-pc"
                && e["content_type"] == "application/json"
                && e["status"] == 200))
        .await
    );
}

#[tokio::test]
async fn bearer_keys_are_swapped_as_bearer() {
    let f = fixture().await;
    let bearer = format!("Bearer {MACHINE_KEY}");
    let r = f.call("POST", "/v1/responses", &[("authorization", &bearer)], Some("{}")).await;
    assert_eq!(r.status, 200);
    let got = f.pool_seen().pop().unwrap();
    assert_eq!(got.headers["authorization"], format!("Bearer {POOL_KEY}").as_str());
    assert!(!got.headers.contains_key("x-api-key"));
}

/// Codex with its own ChatGPT sign-in sends that in `Authorization` and the machine key, with a
/// scheme, in `x-api-key`. Only the machine key counts; the sign-in never reaches the pool.
#[tokio::test]
async fn a_bearer_prefixed_x_api_key_beside_a_chatgpt_sign_in() {
    let f = fixture().await;
    let prefixed = format!("Bearer {MACHINE_KEY}");
    let r = f
        .call("POST", "/v1/responses", &[("x-api-key", &prefixed), ("authorization", "Bearer chatgpt-access-token")], Some("{}"))
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let got = f.pool_seen().pop().unwrap();
    assert_eq!(got.headers["x-api-key"], POOL_KEY);
    assert!(!got.headers.contains_key("authorization"), "the ChatGPT sign-in reached the pool");
    let lower = format!("bearer {MACHINE_KEY}");
    assert_eq!(f.call("POST", "/v1/responses", &[("x-api-key", &lower)], Some("{}")).await.status, 200);
    for bad in ["Bearer wrong", "Bearer ", "Basic x", "Bearerx"] {
        let r = f.call("POST", "/v1/responses", &[("x-api-key", bad), ("authorization", &prefixed)], Some("{}")).await;
        assert_eq!(r.status, 401, "{bad}");
    }
}

/// Codex's image generation tool calls the images endpoints beside `base_url`, with the same
/// credentials as `/v1/responses`.
#[tokio::test]
async fn image_endpoints_reach_the_pool_with_the_pool_key_only() {
    let f = fixture().await;
    let prefixed = format!("Bearer {MACHINE_KEY}");
    for path in ["/v1/images/generations", "/v1/images/edits"] {
        let headers = [("x-api-key", prefixed.as_str()), ("authorization", "Bearer chatgpt-access-token"), ("content-type", "application/json")];
        let r = f.call("POST", path, &headers, Some(r#"{"prompt":"p"}"#)).await;
        assert_eq!(r.status, 200, "{path} {}", r.body);
        let got = f.pool_seen().pop().unwrap();
        assert_eq!(got.path, path);
        assert_eq!(got.body, r#"{"prompt":"p"}"#);
        assert_eq!(got.headers["x-api-key"], POOL_KEY);
        assert!(!got.headers.contains_key("authorization"), "the ChatGPT sign-in reached the pool");
        assert_eq!(f.call("POST", path, &[("x-api-key", "Bearer wrong")], Some("{}")).await.status, 401);
        assert_eq!(f.call("GET", path, &[("x-api-key", MACHINE_KEY)], None).await.status, 405);
    }
    assert_eq!(f.call("POST", "/v1/images/variations", &[("x-api-key", MACHINE_KEY)], Some("{}")).await.status, 404);
}

#[tokio::test]
async fn bearer_prefixed_x_api_key_is_the_machine_credential() {
    let f = fixture().await;
    let r = f
        .call(
            "POST",
            "/v1/responses",
            &[("x-api-key", &format!("Bearer {MACHINE_KEY}")), ("authorization", "Bearer chatgpt-access-token")],
            Some("{}"),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let got = f.pool_seen().pop().unwrap();
    assert_eq!(got.headers["x-api-key"], POOL_KEY);
    assert!(!got.headers.contains_key("authorization"));
    for value in ["Bearer wrong", "Bearer ", "Basic x", "Bearerx"] {
        assert_eq!(f.call("POST", "/v1/responses", &[("x-api-key", value)], Some("{}")).await.status, 401, "{value}");
    }
}

/// Codex's hosted image tool uses the same machine credentials as Responses. Its ChatGPT sign-in
/// is local to the client and must not be forwarded to the pool's accounts.
#[tokio::test]
async fn image_endpoints_reach_the_pool_without_forwarding_chatgpt_auth() {
    let f = fixture().await;
    for path in ["/v1/images/generations", "/v1/images/edits"] {
        let r = f
            .call(
                "POST",
                path,
                &[("x-api-key", MACHINE_KEY), ("authorization", "Bearer chatgpt-access-token"), ("content-type", "application/json")],
                Some(r#"{"model":"gpt-image-1.5","prompt":"a red dot"}"#),
            )
            .await;
        assert_eq!(r.status, 200, "{path}: {}", r.body);
        let got = f.pool_seen().pop().unwrap();
        assert_eq!(got.path, path);
        assert_eq!(got.headers["x-api-key"], POOL_KEY);
        assert!(!got.headers.contains_key("authorization"));
    }
    assert_eq!(f.call("POST", "/v1/images/variations", &[("x-api-key", MACHINE_KEY)], Some("{}")).await.status, 404);
}

#[tokio::test]
async fn missing_wrong_pool_and_removed_keys_are_refused_before_the_pool() {
    let f = fixture().await;
    for headers in [vec![], vec![("x-api-key", "wrong")], vec![("x-api-key", POOL_KEY)], vec![("authorization", "Bearer wrong")]] {
        let r = f.call("POST", "/v1/messages", &headers, Some("{}")).await;
        assert_eq!(r.status, 401, "{headers:?}");
        let body: Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(body["error"]["type"], "authentication_error", "Anthropic's shape: {}", r.body);
    }
    f.clients.lock().unwrap().clear();
    assert_eq!(f.call("GET", "/v1/models", &[("x-api-key", MACHINE_KEY)], None).await.status, 401);
    assert_eq!(f.pool_seen().len(), 0);
}

#[tokio::test]
async fn a_dashboard_session_cookie_cannot_spend_quota() {
    let f = fixture().await;
    let cookie = f.login().await;
    assert_eq!(f.call("POST", "/v1/messages", &[("cookie", &cookie)], Some("{}")).await.status, 401);
    assert_eq!(f.pool_seen().len(), 0);
}

/// An address or `localhost` gets Agent Pools' 404; another name gets Corten's 421 before routing.
#[tokio::test]
async fn only_the_public_hostname_is_served() {
    let f = fixture().await;
    for (host, status) in [("127.0.0.1:8330", 404), ("localhost", 404), ("evil.test", 421)] {
        let r = f.call("GET", "/v1/models", &[("host", host), ("x-api-key", MACHINE_KEY)], None).await;
        assert_eq!(r.status, status, "{host}: {}", r.body);
    }
    assert_eq!(f.pool_seen().len(), 0);
}

#[tokio::test]
async fn management_unknown_routes_and_wrong_methods_stay_closed() {
    let f = fixture().await;
    let cookie = f.login().await;
    for (path, method) in [
        ("/v0/management/auth-files", "GET"),
        ("/v1/messages", "GET"),
        ("/api/login", "POST"),
        ("/api/callback", "POST"),
        ("/api/shutdown", "POST"),
        ("/v1/models/..%2F..%2Fv0%2Fmanagement", "GET"),
        ("/v1/models/a%20b", "GET"),
    ] {
        let headers = [("x-api-key", MACHINE_KEY), ("cookie", cookie.as_str()), ("origin", ORIGIN), ("content-type", "application/json")];
        let r = f.call(method, path, &headers, (method == "POST").then_some("{}")).await;
        assert!([403, 404, 405].contains(&r.status), "{path} -> {} {}", r.status, r.body);
    }
    assert_eq!(f.pool_seen().len(), 0);
    assert_eq!(f.service_seen().len(), 0);
}

#[tokio::test]
async fn the_dashboard_needs_a_session_and_login_sets_a_strict_cookie() {
    let f = fixture().await;
    let anon = f.call("GET", "/", &[], None).await;
    assert_eq!(anon.status, 303);
    assert_eq!(anon.headers["location"], "/login");
    assert_eq!(f.call("GET", "/api/summary", &[], None).await.status, 401);
    assert_eq!(f.call("GET", "/api/summary", &[("x-api-key", MACHINE_KEY)], None).await.status, 401);
    let page = f.call("GET", "/login", &[], None).await;
    assert_eq!(page.status, 200);
    assert!(page.body.contains(r#"name="key""#), "{}", page.body);
    let form = [("origin", ORIGIN), ("content-type", "application/x-www-form-urlencoded")];
    let bad = f.call("POST", "/login", &form, Some("key=nope")).await;
    assert_eq!(bad.status, 401);
    assert!(bad.body.contains("That key is not registered."), "{}", bad.body);
    let r = f.call("POST", "/login", &form, Some(&format!("key={MACHINE_KEY}"))).await;
    let set = r.headers["set-cookie"].to_str().unwrap().to_string();
    for attr in ["HttpOnly", "Secure", "SameSite=Strict", "Path=/"] {
        assert!(set.contains(attr), "{attr}: {set}");
    }
    let cookie = set.split(';').next().unwrap();
    let s = f.call("GET", "/api/summary", &[("cookie", cookie)], None).await;
    assert_eq!(s.status, 200, "{}", s.body);
    let got = f.service_seen().pop().unwrap();
    assert_eq!(got.headers["host"], f.service.url.trim_start_matches("http://"));
    assert!(!got.headers.contains_key("cookie"));
}

#[tokio::test]
async fn login_and_dashboard_posts_require_the_public_origin() {
    let f = fixture().await;
    let key = format!("key={MACHINE_KEY}");
    let evil = f.call("POST", "/login", &[("origin", "https://evil.test"), ("content-type", "application/x-www-form-urlencoded")], Some(&key)).await;
    assert_eq!(evil.status, 403);
    let cookie = f.login().await;
    let evil = f.call("POST", "/api/refresh", &[("cookie", &cookie), ("origin", "https://evil.test"), ("content-type", "application/json")], Some("{}")).await;
    assert_eq!(evil.status, 403);
    let ok = f.call("POST", "/api/refresh", &[("cookie", &cookie), ("origin", ORIGIN), ("content-type", "application/json")], Some("{}")).await;
    assert_eq!(ok.status, 200, "{}", ok.body);
    assert_eq!(f.service_seen().pop().unwrap().headers["origin"], f.service.url.as_str());
}

/// Agent Pools sends `same-origin`; Corten sends `strict-origin-when-cross-origin`. Either keeps
/// the real `Origin` on the sign-in form's POST, which `no-referrer` would turn into `null`.
#[tokio::test]
async fn gateway_pages_keep_the_origin_header_on_same_site_form_posts() {
    let f = fixture().await;
    let page = f.call("GET", "/login", &[], None).await;
    assert_eq!(page.status, 200);
    let policy = page.headers["referrer-policy"].to_str().unwrap();
    assert!(["same-origin", "strict-origin-when-cross-origin"].contains(&policy), "{policy}");
    assert_eq!(page.headers["cache-control"], "no-store");
}

#[tokio::test]
async fn sessions_end_when_the_machine_is_removed_rekeyed_or_the_cookie_is_forged() {
    let f = fixture().await;
    let cookie = f.login().await;
    let (name, value) = cookie.split_once('=').unwrap();
    let forged = format!("{name}={}.AAAA", value.split('.').next().unwrap());
    assert_eq!(f.call("GET", "/api/status", &[("cookie", &forged)], None).await.status, 401);
    *f.clients.lock().unwrap() = vec![Client { name: "work-pc".into(), key_sha256: sha256("new-key") }];
    assert_eq!(f.call("GET", "/api/status", &[("cookie", &cookie)], None).await.status, 401);
    f.clients.lock().unwrap().clear();
    assert_eq!(f.call("GET", "/api/status", &[("cookie", &cookie)], None).await.status, 401);
}

#[tokio::test]
async fn expired_sessions_are_refused() {
    let f = fixture_with(sse_pool(), json_service(), |c| c.session_days = 1.0).await;
    f.clock.store(1_000_000, Ordering::SeqCst);
    let cookie = f.login().await;
    assert_eq!(f.call("GET", "/api/status", &[("cookie", &cookie)], None).await.status, 200);
    f.clock.fetch_add(86_400_001, Ordering::SeqCst);
    assert_eq!(f.call("GET", "/api/status", &[("cookie", &cookie)], None).await.status, 401);
}

/// Agent Pools reads `CF-Connecting-IP`; the port reads Corten's `ClientIp`, the nearest
/// `X-Forwarded-For` address behind the tunnel on loopback.
#[tokio::test]
async fn repeated_failures_from_one_address_are_throttled() {
    let f = fixture_with(sse_pool(), json_service(), |c| c.max_failures = 3).await;
    let from = |ip| ("x-forwarded-for", ip);
    let body = |a: &Answer| serde_json::from_str::<serde_json::Value>(&a.body).unwrap();
    for _ in 0..3 {
        let a = f.call("GET", "/v1/models", &[("x-api-key", "wrong"), from("198.51.100.7")], None).await;
        assert_eq!(a.status, 401);
        // public-gateway.mjs's words, from the Caller's refusal (corten#177).
        assert_eq!(body(&a), json!({ "type": "error", "error": { "type": "authentication_error", "message": "Invalid API key" } }));
    }
    let locked = f.call("GET", "/v1/models", &[("x-api-key", MACHINE_KEY), from("198.51.100.7")], None).await;
    assert_eq!(locked.status, 429, "the right key is not even looked at");
    assert_eq!(body(&locked), json!({ "type": "error", "error": { "type": "rate_limit_error", "message": "Too many failed attempts; try again later" } }));
    // Agent Pools sends no Retry-After; the port says when the 15-minute window ends.
    let wait: u64 = locked.headers["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((1..=900).contains(&wait), "{wait}");
    assert_eq!(locked.headers["cache-control"], "private, no-store");
    assert_eq!(
        f.call(
            "GET",
            "/v1/models",
            &[("x-api-key", MACHINE_KEY), from("198.51.100.8")],
            None
        )
        .await
        .status,
        200
    );
    assert_eq!(f.events("public-auth-rejected").len(), 1);
}

/// A cookie Agent Pools signed is valid here with the same secret (the token is the same bytes).
#[test]
fn a_session_token_is_agent_pools_bytes() {
    let client = Client { name: "work-pc".into(), key_sha256: sha256(MACHINE_KEY) };
    // The token the retired JavaScript's sessionToken made for these inputs.
    let want = "eyJuIjoid29yay1wYyIsImsiOiJjNmRmZDY3MzVmN2NiNGJkIiwiZSI6MTc5MzAwMDAwMDAwMH0.9dvjhSjqpppB3ZgLNGMd-AZi3YZN9J_Maf6A4sjE8zY";
    assert_eq!(pools_gateway::session_token(&"s".repeat(40), &client, 1_793_000_000_000.0), want);
}

/// corten#117: when the client leaves a relayed stream, the upstream request is dropped.
#[tokio::test]
async fn a_client_that_leaves_a_stream_ends_the_upstream_request() {
    let ended = Arc::new(AtomicBool::new(false));
    let e = ended.clone();
    let slow: Handler = Arc::new(move |_| {
        struct Flag(Arc<AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let flag = Flag(e.clone());
        let pieces = futures_util::stream::unfold((0u32, flag), |(i, flag)| async move {
            if i > 0 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Some((Ok::<_, std::io::Error>(format!("data: {i}\n\n")), (i + 1, flag)))
        });
        Response::builder().header("content-type", "text/event-stream").body(Body::from_stream(pieces)).unwrap()
    });
    let f = fixture_with(slow, json_service(), |_| {}).await;
    let res = f
        .http
        .post(format!("http://127.0.0.1:{}/v1/messages", f.port))
        .header("host", HOST)
        .header("x-api-key", MACHINE_KEY)
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let mut stream = res.bytes_stream();
    use futures_util::StreamExt;
    let first = tokio::time::timeout(Duration::from_secs(2), stream.next()).await.expect("a first piece").unwrap().unwrap();
    assert!(first.starts_with(b"data: 0"), "{first:?}");
    assert!(!ended.load(Ordering::SeqCst), "the upstream is still sending");
    drop(stream);
    let gone = {
        let mut ok = false;
        for _ in 0..50 {
            if ended.load(Ordering::SeqCst) {
                ok = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        ok
    };
    assert!(gone, "the upstream kept streaming 2.5 s after the client left");
    // No public-request event: the answer was not read to its end.
    assert!(f.events("public-request").is_empty());
}

/// A model can think for minutes between events. No write fails in that time, so the client's
/// leaving is all that can end the upstream request.
#[tokio::test]
async fn a_client_that_leaves_a_quiet_stream_ends_the_upstream_request() {
    use futures_util::StreamExt;
    struct Ended(Arc<tokio::sync::Notify>);
    impl Drop for Ended {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }
    let ended = Arc::new(tokio::sync::Notify::new());
    let e = ended.clone();
    let quiet: Handler = Arc::new(move |_| {
        let pieces =
            futures_util::stream::unfold((true, Ended(e.clone())), |(first, ended)| async move {
                if !first {
                    std::future::pending::<()>().await;
                }
                Some((Ok::<_, std::io::Error>("data: 0\n\n"), (false, ended)))
            });
        // The stub ends its own answer when the gateway leaves it.
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from_stream(pieces).ends_with_client())
            .unwrap()
    });
    let f = fixture_with(quiet, json_service(), |_| {}).await;
    let url = format!("http://127.0.0.1:{}/v1/messages", f.port);
    let res = f
        .http
        .post(url)
        .header("host", HOST)
        .header("x-api-key", MACHINE_KEY)
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let mut stream = res.bytes_stream();
    let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("a first piece")
        .unwrap()
        .unwrap();
    assert_eq!(&first[..], b"data: 0\n\n");
    assert!(
        tokio::time::timeout(Duration::from_millis(300), ended.notified())
            .await
            .is_err(),
        "the client is still reading"
    );
    drop(stream);
    tokio::time::timeout(Duration::from_secs(3), ended.notified())
        .await
        .expect("the upstream request outlived its client");
    assert!(f.events("public-request").is_empty());
}

/// What Corten answers itself under the gateway (corten#117 point 2): recorded for the issue.
#[tokio::test]
async fn failures_corten_answers_itself() {
    let f = fixture().await;
    let cookie = f.login().await;
    let cases = [
        ("GET", "/v1/messages", vec![("x-api-key", MACHINE_KEY)], None),
        ("GET", "/v1/nope", vec![("x-api-key", MACHINE_KEY)], None),
        ("POST", "/api/shutdown", vec![("cookie", cookie.as_str()), ("origin", ORIGIN), ("content-type", "application/json")], Some("{}")),
        ("POST", "/v1/messages", vec![("x-api-key", MACHINE_KEY), ("origin", "https://evil.test")], Some("{}")),
        ("GET", "/nope", vec![], None),
    ];
    // Under /v1 (corten#163, Api::errors): the gateway's own shape, with Corten's statuses.
    let shaped = |status: u16, kind: &str| (status, Some(kind.to_string()));
    let want = [
        shaped(405, "invalid_request_error"),
        shaped(404, "not_found_error"),
        (404, None),
        shaped(403, "permission_error"),
        (404, None),
    ];
    for ((method, path, headers, body), (status, kind)) in cases.into_iter().zip(want) {
        let r = f.call(method, path, &headers, body).await;
        assert_eq!(r.status, status, "{method} {path}: {}", r.body);
        if let Some(kind) = kind {
            let v: serde_json::Value = serde_json::from_str(&r.body).unwrap_or_else(|_| panic!("{method} {path}: {}", r.body));
            assert_eq!(v["type"], "error", "{method} {path}: {}", r.body);
            assert_eq!(v["error"]["type"], kind.as_str(), "{method} {path}: {}", r.body);
            assert!(v["error"]["message"].as_str().is_some_and(|m| !m.is_empty()), "{method} {path}: {}", r.body);
        }
    }
}

/// A relayed page keeps its own Content-Security-Policy (corten#164, fixed by corten#172).
#[tokio::test]
async fn a_relayed_page_and_its_csp() {
    let page: Handler = Arc::new(|_| {
        Response::builder()
            .header("content-type", "text/html; charset=utf-8")
            .header("content-security-policy", "default-src 'self'; script-src 'nonce-upstream'")
            .body(Body::from("<!doctype html><script nonce=upstream>1</script>"))
            .unwrap()
    });
    let f = fixture_with(sse_pool(), page, |_| {}).await;
    let cookie = f.login().await;
    let r = f.call("GET", "/", &[("cookie", &cookie)], None).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let csp: Vec<_> = r.headers.get_all("content-security-policy").iter().map(|v| v.to_str().unwrap().to_string()).collect();
    // corten#172: the upstream's own policy, in place of the app's, so the page's scripts run.
    // Beside it, the gateway's own word on who may frame the page.
    assert_eq!(
        csp,
        [
            "default-src 'self'; script-src 'nonce-upstream'",
            "frame-ancestors 'none'"
        ]
    );
    // The app's other security headers still apply.
    assert_eq!(r.headers.get("x-content-type-options").map(|v| v.to_str().unwrap()), Some("nosniff"));
}

/// The live service's own dashboard through the gateway, when `AP_GATEWAY_LIVE` names the
/// service (`http://127.0.0.1:8318`): GETs only (`/` and `/api/status`), never a write. The page
/// arrives with its bytes and its own Content-Security-Policy, so its scripts run as they do on
/// the service itself.
#[tokio::test]
async fn the_live_dashboard_through_the_gateway_when_asked() {
    let Ok(service) = std::env::var("AP_GATEWAY_LIVE") else {
        eprintln!("AP_GATEWAY_LIVE not set; skipped");
        return;
    };
    let pool = upstream(sse_pool()).await;
    let mut config = Config::new(HOST, &pool.url, &service);
    config.clients = Arc::new(|| vec![Client { name: "work-pc".into(), key_sha256: sha256(MACHINE_KEY) }]);
    config.session_secret = Arc::new(|| Ok("s".repeat(40)));
    let app = app(config).expect("a valid config");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { corten::serve_on(vec![listener], app).await.unwrap() });
    let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).no_proxy().build().unwrap();
    let ask = |path: &str, cookie: Option<&str>| {
        let mut h = reqwest::header::HeaderMap::new();
        h.insert("host", HOST.parse().unwrap());
        if let Some(c) = cookie {
            h.insert("cookie", c.parse().unwrap());
        }
        http.get(format!("http://127.0.0.1:{port}{path}")).headers(h)
    };
    let login = http
        .post(format!("http://127.0.0.1:{port}/login"))
        .header("host", HOST)
        .header("origin", ORIGIN)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("key={MACHINE_KEY}"))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 303);
    let cookie = login.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_string();

    let page = ask("/", Some(&cookie)).send().await.unwrap();
    assert_eq!(page.status(), 200);
    let csp: Vec<String> = page.headers().get_all("content-security-policy").iter().map(|v| v.to_str().unwrap().to_string()).collect();
    let body = page.text().await.unwrap();
    // The page is drawn per request (relative times, sizes from data), so its policy is not the
    // same bytes twice; it is the service's own, allowing the page's style block by its hash and
    // no style attribute. The gateway adds only who may frame the page.
    assert!(
        csp[1..].iter().all(|c| c == "frame-ancestors 'none'"),
        "{csp:?}"
    );
    let direct_csp = csp[0].clone();
    assert!(!direct_csp.contains("style-src-attr"), "{direct_csp}");
    if let Some(style) = body.split("<style>").nth(1).and_then(|s| s.split("</style>").next()) {
        use base64::Engine;
        use sha2::Digest;
        let hash = base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(style.as_bytes()));
        assert!(direct_csp.contains(&format!("'sha256-{hash}'")), "the page's style block is allowed by its hash: {direct_csp}");
    }
    // The other tabs and the page's stylesheets come the same way (reads only).
    for path in ["/accounts", "/usage", "/policy"] {
        assert_eq!(ask(path, Some(&cookie)).send().await.unwrap().status(), 200, "{path}");
    }
    let sheets: Vec<&str> = body.split("href=\"").skip(1).filter_map(|s| s.split('"').next()).filter(|h| h.starts_with("/assets/") && h.ends_with(".css")).collect();
    assert!(!sheets.is_empty(), "the page links its stylesheets");
    for sheet in &sheets {
        let r = ask(sheet, Some(&cookie)).send().await.unwrap();
        assert_eq!(r.status(), 200, "{sheet}");
        assert!(r.headers()["content-type"].to_str().unwrap().starts_with("text/css"), "{sheet}");
        assert_eq!(ask(sheet, None).send().await.unwrap().status(), 404, "{sheet} needs a session");
    }
    let status = ask("/api/status", Some(&cookie)).send().await.unwrap();
    assert_eq!(status.status(), 200);
    let doc: Value = serde_json::from_str(&status.text().await.unwrap()).unwrap();
    assert!(doc["accounts"].as_array().is_some_and(|a| !a.is_empty()));
    println!("live dashboard through the gateway: {} bytes, CSP {direct_csp:?}, {} accounts in /api/status", body.len(), doc["accounts"].as_array().unwrap().len());
}

/// The dashboard's other pages, its live updates and its files reach the service for a session
/// only; without one a page goes to the sign-in form and a file the gateway lacks is a 404. The
/// gateway's own files (the sign-in page's stylesheet) never need one, and the service's other
/// pages (summary, parity) stay closed.
#[tokio::test]
async fn the_dashboard_pages_live_updates_and_files_need_a_session() {
    let f = fixture().await;
    for path in ["/accounts", "/usage", "/policy", "/signin", "/resets", "/live?tab=overview"] {
        let r = f.call("GET", path, &[], None).await;
        assert_eq!((r.status, r.headers.get("location").map(|v| v.to_str().unwrap().to_string())), (303, Some("/login".into())), "{path}");
    }
    assert_eq!(f.call("GET", "/assets/0123456789ab/base.css", &[], None).await.status, 404);
    let login = f.call("GET", "/login", &[], None).await;
    let own = login.body.split("href=\"").nth(1).and_then(|s| s.split('"').next()).unwrap().to_string();
    assert!(own.starts_with("/assets/") && own.ends_with(".css"), "{own}");
    assert_eq!(f.call("GET", &own, &[], None).await.status, 200, "the sign-in page's own stylesheet, without a session");
    assert_eq!(f.service_seen().len(), 0, "nothing reached the service without a session");

    let cookie = f.login().await;
    let page = f.call("GET", "/accounts?filter=credits&open=a", &[("cookie", &cookie), ("corten", "nav"), ("x-api-key", MACHINE_KEY)], None).await;
    assert_eq!(page.status, 200, "{}", page.body);
    let got = f.service_seen().pop().unwrap();
    assert_eq!(got.path, "/accounts?filter=credits&open=a");
    assert_eq!(got.headers["corten"], "nav", "Corten's runtime asks for a part of the page");
    for gone in ["cookie", "x-api-key", "origin"] {
        assert!(!got.headers.contains_key(gone), "{gone} reached the service");
    }
    for path in ["/usage", "/policy", "/signin?provider=claude", "/live?tab=accounts&filter=credits"] {
        assert_eq!(f.call("GET", path, &[("cookie", &cookie)], None).await.status, 200, "{path}");
        assert_eq!(f.service_seen().pop().unwrap().path, path);
    }
    let file = f.call("GET", "/assets/0123456789ab/base.css", &[("cookie", &cookie)], None).await;
    assert_eq!(file.status, 200);
    assert_eq!(f.service_seen().pop().unwrap().path, "/assets/0123456789ab/base.css");
    let before = f.service_seen().len();
    assert_eq!(f.call("GET", &own, &[("cookie", &cookie)], None).await.status, 200);
    assert_eq!(f.service_seen().len(), before, "the gateway's own file is its own");
    for path in ["/summary", "/parity", "/api/parity"] {
        assert!([404, 405].contains(&f.call("GET", path, &[("cookie", &cookie)], None).await.status), "{path}");
    }
    assert_eq!(f.service_seen().len(), before, "the service's other pages stay closed");
}

/// The dashboard's forms (Refresh and the sign-in steps) need a session, the public origin and a
/// form body; the service gets them from its own origin, without the cookie.
#[tokio::test]
async fn the_dashboard_forms_need_a_session_the_public_origin_and_a_form() {
    let f = fixture().await;
    let form = ("content-type", "application/x-www-form-urlencoded");
    let anon = f.call("POST", "/refresh", &[("origin", ORIGIN), form], Some("open=")).await;
    assert_eq!((anon.status, anon.headers.get("location").map(|v| v.to_str().unwrap().to_string())), (303, Some("/login".into())));
    let cookie = f.login().await;
    let evil = f.call("POST", "/refresh", &[("cookie", &cookie), ("origin", "https://evil.test"), form], Some("open=")).await;
    assert_eq!(evil.status, 403);
    let none = f.call("POST", "/refresh", &[("cookie", &cookie), form], Some("open=")).await;
    assert_eq!(none.status, 403, "no Origin is not the public origin");
    let json = f.call("POST", "/refresh", &[("cookie", &cookie), ("origin", ORIGIN), ("content-type", "application/json")], Some("{}")).await;
    assert_eq!(json.status, 415);
    assert_eq!(f.service_seen().len(), 0);

    for (path, body) in [("/refresh", "open="), ("/signin", "provider=codex"), ("/signin/finish", "provider=codex&link=http%3A%2F%2Flocalhost%3A1455%2Fcallback%3Fcode%3Dx"), ("/signin/cancel", ""), ("/resets", "provider=codex&at=2026-12-26T16%3A00&zone=pacific&note="), ("/resets/remove", "id=x"), ("/promotions", "provider=claude&from=2026-12-21T11%3A00&until=2027-01-03T16%3A00&zone=pacific&factor=2&note="), ("/promotions/remove", "id=x")] {
        let r = f.call("POST", path, &[("cookie", &cookie), ("origin", ORIGIN), ("corten", "action"), form], Some(body)).await;
        assert_eq!(r.status, 200, "{path}: {}", r.body);
        let got = f.service_seen().pop().unwrap();
        assert_eq!((got.path.as_str(), got.body.as_str()), (path, body));
        assert_eq!(got.headers["origin"], f.service.url.as_str(), "a write from the service's own origin");
        assert_eq!(got.headers["host"], f.service.url.trim_start_matches("http://"));
        assert_eq!(got.headers["content-type"], "application/x-www-form-urlencoded");
        assert_eq!(got.headers["corten"], "action");
        assert!(!got.headers.contains_key("cookie"));
    }
    let refreshes = f.call("POST", "/api/shutdown", &[("cookie", &cookie), ("origin", ORIGIN), form], Some("")).await;
    assert!([404, 405].contains(&refreshes.status), "{}", refreshes.status);
}

/// A form's answer is the service's own: its redirect reaches the browser, which then asks for
/// the page itself, rather than the gateway following it and leaving the browser at the form.
#[tokio::test]
async fn a_forms_redirect_reaches_the_browser() {
    let service: Handler = Arc::new(|s| {
        if s.path == "/refresh" {
            Response::builder().status(303).header("location", "/accounts?open=a#acct-a").body(Body::empty()).unwrap()
        } else {
            Response::builder().header("content-type", "text/html").body(Body::from("page")).unwrap()
        }
    });
    let f = fixture_with(sse_pool(), service, |_| {}).await;
    let cookie = f.login().await;
    let r = f.call("POST", "/refresh", &[("cookie", &cookie), ("origin", ORIGIN), ("content-type", "application/x-www-form-urlencoded")], Some("open=a")).await;
    assert_eq!((r.status, r.headers["location"].to_str().unwrap()), (303, "/accounts?open=a#acct-a"));
    assert_eq!(f.service_seen().iter().map(|s| s.path.as_str()).collect::<Vec<_>>(), ["/refresh"], "the gateway did not follow it");
}


// ---- The bridge: requests between two registered machines.

const LAPTOP_KEY: &str = "ap-laptop-fixture-key";
const BRIDGE: &str = "/v1/agent-pools/bridge";

/// `work-pc` (the fixture's machine) and `Laptop`, with a short limit on answers.
async fn two_machines() -> Arc<Fixture> {
    let f = fixture_with(sse_pool(), json_service(), |c| c.bridge_timeout = Duration::from_millis(1500)).await;
    f.clients.lock().unwrap().push(Client { name: "Laptop".into(), key_sha256: sha256(LAPTOP_KEY) });
    Arc::new(f)
}

impl Fixture {
    async fn bridge(&self, key: &str, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let r = self.call(method, &format!("{BRIDGE}{path}"), &[("x-api-key", key)], body.map(|b| b.to_string()).as_deref()).await;
        (r.status, serde_json::from_str(&r.body).unwrap_or(Value::Null))
    }

    /// Opens an inbox call and waits until the gateway counts the machine as online for `other`.
    async fn listen(self: &Arc<Self>, key: &'static str, accept: &'static str, other: &str) -> tokio::task::JoinHandle<(u16, Value)> {
        let f = self.clone();
        let inbox = tokio::spawn(async move { f.bridge(key, "GET", &format!("/inbox?accept={accept}&wait=5"), None).await });
        for _ in 0..100 {
            if self.bridge(other, "GET", "", None).await.1["online"] != json!([]) {
                return inbox;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the machine never came online");
    }
}

#[tokio::test]
async fn a_request_reaches_the_other_machine_and_its_answer_comes_back() {
    let f = two_machines().await;
    let inbox = f.listen(LAPTOP_KEY, "WORK-PC", MACHINE_KEY).await;
    assert_eq!(f.bridge(MACHINE_KEY, "GET", "", None).await, (200, json!({ "machine": "work-pc", "online": ["Laptop"] })));

    let asking = { let f = f.clone(); tokio::spawn(async move { f.bridge(MACHINE_KEY, "POST", "/requests", Some(json!({ "to": "laptop", "request": { "secret": "text" }, "from": "someone-else" }))).await }) };
    let (status, received) = inbox.await.unwrap();
    // The sender's name is the one its key is registered under, whatever the request says.
    assert_eq!((status, &received["from"], &received["request"]), (200, &json!("work-pc"), &json!({ "secret": "text" })));
    let id = received["id"].as_str().unwrap();

    // Only the machine it was sent to can answer, and only once.
    assert_eq!(f.bridge(MACHINE_KEY, "POST", &format!("/inbox/{id}"), Some(json!("forged"))).await.0, 404);
    assert_eq!(f.bridge(LAPTOP_KEY, "POST", &format!("/inbox/{id}"), Some(json!({ "ok": 1 }))).await.0, 204);
    assert_eq!(asking.await.unwrap(), (200, json!({ "answer": { "ok": 1 } })));
    assert_eq!(f.bridge(LAPTOP_KEY, "POST", &format!("/inbox/{id}"), Some(json!({ "ok": 2 }))).await.0, 404);

    let events = f.events("bridge-request");
    assert_eq!((&events[0]["from"], &events[0]["to"], &events[0]["status"]), (&json!("work-pc"), &json!("laptop"), &json!(200)));
    assert!(!format!("{:?}", f.events.lock().unwrap()).contains("text"), "a request's content is never logged");
    assert!(f.pool_seen().is_empty() && f.service_seen().is_empty());
}

#[tokio::test]
async fn a_machine_is_reached_only_while_it_listens_and_only_by_those_it_accepts() {
    let f = two_machines().await;
    let ask = || f.bridge(MACHINE_KEY, "POST", "/requests", Some(json!({ "to": "Laptop", "request": {} })));
    assert_eq!(ask().await.0, 404);
    assert_eq!(f.bridge(LAPTOP_KEY, "GET", "/inbox?accept=another-pc&wait=0", None).await.0, 204);
    let (status, body) = ask().await;
    assert_eq!(status, 404);
    // Not told apart from a machine that is off.
    assert!(body["error"]["message"].as_str().unwrap().contains("not online, or does not accept"));
    assert_eq!(f.bridge(MACHINE_KEY, "GET", "", None).await.1["online"], json!([]));
    for (method, path) in [("GET", ""), ("GET", "/inbox"), ("POST", "/requests"), ("POST", "/inbox/1")] {
        assert_eq!(f.call(method, &format!("{BRIDGE}{path}"), &[], (method == "POST").then_some("{}")).await.status, 401, "{path}");
    }
}

#[tokio::test]
async fn a_machine_can_accept_every_registered_machine() {
    let f = two_machines().await;
    let inbox = f.listen(LAPTOP_KEY, "*", MACHINE_KEY).await;
    // Not itself: an agent there would take it for another machine.
    assert_eq!(f.bridge(LAPTOP_KEY, "GET", "", None).await, (200, json!({ "machine": "Laptop", "online": [] })));
    let asking = { let f = f.clone(); tokio::spawn(async move { f.bridge(MACHINE_KEY, "POST", "/requests", Some(json!({ "to": "Laptop", "request": {} }))).await }) };
    let (_, received) = inbox.await.unwrap();
    assert_eq!(received["from"], "work-pc");
    assert_eq!(f.bridge(LAPTOP_KEY, "POST", &format!("/inbox/{}", received["id"].as_str().unwrap()), Some(json!({ "ok": 1 }))).await.0, 204);
    assert_eq!(asking.await.unwrap().0, 200);
    // The pool still has to know the machine.
    assert_eq!(f.bridge("ap-unknown-key", "GET", "", None).await.0, 401);
}

#[tokio::test]
async fn a_request_nobody_took_is_withdrawn_when_its_caller_gives_up() {
    let f = two_machines().await;
    assert_eq!(f.bridge(LAPTOP_KEY, "GET", "/inbox?accept=work-pc&wait=0", None).await.0, 204);
    // Between two inbox calls the machine still counts as online, so the request waits for it.
    assert_eq!(f.bridge(MACHINE_KEY, "POST", "/requests", Some(json!({ "to": "Laptop", "request": {} }))).await.0, 504);
    assert_eq!(f.bridge(LAPTOP_KEY, "GET", "/inbox?accept=work-pc&wait=0", None).await.0, 204);
    assert_eq!(f.bridge(MACHINE_KEY, "POST", "/requests", Some(json!({ "to": "Laptop" }))).await.0, 400);
}

#[tokio::test]
async fn requests_that_arrive_together_are_each_answered() {
    let f = two_machines().await;
    assert_eq!(f.bridge(LAPTOP_KEY, "GET", "/inbox?accept=work-pc&wait=0", None).await.0, 204);
    let asking: Vec<_> = (0..5).map(|n| { let f = f.clone(); tokio::spawn(async move { f.bridge(MACHINE_KEY, "POST", "/requests", Some(json!({ "to": "Laptop", "request": n }))).await }) }).collect();
    for _ in 0..5 {
        let (status, r) = f.bridge(LAPTOP_KEY, "GET", "/inbox?accept=work-pc&wait=1", None).await;
        assert_eq!(status, 200);
        assert_eq!(f.bridge(LAPTOP_KEY, "POST", &format!("/inbox/{}", r["id"].as_str().unwrap()), Some(r["request"].clone())).await.0, 204);
    }
    for (n, a) in asking.into_iter().enumerate() {
        assert_eq!(a.await.unwrap(), (200, json!({ "answer": n })));
    }
}

#[tokio::test]
async fn alerts_go_only_to_the_machines_that_show_them_and_only_the_new_ones() {
    const ALERTS: &str = "/v1/agent-pools/alerts";
    let file = std::env::temp_dir().join(format!("gateway-alerts-{}.jsonl", uuid::Uuid::new_v4().simple()));
    let log = file.clone();
    let f = fixture_with(sse_pool(), json_service(), |c| {
        c.alerts = Arc::new(move || pools_gateway::alerts::Alerts { file: Some(log.clone()), machines: vec!["Work-PC".into()] });
    })
    .await;
    f.clients.lock().unwrap().push(Client { name: "Laptop".into(), key_sha256: sha256(LAPTOP_KEY) });
    let get = |key: &'static str, query: &'static str| {
        let f = &f;
        async move {
            let r = f.call("GET", &format!("{ALERTS}{query}"), &[("x-api-key", key)], None).await;
            (r.status, serde_json::from_str::<Value>(&r.body).unwrap_or(Value::Null))
        }
    };
    assert_eq!(get(MACHINE_KEY, "").await, (200, json!({ "latest": "", "alerts": [] })), "no alert was ever raised");

    let at = |n: usize| format!("2026-01-01T00:00:{n:02}.000Z");
    // A line a write was cut off in, then more alerts than one answer has.
    let lines: String = (0..12).map(|n| format!("{}\n", json!({ "at": at(n), "type": "toast", "title": format!("t{n}"), "body": "a@example.test" }))).collect();
    std::fs::write(&file, format!("{{\"at\":\"2026\n{lines}")).unwrap();
    assert_eq!(get(MACHINE_KEY, "").await, (200, json!({ "latest": at(11), "alerts": [] })), "a machine starts with the alerts to come");
    let (_, after) = get(MACHINE_KEY, "?after=2026-01-01T00:00:10.000Z").await;
    assert_eq!(after, json!({ "latest": at(11), "alerts": [{ "at": at(11), "title": "t11", "body": "a@example.test" }] }));
    let (_, all) = get(MACHINE_KEY, "?after=").await;
    assert_eq!((all["alerts"].as_array().unwrap().len(), &all["alerts"][0]["title"]), (pools_gateway::alerts::MOST, &json!("t2")), "the newest ones");

    let (status, body) = get(LAPTOP_KEY, "?after=").await;
    assert_eq!(status, 404);
    assert!(!body.to_string().contains("example.test"));
    assert_eq!(f.call("GET", ALERTS, &[], None).await.status, 401);
    std::fs::remove_file(file).unwrap();
}

#[tokio::test]
async fn shared_instructions_go_only_to_the_machines_named_for_them() {
    const INSTRUCTIONS: &str = "/v1/agent-pools/instructions";
    let file = std::env::temp_dir().join(format!("gateway-instructions-{}.json", uuid::Uuid::new_v4().simple()));
    let recorded = file.clone();
    let f = fixture_with(sse_pool(), json_service(), |c| {
        c.instructions = Arc::new(move || pools_gateway::instructions::Instructions { file: Some(recorded.clone()), machines: vec!["Work-PC".into()] });
    })
    .await;
    f.clients.lock().unwrap().push(Client { name: "Laptop".into(), key_sha256: sha256(LAPTOP_KEY) });
    assert_eq!(f.call("GET", INSTRUCTIONS, &[("x-api-key", MACHINE_KEY)], None).await.status, 404, "none recorded");
    std::fs::write(&file, json!({ "revision": 1, "files": { "AGENTS.md": "the owner's rules" } }).to_string()).unwrap();
    let named = f.call("GET", INSTRUCTIONS, &[("x-api-key", MACHINE_KEY)], None).await;
    assert_eq!((named.status, serde_json::from_str::<Value>(&named.body).unwrap()["files"]["AGENTS.md"].clone()), (200, json!("the owner's rules")));
    let other = f.call("GET", INSTRUCTIONS, &[("x-api-key", LAPTOP_KEY)], None).await;
    assert!(other.status == 404 && !other.body.contains("rules"), "{}", other.body);
    assert_eq!(f.call("GET", INSTRUCTIONS, &[], None).await.status, 401);
    std::fs::write(&file, "{").unwrap();
    assert_eq!(f.call("GET", INSTRUCTIONS, &[("x-api-key", MACHINE_KEY)], None).await.status, 500);
    std::fs::remove_file(file).unwrap();
}

#[tokio::test]
async fn a_machine_key_reads_the_dashboards_data_and_nothing_else_of_it() {
    let f = fixture().await;
    let key = [("x-api-key", MACHINE_KEY)];
    for name in pools_gateway::DASHBOARD_DATA {
        let r = f.call("GET", &format!("/v1/agent-pools/dashboard/{name}"), &key, None).await;
        assert_eq!((r.status, serde_json::from_str::<Value>(&r.body).unwrap()), (200, json!({ "path": format!("/api/{name}") })));
    }
    let seen = f.service_seen();
    assert_eq!(seen.len(), pools_gateway::DASHBOARD_DATA.len());
    assert!(seen.iter().all(|s| !s.headers.contains_key("x-api-key") && !s.headers.contains_key("authorization")), "the key stays here");
    for name in ["health", "refresh", "known-resets", "work%2F..", "Work"] {
        assert_eq!(f.call("GET", &format!("/v1/agent-pools/dashboard/{name}"), &key, None).await.status, 404, "{name}");
    }
    assert_eq!(f.call("POST", "/v1/agent-pools/dashboard/work", &key, Some("{}")).await.status, 405);
    assert_eq!(f.call("GET", "/v1/agent-pools/dashboard/work", &[], None).await.status, 401);
    let cookie = f.login().await;
    assert_eq!(f.call("GET", "/v1/agent-pools/dashboard/work", &[("cookie", &cookie)], None).await.status, 401);
    assert_eq!(f.service_seen().len(), seen.len());
}
