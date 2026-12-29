//! Account runtime: which account serves a request, and what each result does to it.
//!
//! Ported from CLIProxyAPI `5b27856` with `proxy-build/pool.patch` (`sdk/cliproxy/auth`), for the
//! configuration the pool runs: fill-first selection, session affinity, model-scoped cooldowns
//! and outage holds. The module does no I/O, never sleeps and takes the time as `now`
//! (milliseconds since the epoch), so one lock around [`AccountRuntime`] gives the atomicity
//! the Go manager gets from its mutex.
//!
//! # What the caller must do
//!
//! 1. Classify failures. A fault of the request itself is reported with
//!    [`CODE_REQUEST_SCOPED`], a client abort or socket close with
//!    [`CODE_CONNECTION_LIFECYCLE`], and a structured "no such model" body with code
//!    `model_not_found`. Unmarked, they cool the account like any other failure.
//! 2. Pass a session identity it has already extracted and bounded ([`SessionIdentity`]).
//!    Subagents are always bound on their own, as `session-affinity-subagents: false` does.
//! 3. Redact error messages before passing them in; they are kept and reported.
//! 4. Call [`AccountRuntime::finish_hold`] for every hold that began, also when the client
//!    goes away. A dropped hold would keep its probe token and block other probes.
//! 5. Persist [`AccountRuntime::cooldown_records`] and the credential files itself.
//!
//! # Where the port knowingly differs
//!
//! - Times are whole milliseconds and are written in UTC. A failure in the same millisecond as
//!   a recovery's `observed_after` counts as newer than it, so it is kept.
//! - A refresh result for a credential that was replaced meanwhile is dropped
//!   ([`RefreshError::Stale`]); Go still recorded a failure's error on the new credential.
//! - Results without a model are refused; every active route names one.
//!
//! # Not here
//!
//! Prompt-prefix (LCP) affinity for requests without a session, model aliases, per-account
//! retry or cooling overrides, the free-plan filter, round-robin and weighted selection, quota
//! header snapshots (`signals`), refresh scheduling, and startup readiness.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Milliseconds since the epoch, or a length in milliseconds.
pub type Millis = i64;

pub const CODE_REQUEST_SCOPED: &str = "request_scoped";
pub const CODE_CONNECTION_LIFECYCLE: &str = "connection_lifecycle";
/// Cools the account even when the failure would otherwise be excused.
pub const CODE_FORCE_COOLDOWN: &str = "force_cooldown";
pub const TOKEN_PLACEHOLDER: &str = "$TOKEN$";

const SECOND: Millis = 1_000;
const MINUTE: Millis = 60 * SECOND;
const HOUR: Millis = 60 * MINUTE;
const QUOTA_BACKOFF_BASE: Millis = SECOND;
const QUOTA_BACKOFF_MAX: Millis = 30 * MINUTE;
const MIN_QUOTA_COOLDOWN: Millis = 10 * SECOND;
const DEFAULT_TRANSIENT_COOLDOWN: Millis = MINUTE;
const REFRESH_FAILURE_BACKOFF: Millis = 5 * MINUTE;
const RECOVERY_OBSERVATION_MAX_AGE: Millis = MINUTE;
const REFRESH_MESSAGE_LIMIT: usize = 512;
const QUOTA: &str = "quota";
const CREDENTIAL_QUOTA: &str = "credential_quota";
const CLOUDFLARE_CHALLENGE: &str = "cloudflare challenge";

// --- Time ---

/// `Option<Millis>` as Go writes a `time.Time`: RFC 3339, with year 1 for "not set".
pub mod go_time {
    use super::{format_time, parse_time, Millis};
    use serde::{de::Error, Deserialize, Deserializer, Serializer};

    const ZERO: &str = "0001-01-01T00:00:00Z";

    pub fn serialize<S: Serializer>(at: &Option<Millis>, s: S) -> Result<S::Ok, S::Error> {
        match at {
            Some(ms) => s.serialize_str(&format_time(*ms)),
            None => s.serialize_str(ZERO),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Millis>, D::Error> {
        let Some(text) = Option::<String>::deserialize(d)? else {
            return Ok(None);
        };
        if text.starts_with("0001-01-01T") {
            return Ok(None);
        }
        parse_time(&text)
            .map(Some)
            .ok_or_else(|| D::Error::custom("invalid RFC 3339 time"))
    }
}

/// RFC 3339 in UTC, with a fraction only when there is one.
pub fn format_time(ms: Millis) -> String {
    let days = ms.div_euclid(86_400_000);
    let rest = ms.rem_euclid(86_400_000);
    // Civil date from a day count (proleptic Gregorian, eras of 400 years from 1 March).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let (h, m, s, frac) = (
        rest / HOUR,
        rest / MINUTE % 60,
        rest / SECOND % 60,
        rest % SECOND,
    );
    let mut out = format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}");
    if frac != 0 {
        out.push_str(format!(".{frac:03}").trim_end_matches('0'));
    }
    out.push('Z');
    out
}

/// RFC 3339, or the zoneless `YYYY-MM-DD HH:MM[:SS]` credential files may hold (read as UTC).
pub fn parse_time(text: &str) -> Option<Millis> {
    let text = text.trim();
    let b = text.as_bytes();
    if !text.is_ascii() || b.len() < 16 || b[4] != b'-' || b[7] != b'-' || b[13] != b':' {
        return None;
    }
    let zoned = match b[10] {
        b'T' => true,
        b' ' => false,
        _ => return None,
    };
    let number = |s: &str| -> Option<i64> {
        (!s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()))
            .then(|| s.parse().ok())
            .flatten()
    };
    let (year, month, day) = (
        number(&text[..4])?,
        number(&text[5..7])?,
        number(&text[8..10])?,
    );
    let (hour, minute) = (number(&text[11..13])?, number(&text[14..16])?);
    let mut rest = &text[16..];
    let mut second = 0;
    if rest.starts_with(':') {
        second = number(rest.get(1..3)?)?;
        rest = &rest[3..];
    } else if zoned {
        return None;
    }
    let mut millis = 0;
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        millis = number(&format!("{:0<3}", &fraction[..digits])[..3])?;
        rest = &fraction[digits..];
    }
    let offset = match (zoned, rest) {
        (true, "Z") | (false, "") => 0,
        (true, zone) if zone.len() == 6 && zone.as_bytes()[3] == b':' => {
            let (h, m) = (number(&zone[1..3])?, number(&zone[4..6])?);
            if h > 23 || m > 59 {
                return None;
            }
            match zone.as_bytes()[0] {
                b'+' => h * HOUR + m * MINUTE,
                b'-' => -(h * HOUR + m * MINUTE),
                _ => return None,
            }
        }
        _ => return None,
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let month_days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => 28 + i64::from(leap),
        _ => return None,
    };
    if !(1..=month_days).contains(&day) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (month + 9) % 12;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + (153 * mp + 2) / 5 + day - 1;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400_000 + hour * HOUR + minute * MINUTE + second * SECOND + millis - offset)
}

fn unix_to_millis(raw: i64) -> Option<Millis> {
    match raw {
        ..=0 => None,
        1..=1_000_000_000_000 => Some(raw * SECOND),
        _ => Some(raw),
    }
}

fn whole_number(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
}

fn time_value(v: &Value) -> Option<Millis> {
    match v {
        Value::String(s) => {
            parse_time(s).or_else(|| s.trim().parse().ok().and_then(unix_to_millis))
        }
        other => whole_number(other).and_then(unix_to_millis),
    }
}

fn is_after(at: Option<Millis>, now: Millis) -> bool {
    at.is_some_and(|t| t > now)
}

// --- Credentials ---

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialKind {
    Oauth,
    ApiKey,
}

/// An account's credential file and, for a configured key, the key. It is deliberately not
/// serializable, and its `Debug` shows no values.
#[derive(Clone, Default, PartialEq)]
pub struct Credential {
    metadata: Map<String, Value>,
    api_key: Option<String>,
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credential")
            .field("kind", &self.kind())
            .finish_non_exhaustive()
    }
}

impl Credential {
    /// The parsed credential file.
    pub fn from_metadata(metadata: Map<String, Value>) -> Credential {
        Credential {
            metadata,
            api_key: None,
        }
    }

    pub(crate) fn metadata(&self) -> &Map<String, Value> {
        &self.metadata
    }

    pub fn from_api_key(key: impl Into<String>) -> Credential {
        Credential {
            metadata: Map::new(),
            api_key: Some(key.into()),
        }
    }

    fn text(&self, key: &str) -> Option<&str> {
        text_in(&self.metadata, key)
    }

    pub fn kind(&self) -> CredentialKind {
        let key = self
            .api_key
            .as_deref()
            .is_some_and(|k| !k.trim().is_empty());
        if key {
            CredentialKind::ApiKey
        } else {
            CredentialKind::Oauth
        }
    }

    /// What `$TOKEN$` stands for, in the proxy's order of preference.
    pub fn token(&self) -> Option<&str> {
        let nested = |key: &str| {
            self.metadata
                .get("token")?
                .as_object()
                .and_then(|t| text_in(t, key))
        };
        self.text("accessToken")
            .or_else(|| self.text("access_token"))
            .or_else(|| self.text("token"))
            .or_else(|| nested("access_token"))
            .or_else(|| nested("accessToken"))
            .or_else(|| self.text("id_token"))
            .or_else(|| self.text("cookie"))
            .or_else(|| {
                self.api_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|k| !k.is_empty())
            })
    }

    /// Claude OAuth's account UUID, when the credential file records it.
    pub(crate) fn claude_account_uuid(&self) -> Option<&str> {
        self.text("account_uuid")
            .or_else(|| self.text("accountUuid"))
    }

    /// A persisted Claude device identity. Go stores a pool under
    /// `claude_device_ids`; the first entry is a safe fallback when no session
    /// selector is available. This never generates or exposes a credential.
    pub(crate) fn claude_device_id(&self) -> Option<&str> {
        self.metadata
            .get("claude_device_ids")
            .and_then(Value::as_array)
            .and_then(|ids| ids.iter().find_map(Value::as_str))
            .or_else(|| self.text("claude_device_id"))
            .or_else(|| self.text("device_id"))
    }

    fn access_token(&self) -> Option<&str> {
        self.text("access_token")
            .or_else(|| self.text("accessToken"))
    }

    pub fn has_refresh_token(&self) -> bool {
        self.refresh_token().is_some()
    }

    pub(crate) fn refresh_token(&self) -> Option<&str> {
        self.text("refresh_token")
            .or_else(|| self.text("refreshToken"))
    }

    /// When the access token expires: its own `exp` claim if it is a JWT, else the file's.
    pub fn access_token_expires_at(&self) -> Option<Millis> {
        let token = self.access_token()?;
        jwt_expiry(token).or_else(|| expiry_in(&self.metadata))
    }

    pub fn has_valid_access_token(&self, now: Millis) -> bool {
        self.access_token().is_some() && self.access_token_expires_at().is_none_or(|at| at > now)
    }

    /// A new login or a refresh, as opposed to a rewrite that keeps the same tokens.
    pub fn differs_from(&self, other: &Credential) -> bool {
        let id = |c: &Credential| {
            c.text("id_token")
                .or_else(|| c.text("idToken"))
                .map(str::to_string)
        };
        self.access_token() != other.access_token()
            || self.refresh_token() != other.refresh_token()
            || id(self) != id(other)
            || self.api_key != other.api_key
    }

    /// The refill preference the pool service wrote (`pool_refill_route`), while it lasts.
    fn refill_route(&self, now: Millis) -> Option<(&str, bool)> {
        let route = self.metadata.get("pool_refill_route")?.as_object()?;
        let family = route.get("family")?.as_str()?;
        if !matches!(family, "fable" | "opus" | "sonnet" | "haiku") {
            return None;
        }
        let until = route
            .get("until")?
            .as_str()
            .filter(|s| s.contains('T'))
            .and_then(parse_time)?;
        (now < until).then(|| (family, route.get("allowOther") == Some(&Value::Bool(true))))
    }
}

fn text_in<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn expiry_in(map: &Map<String, Value>) -> Option<Millis> {
    let absolute = [
        "expired",
        "expire",
        "expires_at",
        "expiresAt",
        "expiry",
        "expires",
    ];
    if let Some(at) = absolute
        .iter()
        .find_map(|k| map.get(*k).and_then(time_value))
    {
        return Some(at);
    }
    let seconds = ["expires_in", "expiresIn"]
        .iter()
        .find_map(|k| match map.get(*k)? {
            Value::String(s) => s.trim().parse::<i64>().ok().filter(|n| *n > 0),
            v => whole_number(v).filter(|n| *n > 0),
        });
    let issued = ["timestamp", "issued_at", "issuedAt"]
        .iter()
        .find_map(|k| map.get(*k).and_then(time_value));
    if let (Some(seconds), Some(issued)) = (seconds, issued) {
        return Some(issued.saturating_add(seconds.saturating_mul(SECOND)));
    }
    ["token", "Token"]
        .iter()
        .find_map(|k| expiry_in(map.get(*k)?.as_object()?))
}

/// The `exp` claim, read without verifying the signature: only the provider can do that.
fn jwt_expiry(token: &str) -> Option<Millis> {
    let mut parts = token.trim().split('.');
    let (_, payload, _) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let claims: Value = serde_json::from_slice(&base64url(payload)?).ok()?;
    match claims.get("exp")? {
        Value::String(s) => s.trim().parse().ok().and_then(unix_to_millis),
        v => whole_number(v).and_then(unix_to_millis),
    }
}

fn base64url(text: &str) -> Option<Vec<u8>> {
    let text = text.trim_end_matches('=');
    if text.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut bits, mut held) = (0u32, 0);
    for c in text.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(v);
        held += 6;
        if held >= 8 {
            held -= 8;
            out.push((bits >> held) as u8);
            bits &= (1 << held) - 1;
        }
    }
    Some(out)
}
// --- Failures and state ---

/// A failure as the proxy records it.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct RuntimeError {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub code: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
    /// 0 when no response arrived.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub http_status: u16,
}

fn is_zero(n: &u16) -> bool {
    *n == 0
}

impl RuntimeError {
    pub fn http(status: u16, message: impl Into<String>) -> RuntimeError {
        RuntimeError {
            message: message.into(),
            http_status: status,
            ..Default::default()
        }
    }

    pub fn with_code(code: &str, message: impl Into<String>) -> RuntimeError {
        RuntimeError {
            code: code.into(),
            message: message.into(),
            ..Default::default()
        }
    }

    fn is_unauthorized(&self) -> bool {
        let text = self.message.to_lowercase();
        self.http_status == 401
            || self.code.eq_ignore_ascii_case("unauthorized")
            || text.contains("status 401")
            || text.contains("401 unauthorized")
    }

    /// Says nothing about the account: the request's own fault, or the connection ended.
    fn spares_account(&self) -> bool {
        match self.code.as_str() {
            CODE_FORCE_COOLDOWN => return false,
            CODE_REQUEST_SCOPED | CODE_CONNECTION_LIFECYCLE => return true,
            _ => {}
        }
        // With a status it is the provider's answer, whatever its text says.
        if self.http_status != 0 {
            return false;
        }
        let text = self.message.trim().to_lowercase();
        matches!(
            text.as_str(),
            "context canceled" | "context deadline exceeded" | "eof"
        ) || [
            "unexpected eof",
            "websocket: close 1000",
            "websocket: close 1001",
            "websocket: close 1006",
        ]
        .iter()
        .any(|m| text.contains(m))
    }

    fn is_model_unsupported(&self) -> bool {
        if matches!(
            self.code.to_lowercase().as_str(),
            "model_not_found" | "unknown_model" | "model_does_not_exist"
        ) {
            return true;
        }
        let text = self.message.to_lowercase();
        matches!(self.http_status, 400 | 404 | 422)
            && [
                "model_not_supported",
                "requested model is not supported",
                "requested model is unsupported",
                "requested model is unavailable",
                "model is not supported",
                "model not supported",
                "unsupported model",
                "model unavailable",
                "not available for your plan",
                "not available for your account",
            ]
            .iter()
            .any(|m| text.contains(m))
    }

    fn is_cloudflare_challenge(&self) -> bool {
        let text = self.message.to_lowercase();
        self.http_status < 500
            && (["challenge-platform", "cf-mitigated", CLOUDFLARE_CHALLENGE]
                .iter()
                .any(|m| text.contains(m))
                || (text.contains("just a moment") && text.contains("cloudflare")))
    }

    /// How long a failure that is no quota limit, challenge or transient error blocks a model.
    fn fixed_cooldown(&self) -> Option<Millis> {
        if self.is_model_unsupported() {
            return Some(12 * HOUR);
        }
        if self.is_cloudflare_challenge() {
            return None;
        }
        let invalid_grant = matches!(self.http_status, 400 | 401)
            && (self.code.to_lowercase().contains("invalid_grant")
                || self.message.to_lowercase().contains("invalid_grant"));
        match self.http_status {
            _ if invalid_grant => Some(30 * MINUTE),
            401..=403 => Some(30 * MINUTE),
            404 => Some(12 * HOUR),
            _ => None,
        }
    }
}

/// 408, the gateway errors, Cloudflare's origin errors and Anthropic's 529 "overloaded".
fn is_transient_status(status: u16) -> bool {
    matches!(status, 408 | 500 | 502 | 503 | 504 | 520..=526 | 529)
}

/// Statuses after which another round over the accounts may help.
fn is_retry_round_status(status: u16) -> bool {
    matches!(status, 403 | 408 | 429 | 500 | 502 | 503 | 504 | 529)
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    #[default]
    Active,
    Error,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Quota {
    #[serde(default)]
    pub exceeded: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default, with = "go_time")]
    pub next_recover_at: Option<Millis>,
    #[serde(default)]
    pub backoff_level: u32,
}

impl Quota {
    /// The deadline after a 429 without `Retry-After`. Failures inside an open window reuse
    /// it, so a burst climbs the backoff ladder once.
    fn after_failure(&self, now: Millis) -> (Millis, u32) {
        if let Some(at) = self.next_recover_at.filter(|at| *at > now) {
            return (at, self.backoff_level);
        }
        let (cooldown, level) = next_backoff(self.backoff_level);
        (now + cooldown, level)
    }

    fn is_quota_failure(&self, last_error: Option<&RuntimeError>) -> bool {
        self.exceeded
            && (self.reason == QUOTA || self.reason == CREDENTIAL_QUOTA)
            && last_error.is_none_or(|e| e.http_status == 429)
    }

    fn holds_credential(&self, now: Millis) -> bool {
        self.exceeded && self.reason == CREDENTIAL_QUOTA && is_after(self.next_recover_at, now)
    }
}

fn next_backoff(level: u32) -> (Millis, u32) {
    let cooldown = QUOTA_BACKOFF_BASE << level.min(20);
    if cooldown >= QUOTA_BACKOFF_MAX {
        (QUOTA_BACKOFF_MAX, level)
    } else {
        (cooldown, level + 1)
    }
}

/// What one model's results say about it on one account.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelState {
    pub status: Status,
    pub status_message: String,
    pub unavailable: bool,
    pub next_retry_after: Option<Millis>,
    pub last_error: Option<RuntimeError>,
    pub quota: Quota,
    pub updated_at: Option<Millis>,
}

impl ModelState {
    fn reset(&mut self, now: Millis) {
        *self = ModelState {
            updated_at: Some(now),
            ..Default::default()
        };
    }

    /// A quota block a recovery clears. A credential-wide block leaves each model's own last
    /// error as it was, so that error says nothing about the block.
    fn is_quota_failure(&self) -> bool {
        (self.quota.exceeded && self.quota.reason == CREDENTIAL_QUOTA)
            || self.quota.is_quota_failure(self.last_error.as_ref())
    }

    /// The model's own cooldown that a credential-wide block was laid over, if still running.
    fn own_cooldown_under(&self, now: Millis) -> Option<Millis> {
        if self.quota.reason != CREDENTIAL_QUOTA {
            return None;
        }
        let until = self.updated_at? + self.last_error.as_ref()?.fixed_cooldown()?;
        (until > now).then_some(until)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockReason {
    Disabled,
    /// A quota block with a known end.
    Cooldown,
    /// Signed out, expired, or cooling after another failure.
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block {
    pub reason: BlockReason,
    /// `None` when time alone does not end the block.
    pub until: Option<Millis>,
}

fn availability(
    unavailable: bool,
    exceeded: bool,
    retry: Option<Millis>,
    recover: Option<Millis>,
    now: Millis,
) -> Option<Block> {
    if !unavailable && !exceeded {
        return None;
    }
    if let Some(until) = [retry, recover]
        .into_iter()
        .flatten()
        .filter(|t| *t > now)
        .max()
    {
        let reason = if exceeded {
            BlockReason::Cooldown
        } else {
            BlockReason::Other
        };
        return Some(Block {
            reason,
            until: Some(until),
        });
    }
    // A deadline that has passed frees the account; no deadline at all does not.
    (retry.is_none() && recover.is_none()).then_some(Block {
        reason: BlockReason::Other,
        until: None,
    })
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RefreshFailureCode {
    /// The provider will never accept this refresh token again; the owner must sign in.
    ReauthRequired,
    /// The scheduled retry may succeed.
    RefreshFailed,
}

/// The current streak of failed refreshes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefreshFailure {
    pub code: RefreshFailureCode,
    pub http_status: u16,
    pub message: String,
    pub since: Millis,
    pub at: Millis,
    pub attempts: u32,
}

/// What configuration, the credential file and the live model list say about an account.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AccountProfile {
    pub id: String,
    pub auth_index: String,
    pub provider: String,
    /// Higher is used first.
    pub priority: i64,
    pub disabled: bool,
    /// The models the account's own list offers.
    pub models: BTreeSet<String>,
    pub credential: Credential,
}

/// A profile with everything learned from using it.
#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    pub profile: AccountProfile,
    pub status: Status,
    pub status_message: String,
    pub unavailable: bool,
    pub next_retry_after: Option<Millis>,
    pub next_refresh_after: Option<Millis>,
    pub last_error: Option<RuntimeError>,
    pub refresh_failure: Option<RefreshFailure>,
    pub quota: Quota,
    /// By canonical model name.
    pub model_states: BTreeMap<String, ModelState>,
    /// Goes up with every change; a recovery must name the one it observed.
    pub generation: u64,
    pub updated_at: Option<Millis>,
}

impl Account {
    fn new(profile: AccountProfile, now: Millis) -> Account {
        Account {
            profile,
            status: Status::Active,
            status_message: String::new(),
            unavailable: false,
            next_retry_after: None,
            next_refresh_after: None,
            last_error: None,
            refresh_failure: None,
            quota: Quota::default(),
            model_states: BTreeMap::new(),
            generation: 1,
            updated_at: Some(now),
        }
    }

    fn touch(&mut self, now: Millis) {
        self.generation += 1;
        self.updated_at = Some(now);
    }

    /// The provider refused the credential and no refresh is due that could fix it.
    fn is_unauthorized(&self) -> bool {
        self.unavailable
            && self.status == Status::Error
            && self.next_refresh_after.is_none()
            && self.last_error.as_ref().is_some_and(|e| {
                e.http_status == 401 || e.code.eq_ignore_ascii_case("unauthorized")
            })
    }

    /// Why the account cannot serve `model` now (`""` asks about the account as a whole), or
    /// `None` when it can.
    pub fn block(&self, model: &str, now: Millis) -> Option<Block> {
        if self.profile.disabled {
            return Some(Block {
                reason: BlockReason::Disabled,
                until: None,
            });
        }
        if self.is_unauthorized()
            || self
                .profile
                .credential
                .access_token_expires_at()
                .is_some_and(|at| at <= now)
        {
            return Some(Block {
                reason: BlockReason::Other,
                until: None,
            });
        }
        if self.quota.holds_credential(now) {
            return Some(Block {
                reason: BlockReason::Cooldown,
                until: self.quota.next_recover_at,
            });
        }
        let key = canonical_model(model);
        if !key.is_empty() && !self.model_states.is_empty() {
            let s = self.model_states.get(key)?;
            return availability(
                s.unavailable,
                s.quota.exceeded,
                s.next_retry_after,
                s.quota.next_recover_at,
                now,
            );
        }
        // With model states, `quota` only sums them up; it does not block the whole account.
        let summary = key.is_empty()
            && !self.model_states.is_empty()
            && self.quota.reason != CREDENTIAL_QUOTA
            && !self.unavailable;
        availability(
            self.unavailable,
            self.quota.exceeded && !summary,
            self.next_retry_after,
            self.quota.next_recover_at,
            now,
        )
    }

    /// When another round may use the account: `Some(None)` now, `Some(Some(t))` at `t`, and
    /// `None` when waiting will not help.
    fn retry_round_at(&self, model: &str, now: Millis) -> Option<Option<Millis>> {
        let Some(block) = self.block(model, now) else {
            return Some(None);
        };
        let until = block.until?;
        let (error, exceeded) = if self.quota.holds_credential(now) {
            (&self.last_error, true)
        } else {
            match self.model_states.get(canonical_model(model)) {
                Some(s) => (&s.last_error, s.quota.exceeded),
                None => (&self.last_error, self.quota.exceeded),
            }
        };
        let eligible = error
            .as_ref()
            .map_or(exceeded, |e| is_retry_round_status(e.http_status));
        eligible.then_some(Some(until))
    }

    fn summarize_models(&mut self, now: Millis) {
        if self.quota.holds_credential(now) {
            self.unavailable = true;
            return;
        }
        if self.model_states.is_empty() {
            self.unavailable = false;
            self.next_retry_after = None;
            self.quota = Quota::default();
            return;
        }
        let mut all_unavailable = true;
        let mut earliest: Option<Millis> = None;
        let mut summary: Option<(Option<Millis>, u32)> = None;
        for state in self.model_states.values_mut() {
            let mut blocked = false;
            if let (true, Some(at)) = (state.unavailable, state.next_retry_after) {
                if at > now {
                    blocked = true;
                    earliest = Some(earliest.map_or(at, |e| e.min(at)));
                } else {
                    state.unavailable = false;
                    state.next_retry_after = None;
                }
            }
            all_unavailable &= blocked;
            if state.quota.exceeded {
                let (recover, level) = summary.unwrap_or((None, 0));
                let recover = [recover, state.quota.next_recover_at]
                    .into_iter()
                    .flatten()
                    .min();
                summary = Some((recover, level.max(state.quota.backoff_level)));
            }
        }
        self.unavailable = all_unavailable;
        self.next_retry_after = if all_unavailable { earliest } else { None };
        if let Some((recover, backoff_level)) = summary {
            let next_recover_at = recover.max(self.quota.next_recover_at);
            self.quota = Quota {
                exceeded: true,
                reason: QUOTA.into(),
                next_recover_at,
                backoff_level,
            };
        } else if !(self.quota.exceeded && is_after(self.quota.next_recover_at, now)) {
            self.quota = Quota::default();
        }
    }
    fn has_model_error(&self, now: Millis) -> bool {
        self.model_states.values().any(|s| {
            s.last_error.is_some()
                || (s.status == Status::Error
                    && s.unavailable
                    && s.next_retry_after.is_none_or(|at| at > now))
        })
    }

    fn record_success(&mut self, model: &str, now: Millis) {
        // Another request's success does not lift a credential-wide limit.
        if self.quota.reason == CREDENTIAL_QUOTA && is_after(self.quota.next_recover_at, now) {
            return;
        }
        self.model_states
            .entry(model.to_string())
            .or_default()
            .reset(now);
        self.summarize_models(now);
        if !self.has_model_error(now) {
            self.last_error = None;
            self.status_message.clear();
            self.status = Status::Active;
        }
    }

    fn record_failure(
        &mut self,
        model: &str,
        failure: &Failure,
        config: &RuntimeConfig,
        now: Millis,
    ) {
        let error = &failure.error;
        if error.spares_account() {
            return;
        }
        let forced = error.code == CODE_FORCE_COOLDOWN;
        let cooling = forced || !config.disable_cooling;
        let transient = if cooling {
            config.transient_cooldown()
        } else {
            None
        };
        let state = self.model_states.entry(model.to_string()).or_default();
        let previous = state.next_retry_after;
        state.unavailable = true;
        state.status = Status::Error;
        state.updated_at = Some(now);
        state.last_error = Some(error.clone());
        state.status_message = error.message.clone();
        self.last_error = Some(error.clone());
        self.status_message = error.message.clone();
        self.status = Status::Error;

        let mut spread: Option<(Millis, u32)> = None;
        if let Some(cooldown) = error.fixed_cooldown() {
            state.next_retry_after = cooling.then_some(now + cooldown);
        } else if error.is_cloudflare_challenge() {
            let (cooldown, level) = next_backoff(state.quota.backoff_level);
            let next = cooling.then_some(now + cooldown.max(MIN_QUOTA_COOLDOWN));
            let backoff_level = if cooling {
                level
            } else {
                state.quota.backoff_level
            };
            state.next_retry_after = next;
            state.status_message = CLOUDFLARE_CHALLENGE.into();
            self.status_message = CLOUDFLARE_CHALLENGE.into();
            state.quota = Quota {
                exceeded: true,
                reason: CLOUDFLARE_CHALLENGE.into(),
                next_recover_at: next,
                backoff_level,
            };
        } else if error.http_status == 429 {
            let mut next = None;
            let mut backoff_level = state.quota.backoff_level;
            if cooling {
                let (at, level) = match failure.retry_after {
                    Some(wait) => (
                        now.saturating_add(wait.max(MIN_QUOTA_COOLDOWN)),
                        backoff_level,
                    ),
                    None => state.quota.after_failure(now),
                };
                let at = if state.quota.exceeded {
                    at.max(state.quota.next_recover_at.unwrap_or(at))
                } else {
                    at
                };
                next = Some(at);
                backoff_level = level;
                if failure.credential_scope {
                    spread = Some((at, level));
                }
            }
            state.next_retry_after = next;
            state.quota = Quota {
                exceeded: true,
                reason: QUOTA.into(),
                next_recover_at: next,
                backoff_level,
            };
        } else {
            let hint = failure
                .retry_after
                .filter(|w| *w > 0 && is_transient_status(error.http_status));
            state.next_retry_after = transient.map(|t| now.saturating_add(hint.unwrap_or(t)));
            state.unavailable = state.next_retry_after.is_some();
        }

        if !cooling && state.next_retry_after.is_none() && state.quota.next_recover_at.is_none() {
            state.unavailable = false;
            state.quota.exceeded = false;
        }
        if forced && state.next_retry_after.is_none() {
            state.next_retry_after = Some(now + DEFAULT_TRANSIENT_COOLDOWN);
            state.unavailable = true;
        }
        // A later failure extends a running cooldown and never shortens it.
        if state.next_retry_after.is_some() && is_after(previous, now) {
            state.next_retry_after = state.next_retry_after.max(previous);
        }
        if let Some((next, level)) = spread {
            self.block_credential(model, next, level);
        }
        self.summarize_models(now);
    }

    /// A limit on the whole credential, laid over every other model's state.
    fn block_credential(&mut self, source: &str, next: Millis, backoff_level: u32) {
        for (model, state) in &mut self.model_states {
            if model == source {
                continue;
            }
            state.unavailable = true;
            state.status = Status::Error;
            let recover = if state.quota.exceeded {
                state.quota.next_recover_at.max(Some(next))
            } else {
                Some(next)
            };
            state.next_retry_after = state.next_retry_after.max(recover);
            state.quota = Quota {
                exceeded: true,
                reason: CREDENTIAL_QUOTA.into(),
                next_recover_at: recover,
                backoff_level,
            };
        }
        let recover = self.quota.next_recover_at.max(Some(next));
        self.unavailable = true;
        self.next_retry_after = recover;
        self.quota.exceeded = true;
        self.quota.reason = CREDENTIAL_QUOTA.into();
        self.quota.next_recover_at = recover;
    }

    /// The credential's own quota block. With model states, a `quota` reason only sums them up.
    fn is_quota_failure(&self) -> bool {
        if self.quota.reason == CREDENTIAL_QUOTA {
            return self.quota.exceeded;
        }
        self.model_states.is_empty() && self.quota.is_quota_failure(self.last_error.as_ref())
    }

    fn quota_blocks(&self, model: &str, now: Millis) -> bool {
        if self.quota.holds_credential(now) {
            return true;
        }
        if self.model_states.is_empty() {
            return self.is_quota_failure();
        }
        self.model_states
            .get(canonical_model(model))
            .is_some_and(ModelState::is_quota_failure)
    }

    /// The routing view the pool service reads: the same test selection applies.
    pub fn routing_observation(&self, now: Millis) -> RoutingObservation {
        let state = |blocked: bool| match (self.profile.disabled, blocked) {
            (true, _) => RoutingStatus::Disabled,
            (false, true) => RoutingStatus::Blocked,
            (false, false) => RoutingStatus::Ready,
        };
        let view = |model: &str| {
            let block = self.block(model, now);
            let status = state(block.is_some());
            RoutingEligibility {
                status,
                next_retry_after: block.and_then(|b| b.until),
                quota: status == RoutingStatus::Blocked && self.quota_blocks(model, now),
            }
        };
        RoutingObservation {
            generation: self.generation.to_string(),
            checked_at: Some(now),
            status: state(self.block("", now).is_some()),
            models: self
                .profile
                .models
                .iter()
                .map(|m| (m.clone(), view(m)))
                .collect(),
            unlisted: self
                .model_states
                .keys()
                .filter(|m| !self.profile.models.contains(*m))
                .map(|m| (m.clone(), view(m)))
                .filter(|(_, e)| e.status == RoutingStatus::Blocked)
                .collect(),
            quota_blocked: self.is_quota_failure()
                || self.model_states.values().any(ModelState::is_quota_failure),
        }
    }

    fn clear_cooldowns(&mut self, now: Millis) {
        for state in self.model_states.values_mut() {
            state.unavailable = false;
            state.next_retry_after = None;
            state.quota = Quota::default();
            state.updated_at = Some(now);
        }
        self.unavailable = false;
        self.next_retry_after = None;
        self.quota = Quota::default();
    }

    /// A new credential lifts the blocks the old one's 401s set, and no others.
    fn clear_unauthorized(&mut self, now: Millis) {
        if self.is_unauthorized()
            || self
                .last_error
                .as_ref()
                .is_some_and(RuntimeError::is_unauthorized)
        {
            self.unavailable = false;
            self.last_error = None;
            self.status_message.clear();
            self.status = Status::Active;
        }
        for state in self.model_states.values_mut() {
            if state
                .last_error
                .as_ref()
                .is_some_and(RuntimeError::is_unauthorized)
                || state.status_message.to_lowercase().contains("unauthorized")
            {
                state.reset(now);
            }
        }
        if !self.model_states.is_empty() || self.quota.holds_credential(now) {
            self.summarize_models(now);
        }
    }
}

/// The model without a thinking suffix: `claude-opus-5(high)` is `claude-opus-5`.
pub fn canonical_model(model: &str) -> &str {
    let model = model.trim();
    match model.strip_suffix(')').and_then(|_| model.rfind('(')) {
        Some(open) if !model[..open].trim().is_empty() => model[..open].trim(),
        _ => model,
    }
}

// --- The management API's documents ---

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RoutingStatus {
    Ready,
    Blocked,
    Disabled,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct RoutingEligibility {
    pub status: RoutingStatus,
    #[serde(default, with = "go_time")]
    pub next_retry_after: Option<Millis>,
    /// The block is a quota cooldown a recovery may clear.
    #[serde(default)]
    pub quota: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct RoutingObservation {
    pub generation: String,
    #[serde(with = "go_time")]
    pub checked_at: Option<Millis>,
    pub status: RoutingStatus,
    pub models: BTreeMap<String, RoutingEligibility>,
    /// Blocked models the account does not list: tool routes, or models that left its list.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unlisted: BTreeMap<String, RoutingEligibility>,
    pub quota_blocked: bool,
}

/// The body of `recover-quota`.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct RecoverQuotaRequest {
    #[serde(default)]
    pub auth_index: String,
    #[serde(default)]
    pub generation: String,
    /// When the usage read that showed the quota had recovered was started.
    #[serde(default, with = "go_time")]
    pub observed_after: Option<Millis>,
    /// Models whose own limit is still spent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keep_models: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct RecoverQuotaResponse {
    pub changed: bool,
    pub routing: RoutingObservation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryError {
    Invalid,
    NotFound,
    /// The account changed since it was observed, or the observation is too old.
    Conflict,
}

impl RecoveryError {
    pub fn http_status(self) -> u16 {
        match self {
            RecoveryError::Invalid => 400,
            RecoveryError::NotFound => 404,
            RecoveryError::Conflict => 409,
        }
    }
}

/// One running cooldown, as the proxy's `.cds` files hold it.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct CooldownRecord {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    pub auth_id: String,
    /// Empty for the account itself.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    #[serde(with = "go_time")]
    pub next_retry_after: Option<Millis>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default)]
    pub quota: Quota,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<RuntimeError>,
    #[serde(default, with = "go_time")]
    pub updated_at: Option<Millis>,
}

// --- Session affinity ---

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionKind {
    #[default]
    Main,
    /// Starts on its parent's account, then has its own binding.
    Fork,
    /// Never follows its parent.
    Subagent,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionIdentity {
    pub id: String,
    /// The parent, or an earlier name of the same session.
    pub parent: Option<String>,
    pub kind: SessionKind,
}

impl SessionIdentity {
    /// The cache keys: the session's own and, unless a subagent, the parent's. The proxy
    /// dispatches every route as `mixed`, whatever providers it names.
    fn keys(&self, model: &str) -> (String, Option<String>) {
        let key = |id: &str| format!("mixed::{id}::{}", canonical_model(model));
        let parent = self
            .parent
            .as_deref()
            .filter(|p| !p.is_empty() && *p != self.id && self.kind != SessionKind::Subagent);
        (key(&self.id), parent.map(key))
    }
}

struct BindingGroup {
    account: String,
    expires_at: Millis,
    names: Vec<String>,
}

/// Session to account bindings with an idle lifetime. The names of one session form a group
/// that is refreshed and moved together.
struct SessionCache {
    ttl: Millis,
    max_names: usize,
    next_group: u64,
    /// Ids only go up and a refresh takes a new one, so the first group is the least recent.
    groups: BTreeMap<u64, BindingGroup>,
    by_name: HashMap<String, u64>,
}

const MAX_STABLE_NAMES: usize = 64;

impl SessionCache {
    fn new(ttl: Millis, max_names: usize) -> SessionCache {
        SessionCache {
            ttl,
            max_names,
            next_group: 0,
            groups: BTreeMap::new(),
            by_name: HashMap::new(),
        }
    }

    fn remove(&mut self, group: u64) -> Option<BindingGroup> {
        let removed = self.groups.remove(&group)?;
        for name in &removed.names {
            self.by_name.remove(name);
        }
        Some(removed)
    }

    fn insert(&mut self, account: &str, expires_at: Millis, names: Vec<String>) {
        if names.is_empty() {
            return;
        }
        let id = self.next_group;
        self.next_group += 1;
        for name in &names {
            self.by_name.insert(name.clone(), id);
        }
        self.groups.insert(
            id,
            BindingGroup {
                account: account.into(),
                expires_at,
                names,
            },
        );
        while self.by_name.len() > self.max_names {
            let Some(oldest) = self.groups.keys().next().copied() else {
                break;
            };
            self.remove(oldest);
        }
    }

    fn get(&mut self, name: &str, now: Millis) -> Option<String> {
        let id = *self.by_name.get(name)?;
        let group = self.groups.get(&id)?;
        if now < group.expires_at {
            return Some(group.account.clone());
        }
        self.remove(id);
        None
    }

    fn bind(&mut self, account: &str, wanted: &[&str], now: Millis) {
        let mut merged: Vec<String> = wanted.iter().map(|n| n.to_string()).collect();
        for name in wanted {
            if let Some(old) = self
                .by_name
                .get(*name)
                .copied()
                .and_then(|id| self.remove(id))
            {
                if now < old.expires_at {
                    merged.extend(old.names);
                }
            }
        }
        let mut names: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        let (mut stable, mut prompt_key) = (0, false);
        for name in merged {
            if !seen.insert(name.clone()) {
                continue;
            }
            // A session keeps one prompt cache key; clients change theirs freely.
            if name
                .split_once("::")
                .is_some_and(|(_, rest)| rest.starts_with("pck:"))
            {
                if std::mem::replace(&mut prompt_key, true) {
                    continue;
                }
            } else if stable == MAX_STABLE_NAMES {
                continue;
            } else {
                stable += 1;
            }
            names.push(name);
        }
        self.insert(account, now + self.ttl, names);
    }

    fn touch(&mut self, name: &str, account: &str, now: Millis) {
        if self.get(name, now).as_deref() == Some(account) {
            self.bind(account, &[name], now);
        }
    }

    /// Release one name if it is still bound to `account`; the session's other names stay.
    fn release(&mut self, name: &str, account: &str) {
        let Some(id) = self.by_name.get(name).copied() else {
            return;
        };
        if self.groups.get(&id).is_none_or(|g| g.account != account) {
            return;
        }
        if let Some(mut group) = self.remove(id) {
            group.names.retain(|n| n != name);
            self.insert(account, group.expires_at, group.names);
        }
    }

    fn drop_groups(&mut self, gone: impl Fn(&BindingGroup) -> bool) {
        let ids: Vec<u64> = self
            .groups
            .iter()
            .filter(|(_, g)| gone(g))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.remove(id);
        }
    }
}
// --- Outage holds ---

/// How long a request may be held open while no account can serve its model because of a
/// transient failure, so a client with a short retry budget does not lose its turn.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HoldConfig {
    pub enabled: bool,
    /// The budget of one client turn; 0 for the default of ten minutes.
    pub max_wait: Millis,
    /// The least time between one request's probes; 0 for the default of five seconds.
    pub probe_interval: Millis,
    /// Budgets by `User-Agent` prefix, for clients that give up sooner. The longest match wins.
    pub client_max_wait: BTreeMap<String, Millis>,
}

impl HoldConfig {
    fn budget(&self, user_agent: &str) -> Millis {
        let agent = user_agent.trim().to_lowercase();
        self.client_max_wait
            .iter()
            .map(|(prefix, wait)| (prefix.trim().to_lowercase(), *wait))
            .filter(|(prefix, wait)| {
                !prefix.is_empty() && *wait > 0 && agent.starts_with(prefix.as_str())
            })
            .max_by_key(|(prefix, _)| prefix.len())
            .map_or(
                if self.max_wait > 0 {
                    self.max_wait
                } else {
                    10 * MINUTE
                },
                |(_, wait)| wait,
            )
    }

    fn interval(&self) -> Millis {
        if self.probe_interval > 0 {
            self.probe_interval
        } else {
            5 * SECOND
        }
    }
}

/// The longest single sleep, so a manual recovery is noticed before a long cooldown ends.
const HOLD_RECHECK: Millis = 30 * SECOND;
/// How long a turn whose budget is spent fails fast, so its client's retries start no new hold.
const HOLD_EXPIRED_GRACE: Millis = 90 * SECOND;
/// How recent another request's success must be for the model to count as healthy.
const HOLD_HEALTHY_WINDOW: Millis = 30 * SECOND;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct HoldStatus {
    pub enabled: bool,
    /// Requests waiting now.
    pub active: usize,
    /// Client turns with a running or recently spent budget.
    pub turns: usize,
}

/// Why a round ended without an answer.
#[derive(Clone, Debug, PartialEq)]
pub enum RoundFailure {
    /// The last upstream attempt failed.
    Upstream(Failure),
    /// No account could be picked.
    NoAccount(SelectError),
}

impl RoundFailure {
    /// 0 when there is none.
    pub fn status(&self) -> u16 {
        match self {
            RoundFailure::Upstream(f) => f.error.http_status,
            RoundFailure::NoAccount(e) => e.http_status().unwrap_or(0),
        }
    }

    fn is_request_fault(&self) -> bool {
        matches!(self, RoundFailure::Upstream(f) if f.error.code == CODE_REQUEST_SCOPED)
    }

    /// A 429 qualifies: it cools one account, and a hold ends at once when none can recover
    /// inside the budget, so a spent quota still fails fast.
    fn can_be_held(&self) -> bool {
        match (self, self.status()) {
            _ if self.is_request_fault() => false,
            (RoundFailure::NoAccount(SelectError::NotFound), _) => false,
            (_, 0) => true,
            (_, status) => status == 429 || is_transient_status(status),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldOutcome {
    /// The failure is not one to wait out.
    Ineligible,
    /// The model works for others, so the request is the problem.
    Poison,
    Expired,
    /// No account can recover inside the budget.
    NoRecovery,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldStep {
    /// Run another round now, then report it with `hold_probe_failed` or `finish_hold`.
    Probe,
    /// Wait this long, then ask again.
    Sleep(Millis),
    /// Return the upstream error.
    End(HoldOutcome),
}

/// One held request.
#[derive(Debug)]
#[must_use = "a hold must be ended with finish_hold"]
pub struct Hold {
    turn: Option<String>,
    query: RouteQuery,
    interval: Millis,
    deadline: Millis,
    last_failure: Millis,
    probe_start: Millis,
    probes: u32,
    has_token: bool,
}

impl Hold {
    pub fn probes(&self) -> u32 {
        self.probes
    }

    pub fn deadline(&self) -> Millis {
        self.deadline
    }
}

struct Turn {
    deadline: Millis,
    expired_until: Option<Millis>,
}

#[derive(Default)]
struct Holds {
    turns: HashMap<String, Turn>,
    probing: HashSet<String>,
    last_success: HashMap<String, Millis>,
    active: usize,
}

impl Holds {
    fn sweep(&mut self, now: Millis) {
        self.turns
            .retain(|_, t| now <= t.expired_until.unwrap_or(t.deadline + HOLD_EXPIRED_GRACE));
    }

    fn expire(&mut self, turn: Option<&String>, now: Millis) {
        if let Some(key) = turn {
            self.turns
                .entry(key.clone())
                .or_insert(Turn {
                    deadline: now,
                    expired_until: None,
                })
                .expired_until = Some(now + HOLD_EXPIRED_GRACE);
        }
    }

    /// A request started on the model inside the window that ends at `before`.
    fn healthy(&self, model: &str, before: Millis) -> bool {
        self.last_success
            .get(model)
            .is_some_and(|at| *at > before - HOLD_HEALTHY_WINDOW && *at <= before)
    }

    fn release(&mut self, hold: &mut Hold) {
        if std::mem::take(&mut hold.has_token) {
            self.probing.remove(canonical_model(&hold.query.model));
        }
    }
}

/// The client turn a hold's budget belongs to: Codex's turn id (`X-Codex-Turn-Metadata`), else
/// the session. Without either, each request has its own budget.
pub fn hold_turn_key(
    codex_turn_metadata: Option<&str>,
    session_id: Option<&str>,
) -> Option<String> {
    let turn = codex_turn_metadata
        .and_then(|m| serde_json::from_str::<Value>(m).ok())
        .and_then(|m| {
            let id = m.get("turn_id")?.as_str()?.trim();
            (!id.is_empty()).then(|| format!("turn:{id}"))
        });
    turn.or_else(|| {
        session_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("session:{s}"))
    })
}

// --- The runtime ---

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeConfig {
    /// `transient-error-cooldown-seconds`: 0 for the default of a minute, negative for none.
    pub transient_cooldown_seconds: i64,
    pub disable_cooling: bool,
    /// Further rounds over the accounts after the first.
    pub request_retry: u32,
    /// The longest wait before such a round.
    pub max_retry_interval: Millis,
    pub session_ttl: Millis,
    /// Session names kept before the least recently used are dropped.
    pub max_session_names: usize,
    pub hold: HoldConfig,
}

impl Default for RuntimeConfig {
    fn default() -> RuntimeConfig {
        RuntimeConfig {
            transient_cooldown_seconds: 0,
            disable_cooling: false,
            request_retry: 0,
            max_retry_interval: 0,
            session_ttl: HOUR,
            max_session_names: 65_536,
            hold: HoldConfig::default(),
        }
    }
}

impl RuntimeConfig {
    fn transient_cooldown(&self) -> Option<Millis> {
        match self.transient_cooldown_seconds {
            ..=-1 => None,
            0 => Some(DEFAULT_TRANSIENT_COOLDOWN),
            s => Some(s.saturating_mul(SECOND)),
        }
    }
}

/// What a request needs from an account.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RouteQuery {
    pub providers: Vec<String>,
    pub model: String,
    /// `model` names a provider tool (an image model), which is on no account's list: any
    /// signed-in account of the provider may take it, an API key may not.
    pub tool_route: bool,
    /// Only this account will do.
    pub pinned: Option<String>,
    pub session: Option<SessionIdentity>,
}

impl RouteQuery {
    fn admits(&self, profile: &AccountProfile) -> bool {
        let model = canonical_model(&self.model);
        !profile.disabled
            && self.pinned.as_ref().is_none_or(|id| *id == profile.id)
            && self
                .providers
                .iter()
                .any(|p| p.trim().eq_ignore_ascii_case(profile.provider.trim()))
            && if self.tool_route {
                profile.credential.kind() != CredentialKind::ApiKey
            } else {
                model.is_empty() || profile.models.contains(model)
            }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindingUse {
    NoSession,
    /// The session's own binding.
    Bound,
    /// The parent's, or an earlier name's.
    FromParent,
    /// The bound account cannot serve; the session moved.
    Moved,
    New,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selection {
    pub account_id: String,
    pub binding: BindingUse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectError {
    /// No account offers the model, or all that do were tried.
    NotFound,
    /// Every account is at a quota limit; the first is back after this long.
    Cooldown {
        reset_in: Millis,
    },
    Unavailable,
    /// Every account must sign in again.
    Unauthorized,
}

impl SelectError {
    pub fn code(self) -> &'static str {
        match self {
            SelectError::NotFound => "auth_not_found",
            SelectError::Cooldown { .. } => "model_cooldown",
            SelectError::Unavailable | SelectError::Unauthorized => "auth_unavailable",
        }
    }

    /// The status Go attaches to the error, where it attaches one.
    pub fn http_status(self) -> Option<u16> {
        match self {
            SelectError::Cooldown { .. } => Some(429),
            SelectError::Unauthorized => Some(503),
            SelectError::NotFound | SelectError::Unavailable => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Failure {
    pub error: RuntimeError,
    /// What the provider asked for.
    pub retry_after: Option<Millis>,
    /// The limit covers the credential, not just the model.
    pub credential_scope: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultError {
    UnknownAccount,
    MissingModel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshError {
    UnknownAccount,
    /// The credential was replaced while the refresh ran; its result no longer applies.
    Stale,
}

/// The account has no token to put in place of `$TOKEN$`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TokenNotFound;

pub struct AccountRuntime {
    config: RuntimeConfig,
    accounts: BTreeMap<String, Account>,
    sessions: SessionCache,
    holds: Holds,
}
impl AccountRuntime {
    pub fn new(config: RuntimeConfig) -> AccountRuntime {
        let sessions = SessionCache::new(config.session_ttl, config.max_session_names);
        AccountRuntime {
            config,
            accounts: BTreeMap::new(),
            sessions,
            holds: Holds::default(),
        }
    }

    pub fn account(&self, id: &str) -> Option<&Account> {
        self.accounts.get(id)
    }

    pub fn accounts(&self) -> impl Iterator<Item = &Account> {
        self.accounts.values()
    }

    /// Add an account, or take a changed file, priority or model list. What was learned from
    /// use is kept; a new login clears what only the old one's refusal had set.
    pub fn upsert(&mut self, profile: AccountProfile, now: Millis) {
        let Some(account) = self.accounts.get_mut(&profile.id) else {
            self.accounts
                .insert(profile.id.clone(), Account::new(profile, now));
            return;
        };
        let new_login = account.profile.credential.differs_from(&profile.credential);
        account.profile = profile;
        if new_login {
            account.refresh_failure = None;
            account.next_refresh_after = None;
            account.clear_unauthorized(now);
        }
        if self.config.disable_cooling || account.profile.disabled {
            account.clear_cooldowns(now);
        }
        account.touch(now);
    }

    pub fn remove(&mut self, id: &str) {
        self.accounts.remove(id);
        self.sessions.drop_groups(|g| g.account == id);
    }

    /// Replace `$TOKEN$` in the headers of a management `api-call`. An unknown account leaves
    /// them as they are, as the proxy does.
    pub fn substitute_token(
        &self,
        auth_index: &str,
        headers: &mut BTreeMap<String, String>,
    ) -> Result<(), TokenNotFound> {
        let index = auth_index.trim();
        let Some(account) = self
            .accounts
            .values()
            .find(|a| !index.is_empty() && a.profile.auth_index == index)
        else {
            return Ok(());
        };
        for value in headers
            .values_mut()
            .filter(|v| v.contains(TOKEN_PLACEHOLDER))
        {
            let token = account.profile.credential.token().ok_or(TokenNotFound)?;
            *value = value.replace(TOKEN_PLACEHOLDER, token);
        }
        Ok(())
    }

    /// Pick an account, skipping those in `tried`. A session stays with its account while that
    /// one can serve, even when a higher priority recovers; otherwise the first account by id
    /// of the highest priority is filled.
    pub fn select(
        &mut self,
        query: &RouteQuery,
        tried: &BTreeSet<String>,
        now: Millis,
    ) -> Result<Selection, SelectError> {
        let (available, first) = self.available(query, tried, now)?;
        let Some(session) = query.session.as_ref().filter(|s| !s.id.is_empty()) else {
            return Ok(Selection {
                account_id: first,
                binding: BindingUse::NoSession,
            });
        };
        let (key, parent) = session.keys(&query.model);
        let own = self.sessions.get(&key, now);
        let (account_id, binding) = if let Some(bound) = own {
            if available.contains(&bound) {
                (bound, BindingUse::Bound)
            } else {
                (first, BindingUse::Moved)
            }
        } else {
            match parent
                .as_ref()
                .and_then(|p| self.sessions.get(p, now))
                .filter(|b| available.contains(b))
            {
                Some(bound) => (bound, BindingUse::FromParent),
                None => (first, BindingUse::New),
            }
        };
        match parent
            .as_deref()
            .filter(|_| session.kind == SessionKind::Main)
        {
            Some(parent) => self.sessions.bind(&account_id, &[&key, parent], now),
            None => self.sessions.bind(&account_id, &[&key], now),
        }
        Ok(Selection {
            account_id,
            binding,
        })
    }

    /// The accounts a session may stay on, and the one to use without a binding.
    ///
    /// A refill route is a preference among accounts that can serve, never permission to use
    /// one: its own family goes there first, other work goes there last.
    fn available(
        &self,
        query: &RouteQuery,
        tried: &BTreeSet<String>,
        now: Millis,
    ) -> Result<(BTreeSet<String>, String), SelectError> {
        let candidates: Vec<&Account> = self
            .accounts
            .values()
            .filter(|a| query.admits(&a.profile) && !tried.contains(&a.profile.id))
            .collect();
        if candidates.is_empty() {
            return Err(SelectError::NotFound);
        }
        let claude_only = candidates.iter().all(|a| a.profile.provider == "claude");
        let model = canonical_model(&query.model).to_lowercase();
        let mut ready: Vec<(i8, &Account)> = Vec::new();
        let (mut cooling, mut unauthorized) = (0, 0);
        let mut earliest: Option<Millis> = None;
        for account in &candidates {
            match account.block(&query.model, now) {
                None => {
                    let route = account
                        .profile
                        .credential
                        .refill_route(now)
                        .filter(|_| claude_only && !model.is_empty());
                    ready.push((route.map_or(0, |r| refill_tier(r, &model)), account));
                }
                Some(Block {
                    reason: BlockReason::Cooldown,
                    until,
                }) => {
                    cooling += 1;
                    earliest = [earliest, until].into_iter().flatten().min();
                }
                Some(_) => unauthorized += usize::from(account.is_unauthorized()),
            }
        }
        let Some(tier) = ready.iter().map(|(tier, _)| *tier).max() else {
            return Err(match earliest {
                Some(at) if cooling == candidates.len() => {
                    SelectError::Cooldown { reset_in: at - now }
                }
                _ if unauthorized == candidates.len() => SelectError::Unauthorized,
                _ => SelectError::Unavailable,
            });
        };
        ready.retain(|(t, _)| *t == tier);
        // Other work on reserved accounts starts at the far end, away from the one being drained.
        let rank = |a: &Account| {
            if tier < 0 {
                !a.profile.priority
            } else {
                a.profile.priority
            }
        };
        let best = ready.iter().map(|(_, a)| rank(a)).max().unwrap_or_default();
        let id = |a: &Account| a.profile.id.clone();
        let first = ready
            .iter()
            .find(|(_, a)| rank(a) == best)
            .map(|(_, a)| id(a))
            .ok_or(SelectError::Unavailable)?;
        let stay = ready
            .iter()
            .filter(|(_, a)| tier == 0 || rank(a) == best)
            .map(|(_, a)| id(a))
            .collect();
        Ok((stay, first))
    }

    /// Record how an attempt on an account ended, and keep or release the session's binding.
    pub fn record_result(
        &mut self,
        account_id: &str,
        query: &RouteQuery,
        result: Result<(), &Failure>,
        now: Millis,
    ) -> Result<(), ResultError> {
        let account = self
            .accounts
            .get_mut(account_id)
            .ok_or(ResultError::UnknownAccount)?;
        let model = canonical_model(&query.model);
        if model.is_empty() {
            return Err(ResultError::MissingModel);
        }
        match result {
            Ok(()) => account.record_success(model, now),
            Err(failure) => account.record_failure(model, failure, &self.config, now),
        }
        account.touch(now);

        let Some(session) = query.session.as_ref().filter(|s| !s.id.is_empty()) else {
            return Ok(());
        };
        if result.is_err_and(|f| f.error.spares_account()) {
            return Ok(());
        }
        let (key, parent) = session.keys(model);
        for name in std::iter::once(key).chain(parent) {
            match result {
                Ok(()) => self.sessions.touch(&name, account_id, now),
                Err(_) => self.sessions.release(&name, account_id),
            }
        }
        Ok(())
    }

    /// Record a refresh that started from `base`.
    pub fn record_refresh(
        &mut self,
        account_id: &str,
        base: &Credential,
        result: Result<Credential, RuntimeError>,
        now: Millis,
    ) -> Result<(), RefreshError> {
        let account = self
            .accounts
            .get_mut(account_id)
            .ok_or(RefreshError::UnknownAccount)?;
        if account.profile.credential.differs_from(base) {
            return Err(RefreshError::Stale);
        }
        match result {
            Ok(credential) => {
                account.profile.credential = credential;
                account.refresh_failure = None;
                account.next_refresh_after = None;
                account.last_error = None;
                account.status_message.clear();
                account.status = Status::Active;
                account.unavailable = false;
                account.clear_unauthorized(now);
            }
            Err(error) => {
                account.refresh_failure = Some(refresh_failure(
                    account.refresh_failure.as_ref(),
                    &error,
                    now,
                ));
                let retry = now + REFRESH_FAILURE_BACKOFF;
                let refused = error.is_unauthorized();
                if account.profile.credential.has_valid_access_token(now) {
                    // The token still works; the account keeps serving until it runs out.
                    let expiry = account.profile.credential.access_token_expires_at();
                    account.next_refresh_after = Some(expiry.map_or(retry, |at| at.min(retry)));
                } else {
                    account.unavailable = true;
                    account.status = Status::Error;
                    account.next_refresh_after = (!refused).then_some(retry);
                    account.status_message = if refused {
                        "unauthorized"
                    } else {
                        "token expired"
                    }
                    .into();
                }
                account.last_error = Some(if refused {
                    RuntimeError {
                        code: "unauthorized".into(),
                        http_status: 401,
                        retryable: false,
                        ..error
                    }
                } else {
                    error
                });
            }
        }
        account.touch(now);
        Ok(())
    }

    /// Clear the quota blocks a fresh usage read has shown to be over, and nothing else.
    pub fn recover_quota(
        &mut self,
        request: &RecoverQuotaRequest,
        now: Millis,
    ) -> Result<RecoverQuotaResponse, RecoveryError> {
        let index = request.auth_index.trim();
        let (Ok(generation), Some(cutoff), false) = (
            request.generation.parse::<u64>(),
            request.observed_after,
            index.is_empty(),
        ) else {
            return Err(RecoveryError::Invalid);
        };
        let account = self
            .accounts
            .values_mut()
            .find(|a| a.profile.auth_index == index)
            .ok_or(RecoveryError::NotFound)?;
        if cutoff > now
            || now - cutoff > RECOVERY_OBSERVATION_MAX_AGE
            || account.generation != generation
            || account.profile.disabled
        {
            return Err(RecoveryError::Conflict);
        }
        let kept: HashSet<&str> = request
            .keep_models
            .iter()
            .map(|m| canonical_model(m))
            .collect();
        let observed = |at: Option<Millis>| at.is_some_and(|at| at < cutoff);
        // A failure of the credential itself outlives an old model quota. Under a
        // credential-wide quota the credential is only blocked by that, and a last error other
        // than 429 is some model's.
        let own_failure = account
            .last_error
            .as_ref()
            .is_some_and(|e| e.http_status != 429)
            && account.quota.reason != CREDENTIAL_QUOTA;
        let before = (
            account.unavailable,
            account.next_retry_after,
            account.status,
        );
        let mut changed = false;
        for (model, state) in &mut account.model_states {
            if kept.contains(model.as_str())
                || !state.is_quota_failure()
                || !observed(state.updated_at)
            {
                continue;
            }
            match state.own_cooldown_under(now) {
                Some(until) => {
                    state.quota = Quota::default();
                    state.next_retry_after = Some(until);
                }
                None => state.reset(now),
            }
            changed = true;
        }
        if account.is_quota_failure() && observed(account.updated_at) {
            account.quota = Quota::default();
            account.next_retry_after = None;
            account.unavailable = false;
            account.last_error = None;
            account.status_message.clear();
            changed = true;
        }
        if changed {
            account.summarize_models(now);
            if own_failure {
                (
                    account.unavailable,
                    account.next_retry_after,
                    account.status,
                ) = before;
            }
            if !account.unavailable && account.last_error.is_none() && !account.has_model_error(now)
            {
                account.status = Status::Active;
            }
            account.touch(now);
        }
        Ok(RecoverQuotaResponse {
            changed,
            routing: account.routing_observation(now),
        })
    }

    /// Every running cooldown, by provider, account and model.
    pub fn cooldown_records(&self, now: Millis) -> Vec<CooldownRecord> {
        let mut records = Vec::new();
        if self.config.disable_cooling {
            return records;
        }
        for a in self.accounts.values().filter(|a| !a.profile.disabled) {
            let mut add = |model: &str,
                           unavailable: bool,
                           next: Option<Millis>,
                           message: &str,
                           quota: &Quota,
                           error: &Option<RuntimeError>,
                           updated_at: Option<Millis>| {
                if !unavailable || !is_after(next, now) {
                    return;
                }
                let told = error
                    .as_ref()
                    .map_or(["", ""], |e| [e.code.as_str(), e.message.as_str()]);
                let reason = [quota.reason.as_str(), message, told[0], told[1]]
                    .into_iter()
                    .map(str::trim)
                    .find(|s| !s.is_empty());
                records.push(CooldownRecord {
                    provider: a.profile.provider.trim().into(),
                    auth_id: a.profile.id.clone(),
                    model: model.into(),
                    status: "cooling".into(),
                    next_retry_after: next,
                    reason: reason.unwrap_or_default().into(),
                    quota: quota.clone(),
                    last_error: error.clone(),
                    updated_at,
                });
            };
            add(
                "",
                a.unavailable,
                a.next_retry_after,
                &a.status_message,
                &a.quota,
                &a.last_error,
                a.updated_at,
            );
            for (model, s) in &a.model_states {
                add(
                    model,
                    s.unavailable,
                    s.next_retry_after,
                    &s.status_message,
                    &s.quota,
                    &s.last_error,
                    s.updated_at,
                );
            }
        }
        records.sort_by(|x, y| {
            (&x.provider, &x.auth_id, &x.model).cmp(&(&y.provider, &y.auth_id, &y.model))
        });
        records
    }

    /// Put back the cooldowns still running. Call once, after the accounts are added and before
    /// the first request: a record replaces the state it names.
    pub fn restore_cooldowns(&mut self, records: &[CooldownRecord], now: Millis) {
        if self.config.disable_cooling {
            return;
        }
        // Models first: an account's own record must survive their summary.
        let (own, models): (Vec<_>, Vec<_>) = records
            .iter()
            .partition(|r| canonical_model(&r.model).is_empty());
        for r in models.into_iter().chain(own) {
            let Some(account) = self
                .accounts
                .get_mut(r.auth_id.trim())
                .filter(|a| !a.profile.disabled)
            else {
                continue;
            };
            if !is_after(r.next_retry_after, now) {
                continue;
            }
            let updated_at = r.updated_at.or(Some(now));
            let mut quota = r.quota.clone();
            if quota.exceeded && quota.next_recover_at.is_none() {
                quota.next_recover_at = r.next_retry_after;
            }
            let model = canonical_model(&r.model);
            if model.is_empty() {
                account.unavailable = true;
                account.status = Status::Error;
                account.next_retry_after = r.next_retry_after;
                account.quota = quota;
                account.status_message = r.reason.clone();
                account.last_error = r.last_error.clone();
            } else {
                let state = ModelState {
                    status: Status::Error,
                    status_message: r.reason.clone(),
                    unavailable: true,
                    next_retry_after: r.next_retry_after,
                    last_error: r.last_error.clone(),
                    quota,
                    updated_at,
                };
                account.model_states.insert(model.to_string(), state);
                account.summarize_models(now);
            }
            account.generation += 1;
            account.updated_at = updated_at;
        }
    }
    /// How long until an account can take the query, 0 for now, `None` when waiting is no use.
    /// `limited` holds the accounts a round that ended in a 429 has just used.
    fn closest_recovery(
        &self,
        query: &RouteQuery,
        limited: &BTreeSet<String>,
        now: Millis,
    ) -> Option<Millis> {
        self.accounts
            .values()
            .filter(|a| query.admits(&a.profile))
            .filter_map(|a| {
                let wait = a
                    .retry_round_at(&query.model, now)?
                    .map_or(0, |at| at - now);
                let just_limited = limited.contains(&a.profile.id) && !self.config.disable_cooling;
                Some(if just_limited {
                    wait.max(MIN_QUOTA_COOLDOWN)
                } else {
                    wait
                })
            })
            .min()
    }

    /// How long until an account can take the query, if all are blocked and at least one by its
    /// quota.
    pub fn spent(&self, query: &RouteQuery, now: Millis) -> Option<Millis> {
        let offering = self.accounts.values().filter(|a| query.admits(&a.profile));
        let blocks: Option<Vec<Block>> = offering.map(|a| a.block(&query.model, now)).collect();
        let blocks = blocks?;
        let by_quota = |block: &Block| block.reason == BlockReason::Cooldown;
        let back = blocks.iter().filter_map(|block| block.until).min()?;
        blocks.iter().any(by_quota).then_some(back - now)
    }

    /// Whether to run another round after number `attempt` (from 0) failed, and how long to
    /// wait first.
    pub fn retry_wait(
        &self,
        query: &RouteQuery,
        failure: &RoundFailure,
        attempt: u32,
        attempted: &BTreeSet<String>,
        now: Millis,
    ) -> Option<Millis> {
        let status = failure.status();
        let no_account =
            matches!(failure, RoundFailure::NoAccount(e) if *e != SelectError::NotFound);
        if failure.is_request_fault()
            || !(is_retry_round_status(status) || no_account)
            || attempt >= self.config.request_retry
        {
            return None;
        }
        let nobody = BTreeSet::new();
        let wait =
            self.closest_recovery(query, if status == 429 { attempted } else { &nobody }, now)?;
        (wait == 0 || wait <= self.config.max_retry_interval).then_some(wait)
    }

    pub fn hold_status(&mut self, now: Millis) -> HoldStatus {
        self.holds.sweep(now);
        HoldStatus {
            enabled: self.config.hold.enabled,
            active: self.holds.active,
            turns: self.holds.turns.len(),
        }
    }

    /// Hold a request whose rounds are used up. `None` means fail as before: holds are off, the
    /// failure is not one to wait out, or the turn has spent its budget.
    pub fn begin_hold(
        &mut self,
        query: &RouteQuery,
        turn: Option<String>,
        user_agent: &str,
        failure: &RoundFailure,
        now: Millis,
    ) -> Option<Hold> {
        let config = &self.config.hold;
        if !config.enabled || !failure.can_be_held() {
            return None;
        }
        self.holds.sweep(now);
        let mut deadline = now + config.budget(user_agent);
        if let Some(key) = &turn {
            let known = self.holds.turns.entry(key.clone()).or_insert(Turn {
                deadline,
                expired_until: None,
            });
            if known.expired_until.is_some() {
                return None;
            }
            if now >= known.deadline {
                known.expired_until = Some(now + HOLD_EXPIRED_GRACE);
                return None;
            }
            deadline = known.deadline;
        }
        self.holds.active += 1;
        Some(Hold {
            turn,
            query: query.clone(),
            interval: config.interval(),
            deadline,
            last_failure: now,
            probe_start: now,
            probes: 0,
            has_token: false,
        })
    }

    /// What a held request does next.
    pub fn next_hold_step(&mut self, hold: &mut Hold, now: Millis) -> HoldStep {
        if now >= hold.deadline {
            self.holds.expire(hold.turn.as_ref(), now);
            return HoldStep::End(HoldOutcome::Expired);
        }
        let recovery = self.closest_recovery(&hold.query, &BTreeSet::new(), now);
        let Some(wait) = recovery.filter(|w| *w <= hold.deadline - now) else {
            // Nothing can recover in time, so the turn ends now and its retries fail fast.
            self.holds.expire(hold.turn.as_ref(), now);
            return HoldStep::End(HoldOutcome::NoRecovery);
        };
        let mut wait = wait.max(hold.interval - (now - hold.last_failure));
        if wait <= 0 {
            // One request at a time probes a model that is not known to work, so a recovering
            // account is not stampeded.
            let model = canonical_model(&hold.query.model);
            let healthy = self.holds.healthy(model, now);
            if healthy || self.holds.probing.insert(model.to_string()) {
                hold.has_token = !healthy;
                hold.probes += 1;
                hold.probe_start = now;
                return HoldStep::Probe;
            }
            wait = hold.interval;
        }
        HoldStep::Sleep(wait.min(HOLD_RECHECK))
    }

    /// A probe's rounds failed too. An outcome means the hold is over.
    pub fn hold_probe_failed(
        &mut self,
        hold: &mut Hold,
        failure: &RoundFailure,
        now: Millis,
    ) -> Option<HoldOutcome> {
        self.holds.release(hold);
        hold.last_failure = now;
        if !failure.can_be_held() {
            return Some(HoldOutcome::Ineligible);
        }
        // Others were served just before this probe failed. A 429 is about the account, so it
        // proves nothing about the request.
        let poison = hold.probes > 0
            && failure.status() != 429
            && self
                .holds
                .healthy(canonical_model(&hold.query.model), hold.probe_start);
        poison.then_some(HoldOutcome::Poison)
    }

    /// End a hold, however it went. A recovered turn gets its budget back.
    pub fn finish_hold(&mut self, mut hold: Hold, recovered: bool) {
        self.holds.release(&mut hold);
        self.holds.active = self.holds.active.saturating_sub(1);
        if let (true, Some(key)) = (recovered, &hold.turn) {
            self.holds.turns.remove(key);
        }
    }

    /// A request, held or not, started to answer on the model.
    pub fn note_request_started(&mut self, model: &str, now: Millis) {
        if self.config.hold.enabled {
            self.holds
                .last_success
                .insert(canonical_model(model).to_string(), now);
        }
    }

    /// Drop expired bindings and turns; worth calling every few minutes.
    pub fn sweep(&mut self, now: Millis) {
        self.sessions.drop_groups(|g| g.expires_at <= now);
        self.holds.sweep(now);
    }
}

fn refill_tier((family, allow_other): (&str, bool), model: &str) -> i8 {
    let model = model.strip_prefix("claude-").unwrap_or(model);
    match model.strip_prefix(family) {
        Some(rest) if rest.is_empty() || rest.starts_with('-') => 1,
        _ if family == "fable" && allow_other => 0,
        _ => -1,
    }
}

fn refresh_failure(
    previous: Option<&RefreshFailure>,
    error: &RuntimeError,
    now: Millis,
) -> RefreshFailure {
    let text = format!("{} {}", error.code, error.message).to_lowercase();
    let refused = error.is_unauthorized()
        || [
            "invalid_grant",
            "refresh_token_reused",
            "refresh_token_expired",
            "refresh_token_invalidated",
        ]
        .iter()
        .any(|m| text.contains(m));
    let mut message = error.message.clone();
    if message.len() > REFRESH_MESSAGE_LIMIT {
        let end = (0..=REFRESH_MESSAGE_LIMIT)
            .rev()
            .find(|i| message.is_char_boundary(*i))
            .unwrap_or(0);
        message.truncate(end);
        message.push_str("...");
    }
    RefreshFailure {
        code: if refused {
            RefreshFailureCode::ReauthRequired
        } else {
            RefreshFailureCode::RefreshFailed
        },
        http_status: error.http_status,
        message,
        since: previous.map_or(now, |p| p.since),
        at: now,
        attempts: previous.map_or(1, |p| p.attempts + 1),
    }
}
