//! `GET client-versions`: the versions of the installed Claude Code and Codex, which pool-core
//! names in its own provider reads. Requests of Codex clients to Claude name that Claude Code too.
//!
//! Ported from CLIProxyAPI `5b27856` with `proxy-build/pool.patch` (`internal/clientversion`).
//! Each configured binary is run with `--version` on a thread of its own; nobody waits for it, and
//! a failed run keeps the last version.
//!
//! Unlike Go, `effective` ignores `claude-header-defaults` and `codex-header-defaults`.

use std::fmt;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::account_runtime::{format_time, Millis};
use crate::management::NEVER;

/// How old a version may get: clients update themselves.
const REREAD: Millis = 6 * 60 * 60 * 1000;
/// The same after a failure, such as a client in the middle of an update.
const RETRY: Millis = 60 * 1000;
const RUN_TIME: Duration = Duration::from_secs(15);
const CLAUDE_CODE_NAME: &str = "claude-code";
/// What the Go proxy presents while no version is known.
const CLAUDE_CODE: &str = "2.1.280";
const CODEX: &str = "0.154.0";

/// What `<binary> --version` printed, or why it did not.
type Run = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;

/// Clones share what was read.
#[derive(Clone)]
pub struct ClientVersions {
    clients: [Client; 2],
    run: Run,
}

impl fmt::Debug for ClientVersions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientVersions").finish_non_exhaustive()
    }
}

#[derive(Clone)]
struct Client {
    name: &'static str,
    default: &'static str,
    /// Empty when none is configured.
    binary: String,
    seen: Arc<Mutex<Seen>>,
}

#[derive(Default)]
struct Seen {
    running: bool,
    checked_at: Option<Millis>,
    version: Option<String>,
    error: Option<String>,
}

impl ClientVersions {
    /// The binaries as in `installed-clients`, empty for none. Starts reading their versions.
    pub fn new(claude_code: &str, codex: &str, now: Millis) -> ClientVersions {
        ClientVersions::with_runner(claude_code, codex, run_binary, now)
    }

    pub fn with_runner(
        claude_code: &str,
        codex: &str,
        run: impl Fn(&str) -> Result<String, String> + Send + Sync + 'static,
        now: Millis,
    ) -> ClientVersions {
        let client = |name, default, binary: &str| Client {
            name,
            default,
            binary: binary.trim().into(),
            seen: Arc::default(),
        };
        let clients = [
            client(CLAUDE_CODE_NAME, CLAUDE_CODE, claude_code),
            client("codex", CODEX, codex),
        ];
        let versions = ClientVersions {
            clients,
            run: Arc::new(run),
        };
        versions.reread(now);
        versions
    }

    /// The document. A version that is due to be read again is still given meanwhile.
    pub fn report(&self, now: Millis) -> Value {
        self.reread(now);
        let clients: Map<String, Value> = self
            .clients
            .iter()
            .map(|c| (c.name.into(), c.report()))
            .collect();
        json!({ "clients": clients })
    }

    /// The version to present for a client. Before `wait_until`, `None` while the first run of its
    /// binary is not over.
    pub(crate) fn effective(&self, name: &str, wait_until: Millis, now: Millis) -> Option<String> {
        self.reread(now);
        let client = self.clients.iter().find(|client| client.name == name)?;
        let seen = lock(&client.seen);
        if !client.binary.is_empty() && seen.checked_at.is_none() && now < wait_until {
            return None;
        }
        Some(seen.version.as_deref().unwrap_or(client.default).into())
    }

    /// The Claude Code version to present now.
    pub(crate) fn claude_code(&self, now: Millis) -> String {
        self.effective(CLAUDE_CODE_NAME, Millis::MIN, now)
            .unwrap_or_else(|| CLAUDE_CODE.into())
    }

    /// Wait until each binary was run once, so that the first requests name the right version.
    /// Blocks, for `at_most` that long.
    pub fn wait(&self, at_most: Duration) {
        let deadline = Instant::now() + at_most;
        let unread = |c: &Client| !c.binary.is_empty() && lock(&c.seen).checked_at.is_none();
        while self.clients.iter().any(unread) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn reread(&self, now: Millis) {
        for client in self
            .clients
            .iter()
            .filter(|client| !client.binary.is_empty())
        {
            {
                let mut seen = lock(&client.seen);
                let every = if seen.error.is_some() { RETRY } else { REREAD };
                if seen.running || seen.checked_at.is_some_and(|at| now - at < every) {
                    continue;
                }
                seen.running = true;
            }
            let (run, binary, seen) =
                (self.run.clone(), client.binary.clone(), client.seen.clone());
            let started = thread::Builder::new()
                .name("client version".into())
                .spawn(move || {
                    let read = run(&binary).and_then(|text| {
                        parse_version(&text).ok_or_else(|| "it printed no version".into())
                    });
                    let mut seen = lock(&seen);
                    seen.running = false;
                    seen.checked_at = Some(now);
                    match read {
                        Ok(version) => {
                            seen.version = Some(version);
                            seen.error = None;
                        }
                        Err(error) => seen.error = Some(error),
                    }
                });
            if started.is_err() {
                lock(&client.seen).running = false;
            }
        }
    }
}

impl Client {
    fn report(&self) -> Value {
        let seen = lock(&self.seen);
        let mut out = Map::new();
        if !self.binary.is_empty() {
            out.insert("binary".into(), json!(self.binary));
        }
        if let Some(version) = &seen.version {
            out.insert("version".into(), json!(version));
        }
        out.insert(
            "checked_at".into(),
            json!(seen.checked_at.map_or(NEVER.into(), format_time)),
        );
        if let Some(error) = &seen.error {
            out.insert("error".into(), json!(error));
        }
        out.insert(
            "effective".into(),
            json!(seen.version.as_deref().unwrap_or(self.default)),
        );
        Value::Object(out)
    }
}

fn lock(seen: &Mutex<Seen>) -> MutexGuard<'_, Seen> {
    seen.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The first `major.minor.patch` in the text, without what follows a `-` or `+`: `2.1.284` in
/// `2.1.284 (Claude Code)`, `0.159.0` in `codex-cli 0.159.0-alpha.2`.
fn parse_version(text: &str) -> Option<String> {
    text.split(|c: char| c.is_whitespace() || c == '/')
        .find_map(|word| {
            let word = word.strip_prefix('v').unwrap_or(word).trim_end_matches(')');
            let version = word.split(['-', '+']).next()?;
            let parts: Vec<&str> = version.split('.').collect();
            let numbers = parts.iter().all(|part| {
                (1..=6).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit())
            });
            (parts.len() == 3 && numbers).then(|| version.to_string())
        })
}

fn run_binary(binary: &str) -> Result<String, String> {
    let mut command = Command::new(binary);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
    }
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    let deadline = Instant::now() + RUN_TIME;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            other => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(other
                    .err()
                    .map_or("it took too long".into(), |e| e.to_string()));
            }
        }
    };
    if !status.success() {
        return Err(status.to_string());
    }
    let mut text = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        out.read_to_end(&mut text).map_err(|e| e.to_string())?;
    }
    Ok(String::from_utf8_lossy(&text).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_is_the_first_dotted_triple() {
        for (text, version) in [
            ("2.1.284 (Claude Code)\n", Some("2.1.284")),
            ("codex-cli 0.158.0\n", Some("0.158.0")),
            ("codex-cli 0.159.0-alpha.2", Some("0.159.0")),
            ("v26.3.0", Some("26.3.0")),
            ("warning: update\n1.2.3", Some("1.2.3")),
            ("", None),
            ("Claude Code", None),
            ("1.2", None),
            ("build 20260928", None),
            ("1.2.3.4", None),
        ] {
            assert_eq!(parse_version(text).as_deref(), version, "{text:?}");
        }
    }

    #[test]
    fn a_binary_is_run_and_a_missing_one_is_an_error() {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        assert!(parse_version(&run_binary(&cargo).unwrap()).is_some());
        assert!(run_binary("no-such-binary-of-pool-proxy").is_err());
    }
}
