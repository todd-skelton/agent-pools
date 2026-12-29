//! Building a service from files. Every credential here is made up, and nothing is sent.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use http::{HeaderMap, StatusCode};
use pool_proxy::account_runtime::{Failure, RouteQuery, RuntimeError};
use pool_proxy::host::*;
use pool_proxy::{config, management, service};
use serde_json::{json, Value};
use service::{
    ClientRequest, Clock, Protocol, Transport, TransportError, UpstreamBody, UpstreamRequest,
    UpstreamResponse,
};

const SECRET: &str = "fixture-secret-value";
const OPUS: &str = "claude-opus-5-5";
const SOL: &str = "gpt-6-sol";

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "pool-proxy-host-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(dir.join("auth")).unwrap();
        TempDir(dir)
    }

    fn write(&self, name: &str, text: impl ToString) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, text.to_string()).unwrap();
        path
    }

    fn config(&self) -> HostConfig {
        HostConfig::new(self.0.join("auth"), self.0.join("live-models.json"))
    }

    fn host(&self) -> (Host<Recorder>, Recorder) {
        let transport = Recorder::default();
        let host =
            Host::with_transport(self.config(), transport.clone(), Arc::new(TokioClock)).unwrap();
        (host, transport)
    }

    fn files(&self) -> Vec<(PathBuf, Vec<u8>)> {
        let entries = [self.0.clone(), self.0.join("auth")]
            .into_iter()
            .flat_map(|d| std::fs::read_dir(d).unwrap());
        let mut files: Vec<_> = entries
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_file())
            .map(|path| (path.clone(), std::fs::read(path).unwrap()))
            .collect();
        files.sort();
        files
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Keeps every request and refuses it as malformed, which ends the call at once.
#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<UpstreamRequest>>>);

struct Refusal(Option<Vec<u8>>);

impl Transport for Recorder {
    type Body = Refusal;

    async fn send(
        &self,
        request: UpstreamRequest,
    ) -> Result<UpstreamResponse<Refusal>, TransportError> {
        self.0.lock().unwrap().push(request);
        let body = json!({"error": {"type": "invalid_request_error", "message": "refused by the fixture"}});
        Ok(UpstreamResponse {
            status: StatusCode::BAD_REQUEST,
            headers: HeaderMap::new(),
            body: Refusal(Some(body.to_string().into_bytes())),
        })
    }
}

impl UpstreamBody for Refusal {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        Ok(self.0.take())
    }
}

impl Recorder {
    fn only(&self) -> UpstreamRequest {
        let sent = self.0.lock().unwrap();
        assert_eq!(sent.len(), 1);
        sent[0].clone()
    }
}

async fn ask(host: &Host<Recorder>, protocol: Protocol, model: &str) -> u16 {
    let body = match protocol {
        Protocol::Claude => {
            json!({"model": model, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]})
        }
        Protocol::Codex => {
            let content = json!([{"type": "input_text", "text": "hi"}]);
            json!({"model": model, "stream": true, "input": [{"type": "message", "role": "user", "content": content}]})
        }
    };
    let body = body.to_string().into_bytes();
    let request = ClientRequest {
        protocol,
        headers: HeaderMap::new(),
        body,
        session: None,
        caller: None,
    };
    host.service().handle(request).await.status.as_u16()
}

fn claude(uuid: &str) -> Value {
    json!({"type": "claude", "access_token": SECRET, "account_uuid": uuid})
}

fn list(account: &str, fetched_at: &str, models: Value) -> Value {
    json!({"account": account, "fetched_at": fetched_at, "models": models})
}

fn catalog(lists: Value) -> Value {
    json!({"format": 1, "lists": lists})
}

const EARLIER: &str = "2026-12-26T00:00:00Z";
const LATER: &str = "2026-12-27T00:00:00Z";

#[tokio::test]
async fn a_loaded_account_serves_its_listed_models_with_its_own_token() {
    let dir = TempDir::new();
    dir.write("auth/a.json", claude("one"));
    dir.write(
        "live-models.json",
        catalog(json!({"a.json": list("claude|account_uuid=one", LATER, json!([{"id": OPUS}]))})),
    );
    let (host, transport) = dir.host();
    assert_eq!(ask(&host, Protocol::Claude, OPUS).await, 400);
    let sent = transport.only();
    assert_eq!(sent.url, "https://api.anthropic.com/v1/messages?beta=true");
    assert_eq!(sent.headers["authorization"], format!("Bearer {SECRET}"));

    ask(&host, Protocol::Claude, "claude-unlisted").await;
    assert_eq!(transport.0.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_codex_account_sends_its_account_id_as_the_file_spells_it() {
    let dir = TempDir::new();
    dir.write(
        "auth/c.json",
        json!({"type": "codex", "access_token": SECRET, "account_id": "Acct-C"}),
    );
    dir.write(
        "live-models.json",
        catalog(json!({"c.json": list("codex|account_id=acct-c", LATER, json!([{"id": SOL}]))})),
    );
    let (host, transport) = dir.host();
    ask(&host, Protocol::Codex, SOL).await;
    assert_eq!(transport.only().headers["chatgpt-account-id"], "Acct-C");
}

#[tokio::test]
async fn the_newest_list_of_an_enabled_account_describes_a_model() {
    let dir = TempDir::new();
    dir.write("auth/a.json", claude("one"));
    dir.write("auth/b.json", claude("two"));
    let mut disabled = claude("three");
    disabled["disabled"] = json!(true);
    dir.write("auth/c.json", disabled);
    let limited = |tokens: u64| json!([{"id": OPUS, "max_completion_tokens": tokens}]);
    dir.write(
        "live-models.json",
        catalog(json!({
            "a.json": list("claude|account_uuid=one", LATER, limited(2222)),
            "b.json": list("claude|account_uuid=two", EARLIER, limited(1111)),
            "c.json": list("claude|account_uuid=three", "2026-12-28T00:00:00Z", limited(3333)),
        })),
    );
    let (host, transport) = dir.host();
    ask(&host, Protocol::Codex, OPUS).await;
    let body: Value = serde_json::from_slice(&transport.only().body).unwrap();
    assert_eq!(body["max_tokens"], 2222);
}

#[tokio::test]
async fn a_list_read_for_another_account_or_none_at_all_offers_nothing() {
    let dir = TempDir::new();
    dir.write("auth/a.json", claude("one"));
    for lists in [
        None,
        Some(json!({"a.json": list("claude|account_uuid=other", LATER, json!([{"id": OPUS}]))})),
    ] {
        if let Some(lists) = lists {
            dir.write("live-models.json", catalog(lists));
        }
        let (host, transport) = dir.host();
        assert!(host
            .service()
            .runtime()
            .account("a.json")
            .unwrap()
            .profile
            .models
            .is_empty());
        ask(&host, Protocol::Claude, OPUS).await;
        assert!(transport.0.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn cooldowns_outlive_a_restart() {
    let dir = TempDir::new();
    dir.write("auth/a.json", claude("one"));
    dir.write(
        "live-models.json",
        catalog(json!({"a.json": list("claude|account_uuid=one", LATER, json!([{"id": OPUS}]))})),
    );
    let saved = dir.0.join("auth/cooldowns.cds");
    let load = |owner: bool| {
        let mut config = dir.config();
        config.save_cooldowns = true;
        config.refresh.owner = owner;
        let host = Host::with_transport(config, Recorder::default(), Arc::new(TokioClock)).unwrap();
        Arc::new(host)
    };
    let spent = |host: &Host<Recorder>| {
        host.service()
            .runtime()
            .cooldown_records(TokioClock.now())
            .iter()
            .any(|record| record.model == OPUS)
    };
    let spend = |host: &Host<Recorder>| {
        let query = RouteQuery {
            providers: vec!["claude".into()],
            model: OPUS.into(),
            ..Default::default()
        };
        let failure = Failure {
            error: RuntimeError::http(429, "spent"),
            retry_after: Some(3_600_000),
            ..Default::default()
        };
        host.service()
            .runtime()
            .record_result("a.json", &query, Err(&failure), TokioClock.now())
            .unwrap();
    };

    // One that does not own the directory only reads it.
    let other = load(false);
    spend(&other);
    let _ = tokio::time::timeout(Duration::from_millis(300), other.keep_accounts()).await;
    assert!(!saved.exists());

    let first = load(true);
    assert!(!spent(&first));
    spend(&first);
    let keeping = tokio::spawn(first.keep_accounts());
    let started = Instant::now();
    while !saved.exists() {
        assert!(started.elapsed() < Duration::from_secs(10), "not saved");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    keeping.abort();
    let next = load(true);
    assert!(spent(&next));
    assert_eq!(next.service().runtime().accounts().count(), 1);

    std::fs::write(&saved, SECRET).unwrap();
    assert!(!spent(&load(true)));
}

#[test]
fn loading_with_the_real_transport_changes_no_file_and_shows_no_secret() {
    let dir = TempDir::new();
    dir.write("auth/a.json", claude("one"));
    let bad = dir.write(
        "auth/bad.json",
        format!("{{\"access_token\": \"{SECRET}\", oops"),
    );
    dir.write("live-models.json", catalog(json!({})));
    let before = dir.files();
    let host = Host::load(dir.config()).unwrap();
    assert_eq!(dir.files(), before);
    assert_eq!(host.service().runtime().accounts().count(), 1);
    assert_eq!(
        host.skipped().iter().map(|s| &s.path).collect::<Vec<_>>(),
        [&bad]
    );
    assert!(!format!("{host:?}").contains(SECRET));
}

#[test]
fn unreadable_inputs_are_errors_without_their_contents() {
    let dir = TempDir::new();
    let mut config = dir.config();
    config.auth_dir = dir.0.join("missing");
    assert!(matches!(
        Host::load(config),
        Err(HostError::Config(config::ConfigError::Read { .. }))
    ));

    dir.write("live-models.json", json!({"format": SECRET}));
    let error = Host::load(dir.config()).unwrap_err();
    assert!(matches!(
        error,
        HostError::Config(config::ConfigError::Parse { .. })
    ));
    assert!(!format!("{error} {error:?}").contains(SECRET));
}

#[test]
fn a_codex_file_that_changes_account_during_loading_is_refused() {
    let dir = TempDir::new();
    let codex = |id: &str| json!({"type": "codex", "access_token": SECRET, "account_id": id});
    let path = dir.write("auth/c.json", codex("One"));
    let loaded = config::load_credentials(&dir.0.join("auth"))
        .unwrap()
        .credentials
        .remove(0);
    assert_eq!(chatgpt_account_id(&loaded), Ok(Some("One".into())));
    for text in [
        codex("On").to_string(),
        json!({"type": "codex"}).to_string(),
        format!("{{\"{SECRET}"),
    ] {
        dir.write("auth/c.json", text);
        let error = chatgpt_account_id(&loaded).unwrap_err();
        assert_eq!(error, HostError::AccountChanged { path: path.clone() });
        assert!(!format!("{error} {error:?}").contains(SECRET));
    }
}

#[tokio::test]
async fn the_management_api_lists_the_loaded_accounts() {
    let dir = TempDir::new();
    let path = dir.write("auth/a.json", claude("one"));
    dir.write("live-models.json", catalog(json!({})));
    let (host, _) = dir.host();
    let management = host.management("fixture-management-key").unwrap();
    let headers = HeaderMap::from_iter([(
        http::header::AUTHORIZATION,
        "Bearer fixture-management-key".parse().unwrap(),
    )]);
    let request = management::ManagementRequest {
        peer: [127, 0, 0, 1].into(),
        method: &http::Method::GET,
        path: "/v0/management/auth-files",
        headers: &headers,
        body: b"",
    };
    let answer = management
        .answer(host.service(), &request, TokioClock.now())
        .unwrap();
    assert_eq!(
        (answer.status, &answer.body["files"][0]["id"]),
        (StatusCode::OK, &json!("a.json"))
    );
    assert!(!answer.body.to_string().contains(SECRET));

    std::fs::remove_file(&path).unwrap();
    assert_eq!(
        host.management("fixture-management-key").unwrap_err(),
        HostError::AccountChanged { path }
    );
}

#[test]
fn codex_entries_are_read_when_configured_and_must_be_usable() {
    let dir = TempDir::new();
    dir.write("auth/a.json", claude("one"));
    dir.write(
        "live-models.json",
        catalog(json!({"a.json": list("claude|account_uuid=one", LATER, json!([{"id": OPUS}]))})),
    );
    let load = |path: Option<PathBuf>| {
        Host::load(HostConfig {
            codex_templates: path,
            multi_agent_v2: true,
            ..dir.config()
        })
    };
    let codex = Some("client_version=0.179.0");
    let embedded = load(None)
        .unwrap()
        .models()
        .answer(&HeaderMap::new(), codex)
        .unwrap();
    assert!(embedded["models"]
        .as_array()
        .is_some_and(|models| models.iter().any(|model| model["slug"] == OPUS)));

    let entry = json!({
        "slug": "gpt-5.5", "display_name": "text", "description": "text", "base_instructions": "text",
        "minimal_client_version": "0.144.0", "visibility": "list", "priority": 1,
        "context_window": 1, "max_context_window": 1, "default_reasoning_level": "low",
        "supported_reasoning_levels": [{"effort": "low"}],
    });
    let path = dir.write("codex.json", json!({"models": [entry]}));
    let answer = load(Some(path.clone()))
        .unwrap()
        .models()
        .answer(&HeaderMap::new(), codex)
        .unwrap();
    assert_eq!(
        (
            &answer["models"][0]["slug"],
            &answer["models"][0]["multi_agent_version"]
        ),
        (&json!(OPUS), &json!("v2"))
    );

    dir.write("codex.json", json!({"models": []}));
    assert!(matches!(load(Some(path)), Err(HostError::Templates { .. })));
    assert!(matches!(
        load(Some(dir.0.join("none.json"))),
        Err(HostError::Config(config::ConfigError::Read { .. }))
    ));
}

#[tokio::test]
async fn codex_can_start_agents_on_the_models_of_every_account() {
    let dir = TempDir::new();
    dir.write("auth/a.json", claude("one"));
    dir.write(
        "live-models.json",
        catalog(json!({
            "a.json": list("claude|account_uuid=one", LATER, json!([{"id": OPUS}])),
            "b.json": list("claude|account_uuid=two", LATER, json!([{"id": "claude-haiku"}])),
        })),
    );
    let entry = json!({
        "slug": "gpt-5.5", "display_name": "text", "description": "text", "base_instructions": "text",
        "minimal_client_version": "0.144.0", "visibility": "list", "priority": 1,
        "context_window": 1, "max_context_window": 1, "default_reasoning_level": "low",
        "supported_reasoning_levels": [{"effort": "low"}],
    });
    let templates = dir.write("codex.json", json!({"models": [entry]}));
    let load = |multi_agent_v2: bool| {
        let config = HostConfig {
            codex_templates: Some(templates.clone()),
            multi_agent_v2,
            ..dir.config()
        };
        let transport = Recorder::default();
        let host = Host::with_transport(config, transport.clone(), Arc::new(TokioClock)).unwrap();
        (Arc::new(host), transport)
    };
    async fn described(host: &Host<Recorder>, transport: &Recorder) -> String {
        let body = json!({
            "model": OPUS, "stream": true, "input": [{"type": "message", "role": "user", "content": "hi"}],
            "tools": [{"type": "function", "name": "spawn_agent", "description": "Mine.", "parameters": {"type": "object"}}],
        });
        let request = ClientRequest {
            protocol: Protocol::Codex,
            headers: HeaderMap::from_iter([(
                http::header::USER_AGENT,
                "codex-tui/0.154.0".parse().unwrap(),
            )]),
            body: body.to_string().into_bytes(),
            session: None,
            caller: None,
        };
        host.service().handle(request).await;
        let sent: Value =
            serde_json::from_slice(&transport.0.lock().unwrap().pop().unwrap().body).unwrap();
        sent["tools"][0]["description"].as_str().unwrap().into()
    }

    let (host, transport) = load(false);
    assert_eq!(described(&host, &transport).await, "Mine.");
    let (host, transport) = load(true);
    let first = described(&host, &transport).await;
    assert!(
        first.contains("\n- `claude-opus-5-5`: ") && !first.contains("claude-haiku"),
        "{first}"
    );

    dir.write("auth/b.json", claude("two"));
    let keeper = tokio::spawn(host.clone().keep_accounts());
    let wait = async {
        while !described(&host, &transport)
            .await
            .contains("\n- `claude-haiku`: ")
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), wait)
        .await
        .expect("the new account's model is listed");
    keeper.abort();
}

#[tokio::test]
async fn the_clock_tells_the_time_and_sleeps() {
    let clock = TokioClock;
    assert!((clock.now() / 1000 - pool_proxy::unix_now()).abs() <= 1);
    let start = Instant::now();
    clock.sleep(30).await;
    assert!(start.elapsed() >= Duration::from_millis(30));
    // A deadline that has passed is no wait at all.
    tokio::time::timeout(Duration::from_secs(5), clock.sleep(-1))
        .await
        .unwrap();
}
