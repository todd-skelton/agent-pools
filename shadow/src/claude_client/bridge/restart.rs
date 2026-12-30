//! Restarts the ChatGPT app on Windows, for a user who is not at the computer: it takes an update
//! that Windows has downloaded but cannot apply while the app is open, and new settings. The app
//! resumes the threads that were working by itself; this says which ones, and which did not.
//!
//! [`ask`] starts [`run`] in a process of its own (`bridge restart`): the splitter may restart for an
//! update of its own meanwhile, and the app must not stay closed then.

use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use super::local::{Codex, thread_title};
use super::{Reply, Settings, archive, title};
use crate::claude_client::{maintenance, private};
use crate::live::machine;

/// The process that restarts the app now.
const RUNNING: &str = "bridge-restart.json";
/// A thread that wrote nothing for this long is not taken for a working one: a turn that a crash
/// cut off weeks ago has no end either.
const RECENT_S: i64 = 3 * 3600;
const THREADS: usize = 50;
const PATIENCE: Duration = Duration::from_secs(120);
const CLOSE: Duration = Duration::from_secs(15);
const UPDATE: Duration = Duration::from_secs(300);
const OPEN: Duration = Duration::from_secs(60);
const GIVE_UP: Duration = Duration::from_secs(20 * 60);
/// How long the threads get to go on; they took 20 s on a busy computer.
const RESUME: Duration = Duration::from_secs(5 * 60);

/// A thread and its last turn.
#[derive(Debug, PartialEq)]
struct Working {
    id: String,
    name: String,
    turn: String,
}

pub(super) async fn ask(profile: &Path, reply: Option<Reply>) -> Result<Value, String> {
    if !cfg!(windows) {
        return Err("only the ChatGPT app on Windows can be restarted; on Linux Codex runs as a service of its own".into());
    }
    if maintenance::chatgpt_app().is_empty() {
        return Err("the ChatGPT app does not run on that computer".into());
    }
    let running = crate::live::read_json(&profile.join(RUNNING)).ok().and_then(|r| r["pid"].as_u64()).and_then(|p| u32::try_from(p).ok());
    if running.and_then(machine::win_process_info).is_some_and(|i| i["CommandLine"].as_str().is_some_and(|c| c.contains("bridge restart"))) {
        return Err("a restart of the app runs there already".into());
    }
    let failed = |e: std::io::Error| format!("could not start the restart: {e}");
    let mut restart = tokio::process::Command::new(std::env::current_exe().map_err(failed)?);
    restart.args(["bridge", "restart"]).arg(profile).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(false);
    #[cfg(windows)]
    restart.creation_flags(machine::CREATE_NO_WINDOW | machine::CREATE_NEW_PROCESS_GROUP);
    let mut child = restart.spawn().map_err(failed)?;
    private::write(&profile.join(RUNNING), json!({ "pid": child.id() }).to_string().as_bytes()).map_err(failed)?;
    child.stdin.take().expect("piped").write_all(json!(reply).to_string().as_bytes()).await.map_err(failed)?;
    Ok(json!({
        "status": "started",
        "note": "The app closes in a moment and opens again; this takes a few minutes. The outcome arrives later as a new message here, so do not ask again and do not poll."
    }))
}

/// `bridge restart`: does it, and reports to whom stdin names.
pub(super) async fn run(profile: &Path, settings: &Settings) -> std::io::Result<()> {
    let reply: Option<Reply> = serde_json::from_reader(std::io::stdin().lock())?;
    let done = restart(&settings.program("codex")).await;
    crate::claude_client::log(profile, json!({"route":"chatgpt-restart","ok":done.is_ok(),"said":done.as_ref().unwrap_or_else(|e| e)}));
    if let Some(reply) = reply {
        reply.send(profile, settings, "Restart of the ChatGPT app", &done.unwrap_or_else(|e| e)).await;
    }
    Ok(())
}

/// The threads whose turn has not ended.
async fn working(program: &str) -> Result<Vec<Working>, String> {
    let mut codex = Codex::start(program).await?;
    codex.patience = PATIENCE;
    let listed = codex.request("thread/list", json!({ "limit": THREADS, "archived": false, "sortKey": "updated_at", "useStateDbOnly": true })).await?;
    let since = chrono::Utc::now().timestamp() - RECENT_S;
    let mut found = Vec::new();
    for thread in listed["data"].as_array().into_iter().flatten().filter(|t| t["updatedAt"].as_i64().is_some_and(|at| at >= since)) {
        let Some(id) = thread["id"].as_str() else { continue };
        let Some(turn) = archive::last_turn(&mut codex, id).await? else { continue };
        if let Some(turn) = turn["id"].as_str().filter(|_| turn["completedAt"].is_null()) {
            found.push(Working { id: id.into(), name: title(thread_title(thread).as_deref()), turn: turn.into() });
        }
    }
    codex.close().await;
    Ok(found)
}

/// Takes those that have a new turn out of `waiting`.
async fn resumed(program: &str, waiting: &mut Vec<Working>, back: &mut Vec<Working>) -> Result<(), String> {
    let mut codex = Codex::start(program).await?;
    codex.patience = PATIENCE;
    for thread in std::mem::take(waiting) {
        let turn = archive::last_turn(&mut codex, &thread.id).await;
        let new = matches!(&turn, Ok(Some(turn)) if turn["id"].as_str().is_some_and(|id| id != thread.turn));
        if new { back.push(thread) } else { waiting.push(thread) }
    }
    codex.close().await;
    Ok(())
}

async fn until(limit: Duration, done: impl Fn() -> bool) -> bool {
    let end = Instant::now() + limit;
    while !done() {
        if Instant::now() >= end {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    true
}

/// `26.1218.14179.0` of `…\WindowsApps\OpenAI.Codex_26.1218.14179.0_x64__2p2nqsd0c76g0\app\ChatGPT.exe`.
fn version(path: &str) -> Option<&str> {
    path.split('\\').find_map(|part| part.strip_prefix("OpenAI.Codex_"))?.split('_').next()
}

fn running_version() -> Option<String> {
    let (_, info) = maintenance::chatgpt_app().into_iter().next()?;
    version(info["ExecutablePath"].as_str()?).map(String::from)
}

/// Has Windows apply an update of the app that it has downloaded. Without one it does nothing.
async fn apply_update() -> Result<(), String> {
    let mut register = tokio::process::Command::new("powershell.exe");
    let script = format!("$ErrorActionPreference = 'Stop'; $ProgressPreference = 'SilentlyContinue'; try {{ Add-AppxPackage -RegisterByFamilyName -MainPackage '{}' }} catch {{ [Console]::Error.WriteLine($_.Exception.Message); exit 1 }}", maintenance::CHATGPT);
    // Never stopped halfway.
    register.args(["-NoProfile", "-NonInteractive", "-Command", &script]).stdin(Stdio::null()).kill_on_drop(false);
    machine::hide_window(&mut register);
    let out = tokio::time::timeout(UPDATE, register.output()).await.map_err(|_| "it took too long")?.map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(());
    }
    Err(String::from_utf8_lossy(&out.stderr).split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect())
}

async fn restart(program: &str) -> Result<String, String> {
    let mut found = Err(String::new());
    for _ in 0..3 {
        found = working(program).await;
        if found.is_ok() {
            break;
        }
    }
    let mut waiting = found.map_err(|e| format!("The ChatGPT app was NOT restarted and is still open: which threads are working could not be read ({e})."))?;
    let before = running_version();

    let closed = chrono::Utc::now();
    for (pid, _) in maintenance::chatgpt_app() {
        machine::kill(pid);
    }
    if !until(CLOSE, || maintenance::chatgpt_app().is_empty()).await {
        return Err("The ChatGPT app was NOT restarted: Windows did not let it be closed.".into());
    }
    // Its Codex ends by itself with it, and would keep the threads from the next one otherwise.
    if !until(CLOSE, || maintenance::chatgpt_codex().is_empty()).await {
        for pid in maintenance::chatgpt_codex() {
            machine::kill(pid);
        }
    }
    let updated = apply_update().await;

    let up = || !maintenance::chatgpt_app().is_empty() && !maintenance::chatgpt_codex().is_empty();
    let end = Instant::now() + GIVE_UP;
    let mut opened = Ok(());
    while !up() && Instant::now() < end {
        // Never a second one beside one that starts slowly, or that something else opened.
        if maintenance::chatgpt_app().is_empty() {
            opened = maintenance::open_chatgpt();
        }
        until(OPEN, up).await;
    }
    if !up() {
        let why = opened.err().map(|e| format!(" ({e})")).unwrap_or_default();
        return Err(format!("The ChatGPT app is CLOSED: it did not come back within {} minutes{why}. Its threads stand still, and a phone cannot reach that computer through it.", GIVE_UP.as_secs() / 60));
    }
    let open = chrono::Utc::now();

    let mut back = Vec::new();
    let end = Instant::now() + RESUME;
    while !waiting.is_empty() && Instant::now() < end {
        tokio::time::sleep(Duration::from_secs(20)).await;
        // A computer that is busy with the restart may not answer; the next look may.
        let _ = resumed(program, &mut waiting, &mut back).await;
    }
    Ok(outcome(&format!("{} to {}", closed.format("%H:%M:%S"), open.format("%H:%M:%S")), before.as_deref(), running_version().as_deref(), updated.err().as_deref(), &back, &waiting))
}

fn outcome(gone: &str, before: Option<&str>, after: Option<&str>, no_update: Option<&str>, back: &[Working], waiting: &[Working]) -> String {
    let version = match (before, after) {
        (Some(before), Some(after)) if before != after => format!("It was updated from {before} to {after}."),
        (_, after) => format!("Its version is still {}.", after.unwrap_or("unknown")),
    };
    let no_update = no_update.map(|e| format!(" Windows refused to apply an update: {e}")).unwrap_or_default();
    let names = |threads: &[Working]| threads.iter().map(|t| format!("\n- \"{}\" ({})", t.name, t.id)).collect::<String>();
    let mut text = format!("The ChatGPT app was restarted and is open again. It was closed from {gone} UTC. {version}{no_update}");
    if back.is_empty() && waiting.is_empty() {
        text += "\n\nNo thread was working.";
    }
    if !back.is_empty() {
        text += &format!("\n\nThese were working and have a new turn:{}", names(back));
    }
    if !waiting.is_empty() {
        text += &format!("\n\nThese were working and have NO new turn after {} minutes. Each goes on once the user opens it in the app and sends it a message:{}", RESUME.as_secs() / 60, names(waiting));
    }
    text + "\n\nCommands that ran were cut off. Not checked: subagents, and whether a new turn gets anywhere."
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_outcome_names_what_did_not_come_back() {
        let thread = |name: &str| Working { id: format!("id-{name}"), name: name.into(), turn: "t".into() };
        let text = outcome("04:56:32 to 04:56:42", Some("1.0"), Some("1.1"), None, &[thread("one")], &[thread("two")]);
        assert!(text.contains("updated from 1.0 to 1.1") && text.contains("new turn:\n- \"one\" (id-one)") && text.contains("message:\n- \"two\" (id-two)"), "{text}");
        let text = outcome("a to b", Some("1.0"), Some("1.0"), Some("in use"), &[], &[]);
        assert!(text.contains("still 1.0") && text.contains("refused to apply an update: in use") && text.contains("No thread was working"), "{text}");
    }

    #[test]
    fn the_version_is_read_from_the_packages_folder() {
        assert_eq!(version(r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1218.14179.0_x64__2p2nqsd0c76g0\app\ChatGPT.exe"), Some("26.1218.14179.0"));
        assert_eq!(version(r"C:\x\ChatGPT.exe"), None);
    }

    /// Codex as `codex app-server`: thread `a` works, `b` is done, `c` was cut off long ago.
    #[cfg(unix)]
    #[tokio::test]
    async fn only_threads_with_an_open_turn_are_waited_for() {
        let root = std::env::temp_dir().join(format!("codex-restart-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let program = root.join("codex");
        let script = r#"#!/usr/bin/env python3
import json, os, sys, time
new = os.path.exists(os.path.dirname(os.path.abspath(__file__)) + '/new')
turns = {'a': {'id': 'a2' if new else 'a1'}, 'b': {'id': 'b1', 'completedAt': 5}, 'c': {'id': 'c1'}}
for line in sys.stdin:
    m = json.loads(line)
    if 'id' not in m: continue
    r = {}
    if m['method'] == 'thread/list': r = {'data': [{'id': i, 'name': 'Thread ' + i, 'updatedAt': int(time.time()) - (90000 if i == 'c' else 60)} for i in turns]}
    if m['method'] == 'thread/turns/list': r = {'data': [turns[m['params']['threadId']]]}
    print(json.dumps({'id': m['id'], 'result': r}), flush=True)
"#;
        private::write_program(&program, script.as_bytes()).unwrap();
        while std::process::Command::new(&program).stdin(Stdio::null()).output().is_err_and(|e| e.kind() == std::io::ErrorKind::ExecutableFileBusy) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let program = program.to_string_lossy().into_owned();
        let mut waiting = working(&program).await.unwrap();
        assert_eq!(waiting, [Working { id: "a".into(), name: "Thread a".into(), turn: "a1".into() }]);
        let mut back = Vec::new();
        resumed(&program, &mut waiting, &mut back).await.unwrap();
        assert!(waiting.len() == 1 && back.is_empty());
        std::fs::write(root.join("new"), "").unwrap();
        resumed(&program, &mut waiting, &mut back).await.unwrap();
        assert!(waiting.is_empty() && back.len() == 1);
        std::fs::remove_dir_all(root).unwrap();
    }
}
