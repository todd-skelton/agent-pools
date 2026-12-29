//! Signing in through the management API. Every credential here is made up, and no provider is
//! contacted.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use http::{header, HeaderMap, Method, StatusCode};
use pool_proxy::account_runtime::{format_time, Millis};
use pool_proxy::config::load_credentials;
use pool_proxy::credential_store::CredentialStore;
use pool_proxy::host::{Host, HostConfig};
use pool_proxy::management::{Management, ManagementRequest};
use pool_proxy::service::{
    Clock, Transport, TransportError, UpstreamBody, UpstreamRequest, UpstreamResponse,
};
use pool_proxy::signin::SignIns;
use reqwest::Url;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const NOW: Millis = 1_794_000_000_000;
const MINUTE: Millis = 60_000;
const KEY: &str = "fixture-management-key";
const CODE: &str = "fixture_code";
const ACCESS: &str = "fixture-access";
const REFRESH: &str = "fixture-refresh";
const CLAUDE: &str = "http://localhost:54545/callback";
const CODEX: &str = "http://localhost:1455/auth/callback";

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

#[derive(Clone, Default)]
struct Provider(Arc<Script>);

#[derive(Default)]
struct Script {
    /// Answers to token requests; `Err` when none comes.
    grants: Mutex<VecDeque<Result<(u16, Value), String>>>,
    /// The answer to Claude's profile request, which otherwise fails.
    profile: Mutex<Option<Value>>,
    tokens: Mutex<Vec<UpstreamRequest>>,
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
        let (status, body) = if request.url == "https://api.anthropic.com/api/oauth/profile" {
            assert_eq!(
                request.headers[header::AUTHORIZATION],
                format!("Bearer {ACCESS}")
            );
            self.0
                .profile
                .lock()
                .unwrap()
                .clone()
                .map_or((500, json!({})), |profile| (200, profile))
        } else {
            self.0.tokens.lock().unwrap().push(request);
            let grant = self
                .0
                .grants
                .lock()
                .unwrap()
                .pop_front()
                .expect("an unexpected token request");
            grant.map_err(TransportError)?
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
    management: Arc<Management>,
    provider: Provider,
}

impl Drop for Pool {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Pool {
    fn new(files: &[(&str, Value)]) -> Pool {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "pool-proxy-signin-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, SeqCst)
        );
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(dir.join("auth")).unwrap();
        for (name, file) in files {
            std::fs::write(dir.join("auth").join(name), file.to_string()).unwrap();
        }
        let provider = Provider::default();
        let config = HostConfig::new(dir.join("auth"), dir.join("live-models.json"));
        let host =
            Arc::new(Host::with_transport(config, provider.clone(), Arc::new(FakeClock)).unwrap());
        let management = host.management(KEY).unwrap();
        Pool {
            dir,
            host,
            management,
            provider,
        }
    }

    /// The same, but listening for the browser on `ports`.
    fn listening_on(ports: (u16, u16)) -> Pool {
        let mut pool = Pool::new(&[]);
        let auth = pool.dir.join("auth");
        let store = Arc::new(CredentialStore::new(
            &load_credentials(&auth).unwrap().credentials,
        ));
        let management = Management::new(KEY);
        let clock = Arc::new(FakeClock);
        management.serve_signin(SignIns::with_callback_ports(
            auth,
            store,
            pool.provider.clone(),
            clock,
            ports,
        ));
        pool.management = Arc::new(management);
        pool
    }

    /// As the app asks: from a thread that may block.
    async fn ask_at(
        &self,
        now: Millis,
        key: &str,
        method: Method,
        endpoint: &str,
        body: String,
    ) -> (u16, Value) {
        let (management, host) = (self.management.clone(), self.host.clone());
        let path = format!("/v0/management/{endpoint}");
        let headers = HeaderMap::from_iter([(
            header::AUTHORIZATION,
            format!("Bearer {key}").parse().unwrap(),
        )]);
        let answer = tokio::task::spawn_blocking(move || {
            let peer = [127, 0, 0, 1].into();
            let request = ManagementRequest {
                peer,
                method: &method,
                path: &path,
                headers: &headers,
                body: body.as_bytes(),
            };
            management.answer(host.service(), &request, now).unwrap()
        });
        let answer = answer.await.unwrap();
        let text = answer.body.to_string();
        for secret in [CODE, ACCESS, REFRESH, KEY] {
            assert!(!text.contains(secret), "{text}");
        }
        (answer.status.as_u16(), answer.body)
    }

    /// Start a sign-in. The address to open, its parameters and the state.
    async fn start(&self, endpoint: &str) -> (String, Vec<(String, String)>, String) {
        let (status, answer) = self
            .ask_at(NOW, KEY, Method::GET, endpoint, String::new())
            .await;
        assert_eq!((status, &answer["status"]), (200, &json!("ok")), "{answer}");
        let url = Url::parse(answer["url"].as_str().unwrap()).unwrap();
        let params = url
            .query_pairs()
            .map(|(key, value)| (key.into(), value.into()))
            .collect();
        let address = url.as_str().split('?').next().unwrap().to_string();
        (address, params, answer["state"].as_str().unwrap().into())
    }

    async fn callback(&self, provider: &str, redirect_url: &str) -> (u16, Value) {
        let body = json!({ "provider": provider, "redirect_url": redirect_url });
        self.ask_at(NOW, KEY, Method::POST, "oauth-callback", body.to_string())
            .await
    }

    /// What became of a sign-in whose callback was accepted, as a second callback is told.
    async fn outcome(&self, provider: &str, redirect_url: &str) -> String {
        for _ in 0..2000 {
            let (status, answer) = self.callback(provider, redirect_url).await;
            assert_eq!(status, 409, "{answer}");
            let message = answer["error"].as_str().unwrap();
            if message != "oauth flow is not pending" {
                return message.into();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the exchange never ended")
    }

    fn grant(&self, grant: Result<(u16, Value), String>) {
        self.provider.0.grants.lock().unwrap().push_back(grant);
    }

    fn sent(&self) -> Vec<UpstreamRequest> {
        std::mem::take(&mut *self.provider.0.tokens.lock().unwrap())
    }

    /// By name. One that is not a credential file, as while one is written, is `null`.
    fn files(&self) -> BTreeMap<String, Value> {
        let files = std::fs::read_dir(self.dir.join("auth"))
            .unwrap()
            .map(|file| {
                let file = file.unwrap();
                let name = file.file_name().into_string().unwrap();
                let content = name
                    .ends_with(".json")
                    .then(|| std::fs::read(file.path()).unwrap());
                (
                    name,
                    content.map_or(Value::Null, |content| {
                        serde_json::from_slice(&content).unwrap()
                    }),
                )
            });
        files.collect()
    }
}

fn claude_grant() -> Value {
    json!({
        "token_type": "Bearer", "access_token": ACCESS, "refresh_token": REFRESH, "expires_in": 28800,
        "account": { "uuid": "account-1", "email_address": "first@example.test" },
        "organization": { "uuid": "organization-1", "name": "First" },
    })
}

fn id_token(account: &str, email: &str, plan: &str) -> String {
    let auth = json!({ "chatgpt_account_id": account, "chatgpt_plan_type": plan });
    let claims = json!({ "email": email, "https://api.openai.com/auth": auth });
    format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(claims.to_string()))
}

fn codex_grant(plan: &str) -> Value {
    let id_token = id_token("account-1", "first@example.test", plan);
    json!({ "access_token": ACCESS, "refresh_token": REFRESH, "id_token": id_token, "expires_in": 3600 })
}

/// The first eight hex digits of the hash, as in the files' names.
fn short_hash(id: &str) -> String {
    Sha256::digest(id)[..4]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn value<'a>(params: &'a [(String, String)], key: &str) -> &'a str {
    &params
        .iter()
        .find(|(name, _)| name == key)
        .unwrap_or_else(|| panic!("no {key}"))
        .1
}

fn back(address: &str, state: &str) -> String {
    format!("{address}?code={CODE}&state={state}")
}

async fn until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..4000 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("never: {what}")
}

#[tokio::test]
async fn a_claude_sign_in_becomes_an_account() {
    let pool = Pool::new(&[]);
    let (address, params, state) = pool.start("anthropic-auth-url").await;
    assert_eq!(address, "https://claude.ai/oauth/authorize");
    assert!(
        state.len() == 32 && state.bytes().all(|b| b.is_ascii_hexdigit()),
        "{state}"
    );
    let challenge = value(&params, "code_challenge").to_string();
    let expected: [(&str, &str); 8] = [
        ("client_id", "9d1c250a-e61b-44d9-88ed-5944d1962f5e"),
        ("code", "true"),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("redirect_uri", CLAUDE),
        ("response_type", "code"),
        ("scope", "user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload"),
        ("state", &state),
    ];
    assert_eq!(
        params,
        expected.map(|(key, value)| (key.to_string(), value.to_string()))
    );

    pool.grant(Ok((200, claude_grant())));
    *pool.provider.0.profile.lock().unwrap() = Some(json!({
        "account": { "uuid": "account-1", "email": "profile@example.test" }, "organization": { "uuid": "organization-1" },
    }));
    let landed = back(CLAUDE, &state);
    assert_eq!(
        pool.callback("anthropic", &landed).await,
        (200, json!({ "status": "ok" }))
    );
    assert_eq!(
        pool.outcome("anthropic", &landed).await,
        "oauth flow is already completed"
    );

    let sent = pool.sent();
    assert_eq!(sent.len(), 1, "the code is used once");
    assert_eq!(
        (&sent[0].method, sent[0].url.as_str()),
        (&Method::POST, "https://platform.claude.com/v1/oauth/token")
    );
    assert_eq!(sent[0].headers[header::CONTENT_TYPE], "application/json");
    let body = String::from_utf8(sent[0].body.clone()).unwrap();
    let verifier = serde_json::from_str::<Value>(&body).unwrap()["code_verifier"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier)), challenge);
    assert_eq!(verifier.len(), 128);
    // As text, so that the order counts too.
    let expected = json!({
        "grant_type": "authorization_code", "code": CODE, "redirect_uri": CLAUDE,
        "client_id": "9d1c250a-e61b-44d9-88ed-5944d1962f5e", "code_verifier": verifier, "state": state,
    });
    assert_eq!(body, expected.to_string());

    let files = pool.files();
    let name = format!(
        "claude-{}-profile@example.test.json",
        short_hash("organization-1")
    );
    assert_eq!(
        files.keys().collect::<Vec<_>>(),
        [&name],
        "nothing else is left behind"
    );
    let mut file = files[&name].clone();
    let devices = file
        .as_object_mut()
        .unwrap()
        .remove("claude_device_ids")
        .unwrap();
    assert_eq!(
        (
            devices.as_array().unwrap().len(),
            devices[0].as_str().unwrap().len()
        ),
        (1, 64)
    );
    let expected = json!({
        "type": "claude", "access_token": ACCESS, "refresh_token": REFRESH, "email": "profile@example.test",
        "account_uuid": "account-1", "organization_uuid": "organization-1", "organization_name": "First",
        "expired": format_time(NOW + 480 * MINUTE), "last_refresh": format_time(NOW),
    });
    assert_eq!(file, expected);

    let keeper = tokio::spawn(pool.host.clone().keep_accounts());
    until("the login is an account", || {
        pool.host.service().runtime().accounts().count() == 1
    })
    .await;
    let token = pool
        .host
        .service()
        .runtime()
        .accounts()
        .next()
        .unwrap()
        .profile
        .credential
        .token()
        .map(String::from);
    assert_eq!(token.as_deref(), Some(ACCESS));
    keeper.abort();
}

#[tokio::test]
async fn a_codex_sign_in_sends_a_form_and_names_the_plan() {
    let pool = Pool::new(&[]);
    let (address, params, state) = pool.start("codex-auth-url").await;
    assert_eq!(address, "https://auth.openai.com/oauth/authorize");
    let challenge = value(&params, "code_challenge").to_string();
    let expected: [(&str, &str); 10] = [
        ("client_id", "app_EMoamEEZ73f0CkXaXp7hrann"),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("codex_cli_simplified_flow", "true"),
        ("id_token_add_organizations", "true"),
        ("prompt", "login"),
        ("redirect_uri", CODEX),
        ("response_type", "code"),
        ("scope", "openid email profile offline_access"),
        ("state", &state),
    ];
    assert_eq!(
        params,
        expected.map(|(key, value)| (key.to_string(), value.to_string()))
    );

    pool.grant(Ok((200, codex_grant("Pro_Lite"))));
    let landed = back(CODEX, &state);
    assert_eq!(pool.callback("codex", &landed).await.0, 200);
    assert_eq!(
        pool.outcome("codex", &landed).await,
        "oauth flow is already completed"
    );
    let sent = pool.sent();
    assert_eq!(
        (sent.len(), sent[0].url.as_str()),
        (1, "https://auth.openai.com/oauth/token")
    );
    assert_eq!(
        sent[0].headers[header::CONTENT_TYPE],
        "application/x-www-form-urlencoded"
    );
    let form = Url::parse(&format!(
        "http://form/?{}",
        std::str::from_utf8(&sent[0].body).unwrap()
    ))
    .unwrap();
    let form: BTreeMap<String, String> = form
        .query_pairs()
        .map(|(key, value)| (key.into(), value.into()))
        .collect();
    assert_eq!(
        URL_SAFE_NO_PAD.encode(Sha256::digest(&form["code_verifier"])),
        challenge
    );
    let expected: [(&str, &str); 5] = [
        ("client_id", "app_EMoamEEZ73f0CkXaXp7hrann"),
        ("code", CODE),
        ("code_verifier", &form["code_verifier"]),
        ("grant_type", "authorization_code"),
        ("redirect_uri", CODEX),
    ];
    assert_eq!(
        form,
        BTreeMap::from(expected.map(|(key, value)| (key.to_string(), value.to_string())))
    );

    let files = pool.files();
    let name = format!(
        "codex-{}-first@example.test-pro-lite.json",
        short_hash("account-1")
    );
    assert_eq!(files.keys().collect::<Vec<_>>(), [&name]);
    let file = &files[&name];
    assert_eq!(
        (&file["type"], &file["account_id"], &file["email"]),
        (
            &json!("codex"),
            &json!("account-1"),
            &json!("first@example.test")
        )
    );
    assert_eq!(
        (&file["access_token"], &file["refresh_token"]),
        (&json!(ACCESS), &json!(REFRESH))
    );
}

#[tokio::test]
async fn signing_in_again_keeps_the_accounts_file_and_settings() {
    let old = |account: &str, email: &str| {
        json!({
            "type": "codex", "accessToken": "old-access", "access_token": "old-access", "refresh_token": "old-refresh",
            "account_id": account, "email": email, "expires_at": "2020-01-01T00:00:00Z",
            "priority": 7, "disabled": false, "future": { "kept": true },
        })
    };
    // The same person in another workspace, and another person in the same one.
    let others = [
        ("a.json", old("account-2", "first@example.test")),
        ("b.json", old("account-1", "second@example.test")),
    ];
    let name = "codex-0000-first@example.test-plus.json";
    let pool = Pool::new(&[
        others[0].clone(),
        others[1].clone(),
        (name, old("account-1", "First@example.test")),
    ]);
    let (_, _, state) = pool.start("codex-auth-url").await;
    pool.grant(Ok((200, codex_grant("pro"))));
    let landed = back(CODEX, &state);
    assert_eq!(pool.callback("codex", &landed).await.0, 200);
    assert_eq!(
        pool.outcome("codex", &landed).await,
        "oauth flow is already completed"
    );

    let files = pool.files();
    assert_eq!(files.len(), 3, "{:?}", files.keys());
    for (name, file) in others {
        assert_eq!(files[name], file);
    }
    let file = &files[name];
    assert!(!file.to_string().contains("old-"), "{file}");
    assert_eq!(file.get("expires_at"), None);
    assert_eq!(
        (&file["access_token"], &file["refresh_token"]),
        (&json!(ACCESS), &json!(REFRESH))
    );
    assert_eq!(
        (&file["priority"], &file["disabled"], &file["future"]),
        (&json!(7), &json!(false), &json!({ "kept": true }))
    );
}

#[tokio::test]
async fn a_callback_that_does_not_fit_is_refused_and_changes_nothing() {
    let pool = Pool::new(&[]);
    let (_, _, state) = pool.start("anthropic-auth-url").await;
    let (_, _, codex_state) = pool.start("codex-auth-url").await;
    let query = format!("code={CODE}&state={state}");
    for (provider, redirect_url, status) in [
        // Another provider, by its name, by its address and by its state.
        ("codex", format!("{CLAUDE}?{query}"), 400),
        ("codex", format!("{CODEX}?{query}"), 400),
        ("anthropic", format!("{CODEX}?{query}"), 400),
        ("anthropic", back(CLAUDE, &codex_state), 400),
        ("claude", format!("{CLAUDE}?{query}"), 400),
        ("", format!("{CLAUDE}?{query}"), 400),
        // Another address.
        (
            "anthropic",
            format!("https://localhost:54545/callback?{query}"),
            400,
        ),
        (
            "anthropic",
            format!("http://localhost/callback?{query}"),
            400,
        ),
        (
            "anthropic",
            format!("http://localhost:54546/callback?{query}"),
            400,
        ),
        (
            "anthropic",
            format!("http://localhost:54545/callback/?{query}"),
            400,
        ),
        (
            "anthropic",
            format!("http://example.test:54545/callback?{query}"),
            400,
        ),
        (
            "anthropic",
            format!("http://localhost@example.test:54545/callback?{query}"),
            400,
        ),
        (
            "anthropic",
            format!("http://user@localhost:54545/callback?{query}"),
            400,
        ),
        ("anthropic", "not an address".into(), 400),
        ("anthropic", String::new(), 400),
        // Another state, or none, or more than one answer.
        (
            "anthropic",
            back(CLAUDE, "0123456789abcdef0123456789abcdef"),
            404,
        ),
        (
            "anthropic",
            back(
                CLAUDE,
                &state
                    .to_uppercase()
                    .replace(|c: char| c.is_ascii_digit(), "A"),
            ),
            404,
        ),
        ("anthropic", format!("{CLAUDE}?code={CODE}"), 400),
        ("anthropic", format!("{CLAUDE}?state={state}"), 400),
        (
            "anthropic",
            format!("{CLAUDE}?{query}&state={codex_state}"),
            400,
        ),
        ("anthropic", format!("{CLAUDE}?{query}&code=other"), 400),
        (
            "anthropic",
            format!("{CLAUDE}?code={CODE}%23{codex_state}&state={state}"),
            400,
        ),
    ] {
        let (given, answer) = pool.callback(provider, &redirect_url).await;
        assert_eq!(given, status, "{provider} {redirect_url}: {answer}");
        assert!(!answer.to_string().contains(&state), "{answer}");
    }
    let body = back(CLAUDE, &state);
    assert_eq!(
        pool.ask_at(NOW, KEY, Method::POST, "oauth-callback", body)
            .await
            .0,
        400,
        "not JSON"
    );
    let body = json!({ "provider": "anthropic", "redirect_url": back(CLAUDE, &state) }).to_string();
    assert_eq!(
        pool.ask_at(NOW, "wrong", Method::POST, "oauth-callback", body.clone())
            .await
            .0,
        401
    );
    assert_eq!(
        pool.ask_at(
            NOW,
            "wrong",
            Method::GET,
            "anthropic-auth-url",
            String::new()
        )
        .await
        .0,
        401
    );
    for (method, endpoint) in [
        (Method::GET, "oauth-callback"),
        (Method::POST, "codex-auth-url"),
        (Method::GET, "xai-auth-url"),
    ] {
        assert_eq!(
            pool.ask_at(NOW, KEY, method, endpoint, body.clone())
                .await
                .0,
            404,
            "{endpoint}"
        );
    }
    assert!(pool.sent().is_empty() && pool.files().is_empty());

    // The sign-in itself still works. Claude may put the state behind the code.
    pool.grant(Ok((200, claude_grant())));
    let landed = format!("{CLAUDE}?code={CODE}%23{state}&state={state}");
    assert_eq!(pool.callback("anthropic", &landed).await.0, 200);
    assert_eq!(
        pool.outcome("anthropic", &landed).await,
        "oauth flow is already completed"
    );
    let sent = pool.sent();
    assert_eq!(
        serde_json::from_slice::<Value>(&sent[0].body).unwrap()["code"],
        CODE
    );
}

#[tokio::test]
async fn a_sign_in_lasts_five_minutes() {
    let pool = Pool::new(&[]);
    let (_, _, state) = pool.start("anthropic-auth-url").await;
    let body = json!({ "provider": "anthropic", "redirect_url": back(CLAUDE, &state) }).to_string();
    let late = pool
        .ask_at(NOW + 5 * MINUTE, KEY, Method::POST, "oauth-callback", body)
        .await;
    assert_eq!(late, (404, json!({ "error": "unknown or expired state" })));
    assert!(pool.sent().is_empty());
}

#[tokio::test]
async fn a_failed_sign_in_says_why_without_secrets_and_saves_nothing() {
    let mut without_refresh = claude_grant();
    without_refresh
        .as_object_mut()
        .unwrap()
        .remove("refresh_token");
    let nobody = json!({ "access_token": ACCESS, "refresh_token": REFRESH });
    let mut outside = claude_grant();
    outside["account"]["email_address"] = json!("../../first@example.test");
    let unusable = "the answer to the token request has no usable tokens";
    let unknown = "the provider did not say whose sign-in this is";
    let pool = Pool::new(&[(
        "a.json",
        json!({ "type": "claude", "access_token": "old", "email": "first@example.test" }),
    )]);
    let before = pool.files();
    for (grant, says) in [
        (
            Ok((
                400,
                json!({ "error": "invalid_grant", "error_description": CODE }),
            )),
            "the token request was refused with status 400: invalid_grant",
        ),
        (
            Ok((403, json!({ "error": CODE }))),
            "the token request was refused with status 403",
        ),
        (Ok((200, json!([ACCESS]))), unusable),
        (Ok((200, without_refresh)), unusable),
        (Ok((200, nobody)), unknown),
        (Ok((200, outside)), unknown),
        (
            Err(format!("reset while sending {CODE}")),
            "the token request failed: reset while sending [redacted]",
        ),
    ] {
        let (_, _, state) = pool.start("anthropic-auth-url").await;
        pool.grant(grant);
        let landed = back(CLAUDE, &state);
        assert_eq!(pool.callback("anthropic", &landed).await.0, 200);
        assert_eq!(pool.outcome("anthropic", &landed).await, says);
        assert_eq!(pool.sent().len(), 1, "never tried twice");
    }
    let (_, _, state) = pool.start("anthropic-auth-url").await;
    let refused = format!("{CLAUDE}?error=access_denied&state={state}");
    assert_eq!(pool.callback("anthropic", &refused).await.0, 200);
    assert_eq!(
        pool.outcome("anthropic", &back(CLAUDE, &state)).await,
        "the provider refused the sign-in"
    );
    assert!(pool.sent().is_empty());
    assert_eq!(pool.files(), before);
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[tokio::test]
async fn the_browser_can_come_back_to_this_machine() {
    let port = free_port();
    let pool = Pool::listening_on((port, 0));
    let browser = reqwest::Client::builder().no_proxy().build().unwrap();
    let open = async |path: String| {
        let answer = browser
            .get(format!("http://127.0.0.1:{port}{path}"))
            .send()
            .await
            .unwrap();
        let status = answer.status().as_u16();
        let headers = answer.headers().clone();
        (
            status,
            headers,
            String::from_utf8(answer.bytes().await.unwrap().to_vec()).unwrap(),
        )
    };
    let (_, _, first) = pool.start("anthropic-auth-url?is_webui=true").await;
    // A second one shares the listener.
    let (_, params, second) = pool.start("anthropic-auth-url?is_webui=true").await;
    assert_eq!(value(&params, "redirect_uri"), CLAUDE);
    for (path, status) in [
        ("/callback?code=x&state=unknown".to_string(), 404),
        (format!("/auth/callback?code={CODE}&state={first}"), 400),
        (format!("/?code={CODE}&state={first}"), 404),
        (format!("/callback?error=access_denied&state={first}"), 400),
    ] {
        let (given, _, page) = open(path.clone()).await;
        assert_eq!(given, status, "{path}");
        assert!(!page.contains(CODE) && !page.contains(&first), "{page}");
    }
    pool.grant(Ok((200, claude_grant())));
    let (status, headers, page) = open(format!("/callback?code={CODE}&state={second}")).await;
    assert_eq!(status, 200);
    assert!(
        page.contains("Signed in") && !page.contains(CODE) && !page.contains(ACCESS),
        "{page}"
    );
    assert_eq!(
        (
            headers["referrer-policy"].to_str().unwrap(),
            headers["content-type"].to_str().unwrap()
        ),
        ("no-referrer", "text/html; charset=utf-8")
    );
    assert!(headers["cache-control"]
        .to_str()
        .unwrap()
        .contains("no-store"));
    assert_eq!(pool.files().len(), 1, "saved before the page says so");

    drop(browser);
    until("the port is free again", || {
        std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
    })
    .await;
    // And a later sign-in listens again.
    pool.start("anthropic-auth-url?is_webui=true").await;
    until("it listens", || {
        std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
    })
    .await;
}

#[tokio::test]
async fn a_taken_port_leaves_the_pasted_address() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let pool = Pool::listening_on((port, port));
    for login in ["anthropic", "codex"] {
        let endpoint = format!("{login}-auth-url?is_webui=true");
        let answer = pool
            .ask_at(NOW, KEY, Method::GET, &endpoint, String::new())
            .await;
        // The text after which the pool service asks for one without a listener.
        assert_eq!(
            answer,
            (500, json!({ "error": "failed to start callback server" }))
        );
    }
    let (_, _, state) = pool.start("anthropic-auth-url").await;
    pool.grant(Ok((200, claude_grant())));
    assert_eq!(
        pool.callback("anthropic", &back(CLAUDE, &state)).await.0,
        200
    );
    until("the login is saved", || {
        pool.files()
            .values()
            .any(|file| file["access_token"] == ACCESS)
    })
    .await;
}
