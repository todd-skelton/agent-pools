//! The files the Go proxy leaves for its successor: the credentials in `auth-dir` and the
//! per-account model lists in `live-models.json`.
//!
//! Ported from CLIProxyAPI `5b27856` (`internal/watcher/synthesizer/file.go`,
//! `sdk/cliproxy/auth/types.go`) and `proxy-build/pool.patch` (`sdk/cliproxy/live_models.go`).
//! Loading only reads; [`ModelCatalog::to_file`] gives the content of a new `live-models.json`.
//! Errors and `Debug` name files and positions, never a file's contents.
//!
//! # Where the port knowingly differs
//!
//! - An `auth-dir` that cannot be read is an error; Go carried on without accounts.
//! - Skipped files are reported to the caller instead of dropped silently.
//! - Only the directory itself is read, as Go's watcher does; its startup store also descended.
//! - `excluded_models`, `model_aliases`, `prefix`, `proxy_url`, `headers` and `weight` stay in the
//!   credential but have no effect. A `weight` Go would refuse still skips the file.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::account_runtime::{go_time, AccountProfile, Credential, Millis};

const CATALOG_FORMAT: i64 = 1;
const MAX_WEIGHT: f64 = 1_000_000.0;
/// What identifies the account a model list was read for, in the order Go joins them.
const IDENTITY_KEYS: [&str; 4] = ["account_uuid", "organization_uuid", "account_id", "email"];
const LEGACY_KEYS: [(&str, &str); 10] = [
    ("api-key", "api_key"),
    ("base-url", "base_url"),
    ("disable-cooling", "disable_cooling"),
    ("excluded-models", "excluded_models"),
    ("fingerprint-profile", "fingerprint_profile"),
    ("model-aliases", "model_aliases"),
    ("proxy-url", "proxy_url"),
    ("request-retry", "request_retry"),
    ("request-scoped-errors", "request_scoped_errors"),
    ("tool-prefix-disabled", "tool_prefix_disabled"),
];

// --- Provider defaults ---

/// Where a provider's requests and model lists go. Credential files cannot override these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderUrls {
    pub base: &'static str,
    pub models: &'static str,
}

/// `None` for a provider the pool does not serve.
pub fn provider_urls(provider: &str) -> Option<ProviderUrls> {
    match provider.trim().to_lowercase().as_str() {
        "claude" => Some(ProviderUrls {
            base: "https://api.anthropic.com",
            models: "https://api.anthropic.com/v1/models",
        }),
        "codex" => Some(ProviderUrls {
            base: "https://chatgpt.com/backend-api/codex",
            models: "https://chatgpt.com/backend-api/codex/models",
        }),
        _ => None,
    }
}

// --- Errors ---

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigError {
    Read {
        path: PathBuf,
        kind: io::ErrorKind,
    },
    /// Not JSON of the expected shape. serde's own message can quote the file, so it is dropped.
    Parse {
        path: PathBuf,
        line: usize,
        column: usize,
    },
    /// A model cache of another format.
    Format {
        path: PathBuf,
        found: i64,
    },
}

impl ConfigError {
    fn read(path: &Path, error: &io::Error) -> ConfigError {
        ConfigError::Read {
            path: path.into(),
            kind: error.kind(),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Read { path, kind } => write!(f, "cannot read {}: {kind}", path.display()),
            ConfigError::Parse { path, line, column } => {
                write!(
                    f,
                    "{} is not valid at line {line} column {column}",
                    path.display()
                )
            }
            ConfigError::Format { path, found } => {
                write!(
                    f,
                    "{} has format {found}, expected {CATALOG_FORMAT}",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for ConfigError {}

// --- Credentials ---

/// One credential file. `profile.models` is empty until [`ModelCatalog::apply`] fills it.
#[derive(Clone, Debug)]
pub struct LoadedCredential {
    pub profile: AccountProfile,
    /// Absolute, as hashed into `profile.auth_index`.
    pub path: PathBuf,
    /// The account's identity as `live-models.json` records it; empty when the file names none.
    pub catalog_account: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipReason {
    Unreadable(io::ErrorKind),
    Empty,
    /// Not a JSON object.
    Malformed,
    /// No `type`, or one Go does not load from files.
    NoProvider,
    InvalidWeight,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedFile {
    pub path: PathBuf,
    pub reason: SkipReason,
}

#[derive(Clone, Debug, Default)]
pub struct LoadedCredentials {
    /// By file name.
    pub credentials: Vec<LoadedCredential>,
    pub skipped: Vec<SkippedFile>,
}

/// Read every `*.json` file in `auth_dir`. One bad file does not stop the others.
pub fn load_credentials(auth_dir: &Path) -> Result<LoadedCredentials, ConfigError> {
    let failed = |e: io::Error| ConfigError::read(auth_dir, &e);
    let dir = absolute(auth_dir).map_err(failed)?;
    let mut names = Vec::new();
    for entry in std::fs::read_dir(&dir).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let is_json = entry
            .file_name()
            .to_string_lossy()
            .to_lowercase()
            .ends_with(".json");
        if is_json && !entry.file_type().map_err(failed)?.is_dir() {
            names.push(entry.file_name());
        }
    }
    names.sort();

    let mut out = LoadedCredentials::default();
    for name in names {
        let path = dir.join(&name);
        let loaded = std::fs::read(&path)
            .map_err(|e| SkipReason::Unreadable(e.kind()))
            .and_then(|data| parse_credential(&name.to_string_lossy(), &path, &data));
        match loaded {
            Ok(credential) => out.credentials.push(credential),
            Err(reason) => out.skipped.push(SkippedFile { path, reason }),
        }
    }
    Ok(out)
}

pub(crate) fn parse_credential(
    name: &str,
    path: &Path,
    data: &[u8],
) -> Result<LoadedCredential, SkipReason> {
    if data.is_empty() {
        return Err(SkipReason::Empty);
    }
    let mut metadata: Map<String, Value> =
        serde_json::from_slice(data).map_err(|_| SkipReason::Malformed)?;
    for (legacy, canonical) in LEGACY_KEYS {
        if let Some(value) = metadata.remove(legacy) {
            metadata.entry(canonical).or_insert(value);
        }
    }
    if !metadata.get("weight").is_none_or(valid_weight) {
        return Err(SkipReason::InvalidWeight);
    }
    let provider = metadata
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    if matches!(provider.as_str(), "" | "gemini" | "gemini-cli") {
        return Err(SkipReason::NoProvider);
    }
    // Go lowercases ids on Windows, where paths ignore case; the index keeps the path as it is.
    let id = if cfg!(windows) {
        name.to_lowercase()
    } else {
        name.to_string()
    };
    let auth_index = auth_index(&provider, path).map_err(|e| SkipReason::Unreadable(e.kind()))?;
    let catalog_account = catalog_account(&provider, &metadata);
    let profile = AccountProfile {
        id,
        auth_index,
        priority: metadata.get("priority").map_or(0, priority),
        disabled: metadata.get("disabled") == Some(&Value::Bool(true)),
        models: Default::default(),
        credential: Credential::from_metadata(metadata),
        provider,
    };
    Ok(LoadedCredential {
        profile,
        path: path.into(),
        catalog_account,
    })
}

/// The proxy's stable name for a credential file: the first 8 bytes, in hex, of the SHA-256 of
/// `<type>:<absolute path>`. Moving or renaming the file changes it.
pub fn auth_index(provider: &str, path: &Path) -> io::Result<String> {
    let mut hash = Sha256::new();
    hash.update(provider.trim().to_lowercase().as_bytes());
    hash.update(b":");
    hash.update(absolute(path)?.as_os_str().as_encoded_bytes());
    Ok(hash.finalize()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// `filepath.Abs`: absolute, with `.` and `..` resolved by name and symlinks left alone.
fn absolute(path: &Path) -> io::Result<PathBuf> {
    let mut out = PathBuf::new();
    for part in std::path::absolute(path)?.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    Ok(out)
}

fn priority(value: &Value) -> i64 {
    match value {
        Value::String(s) => s.trim().parse().unwrap_or(0),
        v => v
            .as_i64()
            .or_else(|| v.as_f64().map(|f| f as i64))
            .unwrap_or(0),
    }
}

fn valid_weight(value: &Value) -> bool {
    match value {
        Value::Number(n) => n
            .as_f64()
            .is_some_and(|f| f.fract() == 0.0 && f <= MAX_WEIGHT),
        Value::String(s) => {
            s.trim().is_empty()
                || s.trim()
                    .parse::<i64>()
                    .is_ok_and(|w| w as f64 <= MAX_WEIGHT)
        }
        _ => false,
    }
}

/// See [`LoadedCredential::catalog_account`].
pub(crate) fn catalog_account(provider: &str, metadata: &Map<String, Value>) -> String {
    let mut out = String::new();
    for key in IDENTITY_KEYS {
        let value = metadata
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        if !value.is_empty() {
            out.push_str(&format!("|{key}={value}"));
        }
    }
    if out.is_empty() {
        out
    } else {
        format!("{provider}{out}")
    }
}

// --- Model lists ---

/// `live-models.json`: the last good model list of each credential, by credential id.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelCatalog {
    pub lists: BTreeMap<String, ModelList>,
    /// How the latest read of each list went, by credential id. Not in the file.
    pub checks: BTreeMap<String, ListCheck>,
}

/// One attempt to read a list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListCheck {
    /// The account it was read for; see [`LoadedCredential::catalog_account`].
    pub account: String,
    pub at: Millis,
    /// Why there is no new list. An earlier one is still good.
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct ModelList {
    #[serde(default, deserialize_with = "or_default")]
    pub provider: String,
    /// The account the list was read for; see [`LoadedCredential::catalog_account`].
    #[serde(default, deserialize_with = "or_default")]
    pub account: String,
    #[serde(default, with = "go_time")]
    pub fetched_at: Option<Millis>,
    #[serde(default, deserialize_with = "or_default")]
    pub models: Vec<CatalogModel>,
    /// Codex's own client entries, as the provider sent them.
    #[serde(
        default,
        deserialize_with = "or_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub templates: Vec<Map<String, Value>>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct CatalogModel {
    #[serde(default, deserialize_with = "or_default")]
    pub id: String,
    /// Always `model`.
    #[serde(default, deserialize_with = "or_default")]
    pub object: String,
    #[serde(default, deserialize_with = "or_default")]
    pub created: i64,
    #[serde(default, deserialize_with = "or_default")]
    pub owned_by: String,
    #[serde(default, rename = "type", deserialize_with = "or_default")]
    pub kind: String,
    #[serde(
        default,
        deserialize_with = "or_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub display_name: String,
    #[serde(
        default,
        deserialize_with = "or_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub description: String,
    #[serde(
        default,
        deserialize_with = "positive",
        skip_serializing_if = "Option::is_none"
    )]
    pub context_length: Option<u64>,
    /// `None` when the provider states no limit, as Codex never does.
    #[serde(
        default,
        rename = "max_completion_tokens",
        deserialize_with = "positive",
        skip_serializing_if = "Option::is_none"
    )]
    pub output_limit: Option<u64>,
    #[serde(
        default,
        rename = "supportedInputModalities",
        deserialize_with = "or_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub input_modalities: Vec<String>,
    #[serde(
        default,
        rename = "supportedOutputModalities",
        deserialize_with = "or_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub output_modalities: Vec<String>,
    /// `None` when the model does not think.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingSupport>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct ThinkingSupport {
    /// The token budget's range, for a model that takes one.
    #[serde(
        default,
        rename = "min",
        deserialize_with = "positive",
        skip_serializing_if = "Option::is_none"
    )]
    pub min_budget: Option<u64>,
    #[serde(
        default,
        rename = "max",
        deserialize_with = "positive",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_budget: Option<u64>,
    #[serde(
        default,
        deserialize_with = "or_default",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub zero_allowed: bool,
    /// Adaptive thinking.
    #[serde(
        default,
        deserialize_with = "or_default",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub dynamic_allowed: bool,
    /// Effort levels, lowest first; Codex's `disabled` comes last.
    #[serde(
        default,
        deserialize_with = "or_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub levels: Vec<String>,
}

/// Go reads `null` as the zero value.
fn or_default<'de, D: Deserializer<'de>, T: Deserialize<'de> + Default>(
    d: D,
) -> Result<T, D::Error> {
    Ok(Option::deserialize(d)?.unwrap_or_default())
}

fn positive<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    Ok(Option::<i64>::deserialize(d)?
        .and_then(|n| u64::try_from(n).ok())
        .filter(|n| *n > 0))
}

/// Read the model cache. A missing file is an empty catalog, as on a first start. Go also starts
/// empty on the errors returned here, after logging them.
pub fn load_model_catalog(path: &Path) -> Result<ModelCatalog, ConfigError> {
    #[derive(Deserialize)]
    struct File {
        #[serde(default, deserialize_with = "or_default")]
        format: i64,
        #[serde(default, deserialize_with = "or_default")]
        lists: BTreeMap<String, Option<ModelList>>,
    }
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(ModelCatalog::default()),
        Err(e) => return Err(ConfigError::read(path, &e)),
    };
    let file: File = serde_json::from_slice(&data).map_err(|e| ConfigError::Parse {
        path: path.into(),
        line: e.line(),
        column: e.column(),
    })?;
    if file.format != CATALOG_FORMAT {
        return Err(ConfigError::Format {
            path: path.into(),
            found: file.format,
        });
    }
    let usable =
        |l: &ModelList| !l.models.is_empty() && l.models.iter().all(|m| !m.id.trim().is_empty());
    let lists = file
        .lists
        .into_iter()
        .filter_map(|(id, list)| Some((id, list?)));
    let lists = lists
        .filter(|(id, list)| !id.is_empty() && usable(list))
        .collect();
    Ok(ModelCatalog {
        lists,
        checks: BTreeMap::new(),
    })
}

impl ModelCatalog {
    /// What [`load_model_catalog`] and the Go proxy read. A list whose account is not known is left
    /// out: after a restart nothing would tell whether the credential file still holds it.
    pub fn to_file(&self) -> serde_json::Result<Vec<u8>> {
        #[derive(Serialize)]
        struct File<'a> {
            format: i64,
            lists: BTreeMap<&'a String, &'a ModelList>,
        }
        let lists = self
            .lists
            .iter()
            .filter(|(_, list)| !list.account.is_empty())
            .collect();
        serde_json::to_vec(&File {
            format: CATALOG_FORMAT,
            lists,
        })
    }

    /// How the latest read of the credential's list went, unless it was for another account.
    pub fn check_for(&self, credential: &LoadedCredential) -> Option<&ListCheck> {
        self.checks
            .get(&credential.profile.id)
            .filter(|check| check.account == credential.catalog_account)
    }

    /// The credential's list, unless it was read for another account that had the same file name.
    pub fn list_for(&self, credential: &LoadedCredential) -> Option<&ModelList> {
        self.lists
            .get(&credential.profile.id)
            .filter(|l| l.account == credential.catalog_account)
    }

    /// Set the models each credential offers. One without a list offers none, so it is not
    /// routed until its provider has said what it may use.
    pub fn apply(&self, credentials: &mut [LoadedCredential]) {
        for credential in credentials {
            let models = self
                .list_for(credential)
                .map(|l| l.models.iter().map(|m| m.id.clone()).collect());
            credential.profile.models = models.unwrap_or_default();
        }
    }
}
