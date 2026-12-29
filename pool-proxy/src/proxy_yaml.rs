//! The settings of the Go proxy's `proxy.yaml` that this process applies.
//!
//! The file holds the proxy's keys, so an error names a setting or a position, never a value. A
//! setting that would route differently from what is implemented is refused. Any other that is not
//! read is listed in [`Settings::not_applied`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use pool_proxy::account_runtime::{HoldConfig, Millis, RuntimeConfig};
use pool_proxy::host::ModelListConfig;
use pool_proxy::service::QuotaFallback;
use serde_json::Value;

/// No `Debug`: it holds the client keys and the management key.
pub struct Settings {
    pub host: String,
    pub port: u16,
    pub auth_dir: PathBuf,
    pub model_catalog: PathBuf,
    /// `live-models.enabled` and `refresh-interval`. The Go proxy serves a built-in catalog while
    /// they are off; this one serves the lists already in the file, and does not read them again.
    pub model_lists: ModelListConfig,
    /// `codex.client-models-file`, which the Go proxy does not have: it embeds and downloads the file.
    pub codex_templates: Option<PathBuf>,
    /// Only what the model list says of it. Requests are not rewritten for it here.
    pub multi_agent_v2: bool,
    pub api_keys: Vec<String>,
    /// Plain, or the bcrypt hash the Go proxy puts in its place. Blank when it is not set.
    pub management_key: String,
    pub session_affinity: bool,
    /// Opens and seals compaction checkpoints. Without it a conversation that has one is refused.
    pub compaction_key_file: Option<PathBuf>,
    pub inject_runtime_identity: bool,
    /// 0 when there is no limit, which the Go proxy also takes a negative number for.
    pub max_retry_credentials: usize,
    /// The caller scope that a replaced client key's scope stands for.
    pub caller_scope_aliases: BTreeMap<String, String>,
    /// `None` unless `quota-fallback.tier-scopes` turns it on for a caller.
    pub quota_fallback: Option<QuotaFallback>,
    /// `token-refresh-owner`, which the Go proxy does not have: it always refreshes. Two processes
    /// that refresh the same accounts lock them out, so this may be true only once no other proxy
    /// uses this `auth-dir`. Without it, tokens are only read from the files.
    pub token_refresh_owner: bool,
    /// `save-cooldown-status`.
    pub save_cooldowns: bool,
    /// `logs-max-total-size-mb` in bytes, 0 for no limit.
    pub log_limit: u64,
    /// Whether requests are recorded for `usage-queue`. The Go proxy's default is false too.
    pub usage_statistics: bool,
    /// How long a record waits to be read. The queue has a default and a limit of its own.
    pub usage_retention_seconds: i64,
    /// `installed-clients`: the binaries whose versions `client-versions` tells, empty for none.
    pub claude_code: String,
    pub codex: String,
    pub runtime: RuntimeConfig,
    /// The names of settings in the file that have no effect.
    pub not_applied: Vec<String>,
}

pub fn load(path: &Path) -> Result<Settings, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {}", path.display(), e.kind()))?;
    parse(&text).map_err(|error| format!("{}: {error}", path.display()))
}

fn parse(text: &str) -> Result<Settings, String> {
    // The parser's message can quote the file.
    let root: Value = serde_saphyr::from_str(text).map_err(|error| match error.location() {
        Some(at) => format!(
            "not valid YAML at line {} column {}",
            at.line(),
            at.column()
        ),
        None => "not valid YAML".into(),
    })?;
    if !root.is_object() {
        return Err("not a mapping of settings".into());
    }
    let mut file = File {
        root,
        read: BTreeSet::new(),
    };

    if file.text("routing.strategy")?.as_deref() != Some("fill-first") {
        return Err("routing.strategy must be fill-first".into());
    }
    let session_affinity = file.flag("routing.session-affinity")?.unwrap_or(false);
    // The Go proxy's default is true.
    if session_affinity && file.flag("routing.session-affinity-subagents")? != Some(false) {
        return Err("routing.session-affinity-subagents must be false".into());
    }
    let defaults = RuntimeConfig::default();
    let session_ttl = match file.text("routing.session-affinity-ttl")? {
        Some(text) => duration(&text)
            .ok_or("routing.session-affinity-ttl must be a time such as 1h or 90m")?,
        None => defaults.session_ttl,
    };

    let mut client_max_wait = BTreeMap::new();
    for agent in file.names("outage-hold.client-max-wait-seconds")? {
        let wait = file
            .get("outage-hold.client-max-wait-seconds")
            .and_then(|waits| waits[&agent].as_i64());
        let wait = wait.ok_or("outage-hold.client-max-wait-seconds must hold whole numbers")?;
        client_max_wait.insert(agent.to_lowercase(), wait.max(0).saturating_mul(1000));
    }
    let hold = HoldConfig {
        enabled: file.flag("outage-hold.enabled")?.unwrap_or(false),
        max_wait: file.seconds("outage-hold.max-wait-seconds")?,
        probe_interval: file.seconds("outage-hold.probe-interval-seconds")?,
        client_max_wait,
    };
    let request_retry = file.number("request-retry")?.unwrap_or(0).max(0);
    let max_retry_credentials = file.number("max-retry-credentials")?.unwrap_or(0).max(0);
    let runtime = RuntimeConfig {
        transient_cooldown_seconds: file
            .number("transient-error-cooldown-seconds")?
            .unwrap_or(0),
        disable_cooling: file.flag("disable-cooling")?.unwrap_or(false),
        request_retry: u32::try_from(request_retry).map_err(|_| "request-retry is too large")?,
        max_retry_interval: file.seconds("max-retry-interval")?,
        session_ttl,
        hold,
        ..defaults
    };

    // The management API answers this machine only.
    if file.flag("remote-management.allow-remote")? == Some(true) {
        return Err("remote-management.allow-remote must be false".into());
    }
    let codex_templates = match file.text("codex.client-models-file")? {
        Some(_) => Some(file.path("codex.client-models-file")?),
        None => None,
    };
    let native_compaction = file
        .flag("portable-compaction-native-gpt")?
        .unwrap_or(false);
    let compaction_key_file = match file
        .text("portable-compaction-key-file")?
        .filter(|path| !path.is_empty())
    {
        // The Go proxy then has GPT write pool summaries, which is not ported.
        Some(_) if !native_compaction => {
            return Err(
                "portable-compaction-native-gpt must be true with portable-compaction-key-file"
                    .into(),
            );
        }
        Some(_) => Some(file.path("portable-compaction-key-file")?),
        None => None,
    };
    let port = file.number("port")?.ok_or("port is missing")?;
    let model_lists = ModelListConfig {
        enabled: file.flag("live-models.enabled")?.unwrap_or(false),
        interval: match file
            .text("live-models.refresh-interval")?
            .filter(|text| !text.is_empty())
        {
            Some(text) => duration(&text)
                .ok_or("live-models.refresh-interval must be a time such as 15m or 1h")?,
            None => ModelListConfig::default().interval,
        },
    };
    Ok(Settings {
        // The Go proxy listens on every address without one.
        host: file
            .text("host")?
            .filter(|host| !host.is_empty())
            .unwrap_or_else(|| "127.0.0.1".into()),
        port: u16::try_from(port).map_err(|_| "port must be 0 to 65535")?,
        auth_dir: file.path("auth-dir")?,
        model_catalog: file.path("live-models.cache-file")?,
        model_lists,
        codex_templates,
        multi_agent_v2: file.flag("codex.optimize-multi-agent-v2")?.unwrap_or(false),
        api_keys: file.keys("api-keys")?,
        management_key: file
            .text("remote-management.secret-key")?
            .unwrap_or_default(),
        session_affinity,
        compaction_key_file,
        inject_runtime_identity: file.flag("codex.inject-runtime-identity")?.unwrap_or(false),
        max_retry_credentials: usize::try_from(max_retry_credentials)
            .map_err(|_| "max-retry-credentials is too large")?,
        caller_scope_aliases: file.texts("caller-scope-aliases")?,
        quota_fallback: quota_fallback(&mut file)?,
        token_refresh_owner: file.flag("token-refresh-owner")?.unwrap_or(false),
        save_cooldowns: file.flag("save-cooldown-status")?.unwrap_or(false),
        log_limit: u64::try_from(file.number("logs-max-total-size-mb")?.unwrap_or(0))
            .unwrap_or(0)
            .saturating_mul(1 << 20),
        usage_statistics: file.flag("usage-statistics-enabled")?.unwrap_or(false),
        usage_retention_seconds: file
            .number("redis-usage-queue-retention-seconds")?
            .unwrap_or(0),
        claude_code: file
            .text("installed-clients.claude-code")?
            .unwrap_or_default(),
        codex: file.text("installed-clients.codex")?.unwrap_or_default(),
        runtime,
        not_applied: file.unread(),
    })
}

/// `pool-state` is not read: the accounts' own refusals show that a provider is spent.
fn quota_fallback(file: &mut File) -> Result<Option<QuotaFallback>, String> {
    if !file.names("quota-fallback.scopes")?.is_empty() {
        return Err(
            "quota-fallback.scopes is not supported; use quota-fallback.tier-scopes".into(),
        );
    }
    let callers: Option<BTreeMap<String, bool>> = file.read(
        "quota-fallback.tier-scopes",
        |scopes| serde_json::from_value(scopes.clone()).ok(),
        "a mapping of caller scopes to true or false",
    )?;
    let callers = callers.unwrap_or_default().into_iter();
    let callers: BTreeSet<String> = callers.filter(|(_, on)| *on).map(|(who, _)| who).collect();
    let is_scope = |who: &String| {
        who.len() == 64 && who.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    if !callers.iter().all(is_scope) {
        return Err("quota-fallback.tier-scopes must name 64-digit caller scopes".into());
    }
    let model_registry = file.path("quota-fallback.model-registry");
    if callers.is_empty() {
        return Ok(None);
    }
    Ok(Some(QuotaFallback {
        model_registry: model_registry?,
        callers,
    }))
}

struct File {
    root: Value,
    read: BTreeSet<String>,
}

impl File {
    /// The setting at `name`, its section before a dot; `None` when it is missing or empty.
    fn get(&mut self, name: &str) -> Option<&Value> {
        self.read.insert(name.into());
        name.split('.')
            .try_fold(&self.root, |at, key| at.get(key))
            .filter(|value| !value.is_null())
    }

    fn read<T>(
        &mut self,
        name: &str,
        as_type: impl Fn(&Value) -> Option<T>,
        what: &str,
    ) -> Result<Option<T>, String> {
        self.get(name)
            .map(|value| as_type(value).ok_or_else(|| format!("{name} must be {what}")))
            .transpose()
    }

    fn text(&mut self, name: &str) -> Result<Option<String>, String> {
        self.read(name, |v| Some(v.as_str()?.trim().to_string()), "text")
    }

    fn flag(&mut self, name: &str) -> Result<Option<bool>, String> {
        self.read(name, Value::as_bool, "true or false")
    }

    fn number(&mut self, name: &str) -> Result<Option<i64>, String> {
        self.read(name, Value::as_i64, "a whole number")
    }

    /// 0 when it is missing, which every setting read with this takes as its default.
    fn seconds(&mut self, name: &str) -> Result<Millis, String> {
        Ok(self.number(name)?.unwrap_or(0).max(0).saturating_mul(1000))
    }

    fn path(&mut self, name: &str) -> Result<PathBuf, String> {
        let path = self
            .text(name)?
            .filter(|path| !path.is_empty())
            .ok_or_else(|| format!("{name} is missing"))?;
        // The Go proxy expands a leading ~; the pool writes whole paths.
        if path.starts_with('~') {
            return Err(format!("{name} must be a whole path"));
        }
        Ok(path.into())
    }

    fn names(&mut self, name: &str) -> Result<Vec<String>, String> {
        let names = self.read(
            name,
            |v| Some(v.as_object()?.keys().cloned().collect()),
            "a mapping",
        )?;
        Ok(names.unwrap_or_default())
    }

    fn keys(&mut self, name: &str) -> Result<Vec<String>, String> {
        let list = |v: &Value| {
            v.as_array()?
                .iter()
                .map(|key| Some(key.as_str()?.trim().to_string()))
                .collect()
        };
        let keys: Vec<String> = self
            .read(name, list, "a list of quoted keys")?
            .unwrap_or_default();
        Ok(keys.into_iter().filter(|key| !key.is_empty()).collect())
    }

    fn texts(&mut self, name: &str) -> Result<BTreeMap<String, String>, String> {
        let texts = |v: &Value| {
            v.as_object()?
                .iter()
                .map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .collect()
        };
        Ok(self
            .read(name, texts, "a mapping of quoted texts")?
            .unwrap_or_default())
    }

    /// A section is opened only when something in it was read, so a mapping whose keys are data is
    /// named and not listed.
    fn unread(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (key, value) in self.root.as_object().into_iter().flatten() {
            let inside = format!("{key}.");
            match value.as_object() {
                Some(section) if self.read.iter().any(|name| name.starts_with(&inside)) => {
                    let names = section.keys().map(|name| format!("{inside}{name}"));
                    out.extend(names.filter(|name| !self.read.contains(name)));
                }
                _ if self.read.contains(key) => {}
                _ => out.push(key.clone()),
            }
        }
        out
    }
}

/// Go's duration text, in the units a session lifetime takes: `1h`, `1h30m`, `90s`.
fn duration(text: &str) -> Option<Millis> {
    let (mut total, mut digits) = (0i64, String::new());
    for c in text.chars() {
        let unit = match c {
            '0'..='9' => {
                digits.push(c);
                continue;
            }
            'h' => 3_600_000,
            'm' => 60_000,
            's' => 1000,
            _ => return None,
        };
        total = total.checked_add(digits.parse::<i64>().ok()?.checked_mul(unit)?)?;
        digits.clear();
    }
    (digits.is_empty() && total > 0).then_some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "fixture-client-key";

    /// The live file's settings, with made-up values.
    const LIVE: &str = "
host: '127.0.0.1'
port: 8317
auth-dir: '/srv/pool/auth'
api-keys:
  - 'fixture-client-key'
caller-scope-aliases:
  0a1b: 2c3d
portable-compaction-key-file: '/srv/pool/state/compaction-keys.json'
portable-compaction-native-gpt: true
remote-management:
  allow-remote: false
  secret-key: 'fixture-management-key'
request-retry: 1
max-retry-credentials: 3
max-retry-interval: 15
disable-cooling: false
transient-error-cooldown-seconds: 20
outage-hold:
  enabled: true
  max-wait-seconds: 600
  probe-interval-seconds: 5
  client-max-wait-seconds:
    claude-cli: 540
routing:
  strategy: fill-first
  session-affinity: true
  session-affinity-ttl: '1h'
  session-affinity-subagents: false
codex:
  optimize-multi-agent-v2: true
  inject-runtime-identity: true
live-models:
  enabled: true
  refresh-interval: '1h'
  cache-file: '/srv/pool/state/live-models.json'
";

    fn error(text: &str) -> String {
        parse(text).err().expect("the file was accepted")
    }

    #[test]
    fn the_live_settings_are_applied_and_the_rest_are_named() {
        let settings = parse(LIVE).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((settings.host.as_str(), settings.port), ("127.0.0.1", 8317));
        assert_eq!(settings.auth_dir, Path::new("/srv/pool/auth"));
        assert_eq!(
            settings.model_catalog,
            Path::new("/srv/pool/state/live-models.json")
        );
        assert_eq!(settings.api_keys, [SECRET]);
        assert_eq!(settings.management_key, "fixture-management-key");
        assert!(settings.session_affinity);
        let expected = RuntimeConfig {
            transient_cooldown_seconds: 20,
            request_retry: 1,
            max_retry_interval: 15_000,
            session_ttl: 3_600_000,
            hold: HoldConfig {
                enabled: true,
                max_wait: 600_000,
                probe_interval: 5000,
                client_max_wait: BTreeMap::from([("claude-cli".into(), 540_000)]),
            },
            ..RuntimeConfig::default()
        };
        assert_eq!(settings.runtime, expected);
        assert!(settings.multi_agent_v2 && settings.codex_templates.is_none());
        assert_eq!(
            settings.compaction_key_file.as_deref(),
            Some(Path::new("/srv/pool/state/compaction-keys.json"))
        );
        assert_eq!(
            settings.caller_scope_aliases,
            BTreeMap::from([("0a1b".into(), "2c3d".into())])
        );
        assert!(settings.inject_runtime_identity);
        assert_eq!(settings.max_retry_credentials, 3);
        assert_eq!(
            settings.model_lists,
            ModelListConfig {
                enabled: true,
                interval: 3_600_000
            }
        );
        assert_eq!(settings.not_applied, [""; 0]);
        let settings = parse(&format!("{LIVE}ws-auth: true\n")).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(settings.not_applied, ["ws-auth"]);
        assert!(!settings.save_cooldowns && settings.log_limit == 0);
        let kept = format!("{LIVE}save-cooldown-status: true\nlogs-max-total-size-mb: 50\n");
        let settings = parse(&kept).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(settings.not_applied, [""; 0]);
        assert!(settings.save_cooldowns && settings.log_limit == 50 << 20);
    }

    #[test]
    fn quota_fallback_is_for_the_callers_that_are_named() {
        let with = |lines: &str| format!("{LIVE}quota-fallback:\n{lines}");
        let read = |lines: &str| {
            parse(&with(lines))
                .unwrap_or_else(|e| panic!("{e}"))
                .quota_fallback
        };
        let (on, off) = ("ab".repeat(32), "cd".repeat(32));
        let files = "  pool-state: '/srv/s.json'\n  model-registry: '/srv/m.json'\n";
        let scopes = format!("{files}  tier-scopes:\n    '{on}': true\n    '{off}': false\n");
        assert_eq!(
            read(&scopes),
            Some(QuotaFallback {
                model_registry: "/srv/m.json".into(),
                callers: [on].into(),
            })
        );
        assert_eq!(read(files), None);
        for (lines, what) in [
            ("  tier-scopes:\n    'short': true\n", "tier-scopes"),
            ("  tier-scopes:\n    'x': 1\n", "tier-scopes"),
            ("  scopes:\n    'x': {a: b}\n", "quota-fallback.scopes"),
        ] {
            assert!(error(&with(lines)).contains(what), "{lines}");
        }
        let nowhere = scopes.replace("  model-registry: '/srv/m.json'\n", "");
        assert!(error(&with(&nowhere)).contains("model-registry"));
    }

    #[test]
    fn model_lists_are_read_only_when_the_file_says_so() {
        let read = |enabled: &str, interval: &str| {
            let text = LIVE.replace(
                "live-models:\n  enabled: true\n",
                &format!("live-models:\n{enabled}"),
            );
            parse(&text.replace("  refresh-interval: '1h'\n", interval))
                .map(|settings| settings.model_lists)
        };
        assert_eq!(
            read("", ""),
            Ok(ModelListConfig {
                enabled: false,
                interval: 900_000
            })
        );
        assert_eq!(
            read("  enabled: false\n", "  refresh-interval: ''\n"),
            Ok(ModelListConfig::default())
        );
        assert!(read("  enabled: 1\n", "")
            .unwrap_err()
            .contains("live-models.enabled"));
        assert!(read("", "  refresh-interval: 'soon'\n")
            .unwrap_err()
            .contains("live-models.refresh-interval"));
    }

    #[test]
    fn identity_and_the_account_limit_are_off_unless_set() {
        let read = |identity: &str, limit: &str| {
            let text = LIVE
                .replace("  inject-runtime-identity: true\n", identity)
                .replace("max-retry-credentials: 3\n", limit);
            parse(&text).map(|settings| {
                (
                    settings.inject_runtime_identity,
                    settings.max_retry_credentials,
                )
            })
        };
        assert_eq!(read("", ""), Ok((false, 0)));
        assert_eq!(
            read(
                "  inject-runtime-identity: false\n",
                "max-retry-credentials: -2\n"
            ),
            Ok((false, 0))
        );
        assert!(read("  inject-runtime-identity: 1\n", "")
            .unwrap_err()
            .contains("codex.inject-runtime-identity"));
        assert!(read("", "max-retry-credentials: 'three'\n")
            .unwrap_err()
            .contains("max-retry-credentials"));
    }

    #[test]
    fn tokens_are_refreshed_only_when_the_file_says_so() {
        let owner = |line: &str| parse(&format!("{LIVE}{line}")).unwrap_or_else(|e| panic!("{e}"));
        assert!(!owner("").token_refresh_owner);
        assert!(!owner("token-refresh-owner: false\n").token_refresh_owner);
        // Go's setting only says how many refreshes run at once.
        assert!(!owner("auth-auto-refresh-workers: 16\n").token_refresh_owner);
        let on = owner("token-refresh-owner: true\n");
        assert!(
            on.token_refresh_owner && !on.not_applied.contains(&"token-refresh-owner".to_string())
        );
        assert!(
            error(&format!("{LIVE}token-refresh-owner: 'yes'\n")).contains("token-refresh-owner")
        );
    }

    #[test]
    fn usage_and_installed_clients_are_optional() {
        let settings =
            |lines: &str| parse(&format!("{LIVE}{lines}")).unwrap_or_else(|e| panic!("{e}"));
        let without = settings("");
        assert!(
            !without.usage_statistics && without.claude_code.is_empty() && without.codex.is_empty()
        );
        assert_eq!(without.usage_retention_seconds, 0);
        let with = settings(
            "usage-statistics-enabled: true\nredis-usage-queue-retention-seconds: 600\n\
             installed-clients:\n  claude-code: '/opt/claude'\n  codex: ' /opt/codex '\n",
        );
        assert!(with.usage_statistics);
        assert_eq!(
            (
                with.usage_retention_seconds,
                with.claude_code.as_str(),
                with.codex.as_str()
            ),
            (600, "/opt/claude", "/opt/codex")
        );
        assert_eq!(with.not_applied, without.not_applied);
        assert!(error(&format!("{LIVE}usage-statistics-enabled: 1\n"))
            .contains("usage-statistics-enabled"));
    }

    #[test]
    fn compaction_needs_gpts_own_and_may_be_off() {
        let key_file = |text: &str| {
            parse(text)
                .unwrap_or_else(|e| panic!("{e}"))
                .compaction_key_file
        };
        let native = "portable-compaction-native-gpt: true\n";
        assert!(error(&LIVE.replace(native, "")).contains("portable-compaction-native-gpt"));
        assert!(
            error(&LIVE.replace(native, "portable-compaction-native-gpt: false\n"))
                .contains("portable-compaction-native-gpt")
        );
        assert_eq!(
            key_file(&LIVE.replace("'/srv/pool/state/compaction-keys.json'", "''")),
            None
        );
        assert!(
            error(&LIVE.replace("/srv/pool/state/compaction", "~/compaction"))
                .contains("whole path")
        );
    }

    #[test]
    fn routing_that_is_not_implemented_is_refused() {
        assert!(error(&LIVE.replace("fill-first", "round-robin")).contains("routing.strategy"));
        assert!(error(&LIVE.replace("subagents: false", "subagents: true")).contains("subagents"));
        assert!(
            error(&LIVE.replace("  session-affinity-subagents: false\n", "")).contains("subagents")
        );
        assert!(error(&LIVE.replace("ttl: '1h'", "ttl: 'soon'")).contains("session-affinity-ttl"));
    }

    #[test]
    fn the_management_key_may_be_hashed_or_missing_and_is_for_this_machine() {
        let key = |text: &str| parse(text).unwrap_or_else(|e| panic!("{e}")).management_key;
        let hashed = "$2a$10$abcdefghijklmnopqrstuuABCDEFGHIJKLMNOPQRSTUVWXYZ01234";
        assert_eq!(key(&LIVE.replace("fixture-management-key", hashed)), hashed);
        assert_eq!(
            key(&LIVE.replace("  secret-key: 'fixture-management-key'\n", "")),
            ""
        );
        assert_eq!(key(&LIVE.replace("'fixture-management-key'", "''")), "");
        assert!(
            error(&LIVE.replace("allow-remote: false", "allow-remote: true"))
                .contains("allow-remote")
        );
    }

    #[test]
    fn codex_entries_come_from_a_whole_path() {
        let with = |path: &str| {
            LIVE.replace(
                "codex:\n",
                &format!("codex:\n  client-models-file: '{path}'\n"),
            )
        };
        let settings = parse(&with("/srv/pool/codex.json")).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            settings.codex_templates.as_deref(),
            Some(Path::new("/srv/pool/codex.json"))
        );
        assert!(error(&with("~/codex.json")).contains("codex.client-models-file"));
        assert!(error(&with("")).contains("codex.client-models-file"));
    }

    #[test]
    fn errors_never_quote_the_file() {
        for text in [
            format!("api-keys: ['{SECRET}"),
            format!("port: 1\n  bad: {SECRET}\n- x"),
            SECRET.into(),
            LIVE.replace("port: 8317", &format!("port: {SECRET}")),
            LIVE.replace("  - 'fixture-client-key'", &format!("  nested: {SECRET}")),
            LIVE.replace(
                "secret-key: 'fixture-management-key'",
                &format!("secret-key: ['{SECRET}']"),
            ),
        ] {
            let error = error(&text);
            assert!(!error.contains(SECRET), "{error}");
        }
    }

    #[test]
    fn times_are_read_as_go_writes_them() {
        assert_eq!(duration("1h30m"), Some(5_400_000));
        assert_eq!(duration("90s"), Some(90_000));
        for bad in ["", "0s", "5", "h", "-1h", "1d"] {
            assert_eq!(duration(bad), None, "{bad}");
        }
    }
}
