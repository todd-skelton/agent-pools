//! Lets a Codex thread end its turn while its work goes on, as Claude Code does by itself: the end
//! of a subagent or of a background command starts the next turn.
//!
//! - Subagents: Codex's own feature [`FEATURE`], off by default, which [`keep`] turns on.
//! - Both: a thread that no app has open is closed after about a minute, and its commands with it.
//!   [`DELAY`] keeps it for [`OPEN`].
//! - Commands: Codex has nothing for them, so `bridge-wake` ([`command`]) queues a message for the
//!   thread a command ran in. On Linux a process of its own does it ([`watch`]), which outlives the
//!   command, the thread and Codex, and has Codex open the thread again. On Windows the command's own shell
//!   does it: Codex ran no daemon there that could open a thread.
//! - Approvals: with nobody there Codex refuses what it would ask the user, a wake-up from a sandbox
//!   too. [`REVIEWER`] has Codex's own reviewer model decide instead.
//! - [`text`] tells the agents, as a marked block in Codex's `developer_instructions`: Claude reads
//!   `AGENTS.md` too on some machines, and must not follow this.
//!
//! `"codexWake": false` in `splitter.json` takes all of it out again.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use super::super::instructions::with_marked;
use super::super::{models, private, skill, update};
use super::local::{Codex, run};
use super::{Settings, invalid, is_id};

const FEATURE: &str = "wake_on_agent_messages";
const DELAY: &str = "thread_unload_delay_secs";
const OPEN: u64 = 4 * 3600;
const REVIEWER: &str = "approvals_reviewer";
const REVIEW: &str = "auto_review";
const TEXT: &str = "developer_instructions";
const BEGIN: &str = "<!-- >>> agent-pools wake-ups (managed; edits inside are replaced) >>> -->";
const END: &str = "<!-- <<< agent-pools wake-ups <<< -->";
/// The settings added here, `{"added":[…]}`: each once, and none the user or this Codex had.
const STATE: &str = "codex-wake.json";
const FIRST: Duration = Duration::from_secs(30);
const EVERY: Duration = Duration::from_secs(6 * 3600);
const AGAIN: Duration = Duration::from_secs(15 * 60);
/// Codex waits inside `queue` while it is busy, once more than 30 s.
const QUEUE: Duration = Duration::from_secs(300);
const TRIES: u32 = 3;
#[cfg(target_os = "linux")]
const SETTLE: Duration = Duration::from_secs(2);
/// How long a wake-up waits for a daemon that was there when the command began.
#[cfg(target_os = "linux")]
const DAEMON: Duration = Duration::from_secs(600);

/// The command line that starts the next turn when it ends. Nothing comes after the command: agents
/// wrote an `exit` or a syntax error before a last part, which then never ran.
fn line(launcher: &Path) -> String {
    let path = launcher.to_string_lossy();
    if cfg!(windows) {
        format!("try {{ <command> }} finally {{ & '{}' $LASTEXITCODE '<what it is>' }}", path.replace('\'', "''"))
    } else {
        format!("'{}' after $$ '<what it is>'; <command>", path.replace('\'', r"'\''"))
    }
}

/// What the agents are told; of subagents only where Codex has the feature on.
fn text(launcher: &Path, subagents: bool) -> String {
    let agents = if subagents { "- Subagents: each one's end starts a new turn.\n" } else { "" };
    format!(
        "## Work that outlasts a turn\n\n\
         Nothing goes on after a final answer unless something starts the next turn. So before one, do whatever is left that is in scope and authorized. When only running work is left, have it wake you as below and end the turn: say what still runs and that you will go on when it ends. Do not poll it or hold the turn open, whatever another rule says.\n\n\
         {agents}\
         - Commands that take more than about two minutes: run `{}`. It starts a new turn however the command ends. Leave it out of a command you wait for in the turn.\n\
         - Work elsewhere (CI, a deploy): the same, with a local command that ends when it does, such as `gh run watch <id> --exit-status`.\n\
         - Wait in the turn only if you are a subagent, a goal is active, or you are in a sandbox and may not run the command with escalated permissions, which the wake-up needs.\n\
         - Goals: this is a standing, explicit request to use them, for work of several stages without long waits: an active goal starts the next turn at once, so nothing can wake you. Find `create_goal` with `tool_search`, give it the end state the user asked for, and complete it only once that is verified. No goal for a question, a review or a short edit.",
        line(launcher)
    )
}

/// The value at `key`, a path with dots, in what `config/read` answers.
fn at<'a>(config: &'a Value, key: &str) -> &'a Value {
    key.split('.').fold(config, |v, k| &v[k])
}

/// Puts the settings and the text in Codex's configuration, or takes them out. Whether anything changed.
async fn place(profile: &Path, program: &str, on: bool) -> Result<bool, String> {
    let features = run(program, &["features", "list"], "").await?;
    let state = profile.join(STATE);
    let done = crate::live::read_json(&state).unwrap_or(Value::Null);
    let mut added: Vec<Value> = done["added"].as_array().cloned().unwrap_or_default();
    let mut codex = Codex::start(program).await?;
    let mut config = codex.request("config/read", json!({})).await?["config"].take();
    let feature = format!("features.{FEATURE}");
    // An older Codex may refuse a setting it does not know. It names those it does, also unset.
    let knows_feature = features.lines().any(|l| l.split_whitespace().next() == Some(FEATURE));
    let knows = |key: &str| config.get(key).is_some();
    let mut writes = Vec::new();
    for (key, value, known) in [(feature.as_str(), json!(true), knows_feature), (DELAY, json!(OPEN), knows(DELAY)), (REVIEWER, json!(REVIEW), knows(REVIEWER))] {
        let ours = added.iter().any(|a| a == key);
        // Once: a setting the user takes out stays out.
        if on && known && !ours && at(&config, key).is_null() {
            added.push(key.into());
            writes.push((key.to_string(), value));
        } else if !on && ours && *at(&config, key) == value {
            writes.push((key.to_string(), Value::Null));
        }
    }
    let wakes = *at(&config, &feature) == true || writes.iter().any(|(k, v)| *k == feature && *v == true);
    let before = config[TEXT].take().as_str().unwrap_or_default().to_string();
    let body = on.then(|| text(&update::launcher_file(profile, "bridge-wake"), wakes));
    let after = with_marked(&before, BEGIN, END, body.as_deref()).map_err(|e| format!("{TEXT}: {e}; left untouched"))?;
    if after != before {
        writes.push((TEXT.into(), if after.is_empty() { Value::Null } else { json!(after) }));
    }
    if on && done["added"] != json!(added) {
        private::write(&state, json!({ "added": added }).to_string().as_bytes()).map_err(|e| e.to_string())?;
    }
    for (key, value) in &writes {
        codex.request("config/value/write", json!({ "keyPath": key, "value": value, "mergeStrategy": "replace" })).await?;
    }
    codex.close().await;
    if !on {
        let _ = std::fs::remove_file(state);
    }
    Ok(!writes.is_empty())
}

async fn sync(profile: &Path) -> Result<(&'static str, Duration), String> {
    // Another profile (a second one, a test's) is not where this user's Codex looks.
    let codex = models::managed_directory(profile).filter(|c| skill::users_own(c)).is_some_and(|c| skill::apps(&c).len() > 1);
    if !codex {
        return Ok(("no Codex of this user's", EVERY));
    }
    let program = Settings::read(profile).map_err(|e| e.to_string())?.program("codex");
    if super::super::config(profile).map_err(|e| e.to_string())?["codexWake"] == false {
        if profile.join(STATE).exists() {
            place(profile, &program, false).await?;
        }
        return Ok(("turned off here", EVERY));
    }
    if place(profile, &program, true).await? {
        super::super::log(profile, json!({"route":"codex-wake","changed":true}));
    }
    Ok(("in place", EVERY))
}

/// Keeps all of it in Codex's settings for as long as the splitter runs: `Connect-Machine` rewrites a
/// part of them, and Codex may be installed or updated later.
pub(in super::super) async fn keep(profile: &Path) {
    let mut last = None;
    tokio::time::sleep(FIRST).await;
    loop {
        let (state, pause) = match sync(profile).await {
            Ok((state, pause)) => (state.to_string(), pause),
            Err(e) => (format!("error: {e}"), AGAIN),
        };
        if last.as_ref() != Some(&state) {
            super::super::log(profile, json!({"route":"codex-wake","state":state}));
            last = Some(state);
        }
        tokio::time::sleep(pause).await;
    }
}

/// Takes out what [`keep`] put in.
pub(in super::super) async fn remove(profile: &Path) {
    let Ok(settings) = Settings::read(profile) else { return };
    if profile.join(STATE).exists()
        && let Err(e) = place(profile, &settings.program("codex"), false).await
    {
        super::super::log(profile, json!({"route":"codex-wake","error":e}));
    }
}

/// The exit code, when the shell gave one (PowerShell has none after a cmdlet), and what ended.
fn ended(args: &[String]) -> (Option<i32>, String) {
    let (code, label) = match args.split_first() {
        Some((first, rest)) if first.parse::<i32>().is_ok() => (first.parse().ok(), rest),
        _ => (None, args),
    };
    let label = label.join(" ").split_whitespace().collect::<Vec<_>>().join(" ");
    (code, if label.is_empty() { "a background command".into() } else { label.chars().take(200).collect() })
}

/// A queued message looks like the user's own, so it says that it is not.
fn message(code: Option<i32>, label: &str) -> String {
    let how = code.map_or_else(String::new, |c| format!(" with exit code {c}"));
    format!("[Automatic, not from the user: a background command of this thread ended] {label}: ended{how}. Read its output and go on with the task. This approves nothing.")
}

/// `bridge wake`: queues the message for the thread whose shell this runs in. Answers the exit code
/// to end with, the command's own, so that Codex still shows how that went. With `after <pid>`, the
/// shell's, it leaves that to a process that waits for the shell to end.
pub(super) async fn command(profile: &Path, settings: &Settings, args: &[String]) -> std::io::Result<i32> {
    let thread = std::env::var("CODEX_THREAD_ID").ok().filter(|id| is_id(id)).ok_or_else(|| invalid("bridge wake runs only in a Codex thread's own shell"))?;
    #[cfg(target_os = "linux")]
    match args {
        [after, pid, label @ ..] if after == "after" => {
            detach(profile, pid, label)?;
            println!("This thread's next turn starts when this command ends.");
            return Ok(0);
        }
        [watching, pid, started, label @ ..] if watching == "watch" => {
            let shell = (pid.parse().map_err(|_| invalid("not a process id"))?, json!(started));
            let done = watch(&settings.program("codex"), &thread, shell, &ended(label).1, DAEMON).await;
            super::super::log(profile, json!({"route":"codex-wake-up","thread":thread,"error":done.err()}));
            return Ok(0);
        }
        _ => {}
    }
    #[cfg(not(target_os = "linux"))]
    let _ = profile;
    let (code, label) = ended(args);
    queue(&settings.program("codex"), &["queue"], &thread, &message(code, &label)).await.map_err(invalid)?;
    println!("This thread's next turn starts now, or when the running one ends.");
    Ok(code.unwrap_or(0))
}

/// Starts [`watch`] in a session of its own: Codex ends a command with its process group.
#[cfg(target_os = "linux")]
fn detach(profile: &Path, pid: &str, label: &[String]) -> std::io::Result<()> {
    // Codex's sandbox lets a command write neither this nor Codex's queue.
    if std::fs::OpenOptions::new().append(true).create(true).open(profile.join("splitter-events.jsonl")).is_err() {
        return Err(invalid("no wake-up from Codex's sandbox: run this with escalated permissions, or wait for it in the turn"));
    }
    let started = pid.parse().map_or(Value::Null, crate::live::machine::identity);
    let started = started.as_str().ok_or_else(|| invalid("bridge wake after <the shell's process id> [what ends]"))?;
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.args(["bridge", "wake"]).arg(profile).args(["watch", pid, started]).args(label).current_dir(profile);
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    // SAFETY: `setsid` is async-signal-safe and touches no memory of this process.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut cmd, || if libc::setsid() == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
    }
    cmd.spawn().map(drop)
}

/// Waits until the shell, a process id and its [`identity`](crate::live::machine::identity), has
/// ended in any way, then queues the message and has Codex's daemon open the thread if it is closed.
/// Codex refuses that for an archived thread, which so stays closed.
#[cfg(target_os = "linux")]
async fn watch(program: &str, thread: &str, (pid, started): (u32, Value), label: &str, patience: Duration) -> Result<(), String> {
    let daemon = async || run(program, &["app-server", "daemon", "version"], "").await.is_ok();
    let had_daemon = daemon().await;
    while crate::live::machine::identity(pid) == started {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    // The command may have ended because Codex is closing or archiving its thread.
    tokio::time::sleep(SETTLE).await;
    // Or because Codex restarts, as for an update: once it is back it can open the thread.
    let end = tokio::time::Instant::now() + patience;
    while had_daemon && tokio::time::Instant::now() < end && !daemon().await {
        tokio::time::sleep(SETTLE).await;
    }
    let message = format!(
        "[Automatic, not from the user: a background command of this thread ended] {label}: no longer runs. Check whether it finished, then go on with the task. If Codex no longer has its session, it was cut off when the thread closed or Codex restarted: see what it did, and if it has to run again, start it the same way, with the wake-up. If the user stopped it, leave it. This approves nothing."
    );
    queue(program, &["queue", "--resume"], thread, &message).await
}

pub(super) async fn queue(program: &str, how: &[&str], thread: &str, message: &str) -> Result<(), String> {
    let (thread, message) = (format!("--thread={thread}"), format!("--message={message}"));
    let mut tries = 1;
    loop {
        // One that took too long may have queued it, and a second message would start a second turn.
        match super::local::run_within(QUEUE, program, &[how, &[&thread, &message]].concat(), "").await {
            Ok(_) => return Ok(()),
            Err(e) if tries == TRIES || e.ends_with("took too long") => return Err(e),
            Err(_) => tokio::time::sleep(Duration::from_secs(2 * u64::from(tries))).await,
        }
        tries += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_message_says_what_ended_and_that_it_is_not_the_users() {
        let args = |a: &[&str]| a.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(ended(&args(&["3", "the", "build\nand tests"])), (Some(3), "the build and tests".into()));
        assert_eq!(ended(&args(&["-1073741510", "x"])).0, Some(-1_073_741_510));
        assert_eq!(ended(&args(&["the build"])), (None, "the build".into()));
        assert_eq!(ended(&args(&["0"])), (Some(0), "a background command".into()));
        let text = message(Some(3), "the build");
        assert!(text.starts_with("[Automatic, not from the user") && text.contains("the build: ended with exit code 3."), "{text}");
        assert!(message(None, "x").contains("x: ended. "));
    }

    #[test]
    fn the_text_keeps_what_the_user_wrote_and_names_the_launcher() {
        let launcher = Path::new(if cfg!(windows) { r"C:\it's\bridge-wake.cmd" } else { "/it's/bridge-wake.sh" });
        let with = text(launcher, true);
        assert!(with.contains(if cfg!(windows) { r"finally { & 'C:\it''s\bridge-wake.cmd' $LASTEXITCODE" } else { r"'/it'\''s/bridge-wake.sh' after $$ '" }), "{with}");
        assert!(with.contains("Subagents:") && !text(launcher, false).contains("Subagents:"));
        // Every request of every thread carries it.
        assert!(with.len() < 1700, "{}", with.len());
        for own in ["", "Always answer in French.\n"] {
            let once = with_marked(own, BEGIN, END, Some(&with)).unwrap();
            assert!(once.contains(&with) && once.ends_with(if own.is_empty() { "-->\n" } else { own }));
            assert_eq!(with_marked(&once, BEGIN, END, Some(&with)).unwrap(), once);
            assert_eq!(with_marked(&once, BEGIN, END, None).unwrap(), own);
        }
    }

    /// The thread is woken once, however its command ends, and by a Codex that was away meanwhile.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_thread_is_opened_again_when_its_shell_has_ended() {
        let root = std::env::temp_dir().join(format!("codex-watch-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let program = root.join("codex");
        // Its daemon is there at first, away for the next two looks, then back.
        let script = "#!/bin/sh\ncd \"$(dirname \"$0\")\"\necho \"$*\" >> calls\n[ \"$1\" = queue ] && exit 0\ncase $(grep -c daemon calls) in 2|3) exit 1;; esac\n";
        private::write_program(&program, script.as_bytes()).unwrap();
        while std::process::Command::new(&program).arg("features").output().is_err_and(|e| e.kind() == std::io::ErrorKind::ExecutableFileBusy) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut shell = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let started = crate::live::machine::identity(shell.id());
        assert!(started.is_string());
        let calls = || std::fs::read_to_string(root.join("calls")).unwrap_or_default();
        let (name, thread) = (program.to_string_lossy().into_owned(), "00000000-0000-4000-8000-00000000000a");
        let watching = watch(&name, thread, (shell.id(), started), "the build", Duration::from_secs(60));
        let killed = async {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            assert!(!calls().contains("queue"), "it still runs");
            shell.kill().unwrap();
            shell.wait().unwrap();
        };
        tokio::join!(watching, killed).0.unwrap();
        let calls = calls();
        assert_eq!((calls.matches("daemon version").count(), calls.matches("queue").count()), (4, 1), "{calls}");
        assert!(calls.contains(&format!("queue --resume --thread={thread} --message=[Automatic, not from the user")) && calls.contains("the build: no longer runs."), "{calls}");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A stand-in for Codex that keeps its settings in a file and notes what is queued.
    #[cfg(unix)]
    #[tokio::test]
    async fn codex_gets_both_settings_once_and_gives_them_back() {
        let root = std::env::temp_dir().join(format!("codex-wake-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let program = root.join("codex");
        let script = r#"#!/usr/bin/env python3
import json, os, sys
here = os.path.dirname(os.path.abspath(__file__)); file = here + '/config'
if sys.argv[1] == 'features':
    print('goals stable true')
    if not os.path.exists(here + '/old'): print('wake_on_agent_messages   under development  false')
    sys.exit()
if sys.argv[1] == 'queue':
    n = len(open(here + '/queued').readlines()) if os.path.exists(here + '/queued') else 0
    open(here + '/queued', 'a').write(json.dumps(sys.argv[2:]) + '\n')
    sys.exit('busy' if n == 0 else 0)
for line in sys.stdin:
    m = json.loads(line)
    if 'id' not in m: continue
    config = json.load(open(file)); result = {}
    if m['method'] == 'config/read': result = {'config': config}
    if m['method'] == 'config/value/write':
        *path, key = m['params']['keyPath'].split('.'); at = config
        for p in path: at = at.setdefault(p, {})
        at[key] = m['params']['value']
        if at[key] is None: del at[key]
        json.dump(config, open(file, 'w'))
    print(json.dumps({'id': m['id'], 'result': result}), flush=True)
"#;
        private::write_program(&program, script.as_bytes()).unwrap();
        // Another test's child, forked while the file was written, holds it open until it runs its own program.
        while std::process::Command::new(&program).arg("features").output().is_err_and(|e| e.kind() == std::io::ErrorKind::ExecutableFileBusy) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let program = program.to_string_lossy().into_owned();
        let set = |v: Value| std::fs::write(root.join("config"), v.to_string()).unwrap();
        let now = || crate::live::read_json(&root.join("config")).unwrap();

        set(json!({ "features": {}, "developer_instructions": "Mine.\n" }));
        assert!(place(&root, &program, true).await.unwrap());
        assert_eq!(now()["features"][FEATURE], true);
        let text = now()[TEXT].as_str().unwrap().to_string();
        assert!(text.contains("Subagents:") && text.ends_with("Mine.\n"), "{text}");
        assert!(!place(&root, &program, true).await.unwrap(), "a second pass writes nothing");
        assert!(place(&root, &program, false).await.unwrap());
        assert_eq!(now(), json!({ "features": {}, "developer_instructions": "Mine.\n" }));
        assert!(!root.join(STATE).exists());

        // The user's own choice stays, and the text does not promise what is off.
        set(json!({ "features": { FEATURE: false } }));
        place(&root, &program, true).await.unwrap();
        assert!(now()["features"][FEATURE] == false && !now()[TEXT].as_str().unwrap().contains("Subagents:"));
        place(&root, &program, false).await.unwrap();
        assert_eq!(now(), json!({ "features": { FEATURE: false } }), "only the text was put in");
        // What the user takes out after it was added stays out.
        set(json!({}));
        place(&root, &program, true).await.unwrap();
        assert_eq!(now()["features"][FEATURE], true);
        set(json!({ "features": {} }));
        place(&root, &program, true).await.unwrap();
        assert!(now()["features"].get(FEATURE).is_none() && !now()[TEXT].as_str().unwrap().contains("Subagents:"));
        std::fs::remove_file(root.join(STATE)).unwrap();
        // The thread's delay goes the same way, where Codex names it.
        set(json!({ DELAY: null }));
        place(&root, &program, true).await.unwrap();
        assert_eq!(now()[DELAY], OPEN);
        place(&root, &program, false).await.unwrap();
        assert!(now()[DELAY].is_null());
        set(json!({ DELAY: 60 }));
        place(&root, &program, true).await.unwrap();
        place(&root, &program, false).await.unwrap();
        assert_eq!(now()[DELAY], 60);
        // So does the reviewer of approvals; one who chose to be asked still is.
        set(json!({ REVIEWER: null }));
        place(&root, &program, true).await.unwrap();
        assert_eq!(now()[REVIEWER], REVIEW);
        place(&root, &program, false).await.unwrap();
        assert!(now()[REVIEWER].is_null());
        set(json!({ REVIEWER: "user" }));
        place(&root, &program, true).await.unwrap();
        assert_eq!(now()[REVIEWER], "user");
        place(&root, &program, false).await.unwrap();
        // A Codex that does not know the feature is not given it.
        std::fs::write(root.join("old"), "").unwrap();
        set(json!({}));
        place(&root, &program, true).await.unwrap();
        assert!(now().get("features").is_none() && now()[TEXT].is_string(), "{}", now());

        // A refused message is tried again.
        queue(&program, &["queue"], "00000000-0000-4000-8000-00000000000a", "done").await.unwrap();
        let queued = std::fs::read_to_string(root.join("queued")).unwrap();
        assert_eq!(queued.lines().count(), 2, "{queued}");
        assert!(queued.contains("--thread=00000000-0000-4000-8000-00000000000a") && queued.contains("--message=done"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
