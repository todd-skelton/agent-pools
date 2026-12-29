//! Saving to credential files that others also write. Every credential here is made up.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use pool_proxy::account_runtime::Credential;
use pool_proxy::config::{load_credentials, SkipReason};
use pool_proxy::credential_store::{CredentialStore, FieldUpdate, Saved, StoreError};
use serde_json::{json, Map, Value};

const SECRET: &str = "fixture-secret-value";
const ID: &str = "a.json";

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "pool-proxy-store-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir(&dir).unwrap();
        TempDir(dir)
    }

    fn write(&self, content: &Value) {
        std::fs::write(self.0.join(ID), content.to_string()).unwrap();
    }

    fn read(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.0.join(ID)).unwrap()).unwrap()
    }

    fn names(&self) -> Vec<String> {
        std::fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn file() -> Value {
    json!({
        "zeta": { "kept": [1, null, 2.5] }, "type": "claude", "access_token": "old-access",
        "refresh_token": "old-refresh", "email": "a@example.test", "priority": 3, "proxy-url": "",
    })
}

fn credential(value: Value) -> Credential {
    Credential::from_metadata(fields(value))
}

fn fields(value: Value) -> Map<String, Value> {
    let Value::Object(fields) = value else {
        panic!("not an object")
    };
    fields
}

fn setup() -> (TempDir, CredentialStore) {
    let dir = TempDir::new();
    dir.write(&file());
    let store = CredentialStore::new(&load_credentials(&dir.0).unwrap().credentials);
    (dir, store)
}

fn refreshed() -> FieldUpdate {
    let mut update = FieldUpdate::default();
    update.set("access_token", "new-access");
    update.set("refresh_token", "new-refresh");
    update.set_text("email", Some(" "));
    update
}

#[test]
fn a_refresh_changes_only_its_own_fields() {
    let (dir, store) = setup();
    let Saved::Written(saved) = store
        .save_refresh(ID, &credential(file()), &refreshed())
        .unwrap()
    else {
        panic!("superseded")
    };
    assert_eq!(saved.profile.credential.token(), Some("new-access"));
    let mut expected = file();
    expected["access_token"] = json!("new-access");
    expected["refresh_token"] = json!("new-refresh");
    // As text, so that the order of the fields counts too.
    assert_eq!(dir.read().to_string(), expected.to_string());
    assert_eq!(dir.names(), [ID]);
    let loaded = load_credentials(&dir.0).unwrap().credentials.remove(0);
    assert_eq!(loaded.profile, saved.profile);
}

#[test]
fn another_name_for_a_token_does_not_keep_the_old_one() {
    let (dir, store) = setup();
    let mut old = file();
    old["accessToken"] = json!("old-access");
    dir.write(&old);
    let Saved::Written(saved) = store
        .save_refresh(ID, &credential(old), &refreshed())
        .unwrap()
    else {
        panic!("superseded")
    };
    assert_eq!(saved.profile.credential.token(), Some("new-access"));
}

#[test]
fn a_new_login_is_not_overwritten() {
    let (dir, store) = setup();
    let mut login = file();
    login["access_token"] = json!("login-access");
    login["refresh_token"] = json!("login-refresh");
    dir.write(&login);
    let Saved::Superseded(current) = store
        .save_refresh(ID, &credential(file()), &refreshed())
        .unwrap()
    else {
        panic!("written")
    };
    assert_eq!(current.profile.credential.token(), Some("login-access"));
    assert_eq!(dir.read(), login);
}

#[test]
fn a_setting_changed_by_someone_else_survives_and_is_reported() {
    let (dir, store) = setup();
    assert!(
        store.changed(ID).unwrap().is_some(),
        "the first look always reports"
    );
    assert!(store.changed(ID).unwrap().is_none());

    store
        .save_refresh(ID, &credential(file()), &refreshed())
        .unwrap();
    assert!(
        store.changed(ID).unwrap().is_none(),
        "the store reported its own write"
    );

    let mut edited = dir.read();
    edited["priority"] = json!(9);
    dir.write(&edited);
    let mut update = FieldUpdate::default();
    update.set("access_token", "newer-access");
    store
        .save_refresh(ID, &credential(edited), &update)
        .unwrap();
    let file = dir.read();
    assert_eq!(
        (&file["priority"], &file["access_token"]),
        (&json!(9), &json!("newer-access"))
    );
    assert_eq!(
        store
            .changed(ID)
            .unwrap()
            .expect("the edit went unreported")
            .profile
            .priority,
        9
    );
    assert!(store.changed(ID).unwrap().is_none());
}

#[test]
fn a_deleted_file_stays_deleted() {
    let (dir, store) = setup();
    std::fs::remove_file(dir.0.join(ID)).unwrap();
    assert_eq!(
        store
            .save_refresh(ID, &credential(file()), &refreshed())
            .unwrap_err(),
        StoreError::Missing
    );
    assert_eq!(
        store
            .set_fields(ID, &fields(json!({ "priority": 1 })))
            .unwrap_err(),
        StoreError::Missing
    );
    assert_eq!(store.changed(ID).unwrap_err(), StoreError::Missing);
    assert!(dir.names().is_empty());
}

#[test]
fn a_failed_write_leaves_the_file_as_it_was() {
    let (dir, store) = setup();
    // A directory where the temporary file goes.
    let blocker = dir.0.join(".a.json.tmp");
    std::fs::create_dir(&blocker).unwrap();
    let result = store.save_refresh(ID, &credential(file()), &refreshed());
    assert!(matches!(result, Err(StoreError::Write(_))), "{result:?}");
    assert_eq!(dir.read(), file());
    std::fs::remove_dir(&blocker).unwrap();
    // What a crash left behind does not stop the next write.
    std::fs::write(&blocker, "half").unwrap();
    store
        .save_refresh(ID, &credential(file()), &refreshed())
        .unwrap();
    assert_eq!(dir.names(), [ID]);
}

#[test]
fn only_settings_can_be_set_on_their_own() {
    let (dir, store) = setup();
    store.changed(ID).unwrap();
    let changed = store
        .set_fields(
            ID,
            &fields(json!({ "priority": 8, "pool_refill_route": null })),
        )
        .unwrap();
    assert_eq!(changed.profile.priority, 8);
    assert_eq!(
        store
            .changed(ID)
            .unwrap()
            .expect("the change went unreported")
            .profile
            .priority,
        8
    );
    assert_eq!(dir.read().get("pool_refill_route"), Some(&Value::Null));
    let before = dir.read();
    for name in ["access_token", "type", "email"] {
        let refused = store
            .set_fields(ID, &fields(json!({ "priority": 1, name: SECRET })))
            .unwrap_err();
        assert_eq!(refused, StoreError::Field(name.into()));
    }
    assert_eq!(dir.read(), before);
}

#[test]
fn simultaneous_writers_lose_nothing() {
    let (dir, store) = setup();
    let count = |name: &str| {
        for n in 1..=20 {
            store.set_fields(ID, &fields(json!({ name: n }))).unwrap();
        }
    };
    std::thread::scope(|scope| {
        scope.spawn(|| count("priority"));
        scope.spawn(|| count("pool_refill_route"));
        scope.spawn(|| {
            store
                .save_refresh(ID, &credential(file()), &refreshed())
                .unwrap()
        });
    });
    let end = dir.read();
    assert_eq!(
        (&end["priority"], &end["pool_refill_route"]),
        (&json!(20), &json!(20))
    );
    assert_eq!(
        (&end["access_token"], &end["zeta"]),
        (&json!("new-access"), &file()["zeta"])
    );
}

#[test]
fn nothing_shows_a_secret() {
    let (dir, store) = setup();
    let mut update = FieldUpdate::default();
    update.set("access_token", SECRET);
    let shown = format!(
        "{update:?} {:?}",
        store.save_refresh(ID, &credential(file()), &update)
    );
    assert!(
        shown.contains("access_token") && !shown.contains(SECRET),
        "{shown}"
    );

    std::fs::write(dir.0.join(ID), format!("{{\"access_token\": \"{SECRET}\"")).unwrap();
    let error = store.changed(ID).unwrap_err();
    assert_eq!(error, StoreError::Unusable(SkipReason::Malformed));
    assert!(!format!("{error} {error:?}").contains(SECRET));
    assert_eq!(
        store.changed("b.json").unwrap_err(),
        StoreError::UnknownAccount
    );
}

#[cfg(unix)]
#[test]
fn a_written_file_is_private_and_a_link_stays_a_link() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let (dir, store) = setup();
    let real = dir.0.join("real");
    std::fs::rename(dir.0.join(ID), &real).unwrap();
    std::fs::set_permissions(&real, PermissionsExt::from_mode(0o644)).unwrap();
    symlink(&real, dir.0.join(ID)).unwrap();
    store
        .save_refresh(ID, &credential(file()), &refreshed())
        .unwrap();
    assert_eq!(
        std::fs::metadata(&real).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(std::fs::symlink_metadata(dir.0.join(ID))
        .unwrap()
        .is_symlink());
    assert_eq!(dir.read()["access_token"], "new-access");
}
