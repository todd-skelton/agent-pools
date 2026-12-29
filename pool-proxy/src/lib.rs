//! The pool's provider proxy, ported from Go: CLIProxyAPI `5b27856` with this repository's
//! `proxy-build/pool.patch`, as it was at `109c22a` (it is no longer in the tree). Comments that say
//! "Go" or name a `.go` file mean that source.
//!
//! Account and translation logic is pure and independently testable; [`reqwest_transport`] supplies
//! the real HTTP boundary while the host owns runtime, credential-file, and Corten server wiring.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use http::HeaderMap;
use serde::{Deserialize, Serialize};

/// Account selection, cooldown, quota recovery, and outage-hold state for the provider runtime.
pub mod account_runtime;
/// The provider reads made for pool-core with an account's token.
pub mod api_call;
/// Shrinks images to Claude's limits.
pub mod claude_image;
/// The versions of the installed Claude Code and Codex.
pub mod client_versions;
/// Compaction checkpoints and handoff summaries, in the Go proxy's formats.
pub mod compaction;
/// Read-only credential and live-model catalog loaders matching the existing proxy files.
pub mod config;

mod cooldown_file;
/// Saves changes to the credential files without losing what others wrote to them.
pub mod credential_store;
/// Builds a serving boundary from the existing credential and live-model files.
pub mod host;
/// Request handling for Codex's image generation and edit endpoints.
pub mod images;
/// Reads each account's model list from its provider.
mod live_models;
/// The management API that pool-core and shadow use.
pub mod management;
/// Answers `GET /v1/models` in each client's shape.
pub mod models;
/// Reqwest-backed provider transport for the serving boundary.
pub mod reqwest_transport;

mod routing_log;
/// Provider-transport boundary and request dispatcher for the active HTTP paths.
pub mod service;
/// Signs accounts in: the provider's sign-in address, and the callback that ends a sign-in.
pub mod signin;
/// Request handling for Claude's token-counting endpoint.
pub mod token_count;
/// Exchanges refresh tokens with Claude and Codex, only when this process owns refreshing.
pub mod token_refresh;
/// JSON translation and streaming event adapters for the active Codex/Claude paths.
pub mod translation;
/// What each request used, queued for the pool service's ledger.
pub mod usage;

/// A provider account and the model-scoped state attached to it.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Account {
    pub id: String,
    pub provider: String,
    #[serde(default)]
    pub models: BTreeMap<String, ModelState>,
    #[serde(default)]
    pub quota: QuotaState,
}

/// A model's temporary availability state.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct ModelState {
    pub blocked_until: Option<i64>,
    pub block_reason: Option<String>,
}

/// Credential-wide quota state. A model-specific block remains in `ModelState`.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct QuotaState {
    pub blocked_until: Option<i64>,
    pub reason: Option<String>,
    pub generation: u64,
}

/// A parsed reset deadline. `model_scoped` is true only when shared windows are explicitly
/// allowed and a model-family window is rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeLimit {
    pub reset_at: i64,
    pub model_scoped: bool,
}

/// Parse Claude's unified rate-limit headers without adding a random grace period. Callers can
/// add their configured grace after this deterministic result.
pub fn claude_limit(headers: &HeaderMap, now: i64) -> Option<ClaudeLimit> {
    let status = header(headers, "anthropic-ratelimit-unified-status");
    let status_5h = header(headers, "anthropic-ratelimit-unified-5h-status");
    let status_7d = header(headers, "anthropic-ratelimit-unified-7d-status");
    let (model_windows, other_rejected) = rejected_model_windows(headers);
    let model_scoped = (status_5h.is_empty() || allowed(&status_5h))
        && allowed(&status_7d)
        && !model_windows.is_empty()
        && !other_rejected;

    let mut rejected = status == "rejected" || status_5h == "rejected" || status_7d == "rejected";
    rejected |= !model_windows.is_empty();
    let mut deadlines = Vec::new();
    if let Some(raw) = header_opt(headers, "retry-after") {
        rejected = true;
        if let Ok(seconds) = raw.parse::<i64>() {
            if seconds > 0 {
                deadlines.push(now.saturating_add(seconds));
            }
        } else if let Some(at) = parse_timestamp(&raw) {
            deadlines.push(at);
        }
    }
    if status_5h == "rejected" {
        push_reset(
            headers,
            "anthropic-ratelimit-unified-5h-reset",
            &mut deadlines,
        );
    }
    if status_7d == "rejected" {
        push_reset(
            headers,
            "anthropic-ratelimit-unified-7d-reset",
            &mut deadlines,
        );
    }
    for window in model_windows {
        push_reset(
            headers,
            &format!("anthropic-ratelimit-unified-{window}-reset"),
            &mut deadlines,
        );
    }
    if rejected && !model_scoped {
        push_reset(headers, "anthropic-ratelimit-unified-reset", &mut deadlines);
    }
    deadlines.retain(|at| *at > now);
    deadlines.into_iter().max().map(|reset_at| ClaudeLimit {
        reset_at,
        model_scoped,
    })
}

fn header(headers: &HeaderMap, name: &str) -> String {
    header_opt(headers, name)
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn header_opt(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(key, _)| key.as_str().eq_ignore_ascii_case(name))
        .and_then(|(_, value)| value.to_str().ok())
        .map(|value| value.trim().to_string())
}

fn allowed(value: &str) -> bool {
    matches!(value, "allowed" | "allowed_warning")
}

fn rejected_model_windows(headers: &HeaderMap) -> (Vec<String>, bool) {
    let mut model = Vec::new();
    let mut other = false;
    for (key, value) in headers {
        let key = key.as_str().to_ascii_lowercase();
        let Some(window) = key
            .strip_prefix("anthropic-ratelimit-unified-")
            .and_then(|v| v.strip_suffix("-status"))
        else {
            continue;
        };
        let Ok(value) = value.to_str() else { continue };
        if !value.trim().eq_ignore_ascii_case("rejected") {
            continue;
        }
        if matches!(window, "status" | "5h" | "7d" | "overage") {
            continue;
        }
        if is_model_window(window) {
            model.push(window.to_string());
        } else {
            other = true;
        }
    }
    model.sort();
    model.dedup();
    (model, other)
}

fn is_model_window(window: &str) -> bool {
    let Some((prefix, scope)) = window.split_once('_') else {
        return false;
    };
    let Some(unit) = prefix.chars().last() else {
        return false;
    };
    if !matches!(unit, 'h' | 'd') || prefix[..prefix.len() - 1].parse::<u32>().is_err() {
        return false;
    }
    matches!(scope, "oi" | "fable" | "opus" | "sonnet" | "haiku")
}

fn push_reset(headers: &HeaderMap, name: &str, deadlines: &mut Vec<i64>) {
    if let Some(value) = header_opt(headers, name) {
        if let Ok(seconds) = value.parse::<i64>() {
            deadlines.push(seconds);
        } else if let Some(at) = parse_timestamp(&value) {
            deadlines.push(at);
        }
    }
}

fn parse_timestamp(value: &str) -> Option<i64> {
    value.parse::<i64>().ok().filter(|v| *v > 0)
}

/// Return whether an account is available for a model at a Unix timestamp.
pub fn eligible(account: &Account, model: &str, now: i64) -> bool {
    if account.quota.blocked_until.is_some_and(|until| until > now) {
        return false;
    }
    account
        .models
        .get(model)
        .is_none_or(|state| state.blocked_until.is_none_or(|until| until <= now))
}

/// Apply a model-scoped or credential-wide quota result.
pub fn apply_quota_result(
    account: &mut Account,
    model: &str,
    reset_at: i64,
    model_scoped: bool,
    reason: &str,
) {
    if model_scoped {
        let state = account.models.entry(model.to_string()).or_default();
        state.blocked_until = Some(state.blocked_until.unwrap_or_default().max(reset_at));
        state.block_reason = Some(reason.to_string());
    } else {
        account.quota.blocked_until = Some(
            account
                .quota
                .blocked_until
                .unwrap_or_default()
                .max(reset_at),
        );
        account.quota.reason = Some(reason.to_string());
        account.quota.generation = account.quota.generation.saturating_add(1);
    }
}

/// Stable observation consumed by the pool refresh layer.
pub fn routing_observation(account: &Account, now: i64) -> serde_json::Value {
    let models = account.models.iter().map(|(name, state)| {
        serde_json::json!({"id": name, "blocked": state.blocked_until.is_some_and(|until| until > now), "blockedUntil": state.blocked_until})
    }).collect::<Vec<_>>();
    serde_json::json!({
        "generation": account.quota.generation.to_string(),
        "quota_blocked": account.quota.blocked_until.is_some_and(|until| until > now),
        "models": models,
        "next_retry_after": account.quota.blocked_until,
        "quota": account.quota.reason,
    })
}

/// Unix seconds used by callers that do not inject a clock.
pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Add a bounded grace period to a parsed reset.
pub fn with_grace(limit: ClaudeLimit, grace: Duration) -> ClaudeLimit {
    ClaudeLimit {
        reset_at: limit.reset_at.saturating_add(grace.as_secs() as i64),
        ..limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    #[test]
    fn model_only_rejection_stays_model_scoped() {
        let mut h = HeaderMap::new();
        h.insert(
            "anthropic-ratelimit-unified-status",
            HeaderValue::from_static("rejected"),
        );
        h.insert(
            "anthropic-ratelimit-unified-7d-status",
            HeaderValue::from_static("allowed"),
        );
        h.insert(
            "anthropic-ratelimit-unified-7d_oi-status",
            HeaderValue::from_static("rejected"),
        );
        h.insert(
            "anthropic-ratelimit-unified-7d_oi-reset",
            HeaderValue::from_static("200"),
        );
        assert_eq!(
            claude_limit(&h, 100),
            Some(ClaudeLimit {
                reset_at: 200,
                model_scoped: true
            })
        );
    }

    #[test]
    fn shared_rejection_uses_latest_reset() {
        let mut h = HeaderMap::new();
        h.insert(
            "anthropic-ratelimit-unified-5h-status",
            HeaderValue::from_static("rejected"),
        );
        h.insert(
            "anthropic-ratelimit-unified-5h-reset",
            HeaderValue::from_static("200"),
        );
        h.insert(
            "anthropic-ratelimit-unified-status",
            HeaderValue::from_static("rejected"),
        );
        h.insert(
            "anthropic-ratelimit-unified-reset",
            HeaderValue::from_static("300"),
        );
        assert_eq!(claude_limit(&h, 100).unwrap().reset_at, 300);
    }

    #[test]
    fn account_quota_blocks_and_expires() {
        let mut account = Account {
            id: "a".into(),
            provider: "claude".into(),
            ..Default::default()
        };
        apply_quota_result(&mut account, "claude-opus", 200, true, "quota");
        assert!(!eligible(&account, "claude-opus", 199));
        assert!(eligible(&account, "claude-opus", 200));
    }
}
