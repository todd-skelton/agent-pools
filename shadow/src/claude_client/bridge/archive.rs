//! Archives a ChatGPT (Codex) thread that is done, also the one that asks. `codex archive` is refused
//! while a process has the thread open, as the app does for hours, and would end a running turn. So a
//! request is only noted ([`ask`]), and the splitter ([`keep`]) archives the thread once its turn has
//! ended and Codex lets go of it. A turn that starts in between, the user's or a wake-up's, cancels it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use super::local::run;
use super::{Codex, Settings, is_id};
use crate::claude_client::private;
use crate::watch::now_ms;

/// A file `<thread>.json` for each request: the thread's last turn then, and when it was made.
const DIRECTORY: &str = "bridge-archive";
const EVERY: Duration = Duration::from_secs(20);
/// Each try starts Codex, so a request that waits for an app to close the thread, older than
/// [`FRESH_MS`], is tried only on every so many passes.
const SELDOM: u32 = 15;
const FRESH_MS: f64 = 5.0 * 60_000.0;
const GIVE_UP_MS: f64 = 24.0 * 3_600_000.0;

fn file(profile: &Path, id: &str) -> PathBuf {
    profile.join(DIRECTORY).join(format!("{id}.json"))
}

/// Milliseconds since the request; one that cannot be read counts as too old.
fn age(wish: &Value) -> f64 {
    now_ms() - wish["at"].as_f64().unwrap_or(0.0)
}

/// The thread's last turn; `None` when Codex has no such thread any more, or has it archived.
pub(super) async fn last_turn(codex: &mut Codex, id: &str) -> Result<Option<Value>, String> {
    // Codex still lists the turns of an archived thread; only where its file is tells.
    if let Ok(read) = codex.request("thread/read", json!({ "threadId": id })).await
        && read["thread"]["path"].as_str().is_some_and(|p| p.split(['/', '\\']).any(|part| part == "archived_sessions"))
    {
        return Ok(None);
    }
    match codex.request("thread/turns/list", json!({ "threadId": id, "limit": 1, "sortDirection": "desc" })).await {
        Ok(mut turns) => Ok(Some(turns["data"][0].take())),
        Err(e) if e.contains("not loaded") || e.contains("no rollout found") => Ok(None),
        Err(e) => Err(e),
    }
}

pub(super) async fn ask(profile: &Path, program: &str, id: &str) -> Result<Value, String> {
    let mut codex = Codex::start(program).await?;
    let turn = last_turn(&mut codex, id).await?.ok_or("no ChatGPT thread here has that id, or it is archived already")?;
    codex.close().await;
    std::fs::create_dir_all(profile.join(DIRECTORY)).map_err(|e| e.to_string())?;
    let wish = json!({ "turn": turn["id"], "at": now_ms() });
    private::write(&file(profile, id), wish.to_string().as_bytes()).map_err(|e| e.to_string())?;
    Ok(json!({
        "status": "requested",
        "note": "It is archived by itself after its current turn: within about a minute when no app has it open, else when Codex closes it, up to four hours after the app last showed it. A new turn there cancels this. If this is your own thread, make it your last tool call."
    }))
}

/// One look at a request: what became of it, or `None` while it has to wait.
async fn look(program: &str, codex: &mut Codex, id: &str, wish: &Value) -> Option<Result<&'static str, String>> {
    let error = match last_turn(codex, id).await {
        Ok(None) => return Some(Ok("gone already")),
        Ok(Some(turn)) if turn["id"] != wish["turn"] => return Some(Ok("in use again")),
        // The running turn; seen from here it has no end yet.
        Ok(Some(turn)) if !turn["id"].is_null() && turn["completedAt"].is_null() => "its turn has not ended".to_string(),
        Ok(Some(_)) => match run(program, &["archive", id], "").await {
            Ok(_) => return Some(Ok("archived")),
            Err(e) => e,
        },
        Err(e) => e,
    };
    (age(wish) > GIVE_UP_MS).then_some(Err(error))
}

/// Tries the requests once, the older ones only when `all`.
async fn pass(profile: &Path, all: bool) {
    let wishes: Vec<(String, Value)> = std::fs::read_dir(profile.join(DIRECTORY))
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.file_name().to_str()?.strip_suffix(".json").filter(|id| is_id(id)).map(String::from))
        .map(|id| (id.clone(), crate::live::read_json(&file(profile, &id)).unwrap_or(Value::Null)))
        .filter(|(_, wish)| all || age(wish) < FRESH_MS)
        .collect();
    if wishes.is_empty() {
        return;
    }
    let Ok(settings) = Settings::read(profile) else { return };
    let program = settings.program("codex");
    let Ok(mut codex) = Codex::start(&program).await else { return };
    for (id, wish) in wishes {
        if let Some(done) = look(&program, &mut codex, &id, &wish).await {
            let _ = std::fs::remove_file(file(profile, &id));
            super::super::log(profile, json!({"route":"bridge-archive","thread":id,"state":done.as_ref().ok(),"error":done.as_ref().err()}));
        }
    }
    codex.close().await;
}

/// Works off the requests for as long as the splitter runs.
pub(in super::super) async fn keep(profile: &Path) {
    for n in 0u32.. {
        pass(profile, n % SELDOM == 0).await;
        tokio::time::sleep(EVERY).await;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A stand-in for Codex: `turn` holds the thread's last turn, `open` is there while a process has it.
    #[tokio::test]
    async fn a_thread_is_archived_once_it_is_done_and_closed_and_not_when_it_goes_on() {
        const ID: &str = "00000000-0000-4000-8000-00000000000a";
        let root = std::env::temp_dir().join(format!("codex-archive-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let program = root.join("codex");
        let script = r#"#!/usr/bin/env python3
import json, os, sys
here = os.path.dirname(os.path.abspath(__file__))
if sys.argv[1] == 'archive':
    if os.path.exists(here + '/open'): sys.exit('Error: failed to archive session')
    open(here + '/archived', 'a').write(sys.argv[2] + '\n'); os.remove(here + '/turn'); sys.exit()
for line in sys.stdin:
    m = json.loads(line)
    if 'id' not in m: continue
    answer = {'result': {}}
    if m['method'] == 'thread/read' and os.path.exists(here + '/by-hand'): answer = {'result': {'thread': {'path': 'C:\\\\x\\\\archived_sessions\\\\a.jsonl'}}}
    if m['method'] == 'thread/turns/list':
        if os.path.exists(here + '/turn'): answer = {'result': {'data': json.load(open(here + '/turn'))}}
        else: answer = {'error': {'message': 'thread not loaded: x'}}
    print(json.dumps({'id': m['id'], **answer}), flush=True)
"#;
        private::write_program(&program, script.as_bytes()).unwrap();
        while std::process::Command::new(&program).arg("archive").output().is_err_and(|e| e.kind() == std::io::ErrorKind::ExecutableFileBusy) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let program = program.to_string_lossy().into_owned();
        std::fs::write(root.join("splitter.json"), json!({"schema":"claude-splitter/v1","poolOrigin":"https://pool.example.test","port":8319,"bridge":{"codex":program}}).to_string()).unwrap();
        let turn = |id: &str, ended: Value| std::fs::write(root.join("turn"), json!([{ "id": id, "completedAt": ended }]).to_string()).unwrap();
        let waits = || file(&root, ID).exists();
        let archived = || root.join("archived").exists();

        let _ = std::fs::remove_file(root.join("archived"));
        assert!(ask(&root, &program, ID).await.unwrap_err().contains("no ChatGPT thread"));
        // Its own turn still runs, then the app still has it open.
        turn("one", Value::Null);
        assert_eq!(ask(&root, &program, ID).await.unwrap()["status"], "requested");
        pass(&root, false).await;
        assert!(waits() && !archived());
        turn("one", json!(1));
        std::fs::write(root.join("open"), "").unwrap();
        pass(&root, false).await;
        assert!(waits() && !archived());
        // It goes on: the request is dropped, also when it is closed later.
        turn("two", json!(2));
        pass(&root, false).await;
        std::fs::remove_file(root.join("open")).unwrap();
        pass(&root, true).await;
        assert!(!waits() && !archived());
        ask(&root, &program, ID).await.unwrap();
        pass(&root, false).await;
        assert!(!waits() && archived());
        // The user archived it in the app meanwhile, and may take it out again.
        std::fs::remove_file(root.join("archived")).unwrap();
        turn("three", json!(3));
        ask(&root, &program, ID).await.unwrap();
        std::fs::write(root.join("by-hand"), "").unwrap();
        pass(&root, false).await;
        assert!(!waits() && !archived() && ask(&root, &program, ID).await.is_err());
        std::fs::remove_file(root.join("by-hand")).unwrap();
        // An old request waits for the slow pass, and ends one day after it was made.
        turn("three", json!(3));
        std::fs::write(root.join("open"), "").unwrap();
        let old = |ms: f64| std::fs::write(file(&root, ID), json!({ "turn": "three", "at": now_ms() - ms }).to_string()).unwrap();
        old(GIVE_UP_MS + 1000.0);
        pass(&root, false).await;
        assert!(waits());
        pass(&root, true).await;
        let log = std::fs::read_to_string(root.join("splitter-events.jsonl")).unwrap();
        assert!(!waits() && log.contains("failed to archive session") && log.contains("in use again"), "{log}");
        std::fs::remove_dir_all(root).unwrap();
    }
}
