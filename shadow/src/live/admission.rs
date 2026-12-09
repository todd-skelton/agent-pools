//! model-admission.mjs's probes on the live install: one tiny prompt per (model, effort) through
//! the real `codex` or `claude` on the launch path lanes use (Codex:
//! `model_provider=account_pool`, apps off, `--json`; Claude: `--print --output-format json`),
//! judged by `pool_core::registry`'s judges, Codex's also by the pool log's routing evidence.
//!
//! Safety, as there: executables are resolved to native `.exe` paths on `PATH` and started
//! without a shell; the prompt goes through stdin; ids and efforts are checked before
//! (`models::admit`). Each probe runs in a directory of its own under the temp directory,
//! removed after.
//!
//! Differences: a tool's version (`--version`) is read again only when its executable
//! changes (path, size, modification time). model-admission.mjs read it every run with a 30 s
//! limit, and `--version` timing out failed the whole refresh (13 runs since 2026-10-19); here
//! the limit is 90 s and most runs read nothing.
//!
//! A probe also gets the environment ops/Invoke-PooledLane.ps1 gives a lane (`lane_env`): the
//! install's `profiles/codex` or `profiles/claude`, the pool's client key, and for Claude the
//! proxy as its base URL. model-admission.mjs inherited the user's own `~/.codex` and
//! `~/.claude`, which on Windows happened to route through the pool and on the Linux install
//! did not exist, so every probe there failed before reaching the pool (2026-12-09). A failed
//! probe's reason carries the tool's own last error line (`failure_detail`).
//!
//! Codex's routing evidence reads the pool log's stamps in the host's own time zone
//! (`host_local_ms`), since the proxy writes them in local time where it runs. Until 2026-12-09
//! they were read in the dashboard's zone (UTC-6 with US daylight time), which is the host's on
//! Windows; on the Linux host, which runs in UTC, every Codex probe found no evidence.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use pool_core::registry;
use regex::Regex;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::watch::now_ms;
use crate::writer::models::{PROMPT, Prober};

const PROBE_TIMEOUT: Duration = Duration::from_secs(240);
const VERSION_TIMEOUT: Duration = Duration::from_secs(90);
/// model-admission.mjs waits this long for the pool to flush its log line.
const FLUSH: Duration = Duration::from_millis(1500);

/// `resolveExe(name)`: the first `<name>.exe` in a `PATH` directory, as `where.exe` lists it
/// (the working directory is not searched); on Unix the first executable file `<name>`.
pub fn resolve_exe(name: &str) -> Result<PathBuf, String> {
    let file = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        // On Unix a relative PATH entry would search the probe's working directory.
        .filter(|d| cfg!(windows) || d.is_absolute())
        .map(|d| d.join(&file))
        .find(|p| runnable(p))
        .ok_or_else(|| format!("no native {file} on PATH"))
}

#[cfg(unix)]
fn runnable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn runnable(p: &Path) -> bool {
    p.is_file()
}

/// What a tool prints for `--version`, as its `x.y.z` (the whole trimmed text when it has none).
pub fn version_of(printed: &str) -> String {
    static V: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| Regex::new(r"(\d+\.\d+\.\d+)").unwrap());
    let v = printed.trim();
    V.captures(v).map_or_else(|| v.to_string(), |m| m[1].to_string())
}

/// A finished child: its exit code (none when it was ended for running too long, Node's `null`)
/// and what it printed.
pub struct Ran {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Environment changes for a child: a value sets the variable, `None` removes it.
pub type EnvChanges = Vec<(&'static str, Option<String>)>;

/// `run(exe, args, cwd, input)`: no shell, no window, `input` on stdin, `env` applied over the
/// inherited environment, ended after `limit`. A child that does not start is code -1.
pub async fn run(exe: &Path, args: &[String], cwd: &Path, input: &str, limit: Duration, env: &EnvChanges) -> Ran {
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(args).current_dir(cwd).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
    for (name, value) in env {
        match value {
            Some(v) => cmd.env(name, v),
            None => cmd.env_remove(name),
        };
    }
    super::machine::hide_window(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Ran { code: Some(-1), stdout: String::new(), stderr: e.to_string() },
    };
    if let Some(mut stdin) = child.stdin.take() {
        let input = input.to_string();
        tokio::spawn(async move {
            let _ = stdin.write_all(input.as_bytes()).await;
        });
    }
    let (mut out, mut err) = (child.stdout.take(), child.stderr.take());
    let read = async {
        let (mut o, mut e) = (Vec::new(), Vec::new());
        let read_out = async {
            if let Some(s) = out.as_mut() {
                let _ = s.read_to_end(&mut o).await;
            }
        };
        let read_err = async {
            if let Some(s) = err.as_mut() {
                let _ = s.read_to_end(&mut e).await;
            }
        };
        tokio::join!(read_out, read_err);
        (o, e, child.wait().await)
    };
    match tokio::time::timeout(limit, read).await {
        Ok((o, e, status)) => Ran {
            code: status.ok().and_then(|s| s.code()),
            stdout: String::from_utf8_lossy(&o).into_owned(),
            stderr: String::from_utf8_lossy(&e).into_owned(),
        },
        // Dropping the read ends the child (kill_on_drop), as Node's child.kill() did.
        Err(_) => Ran { code: None, stdout: String::new(), stderr: String::new() },
    }
}

/// What ops/Invoke-PooledLane.ps1 changes for a lane of `provider`, so a probe runs on the
/// launch path lanes use rather than on whatever the service user's own config says.
pub fn lane_env(root: &Path, provider: &str, client_key: &str, proxy_port: u16) -> EnvChanges {
    let mut env: EnvChanges = vec![("AGENT_POOL_API_KEY", Some(client_key.to_string()))];
    for name in ["CODEX_APP_TOOLS_PIPE_PATH", "CODEX_SESSION_ID", "CODEX_THREAD_ID", "CODEX_INTERNAL_ORIGINATOR_OVERRIDE", "CODEX_CI", "CODEX_PERMISSION_PROFILE"] {
        env.push((name, None));
    }
    let profile = |name: &str| Some(root.join("profiles").join(name).to_string_lossy().into_owned());
    if provider == "claude" {
        env.extend([
            ("CLAUDE_CONFIG_DIR", profile("claude")),
            ("ANTHROPIC_BASE_URL", Some(format!("http://127.0.0.1:{proxy_port}"))),
            ("ANTHROPIC_AUTH_TOKEN", Some(client_key.to_string())),
            ("ANTHROPIC_API_KEY", None),
            ("CLAUDE_CODE_OAUTH_TOKEN", None),
        ]);
    } else {
        env.extend([("CODEX_HOME", profile("codex")), ("OPENAI_API_KEY", None), ("CODEX_ACCESS_TOKEN", None)]);
    }
    env
}

/// A pool log stamp (`YYYY-MM-DDTHH:MM:SS`, written in this host's local time) as UTC
/// milliseconds; NaN when it does not read. In a repeated hour (daylight time ending) the
/// earlier reading is taken.
pub fn host_local_ms(stamp: &str) -> f64 {
    use chrono::TimeZone;
    chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%dT%H:%M:%S")
        .ok()
        .and_then(|n| chrono::Local.from_local_datetime(&n).earliest())
        .map_or(f64::NAN, |t| t.timestamp_millis() as f64)
}

/// A short account of why a tool failed, for the probe's reason: the last `Error` line it wrote
/// to stderr (else its last stderr line), else Claude's JSON `result`; at most 200 characters.
pub fn failure_detail(stdout: &str, stderr: &str) -> Option<String> {
    let lines: Vec<&str> = stderr.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let line = lines.iter().rev().find(|l| l.starts_with("Error")).or(lines.last()).map(|l| l.to_string()).or_else(|| {
        let doc: Value = serde_json::from_str(stdout.trim().lines().last()?).ok()?;
        doc.get("result").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(|s| s.trim().to_string())
    })?;
    Some(line.chars().take(200).collect())
}

/// A probe's own working directory under the temp directory (mkdtemp's `model-admission-`),
/// removed when dropped; a tool still holding it (EBUSY) gets a few more tries.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> std::io::Result<Scratch> {
        let dir = std::env::temp_dir().join(format!("model-admission-{}", &uuid::Uuid::new_v4().simple().to_string()[..6]));
        std::fs::create_dir(&dir)?;
        Ok(Scratch(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        for i in 0..5 {
            if std::fs::remove_dir_all(&self.0).is_ok() || !self.0.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(200 * (i + 1)));
        }
    }
}

type Seen = (PathBuf, u64, Option<SystemTime>);

/// The real tools, on the live install.
pub struct Native {
    root: PathBuf,
    /// Each tool's version, with the executable it was read from as it was then.
    versions: Mutex<HashMap<&'static str, (Seen, String)>>,
}

impl Native {
    pub fn new(root: PathBuf) -> Native {
        Native { root, versions: Mutex::new(HashMap::new()) }
    }

    /// `harnessVersion(resolveExe(name))`, read again only when the executable changed.
    async fn version(&self, name: &'static str) -> Result<String, String> {
        let exe = resolve_exe(name)?;
        let meta = std::fs::metadata(&exe).map_err(|e| format!("{}: {e}", exe.display()))?;
        let seen: Seen = (exe.clone(), meta.len(), meta.modified().ok());
        if let Some((s, v)) = self.versions.lock().unwrap_or_else(|e| e.into_inner()).get(name)
            && *s == seen
        {
            return Ok(v.clone());
        }
        let cwd = std::env::temp_dir();
        let ran = run(&exe, &["--version".to_string()], &cwd, "", VERSION_TIMEOUT, &Vec::new()).await;
        match ran.code {
            Some(0) => {}
            Some(code) => return Err(format!("{} --version: exit {code}", exe.display())),
            None => return Err(format!("{} --version: no answer in {} s", exe.display(), VERSION_TIMEOUT.as_secs())),
        }
        let v = version_of(&ran.stdout);
        self.versions.lock().unwrap_or_else(|e| e.into_inner()).insert(name, (seen, v.clone()));
        Ok(v)
    }

    /// `lane_env` for this install: the client key from `state/secrets.json` (read each probe, so
    /// a rotation applies at once) and `proxyPort` from `state/install.json`.
    fn lane_env(&self, provider: &str) -> Result<EnvChanges, String> {
        let secrets = super::read_json(&self.root.join("state/secrets.json")).map_err(|e| format!("state/secrets.json: {e}"))?;
        let key = secrets.get("clientKey").and_then(Value::as_str).filter(|k| !k.is_empty()).ok_or("state/secrets.json has no clientKey")?;
        let install = super::read_json(&self.root.join("state/install.json")).unwrap_or_default();
        let port = install.get("proxyPort").and_then(Value::as_u64).and_then(|p| u16::try_from(p).ok()).unwrap_or(8317);
        Ok(lane_env(&self.root, provider, key, port))
    }

    async fn probe_now(&self, provider: &str, id: &str, effort: &str) -> Value {
        let start = now_ms();
        let exe = match resolve_exe(provider) {
            Ok(e) => e,
            Err(e) => return json!({ "ok": false, "reason": e, "durationMs": 0 }),
        };
        let env = match self.lane_env(provider) {
            Ok(e) => e,
            Err(e) => return json!({ "ok": false, "reason": e, "durationMs": 0 }),
        };
        let scratch = match Scratch::new() {
            Ok(s) => s,
            Err(e) => return json!({ "ok": false, "reason": format!("temp directory: {e}"), "durationMs": 0 }),
        };
        let s = |v: &[&str]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        let failed = |r: &Ran| {
            let code = r.code.map_or("null".into(), |c| c.to_string());
            let reason = match failure_detail(&r.stdout, &r.stderr) {
                Some(detail) => format!("exit {code}: {detail}"),
                None => format!("exit {code}"),
            };
            json!({ "ok": false, "reason": reason })
        };
        let mut verdict = if provider == "claude" {
            let r = run(&exe, &s(&["--model", id, "--effort", effort, "--print", "--output-format", "json"]), &scratch.0, PROMPT, PROBE_TIMEOUT, &env).await;
            if r.code == Some(0) { registry::judge_claude(id, &r.stdout).unwrap_or_else(|e| json!({ "ok": false, "reason": e })) } else { failed(&r) }
        } else {
            let effort_arg = format!("model_reasoning_effort={effort}");
            let args = s(&["exec", "--skip-git-repo-check", "-m", id, "-c", "model_provider=account_pool", "-c", &effort_arg, "-c", "features.apps=false", "--json", "-"]);
            let r = run(&exe, &args, &scratch.0, PROMPT, PROBE_TIMEOUT, &env).await;
            if r.code == Some(0) { registry::judge_codex(&r.stdout) } else { failed(&r) }
        };
        let end = now_ms();
        drop(scratch);
        if provider == "codex" && verdict.get("ok") == Some(&Value::Bool(true)) {
            tokio::time::sleep(FLUSH).await;
            let log = std::fs::read_to_string(self.root.join("logs/main.log")).unwrap_or_default();
            let routed = registry::pool_routing(&log, id, start, end, host_local_ms);
            verdict = if routed.is_null() {
                json!({ "ok": false, "reason": "no-pool-routing-evidence" })
            } else {
                let mut v = verdict;
                v["account"] = routed["account"].clone();
                v["poolRequestId"] = routed["requestId"].clone();
                v
            };
        }
        verdict["durationMs"] = json!(end - start);
        verdict
    }
}

/// `batteryRunning()`: a pwsh or Windows PowerShell running controller-release-battery.ps1 (its
/// command line matched without regard to case, as `-match` does). A process whose command line
/// cannot be read is not counted, as CIM's empty one was not.
pub fn battery_running() -> bool {
    ["pwsh.exe", "powershell.exe"].into_iter().flat_map(super::machine::processes_named).any(|pid| {
        super::machine::win_process_info(pid)
            .and_then(|p| p.get("CommandLine").and_then(Value::as_str).map(|c| c.to_ascii_lowercase().contains("controller-release-battery.ps1")))
            .unwrap_or(false)
    })
}

impl Prober for Native {
    #[allow(clippy::manual_async_fn)]
    fn harness_versions(&self) -> impl Future<Output = Result<Value, String>> + Send {
        async { Ok(json!({ "claude": self.version("claude").await?, "codex": self.version("codex").await? })) }
    }

    fn deferred(&self) -> bool {
        battery_running()
    }

    fn probe(&self, provider: &str, id: &str, effort: &str) -> impl Future<Output = Value> + Send {
        let (provider, id, effort) = (provider.to_string(), id.to_string(), effort.to_string());
        async move { self.probe_now(&provider, &id, &effort).await }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_is_the_x_y_z_a_tool_prints() {
        assert_eq!(version_of("codex-cli 0.165.0\r\n"), "0.165.0");
        assert_eq!(version_of("2.1.310 (Claude Code)\n"), "2.1.310");
        assert_eq!(version_of("codex-cli 0.165.0-alpha.1.2"), "0.165.0");
        assert_eq!(version_of("  dev build \n"), "dev build");
    }

    /// The child's exit code and output, stdin delivered; one that runs too long is ended with no
    /// code (Node's `exit null`); one that does not start is -1.
    #[tokio::test]
    async fn a_child_gets_stdin_and_one_running_too_long_is_ended() {
        let cwd = std::env::temp_dir();
        let s = |v: &[&str]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        #[cfg(windows)]
        let (cmd, echo, exit3, slow) = (
            PathBuf::from(std::env::var("ComSpec").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".into())),
            s(&["/d", "/c", "sort"]),
            s(&["/d", "/c", "exit", "3"]),
            s(&["/d", "/c", "ping", "-n", "30", "127.0.0.1"]),
        );
        #[cfg(not(windows))]
        let (cmd, echo, exit3, slow) = (PathBuf::from("/bin/sh"), s(&["-c", "cat"]), s(&["-c", "exit 3"]), s(&["-c", "sleep 30"]));
        let none = Vec::new();
        let echoed = run(&cmd, &echo, &cwd, "Reply with exactly: OK", Duration::from_secs(20), &none).await;
        assert_eq!((echoed.code, echoed.stdout.trim()), (Some(0), "Reply with exactly: OK"));
        let failed = run(&cmd, &exit3, &cwd, "", Duration::from_secs(20), &none).await;
        assert_eq!(failed.code, Some(3));
        let started = std::time::Instant::now();
        let slow = run(&cmd, &slow, &cwd, "", Duration::from_millis(500), &none).await;
        assert_eq!(slow.code, None);
        assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
        let missing = run(&cwd.join("no-such-tool.exe"), &[], &cwd, "", Duration::from_secs(5), &none).await;
        assert_eq!(missing.code, Some(-1));
    }

    /// The changes reach the child: a value is set, `None` is removed though the parent has it,
    /// and stderr is kept apart from stdout.
    #[tokio::test]
    async fn a_child_gets_the_environment_changes_and_its_stderr_is_kept() {
        let cwd = std::env::temp_dir();
        let s = |v: &[&str]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        // A variable the parent always has, removed: PATH on Windows; HOME on Unix, where sh
        // would supply a default PATH of its own.
        #[cfg(windows)]
        let (cmd, args, removed) = (
            PathBuf::from(std::env::var("ComSpec").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".into())),
            s(&["/d", "/c", "echo [%ADMISSION_TEST_SET%][%PATH%]& echo Error: on stderr 1>&2"]),
            "PATH",
        );
        #[cfg(not(windows))]
        let (cmd, args, removed) = (PathBuf::from("/bin/sh"), s(&["-c", "echo \"[$ADMISSION_TEST_SET][${HOME-unset}]\"; echo 'Error: on stderr' >&2"]), "HOME");
        let env: EnvChanges = vec![("ADMISSION_TEST_SET", Some("given".into())), (removed, None)];
        let r = run(&cmd, &args, &cwd, "", Duration::from_secs(20), &env).await;
        assert_eq!(r.code, Some(0));
        #[cfg(windows)]
        assert_eq!(r.stdout.trim(), "[given][%PATH%]");
        #[cfg(not(windows))]
        assert_eq!(r.stdout.trim(), "[given][unset]");
        assert_eq!(r.stderr.trim(), "Error: on stderr");
    }

    /// A probe runs as a lane does: the install's profile, the client key, nothing of the
    /// caller's own session or credentials.
    #[test]
    fn a_probe_gets_the_lane_environment() {
        let root = Path::new("/srv/pool");
        let get = |env: &EnvChanges, name: &str| env.iter().find(|(n, _)| *n == name).map(|(_, v)| v.clone());
        let codex = lane_env(root, "codex", "client-key", 8317);
        assert_eq!(get(&codex, "CODEX_HOME"), Some(Some(root.join("profiles").join("codex").to_string_lossy().into_owned())));
        assert_eq!(get(&codex, "AGENT_POOL_API_KEY"), Some(Some("client-key".into())));
        for cleared in ["OPENAI_API_KEY", "CODEX_ACCESS_TOKEN", "CODEX_THREAD_ID", "CODEX_SESSION_ID"] {
            assert_eq!(get(&codex, cleared), Some(None), "{cleared}");
        }
        assert_eq!(get(&codex, "ANTHROPIC_BASE_URL"), None);
        let claude = lane_env(root, "claude", "client-key", 9001);
        assert_eq!(get(&claude, "CLAUDE_CONFIG_DIR"), Some(Some(root.join("profiles").join("claude").to_string_lossy().into_owned())));
        assert_eq!(get(&claude, "ANTHROPIC_BASE_URL"), Some(Some("http://127.0.0.1:9001".into())));
        assert_eq!(get(&claude, "ANTHROPIC_AUTH_TOKEN"), Some(Some("client-key".into())));
        assert_eq!(get(&claude, "ANTHROPIC_API_KEY"), Some(None));
        assert_eq!(get(&claude, "CLAUDE_CODE_OAUTH_TOKEN"), Some(None));
        assert_eq!(get(&claude, "CODEX_HOME"), None);
    }

    /// The proxy stamps its log in this host's local time: a request stamped now is found inside
    /// a probe window around now, whatever zone the host runs in (UTC on the Linux host).
    #[test]
    fn routing_evidence_reads_the_log_in_the_hosts_time() {
        let now = chrono::Local::now();
        let at = |t: chrono::DateTime<chrono::Local>| t.format("%Y-%m-%d %H:%M:%S").to_string();
        let log = format!(
            "[{s}] [ab12cd34] [info ] [selector.go:1107] session-affinity: cache miss, new binding | session=codex:01... auth=codex-a.json provider=mixed model=gpt-6.2-sol\n\
             [{s}] [ab12cd34] [info ] [gin_logger.go:103] 200 |  2.1s |  127.0.0.1 | POST \"/v1/responses\"\n",
            s = at(now)
        );
        let ms = now.timestamp_millis() as f64;
        let routed = registry::pool_routing(&log, "gpt-6.2-sol", ms - 5000.0, ms + 5000.0, host_local_ms);
        assert_eq!(routed, json!({ "account": "codex-a.json", "requestId": "ab12cd34" }));
        // The same lines read six hours away from the window are not evidence.
        assert!(registry::pool_routing(&log, "gpt-6.2-sol", ms + 6.0 * 3_600_000.0, ms + 6.0 * 3_600_000.0 + 5000.0, host_local_ms).is_null());
        assert!((host_local_ms(&at(now).replacen(' ', "T", 1)) - ms).abs() < 1000.0);
        assert!(host_local_ms("not a stamp").is_nan());
    }

    /// What 2026-12-09's failures said, as their reasons now carry it.
    #[test]
    fn a_failure_says_what_the_tool_said() {
        assert_eq!(failure_detail("", "Error: Model provider `account_pool` not found\n").as_deref(), Some("Error: Model provider `account_pool` not found"));
        assert_eq!(failure_detail("", "warning: one\nError: the cause\nhint: try again\n").as_deref(), Some("Error: the cause"));
        assert_eq!(failure_detail("", "\nsomething broke\n\n").as_deref(), Some("something broke"));
        let claude = r#"{"type":"result","is_error":true,"api_error":"no_credential","result":"Not logged in · Please run /login"}"#;
        assert_eq!(failure_detail(claude, "").as_deref(), Some("Not logged in · Please run /login"));
        assert_eq!(failure_detail("not json", ""), None);
        assert_eq!(failure_detail("", &"x".repeat(500)).map(|d| d.chars().count()), Some(200));
    }

    #[cfg(windows)]
    #[test]
    fn a_tool_is_found_as_an_exe_on_path_only() {
        assert!(resolve_exe("cmd").is_ok_and(|p| p.file_name().is_some_and(|n| n.eq_ignore_ascii_case("cmd.exe"))));
        assert_eq!(resolve_exe("no-such-tool-here").unwrap_err(), "no native no-such-tool-here.exe on PATH");
    }

    #[cfg(unix)]
    #[test]
    fn a_tool_is_found_as_an_executable_file_on_path_only() {
        assert!(resolve_exe("sh").is_ok_and(|p| p.is_absolute() && p.file_name().is_some_and(|n| n == "sh")));
        assert_eq!(resolve_exe("no-such-tool-here").unwrap_err(), "no native no-such-tool-here on PATH");
    }

    #[test]
    fn a_probes_directory_is_removed_after() {
        let s = Scratch::new().unwrap();
        let dir = s.0.clone();
        std::fs::write(dir.join("left.txt"), "x").unwrap();
        assert!(dir.file_name().unwrap().to_string_lossy().starts_with("model-admission-"));
        drop(s);
        assert!(!dir.exists());
    }
}
