//! Exchanges refresh tokens for new access tokens, for Claude and Codex accounts.
//!
//! Ported from CLIProxyAPI `5b27856` with `proxy-build/pool.patch` (`internal/auth/claude`,
//! `internal/auth/codex`, `sdk/cliproxy/auth/conductor_refresh.go`).
//!
//! A provider replaces the refresh token when it is used, so two processes that refresh the same
//! account can lock it out. [`RefreshConfig::owner`] is therefore off by default; without it this
//! module takes up the tokens another process writes to the files and calls no provider.
//!
//! A refresh runs to its end once it has started, also when its caller goes away. The new tokens
//! are saved before anything uses them. When saving fails they are used from memory, and every
//! later call for the account tries to save them again.
//!
//! # What the caller must do
//!
//! 1. Implement [`RefreshHost`], and give every loaded credential to the [`CredentialStore`].
//! 2. Every few seconds, call [`Refresher::sync`] for each account, and [`Refresher::refresh`] for
//!    those whose [`next_refresh_at`] has come. Do not call `upsert` with a file read elsewhere:
//!    it can be older than tokens that are not saved yet.
//! 3. After a 401, call [`Refresher::refresh`] with the token that was refused, and try the
//!    account once more with the returned one.
//! 4. When [`Refresher::sync`] says [`StoreError::Missing`], remove the account from the runtime
//!    and call [`Refresher::forget`].
//! 5. Wait for [`Refresher::shutdown`] before exiting. One attempt can take 60 seconds.
//!
//! # Where the port knowingly differs
//!
//! - A refused grant is not tried again until the account has other tokens. Go tried every five
//!   minutes. Codex refusals other than `refresh_token_reused` are not retried at once either.
//! - A 401 does not start another refresh while the runtime waits after a failed one.
//! - Tokens are saved before Claude's profile is read, not after.
//! - An answer without an access token is a failure. One without `expires_in` leaves the expiry
//!   unknown; Go called the new token expired. Codex's `email` and `id_token` are never blanked.
//! - Errors have the provider's error code, never the body, which Go recorded whole.
//! - Answers are asked for unencoded, and Codex's token endpoint sees this proxy's user agent.
//! - `refresh_interval` settings in credential files have no effect.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use futures_util::future::{select, Either};
use http::header::{
    ACCEPT, ACCEPT_ENCODING, AUTHORIZATION, CACHE_CONTROL, CONNECTION, CONTENT_TYPE, USER_AGENT,
};
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use reqwest::Url;
use serde_json::{json, Map, Value};

use crate::account_runtime::{
    format_time, parse_time, Account, AccountRuntime, Credential, CredentialKind, Millis,
    RefreshFailureCode, RuntimeError,
};
use crate::config::LoadedCredential;
use crate::credential_store::{CredentialStore, FieldUpdate, Saved, StoreError};
use crate::service::{Clock, Transport, TransportError, UpstreamBody, UpstreamRequest};

pub(crate) const CLAUDE_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
const CLAUDE_PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";
pub(crate) const CLAUDE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
pub(crate) const CLAUDE_SCOPE: &str =
    "user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
const CLAUDE_USER_AGENT: &str = "axios/1.15.2";
pub(crate) const CODEX_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
pub(crate) const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CODEX_SCOPE: &str = "openid profile email";
const CODEX_USER_AGENT: &str = concat!("pool-proxy/", env!("CARGO_PKG_VERSION"));

const SECOND: Millis = 1_000;
const MINUTE: Millis = 60 * SECOND;
const HOUR: Millis = 60 * MINUTE;
/// A reply that comes after this is lost, and with it the new refresh token.
pub(crate) const CLAUDE_TIMEOUT: Millis = MINUTE;
const CLAUDE_PROFILE_TIMEOUT: Millis = 15 * SECOND;
pub(crate) const CODEX_TIMEOUT: Millis = 30 * SECOND;
const ATTEMPTS: Millis = 3;
const MIN_RATE_LIMIT: Millis = 5 * SECOND;
const MAX_RATE_LIMIT: Millis = 5 * MINUTE;
/// The least time between two refreshes, for a token that is due again as soon as it arrives.
const MIN_INTERVAL: Millis = 30 * SECOND;
const MAX_ANSWER: usize = 1 << 20;
const MAX_CODE: usize = 64;
/// The provider will never take the refresh token again.
const REFUSALS: [&str; 4] = [
    "refresh_token_reused",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "invalid_grant",
];
const LOST_REPLY: &str =
    " (an earlier attempt got no usable reply: the provider probably replaced the refresh \
                          token and the reply was lost; sign in again)";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Provider {
    Claude,
    Codex,
}

impl Provider {
    fn of(name: &str) -> Option<Provider> {
        match name {
            "claude" => Some(Provider::Claude),
            "codex" => Some(Provider::Codex),
            _ => None,
        }
    }

    /// How long before a token expires it is replaced.
    fn lead(self) -> Millis {
        match self {
            Provider::Claude => 4 * HOUR,
            Provider::Codex => 24 * HOUR,
        }
    }
}

/// When an account's token is to be refreshed: at once if that is past, never if `None`.
pub fn next_refresh_at(account: &Account) -> Option<Millis> {
    let credential = &account.profile.credential;
    let provider = Provider::of(&account.profile.provider)?;
    let refused = account
        .refresh_failure
        .as_ref()
        .is_some_and(|f| f.code == RefreshFailureCode::ReauthRequired);
    if account.profile.disabled
        || refused
        || credential.kind() == CredentialKind::ApiKey
        || !credential.has_refresh_token()
    {
        return None;
    }
    let last = credential
        .metadata()
        .get("last_refresh")
        .and_then(Value::as_str)
        .and_then(parse_time);
    let due = match (credential.access_token_expires_at(), last) {
        (Some(expiry), _) => expiry - provider.lead(),
        (None, Some(last)) => last + provider.lead(),
        (None, None) => 0,
    };
    let earliest = last
        .map(|last| last + MIN_INTERVAL)
        .max(account.next_refresh_after);
    Some(due.max(earliest.unwrap_or(0)))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RefreshConfig {
    /// This process, and no other, refreshes the accounts in the auth directory.
    pub owner: bool,
}

/// What a [`Refresher`] works on.
pub trait RefreshHost: Send + Sync + 'static {
    fn runtime(&self) -> MutexGuard<'_, AccountRuntime>;

    /// The runtime has taken up this file. Bring what else depends on it up to date: the ChatGPT
    /// account id, the management listing, and the models if it names another account. Its own
    /// `profile.models` is empty.
    fn file_changed(&self, file: &LoadedCredential);

    /// New tokens are in use but only in memory. Saving them will be tried again.
    fn save_failed(&self, account_id: &str, error: &StoreError);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenError {
    /// Another process refreshes this account.
    NotOwner,
    ShuttingDown,
    UnknownAccount,
    /// Another provider's account, or one without a refresh token.
    NotRefreshable,
    /// The provider refused the refresh token. Only a new login helps.
    ReauthRequired,
    /// A refresh failed recently; the next may start at this time.
    WaitUntil(Millis),
    /// The file cannot be read, so new tokens could not be saved either.
    File(StoreError),
    /// The provider did not give new tokens. The runtime has recorded it.
    Failed(RuntimeError),
    /// The refresh panicked or its runtime ended.
    Interrupted,
}

impl fmt::Display for TokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TokenError::NotOwner => f.write_str("another process refreshes this account"),
            TokenError::ShuttingDown => f.write_str("the proxy is shutting down"),
            TokenError::UnknownAccount => f.write_str("unknown account"),
            TokenError::NotRefreshable => f.write_str("the account has nothing to refresh"),
            TokenError::ReauthRequired => {
                f.write_str("the refresh token was refused; sign in again")
            }
            TokenError::WaitUntil(at) => write!(f, "no refresh before {}", format_time(*at)),
            TokenError::File(error) => error.fmt(f),
            TokenError::Failed(error) => f.write_str(&error.message),
            TokenError::Interrupted => f.write_str("the refresh was interrupted"),
        }
    }
}

impl std::error::Error for TokenError {}

/// Refreshes accounts, one refresh per account at a time. Clones share everything. Its methods
/// need a Tokio runtime.
pub struct Refresher<T, H> {
    inner: Arc<Inner<T, H>>,
}

impl<T, H> Clone for Refresher<T, H> {
    fn clone(&self) -> Self {
        Refresher {
            inner: self.inner.clone(),
        }
    }
}

impl<T: Transport + 'static, H: RefreshHost> Refresher<T, H> {
    pub fn new(
        config: RefreshConfig,
        transport: T,
        clock: Arc<dyn Clock>,
        store: Arc<CredentialStore>,
        host: H,
    ) -> Self {
        let inner = Inner {
            owner: config.owner,
            transport,
            clock,
            store,
            host,
            closing: AtomicBool::new(false),
            accounts: Mutex::default(),
        };
        Refresher {
            inner: Arc::new(inner),
        }
    }

    /// Replace `used_token`, the account's token (`Credential::token`) as the caller knows it. If
    /// the account has another one by now, that is the answer and no provider is asked.
    pub async fn refresh(
        &self,
        account_id: &str,
        used_token: &str,
    ) -> Result<Credential, TokenError> {
        let (inner, id, used) = (
            self.inner.clone(),
            account_id.to_string(),
            used_token.to_string(),
        );
        let running = tokio::spawn(async move { inner.refresh(&id, &used).await });
        running.await.unwrap_or(Err(TokenError::Interrupted))
    }

    /// Take up a changed file, and save tokens that could not be saved before.
    pub async fn sync(&self, account_id: &str) -> Result<(), StoreError> {
        let (inner, id) = (self.inner.clone(), account_id.to_string());
        let running = tokio::spawn(async move {
            let state = inner.state(&id);
            let mut state = state.lock().await;
            inner.take_up_file(&id, &mut state).await
        });
        running
            .await
            .unwrap_or(Err(StoreError::Write(io::ErrorKind::Interrupted)))
    }

    /// Drop what is kept about an account that was removed.
    pub fn forget(&self, account_id: &str) {
        self.inner.store.forget(account_id);
        self.inner.accounts().remove(account_id);
    }

    /// Start no more refreshes and wait for those that run. Returns the accounts whose new tokens
    /// could not be saved: they are lost when the process ends.
    pub async fn shutdown(&self) -> Vec<String> {
        self.inner.closing.store(true, SeqCst);
        let accounts: Vec<_> = self
            .inner
            .accounts()
            .iter()
            .map(|(id, state)| (id.clone(), state.clone()))
            .collect();
        let mut unsaved = Vec::new();
        for (id, state) in accounts {
            let mut state = state.lock().await;
            if state.unsaved.is_some() {
                let _ = self.inner.take_up_file(&id, &mut state).await;
            }
            if state.unsaved.is_some() {
                unsaved.push(id);
            }
        }
        unsaved.sort();
        unsaved
    }
}

type SharedState = Arc<futures_util::lock::Mutex<AccountState>>;

struct Inner<T, H> {
    owner: bool,
    transport: T,
    clock: Arc<dyn Clock>,
    store: Arc<CredentialStore>,
    host: H,
    closing: AtomicBool,
    accounts: Mutex<HashMap<String, SharedState>>,
}

/// Held for as long as a refresh or a sync of the account runs.
#[derive(Default)]
struct AccountState {
    unsaved: Option<Unsaved>,
    /// A refresh token the provider rate-limited, and until when.
    rate_limited: Option<(String, Millis)>,
}

/// Tokens that are in use but not in the file.
struct Unsaved {
    /// What the file held when they replaced it.
    base: Credential,
    fields: FieldUpdate,
}

impl<T: Transport + 'static, H: RefreshHost> Inner<T, H> {
    fn accounts(&self) -> MutexGuard<'_, HashMap<String, SharedState>> {
        self.accounts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn state(&self, id: &str) -> SharedState {
        self.accounts().entry(id.into()).or_default().clone()
    }

    fn closing(&self) -> bool {
        self.closing.load(SeqCst)
    }

    fn credential(&self, id: &str) -> Option<Credential> {
        self.host
            .runtime()
            .account(id)
            .map(|account| account.profile.credential.clone())
    }

    async fn refresh(&self, id: &str, used: &str) -> Result<Credential, TokenError> {
        let state = self.state(id);
        let mut state = state.lock().await;
        self.take_up_file(id, &mut state)
            .await
            .map_err(TokenError::File)?;

        let account = self
            .host
            .runtime()
            .account(id)
            .cloned()
            .ok_or(TokenError::UnknownAccount)?;
        let base = &account.profile.credential;
        if base.token().is_some_and(|token| token != used) {
            return Ok(base.clone());
        }
        if !self.owner {
            return Err(TokenError::NotOwner);
        }
        if self.closing() {
            return Err(TokenError::ShuttingDown);
        }
        let provider = Provider::of(&account.profile.provider).ok_or(TokenError::NotRefreshable)?;
        let refresh_token = base.refresh_token().ok_or(TokenError::NotRefreshable)?;
        if account
            .refresh_failure
            .as_ref()
            .is_some_and(|f| f.code == RefreshFailureCode::ReauthRequired)
        {
            return Err(TokenError::ReauthRequired);
        }
        let limited = state
            .rate_limited
            .as_ref()
            .filter(|(token, _)| token == refresh_token)
            .map(|(_, until)| *until);
        if let Some(until) = limited
            .max(account.next_refresh_after)
            .filter(|at| *at > self.clock.now())
        {
            return Err(TokenError::WaitUntil(until));
        }

        match self.new_tokens(provider, refresh_token).await {
            Ok(fields) => {
                state.rate_limited = None;
                let credential = self.save_tokens(id, &mut state, base, fields).await;
                if provider == Provider::Claude && !self.closing() {
                    self.update_identity(id, &mut state, &credential).await;
                }
                Ok(self.credential(id).unwrap_or(credential))
            }
            Err(failure) => {
                if let Some(until) = failure.limited_until {
                    state.rate_limited = Some((refresh_token.into(), until));
                }
                // A new login may have arrived meanwhile, and the old one's end no longer matters.
                let _ = self.take_up_file(id, &mut state).await;
                let error = failure.into_error();
                let now = self.clock.now();
                let recorded =
                    self.host
                        .runtime()
                        .record_refresh(id, base, Err(error.clone()), now);
                match self.credential(id) {
                    Some(current) if recorded.is_err() => Ok(current),
                    _ => Err(TokenError::Failed(error)),
                }
            }
        }
    }

    /// Bring the file and the runtime together.
    async fn take_up_file(&self, id: &str, state: &mut AccountState) -> Result<(), StoreError> {
        if let Some(unsaved) = &state.unsaved {
            match self.save(id, &unsaved.base, &unsaved.fields).await {
                Ok(Saved::Written(file) | Saved::Superseded(file)) => {
                    state.unsaved = None;
                    self.adopt(&file);
                }
                // The file still has the old tokens, so nothing in it may be taken up.
                Err(StoreError::Write(_) | StoreError::Busy) => return Ok(()),
                Err(error) => return Err(error),
            }
        }
        let account = id.to_string();
        if let Some(file) = self
            .with_store(move |store| store.changed(&account))
            .await?
        {
            self.adopt(&file);
        }
        Ok(())
    }

    async fn save(
        &self,
        id: &str,
        base: &Credential,
        fields: &FieldUpdate,
    ) -> Result<Saved, StoreError> {
        let (id, base, fields) = (id.to_string(), base.clone(), fields.clone());
        self.with_store(move |store| store.save_refresh(&id, &base, &fields))
            .await
    }

    async fn with_store<R: Send + 'static>(
        &self,
        work: impl FnOnce(&CredentialStore) -> Result<R, StoreError> + Send + 'static,
    ) -> Result<R, StoreError> {
        let store = self.store.clone();
        let done = tokio::task::spawn_blocking(move || work(&store)).await;
        done.unwrap_or(Err(StoreError::Write(io::ErrorKind::Interrupted)))
    }

    /// Take the file's content for an account the runtime knows. Its model list stays.
    fn adopt(&self, file: &LoadedCredential) {
        let mut runtime = self.host.runtime();
        let Some(account) = runtime.account(&file.profile.id) else {
            return;
        };
        let mut profile = file.profile.clone();
        profile.models = account.profile.models.clone();
        if profile != account.profile {
            runtime.upsert(profile, self.clock.now());
        }
        drop(runtime);
        self.host.file_changed(file);
    }

    /// Save new tokens, then put them in use. Returns the account's credential afterwards.
    async fn save_tokens(
        &self,
        id: &str,
        state: &mut AccountState,
        base: &Credential,
        fields: FieldUpdate,
    ) -> Credential {
        let unsaved = match state.unsaved.take() {
            Some(mut earlier) => {
                earlier.fields.extend(fields);
                earlier
            }
            None => Unsaved {
                base: base.clone(),
                fields,
            },
        };
        let mut metadata = base.metadata().clone();
        unsaved.fields.apply(&mut metadata);
        let refreshed = Credential::from_metadata(metadata);
        let publish = |credential: Credential| {
            // Fails only when the account was removed or given another login, which then stands.
            let _ = self
                .host
                .runtime()
                .record_refresh(id, base, Ok(credential), self.clock.now());
        };
        match self.save(id, &unsaved.base, &unsaved.fields).await {
            Ok(Saved::Written(file)) => {
                publish(file.profile.credential.clone());
                self.host.file_changed(&file);
            }
            Ok(Saved::Superseded(file)) => self.adopt(&file),
            Err(error) => {
                publish(refreshed.clone());
                state.unsaved = Some(unsaved);
                self.host.save_failed(id, &error);
            }
        }
        self.credential(id).unwrap_or(refreshed)
    }

    /// Claude's token answer does not say whose tokens they are. Failures change nothing.
    async fn update_identity(&self, id: &str, state: &mut AccountState, credential: &Credential) {
        let Some(token) = credential.token() else {
            return;
        };
        let Some(identity) = claude_profile(&self.transport, &*self.clock, token).await else {
            return;
        };
        if !identity.changes(credential.metadata()) {
            return;
        }
        if let Some(unsaved) = &mut state.unsaved {
            unsaved.fields.extend(identity);
        } else if let Ok(Saved::Written(file) | Saved::Superseded(file)) =
            self.save(id, credential, &identity).await
        {
            self.adopt(&file);
        }
    }

    /// Ask the provider for new tokens, up to three times.
    async fn new_tokens(
        &self,
        provider: Provider,
        refresh_token: &str,
    ) -> Result<FieldUpdate, Failure> {
        let mut reply_lost = false;
        let mut attempt = 1;
        loop {
            let mut failure = match self.ask_for_tokens(provider, refresh_token).await {
                Ok(fields) => return Ok(fields),
                Err(failure) => failure,
            };
            if reply_lost && failure.code == "invalid_grant" {
                failure.message.push_str(LOST_REPLY);
            }
            reply_lost |= failure.status == 0;
            if !failure.retryable || attempt == ATTEMPTS || self.closing() {
                return Err(failure);
            }
            self.clock.sleep(attempt * SECOND).await;
            if self.closing() {
                return Err(failure);
            }
            attempt += 1;
        }
    }

    async fn ask_for_tokens(
        &self,
        provider: Provider,
        refresh_token: &str,
    ) -> Result<FieldUpdate, Failure> {
        let (request, limit) = match provider {
            Provider::Claude => (claude_token_request(refresh_token), CLAUDE_TIMEOUT),
            Provider::Codex => (codex_token_request(refresh_token), CODEX_TIMEOUT),
        };
        let answer = exchange(&self.transport, &*self.clock, request, limit)
            .await
            .map_err(|error| {
                Failure::no_answer(format!(
                    "token refresh request failed: {}",
                    error.0.replace(refresh_token, "[redacted]")
                ))
            })?;
        let now = self.clock.now();
        if answer.status != StatusCode::OK {
            return Err(Failure::from_answer(provider, &answer, refresh_token, now));
        }
        token_fields(provider, &answer.body, now)
    }
}

// --- What is sent and what comes back ---

pub(crate) struct TokenAnswer {
    pub(crate) status: StatusCode,
    headers: HeaderMap,
    pub(crate) body: Vec<u8>,
}

/// Send one request and read its whole answer, within `limit`.
pub(crate) async fn exchange<T: Transport>(
    transport: &T,
    clock: &dyn Clock,
    request: UpstreamRequest,
    limit: Millis,
) -> Result<TokenAnswer, TransportError> {
    let answer = pin!(async {
        let mut response = transport.send(request).await?;
        let mut body = Vec::new();
        while let Some(chunk) = response.body.chunk().await? {
            if body.len() + chunk.len() > MAX_ANSWER {
                return Err(TransportError("the answer is too long".into()));
            }
            body.extend(chunk);
        }
        Ok(TokenAnswer {
            status: response.status,
            headers: response.headers,
            body,
        })
    });
    match select(answer, clock.sleep(limit)).await {
        Either::Left((answer, _)) => answer,
        Either::Right(_) => Err(TransportError(format!(
            "no answer within {} seconds",
            limit / SECOND
        ))),
    }
}

/// Whose token this is, as the fields of a credential file.
pub(crate) async fn claude_profile<T: Transport>(
    transport: &T,
    clock: &dyn Clock,
    token: &str,
) -> Option<FieldUpdate> {
    let mut bearer = HeaderValue::try_from(format!("Bearer {token}")).ok()?;
    bearer.set_sensitive(true);
    let mut headers = claude_headers();
    headers.insert(AUTHORIZATION, bearer);
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    let request = UpstreamRequest {
        method: Method::GET,
        url: CLAUDE_PROFILE_URL.into(),
        headers,
        body: Vec::new(),
    };
    let answer = exchange(transport, clock, request, CLAUDE_PROFILE_TIMEOUT)
        .await
        .ok()?;
    if !answer.status.is_success() {
        return None;
    }
    let profile: Value = serde_json::from_slice(&answer.body).ok()?;
    let text = |path: &str| profile.pointer(path).and_then(Value::as_str);
    text("/account/uuid").filter(|uuid| !uuid.trim().is_empty())?;
    let mut fields = FieldUpdate::default();
    fields.set_text("email", text("/account/email"));
    fields.set_text("account_uuid", text("/account/uuid"));
    fields.set_text("organization_uuid", text("/organization/uuid"));
    fields.set_text("organization_name", text("/organization/name"));
    Some(fields)
}

fn claude_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/json, text/plain, */*"),
    );
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(USER_AGENT, HeaderValue::from_static(CLAUDE_USER_AGENT));
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    headers.insert(CONNECTION, HeaderValue::from_static("close"));
    headers
}

fn claude_token_request(refresh_token: &str) -> UpstreamRequest {
    claude_token_call(&json!({
        "client_id": CLAUDE_CLIENT_ID,
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
        "scope": CLAUDE_SCOPE,
    }))
}

pub(crate) fn claude_token_call(body: &Value) -> UpstreamRequest {
    UpstreamRequest {
        method: Method::POST,
        url: CLAUDE_TOKEN_URL.into(),
        headers: claude_headers(),
        body: body.to_string().into_bytes(),
    }
}

fn codex_token_request(refresh_token: &str) -> UpstreamRequest {
    codex_token_call(&[
        ("client_id", CODEX_CLIENT_ID),
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("scope", CODEX_SCOPE),
    ])
}

pub(crate) fn codex_token_call(fields: &[(&str, &str)]) -> UpstreamRequest {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    headers.insert(USER_AGENT, HeaderValue::from_static(CODEX_USER_AGENT));
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    // The URL type has the form encoder; only its query is used.
    let mut form = Url::parse(CODEX_TOKEN_URL).expect("a constant URL");
    form.query_pairs_mut().extend_pairs(fields);
    let body = form.query().unwrap_or_default().as_bytes().to_vec();
    UpstreamRequest {
        method: Method::POST,
        url: CODEX_TOKEN_URL.into(),
        headers,
        body,
    }
}

/// The fields a token answer changes in the credential file.
pub(crate) fn token_fields(
    provider: Provider,
    body: &[u8],
    now: Millis,
) -> Result<FieldUpdate, Failure> {
    let unusable =
        |why: &str| Failure::no_answer(format!("token refresh answer is not usable: {why}"));
    let answer: Map<String, Value> =
        serde_json::from_slice(body).map_err(|_| unusable("not a JSON object"))?;
    let text = |key: &str| {
        answer
            .get(key)
            .and_then(Value::as_str)
            .filter(|v| !v.trim().is_empty())
    };
    let access_token = text("access_token").ok_or_else(|| unusable("no access token"))?;
    let lifetime = answer
        .get("expires_in")
        .and_then(Value::as_i64)
        .filter(|seconds| *seconds > 0);
    // Go writes whole seconds.
    let now = now - now.rem_euclid(SECOND);
    let expiry =
        lifetime.map(|seconds| format_time(now.saturating_add(seconds.saturating_mul(SECOND))));

    let mut fields = FieldUpdate::default();
    fields.set("access_token", access_token);
    // Without a new one the old one stays valid.
    fields.set_text("refresh_token", text("refresh_token"));
    fields.set("expired", expiry);
    fields.set("last_refresh", format_time(now));
    match provider {
        Provider::Claude => fields.set("type", "claude"),
        Provider::Codex => {
            fields.set("type", "codex");
            fields.set_text("id_token", text("id_token"));
            if let Some(claims) = text("id_token").and_then(jwt_claims) {
                let account = claims
                    .get("https://api.openai.com/auth")
                    .and_then(|auth| auth.get("chatgpt_account_id"));
                fields.set_text("account_id", account.and_then(Value::as_str));
                fields.set_text("email", claims.get("email").and_then(Value::as_str));
            }
        }
    }
    Ok(fields)
}

/// Read without checking the signature: the token came from the provider itself.
pub(crate) fn jwt_claims(token: &str) -> Option<Value> {
    let mut parts = token.split('.');
    let (Some(_), Some(payload), Some(_), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?).ok()
}

/// Why there are no new tokens. It holds no token and no answer body.
pub(crate) struct Failure {
    /// 0 without a usable answer. The refresh token may have been replaced all the same.
    status: u16,
    code: String,
    message: String,
    retryable: bool,
    limited_until: Option<Millis>,
}

impl Failure {
    fn no_answer(message: String) -> Failure {
        Failure {
            status: 0,
            code: String::new(),
            message,
            retryable: true,
            limited_until: None,
        }
    }

    fn from_answer(
        provider: Provider,
        answer: &TokenAnswer,
        refresh_token: &str,
        now: Millis,
    ) -> Failure {
        let status = answer.status.as_u16();
        let code = error_code(&answer.body, refresh_token);
        let mut message = format!("token refresh failed with status {status}");
        if !code.is_empty() {
            message.push_str(&format!(": {code}"));
        }
        let refused = status < 500 && REFUSALS.contains(&code.as_str());
        let limited = provider == Provider::Claude && status == 429;
        let retryable = match provider {
            Provider::Claude => status >= 500,
            Provider::Codex => !refused && status != 401,
        };
        let limited_until = limited.then(|| now + rate_limit(&answer.headers, now));
        Failure {
            status,
            code,
            message,
            retryable,
            limited_until,
        }
    }

    fn into_error(self) -> RuntimeError {
        RuntimeError {
            code: self.code,
            message: self.message,
            retryable: self.retryable,
            // A recovered usage quota clears a 429, and this one is not about usage. The message
            // still names the status.
            http_status: if self.status == 429 { 0 } else { self.status },
        }
    }
}

/// The provider's name for what went wrong, if it looks like one and does not hold `secret`.
pub(crate) fn error_code(body: &[u8], secret: &str) -> String {
    let text = String::from_utf8_lossy(body).to_lowercase();
    if let Some(refusal) = REFUSALS.iter().find(|refusal| text.contains(*refusal)) {
        return (*refusal).into();
    }
    let Ok(answer) = serde_json::from_slice::<Value>(body) else {
        return String::new();
    };
    let is_name = |code: &&str| {
        (1..=MAX_CODE).contains(&code.len())
            && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
            && !code.contains(secret)
    };
    let named = ["/error/code", "/error/type", "/error", "/code"]
        .iter()
        .find_map(|path| answer.pointer(path).and_then(Value::as_str).filter(is_name));
    named.unwrap_or_default().into()
}

fn rate_limit(headers: &HeaderMap, now: Millis) -> Millis {
    let text = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
    };
    let number = |text: &str, unit: f64| {
        text.parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .map(|n| (n * unit) as Millis)
    };
    let wait = text("retry-after")
        .and_then(|t| number(t, 1000.0).or_else(|| http_date(t).map(|at| at - now)));
    let wait = wait.or_else(|| text("retry-after-ms").and_then(|t| number(t, 1.0)));
    wait.unwrap_or(MIN_RATE_LIMIT)
        .clamp(MIN_RATE_LIMIT, MAX_RATE_LIMIT)
}

/// `Sun, 06 Nov 1994 08:49:37 GMT`, the only form still sent.
fn http_date(text: &str) -> Option<Millis> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let parts: Vec<&str> = text.split_once(", ")?.1.split(' ').collect();
    let [day, month, year, time, "GMT"] = parts[..] else {
        return None;
    };
    let month = MONTHS.iter().position(|name| *name == month)? + 1;
    parse_time(&format!("{year}-{month:02}-{day}T{time}Z"))
}
