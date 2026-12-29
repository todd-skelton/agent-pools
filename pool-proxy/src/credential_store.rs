//! Saves changes to the credential files in `auth-dir`.
//!
//! Every write reads the file again and changes only the fields it was given, so unknown fields,
//! settings and logins that others wrote in the meantime survive. The new content is synced to a
//! file only the owner can read (0600 on Unix) and then renamed over the old one, so a reader sees
//! one or the other. Writes to one account happen one at a time.
//!
//! All of this blocks. Errors and `Debug` never show a file's contents.
//!
//! # Limits
//!
//! The locks work within one [`CredentialStore`]. Another process that writes in the instant
//! between the last comparison and the rename is overwritten, and a file deleted in that instant
//! comes back.

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::account_runtime::Credential;
use crate::config::{parse_credential, LoadedCredential, SkipReason};

/// How often a write starts over because the file changed under it.
const WRITE_ATTEMPTS: usize = 5;
/// What [`CredentialStore::set_fields`] may change.
const SETTINGS: [&str; 2] = ["priority", "pool_refill_route"];
/// Other names a file may have a token under. Readers can prefer them, so both are kept equal.
const ALIASES: [(&str, &str); 3] = [
    ("access_token", "accessToken"),
    ("refresh_token", "refreshToken"),
    ("id_token", "idToken"),
];
/// What ends with a login, under every name it is read by. A new login replaces all of it.
const LOGIN: [&str; 21] = [
    "access_token",
    "accessToken",
    "refresh_token",
    "refreshToken",
    "id_token",
    "idToken",
    "session_id",
    "expired",
    "expire",
    "expires_at",
    "expiresAt",
    "expiry",
    "expires",
    "expires_in",
    "expiresIn",
    "last_refresh",
    "timestamp",
    "token_type",
    "user_code",
    "verification_uri",
    "verification_uri_complete",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreError {
    /// The account was never given to [`CredentialStore::track`].
    UnknownAccount,
    /// The file is gone. It is never created again.
    Missing,
    Unreadable(io::ErrorKind),
    /// The file holds, or would hold after the change, no usable credential.
    Unusable(SkipReason),
    Write(io::ErrorKind),
    /// Someone else kept changing the file.
    Busy,
    /// The field cannot be set on its own.
    Field(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::UnknownAccount => f.write_str("the account has no known credential file"),
            StoreError::Missing => f.write_str("the credential file is gone"),
            StoreError::Unreadable(kind) => write!(f, "cannot read the credential file: {kind}"),
            StoreError::Unusable(reason) => {
                write!(f, "the credential file is not usable: {reason:?}")
            }
            StoreError::Write(kind) => write!(f, "cannot write the credential file: {kind}"),
            StoreError::Busy => f.write_str("the credential file keeps changing"),
            StoreError::Field(name) => write!(f, "the field {name:?} cannot be set"),
        }
    }
}

impl std::error::Error for StoreError {}

/// Fields to write into a credential file. `Debug` shows only their names.
#[derive(Clone, Default, PartialEq)]
pub struct FieldUpdate(Map<String, Value>);

impl fmt::Debug for FieldUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

impl FieldUpdate {
    pub fn set(&mut self, key: &str, value: impl Into<Value>) {
        self.0.insert(key.into(), value.into());
    }

    /// Set `key` unless there is nothing to say, so that a known value is never blanked.
    pub fn set_text(&mut self, key: &str, value: Option<&str>) {
        if let Some(value) = value.filter(|v| !v.trim().is_empty()) {
            self.set(key, value);
        }
    }

    pub(crate) fn text(&self, key: &str) -> Option<&str> {
        self.0
            .get(key)?
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
    }

    /// Add `later`, which wins where both set a field.
    pub(crate) fn extend(&mut self, later: FieldUpdate) {
        self.0.extend(later.0);
    }

    pub(crate) fn changes(&self, metadata: &Map<String, Value>) -> bool {
        self.0
            .iter()
            .any(|(key, value)| metadata.get(key) != Some(value))
    }

    pub(crate) fn apply(&self, metadata: &mut Map<String, Value>) {
        for (key, value) in &self.0 {
            metadata.insert(key.clone(), value.clone());
            let alias = ALIASES
                .iter()
                .find(|(name, _)| name == key)
                .and_then(|(_, alias)| metadata.get_mut(*alias));
            if let Some(alias) = alias {
                *alias = value.clone();
            }
        }
    }
}

/// The file as it is now. `profile.models` is always empty: the caller knows the account's list.
#[derive(Clone, Debug)]
pub enum Saved {
    Written(LoadedCredential),
    /// The file has other tokens than the update started from, so nothing was written.
    Superseded(LoadedCredential),
}

struct Entry {
    path: PathBuf,
    /// The hash of the content the caller last learned about. The lock also orders the writes.
    seen: Mutex<Option<[u8; 32]>>,
}

/// The credential files by account id.
#[derive(Default)]
pub struct CredentialStore {
    entries: Mutex<HashMap<String, Arc<Entry>>>,
    /// Held while a login is saved: the file may be new, and then has no entry to lock.
    logins: Mutex<()>,
}

impl CredentialStore {
    pub fn new(credentials: &[LoadedCredential]) -> CredentialStore {
        let store = CredentialStore::default();
        for credential in credentials {
            store.track(credential);
        }
        store
    }

    /// Take on an account's file. Nothing changes when it is already known.
    pub fn track(&self, credential: &LoadedCredential) {
        let mut entries = lock(&self.entries);
        if entries
            .get(&credential.profile.id)
            .is_none_or(|entry| entry.path != credential.path)
        {
            let entry = Entry {
                path: credential.path.clone(),
                seen: Mutex::default(),
            };
            entries.insert(credential.profile.id.clone(), Arc::new(entry));
        }
    }

    pub fn forget(&self, account_id: &str) {
        lock(&self.entries).remove(account_id);
    }

    /// The file, if anything but [`CredentialStore::save_refresh`] changed it since the last call.
    /// The first call always returns it.
    pub fn changed(&self, account_id: &str) -> Result<Option<LoadedCredential>, StoreError> {
        let entry = self.entry(account_id)?;
        let mut seen = lock(&entry.seen);
        let bytes = read(&entry.path)?;
        let hash = Some(digest(&bytes));
        if *seen == hash {
            return Ok(None);
        }
        let credential = parse(&entry.path, &bytes)?;
        *seen = hash;
        Ok(Some(credential))
    }

    /// Write the result of a refresh that started from `base`, unless the file has had a new
    /// login since.
    pub fn save_refresh(
        &self,
        account_id: &str,
        base: &Credential,
        update: &FieldUpdate,
    ) -> Result<Saved, StoreError> {
        self.rewrite(account_id, Some(base), update)
    }

    /// Change settings: `priority` and `pool_refill_route`. `null` is stored as `null`.
    ///
    /// The runtime learns of it from the next `Refresher::sync`. Do not give it the returned
    /// credential: its tokens can be older than those in use.
    pub fn set_fields(
        &self,
        account_id: &str,
        fields: &Map<String, Value>,
    ) -> Result<LoadedCredential, StoreError> {
        if let Some(name) = fields
            .keys()
            .find(|name| !SETTINGS.contains(&name.as_str()))
        {
            return Err(StoreError::Field(name.clone()));
        }
        match self.rewrite(account_id, None, &FieldUpdate(fields.clone()))? {
            Saved::Written(credential) | Saved::Superseded(credential) => Ok(credential),
        }
    }

    fn entry(&self, account_id: &str) -> Result<Arc<Entry>, StoreError> {
        lock(&self.entries)
            .get(account_id)
            .cloned()
            .ok_or(StoreError::UnknownAccount)
    }

    /// Write a new login into the file at `path`, which need not exist. Only what belonged to the
    /// old login goes: settings and unknown fields stay, unless the file was not usable at all.
    ///
    /// The runtime learns of it as of any file that someone else wrote.
    pub fn save_login(
        &self,
        path: &Path,
        login: &FieldUpdate,
    ) -> Result<LoadedCredential, StoreError> {
        let _one_at_a_time = lock(&self.logins);
        let entry = lock(&self.entries)
            .values()
            .find(|entry| entry.path == path)
            .cloned();
        let _no_refresh_is_saved = entry.as_ref().map(|entry| lock(&entry.seen));
        for _ in 0..WRITE_ATTEMPTS {
            let old = match read(path) {
                Ok(old) => Some(old),
                Err(StoreError::Missing) => None,
                Err(error) => return Err(error),
            };
            let mut file: Map<String, Value> = old
                .as_deref()
                .and_then(|old| serde_json::from_slice(old).ok())
                .unwrap_or_default();
            file.retain(|key, _| !LOGIN.contains(&key.as_str()));
            login.apply(&mut file);
            let new = Value::Object(file).to_string().into_bytes();
            let written = parse(path, &new)?;
            let saved = match &old {
                Some(old) => replace(path, old, &new)?,
                None => create(path, &new)?,
            };
            if saved {
                return Ok(written);
            }
        }
        Err(StoreError::Busy)
    }

    fn rewrite(
        &self,
        account_id: &str,
        base: Option<&Credential>,
        update: &FieldUpdate,
    ) -> Result<Saved, StoreError> {
        let entry = self.entry(account_id)?;
        let mut seen = lock(&entry.seen);
        for _ in 0..WRITE_ATTEMPTS {
            let old = read(&entry.path)?;
            let current = parse(&entry.path, &old)?;
            if base.is_some_and(|base| current.profile.credential.differs_from(base)) {
                return Ok(Saved::Superseded(current));
            }
            // Not the loaded credential's fields: loading renames old ones.
            let before: Map<String, Value> = serde_json::from_slice(&old)
                .map_err(|_| StoreError::Unusable(SkipReason::Malformed))?;
            let mut after = before.clone();
            update.apply(&mut after);
            if after == before {
                return Ok(Saved::Written(current));
            }
            let new = Value::Object(after).to_string().into_bytes();
            let written = parse(&entry.path, &new)?;
            if replace(&entry.path, &old, &new)? {
                // Who saves a refresh puts it in use. Settings, and what others changed before
                // this write, are still to be reported.
                if base.is_some() && *seen == Some(digest(&old)) {
                    *seen = Some(digest(&new));
                }
                return Ok(Saved::Written(written));
            }
        }
        Err(StoreError::Busy)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn unreadable(error: io::Error) -> StoreError {
    match error.kind() {
        io::ErrorKind::NotFound => StoreError::Missing,
        kind => StoreError::Unreadable(kind),
    }
}

fn read(path: &Path) -> Result<Vec<u8>, StoreError> {
    fs::read(path).map_err(unreadable)
}

fn parse(path: &Path, bytes: &[u8]) -> Result<LoadedCredential, StoreError> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    parse_credential(&name, path, bytes).map_err(StoreError::Unusable)
}

/// Put `new` in place of `old`. `false` when the file no longer holds `old`.
fn replace(path: &Path, old: &[u8], new: &[u8]) -> Result<bool, StoreError> {
    let failed = |error: io::Error| StoreError::Write(error.kind());
    // Renaming over a symlink would replace the link.
    let target = fs::canonicalize(path).map_err(unreadable)?;
    let temp = TempFile::write(&target, new).map_err(failed)?;
    if read(&target)? != old {
        return Ok(false);
    }
    fs::rename(&temp.0, &target).map_err(failed)?;
    sync_directory(&target);
    Ok(true)
}

/// Put `content` at `path`, whatever is there. A reader sees the old file or the new one, whole.
/// For files that are not credentials: nothing here looks for changes by others.
pub(crate) fn write_whole(path: &Path, content: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    // Renaming over a symlink would replace the link.
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.into());
    let temp = TempFile::write(&target, content)?;
    fs::rename(&temp.0, &target)?;
    sync_directory(&target);
    Ok(())
}

/// Put `new` where no file is. `false` when there is one after all.
fn create(path: &Path, new: &[u8]) -> Result<bool, StoreError> {
    let failed = |error: io::Error| StoreError::Write(error.kind());
    let temp = TempFile::write(path, new).map_err(failed)?;
    if fs::symlink_metadata(path).is_ok() {
        return Ok(false);
    }
    fs::rename(&temp.0, path).map_err(failed)?;
    sync_directory(path);
    Ok(true)
}

/// The new content is in place either way; this only makes the rename survive a power cut.
#[cfg_attr(not(unix), allow(unused_variables))]
fn sync_directory(of: &Path) {
    #[cfg(unix)]
    if let Some(dir) = of.parent() {
        let _ = File::open(dir).and_then(|dir| dir.sync_all());
    }
}

/// Removed when dropped, unless it was renamed.
struct TempFile(PathBuf);

impl TempFile {
    /// The name does not end in `.json`, so it is never loaded as a credential, and is always the
    /// same, so the next write clears what a crash left behind.
    fn write(target: &Path, content: &[u8]) -> io::Result<TempFile> {
        let name = target.file_name().unwrap_or_default().to_string_lossy();
        let path = target.with_file_name(format!(".{name}.tmp"));
        let _ = fs::remove_file(&path);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file: File = options.open(&path)?;
        let temp = TempFile(path);
        file.write_all(content)?;
        file.sync_all()?;
        Ok(temp)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
