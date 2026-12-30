//! `update`: moves this machine's splitter to the client build its pool approved. The manifest's
//! signature and the build's hash are checked before anything changes; the running build stays
//! on disk, and comes back when the new one does not answer.
//!
//! The splitter installs an approved build by itself ([`keep`]), also while sessions work: they
//! reconnect. The restart waits a few minutes at most for a moment between model requests ([`gap`]).
//! With `"autoUpdate": false` in `splitter.json` the splitter only tells the user.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use super::{private, service, skill};
use crate::client_release::{self, Build, MAX_MANIFEST, Manifest};
use crate::live::machine;

const PLATFORM: &str = if cfg!(windows) {
    "windows-x64"
} else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    "linux-x64"
} else {
    "unsupported"
};
const PROGRAM: &str = if cfg!(windows) { "pools-rs.exe" } else { "pools-rs" };
const STATUS: &str = "client-update.json";
/// The approved release that a build installed with `--version` stands in for: it is not installed by itself.
const HELD: &str = "client-update-held.json";
const USAGE: &str = "usage: update [<client-dir>] [--check | --auto | --version <release>]";
/// The first look for a new build after a start, how often there is one, and how soon it tries again
/// after an error.
const FIRST: Duration = Duration::from_secs(60);
const EVERY: Duration = Duration::from_secs(15 * 60);
const AGAIN: Duration = Duration::from_secs(60);
/// How long a restart waits for a moment without a model request, and how often it asks. A session
/// whose request is cut sends it again, so this only saves the work of the first try.
const PATIENCE: Duration = Duration::from_secs(5 * 60);
const ASK: Duration = Duration::from_millis(250);
/// A build that did not start is tried again after this.
const RETRY_MS: f64 = 24.0 * 3_600_000.0;

fn invalid(message: impl Into<String>) -> std::io::Error {
    std::io::Error::other(message.into())
}

/// `pools-rs.exe` has no console of its own. Run by hand it writes to the caller's; output that
/// is already redirected or piped is left alone.
pub fn attach_console() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE};
        // SAFETY: neither call takes a pointer; a failure leaves the process without a console.
        unsafe {
            if GetStdHandle(STD_OUTPUT_HANDLE).is_null() {
                AttachConsole(ATTACH_PARENT_PROCESS);
            }
        }
    }
}

/// The release the pool approved, or `version`, checked. `None` when the pool has none.
async fn offered(profile: &Path, version: Option<&str>) -> std::io::Result<Option<Manifest>> {
    let path = version.map_or_else(|| "/v1/agent-pools/client".to_string(), |v| format!("/v1/agent-pools/client/{v}"));
    let bytes = match super::models::pool_get(profile, &path, 2 * MAX_MANIFEST, Duration::from_secs(30)).await? {
        (200, bytes) => bytes,
        (404, _) => return Ok(None),
        (status, _) => return Err(invalid(format!("The pool answered HTTP {status} for its client release"))),
    };
    opened(&bytes, version).map(Some)
}

fn opened(envelope: &[u8], version: Option<&str>) -> std::io::Result<Manifest> {
    let v: Value = serde_json::from_slice(envelope).map_err(|_| invalid("Invalid client release answer"))?;
    let manifest = client_release::open(v["manifest"].as_str().unwrap_or_default(), v["signature"].as_str().unwrap_or_default())?;
    // The version outside the signature is only a label; a requested one must be the signed one.
    if version.is_some_and(|want| want != manifest.version) {
        return Err(invalid(format!("The pool answered with {} instead", manifest.version)));
    }
    Ok(manifest)
}

fn build(manifest: &Manifest) -> std::io::Result<&Build> {
    manifest.builds.get(PLATFORM).ok_or_else(|| invalid(format!("{} has no {PLATFORM} build", manifest.version)))
}

fn hash_of(path: &Path) -> Option<String> {
    std::fs::read(path).ok().map(|b| client_release::sha256(&b))
}

/// The build in `<client>/bin/<sha256>/`, as the installer lays it out.
async fn stage(profile: &Path, manifest: &Manifest) -> std::io::Result<PathBuf> {
    let build = build(manifest)?;
    let dir = profile.join("bin").join(&build.sha256);
    let exe = dir.join(PROGRAM);
    if hash_of(&exe).as_ref() == Some(&build.sha256) {
        return Ok(exe);
    }
    let path = format!("/v1/agent-pools/client/{}/{}", manifest.version, build.file);
    let limit = usize::try_from(build.size).map_err(|_| invalid("Invalid build size"))?;
    let (status, bytes) = super::models::pool_get(profile, &path, limit, Duration::from_secs(900)).await?;
    if status != 200 {
        return Err(invalid(format!("The pool answered HTTP {status} for {}", build.file)));
    }
    build.check(&bytes)?;
    std::fs::create_dir_all(&dir)?;
    private::write_program(&exe, &bytes)?;
    Ok(exe)
}

/// What a switch needs of the machine.
trait Machine {
    /// Makes the startup task run `exe` and restarts it.
    async fn run(&self, exe: &Path) -> std::io::Result<()>;
    /// Whether `exe` is the splitter now answering, and it reaches the pool.
    async fn verify(&self, exe: &Path) -> std::io::Result<()>;
}

/// Runs `new` in place of `old`; when it does not come up, `old` runs again.
async fn switch(machine: &impl Machine, old: &Path, new: &Path) -> std::io::Result<()> {
    let failed = match machine.run(new).await {
        Ok(()) => match machine.verify(new).await {
            Ok(()) => return Ok(()),
            Err(e) => e,
        },
        Err(e) => e,
    };
    let back = match machine.run(old).await {
        Ok(()) => machine.verify(old).await,
        Err(e) => Err(e),
    };
    Err(match back {
        Ok(()) => invalid(format!("The new build did not start ({failed}); the previous one is running again")),
        Err(e) => invalid(format!("The new build did not start ({failed}), and neither did the previous one ({e}): {}", old.display())),
    })
}

/// The scheduled task that starts the splitter for one client directory; on Linux the systemd unit,
/// with its file as `path`.
struct Task {
    profile: PathBuf,
    port: u16,
    name: String,
    path: String,
    exe: PathBuf,
}

/// Runs a Windows PowerShell script (Task Scheduler's cmdlets), its values passed as environment
/// variables so none is parsed as script.
async fn powershell(script: &str, values: &[(&str, &str)]) -> std::io::Result<String> {
    let mut cmd = tokio::process::Command::new("powershell.exe");
    let script = format!("$ErrorActionPreference='Stop'; $ProgressPreference='SilentlyContinue'; [Console]::OutputEncoding=[Text.Encoding]::UTF8; {script}");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]).stdin(std::process::Stdio::null()).kill_on_drop(true);
    // PowerShell 7's module path, inherited, would shadow Windows PowerShell's own modules.
    cmd.env_remove("PSModulePath");
    cmd.envs(values.iter().copied());
    machine::hide_window(&mut cmd);
    let out = tokio::time::timeout(Duration::from_secs(60), cmd.output()).await.map_err(|_| invalid("Task Scheduler did not answer"))??;
    if !out.status.success() {
        let error = String::from_utf8_lossy(&out.stderr);
        return Err(invalid(format!("Task Scheduler: {}", error.lines().next().unwrap_or("failed").trim())));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

impl Task {
    async fn find(profile: &Path, port: u16) -> std::io::Result<Task> {
        if !cfg!(windows) {
            let unit = service::find(profile)?;
            return Ok(Task { profile: profile.into(), port, name: unit.name, path: unit.file.to_string_lossy().into_owned(), exe: unit.exe });
        }
        let found = powershell(
            "$t=@(Get-ScheduledTask | Where-Object { $_.Actions.Count -eq 1 -and $_.Actions[0].Arguments -eq $env:AP_ARGUMENTS }); \
             ConvertTo-Json -Compress -InputObject @($t | ForEach-Object { @{ name=$_.TaskName; path=$_.TaskPath; exe=$_.Actions[0].Execute } })",
            &[("AP_ARGUMENTS", &format!("serve-claude-split \"{}\"", profile.display()))],
        )
        .await?;
        let tasks: Vec<Value> = serde_json::from_str(&found).map_err(|_| invalid("Task Scheduler gave no task list"))?;
        let [task] = tasks.as_slice() else {
            return Err(invalid(format!("{} scheduled tasks start the splitter for {}; expected one", tasks.len(), profile.display())));
        };
        let text = |key: &str| task[key].as_str().unwrap_or_default().to_string();
        Ok(Task { profile: profile.into(), port, name: text("name"), path: text("path"), exe: text("exe").trim_matches('"').into() })
    }

    /// The program listening on the splitter's port.
    async fn listening(&self) -> Option<PathBuf> {
        let owner = machine::port_owner(self.port).await.ok().flatten()?;
        owner["ExecutablePath"].as_str().map(PathBuf::from)
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

impl Machine for Task {
    async fn run(&self, exe: &Path) -> std::io::Result<()> {
        if !cfg!(windows) {
            return service::run(&self.profile, &self.name, Path::new(&self.path), exe).await;
        }
        let exe = exe.to_string_lossy();
        let values = [("AP_TASK", self.name.as_str()), ("AP_PATH", self.path.as_str()), ("AP_EXE", &*exe)];
        powershell(
            "$t=Get-ScheduledTask -TaskName $env:AP_TASK -TaskPath $env:AP_PATH; $a=$t.Actions[0]; $a.Execute=$env:AP_EXE; \
             Set-ScheduledTask -TaskName $env:AP_TASK -TaskPath $env:AP_PATH -Action $a | Out-Null; \
             Stop-ScheduledTask -TaskName $env:AP_TASK -TaskPath $env:AP_PATH",
            &values,
        )
        .await?;
        for _ in 0..60 {
            if machine::port_free(self.port).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        powershell("Start-ScheduledTask -TaskName $env:AP_TASK -TaskPath $env:AP_PATH", &values).await.map(drop)
    }

    async fn verify(&self, exe: &Path) -> std::io::Result<()> {
        let key = super::proxy_key(&self.profile, false)?;
        let mut last = invalid("it never listened");
        for _ in 0..30 {
            if self.listening().await.is_some_and(|p| same_file(&p, exe)) {
                match super::check(&self.profile, self.port, &key).await {
                    Ok(()) => return Ok(()),
                    Err(e) => last = e,
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Err(last)
    }
}

/// Whether `exe` is the splitter that answers for `profile`, and it reaches the pool.
pub(super) async fn answers(profile: &Path, exe: &Path) -> std::io::Result<()> {
    let port = super::config(profile)?["port"].as_u64().unwrap() as u16;
    Task { profile: profile.into(), port, name: String::new(), path: String::new(), exe: exe.into() }.verify(exe).await
}

#[derive(Debug, Default, PartialEq)]
struct Options {
    profile: Option<PathBuf>,
    check: bool,
    /// Started by the splitter: between model requests where possible, and with a notification of a failure.
    auto: bool,
    version: Option<String>,
}

fn options(args: &[String]) -> std::io::Result<Options> {
    let mut o = Options::default();
    let mut args = args.iter();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--check" => o.check = true,
            "--auto" => o.auto = true,
            "--version" => o.version = Some(args.next().filter(|v| pools_gateway::client_release::name_ok(v)).ok_or_else(|| invalid(USAGE))?.clone()),
            a if !a.starts_with('-') && o.profile.is_none() => o.profile = Some(a.into()),
            _ => return Err(invalid(USAGE)),
        }
    }
    if o.auto && (o.check || o.version.is_some()) {
        return Err(invalid(USAGE));
    }
    Ok(o)
}

pub async fn command(args: &[String]) -> std::io::Result<()> {
    let o = options(args)?;
    if !cfg!(any(windows, target_os = "linux")) {
        return Err(invalid("update supports the Windows and Linux clients only"));
    }
    // Started by the splitter, this has its task's priority, below normal, and so does each PowerShell
    // it starts. On a busy machine one then took 107 s, not 4, which is past its limit.
    crate::live::normal_priority();
    let profile = match o.profile {
        Some(p) => std::path::absolute(p)?,
        None => skill::home().ok_or_else(|| invalid(USAGE))?.join(".agent-pools").join("claude-split"),
    };
    let config = super::config(&profile).map_err(|e| invalid(format!("{}: {e}", profile.display())))?;
    let port = config["port"].as_u64().unwrap() as u16;
    let Some(manifest) = offered(&profile, o.version.as_deref()).await? else {
        return Err(invalid(o.version.map_or("The pool has not approved a client release".into(), |v| format!("The pool does not have {v}"))));
    };
    let wanted = &build(&manifest)?.sha256;
    let task = Task::find(&profile, port).await?;
    let running = task.listening().await;
    if hash_of(&task.exe).as_ref() == Some(wanted) && running.is_some_and(|p| same_file(&p, &task.exe)) {
        println!("Up to date: {}", manifest.version);
        if !o.check {
            hold(&profile, o.version.is_some()).await;
        }
        return Ok(());
    }
    println!("{} is offered; '{}' runs {}", manifest.version, task.name, task.exe.display());
    if o.check {
        println!("Run update without --check to install it. That restarts the splitter and interrupts Claude sessions using it.");
        return Ok(());
    }
    let exe = stage(&profile, &manifest).await?;
    if o.auto {
        let key = super::proxy_key(&profile, false)?;
        // A splitter that does not answer has nothing to wait for.
        gap(async || super::health(port, &key).await.is_ok_and(|h| h["inferring"] == true), PATIENCE).await;
        // Written first: a build that takes this process down with it is not tried again at once either.
        private::write(&profile.join(STATUS), json!({"available":manifest.version,"sha256":wanted,"attemptedAt":pool_core::js::iso(crate::watch::now_ms())}).to_string().as_bytes())?;
    }
    println!("Signature and hash verified; restarting the splitter on {}", exe.display());
    let result = switch(&task, &task.exe, &exe).await;
    let error = result.as_ref().err().map(ToString::to_string);
    super::log(&profile, json!({"route":"client-update","version":manifest.version,"auto":o.auto,"error":error}));
    if let Some(error) = error.filter(|_| o.auto) {
        let _ = crate::live::notify::toast("Agent Pools client update failed", &format!("{}: {error}", manifest.version)).await;
    }
    result?;
    println!("Updated to {}", manifest.version);
    hold(&profile, o.version.is_some()).await;
    prune(&profile.join("bin"), &[&task.exe, &exe]);
    // The new build writes its own idea of the picker and agents, where they are managed.
    if let Some(directory) = super::models::managed_directory(&profile) {
        let mut cmd = tokio::process::Command::new(&exe);
        cmd.args(["claude-models", "configure"]).arg(&profile).arg(directory).stdin(std::process::Stdio::null());
        machine::hide_window(&mut cmd);
        let out = cmd.output().await?;
        if !out.status.success() {
            return Err(invalid(format!("The new build is running, but the model picker was left as it was: {}", String::from_utf8_lossy(&out.stderr).trim())));
        }
        println!("Model picker and agents refreshed; restart Claude Code to see them.");
    }
    Ok(())
}

/// Returns once `busy` says no, or after `patience`.
async fn gap(busy: impl AsyncFn() -> bool, patience: Duration) {
    let free = async {
        while busy().await {
            tokio::time::sleep(ASK).await;
        }
    };
    let _ = tokio::time::timeout(patience, free).await;
}

/// After `update --version`, keeps that build until the pool approves another release than it does
/// now; after any other update, ends that.
async fn hold(profile: &Path, chosen: bool) {
    let file = profile.join(HELD);
    if !chosen {
        let _ = std::fs::remove_file(file);
    } else if let Ok(Some(approved)) = offered(profile, None).await {
        let _ = private::write(&file, json!({"instead":approved.version}).to_string().as_bytes());
    }
}

/// Whether a process runs from `dir`: a conversation's tools or a Remote Control server of an earlier
/// build. Windows refuses to remove such a build by itself.
fn in_use(dir: &Path) -> bool {
    let Ok(dir) = std::fs::canonicalize(dir) else { return false };
    let processes = if cfg!(target_os = "linux") { std::fs::read_dir("/proc").ok() } else { None };
    processes.into_iter().flatten().flatten().any(|p| std::fs::read_link(p.path().join("exe")).is_ok_and(|exe| exe.starts_with(&dir)))
}

/// Removes the builds in `bin` other than `keep`'s and those that still run.
fn prune(bin: &Path, keep: &[&Path]) {
    for dir in std::fs::read_dir(bin).into_iter().flatten().flatten() {
        let name = dir.file_name().to_string_lossy().into_owned();
        let build = name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit());
        if build && !keep.iter().any(|exe| exe.parent().is_some_and(|p| same_file(p, &dir.path()))) && !in_use(&dir.path()) {
            let _ = std::fs::remove_dir_all(dir.path());
        }
    }
}

/// Whether this process is a splitter with its own task, not one the pool service hosts.
pub(super) fn standalone() -> bool {
    std::env::args().nth(1).as_deref() == Some("serve-claude-split")
}

/// `<client>/update.cmd` (`update.sh` on Linux), `bridge` for the apps' MCP settings `bridge-hook` for their
/// hooks, `bridge-wake` for the end of a Codex thread's background command and `pool` for the pool's data: commands by a
/// name that stays the same as builds come and go. A batch file also waits for the windowless program, which a prompt does not.
pub(super) fn write_launchers(profile: &Path) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    for (name, command) in [("update", "update"), ("bridge", "bridge mcp"), ("bridge-hook", "bridge hook"), ("bridge-wake", "bridge wake"), ("pool", "pool-data")] {
        let text = if cfg!(windows) { launcher(profile, &exe, command) } else { script(profile, &exe, command) };
        let file = launcher_file(profile, name);
        if !std::fs::read_to_string(&file).is_ok_and(|now| now == text) {
            private::write_program(&file, text.as_bytes())?;
        }
    }
    Ok(())
}

/// Where [`write_launchers`] puts the command `name`.
pub(super) fn launcher_file(profile: &Path, name: &str) -> PathBuf {
    profile.join(format!("{name}.{}", if cfg!(windows) { "cmd" } else { "sh" }))
}

fn script(profile: &Path, exe: &Path, command: &str) -> String {
    let quoted = |p: &Path| format!("'{}'", p.to_string_lossy().replace('\'', r"'\''"));
    format!("#!/bin/sh\nexec {} {command} {} \"$@\"\n", quoted(exe), quoted(profile))
}

fn launcher(profile: &Path, exe: &Path, command: &str) -> String {
    // Relative to the file where it can be, so the client's own path needs no code page.
    let exe = match exe.strip_prefix(profile) {
        Ok(inside) => format!("%~dp0{}", inside.display()),
        Err(_) => exe.display().to_string().replace('%', "%%"),
    };
    // One line that ends the script: the restarted splitter rewrites this file while it runs.
    // A bare `exit /b` would answer 0 for a failed update.
    format!("@\"{exe}\" {command} \"%~dp0.\" %* && exit /b 0 || exit /b 1\r\n")
}

/// Installs each release the pool approves, for as long as the splitter runs.
pub(super) async fn keep(profile: &Path) {
    // The file is read once: a build is never replaced in place.
    let Some(running) = std::env::current_exe().ok().and_then(|exe| hash_of(&exe)) else { return std::future::pending().await };
    let mut last: Option<String> = None;
    tokio::time::sleep(FIRST).await;
    loop {
        let (state, pause) = match look(profile, &running).await {
            Ok(step) => step,
            Err(e) => (format!("error: {e}"), AGAIN),
        };
        // A change of state once, not every pass.
        if last.as_ref() != Some(&state) {
            super::log(profile, json!({"route":"client-update-check","state":state}));
            last = Some(state);
        }
        tokio::time::sleep(pause).await;
    }
}

/// One pass of [`keep`]: what it found, and how long until the next.
async fn look(profile: &Path, running: &str) -> std::io::Result<(String, Duration)> {
    let status = profile.join(STATUS);
    let Some(manifest) = offered(profile, None).await? else { return Ok(("nothing approved".into(), EVERY)) };
    let version = &manifest.version;
    let sha256 = &build(&manifest)?.sha256;
    if sha256 == running {
        let _ = std::fs::remove_file(status);
        return Ok((format!("{version} runs"), EVERY));
    }
    let known = crate::live::read_json(&status).ok().filter(|s| s["available"] == version.as_str());
    if known.is_none() {
        private::write(&status, json!({"available":version,"sha256":sha256,"running":running}).to_string().as_bytes())?;
    }
    if super::config(profile)?["autoUpdate"] == false {
        if known.is_none() {
            let command = launcher_file(profile, "update");
            let toast = crate::live::notify::toast("Agent Pools client update", &format!("{version} is approved. Run {} when Claude is idle.", command.display())).await;
            super::log(profile, json!({"route":"client-update-available","version":version,"toastError":toast.err()}));
        }
        return Ok((format!("{version} is the user's to install"), EVERY));
    }
    if crate::live::read_json(&profile.join(HELD)).is_ok_and(|h| h["instead"] == version.as_str()) {
        return Ok((format!("a build chosen by hand runs instead of {version}"), EVERY));
    }
    if known.is_some_and(|s| tried(&s, crate::watch::now_ms())) {
        return Ok((format!("{version} did not start; tried again after a day"), EVERY));
    }
    stage(profile, &manifest).await?;
    super::log(profile, json!({"route":"client-update-start","version":version}));
    install(profile).await?;
    Ok((format!("the installer of {version} left this build running"), EVERY))
}

/// Whether the build in `status` was tried within the last day.
fn tried(status: &Value, now: f64) -> bool {
    let at = pool_core::js::date_parse_value(status.get("attemptedAt"));
    at.is_finite() && now - at < RETRY_MS
}

/// Runs `update --auto` in a process of its own, in no job of the splitter's: it restarts the
/// splitter and outlives it. This returns only when it left the splitter running.
async fn install(profile: &Path) -> std::io::Result<()> {
    let mut cmd = tokio::process::Command::new(std::env::current_exe()?);
    cmd.arg("update").arg(profile).arg("--auto").kill_on_drop(false);
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(machine::CREATE_NO_WINDOW | machine::CREATE_NEW_PROCESS_GROUP);
    #[cfg(unix)]
    cmd.process_group(0);
    let status = cmd.spawn()?.wait().await?;
    if status.success() { Ok(()) } else { Err(invalid("the installer failed")) }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A machine on which only the listed programs come up.
    struct Fake {
        good: &'static [&'static str],
        ran: Mutex<Vec<PathBuf>>,
    }

    impl Machine for Fake {
        async fn run(&self, exe: &Path) -> std::io::Result<()> {
            self.ran.lock().unwrap().push(exe.into());
            Ok(())
        }
        async fn verify(&self, exe: &Path) -> std::io::Result<()> {
            assert_eq!(self.ran.lock().unwrap().last().map(PathBuf::as_path), Some(exe));
            if self.good.iter().any(|g| Path::new(g) == exe) { Ok(()) } else { Err(invalid("silent")) }
        }
    }

    async fn switched(good: &'static [&'static str]) -> (Result<(), String>, Vec<PathBuf>) {
        let fake = Fake { good, ran: Mutex::default() };
        let result = switch(&fake, Path::new("old"), Path::new("new")).await.map_err(|e| e.to_string());
        (result, fake.ran.into_inner().unwrap())
    }

    #[tokio::test]
    async fn a_build_that_does_not_answer_gives_way_to_the_previous_one() {
        assert_eq!(switched(&["old", "new"]).await, (Ok(()), vec!["new".into()]));
        let (result, ran) = switched(&["old"]).await;
        assert!(result.unwrap_err().contains("previous one is running again"));
        assert_eq!(ran, [PathBuf::from("new"), "old".into()]);
        let (result, _) = switched(&[]).await;
        assert!(result.unwrap_err().contains("neither did the previous one"));
    }

    #[test]
    fn an_unsigned_answer_is_refused() {
        let manifest = json!({"schema":"agent-pools-client/v1","version":"client-a","builds":{}}).to_string();
        for signature in ["", "AAAA"] {
            let envelope = json!({"version":"client-a","manifest":manifest,"signature":signature}).to_string();
            assert!(opened(envelope.as_bytes(), None).is_err());
        }
        assert!(opened(b"{}", None).is_err());
    }

    #[test]
    fn arguments() {
        let parse = |a: &[&str]| options(&a.iter().map(ToString::to_string).collect::<Vec<_>>());
        assert_eq!(parse(&[]).unwrap(), Options::default());
        assert_eq!(parse(&["dir", "--check", "--version", "client-a"]).unwrap(), Options { profile: Some("dir".into()), check: true, version: Some("client-a".into()), ..Default::default() });
        assert_eq!(parse(&["dir", "--auto"]).unwrap(), Options { profile: Some("dir".into()), auto: true, ..Default::default() });
        for bad in [&["--version"][..], &["--version", "../x"], &["a", "b"], &["--force"], &["--auto", "--check"], &["--auto", "--version", "client-a"]] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn a_restart_waits_for_a_gap_between_requests_but_not_for_long() {
        let asked = Mutex::new(0);
        let busy_twice = async || {
            *asked.lock().unwrap() += 1;
            *asked.lock().unwrap() <= 2
        };
        gap(busy_twice, Duration::from_secs(60)).await;
        assert_eq!(*asked.lock().unwrap(), 3);
        // Requests without a gap hold it up only this long.
        let limit = Duration::from_secs(30);
        tokio::time::timeout(limit, gap(async || true, Duration::from_millis(600))).await.unwrap();
    }

    #[test]
    fn a_build_that_did_not_start_is_left_alone_for_a_day() {
        let now = 1_798_380_000_000.0;
        let status = json!({"available":"client-a","attemptedAt":pool_core::js::iso(now)});
        assert!(tried(&status, now + 60_000.0));
        assert!(!tried(&status, now + RETRY_MS));
        assert!(!tried(&json!({"available":"client-a"}), now));
    }

    #[test]
    fn only_other_builds_are_removed() {
        let bin = std::env::temp_dir().join(format!("client-prune-{}", uuid::Uuid::new_v4().simple()));
        let exe = |c: &str| bin.join(c.repeat(64)).join("pools-rs.exe");
        for file in [exe("a"), exe("b"), exe("c"), bin.join("mine").join("notes.txt")] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "x").unwrap();
        }
        prune(&bin, &[&exe("b"), &exe("c")]);
        assert_eq!((exe("a").exists(), exe("b").exists(), exe("c").exists(), bin.join("mine").join("notes.txt").exists()), (false, true, true, true));
        std::fs::remove_dir_all(bin).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_script_runs_its_build_with_the_client_directory_and_the_callers_arguments() {
        use std::os::unix::fs::PermissionsExt;
        let profile = std::env::temp_dir().join(format!("client's {}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&profile).unwrap();
        let file = launcher_file(&profile, "update");
        private::write_program(&file, script(&profile, Path::new("/bin/echo"), "update").as_bytes()).unwrap();
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o700);
        let out = std::process::Command::new(&file).args(["--check", "a b"]).output().unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), format!("update {} --check a b\n", profile.display()));
        std::fs::remove_dir_all(profile).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn the_launcher_names_a_build_inside_the_client_directory_relatively() {
        let profile = Path::new(r"C:\Users\x\client");
        assert_eq!(launcher(profile, &profile.join(r"bin\ab\pools-rs.exe"), "update"), "@\"%~dp0bin\\ab\\pools-rs.exe\" update \"%~dp0.\" %* && exit /b 0 || exit /b 1\r\n");
        assert_eq!(launcher(profile, Path::new(r"D:\100%\pools-rs.exe"), "update"), "@\"D:\\100%%\\pools-rs.exe\" update \"%~dp0.\" %* && exit /b 0 || exit /b 1\r\n");
    }
}
