//! What every request used, kept until the pool service's ledger takes it (`GET usage-queue`).
//!
//! Ported from CLIProxyAPI `5b27856` (`internal/redisqueue`, `sdk/cliproxy/usage`). Whoever
//! serves requests puts one [`UsageRecord`] here for each one that reached an account.
//!
//! # Where the port knowingly differs
//!
//! - A record holds only what `pool_core::ledger` reads. Go's also has the client's key and
//!   address, the account's email, a hash of its token and the text of failures.
//! - Of the provider's headers only those about quotas are kept.
//! - Token counts are given once, as `token_breakdown`, without the older `tokens`.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};

use http::HeaderMap;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::account_runtime::{format_time, Millis};

const DEFAULT_RETENTION: i64 = 60;
const MAX_RETENTION: i64 = 3600;
/// The version of `token_breakdown`.
const ACCOUNTING_VERSION: u32 = 2;
const QUOTA_HEADERS: [&str; 2] = ["anthropic-ratelimit-unified-", "x-codex-"];

/// Records in the order they came. Reading removes them, and one nobody reads in time is dropped.
pub struct UsageQueue {
    retention: Millis,
    records: Mutex<VecDeque<(Millis, Value)>>,
}

impl UsageQueue {
    /// `redis-usage-queue-retention-seconds`: 60 when it is not positive, and at most an hour.
    pub fn new(retention_seconds: i64) -> UsageQueue {
        let seconds = if retention_seconds > 0 {
            retention_seconds.min(MAX_RETENTION)
        } else {
            DEFAULT_RETENTION
        };
        UsageQueue {
            retention: seconds * 1000,
            records: Mutex::default(),
        }
    }

    pub fn push(&self, record: &UsageRecord, now: Millis) {
        let record = record.document();
        self.current(now).push_back((now, record));
    }

    /// Remove and return up to `count` of the oldest records.
    pub fn pop(&self, count: usize, now: Millis) -> Vec<Value> {
        let mut records = self.current(now);
        let count = count.min(records.len());
        records.drain(..count).map(|(_, record)| record).collect()
    }

    fn current(&self, now: Millis) -> MutexGuard<'_, VecDeque<(Millis, Value)>> {
        let mut records = self.records.lock().unwrap_or_else(PoisonError::into_inner);
        while records
            .front()
            .is_some_and(|(at, _)| now - at > self.retention)
        {
            records.pop_front();
        }
        records
    }
}

/// One request to one account.
#[derive(Clone, Debug, Default)]
pub struct UsageRecord {
    pub requested_at: Millis,
    pub latency: Millis,
    pub provider: String,
    pub auth_index: String,
    pub model: String,
    /// Method and path, such as `POST /v1/messages`.
    pub endpoint: String,
    pub user_agent: String,
    pub request_id: String,
    /// Ids as in `SessionIdentity`; the record has them as [`session_uuid`] gives them.
    pub session: Option<String>,
    pub parent_session: Option<String>,
    pub reasoning_effort: Option<String>,
    /// What the request asked for.
    pub service_tier: Option<String>,
    /// What the provider says it used.
    pub response_service_tier: Option<String>,
    /// The status of a failure.
    pub failure: Option<u16>,
    /// The category of a refusal, also of one after which Claude fell back by itself.
    pub refusal: Option<String>,
    /// The model Claude fell back to, when that one answered.
    pub served_by: Option<String>,
    pub tokens: TokenUsage,
    /// The provider's. Only those about quotas get into the record.
    pub response_headers: HeaderMap,
}

impl UsageRecord {
    fn document(&self) -> Value {
        let mut out = json!({
            "timestamp": format_time(self.requested_at),
            "latency_ms": self.latency,
            "provider": self.provider,
            "auth_index": self.auth_index,
            "model": self.model,
            "endpoint": self.endpoint,
            "user_agent": self.user_agent,
            "request_id": self.request_id,
            "failed": self.failure.is_some(),
            "fail": { "status_code": self.failure.unwrap_or(200) },
            "accounting_version": ACCOUNTING_VERSION,
            "token_breakdown": self.tokens.document(),
        });
        let session = self.session.as_deref().and_then(session_uuid);
        let parent = self.parent_session.as_deref().and_then(session_uuid);
        let parent =
            parent.filter(|parent| session.as_ref().is_some_and(|session| session != parent));
        for (key, value) in [
            ("session_id", &session),
            ("parent_session_id", &parent),
            ("reasoning_effort", &self.reasoning_effort),
            ("service_tier", &self.service_tier),
            ("response_service_tier", &self.response_service_tier),
            ("refusal", &self.refusal),
            ("served_by", &self.served_by),
        ] {
            if let Some(value) = value
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                out[key] = json!(value);
            }
        }
        let mut headers = Map::new();
        for name in self.response_headers.keys().map(|name| name.as_str()) {
            if QUOTA_HEADERS.iter().any(|prefix| name.starts_with(prefix)) {
                let values = self
                    .response_headers
                    .get_all(name)
                    .iter()
                    .filter_map(|value| value.to_str().ok());
                headers.insert(name.into(), values.collect());
            }
        }
        if !headers.is_empty() {
            out["response_headers"] = Value::Object(headers);
        }
        out
    }
}

/// Token counts by how they are billed. No token is in two of them, except that `reasoning` is
/// part of `output`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub uncached_input: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub output: i64,
    pub reasoning: i64,
    /// The total when the provider's counts contradict each other; the others are then 0.
    pub unclassified: i64,
    pub inconsistent: bool,
}

impl TokenUsage {
    /// From the `usage` of a Claude message. In a stream, `message_delta`'s fields replace those
    /// of `message_start`.
    pub fn claude(usage: &Value) -> TokenUsage {
        let details = &usage["output_tokens_details"];
        let reasoning = [
            &details["thinking_tokens"],
            &details["reasoning_tokens"],
            &usage["thinking_tokens"],
        ];
        TokenUsage {
            uncached_input: count(&usage["input_tokens"]),
            cache_read: count(&usage["cache_read_input_tokens"]),
            cache_write: count(&usage["cache_creation_input_tokens"]),
            output: count(&usage["output_tokens"]),
            reasoning: reasoning
                .into_iter()
                .find(|n| !n.is_null())
                .map_or(0, |n| count(n).max(0)),
            ..TokenUsage::default()
        }
        .checked(0)
    }

    /// From the `usage` of a Codex response, whose input includes what the cache served.
    pub fn codex(usage: &Value) -> TokenUsage {
        let details = &usage["input_tokens_details"];
        let cache_read = count(&details["cached_tokens"]);
        let written = [
            &details["cache_creation_tokens"],
            &details["cache_write_tokens"],
        ];
        let cache_write = written.into_iter().find(|n| !n.is_null()).map_or(0, count);
        TokenUsage {
            uncached_input: count(&usage["input_tokens"])
                .saturating_sub(cache_read)
                .saturating_sub(cache_write),
            cache_read,
            cache_write,
            output: count(&usage["output_tokens"]),
            reasoning: count(&usage["output_tokens_details"]["reasoning_tokens"]),
            ..TokenUsage::default()
        }
        .checked(count(&usage["total_tokens"]))
    }

    fn input(&self) -> i64 {
        self.uncached_input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }

    /// `total` is what the provider says, 0 when it does not.
    fn checked(self, total: i64) -> TokenUsage {
        let sum = self.input().saturating_add(self.output);
        let counts = [
            self.uncached_input,
            self.cache_read,
            self.cache_write,
            self.output,
            self.reasoning,
            total,
        ];
        if counts.iter().all(|n| *n >= 0)
            && self.reasoning <= self.output
            && (total == 0 || total == sum)
        {
            return self;
        }
        let unclassified = if total > 0 { total } else { sum.max(0) };
        TokenUsage {
            unclassified,
            inconsistent: true,
            ..TokenUsage::default()
        }
    }

    fn document(&self) -> Value {
        let input = self.input();
        json!({
            "schema_version": ACCOUNTING_VERSION,
            "quality": if self.inconsistent { "inconsistent" } else { "complete" },
            "total_tokens": input.saturating_add(self.output).saturating_add(self.unclassified),
            "input": {
                "total_tokens": input,
                "uncached_tokens": self.uncached_input,
                "cache_read_tokens": self.cache_read,
                "cache_write_tokens": self.cache_write,
            },
            "output": {
                "total_tokens": self.output,
                "non_reasoning_tokens": self.output - self.reasoning,
                "reasoning_tokens": self.reasoning,
            },
            "unclassified_tokens": self.unclassified,
        })
    }
}

fn count(value: &Value) -> i64 {
    value.as_i64().unwrap_or(0)
}

/// Add what a later event of a Claude stream says to the usage seen so far, which starts as
/// `null`. A zero never replaces a count: `message_delta` can repeat the input fields as 0.
pub fn merge_usage(seen: &mut Value, update: &Value) {
    match (seen, update) {
        (Value::Object(seen), Value::Object(update)) => {
            for (key, value) in update {
                merge_usage(seen.entry(key.as_str()).or_insert(Value::Null), value);
            }
        }
        (_, Value::Null) => {}
        (seen, update) if seen.is_null() || update.as_i64() != Some(0) => *seen = update.clone(),
        _ => {}
    }
}

/// The UUID the ledger knows a session by: the client's own without its `claude:` or `codex:`,
/// and for any other id one made from it, the same as the Go proxy's (`NormalizeToCanonicalUUID`).
pub fn session_uuid(id: &str) -> Option<String> {
    let mut id = id.trim();
    while let Some(rest) = id
        .strip_prefix("claude:")
        .or_else(|| id.strip_prefix("codex:"))
    {
        id = rest.trim();
    }
    if id.is_empty() {
        return None;
    }
    let is_uuid = |text: &str| {
        text.len() == 36
            && text.bytes().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
    };
    let after_prefix = id.split_once(':').map(|(_, rest)| rest.trim());
    if let Some(uuid) = [Some(id), after_prefix]
        .into_iter()
        .flatten()
        .find(|text| is_uuid(text))
    {
        return Some(uuid.to_lowercase());
    }
    let mut hash = Sha256::new();
    hash.update(b"cpa:canonical-uuid:v1\0");
    hash.update(id.as_bytes());
    let mut bytes = hash.finalize();
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes[..16].iter().map(|b| format!("{b:02x}")).collect();
    Some(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}
