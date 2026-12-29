//! Signs Claude and Codex accounts in, for the management API.
//!
//! Ported from CLIProxyAPI `5b27856` with `proxy-build/pool.patch`
//! (`internal/api/handlers/management`, `internal/auth/claude`, `internal/auth/codex`):
//!
//! - `GET anthropic-auth-url` and `GET codex-auth-url` start a sign-in and answer with the
//!   provider's address to open. With `?is_webui=true` this machine also listens where the
//!   provider sends the browser afterwards, until no sign-in needs that any more.
//! - `POST oauth-callback` takes `provider` (`anthropic` or `codex`) and `redirect_url`, the
//!   address the browser ended on, for when it runs on another machine.
//!
//! Either way the code is exchanged for tokens once, in the background, and the login is saved to
//! `auth-dir`. The host takes it up as it does any changed credential file. A sign-in gives an
//! account a grant of its own, so it is safe while another process refreshes tokens.
//!
//! A sign-in's state, code, verifier and tokens are never logged or shown; the state is only in
//! the answer that starts the sign-in. Nothing about an unfinished sign-in is written to disk.
//!
//! # Where the port knowingly differs
//!
//! - Only Claude and Codex, by the names above. `get-auth-status`, `GET oauth-callback` and codes
//!   given outside a `redirect_url` have no callers and are not served.
//! - A `redirect_url` must be the provider's own callback address. Go read any address.
//! - The listener takes connections from this machine only, answers there instead of redirecting
//!   to the proxy's own port, and says whether the sign-in worked. Go always said that it had.
//! - A login goes to the file that already has the account, if there is one. Go went by the file
//!   name alone, which has the plan in it for Codex, so a changed plan made a second account.
//! - A login without a refresh token, or that names no account, is not saved.
//! - Claude Code's `claude_cli/roles` request, whose answer Go threw away, is not sent.

use std::collections::HashMap;
use std::future::Future;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use corten::http::{Body, Request};
use corten::prelude::*;
use corten::Relay;
use http::{header, HeaderMap, HeaderValue, StatusCode};
use reqwest::Url;
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::account_runtime::Millis;
use crate::config::load_credentials;
use crate::credential_store::{CredentialStore, FieldUpdate};
use crate::management::Answer;
use crate::service::{Clock, Transport};
use crate::token_refresh::{
    claude_profile, claude_token_call, codex_token_call, error_code, exchange, jwt_claims,
    token_fields, Provider, CLAUDE_CLIENT_ID, CLAUDE_SCOPE, CLAUDE_TIMEOUT, CODEX_CLIENT_ID,
    CODEX_TIMEOUT,
};

const CLAUDE_AUTHORIZE_URL: &str = "https://claude.ai/oauth/authorize";
const CODEX_AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
const CODEX_AUTHORIZE_SCOPE: &str = "openid email profile offline_access";
/// How long the user has. Afterwards, how long a second callback is told what became of the first.
const LIFETIME: Millis = 5 * 60 * 1000;
/// More than the token request and the profile request may take together.
const EXCHANGE_LIFETIME: Millis = 2 * 60 * 1000;
const LISTENER_CHECK: Millis = 1000;

impl Provider {
    fn by_login_id(id: &str) -> Option<Provider> {
        match id {
            "anthropic" => Some(Provider::Claude),
            "codex" => Some(Provider::Codex),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Codex => "codex",
        }
    }

    /// Where the provider sends the browser: registered with it for the client id, so fixed.
    fn redirect_uri(self) -> &'static str {
        match self {
            Provider::Claude => "http://localhost:54545/callback",
            Provider::Codex => "http://localhost:1455/auth/callback",
        }
    }
}

/// The sign-ins under way. Clones share them. Its methods need a Tokio runtime.
#[derive(Clone)]
pub struct SignIns(Arc<Inner>);

struct Inner {
    exchange: Box<dyn Exchange>,
    clock: Arc<dyn Clock>,
    /// For Claude and for Codex.
    ports: (u16, u16),
    flows: Mutex<Flows>,
}

#[derive(Default)]
struct Flows {
    /// By the state parameter.
    sessions: HashMap<String, Session>,
    listening: Vec<Provider>,
}

struct Session {
    provider: Provider,
    expires_at: Millis,
    /// The browser may come back to this machine.
    listens: bool,
    stage: Stage,
}

enum Stage {
    Waiting { verifier: String },
    Exchanging,
    Done,
    Failed(String),
}

/// What the provider gives tokens for, once.
struct Grant {
    provider: Provider,
    state: String,
    code: String,
    verifier: String,
}

impl Flows {
    /// Whether a browser may still come back, or waits for its answer.
    fn wants_listener(&self, provider: Provider, now: Millis) -> bool {
        self.sessions.values().any(|session| {
            session.listens
                && session.provider == provider
                && session.expires_at > now
                && matches!(session.stage, Stage::Waiting { .. } | Stage::Exchanging)
        })
    }
}

impl SignIns {
    /// `store` must be the one refreshes save to: its locks keep a refresh that ends late from
    /// undoing a new login.
    pub fn new<T: Transport + 'static>(
        auth_dir: impl Into<PathBuf>,
        store: Arc<CredentialStore>,
        transport: T,
        clock: Arc<dyn Clock>,
    ) -> SignIns {
        SignIns::with_callback_ports(auth_dir, store, transport, clock, (54545, 1455))
    }

    /// Listen on other ports, for Claude and for Codex. The providers still send the browser to
    /// the real ones, so this is for tests.
    #[doc(hidden)]
    pub fn with_callback_ports<T: Transport + 'static>(
        auth_dir: impl Into<PathBuf>,
        store: Arc<CredentialStore>,
        transport: T,
        clock: Arc<dyn Clock>,
        ports: (u16, u16),
    ) -> SignIns {
        let exchange = Box::new(Exchanger {
            auth_dir: auth_dir.into(),
            store,
            transport,
            clock: clock.clone(),
        });
        SignIns(Arc::new(Inner {
            exchange,
            clock,
            ports,
            flows: Mutex::default(),
        }))
    }

    /// `<login id>-auth-url` or `oauth-callback`.
    pub(crate) fn answer(&self, endpoint: &str, query: &str, body: &[u8], now: Millis) -> Answer {
        match endpoint
            .strip_suffix("-auth-url")
            .and_then(Provider::by_login_id)
        {
            Some(provider) => self.start(provider, wants_browser(query), now),
            None => self.callback(body, now),
        }
    }

    fn flows(&self) -> MutexGuard<'_, Flows> {
        self.0.flows.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn start(&self, provider: Provider, listens: bool, now: Millis) -> Answer {
        let failed = |message: &str| Answer::error(StatusCode::INTERNAL_SERVER_ERROR, message);
        let (Some(id), Some(verifier)) = (random::<16>(), random::<96>()) else {
            return failed("failed to generate PKCE codes");
        };
        let (id, verifier) = (hex(&id), URL_SAFE_NO_PAD.encode(verifier));
        let url = authorize_url(provider, &id, &verifier);

        let mut flows = self.flows();
        flows.sessions.retain(|_, session| session.expires_at > now);
        if listens && !flows.listening.contains(&provider) {
            let port = match provider {
                Provider::Claude => self.0.ports.0,
                Provider::Codex => self.0.ports.1,
            };
            let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port));
            let listener =
                listener.and_then(|listener| listener.set_nonblocking(true).map(|()| listener));
            // The pool service knows this text: it then asks the user to paste the address.
            let Ok(listener) = listener else {
                return failed("failed to start callback server");
            };
            flows.listening.push(provider);
            tokio::spawn(self.clone().listen(provider, listener));
        }
        let stage = Stage::Waiting { verifier };
        flows.sessions.insert(
            id.clone(),
            Session {
                provider,
                expires_at: now + LIFETIME,
                listens,
                stage,
            },
        );
        Answer::ok(json!({ "status": "ok", "url": url, "state": id }))
    }

    /// Answers before the exchange is done, as Go does: it can take longer than the caller waits.
    fn callback(&self, body: &[u8], now: Millis) -> Answer {
        #[derive(Deserialize)]
        struct Callback {
            #[serde(default)]
            provider: String,
            #[serde(default)]
            redirect_url: String,
        }
        let refuse = |message: &str| Answer::error(StatusCode::BAD_REQUEST, message);
        let Ok(callback) = serde_json::from_slice::<Callback>(body) else {
            return refuse("invalid body");
        };
        let Some(provider) = Provider::by_login_id(&callback.provider) else {
            return refuse("unsupported provider");
        };
        match self.accept(provider, &callback.redirect_url, now) {
            Ok(grant) => {
                if let Some(grant) = grant {
                    tokio::spawn(self.clone().finish(grant));
                }
                Answer::ok(json!({ "status": "ok" }))
            }
            Err(refused) => refused,
        }
    }

    /// Check where the browser ended and take the sign-in it belongs to, which works once. `None`
    /// when the provider refused the sign-in. A refusal here leaves the sign-in as it was, and
    /// quotes nothing.
    fn accept(
        &self,
        provider: Provider,
        redirect_url: &str,
        now: Millis,
    ) -> Result<Option<Grant>, Answer> {
        let refuse = |message: &str| Answer::error(StatusCode::BAD_REQUEST, message);
        let url = Url::parse(redirect_url.trim()).map_err(|_| refuse("invalid redirect_url"))?;
        let mut address = url.clone();
        address.set_query(None);
        address.set_fragment(None);
        if address.as_str() != provider.redirect_uri() {
            return Err(refuse(
                "redirect_url is not the provider's callback address",
            ));
        }
        let param = |name: &str| {
            let mut values = url
                .query_pairs()
                .filter(|(key, _)| key == name)
                .map(|(_, value)| value.trim().to_string());
            let value = values.next().filter(|value| !value.is_empty());
            if values.next().is_some() {
                Err(refuse("invalid redirect_url"))
            } else {
                Ok(value)
            }
        };
        let id = param("state")?.ok_or_else(|| refuse("state is required"))?;
        let refused = param("error")?.or(param("error_description")?).is_some();
        let code = param("code")?.unwrap_or_default();
        // Claude may put the state behind the code.
        let (code, code_state) = code.split_once('#').unwrap_or((&code, &id));
        if code.is_empty() && !refused {
            return Err(refuse("code or error is required"));
        }
        if code_state != id {
            return Err(refuse("the code belongs to another state"));
        }

        let mut flows = self.flows();
        flows.sessions.retain(|_, session| session.expires_at > now);
        let unknown = || Answer::error(StatusCode::NOT_FOUND, "unknown or expired state");
        let session = flows.sessions.get_mut(&id).ok_or_else(unknown)?;
        if session.provider != provider {
            return Err(refuse("provider does not match state"));
        }
        let conflict = |message: &str| Err(Answer::error(StatusCode::CONFLICT, message));
        let verifier = match &mut session.stage {
            Stage::Waiting { verifier } => std::mem::take(verifier),
            Stage::Exchanging => return conflict("oauth flow is not pending"),
            Stage::Done => return conflict("oauth flow is already completed"),
            Stage::Failed(why) => return conflict(why),
        };
        if refused {
            session.stage = Stage::Failed("the provider refused the sign-in".into());
            return Ok(None);
        }
        session.stage = Stage::Exchanging;
        session.expires_at = now + EXCHANGE_LIFETIME;
        Ok(Some(Grant {
            provider,
            code: code.into(),
            verifier,
            state: id,
        }))
    }

    /// Get the tokens and save them. To be spawned: the code is spent once it is sent. Whether it
    /// worked.
    async fn finish(self, grant: Grant) -> bool {
        let done = self.0.exchange.exchange(&grant).await;
        let worked = done.is_ok();
        let name = grant.provider.name();
        match &done {
            Ok(file) => eprintln!("pool-proxy: {name} sign-in saved to {file}"),
            Err(why) => eprintln!("pool-proxy: {name} sign-in failed: {why}"),
        }
        if let Some(session) = self.flows().sessions.get_mut(&grant.state) {
            session.expires_at = self.0.clock.now() + LIFETIME;
            session.stage = done.map_or_else(Stage::Failed, |_| Stage::Done);
        }
        if worked {
            // A provider callback listener is shared by same-provider flows. Once one browser
            // exchange succeeds, release the socket even if an older flow is still available for
            // a pasted management callback; otherwise that stale flow keeps the listener alive.
            let mut flows = self.flows();
            for (state, session) in &mut flows.sessions {
                if state != &grant.state && session.provider == grant.provider {
                    session.listens = false;
                }
            }
        }
        worked
    }

    // --- The listener the browser comes back to ---

    /// Serve `listener` until no sign-in needs it.
    async fn listen(self, provider: Provider, listener: std::net::TcpListener) {
        let served = tokio::net::TcpListener::from_std(listener);
        let working = served.is_ok();
        if let Ok(served) = served {
            let landing = Landing {
                sign_ins: self.clone(),
                provider,
            };
            // The exchange has time limits of its own.
            let app = App::new(url::router(landing)).deadline(None).router();
            let _ = corten::Server::default()
                .serve_on(vec![served], app, self.unwanted(provider))
                .await;
        }
        let mut flows = self.flows();
        if !working || !flows.wants_listener(provider, self.0.clock.now()) {
            flows.listening.retain(|other| *other != provider);
        }
    }

    async fn unwanted(&self, provider: Provider) {
        loop {
            self.0.clock.sleep(LISTENER_CHECK).await;
            if !self.flows().wants_listener(provider, self.0.clock.now()) {
                return;
            }
        }
    }
}

#[derive(Clone)]
pub struct Landing {
    sign_ins: SignIns,
    provider: Provider,
}

#[corten::routes(state = Landing)]
mod url {
    #[route("/callback", get = land)]
    pub struct Claude;

    #[route("/auth/callback", get = land)]
    pub struct Codex;
}

/// The browser, sent here by the provider.
async fn land(State(landing): State<Landing>, request: Request) -> Relay {
    let Landing { sign_ins, provider } = landing;
    // As the browser sees it, whatever port really listens. Another provider's path is refused.
    let origin = provider
        .redirect_uri()
        .split_inclusive('/')
        .take(3)
        .collect::<String>();
    let address = format!(
        "{origin}{}?{}",
        request.uri().path().trim_start_matches('/'),
        request.uri().query().unwrap_or_default()
    );
    let now = sign_ins.0.clock.now();
    match sign_ins.accept(provider, &address, now) {
        Err(refused) => page(refused.status, false),
        Ok(None) => page(StatusCode::BAD_REQUEST, false),
        // Spawned, so that it goes on when the browser leaves.
        Ok(Some(grant)) => match tokio::spawn(sign_ins.finish(grant)).await {
            Ok(true) => page(StatusCode::OK, true),
            _ => page(StatusCode::BAD_GATEWAY, false),
        },
    }
}

fn page(status: StatusCode, signed_in: bool) -> Relay {
    let (title, text) = match signed_in {
        true => (
            "Signed in",
            "The account is saved. You can close this window.",
        ),
        false => (
            "Not signed in",
            "The sign-in did not work. Start it again from the dashboard.",
        ),
    };
    let page = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>{title}</title></head>\
         <body><h1>{title}</h1><p>{text}</p></body></html>"
    );
    let headers = HeaderMap::from_iter([
        (
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        ),
        (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        // This page's own address has the code in it.
        (
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        ),
    ]);
    Relay::new(status, headers, Body::from(page))
}

// --- What is sent and saved ---

/// [`Exchanger`] whatever its transport.
trait Exchange: Send + Sync {
    /// The name of the saved file, or what went wrong, without anything secret.
    fn exchange<'a>(
        &'a self,
        grant: &'a Grant,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>>;
}

struct Exchanger<T> {
    auth_dir: PathBuf,
    store: Arc<CredentialStore>,
    transport: T,
    clock: Arc<dyn Clock>,
}

impl<T: Transport> Exchange for Exchanger<T> {
    fn exchange<'a>(
        &'a self,
        grant: &'a Grant,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
        Box::pin(async move {
            let login = self.login(grant).await?;
            let (provider, auth_dir, store) =
                (grant.provider, self.auth_dir.clone(), self.store.clone());
            let saved =
                tokio::task::spawn_blocking(move || save(provider, &auth_dir, &store, &login))
                    .await;
            saved.unwrap_or_else(|_| Err("saving was interrupted".into()))
        })
    }
}

impl<T: Transport> Exchanger<T> {
    /// The new login's fields. Never tried twice: the first request may have spent the code.
    async fn login(&self, grant: &Grant) -> Result<FieldUpdate, String> {
        let Grant {
            provider,
            state,
            code,
            verifier,
        } = grant;
        let redirect_uri = provider.redirect_uri();
        let (request, limit) = match provider {
            // In Claude Code's order.
            Provider::Claude => {
                let body = json!({
                    "grant_type": "authorization_code",
                    "code": code,
                    "redirect_uri": redirect_uri,
                    "client_id": CLAUDE_CLIENT_ID,
                    "code_verifier": verifier,
                    "state": state,
                });
                (claude_token_call(&body), CLAUDE_TIMEOUT)
            }
            Provider::Codex => {
                let fields: [(&str, &str); 5] = [
                    ("client_id", CODEX_CLIENT_ID),
                    ("code", code),
                    ("code_verifier", verifier),
                    ("grant_type", "authorization_code"),
                    ("redirect_uri", redirect_uri),
                ];
                (codex_token_call(&fields), CODEX_TIMEOUT)
            }
        };
        let answer = exchange(&self.transport, &*self.clock, request, limit)
            .await
            .map_err(|error| {
                let error = [code, verifier, state]
                    .iter()
                    .fold(error.0, |text, secret| text.replace(*secret, "[redacted]"));
                format!("the token request failed: {error}")
            })?;
        if answer.status != StatusCode::OK {
            let status = answer.status.as_u16();
            return Err(match error_code(&answer.body, code) {
                code if code.is_empty() => {
                    format!("the token request was refused with status {status}")
                }
                code => format!("the token request was refused with status {status}: {code}"),
            });
        }
        let mut login = token_fields(*provider, &answer.body, self.clock.now())
            .ok()
            .filter(|login| login.text("refresh_token").is_some())
            .ok_or("the answer to the token request has no usable tokens")?;
        if *provider == Provider::Claude {
            let answer: Value = serde_json::from_slice(&answer.body).unwrap_or_default();
            for (key, path) in [
                ("email", "/account/email_address"),
                ("account_uuid", "/account/uuid"),
                ("organization_uuid", "/organization/uuid"),
                ("organization_name", "/organization/name"),
            ] {
                login.set_text(key, answer.pointer(path).and_then(Value::as_str));
            }
            let token = login.text("access_token").unwrap_or_default();
            if let Some(profile) = claude_profile(&self.transport, &*self.clock, token).await {
                login.extend(profile);
            }
            let device = random::<32>().ok_or("no device id could be made")?;
            login.set("claude_device_ids", json!([hex(&device)]));
        }
        Ok(login)
    }
}

/// Save `login` for its account. Returns the file's name.
fn save(
    provider: Provider,
    auth_dir: &Path,
    store: &CredentialStore,
    login: &FieldUpdate,
) -> Result<String, String> {
    let name =
        file_name(provider, login).ok_or("the provider did not say whose sign-in this is")?;
    let loaded = load_credentials(auth_dir).map_err(|error| error.to_string())?;
    let files = loaded
        .credentials
        .iter()
        .map(|file| &file.path)
        .chain(loaded.skipped.iter().map(|file| &file.path));
    let named = files
        .into_iter()
        .find(|path| path.file_name().is_some_and(|other| *other == *name));
    let same = || {
        let mut credentials = loaded
            .credentials
            .iter()
            .filter(|file| file.profile.provider == provider.name());
        credentials
            .find(|file| same_account(provider, file.profile.credential.metadata(), login))
            .map(|file| &file.path)
    };
    let path = named
        .or_else(same)
        .cloned()
        .unwrap_or_else(|| auth_dir.join(&name));
    store
        .save_login(&path, login)
        .map_err(|error| error.to_string())?;
    Ok(path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned())
}

/// One person can have accounts in several organizations, and an organization several people.
fn same_account(provider: Provider, file: &Map<String, Value>, login: &FieldUpdate) -> bool {
    let known = |key: &str| {
        file.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    let same = |key: &str| {
        known(key)
            .zip(login.text(key))
            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
    };
    same("email")
        && match provider {
            Provider::Claude if known("organization_uuid").is_some() => same("organization_uuid"),
            Provider::Claude => same("account_uuid"),
            Provider::Codex => same("account_id"),
        }
}

/// Go's name for the account's file. `None` when the login does not say whose it is, or says
/// something that cannot be a file name.
fn file_name(provider: Provider, login: &FieldUpdate) -> Option<String> {
    let email = login.text("email").unwrap_or_default();
    let (account, plan) = match provider {
        Provider::Claude => (
            login
                .text("organization_uuid")
                .or(login.text("account_uuid")),
            String::new(),
        ),
        Provider::Codex => {
            let claims = login
                .text("id_token")
                .and_then(jwt_claims)
                .unwrap_or_default();
            let plan = claims["https://api.openai.com/auth"]["chatgpt_plan_type"]
                .as_str()
                .unwrap_or_default();
            let words = plan
                .split(|c: char| !c.is_alphanumeric())
                .filter(|word| !word.is_empty());
            (
                login.text("account_id"),
                words
                    .map(|word| format!("-{}", word.to_lowercase()))
                    .collect(),
            )
        }
    };
    let account = account
        .map(|id| format!("{}-", &hex(&Sha256::digest(id.as_bytes()))[..8]))
        .unwrap_or_default();
    let unusable = |c: char| c.is_control() || "/\\:*?\"<>|".contains(c);
    if (email.is_empty() && account.is_empty()) || email.contains(unusable) {
        return None;
    }
    Some(format!("{}-{account}{email}{plan}.json", provider.name()))
}

/// Where the user signs in. The parameters are in Go's order.
fn authorize_url(provider: Provider, state: &str, verifier: &str) -> String {
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let (address, fields): (&str, &[(&str, &str)]) = match provider {
        Provider::Claude => (
            CLAUDE_AUTHORIZE_URL,
            &[
                ("client_id", CLAUDE_CLIENT_ID),
                ("code", "true"),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                ("redirect_uri", provider.redirect_uri()),
                ("response_type", "code"),
                ("scope", CLAUDE_SCOPE),
                ("state", state),
            ],
        ),
        Provider::Codex => (
            CODEX_AUTHORIZE_URL,
            &[
                ("client_id", CODEX_CLIENT_ID),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                ("codex_cli_simplified_flow", "true"),
                ("id_token_add_organizations", "true"),
                ("prompt", "login"),
                ("redirect_uri", provider.redirect_uri()),
                ("response_type", "code"),
                ("scope", CODEX_AUTHORIZE_SCOPE),
                ("state", state),
            ],
        ),
    };
    let mut url = Url::parse(address).expect("a constant URL");
    url.query_pairs_mut().extend_pairs(fields);
    url.into()
}

fn wants_browser(query: &str) -> bool {
    let value = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("is_webui="))
        .unwrap_or_default();
    ["1", "true", "yes", "on"]
        .iter()
        .any(|yes| value.eq_ignore_ascii_case(yes))
}

/// `None` when the system has no randomness to give.
fn random<const N: usize>() -> Option<[u8; N]> {
    let mut bytes = [0; N];
    SystemRandom::new().fill(&mut bytes).ok()?;
    Some(bytes)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
