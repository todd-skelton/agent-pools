//! The conversations on this machine. Claude Code sessions are found with `claude agents` and
//! ChatGPT (Codex) threads with a short-lived `codex app-server`; a message goes in by
//! `$.session.send` and by `codex queue`. A queued message waits for the thread's turn to end,
//! which can take hours, so the `PostToolUse` hook ([`Local::steer`]) hands it over during the turn.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use super::{App, Sender, Settings, title};
use crate::live::machine::hide_window;

const COMMAND: Duration = Duration::from_secs(30);
/// How long a send waits for `codex queue` before it answers without it. The command waits inside
/// Codex while Codex is busy: 0.4 s when idle, 2 to 6 s during a turn, and once more than 30 s.
const QUEUE: Duration = Duration::from_secs(30);
/// How long a send watches for the thread to take the message.
const PICKUP: Duration = Duration::from_secs(8);
/// How long a send waits for the sender's own title, which it can go without.
const TITLE: Duration = Duration::from_secs(8);
const MARKER: &str = "agent-pools-bridge:";

/// The Claude mod a send loads: its hook sends the message and drops the prompt, so no model runs.
const SENDER: [(&str, &str); 3] = [
    (".claude-plugin/plugin.json", include_str!("sender/plugin.json")),
    ("hooks/hooks.json", include_str!("sender/hooks.json")),
    ("hooks/register.ts", include_str!("sender/register.ts")),
];

pub(super) struct Local {
    claude: String,
    codex: String,
    sender: PathBuf,
    /// An empty file `<thread>.<queued message>` for each message the hook may take off a queue.
    /// What the user queued has none and stays there.
    marks: PathBuf,
    pub(super) queue_wait: Duration,
}

impl Local {
    pub(super) fn new(profile: &Path, settings: &Settings) -> Local {
        Local {
            claude: settings.claude.clone().unwrap_or_else(|| "claude".into()),
            codex: settings.codex.clone().unwrap_or_else(|| "codex".into()),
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

fn thread_title(thread: &Value) -> Option<String> {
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

async fn run(program: &str, args: &[&str], input: &str) -> Result<String, String> {
    let what = format!("{program} {}", args.first().copied().unwrap_or_default());
    let mut cmd = command(program);
    cmd.args(args);
    tokio::time::timeout(COMMAND, finish(cmd, what.clone(), input.into())).await.unwrap_or_else(|_| Err(format!("{what} took too long")))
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
        let error = String::from_utf8_lossy(&out.stderr);
        return Err(format!("{what} failed: {}", error.trim().chars().take(300).collect::<String>()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A `codex app-server` of this call's own. It only reads: no thread is loaded in it, so it never
/// competes with the app to run one.
struct Codex {
    _child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    next: u64,
}

impl Codex {
    async fn start(program: &str) -> Result<Codex, String> {
        let mut child = command(program).arg("app-server").stderr(Stdio::null()).spawn().map_err(|e| format!("could not start {program}: {e}"))?;
        let (stdin, stdout) = (child.stdin.take().expect("piped"), child.stdout.take().expect("piped"));
        let mut codex = Codex { _child: child, stdin, lines: BufReader::new(stdout).lines(), next: 0 };
        let client = json!({ "clientInfo": { "name": "agent-pools-bridge", "version": env!("CARGO_PKG_VERSION") }, "capabilities": { "experimentalApi": true } });
        codex.request("initialize", client).await?;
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

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next += 1;
        let id = self.next;
        self.write(&json!({ "id": id, "method": method, "params": params })).await?;
        let answer = async {
            while let Ok(Some(line)) = self.lines.next_line().await {
                // Its notifications and own requests carry a method.
                let Ok(mut message) = serde_json::from_str::<Value>(&line) else { continue };
                if message["id"] == id && message.get("method").is_none() {
                    return match message["error"]["message"].as_str() {
                        Some(error) => Err(format!("codex {method}: {error}")),
                        None => Ok(message["result"].take()),
                    };
                }
            }
            Err("codex app-server ended".to_string())
        };
        tokio::time::timeout(COMMAND, answer).await.unwrap_or_else(|_| Err(format!("codex {method} took too long")))
    }
}
