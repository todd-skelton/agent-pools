//! Reading the accounts' model lists again. Every credential is made up, and a fake plays the
//! providers. The mapping and most cases follow `live_models_test.go` in `proxy-build/pool.patch`.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http::{header, HeaderMap, Method, StatusCode};
use pool_proxy::account_runtime::Millis;
use pool_proxy::client_versions::ClientVersions;
use pool_proxy::host::{Host, HostConfig, ModelListConfig};
use pool_proxy::management::{Management, ManagementRequest};
use pool_proxy::service::{
    Clock, Transport, TransportError, UpstreamBody, UpstreamRequest, UpstreamResponse,
};
use serde_json::{json, Value};

const NOW: Millis = 1_794_000_000_000;
const MINUTE: Millis = 60_000;
const INTERVAL: Millis = 15 * MINUTE;
const KEY: &str = "fixture-management-key";
const OPUS: &str = "claude-opus-5-5";
const SONNET: &str = "claude-sonnet-5-5";
const SOL: &str = "gpt-6-sol";

/// Moves only when told. Short waits take 2 ms, and time limits run out once `expired` is set.
struct FakeClock {
    now: AtomicI64,
    expired: AtomicBool,
}

impl Clock for FakeClock {
    fn now(&self) -> Millis {
        self.now.load(SeqCst)
    }

    fn sleep(&self, wait: Millis) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(2)).await;
            while wait >= 15_000 && !self.expired.load(SeqCst) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
    }
}

/// Plays both providers.
#[derive(Clone, Default)]
struct Provider(Arc<Script>);

#[derive(Default)]
struct Script {
    /// By access token, with `|<after_id>` for a later page.
    answers: Mutex<BTreeMap<String, (u16, Value)>>,
    sent: Mutex<Vec<UpstreamRequest>>,
    /// Answers wait while this is set.
    held: AtomicBool,
}

struct Body(Option<Vec<u8>>);

impl UpstreamBody for Body {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        Ok(self.0.take())
    }
}

impl Transport for Provider {
    type Body = Body;

    async fn send(
        &self,
        request: UpstreamRequest,
    ) -> Result<UpstreamResponse<Body>, TransportError> {
        let mut key = request.headers[header::AUTHORIZATION]
            .to_str()
            .unwrap()
            .replace("Bearer ", "");
        if let Some((_, after)) = request.url.split_once("after_id=") {
            key = format!("{key}|{after}");
        }
        self.0.sent.lock().unwrap().push(request);
        // Decided when the request arrives, as a provider would.
        let answer = self.0.answers.lock().unwrap().get(&key).cloned();
        while self.0.held.load(SeqCst) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let (status, body) = answer.ok_or_else(|| TransportError(format!("no route for {key}")))?;
        let status = StatusCode::from_u16(status).unwrap();
        Ok(UpstreamResponse {
            status,
            headers: HeaderMap::new(),
            body: Body(Some(body.to_string().into_bytes())),
        })
    }
}

struct Pool {
    dir: PathBuf,
    clock: Arc<FakeClock>,
    provider: Provider,
    running: Option<Running>,
}

struct Running {
    host: Arc<Host<Provider>>,
    management: Arc<Management>,
    keeper: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(keeper) = &self.keeper {
            keeper.abort();
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn account(provider: &str, name: &str) -> Value {
    json!({"type": provider, "access_token": format!("{name}-token"), "email": format!("{name}@example.test")})
}

fn claude_list(ids: &[&str]) -> Value {
    let data: Vec<Value> = ids
        .iter()
        .map(|id| json!({"type": "model", "id": id}))
        .collect();
    json!({"data": data, "has_more": false})
}

impl Pool {
    fn new(files: &[(&str, Value)]) -> Pool {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "pool-proxy-live-models-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, SeqCst)
        );
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(dir.join("auth")).unwrap();
        let clock = Arc::new(FakeClock {
            now: AtomicI64::new(NOW),
            expired: AtomicBool::new(false),
        });
        let pool = Pool {
            dir,
            clock,
            provider: Provider::default(),
            running: None,
        };
        for (name, file) in files {
            pool.write(name, file.clone());
        }
        pool
    }

    fn config(&self) -> HostConfig {
        HostConfig {
            model_lists: ModelListConfig {
                enabled: true,
                interval: INTERVAL,
            },
            ..HostConfig::new(self.dir.join("auth"), self.cache())
        }
    }

    /// Load the files as a new process does. Nothing is read from a provider yet.
    fn load(&mut self, config: HostConfig) {
        self.running = None;
        let host = Arc::new(
            Host::with_transport(config, self.provider.clone(), self.clock.clone()).unwrap(),
        );
        let management = host.management(KEY).unwrap();
        self.running = Some(Running {
            host,
            management,
            keeper: None,
        });
    }

    fn keep(&mut self) {
        let running = self.running.as_mut().unwrap();
        running.keeper = Some(tokio::spawn(running.host.clone().keep_accounts()));
    }

    fn start(&mut self) {
        self.load(self.config());
        self.keep();
    }

    fn cache(&self) -> PathBuf {
        self.dir.join("live-models.json")
    }

    fn write(&self, name: &str, file: Value) {
        let temp = self.dir.join("new");
        std::fs::write(&temp, file.to_string()).unwrap();
        std::fs::rename(temp, self.dir.join("auth").join(name)).unwrap();
    }

    fn answer(&self, name: &str, status: u16, body: Value) {
        self.provider
            .0
            .answers
            .lock()
            .unwrap()
            .insert(format!("{name}-token"), (status, body));
    }

    fn hold(&self, held: bool) {
        self.provider.0.held.store(held, SeqCst);
    }

    fn reads(&self) -> usize {
        self.provider.0.sent.lock().unwrap().len()
    }

    fn pass_time(&self, time: Millis) {
        self.clock.now.fetch_add(time, SeqCst);
    }

    fn ask(&self, key: &str, method: Method, endpoint: &str) -> (u16, Value) {
        let running = self.running.as_ref().unwrap();
        let headers = HeaderMap::from_iter([(
            header::AUTHORIZATION,
            format!("Bearer {key}").parse().unwrap(),
        )]);
        let path = format!("/v0/management/{endpoint}");
        let request = ManagementRequest {
            peer: [127, 0, 0, 1].into(),
            method: &method,
            path: &path,
            headers: &headers,
            body: b"{}",
        };
        let answer = running
            .management
            .answer(running.host.service(), &request, self.clock.now())
            .unwrap();
        (answer.status.as_u16(), answer.body)
    }

    /// `live_models` in the listing; null when there is none.
    fn status(&self, id: &str) -> Value {
        let (_, listing) = self.ask(KEY, Method::GET, "auth-files");
        assert!(!listing.to_string().contains("-token"), "{listing}");
        let files = listing["files"].as_array().unwrap();
        files
            .iter()
            .find(|file| file["id"] == id)
            .map_or(Value::Null, |file| file["live_models"].clone())
    }

    fn error(&self, id: &str) -> String {
        self.status(id)["error"].as_str().unwrap_or_default().into()
    }

    /// What requests are routed by.
    fn offers(&self, id: &str) -> Vec<String> {
        let runtime = self.running.as_ref().unwrap().host.service().runtime();
        runtime
            .account(id)
            .map(|account| account.profile.models.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// `lists` in the cache file, which must be whole whenever it is there.
    fn saved(&self) -> Value {
        let Ok(data) = std::fs::read(self.cache()) else {
            return Value::Null;
        };
        let file: Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(file["format"], 1);
        file["lists"].clone()
    }
}

async fn until(what: &str, done: impl Fn() -> bool) {
    let wait = async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), wait)
        .await
        .unwrap_or_else(|_| panic!("never: {what}"));
}

async fn some_passes() {
    tokio::time::sleep(Duration::from_millis(150)).await;
}

#[tokio::test]
async fn lists_are_mapped_and_saved_as_the_go_proxy_does() {
    let mut codex = account("codex", "c");
    codex["account_id"] = json!("Acct-C");
    let mut pool = Pool::new(&[("a.json", account("claude", "a")), ("c.json", codex)]);
    // Trimmed from Go's recording of Anthropic's answer.
    let yes = json!({"supported": true});
    let no = json!({"supported": false});
    let model = |id: &str, tokens: u64, effort: Value, types: Value| {
        json!({
            "type": "model", "id": id, "display_name": id.to_uppercase(), "created_at": "2026-09-28T00:00:00Z",
            "max_input_tokens": 200000, "max_tokens": tokens,
            "capabilities": {"effort": effort, "image_input": yes, "thinking": {"supported": true, "types": types}},
        })
    };
    let effort = json!({"supported": true, "max": yes, "high": yes, "low": yes, "xhigh": no});
    pool.answer("a", 200, json!({"has_more": false, "data": [
        model("claude-adaptive", 128000, effort.clone(), json!({"enabled": no, "adaptive": yes})),
        model("claude-both", 128000, effort.clone(), json!({"enabled": yes, "adaptive": yes})),
        model("claude-budget", 64000, effort, json!({"enabled": yes, "adaptive": no})),
        {"type": "model", "id": "claude-plain"},
        {"type": "model", "id": "claude-plain", "display_name": "again"},
        {"type": "other", "id": "not-a-model"},
    ]}));
    let levels = |efforts: &[&str]| {
        efforts
            .iter()
            .map(|effort| json!({"effort": effort}))
            .collect::<Vec<_>>()
    };
    let entry = json!({
        "slug": SOL, "display_name": "GPT-6-Sol", "description": "Workhorse", "context_window": 272000,
        "input_modalities": ["text", "image"], "unknown": {"kept": [1]},
        "supported_reasoning_levels": levels(&["persistent", "low", "max", "ultra", "medium"]),
    });
    let reserve = json!({"slug": "gpt-reserve"});
    pool.answer(
        "c",
        200,
        json!({"models": [entry, reserve, {"slug": SOL}, {"display_name": "no slug"}]}),
    );

    let run = |binary: &str| {
        Ok(if binary == "claude" {
            "2.1.300"
        } else {
            "codex-cli 0.170.0"
        }
        .to_string())
    };
    let client_versions = ClientVersions::with_runner("claude", "codex", run, NOW);
    pool.load(HostConfig {
        client_versions,
        ..pool.config()
    });
    pool.keep();
    until("both lists are saved", || {
        pool.saved()
            .as_object()
            .is_some_and(|lists| lists.len() == 2)
    })
    .await;

    let saved = pool.saved();
    let claude = |id: &str, tokens: u64, thinking: Value| {
        json!({
            "id": id, "object": "model", "created": 1790553600, "owned_by": "anthropic", "type": "claude",
            "display_name": id.to_uppercase(), "context_length": 200000, "max_completion_tokens": tokens,
            "supportedInputModalities": ["text", "image"], "supportedOutputModalities": ["text"], "thinking": thinking,
        })
    };
    let efforts = ["low", "high", "max"];
    assert_eq!(
        saved["a.json"],
        json!({
            "provider": "claude", "account": "claude|email=a@example.test", "fetched_at": "2026-11-06T21:20:00Z",
            "models": [
                claude("claude-adaptive", 128000, json!({"zero_allowed": true, "dynamic_allowed": true, "levels": efforts})),
                claude("claude-both", 128000, json!({"min": 1024, "max": 128000, "zero_allowed": true, "dynamic_allowed": true, "levels": efforts})),
                claude("claude-budget", 64000, json!({"min": 1024, "max": 64000, "zero_allowed": true})),
                {"id": "claude-plain", "object": "model", "created": 0, "owned_by": "anthropic", "type": "claude",
                 "supportedInputModalities": ["text"], "supportedOutputModalities": ["text"]},
            ],
        })
    );
    assert_eq!(
        saved["c.json"],
        json!({
            "provider": "codex", "account": "codex|account_id=acct-c|email=c@example.test", "fetched_at": "2026-11-06T21:20:00Z",
            "models": [
                {"id": SOL, "object": "model", "created": 0, "owned_by": "openai", "type": "openai", "display_name": "GPT-6-Sol",
                 "description": "Workhorse", "context_length": 272000, "supportedInputModalities": ["text", "image"],
                 "supportedOutputModalities": ["text"], "thinking": {"levels": ["low", "medium", "max", "disabled"]}},
                {"id": "gpt-reserve", "object": "model", "created": 0, "owned_by": "openai", "type": "openai",
                 "supportedInputModalities": ["text"], "supportedOutputModalities": ["text"]},
            ],
            "templates": [entry, reserve],
        })
    );

    let sent = pool.provider.0.sent.lock().unwrap().clone();
    let to = |host: &str| {
        sent.iter()
            .find(|request| request.url.starts_with(host))
            .unwrap()
    };
    let (a, c) = (to("https://api.anthropic.com/"), to("https://chatgpt.com/"));
    assert_eq!(a.url, "https://api.anthropic.com/v1/models?limit=1000");
    assert_eq!(
        c.url,
        "https://chatgpt.com/backend-api/codex/models?client_version=0.170.0"
    );
    for (request, name, value) in [
        (a, "authorization", "Bearer a-token"),
        (a, "user-agent", "claude-cli/2.1.300 (external, cli)"),
        (a, "anthropic-version", "2023-06-01"),
        (a, "anthropic-beta", "oauth-2025-04-20"),
        (c, "authorization", "Bearer c-token"),
        (c, "user-agent", "codex-tui/0.170.0"),
        (c, "chatgpt-account-id", "Acct-C"),
    ] {
        assert_eq!(
            (&request.method, request.headers[name].to_str().unwrap()),
            (&Method::GET, value),
            "{name}"
        );
    }
}

#[tokio::test]
async fn each_account_gets_its_own_list_and_a_new_one_is_read_at_once() {
    let mut pool = Pool::new(&[("a.json", account("claude", "a"))]);
    pool.answer("a", 200, claude_list(&[OPUS]));
    pool.answer("b", 200, claude_list(&[OPUS, SONNET]));
    pool.start();
    assert_eq!(
        pool.status("a.json"),
        json!({
            "source": "pending", "fetched_at": "0001-01-01T00:00:00Z", "checked_at": "0001-01-01T00:00:00Z", "models": 0,
        })
    );
    until("a is served", || pool.offers("a.json") == [OPUS]).await;

    pool.write("b.json", account("claude", "b"));
    until("b is served", || pool.offers("b.json") == [OPUS, SONNET]).await;
    assert_eq!(pool.offers("a.json"), [OPUS]);
    // A list is served a moment before the listing tells of it.
    until("b is listed", || {
        pool.status("b.json")["source"] == "live"
    })
    .await;
    assert_eq!(
        pool.status("b.json"),
        json!({
            "source": "live", "fetched_at": "2026-11-06T21:20:00Z", "checked_at": "2026-11-06T21:20:00Z", "models": 2,
        })
    );
    until("both are saved", || {
        pool.saved()["b.json"]["models"][1]["id"] == SONNET
    })
    .await;
    assert_eq!(
        pool.saved()["a.json"]["models"].as_array().unwrap().len(),
        1
    );
    let listed = pool
        .running
        .as_ref()
        .unwrap()
        .host
        .models()
        .answer(&HeaderMap::new(), None)
        .unwrap();
    assert_eq!(listed["data"].as_array().unwrap().len(), 2);

    // Nothing is due, so nothing more is read.
    some_passes().await;
    assert_eq!(pool.reads(), 2);
}

#[tokio::test]
async fn a_replaced_account_never_has_the_earlier_ones_list() {
    let mut pool = Pool::new(&[("a.json", account("claude", "first"))]);
    pool.answer("first", 200, claude_list(&[OPUS]));
    pool.answer("second", 401, json!({}));
    pool.start();
    until("the first list is saved", || {
        pool.saved()["a.json"]["models"][0]["id"] == OPUS
    })
    .await;

    // Read at once although the clock stands still.
    pool.write("a.json", account("claude", "second"));
    until("the second read failed", || {
        pool.error("a.json").contains("HTTP 401")
    })
    .await;
    assert_eq!(
        (
            pool.status("a.json")["source"].clone(),
            pool.offers("a.json").len()
        ),
        (json!("pending"), 0)
    );
    until("the first list is forgotten", || pool.saved() == json!({})).await;

    pool.answer("second", 200, claude_list(&[SONNET]));
    pool.pass_time(MINUTE);
    until("the second list is served", || {
        pool.offers("a.json") == [SONNET]
    })
    .await;
    until("and saved", || {
        pool.saved()["a.json"]["account"] == "claude|email=second@example.test"
    })
    .await;
    assert_eq!(pool.error("a.json"), "");
}

#[tokio::test]
async fn a_read_for_an_account_that_was_replaced_meanwhile_is_dropped() {
    let mut pool = Pool::new(&[("a.json", account("claude", "first"))]);
    pool.answer("first", 200, claude_list(&[OPUS]));
    pool.answer("second", 503, json!({}));
    pool.hold(true);
    pool.start();
    until("the first read is under way", || pool.reads() == 1).await;
    pool.write("a.json", account("claude", "second"));
    let email = || pool.ask(KEY, Method::GET, "auth-files").1["files"][0]["email"].clone();
    until("the file holds the second account", || {
        email() == "second@example.test"
    })
    .await;
    pool.hold(false);
    until("the second account's read failed", || {
        pool.error("a.json").contains("HTTP 503")
    })
    .await;
    assert!(pool.offers("a.json").is_empty());
    assert!(pool.saved().get("a.json").is_none());
}

#[tokio::test]
async fn a_failed_read_keeps_the_last_good_list_and_is_tried_again_after_a_minute() {
    let mut pool = Pool::new(&[("a.json", account("claude", "a"))]);
    let good = claude_list(&[OPUS, SONNET]);
    pool.answer("a", 200, good.clone());
    pool.start();
    until("the list is saved", || {
        pool.saved()["a.json"]["models"][1]["id"] == SONNET
    })
    .await;
    let saved = pool.saved();
    let mut fetched_at = pool.status("a.json")["fetched_at"].clone();
    for (status, body, error) in [
        (401, json!({"secret": "a-token"}), "HTTP 401"),
        (302, good.clone(), "HTTP 302"),
        (200, claude_list(&[]), "no models"),
        (200, json!(["a-token"]), "not a model list"),
        (
            200,
            json!({"data": [{"id": OPUS}], "has_more": true}),
            "does not end",
        ),
    ] {
        let before = pool.reads();
        pool.answer("a", status, body);
        pool.pass_time(INTERVAL - 1);
        some_passes().await;
        assert_eq!(pool.reads(), before, "not due yet");
        pool.pass_time(1);
        until(error, || pool.error("a.json").contains(error)).await;
        let listed = pool.status("a.json");
        assert_eq!(
            (&listed["source"], &listed["models"], &listed["fetched_at"]),
            (&json!("live"), &json!(2), &fetched_at)
        );
        assert_eq!(pool.offers("a.json"), [OPUS, SONNET]);
        assert_eq!(pool.saved(), saved);

        pool.answer("a", 200, good.clone());
        pool.pass_time(MINUTE - 1);
        some_passes().await;
        assert_eq!(pool.reads(), before + 1, "{error}: tried again too soon");
        pool.pass_time(1);
        until("it recovers", || pool.error("a.json").is_empty()).await;
        fetched_at = pool.status("a.json")["fetched_at"].clone();
    }

    // The provider cannot be reached, and says so with the token in its message.
    pool.provider.0.answers.lock().unwrap().clear();
    pool.pass_time(INTERVAL);
    until("no route", || {
        pool.error("a.json") == "no route for [redacted]"
    })
    .await;
    assert_eq!(pool.offers("a.json"), [OPUS, SONNET]);
}

#[tokio::test]
async fn a_provider_that_does_not_answer_is_given_up() {
    let mut pool = Pool::new(&[("a.json", account("claude", "a"))]);
    pool.hold(true);
    pool.start();
    until("the read is under way", || pool.reads() == 1).await;
    pool.clock.expired.store(true, SeqCst);
    until("it ends", || {
        pool.error("a.json").contains("within 20 seconds")
    })
    .await;
}

#[tokio::test]
async fn models_that_come_and_go_are_taken_up() {
    let mut pool = Pool::new(&[("a.json", account("claude", "a"))]);
    pool.answer("a", 200, claude_list(&["claude-old", OPUS]));
    let list = json!({"account": "claude|email=a@example.test", "fetched_at": "2026-11-01T00:00:00Z",
        "models": [{"id": OPUS, "description": "Known before", "created": 5}]});
    std::fs::write(
        pool.cache(),
        json!({"format": 1, "lists": {"a.json": list}}).to_string(),
    )
    .unwrap();
    pool.start();
    until("the first list", || {
        pool.offers("a.json") == ["claude-old", OPUS]
    })
    .await;
    let first = json!({"data": [{"id": OPUS}], "has_more": true, "last_id": OPUS});
    pool.answer("a", 200, first);
    pool.provider.0.answers.lock().unwrap().insert(
        format!("a-token|{OPUS}"),
        (200, claude_list(&["claude-new"])),
    );
    pool.pass_time(INTERVAL);
    until("both pages of the second", || {
        pool.offers("a.json") == ["claude-new", OPUS]
    })
    .await;
    until("they are saved", || {
        pool.saved()["a.json"]["models"][1]["id"] == "claude-new"
    })
    .await;
    // What the provider does not say is kept from the earlier list.
    let opus = pool.saved()["a.json"]["models"][0].clone();
    assert_eq!(
        (&opus["description"], &opus["created"]),
        (&json!("Known before"), &json!(5))
    );
}

#[tokio::test]
async fn the_management_api_has_every_list_read_now() {
    let mut pool = Pool::new(&[
        ("a.json", account("claude", "a")),
        ("b.json", account("claude", "b")),
    ]);
    pool.answer("a", 200, claude_list(&[OPUS]));
    pool.answer("b", 200, claude_list(&[OPUS]));
    pool.start();
    until("both are served", || {
        pool.offers("a.json").len() + pool.offers("b.json").len() == 2
    })
    .await;
    let refresh = "live-models/refresh";
    assert_eq!(pool.ask("wrong", Method::POST, refresh).0, 401);
    assert_eq!(pool.ask(KEY, Method::GET, refresh).0, 404);
    some_passes().await;
    assert_eq!(pool.reads(), 2);

    pool.answer("a", 200, claude_list(&[SONNET]));
    assert_eq!(
        pool.ask(KEY, Method::POST, refresh),
        (202, json!({"started": true}))
    );
    until("a's new list is served", || {
        pool.offers("a.json") == [SONNET]
    })
    .await;
    until("both were read", || pool.reads() == 4).await;

    // One asked for while lists are being read reads them once more afterwards.
    some_passes().await;
    pool.hold(true);
    pool.ask(KEY, Method::POST, refresh);
    until("both are being read", || pool.reads() == 6).await;
    for _ in 0..3 {
        assert_eq!(pool.ask(KEY, Method::POST, refresh).0, 202);
    }
    some_passes().await;
    assert_eq!(pool.reads(), 6);
    pool.hold(false);
    until("both are read again", || pool.reads() == 8).await;
    some_passes().await;
    assert_eq!(pool.reads(), 8);
}

#[tokio::test]
async fn without_the_setting_the_file_is_only_read() {
    let mut pool = Pool::new(&[("a.json", account("claude", "a"))]);
    let list = |account: &str| json!({"account": format!("claude|email={account}@example.test"), "models": [{"id": OPUS}]});
    let text =
        json!({"format": 1, "lists": {"a.json": list("a"), "gone.json": list("gone")}}).to_string();
    std::fs::write(pool.cache(), &text).unwrap();
    pool.load(HostConfig {
        model_lists: ModelListConfig::default(),
        ..pool.config()
    });
    pool.keep();
    let refused = (409, json!({"error": "live model lists are not running"}));
    assert_eq!(pool.ask(KEY, Method::POST, "live-models/refresh"), refused);
    pool.pass_time(INTERVAL * 2);
    some_passes().await;
    assert_eq!(
        (pool.reads(), pool.offers("a.json")),
        (0, vec![OPUS.to_string()])
    );
    assert_eq!(std::fs::read_to_string(pool.cache()).unwrap(), text);
}

#[tokio::test]
async fn a_restart_begins_with_the_saved_lists() {
    let mut pool = Pool::new(&[("a.json", account("claude", "a"))]);
    pool.answer("a", 200, claude_list(&[OPUS]));
    for broken in ["{", r#"{"format": 2, "lists": {}}"#] {
        std::fs::write(pool.cache(), broken).unwrap();
        pool.start();
        until("the broken file is replaced", || {
            let data = std::fs::read(pool.cache()).unwrap();
            serde_json::from_slice::<Value>(&data)
                .is_ok_and(|file| file["lists"]["a.json"]["models"][0]["id"] == OPUS)
        })
        .await;
    }
    let mut names: Vec<_> = std::fs::read_dir(&pool.dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(
        names,
        ["auth", "live-models.json"],
        "no temporary file stays"
    );

    let before = pool.reads();
    pool.load(pool.config());
    assert_eq!(
        (pool.offers("a.json"), pool.reads()),
        (vec![OPUS.to_string()], before)
    );
    // Another account in the file since then has no part in it.
    pool.write("a.json", account("claude", "other"));
    pool.load(pool.config());
    assert!(pool.offers("a.json").is_empty());
}

#[tokio::test]
async fn lists_of_accounts_that_are_gone_or_disabled_are_forgotten() {
    let mut pool = Pool::new(&[
        ("a.json", account("claude", "a")),
        ("b.json", account("claude", "b")),
    ]);
    pool.answer("a", 200, claude_list(&[OPUS]));
    pool.answer("b", 200, claude_list(&[SONNET]));
    pool.start();
    until("both are saved", || {
        pool.saved()
            .as_object()
            .is_some_and(|lists| lists.len() == 2)
    })
    .await;
    std::fs::remove_file(pool.dir.join("auth/b.json")).unwrap();
    until("b is forgotten", || pool.saved().get("b.json").is_none()).await;
    let mut disabled = account("claude", "a");
    disabled["disabled"] = json!(true);
    pool.write("a.json", disabled);
    until("a is forgotten", || pool.saved() == json!({})).await;
    let reads = pool.reads();
    pool.pass_time(INTERVAL);
    some_passes().await;
    assert_eq!(pool.reads(), reads);

    pool.write("a.json", account("claude", "a"));
    until("a is served again", || pool.offers("a.json") == [OPUS]).await;
}

#[tokio::test]
async fn a_file_that_cannot_be_written_is_tried_again() {
    let mut pool = Pool::new(&[("a.json", account("claude", "a"))]);
    pool.answer("a", 200, claude_list(&[OPUS]));
    std::fs::create_dir_all(pool.cache().join("in the way")).unwrap();
    pool.start();
    until("the list is served all the same", || {
        pool.offers("a.json") == [OPUS]
    })
    .await;
    some_passes().await;
    assert!(pool.cache().is_dir());
    std::fs::remove_dir_all(pool.cache()).unwrap();
    until("it is saved", || {
        pool.saved()["a.json"]["models"][0]["id"] == OPUS
    })
    .await;
    assert_eq!(pool.reads(), 1);
}

#[tokio::test]
async fn an_account_without_an_identity_is_served_but_not_saved() {
    let anonymous = json!({"type": "claude", "access_token": "a-token"});
    let mut pool = Pool::new(&[("a.json", anonymous), ("b.json", account("claude", "b"))]);
    pool.answer("a", 200, claude_list(&[OPUS]));
    pool.answer("b", 200, claude_list(&[OPUS]));
    pool.start();
    until("both are served", || {
        pool.offers("a.json").len() + pool.offers("b.json").len() == 2
    })
    .await;
    until("b is saved", || pool.saved().get("b.json").is_some()).await;
    some_passes().await;
    assert!(pool.saved().get("a.json").is_none());
}
