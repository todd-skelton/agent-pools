//! Starts a Codex thread again, once, that stopped because a model declined.
//!
//! The pool's proxy sends what one model declines to another within the turn, so this is for what is
//! left: both declined, or the conversation could not move. Codex then ends the turn with an error
//! and marks the thread's goal `blocked`. [`keep`] looks for such an end in the threads' files, sets
//! that goal going again and queues a message that tells the agent to leave the declined step for the
//! user and do the rest.
//!
//! - Once per thread in [`LIMIT_MS`]. If it stops again, the user is notified instead.
//! - Never after OpenAI's `misalignment_policy_violation`, or a category for which no other model
//!   should be asked: those wait for the user.
//! - Not when the user, or anything else, has gone on with the thread, paused its goal or archived
//!   it, and not for a subagent, whose parent is told.
//!
//! `"codexRefusals": false` in `splitter.json` turns it off.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use super::wake::queue;
use super::{Codex, Settings, is_id};
use crate::claude_client::{models, private, skill};
use crate::watch::now_ms;

/// `{"<thread>": {"at": <ms>, "turn": "<the declined turn>", "told": "<the turn the user was told of>"}}`
const STATE: &str = "codex-refusals.json";
const EVERY: Duration = Duration::from_secs(60);
/// Time for the user, or the app, to go on first.
const SETTLE_MS: f64 = 20_000.0;
/// An older end is history, such as one from before the computer was off.
const FRESH_MS: f64 = 15.0 * 60_000.0;
const LIMIT_MS: f64 = 6.0 * 3_600_000.0;
/// The end of a file that holds its last events. A larger last event is none of these.
const TAIL: u64 = 64 * 1024;
/// Claude's categories for which another model may be asked, as in the proxy's `refusal.rs`.
const CATEGORIES: [&str; 5] = ["cyber", "cryptanalysis", "bio", "frontier_llm", "no category given"];

const MESSAGE: &str = "[Automatic, not from the user: a model's safeguards declined the last request of this thread, and the turn ended] Go on with the rest of the task once. Leave out the step that was declined: do not try it again or word it differently to get it through. In your final answer, say first which step was left out, so that the user can decide. If nothing is left without it, say so and stop. This approves nothing.";

/// How a thread's last turn ended.
#[derive(Clone, Debug, PartialEq)]
struct End {
    turn: String,
    at: f64,
}

/// Whether the error a turn ended with is a refusal after which the rest of the work may go on.
fn may_go_on(error: &Value) -> bool {
    let message = error["message"].as_str().unwrap_or_default();
    match error["codex_error_info"].as_str().unwrap_or_default() {
        "cyber_policy" | "bio_policy" => true,
        "invalid_prompt" => {
            let named = CATEGORIES.iter().any(|category| message.contains(&format!("(stop reason: refusal, {category})")));
            message.starts_with("Claude declined to answer this") && named || message.contains(" declined this, and it could not go to another model")
        }
        _ => false,
    }
}

/// The end of the last turn, if that is the last thing that happened and it was such a refusal.
fn refused(tail: &str) -> Option<End> {
    for line in tail.lines().rev() {
        let Ok(event) = serde_json::from_str::<Value>(line) else { continue };
        let payload = &event["payload"];
        match payload["type"].as_str().unwrap_or_default() {
            "task_complete" => {
                let at = payload["completed_at"].as_f64()? * 1000.0;
                let turn = payload["turn_id"].as_str()?.to_string();
                return may_go_on(&payload["error"]).then_some(End { turn, at });
            }
            // What Codex may still write after a turn has ended.
            "thread_goal_updated" | "token_count" | "thread_settings_applied" | "error" => {}
            _ => return None,
        }
    }
    None
}

fn tail(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    file.seek(SeekFrom::Start(size.saturating_sub(TAIL)))?;
    let mut bytes = Vec::new();
    file.take(TAIL).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// A subagent's parent hears of its end and decides.
fn is_subagent(path: &Path) -> bool {
    use std::io::BufRead;
    let mut first = String::new();
    let read = std::fs::File::open(path).and_then(|f| std::io::BufReader::new(f).read_line(&mut first));
    let meta: Value = serde_json::from_str(&first).unwrap_or_default();
    let source = &meta["payload"]["source"];
    read.is_err() || meta["type"] != "session_meta" || source.get("subagent").or_else(|| source.get("subAgent")).is_some()
}

/// The threads under `sessions` that lately stopped so, with the files they are in.
fn stopped(sessions: &Path, now: f64) -> Vec<(String, End)> {
    let mut found = Vec::new();
    let mut directories = vec![sessions.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
            let (path, Ok(meta)) = (entry.path(), entry.metadata()) else { continue };
            if meta.is_dir() {
                directories.push(path);
                continue;
            }
            let written = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64() * 1000.0);
            if now - written > FRESH_MS {
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".jsonl"));
            let Some(id) = name.and_then(|n| n.get(n.len().checked_sub(36)?..)).filter(|id| is_id(id)) else { continue };
            let Some(end) = tail(&path).ok().and_then(|tail| refused(&tail)) else { continue };
            if (SETTLE_MS..FRESH_MS).contains(&(now - end.at)) && !is_subagent(&path) {
                found.push((id.to_string(), end));
            }
        }
    }
    found
}

#[derive(Debug, PartialEq)]
enum Step {
    Restart,
    Tell,
    Nothing,
}

fn step(known: &Value, end: &End, now: f64) -> Step {
    if known["turn"] == end.turn.as_str() || known["told"] == end.turn.as_str() {
        Step::Nothing
    } else if known["at"].as_f64().is_some_and(|at| now - at < LIMIT_MS) {
        Step::Tell
    } else {
        Step::Restart
    }
}

/// Sets the goal going again if this refusal blocked it, and queues the message. `false` when the
/// user has paused or ended the goal, or anything has gone on with the thread.
async fn restart(program: &str, how: &[&str], id: &str, end: &End) -> Result<bool, String> {
    let mut codex = Codex::start(program).await?;
    let outcome: Result<bool, String> = async {
        let last = super::archive::last_turn(&mut codex, id).await?;
        if last.is_none_or(|turn| turn["id"] != end.turn.as_str()) {
            return Ok(false);
        }
        // A Codex without goals answers with an error, and has none to set going.
        let goal = codex.request("thread/goal/get", json!({ "threadId": id })).await.unwrap_or_default();
        match goal["goal"]["status"].as_str() {
            None | Some("active") => {}
            Some("blocked") => drop(codex.request("thread/goal/set", json!({ "threadId": id, "status": "active" })).await?),
            Some(_) => return Ok(false),
        }
        Ok(true)
    }
    .await;
    codex.close().await;
    if outcome? {
        queue(program, how, id, MESSAGE).await?;
        return Ok(true);
    }
    Ok(false)
}

async fn pass(profile: &Path, sessions: &Path) -> Result<(), String> {
    let (now, from) = (now_ms(), sessions.to_path_buf());
    let found = tokio::task::spawn_blocking(move || stopped(&from, now)).await.map_err(|e| e.to_string())?;
    if found.is_empty() {
        return Ok(());
    }
    let file = profile.join(STATE);
    let mut known = crate::live::read_json(&file).ok().filter(Value::is_object).unwrap_or_else(|| json!({}));
    known.as_object_mut().expect("an object").retain(|_, thread| now - thread["at"].as_f64().unwrap_or(0.0) < LIMIT_MS);
    let program = Settings::read(profile).map_err(|e| e.to_string())?.program("codex");
    // Only on Linux does Codex have a daemon that can open a closed thread.
    let how: &[&str] = if cfg!(target_os = "linux") { &["queue", "--resume"] } else { &["queue"] };
    for (id, end) in found {
        let next = step(&known[&id], &end, now);
        match next {
            Step::Nothing => continue,
            Step::Restart => known[&id] = json!({ "at": now, "turn": end.turn }),
            Step::Tell => known[&id]["told"] = json!(end.turn),
        }
        // Before anything is started: whatever goes wrong then, it is not done twice.
        private::write(&file, known.to_string().as_bytes()).map_err(|e| e.to_string())?;
        let done = if next == Step::Restart {
            restart(&program, how, &id, &end).await.map(|restarted| if restarted { "restarted" } else { "left alone: it went on, or its goal is paused" })
        } else {
            let body = "A model declined again after one automatic restart. The thread waits for you.";
            crate::live::notify::toast("A Codex thread stopped", body).await.map(|()| "stopped again; the user was notified")
        };
        super::super::log(profile, json!({"route":"codex-refusal","thread":id,"state":done.as_ref().ok(),"error":done.as_ref().err()}));
    }
    Ok(())
}

/// The sessions of this user's Codex; `None` for another profile, or when it is turned off.
fn sessions(profile: &Path) -> Option<PathBuf> {
    if super::super::config(profile).ok()?["codexRefusals"] == false {
        return None;
    }
    let claude = models::managed_directory(profile).filter(|c| skill::users_own(c))?;
    skill::apps(&claude).get(1).map(|codex| codex.join("sessions"))
}

/// Looks for stopped threads for as long as the splitter runs.
pub(in super::super) async fn keep(profile: &Path) {
    let mut last = None;
    loop {
        tokio::time::sleep(EVERY).await;
        let Some(sessions) = sessions(profile) else { continue };
        let error = pass(profile, &sessions).await.err();
        if error != last {
            super::super::log(profile, json!({"route":"codex-refusal","error":error}));
            last = error;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "00000000-0000-4000-8000-00000000000b";

    fn ended(info: &str, message: &str, at: f64) -> String {
        json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"t1","completed_at":at / 1000.0,"error":{"message":message,"codex_error_info":info}}}).to_string()
    }

    #[test]
    fn only_a_refusal_that_others_may_answer_goes_on_and_only_as_the_last_event() {
        let claude = |why: &str| format!("Claude declined to answer this (stop reason: refusal, {why}). Put it another way, or switch this thread to another model.");
        for (info, message, goes_on) in [
            ("cyber_policy", "flagged".to_string(), true),
            ("bio_policy", "flagged".into(), true),
            ("misalignment_policy_violation", "blocked".into(), false),
            ("invalid_prompt", claude("cryptanalysis"), true),
            ("invalid_prompt", claude("no category given"), true),
            ("invalid_prompt", claude("reasoning_extraction"), false),
            ("invalid_prompt", claude("general_harms"), false),
            ("invalid_prompt", "gpt-x declined this, and it could not go to another model: x.".into(), true),
            ("invalid_prompt", "Invalid request.".into(), false),
            ("usage_limit_exceeded", "limit".into(), false),
        ] {
            assert_eq!(refused(&ended(info, &message, 5000.0)).is_some(), goes_on, "{info} {message}");
        }
        let end = ended("cyber_policy", "x", 5000.0);
        let after = |kind: &str| format!("half a line\n{end}\n{}\n", json!({"type":"event_msg","payload":{"type":kind}}));
        assert_eq!(refused(&after("thread_goal_updated")), Some(End { turn: "t1".into(), at: 5000.0 }));
        assert_eq!(refused(&after("task_started")), None);
        assert_eq!(refused(&after("user_message")), None);
    }

    #[test]
    fn a_thread_is_restarted_once_and_then_the_user_is_told_once() {
        let end = |turn: &str| End { turn: turn.into(), at: 0.0 };
        assert_eq!(step(&Value::Null, &end("a"), 1.0), Step::Restart);
        let known = json!({"at": 1.0, "turn": "a"});
        assert_eq!(step(&known, &end("a"), 2.0), Step::Nothing);
        assert_eq!(step(&known, &end("b"), 2.0), Step::Tell);
        assert_eq!(step(&json!({"at": 1.0, "turn": "a", "told": "b"}), &end("b"), 2.0), Step::Nothing);
        assert_eq!(step(&known, &end("b"), 2.0 + LIMIT_MS), Step::Restart);
    }

    #[test]
    fn a_stopped_thread_is_found_after_a_moment_and_a_subagent_is_not() {
        let root = std::env::temp_dir().join(format!("codex-refused-{}", uuid::Uuid::new_v4().simple()));
        let day = root.join("2026/12/31");
        std::fs::create_dir_all(&day).unwrap();
        let file = day.join(format!("rollout-2026-12-31T00-00-00-{ID}.jsonl"));
        let write = |source: Value, at: f64| {
            let meta = json!({"type":"session_meta","payload":{"source":source}});
            std::fs::write(&file, format!("{meta}\n{}\n", ended("cyber_policy", "x", at))).unwrap();
        };
        let now = now_ms();
        write(json!("vscode"), now - SETTLE_MS - 1000.0);
        assert_eq!(stopped(&root, now).iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), [ID]);
        write(json!("vscode"), now - 1000.0);
        assert!(stopped(&root, now).is_empty(), "the user may still go on");
        write(json!("vscode"), now - FRESH_MS - 1000.0);
        assert!(stopped(&root, now).is_empty(), "too old");
        write(json!({"subagent":{"thread_spawn":{}}}), now - SETTLE_MS - 1000.0);
        assert!(stopped(&root, now).is_empty(), "a subagent");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A stand-in for Codex: `goal` holds the goal's status, and `queued` what it was sent.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_goal_goes_on_unless_the_user_paused_it_or_the_thread_moved_on() {
        let root = std::env::temp_dir().join(format!("codex-refused-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let program = root.join("codex");
        let script = r#"#!/usr/bin/env python3
import json, os, sys
here = os.path.dirname(os.path.abspath(__file__))
if sys.argv[1] == 'queue':
    open(here + '/queued', 'a').write(' '.join(sys.argv[2:])); sys.exit()
for line in sys.stdin:
    m = json.loads(line)
    if 'id' not in m: continue
    r = {}
    if m['method'] == 'thread/turns/list': r = {'data': [{'id': 't1'}]}
    if m['method'] == 'thread/goal/get': r = {'goal': {'status': open(here + '/goal').read()}}
    if m['method'] == 'thread/goal/set': open(here + '/goal', 'w').write(m['params']['status'])
    print(json.dumps({'id': m['id'], 'result': r}), flush=True)
"#;
        private::write_program(&program, script.as_bytes()).unwrap();
        while std::process::Command::new(&program).arg("queue").output().is_err_and(|e| e.kind() == std::io::ErrorKind::ExecutableFileBusy) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let program = program.to_string_lossy().into_owned();
        let end = |turn: &str| End { turn: turn.into(), at: 0.0 };
        let goal = |status: &str| std::fs::write(root.join("goal"), status).unwrap();
        let queued = || std::fs::read_to_string(root.join("queued")).unwrap_or_default();
        let _ = std::fs::remove_file(root.join("queued"));

        goal("paused");
        assert_eq!(restart(&program, &["queue"], ID, &end("t1")).await, Ok(false));
        goal("blocked");
        assert_eq!(restart(&program, &["queue"], ID, &end("t0")).await, Ok(false));
        assert_eq!((queued().as_str(), std::fs::read_to_string(root.join("goal")).unwrap().as_str()), ("", "blocked"));
        assert_eq!(restart(&program, &["queue"], ID, &end("t1")).await, Ok(true));
        assert_eq!(std::fs::read_to_string(root.join("goal")).unwrap(), "active");
        assert!(queued().contains(ID) && queued().contains("not from the user"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
