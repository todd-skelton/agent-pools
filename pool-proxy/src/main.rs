//! The proxy process: `pool-proxy -config <root>/proxy.yaml`, started by the pool's supervisor.
//!
//! It serves the retained HTTP inference, token-count, image, model-list, and health routes through Corten,
//! and the management endpoints that list accounts, set their fields, recover a quota, count held
//! requests, read a provider's usage documents, tell the installed clients' versions and hand over
//! usage records, which are kept only with `usage-statistics-enabled: true`.
//! It takes up credential files as they are added, changed or deleted, and reads its other files once.
//! With `live-models.enabled: true` it asks the providers for each account's model list, and keeps
//! the lists in `live-models.cache-file`.
//!
//! It refreshes tokens, ahead of their end and after a 401, only with `token-refresh-owner: true` in
//! `proxy.yaml`. That is off by default, because a refresh replaces the refresh token: set it only when
//! the Go proxy no longer runs on the same `auth-dir`. Until then the tokens it writes are taken up.
//!
//! The management API also signs accounts in, whoever refreshes tokens.
//!
//! It keeps the running cooldowns in `auth-dir` with `save-cooldown-status: true`, and at most about
//! `logs-max-total-size-mb` of `logs/main.log` and the files it put aside.

mod app;
#[cfg(test)]
mod app_tests;
mod proxy_yaml;
mod session;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use corten::security::Policy;
use pool_proxy::client_versions::ClientVersions;
use pool_proxy::host::{Host, HostConfig, TokioClock};
use pool_proxy::service::Clock;
use pool_proxy::token_refresh::RefreshConfig;
use pool_proxy::usage::UsageQueue;
use serde_json::Value;

/// How long the first request may be kept waiting for the installed clients' versions.
const VERSION_WAIT: Duration = Duration::from_secs(2);
const USAGE: &str = "usage: pool-proxy -config <proxy.yaml>";

#[tokio::main]
async fn main() -> ExitCode {
    match run(std::env::args_os().skip(1).collect()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("pool-proxy: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(args: Vec<OsString>) -> Result<(), String> {
    let config_path = config_path(args)?;
    let policy = policy(&config_path)?;
    let settings = proxy_yaml::load(&config_path)?;
    if !settings.not_applied.is_empty() {
        eprintln!(
            "pool-proxy: settings without effect here: {}",
            settings.not_applied.join(", ")
        );
    }
    let versions = ClientVersions::new(&settings.claude_code, &settings.codex, TokioClock.now());
    let mut config = HostConfig {
        runtime: settings.runtime,
        model_lists: settings.model_lists,
        client_versions: versions.clone(),
        codex_templates: settings.codex_templates,
        multi_agent_v2: settings.multi_agent_v2,
        refresh: RefreshConfig {
            owner: settings.token_refresh_owner,
        },
        ..HostConfig::new(settings.auth_dir, settings.model_catalog)
    };
    config.save_cooldowns = settings.save_cooldowns;
    config.service.routing_log_limit = settings.log_limit;
    config.service.compaction_key_file = settings.compaction_key_file;
    config.service.inject_runtime_identity = settings.inject_runtime_identity;
    config.service.max_retry_credentials = settings.max_retry_credentials;
    config.service.quota_fallback = settings.quota_fallback;
    config.service.routing_log_path = config_path.parent().map(|root| root.join("logs/main.log"));
    let host = Arc::new(Host::load(config).map_err(|error| error.to_string())?);
    for file in host.skipped() {
        eprintln!(
            "pool-proxy: no account from {}: {:?}",
            file.path.display(),
            file.reason
        );
    }
    versions.wait(VERSION_WAIT);
    let accounts = host.service().runtime().accounts().count();
    if settings.management_key.is_empty() {
        eprintln!(
            "pool-proxy: the management API is closed: remote-management.secret-key is not set"
        );
    }
    let management = host
        .management(&settings.management_key)
        .map_err(|error| error.to_string())?;
    management.serve_client_versions(versions);
    let usage = Arc::new(UsageQueue::new(settings.usage_retention_seconds));
    if settings.usage_statistics {
        host.service().set_usage_queue(usage.clone());
    }
    // Without records it answers with an empty list.
    management.serve_usage(usage);
    let models = host.models();
    for entry in models.rejected() {
        eprintln!("pool-proxy: not served: {entry}");
    }
    let config = app::AppConfig {
        caller_scope_aliases: settings.caller_scope_aliases,
        ..app::AppConfig::new(settings.api_keys, settings.session_affinity)
    };
    let keeper = Arc::clone(&host);
    let app = app::app(Arc::clone(host.service()), management, models, config)?
        .policy(policy)
        .task("keep accounts", move |signal| async move {
            tokio::select! {
                _ = signal.aborted() => {}
                _ = Arc::clone(&keeper).keep_accounts() => {}
            }
            // Already now, so that a refresh under way has the whole shutdown time.
            keeper.close().await;
        });

    let at = (settings.host.as_str(), settings.port);
    let listener = tokio::net::TcpListener::bind(at)
        .await
        .map_err(|e| format!("cannot listen on {}:{}: {e}", at.0, at.1))?;
    let address = listener.local_addr().map_err(|e| e.to_string())?;
    eprintln!("pool-proxy: listening on {address} with {accounts} accounts");
    eprintln!(
        "pool-proxy: {}",
        match settings.token_refresh_owner {
            true => "refreshing tokens: no other proxy may use this auth-dir",
            false =>
                "not refreshing tokens: token-refresh-owner is not true, so another proxy must",
        }
    );
    let served = corten::serve_on(vec![listener], app)
        .await
        .map_err(|e| e.to_string());
    let unsaved = host.close().await;
    if !unsaved.is_empty() {
        eprintln!(
            "pool-proxy: new tokens could not be saved and are lost; sign in again: {}",
            unsaved.join(", ")
        );
    }
    served
}

/// The tailnet names that may reach this machine's proxy. Corten rejects an unknown Host with
/// 421 before routing, so keep this list in step with the public gateway's machine names.
pub(crate) fn policy(config_path: &Path) -> Result<Policy, String> {
    let root = config_path.parent().unwrap_or_else(|| Path::new("."));
    let path = root.join("state/install.json");
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {}", path.display(), e.kind()))?;
    let install: Value = serde_json::from_str(&text).map_err(|e| {
        format!(
            "{} is not valid JSON at line {} column {}",
            path.display(),
            e.line(),
            e.column()
        )
    })?;
    let hosts = install
        .get("publicGateway")
        .and_then(|gateway| gateway.get("machineHosts"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .map(str::to_ascii_lowercase);
    Ok(hosts.fold(Policy::new(), |policy, host| policy.host(&host)))
}

fn config_path(args: Vec<OsString>) -> Result<PathBuf, String> {
    match args.as_slice() {
        [flag, path] if flag == "-config" || flag == "--config" => Ok(path.into()),
        _ => Err(USAGE.into()),
    }
}
