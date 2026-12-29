//! The part of the Go proxy's management API that pool-core's refresh cycle and the pool service
//! use, with its paths and documents.
//!
//! Ported from CLIProxyAPI `5b27856` with `proxy-build/pool.patch`
//! (`internal/api/handlers/management`). Always served:
//!
//! - `GET auth-files`: each account's identity, routing view, refresh failure and model list.
//! - `POST recover-quota`: clears quota blocks a fresh usage read has shown to be over.
//! - `GET outage-holds`: how many requests wait for a provider to recover.
//!
//! Not found until the host gives what each needs:
//!
//! - `PATCH auth-files/fields`, after [`Management::serve_fields`]: sets an account's `priority`
//!   and `pool_refill_route`, in its file and at once in the runtime.
//! - `POST api-call`, after [`Management::serve_api_calls`]: see [`crate::api_call`].
//! - `GET client-versions`, after [`Management::serve_client_versions`]: see
//!   [`crate::client_versions`].
//! - `POST live-models/refresh`, after [`Management::serve_model_refresh`]: starts a read of every
//!   account's model list. `auth-files` tells how it went.
//! - `GET usage-queue?count=`, after [`Management::serve_usage`]: takes the oldest records out of
//!   the [`UsageQueue`], one without a `count`.
//! - `GET anthropic-auth-url`, `GET codex-auth-url` and `POST oauth-callback`, after
//!   [`Management::serve_signin`]: see [`crate::signin`].
//!
//! The host sends each [`Answer`] as JSON, saves the runtime's cooldown records after a recovery,
//! and calls [`Management::set_accounts`] whenever it loads credentials or model lists.
//! `/healthz` is the host's own.
//!
//! # Where the port knowingly differs
//!
//! - Only a loopback peer is answered, and only a Bearer key is read. Go also took
//!   `X-Management-Key`, and banned an address for 30 minutes after five wrong keys, which on
//!   loopback would lock out the pool service itself.
//! - `auth-files` lists only the fields its callers read.
//! - `auth-files` has `pool_refill_route` only while `PATCH auth-files/fields` is served, since
//!   its presence tells the pool service that it may write that field.
//! - `PATCH auth-files/fields` takes no other field, and checks both.
//! - `id_token.chatgpt_account_id` is the file's `account_id`, which the Go proxy copies from
//!   that claim when it signs in or refreshes, and which requests are sent with.
//! - A list not read yet is shown as `pending` at once, not after the first failed read.

use std::collections::BTreeMap;
use std::fmt;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use http::{header, HeaderMap, Method, StatusCode};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::account_runtime::{
    format_time, Account, Credential, CredentialKind, Millis, RecoverQuotaRequest, RecoveryError,
};
use crate::api_call::{self, Provider, ProviderCall};
use crate::client_versions::ClientVersions;
use crate::config::{ListCheck, LoadedCredential, ModelCatalog};
use crate::credential_store::{CredentialStore, StoreError};
use crate::service::{Service, Transport};
use crate::signin::SignIns;
use crate::usage::UsageQueue;

const PREFIX: &str = "/v0/management/";
/// How Go writes a time that is not set.
pub(crate) const NEVER: &str = "0001-01-01T00:00:00Z";
const REFILL_ROUTE: &str = "pool_refill_route";

pub struct ManagementRequest<'a> {
    /// The connection's own address, never one a header claims.
    pub peer: IpAddr,
    pub method: &'a Method,
    /// With the query, which `usage-queue` reads.
    pub path: &'a str,
    pub headers: &'a HeaderMap,
    pub body: &'a [u8],
}

#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub status: StatusCode,
    pub body: Value,
}

impl Answer {
    pub(crate) fn ok(body: Value) -> Answer {
        Answer {
            status: StatusCode::OK,
            body,
        }
    }

    pub(crate) fn error(status: StatusCode, message: &str) -> Answer {
        Answer {
            status,
            body: json!({ "error": message }),
        }
    }

    fn not_found() -> Answer {
        Answer::error(StatusCode::NOT_FOUND, "not found")
    }
}

pub enum Reply {
    Answer(Answer),
    /// The provider gives the answer: await [`ProviderCall::send`].
    Call(ProviderCall),
}

/// The credential file no longer names the account it was loaded for. Loading again may work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChanged {
    pub path: PathBuf,
}

impl fmt::Display for FileChanged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} changed while it was being loaded",
            self.path.display()
        )
    }
}

impl std::error::Error for FileChanged {}

/// What a listing says about an account that the runtime does not know.
struct Listed {
    name: String,
    path: String,
    email: Option<String>,
    chatgpt_account_id: Option<String>,
    /// When its model list was read, and how many models it has.
    list: Option<(Option<Millis>, usize)>,
    /// The latest attempt to read it.
    check: Option<ListCheck>,
}

pub struct Management {
    /// `None` refuses everyone.
    key: Option<Key>,
    accounts: Mutex<BTreeMap<String, Listed>>,
    store: OnceLock<Arc<CredentialStore>>,
    provider: OnceLock<Arc<dyn Provider>>,
    versions: OnceLock<ClientVersions>,
    refresh_models: OnceLock<Box<dyn Fn() -> bool + Send + Sync>>,
    usage: OnceLock<Arc<UsageQueue>>,
    sign_ins: OnceLock<SignIns>,
}

enum Key {
    /// The key's hash.
    Plain([u8; 32]),
    /// The Go proxy writes a plain key back to `proxy.yaml` as bcrypt. Checking one takes tens of
    /// milliseconds, so the key that matched is remembered, by its hash.
    Bcrypt {
        text: String,
        matched: OnceLock<[u8; 32]>,
    },
}

impl Key {
    fn new(text: &str) -> Key {
        if ["$2a$", "$2b$", "$2y$"]
            .iter()
            .any(|version| text.starts_with(version))
        {
            return Key::Bcrypt {
                text: text.into(),
                matched: OnceLock::new(),
            };
        }
        Key::Plain(hash(text))
    }

    /// Comparing hashes: how long it takes says nothing useful about the key.
    fn matches(&self, given: &str) -> bool {
        match self {
            Key::Plain(key) => hash(given) == *key,
            Key::Bcrypt { text, matched } => {
                if let Some(key) = matched.get() {
                    return hash(given) == *key;
                }
                let matches = bcrypt::verify(given, text).unwrap_or(false);
                if matches {
                    let _ = matched.set(hash(given));
                }
                matches
            }
        }
    }
}

impl fmt::Debug for Management {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Management").finish_non_exhaustive()
    }
}

impl Management {
    /// `key` is plain or a bcrypt hash, as in `proxy.yaml`. A blank one closes the API, as an
    /// unset one does in Go.
    pub fn new(key: &str) -> Management {
        let key = key.trim();
        Management {
            key: (!key.is_empty()).then(|| Key::new(key)),
            accounts: Mutex::default(),
            store: OnceLock::new(),
            provider: OnceLock::new(),
            versions: OnceLock::new(),
            refresh_models: OnceLock::new(),
            usage: OnceLock::new(),
            sign_ins: OnceLock::new(),
        }
    }

    /// Serve `PATCH auth-files/fields`. `store` must be the one refreshes save to: its locks keep
    /// the two from undoing each other. Of this and the next five only the first call counts.
    pub fn serve_fields(&self, store: Arc<CredentialStore>) {
        let _ = self.store.set(store);
    }

    /// Serve `POST api-call` through `transport`.
    pub fn serve_api_calls(&self, transport: impl Transport + 'static) {
        let _ = self.provider.set(Arc::new(transport));
    }

    /// Serve `GET client-versions`.
    pub fn serve_client_versions(&self, versions: ClientVersions) {
        let _ = self.versions.set(versions);
    }

    /// Serve `POST live-models/refresh`. `start` asks for a read of every list and returns at once,
    /// `false` when this process reads none.
    pub fn serve_model_refresh(&self, start: impl Fn() -> bool + Send + Sync + 'static) {
        let _ = self.refresh_models.set(Box::new(start));
    }

    /// Serve `GET usage-queue`.
    pub fn serve_usage(&self, queue: Arc<UsageQueue>) {
        let _ = self.usage.set(queue);
    }

    /// Serve `GET anthropic-auth-url`, `GET codex-auth-url` and `POST oauth-callback`. Then
    /// [`Management::reply`] must be called within a Tokio runtime.
    pub fn serve_signin(&self, sign_ins: SignIns) {
        let _ = self.sign_ins.set(sign_ins);
    }

    /// Take what the files say, in place of what they said before. Reads the credential files
    /// again, so it blocks. On an error nothing changes.
    pub fn set_accounts(
        &self,
        credentials: &[LoadedCredential],
        catalog: &ModelCatalog,
    ) -> Result<(), FileChanged> {
        let accounts = credentials
            .iter()
            .map(|c| Ok((c.profile.id.clone(), listed(c, catalog)?)))
            .collect::<Result<BTreeMap<_, _>, FileChanged>>()?;
        *self.accounts() = accounts;
        Ok(())
    }

    /// [`Management::reply`] for a host that sends no provider calls: `api-call` is not found.
    pub fn answer<T: Transport>(
        &self,
        service: &Service<T>,
        request: &ManagementRequest<'_>,
        now: Millis,
    ) -> Option<Answer> {
        Some(match self.reply(service, request, now)? {
            Reply::Answer(answer) => answer,
            Reply::Call(_) => Answer::not_found(),
        })
    }

    /// The reply, or `None` for a path outside this API. Blocks: on a credential file that is
    /// written, and for tens of milliseconds on a hashed key that has not matched yet.
    pub fn reply<T: Transport>(
        &self,
        service: &Service<T>,
        request: &ManagementRequest<'_>,
        now: Millis,
    ) -> Option<Reply> {
        let (path, query) = request.path.split_once('?').unwrap_or((request.path, ""));
        let endpoint = path.strip_prefix(PREFIX)?;
        if let Err(refused) = self.authorize(request) {
            return Some(Reply::Answer(refused));
        }
        let answer = match (request.method.as_str(), endpoint) {
            ("GET", "auth-files") => self.auth_files(service, now),
            ("GET", "outage-holds") => Answer::ok(json!(service.runtime().hold_status(now))),
            ("POST", "recover-quota") => recover_quota(service, request.body, now),
            ("PATCH", "auth-files/fields") => match self.store.get() {
                Some(store) => self
                    .set_fields(store, service, request.body, now)
                    .unwrap_or_else(|refused| refused),
                None => Answer::not_found(),
            },
            ("POST", "api-call") => match self.provider.get() {
                Some(provider) => {
                    match api_call::prepare(provider.clone(), service, request.body) {
                        Ok(call) => return Some(Reply::Call(call)),
                        Err(refused) => refused,
                    }
                }
                None => Answer::not_found(),
            },
            ("GET", "client-versions") => self
                .versions
                .get()
                .map_or_else(Answer::not_found, |versions| {
                    Answer::ok(versions.report(now))
                }),
            ("POST", "live-models/refresh") => {
                self.refresh_models
                    .get()
                    .map_or_else(Answer::not_found, |start| match start() {
                        true => Answer {
                            status: StatusCode::ACCEPTED,
                            body: json!({ "started": true }),
                        },
                        false => {
                            Answer::error(StatusCode::CONFLICT, "live model lists are not running")
                        }
                    })
            }
            ("GET", "usage-queue") => self
                .usage
                .get()
                .map_or_else(Answer::not_found, |queue| take_usage(queue, query, now)),
            ("GET", "anthropic-auth-url" | "codex-auth-url") | ("POST", "oauth-callback") => {
                match self.sign_ins.get() {
                    Some(sign_ins) => sign_ins.answer(endpoint, query, request.body, now),
                    None => Answer::not_found(),
                }
            }
            _ => Answer::not_found(),
        };
        Some(Reply::Answer(answer))
    }

    fn accounts(&self) -> MutexGuard<'_, BTreeMap<String, Listed>> {
        self.accounts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn authorize(&self, request: &ManagementRequest<'_>) -> Result<(), Answer> {
        if !request.peer.to_canonical().is_loopback() {
            return Err(Answer::error(
                StatusCode::FORBIDDEN,
                "remote management disabled",
            ));
        }
        let Some(key) = &self.key else {
            return Err(Answer::error(
                StatusCode::FORBIDDEN,
                "remote management key not set",
            ));
        };
        let given = request
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok());
        let given = given
            .and_then(|v| v.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"));
        let Some((_, given)) = given else {
            return Err(Answer::error(
                StatusCode::UNAUTHORIZED,
                "missing management key",
            ));
        };
        if !key.matches(given) {
            return Err(Answer::error(
                StatusCode::UNAUTHORIZED,
                "invalid management key",
            ));
        }
        Ok(())
    }

    fn auth_files<T: Transport>(&self, service: &Service<T>, now: Millis) -> Answer {
        let listed = self.accounts();
        let runtime = service.runtime();
        let files = runtime.accounts().map(|account| {
            let mut entry = entry(account, listed.get(&account.profile.id), now);
            if account.profile.provider == "claude" && self.store.get().is_some() {
                let route = account.profile.credential.metadata().get(REFILL_ROUTE);
                entry[REFILL_ROUTE] = route.cloned().unwrap_or_default();
            }
            entry
        });
        Answer::ok(json!({ "files": files.collect::<Vec<Value>>() }))
    }

    /// `Err` is a refusal.
    fn set_fields<T: Transport>(
        &self,
        store: &CredentialStore,
        service: &Service<T>,
        body: &[u8],
        now: Millis,
    ) -> Result<Answer, Answer> {
        let refuse = |message: &str| Answer::error(StatusCode::BAD_REQUEST, message);
        let mut fields: Map<String, Value> =
            serde_json::from_slice(body).map_err(|_| refuse("invalid request body"))?;
        let name = fields.remove("name");
        let name = name
            .as_ref()
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let name = name.ok_or_else(|| refuse("name is required"))?;
        if fields.is_empty() {
            return Err(refuse("no fields to update"));
        }
        for (key, value) in &fields {
            match key.as_str() {
                "priority" if value.is_i64() => {}
                "priority" => return Err(refuse("priority must be an integer")),
                REFILL_ROUTE if value.is_object() || value.is_null() => {}
                REFILL_ROUTE => return Err(refuse("pool_refill_route must be an object or null")),
                _ => return Err(refuse("only priority and pool_refill_route can be set")),
            }
        }
        let missing = || Answer::error(StatusCode::NOT_FOUND, "auth file not found");
        let id = self.account_named(service, name).ok_or_else(missing)?;
        let file = store
            .set_fields(&id, &fields)
            .map_err(|error| match error {
                StoreError::UnknownAccount | StoreError::Missing => missing(),
                error => Answer::error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("failed to update auth: {error}"),
                ),
            })?;

        // Only the settings: the tokens in use can be newer than the file's.
        let mut runtime = service.runtime();
        let current = runtime.account(&id).map(|account| account.profile.clone());
        if let Some(current) = current {
            let mut profile = current.clone();
            profile.priority = file.profile.priority;
            if let (Some(route), CredentialKind::Oauth) =
                (fields.remove(REFILL_ROUTE), current.credential.kind())
            {
                let mut metadata = current.credential.metadata().clone();
                metadata.insert(REFILL_ROUTE.into(), route);
                profile.credential = Credential::from_metadata(metadata);
            }
            if profile != current {
                runtime.upsert(profile, now);
            }
        }
        Ok(Answer::ok(json!({ "status": "ok" })))
    }

    /// The id of the account with this id or file name.
    fn account_named<T: Transport>(&self, service: &Service<T>, name: &str) -> Option<String> {
        if service.runtime().account(name).is_some() {
            return Some(name.into());
        }
        self.accounts()
            .iter()
            .find(|(_, listed)| listed.name == name)
            .map(|(id, _)| id.clone())
    }
}

fn hash(key: &str) -> [u8; 32] {
    Sha256::digest(key.as_bytes()).into()
}

fn take_usage(queue: &UsageQueue, query: &str, now: Millis) -> Answer {
    let count = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("count="))
        .filter(|count| !count.is_empty());
    match count.map_or(Ok(1), str::parse::<usize>) {
        Ok(count) if count > 0 => Answer::ok(Value::Array(queue.pop(count, now))),
        _ => Answer::error(StatusCode::BAD_REQUEST, "count must be a positive integer"),
    }
}

fn listed(credential: &LoadedCredential, catalog: &ModelCatalog) -> Result<Listed, FileChanged> {
    let changed = || FileChanged {
        path: credential.path.clone(),
    };
    let data = std::fs::read(&credential.path).map_err(|_| changed())?;
    let file: Map<String, Value> = serde_json::from_slice(&data).map_err(|_| changed())?;
    let text = |key: &str| {
        file.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    for key in ["account_id", "email"] {
        let prefix = format!("{key}=");
        let loaded = credential
            .catalog_account
            .split('|')
            .find_map(|part| part.strip_prefix(&prefix));
        if text(key).map(str::to_lowercase).as_deref() != loaded {
            return Err(changed());
        }
    }
    let codex = credential.profile.provider == "codex";
    Ok(Listed {
        name: credential
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        path: credential.path.display().to_string(),
        email: text("email").map(String::from),
        chatgpt_account_id: text("account_id").filter(|_| codex).map(String::from),
        list: catalog
            .list_for(credential)
            .map(|l| (l.fetched_at, l.models.len())),
        check: catalog.check_for(credential).cloned(),
    })
}

fn entry(account: &Account, listed: Option<&Listed>, now: Millis) -> Value {
    let profile = &account.profile;
    let mut entry = json!({
        "id": profile.id,
        "auth_index": profile.auth_index,
        "name": listed.map_or(&profile.id, |l| &l.name),
        "provider": profile.provider,
        "disabled": profile.disabled,
        "priority": profile.priority,
        "status_message": account.status_message,
        "routing": account.routing_observation(now),
    });
    if let Some(failure) = &account.refresh_failure {
        entry["refresh_error"] = json!({
            "code": failure.code,
            "http_status": failure.http_status,
            "message": failure.message,
            "since": format_time(failure.since),
            "last_failed_at": format_time(failure.at),
            "attempts": failure.attempts,
        });
    }
    let Some(listed) = listed else { return entry };
    entry["path"] = json!(listed.path);
    if let Some(email) = &listed.email {
        entry["email"] = json!(email);
    }
    if let Some(id) = &listed.chatgpt_account_id {
        entry["id_token"] = json!({ "chatgpt_account_id": id });
    }
    // A disabled account's list is not kept up to date.
    if !profile.disabled {
        let (source, fetched_at, models) = match listed.list {
            Some((at, models)) => ("live", at, models),
            None => ("pending", None, 0),
        };
        let fetched_at = fetched_at.map_or(NEVER.into(), format_time);
        let checked_at = listed
            .check
            .as_ref()
            .map_or(NEVER.into(), |check| format_time(check.at));
        entry["live_models"] = json!({ "source": source, "fetched_at": fetched_at, "checked_at": checked_at, "models": models });
        if let Some(error) = listed.check.as_ref().and_then(|check| check.error.as_ref()) {
            entry["live_models"]["error"] = json!(error);
        }
    }
    entry
}

fn recover_quota<T: Transport>(service: &Service<T>, body: &[u8], now: Millis) -> Answer {
    let Ok(request) = serde_json::from_slice::<RecoverQuotaRequest>(body) else {
        return Answer::error(StatusCode::BAD_REQUEST, "invalid recovery request");
    };
    let recovered = service.runtime().recover_quota(&request, now);
    match recovered {
        Ok(response) => Answer::ok(json!(response)),
        Err(RecoveryError::Invalid) => Answer::error(
            StatusCode::BAD_REQUEST,
            "auth_index, generation and observed_after are required",
        ),
        Err(RecoveryError::NotFound) => Answer::error(StatusCode::NOT_FOUND, "auth not found"),
        Err(RecoveryError::Conflict) => {
            Answer::error(StatusCode::CONFLICT, "routing changed; obtain fresh status")
        }
    }
}
