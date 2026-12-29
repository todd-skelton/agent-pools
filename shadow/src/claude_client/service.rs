//! `client-service`: the systemd user unit that runs this client on Linux, as a scheduled task does
//! on Windows. A stop ends only the splitter: the Remote Control servers it started, Codex's daemon, and
//! an update under way, go on (`KillMode=process`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{private, skill};

const NAME: &str = "agent-pools-client.service";
const USAGE: &str = "usage: client-service install|remove <client-dir>";

fn invalid(message: impl Into<String>) -> std::io::Error {
    std::io::Error::other(message.into())
}

pub(super) struct Unit {
    pub name: String,
    pub file: PathBuf,
    /// The build it starts.
    pub exe: PathBuf,
}

fn directory() -> std::io::Result<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    let config = config.or_else(|| Some(skill::home()?.join(".config"))).ok_or_else(|| invalid("HOME is not set"))?;
    Ok(config.join("systemd").join("user"))
}

/// `value` as one word of a unit file. systemd would expand a `$` in a command.
fn quoted(value: &str) -> std::io::Result<String> {
    if value.contains(|c: char| c.is_control() || c == '$') {
        return Err(invalid(format!("systemd cannot take this path: {value:?}")));
    }
    Ok(format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%")))
}

fn unquoted(word: &str) -> Option<PathBuf> {
    let inner = word.strip_prefix('"')?.strip_suffix('"')?;
    Some(inner.replace("%%", "%").replace("\\\"", "\"").replace("\\\\", "\\").into())
}

fn serves(profile: &Path) -> std::io::Result<String> {
    Ok(format!(" serve-claude-split {}", quoted(&profile.to_string_lossy())?))
}

fn start_line(profile: &Path, exe: &Path) -> std::io::Result<String> {
    Ok(format!("ExecStart={}{}", quoted(&exe.to_string_lossy())?, serves(profile)?))
}

/// The unit's text. Sessions started from a phone find their programs on `path`.
fn text(profile: &Path, exe: &Path, path: &str) -> std::io::Result<String> {
    Ok(format!(
        "[Unit]\nDescription=Agent Pools client\nStartLimitIntervalSec=0\n\n\
         [Service]\nType=exec\n{}\nEnvironment={}\nRestart=always\nRestartSec=5\nTimeoutStopSec=30\nKillMode=process\nOOMPolicy=continue\n\n\
         [Install]\nWantedBy=default.target\n",
        start_line(profile, exe)?,
        quoted(&format!("PATH={path}"))?,
    ))
}

/// The build that the unit `text` starts for `profile`, if it is that client's.
fn started_by(text: &str, serves: &str) -> Option<PathBuf> {
    text.lines().find_map(|l| unquoted(l.strip_prefix("ExecStart=")?.strip_suffix(serves)?))
}

fn find_in(directory: &Path, profile: &Path) -> std::io::Result<Option<Unit>> {
    let serves = serves(profile)?;
    let mut found = Vec::new();
    for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
        let file = entry.path();
        if file.extension().is_none_or(|e| e != "service") {
            continue;
        }
        if let Some(exe) = std::fs::read_to_string(&file).ok().and_then(|text| started_by(&text, &serves)) {
            found.push(Unit { name: entry.file_name().to_string_lossy().into_owned(), file, exe });
        }
    }
    if found.len() > 1 {
        return Err(invalid(format!("{} systemd units start the client for {}; expected one", found.len(), profile.display())));
    }
    Ok(found.pop())
}

pub(super) fn find(profile: &Path) -> std::io::Result<Unit> {
    find_in(&directory()?, profile)?.ok_or_else(|| invalid(format!("No systemd user unit starts the client for {}", profile.display())))
}

async fn systemctl(args: &[&str]) -> std::io::Result<()> {
    let mut cmd = tokio::process::Command::new("systemctl");
    cmd.arg("--user").args(args).stdin(std::process::Stdio::null()).kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(120), cmd.output()).await.map_err(|_| invalid("systemd did not answer"))??;
    if !out.status.success() {
        let error = String::from_utf8_lossy(&out.stderr);
        return Err(invalid(format!("systemctl --user {}: {}", args.join(" "), error.lines().next().unwrap_or("failed").trim())));
    }
    Ok(())
}

/// Has the unit start `exe`, and restarts it.
pub(super) async fn run(profile: &Path, name: &str, file: &Path, exe: &Path) -> std::io::Result<()> {
    let (text, serves, line) = (std::fs::read_to_string(file)?, serves(profile)?, start_line(profile, exe)?);
    let ours = |l: &str| l.starts_with("ExecStart=") && l.ends_with(&serves);
    let changed: String = text.lines().map(|l| if ours(l) { &line } else { l }).flat_map(|l| [l, "\n"]).collect();
    if changed != text {
        private::write(file, changed.as_bytes())?;
    }
    systemctl(&["daemon-reload"]).await?;
    systemctl(&["restart", name]).await
}

/// The installing shell's `PATH`, with the folder Claude's and Codex's own installers use.
fn search_path() -> std::io::Result<String> {
    let path = std::env::var("PATH").map_err(|_| invalid("PATH is not set"))?;
    let own = skill::home().ok_or_else(|| invalid("HOME is not set"))?.join(".local/bin");
    Ok(if std::env::split_paths(&path).any(|d| d == own) { path } else { format!("{}:{path}", own.display()) })
}

async fn install(profile: &Path) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    if !exe.starts_with(profile.join("bin")) {
        return Err(invalid("Run this from the build in the client directory's bin"));
    }
    let directory = directory()?;
    let (name, file) = match find_in(&directory, profile)? {
        Some(unit) => (unit.name, unit.file),
        None => {
            let file = directory.join(NAME);
            if file.exists() {
                return Err(invalid(format!("{} belongs to another client; left untouched", file.display())));
            }
            std::fs::create_dir_all(&directory)?;
            private::write(&file, text(profile, &exe, &search_path()?)?.as_bytes())?;
            (NAME.into(), file)
        }
    };
    run(profile, &name, &file, &exe).await?;
    systemctl(&["enable", &name]).await?;
    super::update::answers(profile, &exe).await?;
    println!("{name} runs the client.");
    Ok(())
}

async fn remove(profile: &Path) -> std::io::Result<()> {
    let Some(unit) = find_in(&directory()?, profile)? else {
        println!("No systemd user unit starts this client.");
        return Ok(());
    };
    systemctl(&["disable", &unit.name]).await?;
    // The Remote Control servers too: without the splitter their sessions reach no model. And Codex's
    // daemon, which nothing would keep up any more.
    let _ = systemctl(&["kill", &unit.name]).await;
    systemctl(&["stop", &unit.name]).await?;
    std::fs::remove_file(&unit.file)?;
    systemctl(&["daemon-reload"]).await?;
    println!("{} removed.", unit.name);
    Ok(())
}

pub async fn command(args: &[String]) -> std::io::Result<()> {
    if !cfg!(target_os = "linux") {
        return Err(invalid("client-service is for Linux; on Windows a scheduled task runs the client"));
    }
    let [action, profile] = args else { return Err(invalid(USAGE)) };
    let profile = std::path::absolute(profile)?;
    match action.as_str() {
        "install" => install(&profile).await,
        "remove" => remove(&profile).await,
        _ => Err(invalid(USAGE)),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_clients_unit_is_found_by_its_directory_and_names_its_build() {
        let root = std::env::temp_dir().join(format!("client-service-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let (one, two) = (Path::new("/home/a b/100%/client"), Path::new("/home/a b/100%/client2"));
        let exe = one.join("bin/ab/pools-rs");
        assert!(find_in(&root, one).unwrap().is_none());
        std::fs::write(root.join("mine.service"), "[Service]\nExecStart=/usr/bin/true\n").unwrap();
        std::fs::write(root.join("one.service"), text(one, &exe, "/usr/bin:/bin").unwrap()).unwrap();
        std::fs::write(root.join("two.service"), text(two, Path::new("/x/pools-rs"), "/bin").unwrap()).unwrap();
        let unit = find_in(&root, one).unwrap().unwrap();
        assert_eq!((unit.name.as_str(), unit.exe.as_path()), ("one.service", exe.as_path()));
        let written = std::fs::read_to_string(&unit.file).unwrap();
        assert!(written.contains("ExecStart=\"/home/a b/100%%/client/bin/ab/pools-rs\" serve-claude-split \"/home/a b/100%%/client\"\n"), "{written}");
        std::fs::copy(root.join("one.service"), root.join("again.service")).unwrap();
        assert!(find_in(&root, one).is_err());
        assert!(text(Path::new("/home/$x"), &exe, "/bin").is_err() && text(Path::new("/home/a\nb"), &exe, "/bin").is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
