//! Builds a ready [`Service`] from the files the Go proxy leaves (credentials and model lists), a
//! real clock and a real transport, and keeps it in step with the credential files.
//!
//! Loading only reads and blocks on the file system. [`Host::keep_accounts`] then takes up
//! credential files that are added, changed or deleted, and refreshes tokens, but only when
//! [`HostConfig::refresh`] says that this process owns that.
//!
//! With [`HostConfig::model_lists`] on, it also asks the providers for each account's model list:
//! at once for a new account or another one in the same file, then every
//! [`ModelListConfig::interval`], and a minute after a failure. A failed read keeps the last good
//! list, which is never used for another account. Changed lists are saved, each time as a whole
//! file, so a restart begins with them. Otherwise the lists are only read from that file, once.
//!
//! The caller still owns the listener, client authentication and saved cooldowns, and serves the
//! [`Management`] API that [`Host::management`] makes. Errors, `Debug` and what is written to
//! standard error name accounts, files and positions, never a file's contents.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::future::{select, Either};
use http::HeaderMap;
use serde_json::{Map, Value};
use tokio::sync::Notify;

use crate::account_runtime::{
    AccountProfile, AccountRuntime, CooldownRecord, CredentialKind, Millis, RuntimeConfig,
};
use crate::client_versions::ClientVersions;
use crate::config::{
    catalog_account, load_credentials, load_model_catalog, CatalogModel, ConfigError, ListCheck,
    LoadedCredential, ModelCatalog, ModelList, SkippedFile,
};
use crate::cooldown_file;
use crate::credential_store::{write_whole, CredentialStore, StoreError};
use crate::live_models::{self, ListAccount};
use crate::management::Management;
use crate::models::{CodexTemplates, InvalidTemplate, Models};
use crate::reqwest_transport::ReqwestTransport;
use crate::service::{
    Clock, ModelInfo, ModelThinking, RenewToken, Service, ServiceConfig, Transport,
};
use crate::signin::SignIns;
use crate::token_refresh::{next_refresh_at, RefreshConfig, RefreshHost, Refresher, TokenError};

/// How often the credential files are looked at.
const PASS_INTERVAL: Millis = 5_000;
/// The least time between two reads of a list, unless the management API asks.
const MIN_LIST_INTERVAL: Millis = 60_000;
/// The same after a failed read, and for an account without a list, which serves nothing.
const LIST_RETRY: Millis = 60_000;
/// How long the first reads wait for the installed clients' versions.
const VERSION_WAIT: Millis = 20_000;

/// The system's time and Tokio's timer. [`Clock::sleep`] needs a Tokio runtime with time enabled.
#[derive(Clone, Copy, Debug, Default)]
pub struct TokioClock;

impl Clock for TokioClock {
    fn now(&self) -> Millis {
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Millis::try_from(since.as_millis()).unwrap_or(Millis::MAX)
    }

    fn sleep(&self, wait: Millis) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        let wait = Duration::from_millis(u64::try_from(wait).unwrap_or(0));
        Box::pin(async move { tokio::time::sleep(wait).await })
    }
}

#[derive(Clone, Debug)]
pub struct HostConfig {
    /// The Go proxy's `auth-dir`.
    pub auth_dir: PathBuf,
    /// Its `live-models.json`. Without the file no account offers a model.
    pub model_catalog: PathBuf,
    /// Whether this process reads the lists in `model_catalog` again. Off by default.
    pub model_lists: ModelListConfig,
    /// What those reads, and requests of other clients to Claude, say the client is.
    pub client_versions: ClientVersions,
    /// Go's `codex_client_models.json`, which Codex's model list needs (see [`Models::new`]).
    pub codex_templates: Option<PathBuf>,
    pub multi_agent_v2: bool,
    pub runtime: RuntimeConfig,
    /// `models` is replaced with what the catalog says, `client_versions` with the ones above.
    pub service: ServiceConfig,
    /// Whether this process refreshes tokens. Off by default: see [`crate::token_refresh`].
    pub refresh: RefreshConfig,
    /// Take up the cooldowns in the auth directory, and keep them there while this process owns
    /// it ([`RefreshConfig::owner`]).
    pub save_cooldowns: bool,
}

impl HostConfig {
    pub fn new(auth_dir: impl Into<PathBuf>, model_catalog: impl Into<PathBuf>) -> HostConfig {
        HostConfig {
            auth_dir: auth_dir.into(),
            model_catalog: model_catalog.into(),
            model_lists: ModelListConfig::default(),
            client_versions: ClientVersions::new("", "", 0),
            codex_templates: None,
            multi_agent_v2: false,
            runtime: RuntimeConfig::default(),
            service: ServiceConfig::default(),
            refresh: RefreshConfig::default(),
            save_cooldowns: false,
        }
    }
}

/// `live-models` in `proxy.yaml`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelListConfig {
    pub enabled: bool,
    /// How old a list may get. At least a minute.
    pub interval: Millis,
}

impl Default for ModelListConfig {
    fn default() -> ModelListConfig {
        ModelListConfig {
            enabled: false,
            interval: 15 * 60 * 1000,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostError {
    Config(ConfigError),
    /// The credential file no longer names the account it was loaded for. Loading again may work.
    AccountChanged {
        path: PathBuf,
    },
    /// The file of Codex's client entries cannot be used.
    Templates {
        path: PathBuf,
        error: InvalidTemplate,
    },
    /// The HTTP client could not be built.
    Client(String),
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HostError::Config(error) => error.fmt(f),
            HostError::AccountChanged { path } => {
                write!(f, "{} changed while it was being loaded", path.display())
            }
            HostError::Templates { path, error } => write!(f, "{}: {error}", path.display()),
            HostError::Client(error) => write!(f, "cannot build the HTTP client: {error}"),
        }
    }
}

impl std::error::Error for HostError {}

impl From<ConfigError> for HostError {
    fn from(error: ConfigError) -> HostError {
        HostError::Config(error)
    }
}

/// A loaded service, to be shared by every request.
///
/// The service asks for other tokens after a 401 only while its `Host` exists.
pub struct Host<T = ReqwestTransport> {
    accounts: Arc<Accounts<T>>,
    refresher: Arc<Refresher<T, Arc<Accounts<T>>>>,
    store: Arc<CredentialStore>,
    transport: T,
    auth_dir: PathBuf,
    owner: bool,
    model_lists: ModelListConfig,
    versions: ClientVersions,
    /// When the first reads no longer wait for `versions`.
    versions_by: Millis,
    /// The management API wants every list read.
    lists_wanted: Arc<Notify>,
    skipped: Vec<SkippedFile>,
    /// What is wrong with a file, by account id, so that it is reported once.
    problems: Mutex<BTreeMap<String, String>>,
    /// The cooldowns as they were last saved, `None` when that is not known.
    cooldowns: Option<Mutex<Option<Vec<CooldownRecord>>>>,
}

impl<T> fmt::Debug for Host<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Host")
            .field("skipped", &self.skipped)
            .finish_non_exhaustive()
    }
}

impl Host {
    pub fn load(config: HostConfig) -> Result<Host, HostError> {
        let client = ReqwestTransport::client_builder()
            .build()
            .map_err(|e| HostError::Client(e.to_string()))?;
        Host::with_transport(config, ReqwestTransport::new(client), Arc::new(TokioClock))
    }
}

impl<T: Transport + Clone + 'static> Host<T> {
    pub fn with_transport(
        config: HostConfig,
        transport: T,
        clock: Arc<dyn Clock>,
    ) -> Result<Host<T>, HostError> {
        let HostConfig {
            auth_dir,
            model_catalog,
            model_lists,
            client_versions,
            codex_templates,
            multi_agent_v2,
            runtime,
            mut service,
            refresh,
            save_cooldowns,
        } = config;
        let templates = match codex_templates {
            Some(path) => Some(load_templates(path)?),
            None => Some(
                CodexTemplates::builtin().map_err(|error| HostError::Templates {
                    path: PathBuf::from("<embedded Codex catalog>"),
                    error,
                })?,
            ),
        };
        let mut loaded = load_credentials(&auth_dir)?;
        let catalog = match load_model_catalog(&model_catalog) {
            // The lists are about to be read anyway, and then replace the file.
            Err(error) if model_lists.enabled => {
                eprintln!("pool-proxy: starting without model lists: {error}");
                ModelCatalog::default()
            }
            read => read?,
        };
        catalog.apply(&mut loaded.credentials);
        service.models = model_info(&catalog, &loaded.credentials);
        service.client_versions = client_versions.clone();

        let mut runtime = AccountRuntime::new(runtime);
        let now = clock.now();
        let mut chatgpt_ids = Vec::new();
        for credential in &loaded.credentials {
            if let Some(id) = chatgpt_account_id(credential)? {
                chatgpt_ids.push((credential.profile.id.clone(), id));
            }
            runtime.upsert(credential.profile.clone(), now);
        }
        let mut saved = None;
        if save_cooldowns {
            match cooldown_file::load(&auth_dir.join(cooldown_file::NAME)) {
                Ok(records) => {
                    let records = records.unwrap_or_default();
                    runtime.restore_cooldowns(&records, now);
                    saved = Some(records);
                }
                Err(error) => eprintln!("pool-proxy: starting without saved cooldowns: {error}"),
            }
        }
        let service = Service::new(transport.clone(), clock.clone(), runtime, service);
        for (account, id) in chatgpt_ids {
            service.set_chatgpt_account_id(&account, Some(id));
        }
        let models = Models::new(
            &loaded.credentials,
            &catalog,
            templates.as_ref(),
            multi_agent_v2,
        );
        if multi_agent_v2 {
            service.set_agent_models(&models.agent_list());
        }
        let store = Arc::new(CredentialStore::new(&loaded.credentials));
        let accounts = Arc::new(Accounts {
            service: Arc::new(service),
            clock: clock.clone(),
            templates,
            multi_agent_v2,
            files: Mutex::new(Files {
                credentials: loaded.credentials,
                catalog,
            }),
            models: LiveModels(Arc::new(Mutex::new(Arc::new(models)))),
            listings: Mutex::default(),
            listings_stale: AtomicBool::new(false),
            catalog_file: model_catalog,
            catalog_unsaved: AtomicBool::new(false),
            catalog_write: Mutex::default(),
        });
        let refresher = Arc::new(Refresher::new(
            refresh,
            transport.clone(),
            clock,
            store.clone(),
            accounts.clone(),
        ));
        accounts
            .service
            .set_token_renewer(Box::new(Renewer(Arc::downgrade(&refresher))));
        Ok(Host {
            accounts,
            refresher,
            store,
            transport,
            auth_dir,
            owner: refresh.owner,
            model_lists,
            versions: client_versions,
            versions_by: now.saturating_add(VERSION_WAIT),
            lists_wanted: Arc::default(),
            skipped: loaded.skipped,
            problems: Mutex::default(),
            cooldowns: (save_cooldowns && refresh.owner).then(|| Mutex::new(saved)),
        })
    }

    /// The management API, opened by `key` (see [`Management::new`]) and kept up to date with the
    /// accounts. It also sets fields in the credential files, sends `api-call`s and signs accounts
    /// in, which [`Host::keep_accounts`] then takes up. Reads the credential files again, so it
    /// blocks.
    pub fn management(&self, key: &str) -> Result<Arc<Management>, HostError> {
        let files = lock(&self.accounts.files);
        let management = Arc::new(Management::new(key));
        let listed = management.set_accounts(&files.credentials, &files.catalog);
        listed.map_err(|changed| HostError::AccountChanged { path: changed.path })?;
        management.serve_fields(self.store.clone());
        management.serve_api_calls(self.transport.clone());
        let (enabled, wanted) = (self.model_lists.enabled, self.lists_wanted.clone());
        management.serve_model_refresh(move || {
            if enabled {
                wanted.notify_one();
            }
            enabled
        });
        let clock = self.accounts.clock.clone();
        management.serve_signin(SignIns::new(
            &self.auth_dir,
            self.store.clone(),
            self.transport.clone(),
            clock,
        ));
        lock(&self.accounts.listings).push(management.clone());
        Ok(management)
    }
}

impl<T> Host<T> {
    pub fn service(&self) -> &Arc<Service<T>> {
        &self.accounts.service
    }

    /// Files in the auth directory that gave no account when it was loaded.
    pub fn skipped(&self) -> &[SkippedFile] {
        &self.skipped
    }

    /// What `GET /v1/models` answers, kept up to date with the accounts.
    pub fn models(&self) -> LiveModels {
        self.accounts.models.clone()
    }
}

impl<T: Transport + 'static> Host<T> {
    /// Keep the accounts in step with their files, refresh due tokens and read due model lists,
    /// until dropped. A refresh that has started goes on after that; [`Host::close`] waits for it.
    pub async fn keep_accounts(self: Arc<Self>) {
        let mut running = BTreeMap::<String, tokio::task::JoinHandle<()>>::new();
        let mut reading = BTreeMap::<String, tokio::task::JoinHandle<()>>::new();
        let mut all_wanted = false;
        loop {
            running.retain(|_, tending| !tending.is_finished());
            reading.retain(|_, list| !list.is_finished());
            let host = self.clone();
            // An auth directory that cannot be read says nothing about the files in it.
            if tokio::task::spawn_blocking(move || host.read_directory())
                .await
                .unwrap_or(false)
            {
                let ids: Vec<String> = self
                    .service()
                    .runtime()
                    .accounts()
                    .map(|a| a.profile.id.clone())
                    .collect();
                for id in ids {
                    running
                        .entry(id.clone())
                        .or_insert_with(|| tokio::spawn(self.clone().tend(id)));
                }
                // A read that began before all were asked for does not count as one of them, so
                // let it end first. That takes 20 seconds at most.
                if self.model_lists.enabled && !(all_wanted && !reading.is_empty()) {
                    let (host, all) = (self.clone(), std::mem::take(&mut all_wanted));
                    let due = tokio::task::spawn_blocking(move || host.due_lists(all))
                        .await
                        .unwrap_or_default();
                    for account in due {
                        let id = account.id.clone();
                        reading
                            .entry(id)
                            .or_insert_with(|| tokio::spawn(self.clone().read_list(account)));
                    }
                }
            }
            let wanted = pin!(self.lists_wanted.notified());
            let woken = select(wanted, self.accounts.clock.sleep(PASS_INTERVAL)).await;
            all_wanted |= matches!(woken, Either::Left(_));
        }
    }

    /// Start no more refreshes and wait for those that run, which can take a minute. Returns the
    /// accounts whose new tokens could not be saved: they must sign in again.
    pub async fn close(&self) -> Vec<String> {
        self.refresher.shutdown().await
    }

    /// Save the cooldowns if they changed. Not at shutdown, when the next proxy already keeps them.
    fn save_cooldowns(&self) {
        let Some(saved) = &self.cooldowns else {
            return;
        };
        let now = self.accounts.clock.now();
        let records = self.service().runtime().cooldown_records(now);
        let mut saved = lock(saved);
        if saved.as_ref() == Some(&records) {
            return;
        }
        let path = self.auth_dir.join(cooldown_file::NAME);
        let written = cooldown_file::save(&path, &records, now);
        self.note(
            "cooldowns",
            written
                .as_ref()
                .err()
                .map(|error| format!("cannot save the cooldowns: {}", error.kind())),
        );
        *saved = written.is_ok().then_some(records);
    }

    /// Add accounts for new files. Blocks. `false` when the directory cannot be read.
    fn read_directory(&self) -> bool {
        self.save_cooldowns();
        let loaded = match load_credentials(&self.auth_dir) {
            Ok(loaded) => loaded,
            Err(error) => {
                self.note("auth-dir", Some(error.to_string()));
                return false;
            }
        };
        self.note("auth-dir", None);
        for credential in loaded.credentials {
            let known = self
                .service()
                .runtime()
                .account(&credential.profile.id)
                .is_some();
            if !known {
                self.store.track(&credential);
                self.accounts.add(credential);
            }
        }
        if self.accounts.listings_stale.load(SeqCst) {
            self.accounts.update_listings(&lock(&self.accounts.files));
        }
        true
    }

    /// The accounts whose lists are to be read now, which is every one if `all`. First drops the
    /// lists of accounts that are gone, disabled or replaced, and saves what is not saved. Blocks.
    fn due_lists(&self, all: bool) -> Vec<ListAccount> {
        let accounts = &self.accounts;
        let now = accounts.clock.now();
        let mut due = Vec::new();
        {
            let mut files = lock(&accounts.files);
            let Files {
                credentials,
                catalog,
            } = &mut *files;
            let current: BTreeSet<(&str, &str)> = credentials
                .iter()
                .filter(|file| {
                    !file.profile.disabled
                        && live_models::client_of(&file.profile.provider).is_some()
                })
                .map(|file| (file.profile.id.as_str(), file.catalog_account.as_str()))
                .collect();
            let before = catalog.lists.len();
            catalog
                .lists
                .retain(|id, list| current.contains(&(id.as_str(), list.account.as_str())));
            catalog
                .checks
                .retain(|id, check| current.contains(&(id.as_str(), check.account.as_str())));

            let runtime = accounts.service.runtime();
            for file in credentials
                .iter()
                .filter(|file| current.contains(&(&file.profile.id, &file.catalog_account)))
            {
                let wait = match (catalog.list_for(file), catalog.check_for(file)) {
                    (Some(_), Some(ListCheck { error: None, .. })) => {
                        self.model_lists.interval.max(MIN_LIST_INTERVAL)
                    }
                    _ => LIST_RETRY,
                };
                if !all
                    && catalog
                        .check_for(file)
                        .is_some_and(|check| now - check.at < wait)
                {
                    continue;
                }
                let Some(profile) = runtime
                    .account(&file.profile.id)
                    .map(|account| &account.profile)
                else {
                    continue;
                };
                // The runtime can be ahead of the file. The list must be known by the account whose
                // token reads it.
                let known = catalog_account(&profile.provider, profile.credential.metadata())
                    == file.catalog_account;
                if !known || profile.credential.kind() == CredentialKind::ApiKey {
                    continue;
                }
                let Some(client) = live_models::client_of(&profile.provider) else {
                    continue;
                };
                let Some(version) = self.versions.effective(client, self.versions_by, now) else {
                    continue;
                };
                due.push(ListAccount {
                    id: profile.id.clone(),
                    provider: profile.provider.clone(),
                    account: file.catalog_account.clone(),
                    credential: profile.credential.clone(),
                    version,
                });
            }
            drop(runtime);
            if catalog.lists.len() != before {
                accounts.catalog_unsaved.store(true, SeqCst);
                accounts.update_views(&files);
            }
        }
        self.save_lists();
        due
    }

    async fn read_list(self: Arc<Self>, account: ListAccount) {
        let read = live_models::read(&self.transport, &*self.accounts.clock, &account).await;
        let _ = tokio::task::spawn_blocking(move || self.take_list(account, read)).await;
    }

    /// Put what a read gave in use, and save it if it changed something. Blocks.
    fn take_list(&self, account: ListAccount, read: Result<ModelList, String>) {
        let accounts = &self.accounts;
        let now = accounts.clock.now();
        let about = format!("{}: model list", account.id);
        let mut files = lock(&accounts.files);
        let Files {
            credentials,
            catalog,
        } = &mut *files;
        // By now the file can be gone or hold another account, about which this says nothing.
        let same = |file: &&mut LoadedCredential| {
            file.profile.id == account.id
                && file.catalog_account == account.account
                && !file.profile.disabled
        };
        let Some(file) = credentials.iter_mut().find(same) else {
            return;
        };
        let error = read.as_ref().err().cloned();
        catalog.checks.insert(
            account.id.clone(),
            ListCheck {
                account: account.account.clone(),
                at: now,
                error,
            },
        );
        let mut changed = false;
        match read {
            Err(error) => {
                let then = if catalog.list_for(file).is_some() {
                    "the last good one stays"
                } else {
                    "it has none and serves nothing"
                };
                self.note(&about, Some(format!("{error}; {then}")));
            }
            Ok(mut list) => {
                self.note(&about, None);
                live_models::complete(&mut list, catalog);
                let list = ModelList {
                    provider: account.provider,
                    account: account.account,
                    fetched_at: Some(now),
                    ..list
                };
                let old = catalog.list_for(file);
                changed = old
                    .is_none_or(|old| old.models != list.models || old.templates != list.templates);
                catalog.lists.insert(account.id.clone(), list);
                catalog.apply(std::slice::from_mut(file));
                accounts.offer(file);
            }
        }
        if !changed {
            return accounts.update_listings(&files);
        }
        accounts.update_views(&files);
        accounts.catalog_unsaved.store(true, SeqCst);
        drop(files);
        let rejected: Vec<String> = accounts
            .models
            .rejected()
            .iter()
            .map(InvalidTemplate::to_string)
            .collect();
        self.note(
            "not served",
            (!rejected.is_empty()).then(|| rejected.join("; ")),
        );
        self.save_lists();
    }

    /// Write `live-models.json` if it is behind. After a failure the next pass tries again.
    fn save_lists(&self) {
        self.note(
            "live-models.json",
            self.accounts
                .save_catalog()
                .err()
                .map(|error| format!("cannot be written: {error}")),
        );
    }

    /// Take up one account's file, then refresh its token if that is due.
    async fn tend(self: Arc<Self>, id: String) {
        match self.refresher.sync(&id).await {
            Ok(()) => self.note(&id, None),
            Err(StoreError::Missing) => {
                // In this order: once the runtime has forgotten the account, a new file adds it.
                self.refresher.forget(&id);
                self.accounts.remove(&id);
                self.note(&id, None);
                return;
            }
            Err(error) => return self.note(&id, Some(error.to_string())),
        }
        if !self.owner {
            return;
        }
        let now = self.accounts.clock.now();
        let due = self.service().runtime().account(&id).and_then(|account| {
            next_refresh_at(account).filter(|at| *at <= now)?;
            Some(
                account
                    .profile
                    .credential
                    .token()
                    .unwrap_or_default()
                    .to_string(),
            )
        });
        if let Some(used) = due {
            report(&id, self.refresher.refresh(&id, &used).await.err());
        }
    }

    fn note(&self, about: &str, problem: Option<String>) {
        let mut problems = lock(&self.problems);
        match problem {
            None => {
                problems.remove(about);
            }
            Some(problem) if problems.get(about) != Some(&problem) => {
                eprintln!("pool-proxy: {about}: {problem}");
                problems.insert(about.into(), problem);
            }
            Some(_) => {}
        }
    }
}

/// Say that a refresh failed. The other errors only say that none was tried.
fn report(account_id: &str, error: Option<TokenError>) {
    if let Some(error @ (TokenError::Failed(_) | TokenError::Interrupted)) = error {
        eprintln!("pool-proxy: {account_id}: {error}");
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The current [`Models`]. Clones share them.
#[derive(Clone)]
pub struct LiveModels(Arc<Mutex<Arc<Models>>>);

impl LiveModels {
    fn current(&self) -> Arc<Models> {
        lock(&self.0).clone()
    }

    /// See [`Models::answer`].
    pub fn answer(&self, headers: &HeaderMap, query: Option<&str>) -> Option<Value> {
        self.current().answer(headers, query)
    }

    /// See [`Models::rejected`].
    pub fn rejected(&self) -> Vec<InvalidTemplate> {
        self.current().rejected().to_vec()
    }
}

/// The accounts and what they offer, each list checked against its account before it is used.
struct Files {
    credentials: Vec<LoadedCredential>,
    catalog: ModelCatalog,
}

/// Everything that follows from the credential files and the model lists. Who needs several locks
/// takes `catalog_write`, `files` and the runtime in this order.
struct Accounts<T> {
    service: Arc<Service<T>>,
    clock: Arc<dyn Clock>,
    templates: Option<CodexTemplates>,
    multi_agent_v2: bool,
    files: Mutex<Files>,
    models: LiveModels,
    listings: Mutex<Vec<Arc<Management>>>,
    /// A listing could not be updated, because another file was changing.
    listings_stale: AtomicBool,
    catalog_file: PathBuf,
    /// The lists have changed since `catalog_file` was written.
    catalog_unsaved: AtomicBool,
    /// Held while the file is written, so that the last one written has the latest lists.
    catalog_write: Mutex<()>,
}

impl<T: Transport> Accounts<T> {
    fn add(&self, mut credential: LoadedCredential) {
        let mut files = lock(&self.files);
        files.catalog.apply(std::slice::from_mut(&mut credential));
        self.service
            .set_chatgpt_account_id(&credential.profile.id, chatgpt_account_id_in(&credential));
        self.service
            .runtime()
            .upsert(credential.profile.clone(), self.clock.now());
        files.credentials.push(credential);
        self.update_views(&files);
    }

    fn remove(&self, id: &str) {
        let mut files = lock(&self.files);
        files.credentials.retain(|known| known.profile.id != id);
        self.service.runtime().remove(id);
        self.service.set_chatgpt_account_id(id, None);
        self.update_views(&files);
    }

    /// Give the account in the runtime the models of its file. The credential there stays: it can
    /// be newer than the file.
    fn offer(&self, file: &LoadedCredential) {
        let models = &file.profile.models;
        let mut runtime = self.service.runtime();
        let current = runtime
            .account(&file.profile.id)
            .map(|account| account.profile.clone());
        if let Some(profile) = current.filter(|profile| profile.models != *models) {
            runtime.upsert(
                AccountProfile {
                    models: models.clone(),
                    ..profile
                },
                self.clock.now(),
            );
        }
    }

    /// Does nothing while the file is up to date.
    fn save_catalog(&self) -> std::io::Result<()> {
        let _one_at_a_time = lock(&self.catalog_write);
        if !self.catalog_unsaved.swap(false, SeqCst) {
            return Ok(());
        }
        let content = lock(&self.files)
            .catalog
            .to_file()
            .map_err(std::io::Error::from);
        let written =
            content.and_then(|content| write_whole(Path::new(&self.catalog_file), &content));
        if written.is_err() {
            self.catalog_unsaved.store(true, SeqCst);
        }
        written
    }

    fn update_views(&self, files: &Files) {
        let Files {
            credentials,
            catalog,
        } = files;
        let models = Models::new(
            credentials,
            catalog,
            self.templates.as_ref(),
            self.multi_agent_v2,
        );
        if self.multi_agent_v2 {
            self.service.set_agent_models(&models.agent_list());
        }
        *lock(&self.models.0) = Arc::new(models);
        self.service.set_models(model_info(catalog, credentials));
        self.update_listings(files);
    }

    fn update_listings(&self, files: &Files) {
        let listings = lock(&self.listings);
        let Files {
            credentials,
            catalog,
        } = files;
        let failed = listings
            .iter()
            .filter(|listing| listing.set_accounts(credentials, catalog).is_err())
            .count();
        self.listings_stale.store(failed > 0, SeqCst);
    }
}

impl<T: Transport + 'static> RefreshHost for Arc<Accounts<T>> {
    fn runtime(&self) -> MutexGuard<'_, AccountRuntime> {
        self.service.runtime()
    }

    fn file_changed(&self, file: &LoadedCredential) {
        let mut files = lock(&self.files);
        let Files {
            credentials,
            catalog,
        } = &mut *files;
        let Some(known) = credentials
            .iter_mut()
            .find(|known| known.profile.id == file.profile.id)
        else {
            return;
        };
        *known = file.clone();
        catalog.apply(std::slice::from_mut(known));
        self.service
            .set_chatgpt_account_id(&file.profile.id, chatgpt_account_id_in(file));
        // Another account in the same file has another model list.
        self.offer(known);
        self.update_views(&files);
    }

    fn save_failed(&self, account_id: &str, error: &StoreError) {
        eprintln!("pool-proxy: {account_id}: its new tokens are not saved yet: {error}");
    }
}

/// Weak, because the refresher holds the service that holds this.
struct Renewer<T>(Weak<Refresher<T, Arc<Accounts<T>>>>);

impl<T: Transport + 'static> RenewToken for Renewer<T> {
    fn renew<'a>(
        &'a self,
        account_id: &'a str,
        refused: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            let Some(refresher) = self.0.upgrade() else {
                return false;
            };
            match refresher.refresh(account_id, refused).await {
                Ok(credential) => credential.token().is_some_and(|token| token != refused),
                Err(error) => {
                    report(account_id, Some(error));
                    false
                }
            }
        })
    }
}

fn load_templates(path: PathBuf) -> Result<CodexTemplates, HostError> {
    let data = std::fs::read(&path).map_err(|e| ConfigError::Read {
        path: path.clone(),
        kind: e.kind(),
    })?;
    CodexTemplates::parse(&data).map_err(|error| HostError::Templates { path, error })
}

/// The ChatGPT account id in a Codex credential file; `None` for other providers.
///
/// [`LoadedCredential`] has it only in lower case, so the file is read again and must still name
/// the same account.
pub fn chatgpt_account_id(credential: &LoadedCredential) -> Result<Option<String>, HostError> {
    if credential.profile.provider != "codex" {
        return Ok(None);
    }
    let changed = || HostError::AccountChanged {
        path: credential.path.clone(),
    };
    let data = std::fs::read(&credential.path).map_err(|_| changed())?;
    let file: Map<String, Value> = serde_json::from_slice(&data).map_err(|_| changed())?;
    let id = file
        .get("account_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let known = format!("{}|", credential.catalog_account);
    let same = match id {
        Some(id) => known.contains(&format!("|account_id={}|", id.to_lowercase())),
        None => !known.contains("|account_id="),
    };
    if same {
        Ok(id.map(String::from))
    } else {
        Err(changed())
    }
}

/// The same from what was read of the file.
fn chatgpt_account_id_in(credential: &LoadedCredential) -> Option<String> {
    let id = credential
        .profile
        .credential
        .metadata()
        .get("account_id")
        .and_then(Value::as_str)
        .map(str::trim);
    id.filter(|id| !id.is_empty() && credential.profile.provider == "codex")
        .map(String::from)
}

/// What the lists of the enabled accounts say about each model. The newest list wins where they
/// differ.
fn model_info(
    catalog: &ModelCatalog,
    credentials: &[LoadedCredential],
) -> BTreeMap<String, ModelInfo> {
    let enabled = credentials.iter().filter(|c| !c.profile.disabled);
    let mut lists: Vec<_> = enabled.filter_map(|c| catalog.list_for(c)).collect();
    lists.sort_by_key(|list| list.fetched_at);
    lists
        .into_iter()
        .flat_map(|list| &list.models)
        .map(|model| (model.id.clone(), info(model)))
        .collect()
}

fn info(model: &CatalogModel) -> ModelInfo {
    let thinking = match &model.thinking {
        None => ModelThinking::Unsupported,
        Some(thinking) => ModelThinking::Supported {
            levels: thinking.levels.clone(),
            min_budget: thinking.min_budget.unwrap_or(0),
            max_budget: thinking.max_budget.unwrap_or(0),
            zero_allowed: thinking.zero_allowed,
            dynamic_allowed: thinking.dynamic_allowed,
        },
    };
    ModelInfo {
        output_limit: model.output_limit,
        thinking,
    }
}
