//! Loading the Go proxy's credential files and model cache. Every credential here is made up.
//! The modules are included by path because `lib.rs` does not export `config` yet.

#[allow(dead_code)]
#[path = "../src/account_runtime.rs"]
mod account_runtime;
#[path = "../src/config.rs"]
mod config;

use account_runtime::{parse_time, Credential};
use config::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

const SECRET: &str = "fixture-secret-value";

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "pool-proxy-config-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir(&dir).unwrap();
        TempDir(dir)
    }

    fn write(&self, name: &str, text: impl ToString) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, text.to_string()).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn claude() -> Value {
    json!({
        "type": " Claude ", "access_token": SECRET, "refresh_token": SECRET, "email": "A@Example.test",
        "account_uuid": "acct-1", "organization_uuid": "Org-1", "priority": 7, "disabled": false,
        "claude_device_ids": ["device"], "pool_refill_route": { "family": "opus" }, "future": { "x": [1, null] },
    })
}

fn only(dir: &TempDir) -> LoadedCredential {
    let loaded = load_credentials(&dir.0).unwrap();
    assert_eq!((loaded.credentials.len(), &loaded.skipped), (1, &vec![]));
    loaded.credentials.into_iter().next().unwrap()
}

#[test]
fn a_credential_keeps_its_whole_file() {
    let dir = TempDir::new();
    let path = dir.write("a.json", claude());
    let got = only(&dir);
    assert_eq!(got.path, path);
    assert_eq!(
        (got.profile.id.as_str(), got.profile.provider.as_str()),
        ("a.json", "claude")
    );
    assert_eq!((got.profile.priority, got.profile.disabled), (7, false));
    assert!(got.profile.models.is_empty());
    assert_eq!(
        got.catalog_account,
        "claude|account_uuid=acct-1|organization_uuid=org-1|email=a@example.test"
    );
    assert_eq!(got.profile.auth_index, auth_index("claude", &path).unwrap());
    let Value::Object(whole) = claude() else {
        unreachable!()
    };
    assert_eq!(got.profile.credential, Credential::from_metadata(whole));
}

#[test]
fn legacy_keys_are_renamed_and_the_canonical_one_wins() {
    let dir = TempDir::new();
    dir.write(
        "a.json",
        json!({"type": "codex", "proxy-url": "old", "proxy_url": "new", "request-retry": 2}),
    );
    let Value::Object(want) = json!({"type": "codex", "proxy_url": "new", "request_retry": 2})
    else {
        unreachable!()
    };
    assert_eq!(
        only(&dir).profile.credential,
        Credential::from_metadata(want)
    );
}

#[test]
fn only_json_files_of_the_directory_itself_are_read() {
    let dir = TempDir::new();
    for name in [
        "b.JSON",
        "a.json",
        "a.json.cds",
        "a.cds",
        "a.json.bak",
        "notes.txt",
    ] {
        dir.write(name, json!({"type": "codex"}));
    }
    std::fs::create_dir(dir.0.join("nested.json")).unwrap();
    std::fs::write(dir.0.join("nested.json/c.json"), r#"{"type":"codex"}"#).unwrap();
    let loaded = load_credentials(&dir.0).unwrap();
    let ids: Vec<_> = loaded
        .credentials
        .iter()
        .map(|c| c.profile.id.as_str())
        .collect();
    assert_eq!(
        ids,
        ["a.json", if cfg!(windows) { "b.json" } else { "b.JSON" }]
    );
    assert!(loaded.skipped.is_empty());
}

#[test]
fn a_bad_file_is_reported_and_the_rest_load() {
    let dir = TempDir::new();
    dir.write("1.json", "");
    dir.write("2.json", format!("{{\"access_token\": \"{SECRET}\", oops"));
    dir.write("3.json", json!([SECRET]));
    dir.write("4.json", json!({"access_token": SECRET}));
    dir.write("5.json", json!({"type": "gemini"}));
    dir.write("6.json", json!({"type": "codex", "weight": 1.5}));
    dir.write("7.json", json!({"type": "codex", "weight": "3"}));
    let loaded = load_credentials(&dir.0).unwrap();
    let reasons: Vec<_> = loaded.skipped.iter().map(|s| s.reason).collect();
    use SkipReason::*;
    assert_eq!(
        reasons,
        [
            Empty,
            Malformed,
            Malformed,
            NoProvider,
            NoProvider,
            InvalidWeight
        ]
    );
    assert_eq!(loaded.credentials.len(), 1);
    assert!(!format!("{loaded:?}").contains(SECRET));
}

#[test]
fn priority_and_disabled_follow_go() {
    let dir = TempDir::new();
    let cases = [
        (json!(3), 3),
        (json!(-2.9), -2),
        (json!(" 4 "), 4),
        (json!("x"), 0),
        (json!(null), 0),
    ];
    for (raw, want) in cases {
        dir.write(
            "a.json",
            json!({"type": "codex", "priority": raw, "disabled": true}),
        );
        let got = only(&dir).profile;
        assert_eq!((got.priority, got.disabled), (want, true));
    }
    dir.write("a.json", json!({"type": "codex", "disabled": "true"}));
    assert!(!only(&dir).profile.disabled);
}

#[test]
fn a_missing_auth_dir_is_an_error() {
    let dir = TempDir::new();
    let error = load_credentials(&dir.0.join("none")).unwrap_err();
    assert!(matches!(
        error,
        ConfigError::Read {
            kind: std::io::ErrorKind::NotFound,
            ..
        }
    ));
}

/// Expected values computed outside this crate.
#[test]
fn auth_index_is_the_documented_hash() {
    let (path, dotted, want) = if cfg!(windows) {
        (
            r"C:\pool\auth\A.json",
            r"C:\pool\.\x\..\auth\A.json",
            "8303532b51d1c89e",
        )
    } else {
        (
            "/pool/auth/A.json",
            "/pool/./x/../auth/A.json",
            "8ecacb31e7534d51",
        )
    };
    assert_eq!(auth_index("claude", Path::new(path)).unwrap(), want);
    assert_eq!(auth_index(" Claude ", Path::new(dotted)).unwrap(), want);
    assert_ne!(auth_index("codex", Path::new(path)).unwrap(), want);
}

#[test]
fn secrets_stay_out_of_debug_and_errors() {
    let dir = TempDir::new();
    dir.write("a.json", claude());
    assert!(!format!("{:?}", load_credentials(&dir.0).unwrap()).contains(SECRET));
    // serde's own message would quote the string it did not expect.
    let path = dir.write("live-models.json", json!({"format": SECRET}));
    let error = load_model_catalog(&path).unwrap_err();
    assert!(matches!(error, ConfigError::Parse { line: 1, .. }));
    assert!(!format!("{error} {error:?}").contains(SECRET));
}

fn cache() -> Value {
    json!({"format": 1, "lists": {
        "a.json": {
            "provider": "claude",
            "account": "claude|account_uuid=acct-1|organization_uuid=org-1|email=a@example.test",
            "fetched_at": "2026-12-26T03:56:50.952951404Z",
            "models": [
                {"id": "claude-x", "object": "model", "created": 5, "owned_by": "anthropic", "type": "claude",
                 "display_name": "X", "context_length": 1000000, "max_completion_tokens": 128000,
                 "supportedInputModalities": ["text", "image"], "supportedOutputModalities": ["text"],
                 "thinking": {"min": 1024, "max": 128000, "zero_allowed": true, "dynamic_allowed": true,
                              "levels": ["low", "high", "max"]}},
                {"id": "claude-plain", "thinking": null, "supportedInputModalities": null},
            ],
        },
        "c.json": {
            "provider": "codex", "account": "codex|account_id=c", "fetched_at": "0001-01-01T00:00:00Z",
            "models": [{"id": "gpt-x", "thinking": {"levels": ["low", "disabled"]}}],
            "templates": [{"slug": "gpt-x", "anything": {"kept": true}}],
        },
        "empty.json": {"provider": "codex", "models": []},
        "blank-id.json": {"provider": "codex", "models": [{"id": " "}]},
        "null.json": null,
    }})
}

#[test]
fn the_model_cache_carries_limits_and_thinking() {
    let dir = TempDir::new();
    let catalog = load_model_catalog(&dir.write("live-models.json", cache())).unwrap();
    assert_eq!(
        catalog.lists.keys().collect::<Vec<_>>(),
        ["a.json", "c.json"]
    );

    let list = &catalog.lists["a.json"];
    assert_eq!(list.fetched_at, parse_time("2026-12-26T03:56:50.952Z"));
    let model = &list.models[0];
    assert_eq!(
        (model.context_length, model.output_limit),
        (Some(1_000_000), Some(128_000))
    );
    assert_eq!(model.input_modalities, ["text", "image"]);
    let thinking = model.thinking.as_ref().unwrap();
    assert_eq!(
        (thinking.min_budget, thinking.max_budget),
        (Some(1024), Some(128_000))
    );
    assert!(thinking.zero_allowed && thinking.dynamic_allowed);
    assert_eq!(thinking.levels, ["low", "high", "max"]);
    assert_eq!(
        (list.models[1].output_limit, &list.models[1].thinking),
        (None, &None)
    );

    let codex = &catalog.lists["c.json"];
    assert_eq!(codex.fetched_at, None);
    assert_eq!(
        codex.models[0].thinking.as_ref().unwrap().levels,
        ["low", "disabled"]
    );
    assert_eq!(codex.templates[0]["anything"], json!({"kept": true}));
}

#[test]
fn another_format_is_refused_and_a_missing_cache_is_empty() {
    let dir = TempDir::new();
    assert_eq!(
        load_model_catalog(&dir.0.join("none.json")).unwrap(),
        ModelCatalog::default()
    );
    for (text, found) in [
        (json!({"format": 2, "lists": {}}), 2),
        (json!({"lists": {}}), 0),
    ] {
        let path = dir.write("live-models.json", text);
        assert_eq!(
            load_model_catalog(&path),
            Err(ConfigError::Format { path, found })
        );
    }
}

#[test]
fn a_written_cache_reads_the_same() {
    let dir = TempDir::new();
    let mut catalog = load_model_catalog(&dir.write("live-models.json", cache())).unwrap();
    let text = String::from_utf8(catalog.to_file().unwrap()).unwrap();
    assert_eq!(
        load_model_catalog(&dir.write("again.json", text)).unwrap(),
        catalog
    );

    // Without an account a list could be taken for another's, and a check is not kept at all.
    let list = ModelList {
        account: String::new(),
        ..catalog.lists["a.json"].clone()
    };
    catalog.lists.insert("a.json".into(), list);
    dir.write("a.json", claude());
    let credential = load_credentials(&dir.0).unwrap().credentials.remove(0);
    let check = |account: &str| ListCheck {
        account: account.into(),
        at: 5,
        error: Some("why".into()),
    };
    catalog
        .checks
        .insert("a.json".into(), check(&credential.catalog_account));
    assert_eq!(
        catalog.check_for(&credential),
        Some(&check(&credential.catalog_account))
    );
    let text = String::from_utf8(catalog.to_file().unwrap()).unwrap();
    let written = load_model_catalog(&dir.write("again.txt", text)).unwrap();
    assert_eq!(
        (
            written.lists.keys().map(String::as_str).collect::<Vec<_>>(),
            written.checks.len()
        ),
        (vec!["c.json"], 0)
    );
    catalog
        .checks
        .insert("a.json".into(), check("claude|account_uuid=acct-2"));
    assert_eq!(catalog.check_for(&credential), None);
}

#[test]
fn a_list_is_used_only_for_the_account_it_was_read_for() {
    let dir = TempDir::new();
    let catalog = load_model_catalog(&dir.write("cache.txt", cache())).unwrap();
    dir.write("a.json", claude());
    let mut loaded = load_credentials(&dir.0).unwrap().credentials;
    catalog.apply(&mut loaded);
    assert_eq!(
        loaded[0].profile.models.iter().collect::<Vec<_>>(),
        ["claude-plain", "claude-x"]
    );

    let mut other = claude();
    other["account_uuid"] = json!("acct-2");
    dir.write("a.json", other);
    loaded[0].catalog_account = only(&dir).catalog_account;
    catalog.apply(&mut loaded);
    assert!(loaded[0].profile.models.is_empty());
}

#[test]
fn provider_defaults() {
    let claude = provider_urls(" Claude ").unwrap();
    assert_eq!(
        (claude.base, claude.models),
        (
            "https://api.anthropic.com",
            "https://api.anthropic.com/v1/models"
        )
    );
    let codex = provider_urls("codex").unwrap();
    assert_eq!(codex.base, "https://chatgpt.com/backend-api/codex");
    assert_eq!(codex.models, "https://chatgpt.com/backend-api/codex/models");
    assert_eq!(provider_urls("gemini"), None);
}
