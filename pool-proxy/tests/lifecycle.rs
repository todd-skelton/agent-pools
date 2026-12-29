//! The running host: credential files that come, change and go, due tokens, and refused ones.
//! Every credential is made up, and no provider is contacted.

use std::collections::{BTreeSet, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http::{header, HeaderMap, Method, StatusCode};
use pool_proxy::account_runtime::{format_time, Millis, RefreshFailureCode};
use pool_proxy::host::{Host, HostConfig};
use pool_proxy::management::ManagementRequest;
use pool_proxy::service::{
    ClientRequest, Clock, Protocol, Transport, TransportError, UpstreamBody, UpstreamRequest,
    UpstreamResponse,
};
use pool_proxy::token_refresh::RefreshConfig;
use serde_json::{json, Value};

const NOW: Millis = 1_794_000_000_000;
const HOUR: Millis = 3_600_000;
const OPUS: &str = "claude-opus-5-5";
const SOL: &str = "gpt-6-sol";
const KEY: &str = "fixture-management-key";

/// Stands still. Short waits take 2 ms, and time limits never run out.
struct FakeClock;

impl Clock for FakeClock {
    fn now(&self) -> Millis {
        NOW
    }

    fn sleep(&self, wait: Millis) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        if wait >= 15_000 {
            return Box::pin(std::future::pending());
        }
        Box::pin(tokio::time::sleep(Duration::from_millis(2)))
    }
}

/// Plays every provider. It takes any access token that is not in `refused`.
#[derive(Clone, Default)]
struct Provider(Arc<Script>);

#[derive(Default)]
struct Script {
    refused: Mutex<BTreeSet<String>>,
    /// Answers to token requests.
    grants: Mutex<VecDeque<(u16, Value)>>,
    /// Token requests wait while this is set.
    held: AtomicBool,
    /// `token` for a token request, else the access token of a model request.
    sent: Mutex<Vec<String>>,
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
        let script = &self.0;
        let (status, body) = if request.url.ends_with("/oauth/token") {
            script.sent.lock().unwrap().push("token".into());
            while script.held.load(SeqCst) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            script
                .grants
                .lock()
                .unwrap()
                .pop_front()
                .expect("an unexpected token request")
        } else if request.url.ends_with("/oauth/profile") {
            (500, json!({}))
        } else {
            let bearer = request.headers[header::AUTHORIZATION].to_str().unwrap();
            let token = bearer.strip_prefix("Bearer ").unwrap().to_string();
            script.sent.lock().unwrap().push(token.clone());
            if script.refused.lock().unwrap().contains(&token) {
                (
                    401,
                    json!({"type": "error", "error": {"type": "authentication_error", "message": "refused"}}),
                )
            } else {
                (
                    200,
                    json!({"id": "msg_1", "type": "message", "role": "assistant", "content": []}),
                )
            }
        };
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
    host: Arc<Host<Provider>>,
    provider: Provider,
    keeper: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Pool {
    fn drop(&mut self) {
        if let Some(keeper) = &self.keeper {
            keeper.abort();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn list(account: &str, model: &str) -> Value {
    json!({"account": account, "fetched_at": "2026-12-27T00:00:00Z", "models": [{"id": model}]})
}

/// Two Claude accounts, `a.json` first, whose tokens are valid and not due.
fn pool(owner: bool) -> Pool {
    pool_with(
        owner,
        &[
            ("a.json", claude("one", "a-old", 8)),
            ("b.json", claude("two", "b-old", 8)),
        ],
    )
}

fn pool_with(owner: bool, files: &[(&str, Value)]) -> Pool {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let name = format!(
        "pool-proxy-lifecycle-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, SeqCst)
    );
    let dir = std::env::temp_dir().join(name);
    std::fs::create_dir_all(dir.join("auth")).unwrap();
    for (name, file) in files {
        std::fs::write(dir.join("auth").join(name), file.to_string()).unwrap();
    }
    let lists = json!({
        "a.json": list("claude|account_uuid=one", OPUS),
        "b.json": list("claude|account_uuid=two", OPUS),
        "c.json": list("codex|account_id=second|email=second@example.test", SOL),
    });
    std::fs::write(
        dir.join("live-models.json"),
        json!({"format": 1, "lists": lists}).to_string(),
    )
    .unwrap();
    let mut config = HostConfig::new(dir.join("auth"), dir.join("live-models.json"));
    assert_eq!(config.refresh, RefreshConfig { owner: false });
    config.refresh.owner = owner;
    let provider = Provider::default();
    let host =
        Arc::new(Host::with_transport(config, provider.clone(), Arc::new(FakeClock)).unwrap());
    Pool {
        dir,
        host,
        provider,
        keeper: None,
    }
}

/// `hours` is how long the access token lasts. Claude's are due four hours before their end.
fn claude(uuid: &str, token: &str, hours: Millis) -> Value {
    json!({
        "type": "claude", "access_token": token, "refresh_token": format!("{token}-refresh"),
        "account_uuid": uuid, "expired": format_time(NOW + hours * HOUR), "future": {"kept": true},
    })
}

fn codex(account: &str) -> Value {
    json!({"type": "codex", "access_token": "c-token", "account_id": account, "email": format!("{account}@example.test")})
}

fn grant(token: &str) -> (u16, Value) {
    (
        200,
        json!({"access_token": token, "refresh_token": format!("{token}-refresh"), "expires_in": 28800}),
    )
}

impl Pool {
    fn keep(&mut self) {
        self.keeper = Some(tokio::spawn(self.host.clone().keep_accounts()));
    }

    fn grants(&self, grants: impl IntoIterator<Item = (u16, Value)>) {
        self.provider.0.grants.lock().unwrap().extend(grants);
    }

    fn refuse(&self, tokens: &[&str]) {
        *self.provider.0.refused.lock().unwrap() = tokens.iter().map(|t| t.to_string()).collect();
    }

    fn sent(&self) -> Vec<String> {
        self.provider.0.sent.lock().unwrap().clone()
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join("auth").join(name)
    }

    fn write(&self, name: &str, file: Value) {
        // Renamed into place, as every writer of these files does.
        let temp = self.dir.join("new");
        std::fs::write(&temp, file.to_string()).unwrap();
        std::fs::rename(temp, self.path(name)).unwrap();
    }

    fn file(&self, name: &str) -> Value {
        serde_json::from_slice(&std::fs::read(self.path(name)).unwrap()).unwrap()
    }

    fn token(&self, id: &str) -> Option<String> {
        let runtime = self.host.service().runtime();
        runtime
            .account(id)?
            .profile
            .credential
            .token()
            .map(String::from)
    }

    async fn ask(&self) -> u16 {
        let body = json!({"model": OPUS, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]});
        let request = ClientRequest {
            protocol: Protocol::Claude,
            headers: HeaderMap::new(),
            body: body.to_string().into_bytes(),
            session: None,
            caller: None,
        };
        self.host.service().handle(request).await.status.as_u16()
    }

    fn models(&self) -> Vec<String> {
        let answer = self.host.models().answer(&HeaderMap::new(), None).unwrap();
        answer["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|model| model["id"].as_str().unwrap().into())
            .collect()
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

/// Long enough for several passes over the files.
async fn some_passes() {
    tokio::time::sleep(Duration::from_millis(150)).await;
}

#[tokio::test]
async fn a_due_token_is_refreshed_and_saved() {
    let mut pool = pool_with(
        true,
        &[
            ("a.json", claude("one", "a-old", 1)),
            ("b.json", claude("two", "b-old", 8)),
        ],
    );
    pool.grants([grant("a-new")]);
    pool.keep();
    until("the new token is in use", || {
        pool.token("a.json").as_deref() == Some("a-new")
    })
    .await;
    some_passes().await;
    assert_eq!(pool.sent(), ["token"], "b is not due, and a only once");
    let file = pool.file("a.json");
    assert_eq!(
        (&file["access_token"], &file["refresh_token"]),
        (&json!("a-new"), &json!("a-new-refresh"))
    );
    assert_eq!(file["future"], json!({"kept": true}));
    assert_eq!(pool.ask().await, 200);
    assert_eq!(pool.sent(), ["token", "a-new"]);
}

#[tokio::test]
async fn without_ownership_only_changed_files_are_taken_up() {
    let mut pool = pool_with(false, &[("a.json", claude("one", "a-old", 1))]);
    pool.keep();
    some_passes().await;
    assert_eq!(pool.token("a.json").as_deref(), Some("a-old"));
    pool.write("a.json", claude("one", "a-other", 1));
    until("the file's token is in use", || {
        pool.token("a.json").as_deref() == Some("a-other")
    })
    .await;
    assert_eq!(pool.ask().await, 200);
    assert_eq!(pool.sent(), ["a-other"]);
}

#[tokio::test]
async fn a_failed_scheduled_refresh_waits_before_the_next() {
    let mut pool = pool_with(true, &[("a.json", claude("one", "a-old", 1))]);
    pool.grants([(400, json!({"error": "temporarily_odd"}))]);
    pool.keep();
    until("the failure is recorded", || {
        pool.host
            .service()
            .runtime()
            .account("a.json")
            .unwrap()
            .refresh_failure
            .is_some()
    })
    .await;
    some_passes().await;
    assert_eq!(pool.sent(), ["token"]);
    assert_eq!(pool.ask().await, 200, "the old token still works");
}

#[tokio::test]
async fn a_refused_token_is_replaced_and_the_same_account_tried_again() {
    let pool = pool(true);
    pool.refuse(&["a-old"]);
    pool.grants([grant("a-new")]);
    assert_eq!(tokio::join!(pool.ask(), pool.ask()), (200, 200));
    let sent = pool.sent();
    assert_eq!(
        sent.iter().filter(|request| *request == "token").count(),
        1,
        "{sent:?}"
    );
    assert!(!sent.contains(&"b-old".to_string()), "{sent:?}");
    assert_eq!(pool.file("a.json")["access_token"], "a-new");
    let runtime = pool.host.service().runtime();
    assert_eq!(runtime.account("a.json").unwrap().block(OPUS, NOW), None);
}

#[tokio::test]
async fn an_account_that_refuses_its_new_token_too_is_left_for_another() {
    let pool = pool(true);
    pool.refuse(&["a-old", "a-new"]);
    pool.grants([grant("a-new")]);
    assert_eq!(pool.ask().await, 200);
    assert_eq!(pool.sent(), ["a-old", "token", "a-new", "b-old"]);
    assert_eq!(pool.ask().await, 200);
    assert_eq!(pool.sent()[4..], ["b-old"], "a cools");
}

#[tokio::test]
async fn a_refused_login_is_not_tried_again() {
    let mut pool = pool(true);
    pool.refuse(&["a-old"]);
    pool.grants([(400, json!({"error": "invalid_grant"}))]);
    assert_eq!(pool.ask().await, 200);
    pool.keep();
    some_passes().await;
    assert_eq!(pool.ask().await, 200);
    assert_eq!(pool.sent(), ["a-old", "token", "b-old", "b-old"]);
    let failure = pool
        .host
        .service()
        .runtime()
        .account("a.json")
        .unwrap()
        .refresh_failure
        .clone()
        .unwrap();
    assert_eq!(failure.code, RefreshFailureCode::ReauthRequired);

    pool.write("a.json", claude("one", "a-login", 8));
    until("the new login is in use", || {
        pool.token("a.json").as_deref() == Some("a-login")
    })
    .await;
    assert_eq!(pool.ask().await, 200);
    assert_eq!(pool.sent()[4..], ["a-login"]);
}

#[tokio::test]
async fn without_ownership_a_refused_token_is_replaced_only_from_the_file() {
    let pool = pool(false);
    pool.refuse(&["a-old", "a-other"]);
    pool.write("a.json", claude("one", "a-other", 8));
    assert_eq!(pool.ask().await, 200);
    assert_eq!(pool.sent(), ["a-old", "a-other", "b-old"]);
}

#[tokio::test]
async fn accounts_and_listings_follow_the_files() {
    let mut pool = pool_with(
        false,
        &[
            ("a.json", claude("one", "a-old", 8)),
            ("c.json", codex("First")),
        ],
    );
    let management = pool.host.management(KEY).unwrap();
    let headers = HeaderMap::from_iter([(
        header::AUTHORIZATION,
        format!("Bearer {KEY}").parse().unwrap(),
    )]);
    let listing = |id: &str| {
        let (peer, method) = ([127, 0, 0, 1].into(), &Method::GET);
        let request = ManagementRequest {
            peer,
            method,
            path: "/v0/management/auth-files",
            headers: &headers,
            body: b"",
        };
        let answer = management
            .answer(pool.host.service(), &request, NOW)
            .unwrap();
        answer.body["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|file| file["id"] == id)
            .cloned()
    };
    let chatgpt_id =
        |id: &str| listing(id).map(|file| file["id_token"]["chatgpt_account_id"].clone());
    assert_eq!(pool.models(), [OPUS]);
    assert_eq!(chatgpt_id("c.json"), Some(json!("First")));
    pool.keeper = Some(tokio::spawn(pool.host.clone().keep_accounts()));

    // Another account in the same file, which the model list on disk was read for.
    pool.write("c.json", codex("Second"));
    until("the listing names the other account", || {
        chatgpt_id("c.json") == Some(json!("Second"))
    })
    .await;
    assert_eq!(pool.models(), [OPUS, SOL]);
    assert!(pool
        .host
        .service()
        .runtime()
        .account("c.json")
        .unwrap()
        .profile
        .models
        .contains(SOL));
    assert_eq!(listing("c.json").unwrap()["email"], "Second@example.test");

    pool.write("b.json", claude("two", "b-old", 8));
    until("the new file is an account", || {
        listing("b.json").is_some_and(|file| file["live_models"]["models"] == 1)
    })
    .await;

    std::fs::remove_file(pool.path("a.json")).unwrap();
    std::fs::remove_file(pool.path("b.json")).unwrap();
    until("the accounts are gone", || {
        listing("a.json").is_none() && listing("b.json").is_none()
    })
    .await;
    until("their models are gone", || pool.models() == [SOL]).await;
    assert_eq!(pool.ask().await, 503);

    // A file that comes back is an account again, and later changes to it are seen.
    pool.write("a.json", claude("one", "a-back", 8));
    until("the account is back", || {
        pool.token("a.json").as_deref() == Some("a-back")
    })
    .await;
    pool.write("a.json", claude("one", "a-later", 8));
    until("its change is seen", || {
        pool.token("a.json").as_deref() == Some("a-later")
    })
    .await;
    assert_eq!(pool.ask().await, 200);
}

#[tokio::test]
async fn a_broken_file_removes_no_account() {
    let mut pool = pool(false);
    pool.keep();
    std::fs::write(pool.path("a.json"), "{").unwrap();
    some_passes().await;
    assert_eq!(pool.token("a.json").as_deref(), Some("a-old"));
}

#[tokio::test]
async fn closing_waits_for_a_running_refresh_and_starts_no_other() {
    let mut pool = pool_with(true, &[("a.json", claude("one", "a-old", 1))]);
    pool.grants([grant("a-new")]);
    pool.provider.0.held.store(true, SeqCst);
    pool.keep();
    until("the token request is sent", || pool.sent() == ["token"]).await;
    pool.keeper.take().unwrap().abort();

    let host = pool.host.clone();
    let closing = tokio::spawn(async move { host.close().await });
    some_passes().await;
    assert!(!closing.is_finished());
    pool.provider.0.held.store(false, SeqCst);
    assert_eq!(closing.await.unwrap(), Vec::<String>::new());
    assert_eq!(pool.file("a.json")["access_token"], "a-new");

    pool.refuse(&["a-new"]);
    assert_eq!(pool.ask().await, 401);
    assert_eq!(pool.sent(), ["token", "a-new"]);
}
