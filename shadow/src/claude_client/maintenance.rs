//! Upkeep of the apps on this machine, so that no scheduled task of the user's own is needed for it:
//!
//! | `splitter.json` `maintenance` | Without it | Does |
//! |---|---|---|
//! | `updateApps` | on | once a day, `codex update` and `claude update` for the commands installed here |
//! | `keepChatGpt` | off | on Windows, opens the ChatGPT app again when it is gone: a phone reaches Codex through it |
//!
//! The settings are read on every pass, so a change needs no restart.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use super::{bridge, models, private, skill};
use crate::writer::io::now_ms;

/// Each app's last update: when, what came of it, and the version since.
const STATE: &str = "maintenance.json";
const FIRST: Duration = Duration::from_secs(2 * 60);
const EVERY: Duration = Duration::from_secs(5 * 60);
const HOUR_MS: f64 = 3_600_000.0;
/// Below a day, so that a machine that is on at the same hours each day is not late by one.
const AGAIN_MS: f64 = 20.0 * HOUR_MS;
const RETRY_MS: f64 = 4.0 * HOUR_MS;
const UPDATE: Duration = Duration::from_secs(15 * 60);
const VERSION: Duration = Duration::from_secs(60);
/// Claude's updater can leave every version it installed, each over 300 MB.
const VERSIONS_KEPT: usize = 3;
/// The ChatGPT app is gone for a moment when it updates or restarts itself.
const GONE: Duration = Duration::from_secs(20);
/// More starts than this in an hour are a crash loop.
const STARTS: usize = 3;
const USAGE: &str = "usage: maintenance run|status <client-dir>";

fn invalid(message: impl Into<String>) -> std::io::Error {
    std::io::Error::other(message.into())
}
fn yes() -> bool {
    true
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Settings {
    #[serde(default = "yes")]
    update_apps: bool,
    #[serde(default)]
    keep_chat_gpt: bool,
}

impl Settings {
    fn of(config: &Value) -> std::io::Result<Settings> {
        let set = config.get("maintenance").cloned().unwrap_or_else(|| json!({}));
        serde_json::from_value(set).map_err(|e| invalid(format!("Invalid splitter.json maintenance: {e}")))
    }
}

async fn run(program: &Path, arg: &str, limit: Duration) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new(program);
    // An installer is never stopped halfway, also when this client restarts meanwhile.
    cmd.arg(arg).envs([("CI", "1"), ("NO_COLOR", "1"), ("CODEX_NON_INTERACTIVE", "1")]).stdin(Stdio::null()).kill_on_drop(false);
    crate::live::machine::hide_window(&mut cmd);
    let out = tokio::time::timeout(limit, cmd.output()).await.map_err(|_| format!("{arg} took too long"))?.map_err(|e| format!("{arg}: {e}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    let said = if out.stderr.trim_ascii().is_empty() { &out.stdout } else { &out.stderr };
    let last = String::from_utf8_lossy(said).lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("failed").chars().take(300).collect::<String>();
    Err(format!("{arg}: {last}"))
}

fn state(profile: &Path) -> Value {
    crate::live::read_json(&profile.join(STATE)).ok().filter(Value::is_object).unwrap_or_else(|| json!({}))
}

fn due(last: &Value, now: f64) -> bool {
    let wait = if last["error"].is_null() { AGAIN_MS } else { RETRY_MS };
    // A clock set back does not put it off.
    !last["atMs"].as_f64().is_some_and(|at| (0.0..wait).contains(&(now - at)))
}

/// Updates `app`, whose command is `program`, and records what came of it.
async fn update(profile: &Path, app: &str, program: &Path) -> std::io::Result<Value> {
    let before = run(program, "--version", VERSION).await;
    let error = match &before {
        Ok(_) => run(program, "update", UPDATE).await.err(),
        Err(e) => Some(e.clone()),
    };
    let after = run(program, "--version", VERSION).await.ok();
    let now = json!({"atMs":now_ms(),"version":after,"error":error});
    let mut state = state(profile);
    let last = std::mem::replace(&mut state[app], now.clone());
    private::write(&profile.join(STATE), state.to_string().as_bytes())?;
    // A failure once, not on every try.
    if before.ok() != after || last["error"] != now["error"] {
        super::log(profile, json!({"route":"app-update","app":app,"version":now["version"],"error":now["error"]}));
    }
    Ok(now)
}

/// Whether a program that runs now was started from `file`. Windows keeps such a file by itself.
fn runs(file: &Path) -> bool {
    cfg!(target_os = "linux")
        && std::fs::read_dir("/proc").into_iter().flatten().flatten().any(|p| std::fs::read_link(p.path().join("exe")).is_ok_and(|exe| exe == file))
}

/// Removes the versions in `folder` but the newest few, the one `current` names and any that `runs`.
fn prune(folder: &Path, current: &Path, runs: impl Fn(&Path) -> bool) -> Vec<String> {
    let current = std::fs::canonicalize(current).ok();
    let mut versions: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(|c: char| c.is_ascii_digit()))
        .filter_map(|e| Some((e.metadata().ok().filter(|m| m.is_file())?.modified().ok()?, e.path())))
        .collect();
    versions.sort();
    versions.reverse();
    versions
        .into_iter()
        .skip(VERSIONS_KEPT)
        .map(|(_, file)| file)
        .filter(|file| std::fs::canonicalize(file).ok() != current && !runs(file) && std::fs::remove_file(file).is_ok())
        .filter_map(|file| Some(file.file_name()?.to_string_lossy().into_owned()))
        .collect()
}

/// Updates the apps that are due, or all of them `at_once`; what came of each.
async fn update_apps(profile: &Path, at_once: bool) -> std::io::Result<Vec<(&'static str, Value)>> {
    let mut done = Vec::new();
    for app in ["codex", "claude"] {
        // The desktop apps update the copies they bring.
        let Some(program) = bridge::installed(app) else { continue };
        if !at_once && !due(&state(profile)[app], now_ms()) {
            continue;
        }
        let now = update(profile, app, &program).await?;
        if app == "claude"
            && now["error"].is_null()
            && let Some(home) = skill::home()
        {
            let removed = prune(&home.join(".local/share/claude/versions"), &program, runs);
            if !removed.is_empty() {
                super::log(profile, json!({"route":"app-update","app":app,"removed":removed}));
            }
        }
        done.push((app, now));
    }
    Ok(done)
}

pub(super) const CHATGPT: &str = "OpenAI.Codex_2p2nqsd0c76g0";

/// Whether the process `info` tells of is the ChatGPT app itself, not a helper of it or another
/// program of that name. One that cannot be read counts, so that nothing is started beside it.
fn is_chatgpt(info: &Value) -> bool {
    let Some(path) = info["ExecutablePath"].as_str() else { return true };
    path.to_ascii_lowercase().contains(r"\windowsapps\openai.codex_") && !info["CommandLine"].as_str().is_some_and(|c| c.contains("--type="))
}

/// The ChatGPT app's own process, and what is known of it; none that cannot be read.
pub(super) fn chatgpt_app() -> Vec<(u32, Value)> {
    use crate::live::machine;
    let known = |pid| Some((pid, machine::win_process_info(pid)?));
    machine::processes_named("ChatGPT.exe").into_iter().filter_map(known).filter(|(_, i)| i["ExecutablePath"].is_string() && is_chatgpt(i)).collect()
}

/// The Codex the ChatGPT app runs its threads in, not one a terminal or this client started.
pub(super) fn chatgpt_codex() -> Vec<u32> {
    use crate::live::machine;
    let has = |info: &Value, key: &str, text: &str| info[key].as_str().is_some_and(|v| v.to_ascii_lowercase().contains(text));
    let own = |info: &Value| has(info, "ExecutablePath", r"\windowsapps\openai.codex_") && has(info, "CommandLine", " app-server");
    machine::processes_named("codex.exe").into_iter().filter(|pid| machine::win_process_info(*pid).is_some_and(|i| own(&i))).collect()
}

/// Opens it as the Start menu does, also while the session is locked. Explorer's exit code says nothing.
pub(super) fn open_chatgpt() -> std::io::Result<()> {
    std::process::Command::new("explorer.exe").arg(format!(r"shell:AppsFolder\{CHATGPT}!App")).spawn().map(drop)
}

fn chatgpt_runs() -> bool {
    use crate::live::machine;
    machine::processes_named("ChatGPT.exe").into_iter().filter_map(machine::win_process_info).any(|i| is_chatgpt(&i))
}

/// Whether another start is no crash loop; `starts` keeps those of the last hour.
fn may_start(starts: &mut Vec<Instant>, now: Instant) -> bool {
    starts.retain(|s| now.duration_since(*s) < Duration::from_secs(3600));
    starts.len() < STARTS
}

/// Opens the ChatGPT app when it is installed and gone. What it did, if anything.
async fn keep_chatgpt(starts: &mut Vec<Instant>) -> Option<Value> {
    let packages = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)?.join("Packages");
    if !cfg!(windows) || !packages.join(CHATGPT).is_dir() || chatgpt_runs() {
        return None;
    }
    tokio::time::sleep(GONE).await;
    if chatgpt_runs() {
        return None;
    }
    let now = Instant::now();
    if !may_start(starts, now) {
        return Some(json!({"route":"chatgpt-app","state":"gone again; not opened, as it was several times in the last hour"}));
    }
    starts.push(now);
    let opened = open_chatgpt();
    Some(json!({"route":"chatgpt-app","state":"was gone; opened","error":opened.err().map(|e| e.to_string())}))
}

/// Whether this client is the one for the apps the user runs: a second one, or a test's, is not.
fn users_client(profile: &Path) -> bool {
    models::managed_directory(profile).is_some_and(|claude| skill::users_own(&claude))
}

/// Does the upkeep for as long as the splitter runs.
pub(super) async fn keep(profile: PathBuf) {
    let mut last = Value::Null;
    let mut starts = Vec::new();
    tokio::time::sleep(FIRST).await;
    loop {
        let mut say = Value::Null;
        if users_client(&profile) {
            match super::config(&profile).and_then(|c| Settings::of(&c)) {
                Ok(settings) => {
                    if settings.keep_chat_gpt {
                        say = keep_chatgpt(&mut starts).await.unwrap_or_default();
                    }
                    if settings.update_apps
                        && let Err(e) = update_apps(&profile, false).await
                    {
                        say = json!({"route":"maintenance","error":e.to_string()});
                    }
                }
                Err(e) => say = json!({"route":"maintenance","error":e.to_string()}),
            }
        }
        if say != last && !say.is_null() {
            super::log(&profile, say.clone());
        }
        last = say;
        tokio::time::sleep(EVERY).await;
    }
}

/// `maintenance run|status <client-dir>`: updates the apps now, or shows the last updates.
pub async fn command(args: &[String]) -> std::io::Result<()> {
    let [action, profile] = args else { return Err(invalid(USAGE)) };
    super::update::attach_console();
    let profile = std::path::absolute(profile)?;
    let settings = Settings::of(&super::config(&profile)?)?;
    match action.as_str() {
        "run" => {
            for (app, now) in update_apps(&profile, true).await? {
                println!("{app}: {}", now["error"].as_str().or(now["version"].as_str()).unwrap_or("unknown"));
            }
        }
        "status" => println!("{settings:?}\n{:#}", state(&profile)),
        _ => return Err(invalid(USAGE)),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_are_on_and_opening_an_app_is_asked_for() {
        let of = |c: Value| Settings::of(&c);
        assert_eq!(of(json!({})).unwrap(), Settings { update_apps: true, keep_chat_gpt: false });
        assert_eq!(of(json!({"maintenance":{"updateApps":false,"keepChatGpt":true}})).unwrap(), Settings { update_apps: false, keep_chat_gpt: true });
        assert!(of(json!({"maintenance":{"updateApp":false}})).is_err() && of(json!({"maintenance":false})).is_err());
    }

    #[test]
    fn an_update_is_due_daily_and_sooner_after_a_failure() {
        let now = 100.0 * HOUR_MS;
        let last = |hours: f64, error: Value| json!({"atMs":now - hours * HOUR_MS,"error":error});
        assert!(due(&Value::Null, now));
        assert!(!due(&last(19.0, Value::Null), now) && due(&last(21.0, Value::Null), now));
        assert!(!due(&last(3.0, json!("x")), now) && due(&last(5.0, json!("x")), now));
        assert!(due(&last(-1.0, Value::Null), now), "a clock set back");
    }

    #[test]
    fn old_versions_go_but_not_one_in_use() {
        let root = std::env::temp_dir().join(format!("client-maintenance-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        for (age, name) in ["2.1.9", "2.1.8", "2.1.7", "2.1.6", "2.1.5", "2.1.4", "notes"].iter().enumerate() {
            let file = std::fs::File::create(root.join(name)).unwrap();
            file.set_modified(std::time::SystemTime::now() - Duration::from_secs(1000 * (age as u64 + 1))).unwrap();
        }
        let removed = prune(&root, &root.join("2.1.5"), |f| f.ends_with("2.1.4"));
        assert_eq!(removed, ["2.1.6"]);
        assert!(root.join("notes").exists() && root.join("2.1.5").exists() && root.join("2.1.4").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_app_is_told_from_its_helpers_and_a_crash_loop_ends() {
        let info = |path: &str, line: &str| json!({"ExecutablePath":path,"CommandLine":line});
        let app = r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1_x64__2p2nqsd0c76g0\app\ChatGPT.exe";
        assert!(is_chatgpt(&info(app, app)) && is_chatgpt(&json!({"ExecutablePath":null})));
        assert!(!is_chatgpt(&info(app, "ChatGPT.exe --type=renderer")) && !is_chatgpt(&info(r"C:\other\ChatGPT.exe", "")));
        let (mut starts, now) = (Vec::new(), Instant::now() + Duration::from_secs(7200));
        for _ in 0..STARTS {
            assert!(may_start(&mut starts, now));
            starts.push(now);
        }
        assert!(!may_start(&mut starts, now) && may_start(&mut starts, now + Duration::from_secs(3601)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_update_is_recorded_with_what_came_of_it() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("client-maintenance-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let program = root.join("app");
        std::fs::write(&program, "#!/bin/sh\ncd \"$(dirname \"$0\")\" || exit 1\n[ \"$1\" = update ] || { cat version 2>/dev/null || echo 1; exit; }\n[ ! -f broken ] || { echo 'no network' >&2; exit 1; }\necho 2 > version\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let done = update(&root, "codex", &program).await.unwrap();
        assert_eq!((&done["version"], &done["error"]), (&json!("2"), &Value::Null));
        std::fs::write(root.join("broken"), "").unwrap();
        for _ in 0..2 {
            update(&root, "codex", &program).await.unwrap();
        }
        assert_eq!(state(&root)["codex"]["error"], "update: no network");
        assert!(!due(&state(&root)["codex"], now_ms()));
        let log = std::fs::read_to_string(root.join("splitter-events.jsonl")).unwrap();
        assert_eq!(log.lines().count(), 2, "{log}");
        std::fs::remove_dir_all(root).unwrap();
    }
}
