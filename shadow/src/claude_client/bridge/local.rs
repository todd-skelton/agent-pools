//! The conversations on this machine. Claude Code sessions are found with `claude agents` and
//! ChatGPT (Codex) threads with a short-lived `codex app-server`; a message goes in by
//! `$.session.send` and by `codex queue`. A queued message waits for the thread's turn to end,
//! which can take hours, so the `PostToolUse` hook ([`Local::steer`]) hands it over during the turn.
//!
//! A new Claude session is a background one (`claude --bg`), which Claude Code's own service runs. A
//! new Codex thread needs a process that has it open until its turn ends: [`hold`].

use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use super::{App, Reply, Sender, Settings, title};
use crate::live::machine::hide_window;

const COMMAND: Duration = Duration::from_secs(30);
/// How long a send waits for `codex queue` before it answers without it. The command waits inside
/// Codex while Codex is busy: 0.4 s when idle, 2 to 6 s during a turn, and once more than 30 s.
const QUEUE: Duration = Duration::from_secs(30);
/// How long a send watches for the thread to take the message.
const PICKUP: Duration = Duration::from_secs(8);
/// How long a send waits for the sender's own title, which it can go without.
const TITLE: Duration = Duration::from_secs(8);
/// How long a start waits for a new Codex thread's first turn to begin before it answers without:
/// 10 s measured, 29 s on a busy machine.
const START: Duration = Duration::from_secs(40);
/// How long [`hold`] waits for an answer of Codex's. Nobody waits for it, and giving up ends the thread.
const PATIENCE: Duration = Duration::from_secs(300);
/// How long [`hold`] keeps an idle thread open: a message queued during the turn starts the next.
const LINGER: Duration = Duration::from_secs(15);
const MARKER: &str = "agent-pools-bridge:";

/// The Claude mod a send loads: its hook sends the message and drops the prompt, so no model runs.
const SENDER: [(&str, &str); 3] = [
    (".claude-plugin/plugin.json", include_str!("sender/plugin.json")),
    ("hooks/hooks.json", include_str!("sender/hooks.json")),
    ("hooks/register.ts", include_str!("sender/register.ts")),
];

pub(super) struct Local {
    pub(super) profile: PathBuf,
    claude: String,
    pub(super) codex: String,
    sender: PathBuf,
    /// An empty file `<thread>.<queued message>` for each message the hook may take off a queue.
    /// What the user queued has none and stays there.
    marks: PathBuf,
    pub(super) queue_wait: Duration,
}

impl Local {
    pub(super) fn new(profile: &Path, settings: &Settings) -> Local {
        Local {
            profile: profile.to_path_buf(),
            claude: settings.program("claude"),
            codex: settings.program("codex"),
            sender: profile.join("bridge-sender"),
            marks: profile.join("bridge-queued"),
            queue_wait: QUEUE,
        }
    }

    /// Conversations of `app`, or of both. An app that cannot be asked is named, not an error:
    /// a machine may have only one of them.
    pub(super) async fn list(&self, app: Option<App>, search: Option<&str>, limit: usize) -> Value {
        let claude = async {
            if app == Some(App::ChatGpt) { return Ok(Vec::new()) }
            self.sessions(search, limit).await
        };
        let chatgpt = async {
            if app == Some(App::Claude) { return Ok(Vec::new()) }
            self.threads(search, limit).await
        };
        let (claude, chatgpt) = tokio::join!(claude, chatgpt);
        let mut unavailable = serde_json::Map::new();
        let mut conversations = Vec::new();
        for (app, found) in [("claude", claude), ("chatgpt", chatgpt)] {
            match found {
                Ok(found) => conversations.extend(found),
                Err(error) => drop(unavailable.insert(app.into(), error.into())),
            }
        }
        let mut listed = json!({ "conversations": conversations });
        if !unavailable.is_empty() {
            listed["unavailable"] = unavailable.into();
        }
        listed
    }

    pub(super) async fn send(&self, app: App, id: &str, text: &str, sender: &Sender) -> Result<Value, String> {
        match app {
            App::Claude => self.to_claude(id, text, sender).await,
            App::ChatGpt => self.to_chatgpt(id, text).await,
        }
    }

    /// A new conversation in `folder`, with this machine's own settings and permissions. Answers when
    /// its first turn has begun, not when it is done.
    pub(super) async fn start(&self, app: App, folder: &str, name: &str, text: &str, reply: Option<Reply>) -> Result<Value, String> {
        self.begin(app, folder, name, text, reply, None).await
    }

    /// Goes on with the conversation `id`, which nothing has open, as [`Local::start`] does with a new one.
    pub(super) async fn resume(&self, app: App, id: &str, folder: &str, name: &str, text: &str) -> Result<Value, String> {
        self.begin(app, folder, name, text, None, Some(id)).await
    }

    async fn begin(&self, app: App, folder: &str, name: &str, text: &str, reply: Option<Reply>, resume: Option<&str>) -> Result<Value, String> {
        check_folder(folder)?;
        let (id, status, note) = match app {
            App::Claude => (self.new_session(folder, name, text, resume).await?, "started", "It runs in the background with that computer's permission settings, and waits there if it needs an approval. `claude agents` there shows it."),
            App::ChatGpt => match self.new_thread(NewThread { folder: folder.into(), name: name.into(), text: text.into(), reply, resume: resume.map(String::from) }).await? {
                (id, true) => (Some(id), "started", "It runs with that computer's permission settings; whatever needs an approval is declined, as nobody is there to ask. The ChatGPT app there lists it."),
                (id, false) => (Some(id), "starting", "Codex is slow and has not begun the work yet. It keeps trying, so do not start another."),
            },
        };
        Ok(json!({ "status": status, "app": app, "conversation_id": id, "title": name, "folder": folder, "note": note }))
    }

    /// What the user calls the conversation `id`, if that can be told soon.
    pub(super) async fn title_of(&self, app: App, id: &str) -> Option<String> {
        tokio::time::timeout(TITLE, self.find_title(app, id)).await.ok().flatten()
    }

    async fn find_title(&self, app: App, id: &str) -> Option<String> {
        match app {
            App::Claude => self.agents().await.ok()?.into_iter().find(|s| s["sessionId"] == id)?["name"].as_str().map(String::from),
            App::ChatGpt => {
                let mut codex = Codex::start(&self.codex).await.ok()?;
                thread_title(&codex.request("thread/read", json!({ "threadId": id })).await.ok()?["thread"])
            }
        }
    }

    // ---- Claude

    async fn agents(&self) -> Result<Vec<Value>, String> {
        let out = run(&self.claude, &["agents", "--json"], "").await?;
        serde_json::from_str(&out).map_err(|_| "claude agents did not answer with JSON".into())
    }

    async fn sessions(&self, search: Option<&str>, limit: usize) -> Result<Vec<Value>, String> {
        let search = search.unwrap_or_default().to_lowercase();
        let mut sessions = self.agents().await?;
        sessions.retain(|s| s["name"].as_str().unwrap_or_default().to_lowercase().contains(&search));
        sessions.truncate(limit);
        Ok(sessions
            .iter()
            .map(|s| json!({ "app": App::Claude, "conversation_id": s["sessionId"], "title": title(s["name"].as_str()), "folder": s["cwd"], "status": s["status"] }))
            .collect())
    }

    async fn to_claude(&self, id: &str, text: &str, sender: &Sender) -> Result<Value, String> {
        let sessions = self.agents().await?;
        let target = sessions.iter().find(|s| s["sessionId"] == id).ok_or("no running Claude session has that id; list the conversations again")?;
        self.write_sender().map_err(|e| format!("could not write the sender: {e}"))?;
        let dir = self.sender.to_string_lossy();
        let app = if sender.app == App::Claude { "Claude" } else { "ChatGPT" };
        let name = format!("{app}: {}", title(sender.title.as_deref()));
        let args = [
            "-p", "--plugin-dir", &dir, "--name", &name, "--tools", "SendMessage", "--strict-mcp-config", "--setting-sources", "",
            "--no-session-persistence", "--output-format", "json",
        ];
        let prompt = json!({ "agentPoolsBridge": 1, "sessionId": id, "text": text }).to_string();
        let sent = sent(&run(&self.claude, &args, &prompt).await?)?;
        if sent["isDelivered"] != true {
            return Err(format!("not delivered: {}", sent["reason"].as_str().unwrap_or("no reason given")));
        }
        Ok(json!({
            "status": "delivered",
            "title": title(target["name"].as_str()),
            "note": "The session has the message and reads it at its next step. One that bypasses permission prompts may hold it for its user first.",
        }))
    }

    /// Its id, unless Claude Code started it without listing it soon.
    async fn new_session(&self, folder: &str, name: &str, text: &str, resume: Option<&str>) -> Result<Option<String>, String> {
        let mut start = command(&self.claude);
        start.arg("--bg");
        if let Some(id) = resume {
            start.args(["--resume", id]);
        }
        // The text starts with the envelope's bracket, so it cannot be taken for an option.
        start.args([&format!("--name={name}"), text]).current_dir(folder);
        let out = tokio::time::timeout(COMMAND, finish(start, format!("{} --bg", self.claude), String::new()))
            .await
            .map_err(|_| "claude --bg took too long; the session may still start")??;
        let short = background_id(&out).ok_or("claude --bg did not say which session it started; it needs an update")?;
        for _ in 0..5 {
            let sessions = self.agents().await.unwrap_or_default();
            if let Some(id) = sessions.iter().find(|s| s["id"] == short).and_then(|s| s["sessionId"].as_str()) {
                return Ok(Some(id.into()));
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Ok(None)
    }

    fn write_sender(&self) -> std::io::Result<()> {
        for (name, text) in SENDER {
            let file = self.sender.join(name);
            if !std::fs::read_to_string(&file).is_ok_and(|now| now == text) {
                std::fs::create_dir_all(file.parent().unwrap_or(&self.sender))?;
                super::super::private::write(&file, text.as_bytes())?;
            }
        }
        Ok(())
    }

    // ---- ChatGPT

    async fn threads(&self, search: Option<&str>, limit: usize) -> Result<Vec<Value>, String> {
        let mut codex = Codex::start(&self.codex).await?;
        let params = json!({ "limit": limit, "searchTerm": search.filter(|s| !s.is_empty()), "archived": false, "sortKey": "updated_at", "useStateDbOnly": true });
        let listed = codex.request("thread/list", params).await?;
        Ok(listed["data"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| {
                let updated = t["updatedAt"].as_i64().and_then(|s| chrono::DateTime::from_timestamp(s, 0)).map(|d| d.to_rfc3339());
                json!({ "app": App::ChatGpt, "conversation_id": t["id"], "title": title(thread_title(t).as_deref()), "folder": t["cwd"], "updated": updated })
            })
            .collect())
    }

    async fn to_chatgpt(&self, id: &str, text: &str) -> Result<Value, String> {
        let mut queue = command(&self.codex);
        // Never stopped halfway: the sender could not tell whether the message went in.
        queue.args(["queue", &format!("--thread={id}"), &format!("--message={text}")]).kill_on_drop(false);
        let (what, marks, thread_id) = (format!("{} queue", self.codex), self.marks.clone(), id.to_string());
        let queue = tokio::spawn(async move {
            let out = finish(queue, what, String::new()).await?;
            let queued = out.split_once("Queued message ").and_then(|(_, rest)| rest.split_whitespace().next()).filter(|id| super::is_id(id));
            let queued = queued.ok_or("codex queue did not confirm the message")?.to_string();
            // Without its mark the message still arrives, when the turn ends.
            let _ = std::fs::create_dir_all(&marks).and_then(|()| std::fs::write(marks.join(format!("{thread_id}.{queued}")), ""));
            Ok::<_, String>(queued)
        });
        let Ok(queued) = tokio::time::timeout(self.queue_wait, queue).await else {
            return Ok(json!({ "status": "pending", "note": "Codex is busy and has not confirmed the message yet. It keeps trying, so do not send it again." }));
        };
        let queued = queued.map_err(|e| format!("codex queue: {e}"))??;

        // The message is sent. What follows only tells the sender more, so it may not take long:
        // a first start of Codex can (12 s measured).
        let mut thread = None;
        let taken = tokio::time::timeout(PICKUP, self.taken(id, &queued, &mut thread)).await.is_ok_and(|taken| taken.is_ok());
        if taken {
            // Else the next tool call would start Codex to look for it.
            let _ = std::fs::remove_file(self.marks.join(format!("{id}.{queued}")));
        }
        let (status, note) = if taken {
            ("delivered", "The thread has the message: in the turn it was running, or as a new one.")
        } else {
            ("queued", "In the thread's queue, not read yet. A running turn reads it after its current tool call if that machine's user trusted the bridge's Codex hook, else when the turn ends. A closed thread reads it when it is next opened in ChatGPT.")
        };
        Ok(json!({ "status": status, "title": thread, "note": note }))
    }

    /// Starts [`hold`] in a process of its own, which outlives this one, the splitter. The thread's id, and whether
    /// its first turn has begun.
    async fn new_thread(&self, thread: NewThread) -> Result<(String, bool), String> {
        let program = std::env::current_exe().map_err(|e| format!("could not find this program: {e}"))?;
        let mut holder = command(&program.to_string_lossy());
        holder.args(["bridge", "hold"]).arg(&self.profile).stderr(Stdio::null()).kill_on_drop(false);
        #[cfg(windows)]
        holder.creation_flags(crate::live::machine::CREATE_NO_WINDOW | crate::live::machine::CREATE_NEW_PROCESS_GROUP);
        let mut holder = holder.spawn().map_err(|e| format!("could not start the thread's process: {e}"))?;
        let mut stdin = holder.stdin.take().expect("piped");
        stdin.write_all(json!(thread).to_string().as_bytes()).await.map_err(|e| format!("the thread's process: {e}"))?;
        drop(stdin);
        let mut lines = BufReader::new(holder.stdout.take().expect("piped")).lines();
        let mut id = None;
        let begun = tokio::time::timeout(START, async {
            while let Ok(Some(line)) = lines.next_line().await {
                let said: Value = serde_json::from_str(&line).unwrap_or_default();
                if let Some(error) = said["error"].as_str() {
                    return Err(error.to_string());
                }
                if said["begun"] == true {
                    return Ok(());
                }
                id = said["id"].as_str().map(String::from).or(id.take());
            }
            Err("the thread's process ended early".into())
        })
        .await;
        match (begun, id) {
            (Ok(Err(error)), _) => Err(error),
            (Ok(Ok(())), Some(id)) => Ok((id, true)),
            (Err(_), Some(id)) => Ok((id, false)),
            (_, None) => Err("codex took too long; the thread may still start".into()),
        }
    }

    /// Codex's `PostToolUse` hook: takes the bridge's messages off the queue of the thread that
    /// `event` comes from. Returns their text, which the running turn reads next. It runs after
    /// every tool call, so it starts Codex only when a message is marked.
    pub(super) async fn steer(&self, event: &Value) -> Result<Option<String>, String> {
        // A subagent's event carries its parent's id, and the message is for the parent.
        let Some(id) = event["session_id"].as_str().filter(|id| super::is_id(id) && event["agent_id"].is_null()) else { return Ok(None) };
        let prefix = format!("{id}.");
        let mut marked: Vec<String> = std::fs::read_dir(&self.marks)
            .into_iter()
            .flatten()
            .filter_map(|f| f.ok()?.file_name().to_str()?.strip_prefix(&prefix).map(String::from))
            .collect();
        if marked.is_empty() {
            return Ok(None);
        }
        let mut codex = Codex::start(&self.codex).await?;
        let mut texts = Vec::new();
        for message in codex.queue(id).await? {
            let Some(queued) = message["id"].as_str().filter(|q| marked.iter().any(|m| m == q)).map(String::from) else { continue };
            let Some(text) = message["input"][0]["text"].as_str() else { continue };
            // Codex deletes it once, so hooks of parallel tool calls and the queue itself cannot
            // both deliver it.
            match codex.request("thread/queue/delete", json!({ "threadId": id, "queuedSubmissionId": queued })).await {
                Ok(answer) if answer["deleted"] == true => texts.push(text.to_string()),
                Ok(_) => {}
                // The mark stays for the next tool call. What was taken before must still go out.
                Err(_) => marked.retain(|m| *m != queued),
            }
        }
        for queued in marked {
            let _ = std::fs::remove_file(self.marks.join(format!("{prefix}{queued}")));
        }
        Ok(Some(texts.join("\n\n")).filter(|t| !t.is_empty()))
    }

    /// Waits until `queued` has left the queue of thread `id`: the hook took it, or the process
    /// that has the thread open started it. Puts the thread's title in `name` on the way.
    async fn taken(&self, id: &str, queued: &str, name: &mut Option<String>) -> Result<(), String> {
        let mut codex = Codex::start(&self.codex).await?;
        let read = codex.request("thread/read", json!({ "threadId": id })).await?;
        *name = Some(title(thread_title(&read["thread"]).as_deref()));
        loop {
            if !codex.queue(id).await?.iter().any(|m| m["id"] == queued) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

/// The new thread, on [`hold`]'s stdin.
#[derive(Serialize, Deserialize)]
struct NewThread {
    folder: String,
    name: String,
    text: String,
    /// Gets the first turn's final message.
    reply: Option<Reply>,
    /// The thread to go on with, instead of a new one.
    resume: Option<String>,
}

pub(super) fn check_folder(folder: &str) -> Result<(), String> {
    if !Path::new(folder).is_absolute() || !Path::new(folder).is_dir() {
        return Err(format!("there is no folder {folder} on that computer; give the full path of one that exists, such as a folder list_conversations shows there"));
    }
    Ok(())
}

/// `bridge hold`: starts the thread stdin describes, says on stdout how that goes, a line each (`id`,
/// then `begun`, or `error`), and has the thread open until it is idle. Then the app can open it.
pub(super) async fn hold(profile: &Path, settings: &Settings) -> std::io::Result<()> {
    let thread: NewThread = serde_json::from_reader(std::io::stdin().lock())?;
    // Whoever asked may have stopped waiting; the thread goes on without them.
    let say = |line: Value| drop(writeln!(std::io::stdout(), "{line}"));
    let report = async |text: String| {
        if let Some(reply) = &thread.reply {
            reply.send(profile, settings, &thread.name, &text).await;
        }
    };
    let held = run_thread(&settings.program("codex"), &thread, LINGER, say, report).await;
    if let Err(error) = &held {
        // The caller hears only of what fails before the turn begins.
        crate::claude_client::log(profile, json!({"route":"bridge-thread","error":error}));
        say(json!({ "error": error }));
    }
    held.map_err(super::invalid)
}

async fn run_thread(program: &str, thread: &NewThread, linger: Duration, say: impl Fn(Value), report: impl AsyncFnOnce(String)) -> Result<(), String> {
    let mut codex = Codex::start(program).await?;
    codex.patience = PATIENCE;
    let started = match &thread.resume {
        Some(id) => codex.request("thread/resume", json!({ "threadId": id, "excludeTurns": true })).await?,
        None => codex.request("thread/start", json!({ "cwd": thread.folder })).await?,
    };
    let id = started["thread"]["id"].as_str().filter(|id| super::is_id(id)).ok_or("codex did not name the new thread")?;
    say(json!({ "id": id }));
    let input = json!([{ "type": "text", "text": thread.text, "text_elements": [] }]);
    codex.request("turn/start", json!({ "threadId": id, "input": input })).await?;
    say(json!({ "begun": true }));
    // Without it the app shows the start of the text.
    let _ = codex.request("thread/name/set", json!({ "threadId": id, "name": thread.name })).await;
    let last = codex.until_idle(id, true, Duration::ZERO).await?;
    let report = report(last.unwrap_or_else(|| "The thread's turn ended without a final message. It may have failed; look at it there.".into()));
    // A report that has to wait for its receiver does not keep the thread open.
    let ((), closed) = tokio::join!(report, async {
        codex.until_idle(id, false, linger).await?;
        codex.close().await;
        Ok(())
    });
    closed
}

/// What a client with no user answers to a request of Codex's; `None` when it has no answer.
fn unattended(method: &str) -> Option<Value> {
    match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => Some(json!({ "decision": "decline" })),
        "item/permissions/requestApproval" => Some(json!({ "permissions": {}, "scope": "turn" })),
        "item/tool/requestUserInput" => Some(json!({ "answers": {} })),
        "mcpServer/elicitation/request" => Some(json!({ "action": "decline", "content": null, "_meta": null })),
        _ => None,
    }
}

/// The short id in `backgrounded · 3b03a863 · <name>`.
fn background_id(output: &str) -> Option<String> {
    let (_, rest) = output.split_once("backgrounded")?;
    rest.split_whitespace().find(|w| w.len() == 8 && w.bytes().all(|b| b.is_ascii_hexdigit())).map(String::from)
}

pub(super) fn thread_title(thread: &Value) -> Option<String> {
    ["name", "preview"].iter().find_map(|k| thread[k].as_str().filter(|t| !t.trim().is_empty())).map(String::from)
}

/// What the sender's hook reported, from the one-shot run's JSON result.
fn sent(output: &str) -> Result<Value, String> {
    let result: Value = serde_json::from_str(output).map_err(|_| "the Claude sender did not answer with JSON")?;
    let result = result["result"].as_str().unwrap_or_default();
    let (_, report) = result.split_once(MARKER).ok_or("the Claude sender's mod did not run; it needs Claude Code 2.1.287 or later with mods allowed")?;
    serde_json::from_str(report).map_err(|_| "the Claude sender's report is not JSON".into())
}

fn command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).kill_on_drop(true);
    hide_window(&mut cmd);
    cmd
}

pub(super) async fn run(program: &str, args: &[&str], input: &str) -> Result<String, String> {
    run_within(COMMAND, program, args, input).await
}

pub(super) async fn run_within(limit: Duration, program: &str, args: &[&str], input: &str) -> Result<String, String> {
    let what = format!("{program} {}", args.first().copied().unwrap_or_default());
    let mut cmd = command(program);
    cmd.args(args);
    tokio::time::timeout(limit, finish(cmd, what.clone(), input.into())).await.unwrap_or_else(|_| Err(format!("{what} took too long")))
}

/// Runs `cmd`, which errors call `what`, to its end; its output.
async fn finish(mut cmd: Command, what: String, input: String) -> Result<String, String> {
    let mut child = cmd.stderr(Stdio::piped()).spawn().map_err(|e| format!("could not start {what}: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        // A program that does not read its input may have closed it.
        let _ = stdin.write_all(input.as_bytes()).await;
    }
    let out = child.wait_with_output().await.map_err(|e| format!("{what}: {e}"))?;
    if !out.status.success() {
        let said = if out.stderr.trim_ascii().is_empty() { &out.stdout } else { &out.stderr };
        return Err(format!("{what} failed: {}", String::from_utf8_lossy(said).trim().chars().take(300).collect::<String>()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A `codex app-server` of this call's own. No thread is loaded in it but one it started itself, so
/// it never competes with the app to run one.
pub(in crate::claude_client) struct Codex {
    child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    next: u64,
    /// Its notifications and own requests that came while [`Codex::request`] waited for an answer.
    passed: VecDeque<Value>,
    pub(super) patience: Duration,
    /// Where it keeps its threads.
    pub(super) home: PathBuf,
}

impl Codex {
    pub(in crate::claude_client) async fn start(program: &str) -> Result<Codex, String> {
        let mut child = command(program).arg("app-server").stderr(Stdio::null()).spawn().map_err(|e| format!("could not start {program}: {e}"))?;
        let (stdin, stdout) = (child.stdin.take().expect("piped"), child.stdout.take().expect("piped"));
        let mut codex = Codex { child, stdin, lines: BufReader::new(stdout).lines(), next: 0, passed: VecDeque::new(), patience: COMMAND, home: PathBuf::new() };
        let client = json!({ "clientInfo": { "name": "agent-pools-bridge", "version": env!("CARGO_PKG_VERSION") }, "capabilities": { "experimentalApi": true } });
        let begun = codex.request("initialize", client).await?;
        codex.home = begun["codexHome"].as_str().unwrap_or_default().into();
        codex.write(&json!({ "method": "initialized" })).await?;
        Ok(codex)
    }

    async fn write(&mut self, message: &Value) -> Result<(), String> {
        self.stdin.write_all(format!("{message}\n").as_bytes()).await.map_err(|e| format!("codex app-server: {e}"))
    }

    /// The messages waiting for thread `id`, first to last. Experimental in Codex.
    async fn queue(&mut self, id: &str) -> Result<Vec<Value>, String> {
        match self.request("thread/queue/list", json!({ "threadId": id, "limit": 100 })).await?["data"].take() {
            Value::Array(waiting) => Ok(waiting),
            _ => Err("unexpected queue listing".into()),
        }
    }

    /// Waits until thread `id`, `busy` or not now, has been idle for `linger`, and answers what Codex
    /// asks on the way. The last message its agent wrote meanwhile.
    pub(super) async fn until_idle(&mut self, id: &str, mut busy: bool, linger: Duration) -> Result<Option<String>, String> {
        let mut last = None;
        loop {
            let message = match self.passed.pop_front() {
                Some(message) => message,
                None => {
                    let line = if busy {
                        self.lines.next_line().await
                    } else {
                        match tokio::time::timeout(linger, self.lines.next_line()).await {
                            Ok(line) => line,
                            Err(_) => return Ok(last),
                        }
                    };
                    let line = line.ok().flatten().ok_or("codex app-server ended")?;
                    let Ok(message) = serde_json::from_str(&line) else { continue };
                    message
                }
            };
            let method = message["method"].as_str().unwrap_or_default();
            if let Some(request) = message.get("id").filter(|_| !method.is_empty()) {
                let answer = match unattended(method) {
                    Some(result) => json!({ "id": request, "result": result }),
                    None => json!({ "id": request, "error": { "code": -32601, "message": "nobody is there to answer" } }),
                };
                self.write(&answer).await?;
            } else if message["params"]["threadId"] == id {
                match method {
                    "item/completed" if message["params"]["item"]["type"] == "agentMessage" => {
                        last = message["params"]["item"]["text"].as_str().filter(|t| !t.trim().is_empty()).map(String::from).or(last);
                    }
                    "turn/started" => busy = true,
                    "turn/completed" => busy = false,
                    "thread/status/changed" => busy = message["params"]["status"]["type"] == "active",
                    _ => {}
                }
            }
        }
    }

    /// Lets it write what it has and end by itself.
    pub(in crate::claude_client) async fn close(self) {
        let Codex { mut child, stdin, .. } = self;
        drop(stdin);
        let _ = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
    }

    pub(in crate::claude_client) async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next += 1;
        let id = self.next;
        self.write(&json!({ "id": id, "method": method, "params": params })).await?;
        let answer = async {
            while let Ok(Some(line)) = self.lines.next_line().await {
                // Its notifications and own requests carry a method.
                let Ok(mut message) = serde_json::from_str::<Value>(&line) else { continue };
                if message.get("method").is_some() {
                    self.passed.push_back(message);
                    continue;
                }
                if message["id"] == id {
                    return match message["error"]["message"].as_str() {
                        Some(error) => Err(format!("codex {method}: {error}")),
                        None => Ok(message["result"].take()),
                    };
                }
            }
            Err("codex app-server ended".to_string())
        };
        tokio::time::timeout(self.patience, answer).await.unwrap_or_else(|_| Err(format!("codex {method} took too long")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_sessions_id_is_read_from_what_claude_prints() {
        let printed = "Starting background service…\nbackgrounded · 3b03a863 · deadbeef fix\n  claude attach 3b03a863    open in this terminal\n";
        assert_eq!(background_id(printed).as_deref(), Some("3b03a863"));
        assert_eq!(background_id("Workspace not trusted."), None);
    }

    /// Stand-ins for both apps' commands, which note what they were given.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_new_conversation_gets_its_folder_name_and_text() {
        const ID: &str = "00000000-0000-4000-8000-00000000000a";
        let root = std::env::temp_dir().join(format!("bridge-start-{}", uuid::Uuid::new_v4().simple()));
        let folder = root.join("work");
        std::fs::create_dir_all(&folder).unwrap();
        let app = |name: &str, script: &str| {
            std::fs::write(root.join(format!("{name}.ps1")), script).unwrap();
            let file = root.join(format!("{name}.cmd"));
            std::fs::write(&file, format!("@powershell -NoProfile -ExecutionPolicy Bypass -File \"%~dp0{name}.ps1\" %*\r\n")).unwrap();
            file.to_string_lossy().into_owned()
        };
        let noted = |name: &str| std::fs::read_to_string(root.join(name)).unwrap_or_default();

        let claude = app(
            "claude",
            r#"if ($args[0] -eq 'agents') { '[{"id":"0a0b0c0d","sessionId":"00000000-0000-4000-8000-00000000000a"}]'; exit }
Set-Content -LiteralPath "$PSScriptRoot\claude-got" -Value (@((Get-Location).Path) + $args)
'backgrounded - 0a0b0c0d - x'
"#,
        );
        let local = Local::new(&root, &Settings { claude: Some(claude), ..Settings::default() });
        let started = local.start(App::Claude, &folder.to_string_lossy(), "Fix it", "[From x] do it", None).await.unwrap();
        assert_eq!((&started["status"], &started["conversation_id"]), (&json!("started"), &json!(ID)), "{started}");
        let got = noted("claude-got");
        assert_eq!(got.lines().collect::<Vec<_>>(), [&*folder.to_string_lossy(), "--bg", "--name=Fix it", "[From x] do it"], "{got}");

        // An approval in the first turn, asked before `turn/start` is answered, is declined; a
        // subagent's end is not the thread's; and a message queued meanwhile starts another turn.
        let codex = app(
            "codex",
            r#"function Say($text) { [Console]::Out.WriteLine($text) }
$id = '00000000-0000-4000-8000-00000000000a'
while ($null -ne ($line = [Console]::In.ReadLine())) {
  Add-Content -LiteralPath "$PSScriptRoot\codex-got" -Value $line
  $m = $line | ConvertFrom-Json
  if ($m.method -eq 'thread/start') { Say ('{"id":' + $m.id + ',"result":{"thread":{"id":"' + $id + '"}}}') }
  elseif ($m.method -eq 'turn/start') {
    Say ('{"method":"item/commandExecution/requestApproval","id":"ask","params":{"threadId":"' + $id + '"}}')
    Say ('{"id":' + $m.id + ',"result":{}}')
  }
  elseif ($m.id -eq 'ask') {
    Say '{"method":"turn/completed","params":{"threadId":"another"}}'
    Say '{"method":"item/completed","params":{"threadId":"another","item":{"type":"agentMessage","text":"not this"}}}'
    foreach ($text in 'working', 'all done') { Say ('{"method":"item/completed","params":{"threadId":"' + $id + '","item":{"type":"agentMessage","text":"' + $text + '"}}}') }
    Say ('{"method":"turn/completed","params":{"threadId":"' + $id + '"}}')
    Say ('{"method":"turn/started","params":{"threadId":"' + $id + '"}}')
    Start-Sleep -Milliseconds 1500
    Add-Content -LiteralPath "$PSScriptRoot\codex-got" -Value 'second turn over'
    Say ('{"method":"thread/status/changed","params":{"threadId":"' + $id + '","status":{"type":"idle"}}}')
  }
  elseif ($null -ne $m.id) { Say ('{"id":' + $m.id + ',"result":{}}') }
}
Add-Content -LiteralPath "$PSScriptRoot\codex-got" -Value 'closed'
"#,
        );
        let thread = NewThread { folder: folder.to_string_lossy().into(), name: "Fix it".into(), text: "do it".into(), reply: None, resume: None };
        let said = std::cell::RefCell::new(Vec::new());
        let say = |line| said.borrow_mut().push(line);
        run_thread(&codex, &thread, Duration::from_millis(500), say, async |report| say(json!(report))).await.unwrap();
        assert_eq!(said.take(), [json!({ "id": ID }), json!({ "begun": true }), json!("all done")]);
        let got = noted("codex-got");
        assert!(got.contains(r#""decision":"decline""#), "{got}");
        assert!(got.contains(r#""name":"Fix it""#) && got.contains(r#""text":"do it""#), "{got}");
        assert_eq!(got.lines().rev().take(2).collect::<Vec<_>>(), ["closed", "second turn over"], "{got}");
        let failed = run_thread("no-such-codex", &thread, Duration::ZERO, |_| unreachable!(), async |_| unreachable!()).await;
        assert!(failed.unwrap_err().contains("could not start no-such-codex"));
        let _ = std::fs::remove_dir_all(root);
    }
}
