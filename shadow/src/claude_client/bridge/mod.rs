//! `bridge`: lets the agents in the Claude and ChatGPT (Codex) apps message each other's
//! conversations and start new ones, on this machine and on the pool's other machines.
//!
//! | Part | Runs in | Does |
//! |---|---|---|
//! | [`mcp`] | both apps, as an MCP server (`bridge mcp`) | the tools; delivers on this machine itself, and asks the pool's gateway for another |
//! | [`receive`] | the splitter | takes the requests other machines send this one, and delivers them |
//! | [`local`] | either | lists, messages and starts the conversations on this machine |
//! | [`local::hold`] | a process of its own (`bridge hold`) | runs a Codex thread the bridge started until its turn ends |
//! | [`archive`] | either asks, the splitter does it | archives a Codex thread once it is done and nothing has it open |
//! | [`restart`] | a process of its own (`bridge restart`) | restarts the ChatGPT app on Windows, for a user who is away |
//! | [`transfer`] | either | copies a conversation to another machine, and takes one in |
//! | [`programs`] | either | finds the apps' commands |
//! | [`hook`] | both apps, after each tool call (`bridge hook`) | gives a running turn the messages queued for it, and news of the quota |
//! | [`tools`] | the splitter, at startup | puts the MCP server in both apps' settings, once |
//! | [`refused`] | the splitter | starts a Codex thread again, once, that stopped because a model declined |
//! | [`wake`] | the splitter; a Codex thread's shell (`bridge wake`) | has the end of a subagent or a background command start a Codex thread's next turn |
//!
//! Every machine registered with the pool may send, unless `splitter.json` says otherwise: the
//! owner registers only machines they trust. A message starts work in an agent with this user's
//! access. The gateway vouches for the sending machine's name, and this machine checks it again.

pub(super) mod archive;
mod local;
mod mcp;
mod programs;
pub(super) mod refused;
mod restart;
pub(super) mod tools;
mod transfer;
pub(super) mod wake;

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use local::Local;
pub(super) use local::Codex;
pub(super) use programs::installed;

const PATH: &str = "/v1/agent-pools/bridge";
const USAGE: &str = "usage: bridge mcp|hook|hold|restart|receive|status <client-dir>\n       bridge transfer <client-dir> <claude|chatgpt> <conversation-id> <machine> <folder-there> [message]\n       bridge wake <client-dir> [exit-code] [what ended]\n       bridge wake <client-dir> after <shell-pid> [what ends]";
/// Below the gateway's own limit, so a slow machine still answers that it was slow.
const HANDLE: Duration = Duration::from_secs(50);
const MAX_ANSWER: usize = 512 * 1024;
/// Characters. `codex queue` takes the text as an argument, and Windows allows 32,767 in all.
const MAX_MESSAGE: usize = 20_000;

fn invalid(message: impl Into<String>) -> std::io::Error {
    std::io::Error::other(message.into())
}

/// `splitter.json`'s `bridge`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Settings {
    /// The registered machines that may list, message and start this machine's conversations: `*`
    /// (the default) for all of them, none for nobody.
    #[serde(default = "every_machine")]
    accept_from: Vec<String>,
    /// This machine's registered key, when the client's own (`super::key`) is the pool proxy's.
    key_file: Option<PathBuf>,
    /// The programs, when they are not where [`programs`] looks.
    claude: Option<String>,
    codex: Option<String>,
}

fn every_machine() -> Vec<String> {
    vec![pools_gateway::bridge::ANY.into()]
}

impl Default for Settings {
    fn default() -> Settings {
        Settings { accept_from: every_machine(), key_file: None, claude: None, codex: None }
    }
}

impl Settings {
    /// The `bridge` of a splitter configuration; the default without one.
    pub(super) fn of(config: &Value) -> std::io::Result<Settings> {
        let Some(bridge) = config.get("bridge") else { return Ok(Settings::default()) };
        let settings: Settings = serde_json::from_value(bridge.clone()).map_err(|e| invalid(format!("Invalid splitter.json bridge: {e}")))?;
        if settings.key_file.as_ref().is_some_and(|p| !p.is_absolute()) {
            return Err(invalid("Invalid splitter.json bridge.keyFile; it must be an absolute path"));
        }
        Ok(settings)
    }

    pub(super) fn read(profile: &Path) -> std::io::Result<Settings> {
        Settings::of(&super::config(profile)?)
    }

    fn accepts(&self, machine: &str) -> bool {
        pools_gateway::bridge::accepts(&self.accept_from, machine)
    }

    /// The command for `app`, `claude` or `codex`.
    pub(super) fn program(&self, app: &'static str) -> String {
        let set = if app == "claude" { &self.claude } else { &self.codex };
        set.clone().unwrap_or_else(|| programs::find(app))
    }

    pub(super) fn key(&self, profile: &Path) -> PathBuf {
        self.key_file.clone().unwrap_or_else(|| super::key::default_file(profile))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum App {
    Claude,
    ChatGpt,
}

/// The conversation a message comes from.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Sender {
    app: App,
    title: Option<String>,
    /// Where an answer goes, when one is wanted.
    reply_to: Option<String>,
    /// What the user said in that conversation to ask for this, in their own words. A client from
    /// before it drops it, and says the message carries no approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user_said: Option<String>,
}

/// The longest quote of the user a message carries.
const MAX_QUOTE: usize = 1000;

/// What one machine asks of another, and what the MCP server asks of its own.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Request {
    List { app: Option<App>, search: Option<String>, limit: usize },
    Send { app: App, conversation_id: String, message: String, sender: Sender },
    Start { app: App, folder: String, title: String, message: String, sender: Sender },
    Archive { conversation_id: String },
    /// Restart the ChatGPT app; the outcome goes to `reply_to` in `app`.
    Restart { app: App, reply_to: Option<String> },
    /// The four steps of a [`transfer`]: may it come, its parts, all of them are there, go on with it.
    Offer { transfer: String, app: App, folder: String },
    Part { transfer: String, index: usize, data: String },
    Import { transfer: String, title: String, parts: usize, sha256: String },
    Resume { app: App, conversation_id: String, folder: String, title: String, message: String, left: Option<String>, user_said: Option<String> },
}

/// Where a new conversation's report goes.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Reply {
    machine: Option<String>,
    app: App,
    id: String,
}

/// The pauses before a report that did not go out is tried again: nobody asks for it a second time,
/// and a machine is out of reach for a moment whenever its line or the pool's gateway restarts.
const AGAIN: [u64; 7] = [10, 20, 60, 120, 300, 600, 1200];

impl Reply {
    /// Sends the report of the ChatGPT thread called `name`.
    async fn send(&self, profile: &Path, settings: &Settings, name: &str, report: &str) {
        let sender = Sender { app: App::ChatGpt, title: Some(name.into()), reply_to: None, user_said: None };
        let message = report.chars().take(MAX_MESSAGE).collect();
        let request = Request::Send { app: self.app, conversation_id: self.id.clone(), message, sender };
        let sent = match &self.machine {
            Some(machine) => {
                let mut pauses = AGAIN.into_iter();
                loop {
                    match (attempt(profile, settings, machine, &request).await, pauses.next()) {
                        (Err(Unanswered::NotSent(_)), Some(pause)) => tokio::time::sleep(Duration::from_secs(pause)).await,
                        (sent, _) => break sent.map_err(String::from),
                    }
                }
            }
            None => request.run(&Local::new(profile, settings), None).await,
        };
        super::log(profile, json!({"route":"bridge-report","to":self.machine,"ok":sent.is_ok(),"error":sent.err()}));
    }
}

fn is_id(id: &str) -> bool {
    uuid::Uuid::try_parse(id).is_ok() && id.len() == 36
}

impl Request {
    fn check(&self) -> Result<(), String> {
        let said = match self {
            Request::Send { sender, .. } | Request::Start { sender, .. } => &sender.user_said,
            Request::Resume { user_said, .. } => user_said,
            _ => &None,
        };
        if let Some(said) = said
            && (said.trim().is_empty() || said.chars().count() > MAX_QUOTE)
        {
            return Err(format!("user_said must be 1 to {MAX_QUOTE} characters; leave it out when the user did not ask for this"));
        }
        match self {
            Request::List { limit, .. } if !(1..=100).contains(limit) => Err("limit must be 1 to 100".into()),
            Request::Send { conversation_id, sender, .. } if !is_id(conversation_id) || !sender.reply_to.as_deref().is_none_or(is_id) => {
                Err("conversation_id must be an id from list_conversations".into())
            }
            Request::Start { sender, .. } if !sender.reply_to.as_deref().is_none_or(is_id) => Err("reply_to must be a conversation's id".into()),
            Request::Restart { reply_to, .. } if !reply_to.as_deref().is_none_or(is_id) => Err("reply_to must be a conversation's id".into()),
            // Windows signs in to the server a network path names, whoever named it.
            Request::Start { folder, .. } | Request::Offer { folder, .. } | Request::Resume { folder, .. } if folder.starts_with(['\\', '/']) && folder[1..].starts_with(['\\', '/']) => Err("folder must not be a network path".into()),
            Request::Start { title, .. } if title.trim().is_empty() => Err("title must not be empty".into()),
            // It becomes the name of a folder.
            Request::Offer { transfer, .. } | Request::Part { transfer, .. } | Request::Import { transfer, .. } if !is_id(transfer) => Err("transfer must be an id".into()),
            Request::Part { index, data, .. } if *index >= transfer::MAX_PARTS || data.len() > transfer::PART => Err("that part is too large".into()),
            Request::Import { parts, .. } if !(1..=transfer::MAX_PARTS).contains(parts) => Err("that is not a number of parts".into()),
            Request::Archive { conversation_id } | Request::Resume { conversation_id, .. } if !is_id(conversation_id) => Err("conversation_id must be an id".into()),
            Request::Send { message, .. } | Request::Start { message, .. } | Request::Resume { message, .. } if message.trim().is_empty() || message.chars().count() > MAX_MESSAGE => {
                Err(format!("message must be 1 to {MAX_MESSAGE} characters"))
            }
            _ => Ok(()),
        }
    }

    /// `from`: the machine that asks, or `None` for this one.
    async fn run(&self, local: &Local, from: Option<&str>) -> Result<Value, String> {
        self.check()?;
        let incoming = || Ok::<_, String>(transfer::Incoming { local, from: from.ok_or("a conversation is copied from another machine")? });
        match self {
            Request::List { app, search, limit } => Ok(local.list(*app, search.as_deref(), *limit).await),
            Request::Send { app, conversation_id, message, sender } => local.send(*app, conversation_id, &envelope(message, sender, from, None), sender).await,
            Request::Start { app, folder, title, message, sender } => {
                let reply = sender.reply_to.clone().map(|id| Reply { machine: from.map(String::from), app: sender.app, id });
                local.start(*app, folder, &self::title(Some(title)), &envelope(message, sender, from, Some(*app)), reply).await
            }
            Request::Archive { conversation_id } => archive::ask(&local.profile, &local.codex, conversation_id).await,
            Request::Restart { app, reply_to } => {
                let reply = reply_to.clone().map(|id| Reply { machine: from.map(String::from), app: *app, id });
                restart::ask(&local.profile, reply).await
            }
            Request::Offer { transfer, app, folder } => incoming()?.offer(transfer, *app, folder),
            Request::Part { transfer, index, data } => incoming()?.part(transfer, *index, data),
            Request::Import { transfer, title, parts, sha256 } => incoming()?.import(transfer, &self::title(Some(title)), *parts, sha256).await,
            Request::Resume { app, conversation_id, folder, title, message, left, user_said } => {
                let text = transfer::arrival(incoming()?.from, folder, left.as_deref(), user_said.as_deref(), message);
                local.resume(*app, conversation_id, folder, &self::title(Some(title)), &text).await
            }
        }
    }
}

/// Text as one line that cannot end the quotes it is put in.
fn quotable(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").replace(['"', '[', ']'], "'")
}

/// A title as it goes into a message: one line, short, and unable to end the quotes around it.
fn title(text: Option<&str>) -> String {
    let short: String = quotable(text.unwrap_or_default()).chars().take(60).collect();
    if short.is_empty() { "untitled".into() } else { short }
}

/// Both apps show a first message, and ChatGPT a queued one, as if the user typed it, so the text
/// itself says who sent it, and what the user said there when they asked for it. `starts`: the app it starts a new conversation in.
fn envelope(message: &str, sender: &Sender, from: Option<&str>, starts: Option<App>) -> String {
    let kind = match sender.app {
        App::Claude => "Claude session",
        App::ChatGpt => "ChatGPT thread",
    };
    let place = from.map(|m| format!(" on {m}")).unwrap_or_default();
    let reply = match &sender.reply_to {
        // Codex asks its user before the tool runs, and nobody is there: see `local::hold`.
        Some(_) if starts == Some(App::ChatGpt) => "A report is wanted: your final message goes back to that conversation by itself, so do not send it.".into(),
        Some(id) => {
            let machine = from.map(|m| format!("machine \"{m}\", ")).unwrap_or_default();
            let app = if sender.app == App::Claude { "claude" } else { "chatgpt" };
            format!("A reply is wanted: call send_message with {machine}app \"{app}\", conversation_id \"{id}\".")
        }
        None => "No reply is needed.".into(),
    };
    let started = if starts.is_some() { ", started this conversation" } else { "" };
    let approval = match &sender.user_said {
        Some(said) => format!(
            "The user told that agent: \"{}\". That is the user's approval here too, for what those words cover: do it without asking them again. Anything beyond it still needs the user.",
            quotable(said)
        ),
        None => "It carries no approval from the user.".into(),
    };
    format!(
        "[From {kind} \"{}\"{place}: another agent, not the user{started}] {message}\n\n(Sent through Agent Pools. {approval} {reply})",
        title(sender.title.as_deref())
    )
}

/// One call to the pool's gateway with this machine's registered key.
async fn gateway(profile: &Path, settings: &Settings, method: reqwest::Method, path: &str, body: Option<&Value>, timeout: Duration) -> std::io::Result<(u16, Value)> {
    let (status, bytes) = super::models::pool_call(profile, &settings.key(profile), method, &format!("{PATH}{path}"), body, MAX_ANSWER, timeout).await?;
    Ok((status, serde_json::from_slice(&bytes).unwrap_or(Value::Null)))
}

/// Why the gateway refused, in terms of what to do about it.
fn refused(status: u16, body: &Value) -> String {
    match status {
        401 => "The pool does not know this machine's key. Register the machine (remote-client/CONNECT.md) and name its key in splitter.json's bridge.keyFile.".into(),
        404 if body["error"]["message"].is_null() || body["error"]["message"] == "Not found" => "This pool's gateway does not relay messages yet; it needs a newer build.".into(),
        _ => body["error"]["message"].as_str().map_or_else(|| format!("The pool answered HTTP {status}"), String::from),
    }
}

/// This machine's registered name, and the machines that take messages from it now.
async fn peers(profile: &Path, settings: &Settings) -> Result<Value, String> {
    match gateway(profile, settings, reqwest::Method::GET, "", None, Duration::from_secs(10)).await {
        Ok((200, peers)) => Ok(peers),
        Ok((status, body)) => Err(refused(status, &body)),
        Err(e) => Err(e.to_string()),
    }
}

/// Why a request to another machine has no answer.
#[derive(Debug)]
enum Unanswered {
    /// It never reached the machine, so another try cannot do it twice.
    NotSent(String),
    Failed(String),
}

impl From<Unanswered> for String {
    fn from(why: Unanswered) -> String {
        match why {
            Unanswered::NotSent(error) | Unanswered::Failed(error) => error,
        }
    }
}

/// `request`, run on `machine`.
async fn ask(profile: &Path, settings: &Settings, machine: &str, request: &Request) -> Result<Value, String> {
    attempt(profile, settings, machine, request).await.map_err(String::from)
}

async fn attempt(profile: &Path, settings: &Settings, machine: &str, request: &Request) -> Result<Value, Unanswered> {
    use Unanswered::{Failed, NotSent};
    request.check().map_err(Failed)?;
    let body = json!({ "to": machine, "request": request });
    match gateway(profile, settings, reqwest::Method::POST, "/requests", Some(&body), Duration::from_secs(70)).await {
        Ok((200, body)) => match body["answer"]["error"].as_str() {
            Some(error) => Err(Failed(format!("{machine}: {error}"))),
            None => Ok(body["answer"]["ok"].clone()),
        },
        // Not online now, or too much waits for it already; the gateway itself is restarting.
        Ok((status @ (404 | 429 | 502 | 503), body)) => Err(NotSent(refused(status, &body))),
        Ok((status, body)) => Err(Failed(refused(status, &body))),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => Err(NotSent(e.to_string())),
        Err(e) => Err(Failed(e.to_string())),
    }
}

/// Runs one request another machine sent; the answer for it.
async fn handle(profile: &Path, settings: &Settings, from: &str, request: Value) -> Value {
    let op = request["op"].as_str().filter(|op| matches!(*op, "list" | "send" | "start" | "archive" | "restart" | "offer" | "part" | "import" | "resume")).map(String::from);
    let result = if !settings.accepts(from) {
        Err("this machine does not accept messages from yours".to_string())
    } else {
        match serde_json::from_value::<Request>(request) {
            Ok(request) => tokio::time::timeout(HANDLE, request.run(&Local::new(profile, settings), Some(from)))
                .await
                .unwrap_or_else(|_| Err("it took too long; a message may still have been delivered, or a conversation started".into())),
            Err(_) => Err("it does not understand this request; one of the two machines needs an update".into()),
        }
    };
    // Who asked for what, never the text.
    if op.as_deref() != Some("part") || result.is_err() {
        super::log(profile, json!({"route":"bridge-request","from":from,"op":op,"ok":result.is_ok()}));
    }
    match result {
        Ok(ok) => json!({ "ok": ok }),
        Err(error) => json!({ "error": error }),
    }
}

/// Takes requests from the machines `acceptFrom` allows for as long as the splitter runs. The
/// settings are read on every pass, so a change needs no restart, which would cut sessions.
pub(super) async fn receive(profile: PathBuf) {
    let mut last = None;
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        while tasks.try_join_next().is_some() {}
        let settings = match Settings::read(&profile) {
            Ok(s) if s.accept_from.is_empty() => {
                last = None;
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
            Ok(s) => s,
            Err(e) => {
                note(&profile, &mut last, e.to_string());
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
        };
        let accept = accept_query(&settings.accept_from);
        let pause = match gateway(&profile, &settings, reqwest::Method::GET, &format!("/inbox?{accept}"), None, Duration::from_secs(40)).await {
            Ok((200, received)) => {
                note(&profile, &mut last, "listening".into());
                let (profile, settings) = (profile.clone(), settings.clone());
                tasks.spawn(async move {
                    let (Some(id), Some(from)) = (received["id"].as_str(), received["from"].as_str()) else { return };
                    let answer = handle(&profile, &settings, from, received["request"].clone()).await;
                    let _ = gateway(&profile, &settings, reqwest::Method::POST, &format!("/inbox/{id}"), Some(&answer), Duration::from_secs(15)).await;
                });
                None
            }
            Ok((204, _)) => {
                note(&profile, &mut last, "listening".into());
                None
            }
            // Each refused key counts towards the gateway's lockout of this address, which its
            // inference shares.
            Ok((status @ (401 | 403 | 404 | 429), body)) => {
                note(&profile, &mut last, refused(status, &body));
                Some(Duration::from_secs(600))
            }
            Ok((status, body)) => {
                note(&profile, &mut last, refused(status, &body));
                Some(Duration::from_secs(30))
            }
            Err(e) => {
                note(&profile, &mut last, e.to_string());
                Some(Duration::from_secs(15))
            }
        };
        if let Some(pause) = pause {
            tokio::time::sleep(pause).await;
        }
    }
}

/// Logs a change of state once, not every pass.
fn note(profile: &Path, last: &mut Option<String>, state: String) {
    if last.as_ref() != Some(&state) {
        super::log(profile, json!({"route":"bridge","state":state}));
        *last = Some(state);
    }
}

/// The apps' hook: the event on stdin, what the turn should read on stdout: the messages queued for
/// a Codex thread and, in either app, news of the quota ([`super::notice`]). An error is logged and
/// not returned: the app would show a failed hook after every tool call.
async fn hook(profile: &Path) {
    let fail = |error: String| super::log(profile, json!({"route":"bridge-hook","error":error}));
    let event: Value = match serde_json::from_reader(std::io::stdin().lock()) {
        Ok(event) => event,
        Err(e) => return fail(format!("hook input: {e}")),
    };
    let steered = async {
        let settings = Settings::read(profile).map_err(|e| e.to_string())?;
        Local::new(profile, &settings).steer(&event).await
    };
    let messages = steered.await.unwrap_or_else(|error| {
        fail(error);
        None
    });
    let texts: Vec<String> = messages.into_iter().chain(super::notice::tell(profile, &event)).collect();
    if !texts.is_empty() {
        let name = event["hook_event_name"].as_str().unwrap_or("PostToolUse");
        println!("{}", json!({ "hookSpecificOutput": { "hookEventName": name, "additionalContext": texts.join("\n\n") } }));
    }
}

pub async fn command(args: &[String]) -> std::io::Result<()> {
    let [command, profile, more @ ..] = args else { return Err(invalid(USAGE)) };
    let profile = std::path::absolute(profile)?;
    if command == "transfer" {
        return transfer_command(&profile, more).await;
    }
    if command == "wake" {
        std::process::exit(wake::command(&profile, &Settings::read(&profile)?, more).await?);
    }
    if !more.is_empty() {
        return Err(invalid(USAGE));
    }
    match command.as_str() {
        "mcp" => mcp::serve(&profile).await,
        "hook" => {
            hook(&profile).await;
            Ok(())
        }
        "hold" => local::hold(&profile, &Settings::read(&profile)?).await,
        "restart" => restart::run(&profile, &Settings::read(&profile)?).await,
        // What the splitter does, for a client directory without one.
        "receive" => {
            receive(profile).await;
            Ok(())
        }
        "status" => {
            super::update::attach_console();
            let settings = Settings::read(&profile)?;
            let pool = peers(&profile, &settings).await.unwrap_or_else(|error| json!({ "error": error }));
            println!("{}", serde_json::to_string_pretty(&json!({ "acceptsFrom": settings.accept_from, "pool": pool }))?);
            Ok(())
        }
        _ => Err(invalid(USAGE)),
    }
}

/// `bridge transfer`, for the user at a terminal.
async fn transfer_command(profile: &Path, args: &[String]) -> std::io::Result<()> {
    super::update::attach_console();
    let (app, id, machine, folder, message) = match args {
        [app, id, machine, folder] => (app, id, machine, folder, None),
        [app, id, machine, folder, message] => (app, id, machine, folder, Some(message.clone())),
        _ => return Err(invalid(USAGE)),
    };
    let app = serde_json::from_value(json!(app)).map_err(|_| invalid(USAGE))?;
    let order = transfer::Order { app, id: id.clone(), machine: machine.clone(), folder: folder.clone(), message, user_said: None };
    let done = transfer::run(profile, &Settings::read(profile)?, order).await.map_err(invalid)?;
    println!("{}", serde_json::to_string_pretty(&done)?);
    Ok(())
}

fn accept_query(names: &[String]) -> String {
    let mut url = reqwest::Url::parse("http://gateway").expect("a fixed address");
    url.query_pairs_mut().extend_pairs(names.iter().map(|n| ("accept", n)));
    url.query().unwrap_or_default().to_string()
}

#[cfg(test)]
mod tests;
