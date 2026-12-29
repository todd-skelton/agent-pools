//! Token refresh against scripted providers and real credential files. No provider is contacted:
//! the one test with a real HTTP client sends everything to a loopback server.

use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use pool_proxy::account_runtime::{
    format_time, parse_time, Account, AccountRuntime, Millis, RefreshFailureCode, RuntimeConfig,
    RuntimeError,
};
use pool_proxy::config::{load_credentials, LoadedCredential};
use pool_proxy::credential_store::{CredentialStore, StoreError};
use pool_proxy::reqwest_transport::{ReqwestBody, ReqwestTransport};
use pool_proxy::service::{
    Clock, Transport, TransportError, UpstreamBody, UpstreamRequest, UpstreamResponse,
};
use pool_proxy::token_refresh::{
    next_refresh_at, RefreshConfig, RefreshHost, Refresher, TokenError,
};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const NOW: Millis = 1_794_000_000_000;
const HOUR: Millis = 3_600_000;
const ID: &str = "a.json";
const OLD: &str = "old-access";
const GRANT: &str = "old-refresh+/=&secret";
const OWNER: RefreshConfig = RefreshConfig { owner: true };

// --- Fakes ---

enum Reply {
    Answer(u16, HeaderMap, String),
    Unreachable(String),
    /// Never answers.
    Silent,
}

fn answer(status: u16, body: Value) -> Reply {
    Reply::Answer(status, HeaderMap::new(), body.to_string())
}

#[derive(Default)]
struct Script {
    replies: Mutex<VecDeque<Reply>>,
    sent: Mutex<Vec<UpstreamRequest>>,
    /// Answers wait while this is set.
    held: AtomicBool,
}

impl Script {
    fn sent(&self) -> Vec<UpstreamRequest> {
        self.sent.lock().unwrap().clone()
    }

    async fn wait_for_request(&self) {
        while self.sent().is_empty() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    fn hold(&self) {
        self.held.store(true, SeqCst);
    }

    fn release(&self) {
        self.held.store(false, SeqCst);
    }
}

struct FakeTransport(Arc<Script>);
struct FakeBody(Option<Vec<u8>>);

impl Transport for FakeTransport {
    type Body = FakeBody;

    async fn send(
        &self,
        request: UpstreamRequest,
    ) -> Result<UpstreamResponse<FakeBody>, TransportError> {
        self.0.sent.lock().unwrap().push(request);
        while self.0.held.load(SeqCst) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let reply = self
            .0
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("an unscripted request");
        match reply {
            Reply::Silent => std::future::pending().await,
            Reply::Unreachable(why) => Err(TransportError(why)),
            Reply::Answer(status, headers, body) => Ok(UpstreamResponse {
                status: StatusCode::from_u16(status).unwrap(),
                headers,
                body: FakeBody(Some(body.into_bytes())),
            }),
        }
    }
}

impl UpstreamBody for FakeBody {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        Ok(self.0.take())
    }
}

/// Waits between attempts pass at once. Time limits, all 15 seconds or more, never run out unless
/// `impatient`.
struct FakeClock {
    now: AtomicI64,
    waits: Mutex<Vec<Millis>>,
    impatient: bool,
}

impl Clock for FakeClock {
    fn now(&self) -> Millis {
        self.now.load(SeqCst)
    }

    fn sleep(&self, wait: Millis) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        if wait >= 15_000 {
            return if self.impatient {
                Box::pin(std::future::ready(()))
            } else {
                Box::pin(std::future::pending())
            };
        }
        self.waits.lock().unwrap().push(wait);
        self.now.fetch_add(wait, SeqCst);
        Box::pin(std::future::ready(()))
    }
}

struct State {
    runtime: Mutex<AccountRuntime>,
    files: Mutex<Vec<LoadedCredential>>,
    failed_saves: Mutex<Vec<StoreError>>,
}

struct Host(Arc<State>);

impl RefreshHost for Host {
    fn runtime(&self) -> MutexGuard<'_, AccountRuntime> {
        self.0.runtime.lock().unwrap()
    }

    fn file_changed(&self, file: &LoadedCredential) {
        self.0.files.lock().unwrap().push(file.clone());
    }

    fn save_failed(&self, account_id: &str, error: &StoreError) {
        assert_eq!(account_id, ID);
        self.0.failed_saves.lock().unwrap().push(error.clone());
    }
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Pool<T> {
    refresher: Refresher<T, Host>,
    state: Arc<State>,
    script: Arc<Script>,
    clock: Arc<FakeClock>,
    dir: TempDir,
}

fn pool_with<T: Transport + 'static>(
    file: Value,
    config: RefreshConfig,
    impatient: bool,
    transport: impl FnOnce(Arc<Script>) -> T,
    replies: Vec<Reply>,
) -> Pool<T> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let name = format!(
        "pool-proxy-refresh-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, SeqCst)
    );
    let dir = TempDir(std::env::temp_dir().join(name));
    std::fs::create_dir(&dir.0).unwrap();
    std::fs::write(dir.0.join(ID), file.to_string()).unwrap();

    let loaded = load_credentials(&dir.0).unwrap().credentials;
    let mut runtime = AccountRuntime::new(RuntimeConfig::default());
    let mut profile = loaded[0].profile.clone();
    profile.models.insert("claude-opus-5-5".into());
    runtime.upsert(profile, NOW);
    let state = Arc::new(State {
        runtime: Mutex::new(runtime),
        files: Mutex::default(),
        failed_saves: Mutex::default(),
    });
    let script = Arc::new(Script {
        replies: Mutex::new(replies.into()),
        ..Default::default()
    });
    let clock = Arc::new(FakeClock {
        now: AtomicI64::new(NOW),
        waits: Mutex::default(),
        impatient,
    });
    let store = Arc::new(CredentialStore::new(&loaded));
    let refresher = Refresher::new(
        config,
        transport(script.clone()),
        clock.clone(),
        store,
        Host(state.clone()),
    );
    Pool {
        refresher,
        state,
        script,
        clock,
        dir,
    }
}

fn pool(file: Value, replies: Vec<Reply>) -> Pool<FakeTransport> {
    pool_with(file, OWNER, false, FakeTransport, replies)
}

impl<T: Transport + 'static> Pool<T> {
    async fn refresh(&self) -> Result<String, TokenError> {
        self.refresh_after(OLD).await
    }

    async fn refresh_after(&self, used: &str) -> Result<String, TokenError> {
        self.refresher
            .refresh(ID, used)
            .await
            .map(|credential| credential.token().unwrap().to_string())
    }

    /// Refresh, and run `meanwhile` once the provider has the request but has not answered.
    async fn refresh_during(&self, meanwhile: impl FnOnce()) -> Result<String, TokenError> {
        self.script.hold();
        let work = async {
            self.script.wait_for_request().await;
            meanwhile();
            self.script.release();
        };
        tokio::join!(self.refresh(), work).0
    }

    fn account(&self) -> Account {
        self.state
            .runtime
            .lock()
            .unwrap()
            .account(ID)
            .unwrap()
            .clone()
    }

    fn token(&self) -> String {
        self.account().profile.credential.token().unwrap().into()
    }

    fn path(&self) -> PathBuf {
        self.dir.0.join(ID)
    }

    fn file(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.path()).unwrap()).unwrap()
    }

    fn edit(&self, fields: Value) {
        std::fs::write(self.path(), with(self.file(), fields).to_string()).unwrap();
    }

    /// Make writes fail with a directory where the temporary file goes.
    fn block_writes(&self) {
        std::fs::create_dir(self.dir.0.join(".a.json.tmp")).unwrap();
    }

    fn allow_writes(&self) {
        std::fs::remove_dir(self.dir.0.join(".a.json.tmp")).unwrap();
    }
}

fn with(mut file: Value, fields: Value) -> Value {
    file.as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    file
}

fn claude() -> Value {
    json!({
        "type": "claude", "access_token": OLD, "refresh_token": GRANT, "email": "a@example.test",
        "account_uuid": "acct-1", "organization_uuid": "org-1", "expired": format_time(NOW + HOUR),
        "priority": 3, "future": { "x": [1, null] },
    })
}

fn codex() -> Value {
    json!({
        "type": "codex", "access_token": OLD, "refresh_token": GRANT, "id_token": "old-id",
        "account_id": "chatgpt-1", "email": "a@example.test", "expired": format_time(NOW + HOUR),
    })
}

fn login() -> Value {
    json!({ "access_token": "login-access", "refresh_token": "login-refresh" })
}

fn tokens() -> Reply {
    answer(
        200,
        json!({ "access_token": "new-access", "refresh_token": "new-refresh", "expires_in": 28800 }),
    )
}

fn no_profile() -> Reply {
    answer(500, json!({}))
}

fn refused() -> Reply {
    answer(
        400,
        json!({ "error": "invalid_grant", "error_description": format!("bad {GRANT}") }),
    )
}

fn failure(error: TokenError) -> RuntimeError {
    assert!(
        !format!("{error} {error:?}").contains("secret"),
        "{error:?}"
    );
    let TokenError::Failed(error) = error else {
        panic!("{error:?}")
    };
    error
}

// --- Requests and answers ---

#[tokio::test]
async fn claude_gets_its_own_request_and_the_file_the_answer() {
    let profile = json!({
        "account": { "uuid": "acct-1", "email": "a@example.test" },
        "organization": { "uuid": "org-1", "name": "Example" },
    });
    let pool = pool(claude(), vec![tokens(), answer(200, profile)]);
    assert_eq!(pool.refresh().await.unwrap(), "new-access");

    let sent = pool.script.sent();
    assert_eq!(
        (&sent[0].method, sent[0].url.as_str()),
        (&Method::POST, "https://platform.claude.com/v1/oauth/token")
    );
    let expected = concat!(
        r#"{"client_id":"9d1c250a-e61b-44d9-88ed-5944d1962f5e","grant_type":"refresh_token","#,
        r#""refresh_token":"old-refresh+/=&secret","scope":"user:profile user:inference "#,
        r#"user:sessions:claude_code user:mcp_servers user:file_upload"}"#
    );
    assert_eq!(String::from_utf8_lossy(&sent[0].body), expected);
    assert_eq!(
        (&sent[1].method, sent[1].url.as_str()),
        (&Method::GET, "https://api.anthropic.com/api/oauth/profile")
    );
    for request in &sent {
        assert_eq!(
            request.headers["accept"],
            "application/json, text/plain, */*"
        );
        assert_eq!(request.headers["content-type"], "application/json");
        assert_eq!(request.headers["user-agent"], "axios/1.15.2");
        assert_eq!(request.headers["connection"], "close");
    }
    assert!(!sent[0].headers.contains_key("authorization"));
    assert_eq!(sent[1].headers["authorization"], "Bearer new-access");
    assert_eq!(sent[1].headers["cache-control"], "no-cache");

    let expected = with(
        claude(),
        json!({
            "access_token": "new-access", "refresh_token": "new-refresh", "expired": format_time(NOW + 8 * HOUR),
            "last_refresh": format_time(NOW), "organization_name": "Example",
        }),
    );
    assert_eq!(pool.file(), expected);
    let account = pool.account();
    assert_eq!(
        (account.profile.priority, account.profile.models.len()),
        (3, 1)
    );
    assert_eq!(
        pool.state
            .files
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .profile
            .credential,
        account.profile.credential
    );
}

#[tokio::test]
async fn codex_gets_a_form_and_the_file_the_claims() {
    let auth = json!({ "chatgpt_account_id": "chatgpt-2" });
    let claims = json!({ "email": "b@example.test", "https://api.openai.com/auth": auth });
    let id_token = format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(claims.to_string()));
    let reply = json!({ "access_token": "new-access", "refresh_token": "new-refresh", "id_token": id_token, "expires_in": 60 });
    let pool = pool(codex(), vec![answer(200, reply)]);
    assert_eq!(pool.refresh().await.unwrap(), "new-access");

    let sent = pool.script.sent();
    assert_eq!(
        (sent.len(), sent[0].url.as_str()),
        (1, "https://auth.openai.com/oauth/token")
    );
    assert_eq!(
        sent[0].headers["content-type"],
        "application/x-www-form-urlencoded"
    );
    assert_eq!(sent[0].headers["accept"], "application/json");
    let expected = "client_id=app_EMoamEEZ73f0CkXaXp7hrann&grant_type=refresh_token&\
                    refresh_token=old-refresh%2B%2F%3D%26secret&scope=openid+profile+email";
    assert_eq!(String::from_utf8_lossy(&sent[0].body), expected);
    let file = pool.file();
    assert_eq!(
        (&file["account_id"], &file["email"]),
        (&json!("chatgpt-2"), &json!("b@example.test"))
    );
    assert_eq!(
        (&file["id_token"], &file["type"]),
        (&json!(id_token), &json!("codex"))
    );
}

#[tokio::test]
async fn what_an_answer_leaves_out_keeps_its_old_value() {
    let sparse = || {
        answer(
            200,
            json!({ "access_token": "new-access", "refresh_token": " ", "id_token": "" }),
        )
    };
    for (file, replies) in [
        (claude(), vec![sparse(), no_profile()]),
        (codex(), vec![sparse()]),
    ] {
        let pool = pool(file.clone(), replies);
        pool.refresh().await.unwrap();
        let times = json!({ "access_token": "new-access", "expired": null, "last_refresh": format_time(NOW) });
        assert_eq!(pool.file(), with(file, times));
        assert_eq!(
            pool.account().profile.credential.access_token_expires_at(),
            None
        );
    }
}

/// Sends every request to a loopback server instead of the provider.
struct Loopback(ReqwestTransport, String);

impl Transport for Loopback {
    type Body = ReqwestBody;

    async fn send(
        &self,
        mut request: UpstreamRequest,
    ) -> Result<UpstreamResponse<ReqwestBody>, TransportError> {
        request.url = self.1.clone();
        self.0.send(request).await
    }
}

#[tokio::test]
async fn the_real_client_sends_the_same_request() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/oauth/token", listener.local_addr().unwrap());
    let client = ReqwestTransport::new(ReqwestTransport::client_builder().build().unwrap());
    let pool = pool_with(codex(), OWNER, false, |_| Loopback(client, url), vec![]);
    let serve = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"scope=openid+profile+email") {
            assert_ne!(stream.read_buf(&mut request).await.unwrap(), 0, "cut off");
        }
        let body = r#"{"access_token":"new-access","expires_in":60}"#;
        let answer = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(answer.as_bytes()).await.unwrap();
        String::from_utf8(request).unwrap()
    };
    let both = async { tokio::join!(pool.refresh(), serve) };
    let (refreshed, request) = tokio::time::timeout(Duration::from_secs(10), both)
        .await
        .expect("no exchange");
    assert_eq!(refreshed.unwrap(), "new-access");
    assert!(
        request.starts_with("POST /v1/oauth/token HTTP/1.1\r\n"),
        "{request}"
    );
    assert!(
        request.contains("\r\ncontent-type: application/x-www-form-urlencoded\r\n"),
        "{request}"
    );
    assert_eq!(request.matches("accept-encoding: identity").count(), 1);
}

// --- Failures ---

#[tokio::test]
async fn a_refused_grant_is_used_once_until_there_is_a_new_login() {
    for file in [claude(), codex()] {
        let pool = pool(file, vec![refused()]);
        let error = failure(pool.refresh().await.unwrap_err());
        assert_eq!(
            (error.http_status, error.code.as_str()),
            (400, "invalid_grant")
        );
        assert_eq!(
            error.message,
            "token refresh failed with status 400: invalid_grant"
        );
        let account = pool.account();
        assert_eq!(
            account.refresh_failure.as_ref().unwrap().code,
            RefreshFailureCode::ReauthRequired
        );
        assert_eq!(next_refresh_at(&account), None);

        pool.clock.now.fetch_add(24 * HOUR, SeqCst);
        assert_eq!(
            pool.refresh().await.unwrap_err(),
            TokenError::ReauthRequired
        );

        pool.edit(login());
        pool.refresher.sync(ID).await.unwrap();
        assert!(pool.account().refresh_failure.is_none());
        assert!(next_refresh_at(&pool.account()).is_some());
        assert_eq!(pool.refresh().await.unwrap(), "login-access");
        assert_eq!(pool.script.sent().len(), 1);
    }
}

#[tokio::test]
async fn claude_retries_only_server_errors_and_lost_replies() {
    let replies = vec![
        answer(503, json!({})),
        Reply::Unreachable("reset".into()),
        tokens(),
        no_profile(),
    ];
    let recovers = pool(claude(), replies);
    assert_eq!(recovers.refresh().await.unwrap(), "new-access");
    assert_eq!(*recovers.clock.waits.lock().unwrap(), [1_000, 2_000]);

    let gives_up = pool(
        claude(),
        (0..3)
            .map(|_| answer(502, json!({ "error": GRANT })))
            .collect(),
    );
    let error = failure(gives_up.refresh().await.unwrap_err());
    assert_eq!(
        (error.http_status, error.message.as_str()),
        (502, "token refresh failed with status 502")
    );
    // The old token still works for an hour, so the account keeps serving.
    let account = gives_up.account();
    assert!(!account.unavailable);
    let until = account.next_refresh_after.unwrap();
    assert_eq!(
        gives_up.refresh().await.unwrap_err(),
        TokenError::WaitUntil(until)
    );
    assert_eq!(gives_up.script.sent().len(), 3);

    let forbidden = pool(
        claude(),
        vec![answer(
            403,
            json!({ "error": { "type": "permission_error" } }),
        )],
    );
    let error = failure(forbidden.refresh().await.unwrap_err());
    assert_eq!(
        (error.http_status, error.code.as_str()),
        (403, "permission_error")
    );
}

#[tokio::test]
async fn codex_retries_everything_but_a_refusal() {
    let recovers = pool(
        codex(),
        vec![answer(403, json!({})), answer(429, json!({})), tokens()],
    );
    assert_eq!(recovers.refresh().await.unwrap(), "new-access");

    let reused = pool(
        codex(),
        vec![answer(
            401,
            json!({ "error": { "code": "refresh_token_reused" } }),
        )],
    );
    failure(reused.refresh().await.unwrap_err());
    assert_eq!(
        reused.account().refresh_failure.unwrap().code,
        RefreshFailureCode::ReauthRequired
    );
}

#[tokio::test]
async fn a_refusal_after_a_lost_reply_says_what_probably_happened() {
    let pool = pool(
        claude(),
        vec![Reply::Unreachable("reset".into()), refused()],
    );
    let error = failure(pool.refresh().await.unwrap_err());
    assert!(
        error.message.contains("invalid_grant") && error.message.contains("reply was lost"),
        "{error:?}"
    );
    assert_eq!(
        pool.account().refresh_failure.unwrap().code,
        RefreshFailureCode::ReauthRequired
    );
}

#[tokio::test]
async fn unusable_answers_and_silence_are_retried_and_show_no_secret() {
    let unusable = vec![
        Reply::Answer(200, HeaderMap::new(), format!("<html>{GRANT}")),
        answer(200, json!({ "refresh_token": GRANT })),
        Reply::Unreachable(format!("closed while sending {GRANT}")),
    ];
    let error = failure(pool(claude(), unusable).refresh().await.unwrap_err());
    assert_eq!(
        (error.http_status, error.message.contains("[redacted]")),
        (0, true)
    );

    let silence = (0..3).map(|_| Reply::Silent).collect();
    let silent = pool_with(claude(), OWNER, true, FakeTransport, silence);
    let error = failure(silent.refresh().await.unwrap_err());
    assert!(
        error.message.ends_with("no answer within 60 seconds"),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_rate_limited_grant_waits_as_long_as_claude_says() {
    let now = parse_time("2026-11-06T21:20:00Z").unwrap();
    let cases = [
        ("retry-after", "90", 90_000),
        ("retry-after", "1", 5_000),
        ("retry-after", "9999", 300_000),
        ("retry-after", "Fri, 06 Nov 2026 21:21:40 GMT", 100_000),
        ("retry-after-ms", "7000", 7_000),
        ("x-other", "1", 5_000),
    ];
    for (name, value, wait) in cases {
        let headers =
            HeaderMap::from_iter([(name.parse().unwrap(), HeaderValue::from_static(value))]);
        let limited = Reply::Answer(
            429,
            headers,
            json!({ "error": { "type": "rate_limit_error" } }).to_string(),
        );
        // The access token runs out first, which would otherwise allow a refresh before the limit.
        let file = with(claude(), json!({ "expired": format_time(now + 1_000) }));
        let pool = pool(file, vec![limited, tokens(), no_profile()]);
        pool.clock.now.store(now, SeqCst);
        let error = failure(pool.refresh().await.unwrap_err());
        assert_eq!(
            (error.http_status, error.code.as_str(), error.retryable),
            (0, "rate_limit_error", false)
        );
        assert!(error.message.contains("status 429"));

        pool.clock.now.store(now + wait - 1, SeqCst);
        assert_eq!(
            pool.refresh().await.unwrap_err(),
            TokenError::WaitUntil(now + wait),
            "{name}: {value}"
        );
        pool.clock.now.store(now + wait, SeqCst);
        assert_eq!(pool.refresh().await.unwrap(), "new-access");
    }
}

// --- Several callers, several writers ---

#[tokio::test]
async fn simultaneous_callers_share_one_refresh_that_outlives_them() {
    let pool = pool(claude(), vec![tokens(), no_profile()]);
    pool.script.hold();
    let refresher = pool.refresher.clone();
    let leaving = tokio::spawn(async move { refresher.refresh(ID, OLD).await });
    pool.script.wait_for_request().await;
    leaving.abort();
    let release = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        pool.script.release();
    };
    let (a, b, ()) = tokio::join!(pool.refresh(), pool.refresh(), release);
    assert_eq!(
        (a.unwrap(), b.unwrap()),
        ("new-access".into(), "new-access".into())
    );
    assert_eq!(pool.refresh().await.unwrap(), "new-access");
    // One for the tokens, one for the profile.
    assert_eq!(pool.script.sent().len(), 2);
}

#[tokio::test]
async fn changes_made_during_a_refresh_survive_it() {
    let settings = pool(claude(), vec![tokens(), no_profile()]);
    let refreshed = settings
        .refresh_during(|| settings.edit(json!({ "priority": 9 })))
        .await;
    assert_eq!(refreshed.unwrap(), "new-access");
    let file = settings.file();
    assert_eq!(
        (&file["priority"], &file["access_token"]),
        (&json!(9), &json!("new-access"))
    );
    settings.refresher.sync(ID).await.unwrap();
    assert_eq!(
        (settings.account().profile.priority, settings.token()),
        (9, "new-access".into())
    );

    // A new login wins, over new tokens for the old one and over the old one's refusal.
    for reply in [tokens(), refused()] {
        let pool = pool(claude(), vec![reply, no_profile()]);
        assert_eq!(
            pool.refresh_during(|| pool.edit(login())).await.unwrap(),
            "login-access"
        );
        assert_eq!(pool.file()["refresh_token"], "login-refresh");
        assert!(pool.account().refresh_failure.is_none());
    }
}

#[tokio::test]
async fn tokens_that_cannot_be_saved_are_used_and_saved_later() {
    let pool = pool(claude(), vec![tokens(), no_profile()]);
    pool.block_writes();
    assert_eq!(pool.refresh().await.unwrap(), "new-access");
    assert!(matches!(
        pool.state.failed_saves.lock().unwrap()[..],
        [StoreError::Write(_)]
    ));
    assert_eq!(
        (pool.token(), &pool.file()["access_token"]),
        ("new-access".into(), &json!(OLD))
    );

    // A change to the old file must not bring its tokens back.
    pool.edit(json!({ "priority": 9 }));
    pool.refresher.sync(ID).await.unwrap();
    assert_eq!(pool.token(), "new-access");
    assert_eq!(pool.refresher.shutdown().await, [ID]);

    pool.allow_writes();
    assert!(pool.refresher.shutdown().await.is_empty());
    let file = pool.file();
    assert_eq!(
        (&file["refresh_token"], &file["priority"]),
        (&json!("new-refresh"), &json!(9))
    );
    assert_eq!(
        (pool.token(), pool.account().profile.priority),
        ("new-access".into(), 9)
    );
}

#[tokio::test]
async fn two_unsaved_refreshes_are_saved_as_one() {
    let second = answer(
        200,
        json!({ "access_token": "newer-access", "expires_in": 28800 }),
    );
    let pool = pool(claude(), vec![tokens(), no_profile(), second, no_profile()]);
    pool.block_writes();
    pool.refresh().await.unwrap();
    assert_eq!(
        pool.refresh_after("new-access").await.unwrap(),
        "newer-access"
    );
    assert!(String::from_utf8_lossy(&pool.script.sent()[2].body).contains("\"new-refresh\""));
    pool.allow_writes();
    pool.refresher.sync(ID).await.unwrap();
    let file = pool.file();
    assert_eq!(
        (&file["access_token"], &file["refresh_token"]),
        (&json!("newer-access"), &json!("new-refresh"))
    );
}

#[tokio::test]
async fn a_deleted_file_is_not_refreshed_or_created() {
    let before = pool(claude(), vec![]);
    std::fs::remove_file(before.path()).unwrap();
    assert_eq!(
        before.refresh().await.unwrap_err(),
        TokenError::File(StoreError::Missing)
    );
    assert_eq!(
        before.refresher.sync(ID).await.unwrap_err(),
        StoreError::Missing
    );
    before.refresher.forget(ID);
    assert_eq!(
        before.refresher.sync(ID).await.unwrap_err(),
        StoreError::UnknownAccount
    );

    let during = pool(claude(), vec![tokens(), no_profile()]);
    let refreshed = during
        .refresh_during(|| std::fs::remove_file(during.path()).unwrap())
        .await;
    assert_eq!(refreshed.unwrap(), "new-access");
    assert_eq!(
        during.refresher.sync(ID).await.unwrap_err(),
        StoreError::Missing
    );
    assert!(!during.path().exists());
}

// --- Ownership, shutdown and schedule ---

#[tokio::test]
async fn without_ownership_no_provider_is_asked() {
    let pool = pool_with(
        claude(),
        RefreshConfig::default(),
        false,
        FakeTransport,
        vec![],
    );
    assert_eq!(pool.refresh().await.unwrap_err(), TokenError::NotOwner);
    // What the owner writes is taken up.
    pool.edit(login());
    assert_eq!(pool.refresh().await.unwrap(), "login-access");
    assert_eq!(
        (pool.token(), pool.account().profile.models.len()),
        ("login-access".into(), 1)
    );
    assert!(pool.script.sent().is_empty());
}

#[tokio::test]
async fn shutdown_waits_for_the_running_refresh_and_starts_none() {
    let pool = pool(claude(), vec![tokens()]);
    pool.script.hold();
    let refresher = pool.refresher.clone();
    let running = tokio::spawn(async move { refresher.refresh(ID, OLD).await });
    pool.script.wait_for_request().await;
    let refresher = pool.refresher.clone();
    let shutdown = tokio::spawn(async move { refresher.shutdown().await });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!shutdown.is_finished());

    pool.script.release();
    assert!(shutdown.await.unwrap().is_empty());
    assert_eq!(running.await.unwrap().unwrap().token(), Some("new-access"));
    assert_eq!(pool.file()["access_token"], "new-access");
    assert_eq!(
        pool.refresh_after("new-access").await.unwrap_err(),
        TokenError::ShuttingDown
    );
    // Not even the profile was asked for.
    assert_eq!(pool.script.sent().len(), 1);
}

#[tokio::test]
async fn the_schedule_follows_expiry_last_refresh_and_failures() {
    let at =
        |file: Value, fields: Value| next_refresh_at(&pool(with(file, fields), vec![]).account());
    let later = json!({ "expired": format_time(NOW + 48 * HOUR) });
    assert_eq!(at(claude(), later.clone()), Some(NOW + 44 * HOUR));
    assert_eq!(at(codex(), later), Some(NOW + 24 * HOUR));
    // Due again as soon as it arrived: not more than twice a minute.
    assert_eq!(
        at(claude(), json!({ "last_refresh": format_time(NOW) })),
        Some(NOW + 30_000)
    );
    assert_eq!(
        at(
            claude(),
            json!({ "expired": null, "last_refresh": format_time(NOW) })
        ),
        Some(NOW + 4 * HOUR)
    );
    assert_eq!(at(claude(), json!({ "expired": null })), Some(0));
    for never in [
        json!({ "disabled": true }),
        json!({ "refresh_token": "" }),
        json!({ "type": "other" }),
    ] {
        assert_eq!(at(claude(), never), None);
    }

    let failing = pool(claude(), vec![answer(403, json!({}))]);
    failing.refresh().await.unwrap_err();
    assert_eq!(next_refresh_at(&failing.account()), Some(NOW + 300_000));
}
