//! The app over HTTP, on fixture credentials. Nothing is sent to a provider.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use corten::http::{header, HeaderMap, HeaderName, Method, StatusCode};
use corten::testing::{Address, Client};
use corten::App;
use pool_proxy::account_runtime::{Failure, RouteQuery, RuntimeError};
use pool_proxy::compaction::{CallerScope, Checkpoint, Keyring};
use pool_proxy::host::{Host, HostConfig, TokioClock};
use pool_proxy::service::{
    Clock, Transport, TransportError, UpstreamBody, UpstreamRequest, UpstreamResponse,
};
use serde_json::{json, Value};

use crate::app::{app, url, v0, v1, AppConfig};

const CLIENT: &str = "fixture-client-key";
const KEY: &str = "fixture-management-key";
const SECRET: &str = "fixture-secret-value";
const OPUS: &str = "claude-opus-5-5";
const LOCAL: [u8; 4] = [127, 0, 0, 1];

/// Keeps each request's URL and body size and refuses it as malformed, which ends the call at once.
#[derive(Clone, Default)]
struct Refusing(Arc<Mutex<Vec<String>>>, Arc<Mutex<Vec<usize>>>);

struct Refusal(Option<Vec<u8>>);

impl Transport for Refusing {
    type Body = Refusal;

    async fn send(
        &self,
        request: UpstreamRequest,
    ) -> Result<UpstreamResponse<Refusal>, TransportError> {
        self.1.lock().unwrap().push(request.body.len());
        self.0.lock().unwrap().push(request.url);
        let body = json!({"error": {"type": "invalid_request_error", "message": "refused by the fixture"}});
        let body = Refusal(Some(body.to_string().into_bytes()));
        Ok(UpstreamResponse {
            status: StatusCode::BAD_REQUEST,
            headers: HeaderMap::new(),
            body,
        })
    }
}

impl UpstreamBody for Refusal {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        Ok(self.0.take())
    }
}

#[derive(Clone, Default)]
struct ImageTransport(Arc<Mutex<Vec<UpstreamRequest>>>);

struct ImageBody(Option<Vec<u8>>);

impl Transport for ImageTransport {
    type Body = ImageBody;

    async fn send(
        &self,
        request: UpstreamRequest,
    ) -> Result<UpstreamResponse<ImageBody>, TransportError> {
        self.0.lock().unwrap().push(request);
        Ok(UpstreamResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: ImageBody(Some(
                br#"{"created":1,"data":[{"b64_json":"AA=="}]}"#.to_vec(),
            )),
        })
    }
}

impl UpstreamBody for ImageBody {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        Ok(self.0.take())
    }
}

struct Pool {
    dir: PathBuf,
    host: Host<Refusing>,
    sent: Refusing,
}

impl Drop for Pool {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Pool {
    fn new() -> Pool {
        Pool::with_templates(None)
    }

    fn with_templates(templates: Option<Value>) -> Pool {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "pool-proxy-app-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(dir.join("auth")).unwrap();
        let write =
            |name: &str, value: Value| std::fs::write(dir.join(name), value.to_string()).unwrap();
        write(
            "auth/a.json",
            json!({"type": "claude", "access_token": SECRET, "refresh_token": SECRET, "account_uuid": "one"}),
        );
        let list = json!({"account": "claude|account_uuid=one", "fetched_at": "2026-12-27T00:00:00Z", "models": [{"id": OPUS}]});
        write(
            "live-models.json",
            json!({"format": 1, "lists": {"a.json": list}}),
        );
        let mut config = HostConfig::new(dir.join("auth"), dir.join("live-models.json"));
        config.service.compaction_key_file = Some(dir.join("compaction-keys.json"));
        if let Some(templates) = templates {
            write("codex.json", templates);
            config.codex_templates = Some(dir.join("codex.json"));
        }
        let sent = Refusing::default();
        let host = Host::with_transport(config, sent.clone(), Arc::new(TokioClock)).unwrap();
        Pool { dir, host, sent }
    }

    fn app(&self, key: &str) -> App {
        self.app_with(key, BTreeMap::new())
    }

    fn app_with(&self, key: &str, caller_scope_aliases: BTreeMap<String, String>) -> App {
        let config = AppConfig {
            caller_scope_aliases,
            ..AppConfig::new(vec![CLIENT.into()], false)
        };
        app(
            self.host.service().clone(),
            self.host.management(key).unwrap(),
            self.host.models(),
            config,
        )
        .unwrap()
    }

    fn app_with_policy(&self, key: &str, policy: corten::security::Policy) -> App {
        self.app_with(key, BTreeMap::new()).policy(policy)
    }
}

struct ImagePool {
    dir: PathBuf,
    host: Host<ImageTransport>,
    sent: ImageTransport,
}

impl Drop for ImagePool {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl ImagePool {
    fn new() -> ImagePool {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "pool-proxy-image-app-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(dir.join("auth")).unwrap();
        let write =
            |name: &str, value: Value| std::fs::write(dir.join(name), value.to_string()).unwrap();
        write(
            "auth/c.json",
            json!({"type": "codex", "access_token": SECRET, "account_id": "acct-image"}),
        );
        write(
            "live-models.json",
            json!({
                "format": 1,
                "lists": {"c.json": {"provider": "codex", "account": "codex|account_id=acct-image", "models": [{"id": "gpt-image-2"}]}}
            }),
        );
        let config = HostConfig::new(dir.join("auth"), dir.join("live-models.json"));
        let sent = ImageTransport::default();
        let host = Host::with_transport(config, sent.clone(), Arc::new(TokioClock)).unwrap();
        ImagePool { dir, host, sent }
    }

    fn app(&self) -> App {
        app(
            self.host.service().clone(),
            self.host.management(KEY).unwrap(),
            self.host.models(),
            AppConfig::new(vec![CLIENT.into()], false),
        )
        .unwrap()
    }
}

fn at(endpoint: &str) -> v0::Endpoint<'_> {
    v0::Endpoint { endpoint }
}

fn bearer(key: &str) -> String {
    format!("Bearer {key}")
}

async fn ask(client: &Client, method: Method, endpoint: &str, body: Value) -> (u16, Value) {
    let call = client
        .call(method, &at(endpoint))
        .peer(LOCAL)
        .header(header::AUTHORIZATION, &bearer(KEY));
    let answer = call.body("application/json", body.to_string()).await;
    assert_eq!(answer.headers()[header::CONTENT_TYPE], "application/json");
    assert!(!answer.text().contains(SECRET) && !answer.text().contains(KEY));
    (
        answer.status().as_u16(),
        serde_json::from_str(answer.text()).unwrap(),
    )
}

#[tokio::test]
async fn health_needs_no_key() {
    let client = Pool::new().app(KEY).test();
    let answer = client.get(&url::Healthz).await;
    assert_eq!(
        (answer.status(), answer.text()),
        (StatusCode::OK, r#"{"status":"ok"}"#)
    );
}

#[tokio::test]
async fn management_lists_accounts_and_holds_with_a_plain_or_hashed_key() {
    let pool = Pool::new();
    for key in [KEY.to_string(), bcrypt::hash(KEY, 4).unwrap()] {
        let client = pool.app(&key).test();
        let (status, listing) = ask(&client, Method::GET, "auth-files", Value::Null).await;
        assert_eq!(
            (status, &listing["files"][0]["id"]),
            (200, &json!("a.json"))
        );
        assert_eq!(listing["files"][0]["live_models"]["models"], 1);
        let (status, holds) = ask(&client, Method::GET, "outage-holds", Value::Null).await;
        assert_eq!((status, &holds["active"]), (200, &json!(0)));
        for (method, endpoint) in [
            (Method::GET, "client-versions"),
            (Method::GET, "usage-queue"),
        ] {
            assert_eq!(
                ask(&client, method, endpoint, json!({})).await,
                (404, json!({"error": "not found"})),
                "{endpoint}"
            );
        }
        // This host reads no lists.
        let refused = (409, json!({"error": "live model lists are not running"}));
        assert_eq!(
            ask(&client, Method::POST, "live-models/refresh", json!({})).await,
            refused
        );
    }
}

#[tokio::test]
async fn management_sets_fields_and_sends_provider_calls() {
    let pool = Pool::new();
    let client = pool.app(KEY).test();
    let fields = json!({"name": "a.json", "priority": 7});
    assert_eq!(
        ask(&client, Method::PATCH, "auth-files/fields", fields).await,
        (200, json!({"status": "ok"}))
    );
    let (_, listing) = ask(&client, Method::GET, "auth-files", Value::Null).await;
    assert_eq!(listing["files"][0]["priority"], 7);
    let file: Value =
        serde_json::from_slice(&std::fs::read(pool.dir.join("auth/a.json")).unwrap()).unwrap();
    assert_eq!(
        (&file["priority"], &file["access_token"]),
        (&json!(7), &json!(SECRET))
    );

    let usage = "https://api.anthropic.com/api/oauth/usage";
    let call = |url: &str| {
        json!({
            "auth_index": listing["files"][0]["auth_index"], "method": "GET", "url": url,
            "header": {"Authorization": "Bearer $TOKEN$"},
        })
    };
    let (status, answer) = ask(&client, Method::POST, "api-call", call(usage)).await;
    assert_eq!((status, &answer["status_code"]), (200, &json!(400)));
    assert_eq!(
        ask(
            &client,
            Method::POST,
            "api-call",
            call("https://example.test/")
        )
        .await
        .0,
        403
    );
    assert_eq!(*pool.sent.0.lock().unwrap(), [usage]);
}

#[tokio::test]
async fn a_blocked_account_is_recovered() {
    let pool = Pool::new();
    let client = pool.app(KEY).test();
    let route = RouteQuery {
        providers: vec!["claude".into()],
        model: OPUS.into(),
        ..Default::default()
    };
    let error = RuntimeError::http(429, "upstream");
    let limit = Failure {
        error,
        retry_after: Some(3_600_000),
        credential_scope: true,
        ..Default::default()
    };
    pool.host
        .service()
        .runtime()
        .record_result("a.json", &route, Err(&limit), TokioClock.now() - 5_000)
        .unwrap();
    let (_, listing) = ask(&client, Method::GET, "auth-files", Value::Null).await;
    let file = &listing["files"][0];
    assert_eq!(file["routing"]["status"], "blocked");
    let request = json!({
        "auth_index": file["auth_index"],
        "generation": file["routing"]["generation"],
        "observed_after": file["routing"]["checked_at"],
    });
    let (status, answer) = ask(&client, Method::POST, "recover-quota", request.clone()).await;
    assert_eq!(
        (status, &answer["routing"]["status"]),
        (200, &json!("ready"))
    );
    assert_eq!(
        ask(&client, Method::POST, "recover-quota", request).await.0,
        409
    );
    assert_eq!(
        ask(&client, Method::POST, "recover-quota", json!("text"))
            .await
            .0,
        400
    );
    assert_eq!(
        ask(
            &client,
            Method::POST,
            "recover-quota",
            json!("x".repeat(65 << 10))
        )
        .await
        .0,
        413
    );
}

#[tokio::test]
async fn management_is_for_this_machine_and_its_own_key() {
    let pool = Pool::new();
    let client = pool.app(KEY).test();
    let forwarded = HeaderName::from_static("x-forwarded-for");
    let files = at("auth-files");
    let good = bearer(KEY);
    let far = || {
        client
            .get(&files)
            .header(header::AUTHORIZATION, &good)
            .peer([192, 168, 1, 9])
    };
    assert_eq!(far().await.status(), 403);
    assert_eq!(
        far().header(forwarded.clone(), "127.0.0.1").await.status(),
        403
    );
    // One that a proxy on this machine passed on.
    let passed_on = client
        .get(&files)
        .header(header::AUTHORIZATION, &good)
        .peer(LOCAL)
        .header(forwarded, "127.0.0.1");
    assert_eq!(passed_on.await.status(), 403);
    // A connection without an address is not known to be local.
    assert_eq!(
        client
            .get(&files)
            .header(header::AUTHORIZATION, &good)
            .await
            .status(),
        403
    );
    assert_eq!(client.get(&files).peer(LOCAL).await.status(), 401);
    for key in [CLIENT, "wrong"] {
        let answer = client
            .get(&files)
            .peer(LOCAL)
            .header(header::AUTHORIZATION, &bearer(key))
            .await;
        assert_eq!(
            (answer.status().as_u16(), answer.text()),
            (401, r#"{"error":"invalid management key"}"#)
        );
    }
    let closed = pool.app("").test();
    assert_eq!(
        closed
            .get(&files)
            .peer(LOCAL)
            .header(header::AUTHORIZATION, &good)
            .await
            .status(),
        403
    );
}

/// What each model route answers to `key`.
async fn model_routes(client: &Client, key: &str) -> [u16; 5] {
    async fn post(client: &Client, to: &impl Address, key: &str) -> u16 {
        let body = json!({"model": OPUS, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]});
        let call = client
            .call(Method::POST, to)
            .peer(LOCAL)
            .header(header::AUTHORIZATION, &bearer(key));
        call.body("application/json", body.to_string())
            .await
            .status()
            .as_u16()
    }
    [
        post(client, &v1::Messages, key).await,
        post(client, &v1::CountTokens, key).await,
        post(client, &v1::Responses, key).await,
        post(client, &v1::ImageGenerations, key).await,
        post(client, &v1::ImageEdits, key).await,
    ]
}

#[tokio::test]
async fn model_routes_take_the_client_key_only() {
    let pool = Pool::new();
    let client = pool.app(KEY).test();
    assert_eq!(model_routes(&client, KEY).await, [401; 5]);
    assert!(pool.sent.0.lock().unwrap().is_empty());
    let answers = model_routes(&client, CLIENT).await;
    assert!(
        answers
            .iter()
            .all(|status| ![401, 403, 405].contains(status)),
        "{answers:?}"
    );
    // The Claude account takes the first three, and the provider refuses them. Images need a
    // Codex account, which this pool has not got.
    assert_eq!(answers[..3], [400; 3]);
    let sent = pool.sent.0.lock().unwrap();
    let counts: Vec<bool> = sent
        .iter()
        .map(|url| url.contains("/v1/messages/count_tokens"))
        .collect();
    assert_eq!(counts, [false, true, false], "{sent:?}");
}

/// A refused checkpoint never reaches the provider, so what was sent tells whether it opened.
#[tokio::test]
async fn a_checkpoint_opens_for_the_key_that_was_accepted_or_the_one_it_replaced() {
    let pool = Pool::new();
    let keyring =
        json!({"active": "k", "keys": {"k": "MDEyMzQ1Njc4OTAxMjM0NTY3ODkwMTIzNDU2Nzg5MDE="}})
            .to_string();
    std::fs::write(pool.dir.join("compaction-keys.json"), &keyring).unwrap();
    let ring = Keyring::parse(keyring.as_bytes()).unwrap();
    let scope = |key: &str| CallerScope::new(key, &BTreeMap::new()).unwrap();
    let replaced = BTreeMap::from([(
        scope(CLIENT).as_str().to_string(),
        scope("the old key").as_str().to_string(),
    )]);
    for (aliases, sealed_for, opens) in [
        (BTreeMap::new(), CLIENT, true),
        (BTreeMap::new(), "the old key", false),
        (replaced.clone(), "the old key", true),
        (replaced, CLIENT, false),
    ] {
        let checkpoint = Checkpoint {
            summary: "earlier".into(),
            model: OPUS.into(),
            truncated: false,
        };
        let content = checkpoint.seal(&ring, &scope(sealed_for)).unwrap();
        let body = json!({"model": OPUS, "stream": true, "input": [{"type": "compaction", "encrypted_content": content}]});
        let client = pool.app_with(KEY, aliases).test();
        // The other header holds a key nobody knows, which must not name the caller.
        let call = client
            .call(Method::POST, &v1::Responses)
            .header(header::AUTHORIZATION, &bearer("unknown"));
        let answer = call
            .header(HeaderName::from_static("x-api-key"), CLIENT)
            .body("application/json", body.to_string())
            .await;
        assert_eq!(answer.status(), 400);
        let sent = std::mem::take(&mut *pool.sent.0.lock().unwrap());
        assert_eq!(
            sent.len(),
            usize::from(opens),
            "{sealed_for}: {}",
            answer.text()
        );
        assert_eq!(
            answer.text().contains("authentication failed"),
            !opens,
            "{}",
            answer.text()
        );
    }
}

#[tokio::test]
async fn models_are_listed_in_the_clients_shape() {
    let entry = json!({
        "slug": "gpt-5.5", "display_name": "GPT-5.5", "description": "text", "base_instructions": "text",
        "minimal_client_version": "0.144.0", "visibility": "list", "priority": 1,
        "context_window": 272000, "max_context_window": 272000, "default_reasoning_level": "low",
        "supported_reasoning_levels": [{"effort": "low", "description": "text"}],
    });
    let configured = Pool::with_templates(Some(json!({"models": [entry]})));
    let missing = Pool::new();
    for pool in [&configured, &missing] {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(corten::serve_on(vec![listener], pool.app(KEY)));
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let get = |query: &str| client.get(format!("http://{address}/v1/models{query}"));
        assert_eq!(get("").send().await.unwrap().status(), 401);
        assert_eq!(
            get("")
                .header("authorization", bearer(KEY))
                .send()
                .await
                .unwrap()
                .status(),
            401
        );
        let list = async |query: &str, name: &str, value: &str| {
            let answer = get(query)
                .header("x-api-key", CLIENT)
                .header(name, value)
                .send()
                .await
                .unwrap();
            assert_eq!(answer.headers()["content-type"], "application/json");
            let status = answer.status().as_u16();
            (
                status,
                serde_json::from_slice::<Value>(&answer.bytes().await.unwrap()).unwrap(),
            )
        };
        let (status, openai) = list("", "user-agent", "curl/8").await;
        assert_eq!(
            (status, &openai["object"], &openai["data"][0]["id"]),
            (200, &json!("list"), &json!(OPUS))
        );
        let (status, anthropic) = list("", "anthropic-version", "2023-06-01").await;
        assert_eq!((status, &anthropic["last_id"]), (200, &json!(OPUS)));
        let (status, codex) = list("?client_version=0.179.0", "user-agent", "codex").await;
        assert_eq!(status, 200);
        assert_eq!(codex["models"][0]["slug"], OPUS);
        server.abort();
    }
    assert!(configured.sent.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn json_image_routes_succeed_through_the_http_listener() {
    let pool = ImagePool::new();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(corten::serve_on(vec![listener], pool.app()));
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for (route, upstream, body) in [
        (
            "/v1/images/edits",
            "/backend-api/codex/images/edits",
            json!({"model": "gpt-image-2", "prompt": "make it blue", "images": [{"image_url": "data:image/png;base64,AA=="}]}),
        ),
        (
            "/v1/images/generations",
            "/backend-api/codex/images/generations",
            json!({"model": "gpt-image-2", "prompt": "make it blue"}),
        ),
    ] {
        let response = client
            .post(format!("http://{address}{route}"))
            .header("x-api-key", CLIENT)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(&response.bytes().await.unwrap()).unwrap()["created"],
            1
        );
        let sent = pool.sent.0.lock().unwrap();
        let request = sent.last().unwrap();
        assert!(request.url.ends_with(upstream), "{}", request.url);
        assert_eq!(request.body, body.to_string().into_bytes());
    }
    let sent = pool.sent.0.lock().unwrap();
    assert_eq!(sent.len(), 2);
    server.abort();
}

#[tokio::test]
async fn a_served_connection_is_known_to_be_local() {
    let pool = Pool::new();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(corten::serve_on(vec![listener], pool.app(KEY)));
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let files = || client.get(format!("http://{address}/v0/management/auth-files"));
    let answer = files()
        .header("authorization", bearer(KEY))
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), 200);
    let listing: Value = serde_json::from_slice(&answer.bytes().await.unwrap()).unwrap();
    assert_eq!(listing["files"][0]["id"], "a.json");
    assert_eq!(files().send().await.unwrap().status(), 401);
    let health = client
        .get(format!("http://{address}/healthz"))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), 200);
    server.abort();
}

/// Codex sends every image of a thread again each turn.
#[tokio::test]
async fn a_thread_with_more_images_than_claude_takes_still_reaches_it() {
    let pool = Pool::new();
    let client = pool.app(KEY).test();
    let image = format!("data:image/png;base64,{}", "A".repeat(8 << 20));
    let parts = vec![json!({"type": "input_image", "image_url": image}); 17];
    let body = json!({"model": OPUS, "stream": true, "input": [{"type": "message", "role": "user", "content": parts}]});
    let body = body.to_string();
    assert!(body.len() > 128_000_000);
    let answer = client
        .call(Method::POST, &v1::Responses)
        .header(header::AUTHORIZATION, &bearer(CLIENT))
        .body("application/json", body)
        .await;
    // The fixture's refusal, and not the proxy's own.
    assert_eq!(answer.status(), 400, "{}", answer.text());
    let sent = pool.sent.1.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert!((50_000_000..128_000_000).contains(&sent[0]), "{}", sent[0]);
}

#[tokio::test]
async fn configured_machine_hosts_are_allowed_with_or_without_a_port() {
    let pool = Pool::new();
    std::fs::create_dir_all(pool.dir.join("state")).unwrap();
    std::fs::write(
        pool.dir.join("state/install.json"),
        json!({"publicGateway": {"machineHosts": ["POOL-HOST.EXAMPLE.TS.NET"]}}).to_string(),
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let policy = crate::policy(&pool.dir.join("proxy.yaml")).unwrap();
    let server = tokio::spawn(corten::serve_on(
        vec![listener],
        pool.app_with_policy(KEY, policy),
    ));
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for host in [
        "pool-host.example.ts.net",
        "pool-host.example.ts.net:8317",
    ] {
        let answer = client
            .get(format!("http://{address}/healthz"))
            .header("host", host)
            .send()
            .await
            .unwrap();
        assert_eq!((host, answer.status()), (host, StatusCode::OK));
    }
    let unknown = client
        .get(format!("http://{address}/healthz"))
        .header("host", "unknown.example.ts.net")
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::MISDIRECTED_REQUEST);
    server.abort();
}
