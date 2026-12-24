//! `update`: moves this machine's splitter to the client build its pool approved. The manifest's
//! signature and the build's hash are checked before anything changes; the running build stays
//! on disk, and comes back when the new one does not answer.
//!
//! The splitter only tells the user about an approved build ([`notice`]). Installing restarts
//! it, which cuts the Claude sessions running through it, so that is the user's to start.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use super::private;
use crate::client_release::{self, Build, MAX_MANIFEST, Manifest};
use crate::live::machine;

const PLATFORM: &str = "windows-x64";
const STATUS: &str = "client-update.json";
const USAGE: &str = "usage: update [<client-dir>] [--check] [--version <release>]";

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

/// The build in `<client>/bin/<sha256>/pools-rs.exe`, as the installer lays it out.
async fn stage(profile: &Path, manifest: &Manifest) -> std::io::Result<PathBuf> {
    let build = build(manifest)?;
    let dir = profile.join("bin").join(&build.sha256);
    let exe = dir.join("pools-rs.exe");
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
    private::write(&exe, &bytes)?;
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

/// The scheduled task that starts the splitter for one client directory.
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

#[derive(Debug, Default, PartialEq)]
struct Options {
    profile: Option<PathBuf>,
    check: bool,
    version: Option<String>,
}

fn options(args: &[String]) -> std::io::Result<Options> {
    let mut o = Options::default();
    let mut args = args.iter();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--check" => o.check = true,
            "--version" => o.version = Some(args.next().filter(|v| pools_gateway::client_release::name_ok(v)).ok_or_else(|| invalid(USAGE))?.clone()),
            a if !a.starts_with('-') && o.profile.is_none() => o.profile = Some(a.into()),
            _ => return Err(invalid(USAGE)),
        }
    }
    Ok(o)
}

pub async fn command(args: &[String]) -> std::io::Result<()> {
    let o = options(args)?;
    if !cfg!(windows) {
        return Err(invalid("update supports the Windows client only"));
    }
    let profile = match o.profile {
        Some(p) => std::path::absolute(p)?,
        None => PathBuf::from(std::env::var_os("USERPROFILE").ok_or_else(|| invalid(USAGE))?).join(".agent-pools").join("claude-split"),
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
        return Ok(());
    }
    println!("{} is offered; '{}' runs {}", manifest.version, task.name, task.exe.display());
    if o.check {
        println!("Run update without --check to install it. That restarts the splitter and interrupts Claude sessions using it.");
        return Ok(());
    }
    let exe = stage(&profile, &manifest).await?;
    println!("Signature and hash verified; restarting the splitter on {}", exe.display());
    let result = switch(&task, &task.exe, &exe).await;
    super::log(&profile, json!({"route":"client-update","version":manifest.version,"error":result.as_ref().err().map(ToString::to_string)}));
    result?;
    println!("Updated to {}", manifest.version);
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

/// Whether this process is a splitter with its own task, not one the pool service hosts.
pub(super) fn standalone() -> bool {
    std::env::args().nth(1).as_deref() == Some("serve-claude-split")
}

/// `<client>/update.cmd`, `bridge.cmd` for the apps' MCP settings and `bridge-hook.cmd` for Codex's hooks: commands by a name that stays the
/// same as builds come and go. A batch file also waits for the windowless program, which a prompt does not.
pub(super) fn write_launchers(profile: &Path) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    for (name, command) in [("update.cmd", "update"), ("bridge.cmd", "bridge mcp"), ("bridge-hook.cmd", "bridge hook")] {
        let text = launcher(profile, &exe, command);
        let file = profile.join(name);
        if !std::fs::read_to_string(&file).is_ok_and(|now| now == text) {
            private::write(&file, text.as_bytes())?;
        }
    }
    Ok(())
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

/// Once per approved release that is not the running build (`running`, its hash): a line in the
/// splitter's log, `client-update.json` and a toast.
pub(super) async fn notice(profile: &Path, running: &str) {
    let status = profile.join(STATUS);
    let manifest = match offered(profile, None).await {
        Ok(Some(m)) => m,
        Ok(None) => return,
        Err(e) => return super::log(profile, json!({"route":"client-update-check","error":e.to_string()})),
    };
    let Ok(build) = build(&manifest) else { return };
    if build.sha256 == running {
        let _ = std::fs::remove_file(status);
        return;
    }
    if crate::live::read_json(&status).is_ok_and(|s| s["available"] == manifest.version.as_str()) {
        return;
    }
    let _ = private::write(&status, json!({"available":manifest.version,"sha256":build.sha256,"running":running}).to_string().as_bytes());
    let command = profile.join("update.cmd");
    let toast = crate::live::notify::toast("Agent Pools client update", &format!("{} is approved. Run {} when Claude is idle.", manifest.version, command.display())).await;
    super::log(profile, json!({"route":"client-update-available","version":manifest.version,"toastError":toast.err()}));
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
        assert_eq!(parse(&["dir", "--check", "--version", "client-a"]).unwrap(), Options { profile: Some("dir".into()), check: true, version: Some("client-a".into()) });
        for bad in [&["--version"][..], &["--version", "../x"], &["a", "b"], &["--force"]] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_launcher_names_a_build_inside_the_client_directory_relatively() {
        let profile = Path::new(r"C:\Users\x\client");
        assert_eq!(launcher(profile, &profile.join(r"bin\ab\pools-rs.exe"), "update"), "@\"%~dp0bin\\ab\\pools-rs.exe\" update \"%~dp0.\" %* && exit /b 0 || exit /b 1\r\n");
        assert_eq!(launcher(profile, Path::new(r"D:\100%\pools-rs.exe"), "update"), "@\"D:\\100%%\\pools-rs.exe\" update \"%~dp0.\" %* && exit /b 0 || exit /b 1\r\n");
    }
}
