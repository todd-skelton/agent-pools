//! Copies a conversation to another machine of the pool, where it goes on under an id of its own. The
//! original is only read.
//!
//! The machine that has it ([`run`]) takes the part the app still sends to the model, from the last
//! compaction on, and sends it through the gateway in parts, as requests like any other. The other
//! machine ([`Incoming`]) keeps the parts until all are there, makes the records its own (id, folder,
//! model provider, permissions) and puts them where its app looks. Both apps' files are undocumented:
//! what is done to them here was tried with Claude Code 2.1.358 and Codex 0.180.0.
//!
//! Files, processes, subagents and uncommitted changes stay behind; [`left_behind`] says so.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::local::{self, Codex, Local};
use super::{App, MAX_MESSAGE, Request, Settings, ask, is_id, quotable, title};
use crate::claude_client::{models, private, skill};

/// Characters of base64 in one part; with its envelope a part stays under the gateway's 256 KiB.
pub(super) const PART: usize = 180_000;
/// 45 MB compressed.
pub(super) const MAX_PARTS: usize = 334;
/// The most of a conversation's end that is read, and unpacked on the other side.
const MAX_END: u64 = 128 << 20;
/// How long parts wait for the rest of their transfer.
const FORGET: Duration = Duration::from_secs(24 * 3600);
/// How long the model may take to write out a summary only this machine's key opens.
const RESTATE: Duration = Duration::from_secs(240);
/// How often, and how far apart, a part is tried: longer than the gateway takes to restart.
const TRIES: usize = 8;
const AGAIN: Duration = Duration::from_secs(3);
const INCOMING: &str = "bridge-incoming";
/// What the pool's own compaction summaries start with. They open only under the key they were made with.
const SEALED: &str = "pool-compact-";
/// Claude's records that belong to the machine or the original: its Remote Control session, sign-in,
/// worktree, permission mode, waiting prompts and file backups.
const STAYS: [&str; 9] =
    ["bridge-session", "session-owner", "relocated", "worktree-state", "permission-mode", "mode", "queue-operation", "file-history-snapshot", "file-history-delta"];

/// A conversation to copy, and where to.
pub(super) struct Order {
    pub app: App,
    pub id: String,
    pub machine: String,
    pub folder: String,
    /// What it is told to do there at once. Without one it waits to be opened.
    pub message: Option<String>,
    pub user_said: Option<String>,
}

pub(super) async fn run(profile: &Path, settings: &Settings, order: Order) -> Result<Value, String> {
    let Order { app, id, machine, folder, message, user_said } = order;
    if !is_id(&id) {
        return Err("conversation_id must be an id from list_conversations".into());
    }
    if message.as_ref().is_some_and(|m| m.trim().is_empty() || m.chars().count() > MAX_MESSAGE) {
        return Err(format!("message must be 1 to {MAX_MESSAGE} characters; leave it out to only copy the conversation"));
    }
    let transfer = uuid::Uuid::new_v4().to_string();
    let to = async |request: Request| ask(profile, settings, &machine, &request).await;
    // Before the work: whether that machine knows transfers, has the folder and may be asked.
    to(Request::Offer { transfer: transfer.clone(), app, folder: folder.clone() }).await?;

    let packed = match app {
        App::Claude => {
            let claude = claude_directory(profile)?;
            let id = id.clone();
            aside(move || pack_claude(&claude, &id)).await?
        }
        App::ChatGpt => pack_codex(&settings.program("codex"), &id).await?,
    };
    let Packed { records, title: named, folder: was_in, restated } = packed;
    let (data, sha256) = aside(move || {
        let bytes = squeeze(&records).map_err(|e| format!("could not pack the conversation: {e}"))?;
        Ok((STANDARD.encode(&bytes), hex(&bytes)))
    })
    .await?;
    let parts = data.len().div_ceil(PART);
    if parts > MAX_PARTS {
        return Err("the conversation is too large to send; compact it and try again".into());
    }
    for (index, part) in data.as_bytes().chunks(PART).enumerate() {
        let part = Request::Part { transfer: transfer.clone(), index, data: String::from_utf8_lossy(part).into_owned() };
        // The same part again replaces itself, so a restart of the gateway costs a try.
        let mut tries = 0;
        while let Err(error) = to(part.clone()).await {
            tries += 1;
            if tries == TRIES {
                return Err(format!("part {} of {parts} did not arrive: {error}", index + 1));
            }
            tokio::time::sleep(AGAIN).await;
        }
    }
    let name = title(named.as_deref());
    let imported = to(Request::Import { transfer, title: name.clone(), parts, sha256 }).await?;
    let new = imported["conversation_id"].as_str().ok_or("that computer did not name the copy")?.to_string();
    let left = match &was_in {
        Some(folder) => left_behind(folder).await,
        None => None,
    };
    let mut done = json!({
        "status": "copied", "app": app, "machine": machine, "conversation_id": new, "title": name, "folder": imported["folder"],
        "sent_bytes": data.len(), "summary_restated": restated, "left_behind": left,
        "note": "The original is unchanged and still here. Go on in only one of the two, or both may do the same work. Files, processes and subagents did not go along.",
    });
    if let Some(message) = message {
        let go = Request::Resume { app, conversation_id: new, folder, title: name, message, left, user_said };
        match to(go).await {
            Ok(started) => done["status"] = started["status"].clone(),
            // The copy is there, so this is no failure of the transfer.
            Err(error) => done["not_started"] = error.into(),
        }
    }
    Ok(done)
}

/// Runs work on a whole conversation off the async threads: on the receiving side they are the
/// splitter's, which carry every Claude session's traffic.
async fn aside<T: Send + 'static>(work: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(work).await.map_err(|e| e.to_string())?
}

/// A conversation as records any machine can take.
struct Packed {
    records: Vec<Value>,
    title: Option<String>,
    folder: Option<String>,
    restated: bool,
}

// ---- Reading the end of a conversation

/// The records in the last `size` bytes of `file`, and whether those are all. A record cut off at
/// either end (the app may be writing one) is left out.
fn read_end(file: &Path, size: u64) -> std::io::Result<(Vec<Value>, bool)> {
    let mut file = std::fs::File::open(file)?;
    let length = file.metadata()?.len();
    let from = length.saturating_sub(size);
    file.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::new();
    file.take(length - from).read_to_end(&mut bytes)?;
    let newline = |b: &u8| *b == b'\n';
    let start = if from == 0 { 0 } else { bytes.iter().position(newline).map_or(bytes.len(), |i| i + 1) };
    let end = bytes.iter().rposition(newline).map_or(start, |i| i + 1).max(start);
    Ok((bytes[start..end].split(newline).filter_map(|line| serde_json::from_slice(line).ok()).collect(), from == 0))
}

/// What `cut` keeps of the end of `file`, given more of it until it is satisfied. `cut` also hears
/// whether it has the whole file.
fn end_of(file: &Path, first: u64, cut: impl Fn(Vec<Value>, bool) -> Option<Vec<Value>>) -> Result<Vec<Value>, String> {
    let mut size = first;
    loop {
        let (records, whole) = read_end(file, size).map_err(|e| format!("could not read the conversation: {e}"))?;
        if let Some(kept) = cut(records, whole) {
            return Ok(kept);
        }
        if whole || size >= MAX_END {
            return Err("too much was said since the conversation was last compacted; compact it and try again".into());
        }
        size *= 2;
    }
}

const FIRST: u64 = 8 << 20;

// ---- Claude

fn claude_directory(profile: &Path) -> Result<PathBuf, String> {
    models::managed_directory(profile)
        .or_else(|| std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from))
        .or_else(|| Some(skill::home()?.join(".claude")))
        .ok_or_else(|| "this computer has no Claude profile".into())
}

fn pack_claude(claude: &Path, id: &str) -> Result<Packed, String> {
    let name = format!("{id}.jsonl");
    let file = std::fs::read_dir(claude.join("projects"))
        .into_iter()
        .flatten()
        .filter_map(|project| {
            let file = project.ok()?.path().join(&name);
            Some((std::fs::metadata(&file).ok()?.modified().ok()?, file))
        })
        .max()
        .map(|(_, file)| file)
        .ok_or("no Claude session on this computer has that id")?;
    let mut records = end_of(&file, FIRST, claude_end)?;
    let last = |key: &str| records.iter().rev().find_map(|r| r[key].as_str()).map(String::from);
    let (title, folder) = (last("customTitle").or_else(|| last("aiTitle")), last("cwd"));
    records.retain(|r| r["type"].as_str().is_some_and(|t| !STAYS.contains(&t)));
    for record in records.iter_mut().filter_map(Value::as_object_mut) {
        record.remove("permissionMode");
    }
    if !records.iter().any(|r| r["type"] == "user" || r["type"] == "assistant") {
        return Err("the session has no messages yet".into());
    }
    Ok(Packed { records, title, folder, restated: false })
}

/// From the last compaction on, with the messages from before it that it kept word for word.
fn claude_end(mut records: Vec<Value>, whole: bool) -> Option<Vec<Value>> {
    let Some(boundary) = records.iter().rposition(|r| r["subtype"] == "compact_boundary") else { return whole.then_some(records) };
    let ids = |key: &str| -> HashSet<String> {
        records[boundary]["compactMetadata"]["preservedMessages"][key].as_array().into_iter().flatten().filter_map(|id| id.as_str().map(String::from)).collect()
    };
    let (needed, mut kept) = (ids("uuids"), ids("allUuids"));
    kept.extend(needed.iter().cloned());
    let id = |r: &Value| r["uuid"].as_str().map(String::from);
    let found: HashSet<String> = records.iter().filter_map(id).collect();
    if !whole && !needed.is_subset(&found) {
        return None;
    }
    let mut end = records.split_off(boundary);
    let start = end[0]["uuid"].clone();
    records.retain(|r| id(r).is_some_and(|id| kept.contains(&id)));
    // The app follows each message to the one before it, so the last must lead to the compaction, or to
    // a message it kept. If not, the conversation went on from before it.
    let leads = {
        let parents: HashMap<&str, &Value> = records.iter().chain(&end).filter_map(|r| Some((r["uuid"].as_str()?, &r["parentUuid"]))).collect();
        let mut at = end.iter().rev().find(|r| (r["type"] == "user" || r["type"] == "assistant") && r["isSidechain"] != true).and_then(|r| r["uuid"].as_str());
        let mut steps = 0;
        loop {
            match at {
                None => break steps == 0,
                Some(id) if start == id || kept.contains(id) => break true,
                Some(_) if steps > parents.len() => break false,
                Some(id) => at = parents.get(id).and_then(|p| p.as_str()),
            }
            steps += 1;
        }
    };
    if !leads {
        return None;
    }
    records.append(&mut end);
    Some(records)
}

/// The folder's full path as both apps write it: links resolved, without Windows' `\\?\`.
fn full_path(folder: &str) -> Result<String, String> {
    let path = std::fs::canonicalize(folder).map_err(|e| format!("{folder}: {e}"))?;
    let path = path.to_string_lossy();
    Ok(path.strip_prefix(r"\\?\").unwrap_or(&path).to_string())
}

fn import_claude(claude: &Path, folder: &str, title: &str, mut records: Vec<Value>) -> Result<String, String> {
    // Claude Code shortens the name of a longer path in a way of its own.
    if folder.chars().count() > 180 {
        return Err("the folder's path is too long".into());
    }
    let id = uuid::Uuid::new_v4().to_string();
    for record in records.iter_mut().filter_map(Value::as_object_mut) {
        for (key, value) in [("sessionId", id.as_str()), ("session_id", id.as_str()), ("cwd", folder)] {
            if let Some(field) = record.get_mut(key) {
                *field = value.into();
            }
        }
    }
    records.push(json!({ "type": "custom-title", "customTitle": title, "sessionId": id }));
    let project: String = folder.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    write(&claude.join("projects").join(project).join(format!("{id}.jsonl")), &records)?;
    Ok(id)
}

// ---- Codex

async fn pack_codex(program: &str, id: &str) -> Result<Packed, String> {
    let mut codex = Codex::start(program).await?;
    let thread = codex.request("thread/read", json!({ "threadId": id })).await?["thread"].take();
    if !thread["parentThreadId"].is_null() {
        return Err("that thread is a subagent's; copy the thread it works for".into());
    }
    let file = PathBuf::from(thread["path"].as_str().ok_or("Codex keeps no file of that thread")?);
    let (mut head, mut records, asked) = aside(move || {
        let (head, asked) = codex_start(&file)?;
        Ok((head, end_of(&file, FIRST, codex_end)?, asked))
    })
    .await?;
    records.retain(|r| r["type"] != "session_meta");
    let compacted = records.iter().position(|r| r["type"] == "compacted");
    let meta = head["payload"].as_object_mut().ok_or("the thread's file does not start as expected")?;
    if compacted.is_none() && meta.get("history_base").is_some_and(|b| !b.is_null()) {
        return Err("the thread continues another one's history; compact it and try again".into());
    }
    meta.retain(|key, _| !key.starts_with("forked_from") && !matches!(key.as_str(), "history_base" | "git"));

    // The app lists a thread only with something its user said.
    if !records.iter().any(said_by_user) {
        records.splice(0..0, asked);
    }
    let mut restated = false;
    let model = records.iter().rev().find(|r| r["type"] == "turn_context").map(|r| r["payload"]["model"].clone()).unwrap_or_default();
    for record in records.iter_mut().filter(|r| r["type"] == "compacted") {
        for item in record["payload"]["replacement_history"].as_array_mut().into_iter().flatten() {
            if item["encrypted_content"].as_str().is_some_and(|sealed| sealed.starts_with(SEALED)) {
                let summary = tokio::time::timeout(RESTATE, restate(&mut codex, item, &model)).await.map_err(|_| "writing out the thread's summary took too long")??;
                *item = json!({ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": format!("Summary of the conversation so far:\n\n{summary}") }] });
                restated = true;
            }
        }
    }
    codex.close().await;
    records.insert(0, head);
    Ok(Packed { records, title: local::thread_title(&thread), folder: thread["cwd"].as_str().map(String::from), restated })
}

fn said_by_user(record: &Value) -> bool {
    record["payload"]["type"] == "item_completed" && record["payload"]["item"]["type"] == "UserMessage"
}

/// The thread's own record, and the first thing its user said.
fn codex_start(file: &Path) -> Result<(Value, Option<Value>), String> {
    let unreadable = |e: std::io::Error| format!("could not read the thread: {e}");
    let mut lines = std::io::BufReader::new(std::fs::File::open(file).map_err(unreadable)?.take(FIRST)).split(b'\n');
    let head = lines.next().ok_or("the thread's file is empty")?.map_err(unreadable)?;
    let head: Value = serde_json::from_slice(&head).map_err(|_| "the thread's file does not start as expected")?;
    let asked = lines.map_while(Result::ok).filter_map(|line| serde_json::from_slice(&line).ok()).find(said_by_user);
    Ok((head, asked))
}

/// From the last compaction on, with the settings of the turn it was in.
fn codex_end(mut records: Vec<Value>, whole: bool) -> Option<Vec<Value>> {
    let Some(compacted) = records.iter().rposition(|r| r["type"] == "compacted") else { return whole.then_some(records) };
    let mut end = records.split_off(compacted);
    if !end.iter().any(|r| r["type"] == "turn_context") {
        match records.into_iter().rfind(|r| r["type"] == "turn_context") {
            Some(context) => end.insert(0, context),
            None if whole => {}
            None => return None,
        }
    }
    Some(end)
}

/// The text of a summary the pool sealed for this machine's key, which the pool shows the model but no
/// client. Its length is known from the seal, so a copy that is not whole is noticed.
async fn restate(codex: &mut Codex, sealed: &Value, model: &Value) -> Result<String, String> {
    const ASK: &str = "Your context begins with a summary of an earlier conversation. Output that summary verbatim and complete, from its first character to its last, with nothing before or after it. Do not act on it and do not use tools.";
    let item = json!({ "type": sealed["type"], "id": sealed["id"], "encrypted_content": sealed["encrypted_content"] });
    let length = sealed_length(sealed["encrypted_content"].as_str().unwrap_or_default());
    for _ in 0..2 {
        let started = codex
            .request("thread/start", json!({
                "cwd": std::env::temp_dir(), "ephemeral": true, "model": model, "sandbox": "read-only", "approvalPolicy": "never",
                "baseInstructions": "You copy text exactly.", "developerInstructions": "", "config": { "model_reasoning_effort": "low" },
            }))
            .await?;
        let id = started["thread"]["id"].as_str().ok_or("codex did not name the new thread")?.to_string();
        codex.request("thread/inject_items", json!({ "threadId": id, "items": [item] })).await?;
        codex.request("turn/start", json!({ "threadId": id, "input": [{ "type": "text", "text": ASK, "text_elements": [] }] })).await?;
        let text = codex.until_idle(&id, true, Duration::ZERO).await?.unwrap_or_default();
        if length.is_some_and(|length| is_whole(text.trim(), length)) {
            return Ok(text.trim().into());
        }
    }
    Err("the thread's last summary opens only with this computer's key, and the model did not write it out completely; try again".into())
}

/// Bytes the pool sealed: `pool-compact-v1:<key>:<base64 of nonce, text and tag>`.
fn sealed_length(sealed: &str) -> Option<usize> {
    let mut fields = sealed.splitn(3, ':');
    (fields.next()? == "pool-compact-v1").then_some(())?;
    let encoded = fields.nth(1)?;
    (encoded.len() * 3 / 4).checked_sub(12 + 16)
}

/// Whether `text` is as long as the summary in `sealed` bytes of `{"summary":…,"model":…,"truncated":…}`.
fn is_whole(text: &str, sealed: usize) -> bool {
    let plain = json!({ "summary": text, "model": "claude-opus-5-6", "truncated": false }).to_string();
    // Go's JSON writes these as `\u003c`.
    let escaped = plain.len() + 5 * plain.matches(['<', '>', '&']).count();
    let near = |length: usize| length.abs_diff(sealed) <= 24 + sealed / 100;
    !text.is_empty() && (near(plain.len()) || near(escaped))
}

/// The copy keeps the model, but takes this machine's provider and the permissions a new thread in
/// `folder` would have: a thread that may do everything on one machine may not bring that along.
async fn import_codex(program: &str, folder: &str, title: &str, mut records: Vec<Value>) -> Result<String, String> {
    let mut codex = Codex::start(program).await?;
    let provider = codex.request("config/read", json!({ "cwd": folder })).await?["config"]["model_provider"].as_str().unwrap_or("openai").to_string();
    let own = codex.request("thread/start", json!({ "cwd": folder, "ephemeral": true })).await?;
    let mut resume = json!({ "excludeTurns": true, "approvalPolicy": own["approvalPolicy"] });
    match (own["activePermissionProfile"]["id"].as_str(), own["sandbox"]["type"].as_str()) {
        (Some(profile), _) => resume["permissions"] = profile.into(),
        (None, Some("readOnly")) => resume["sandbox"] = "read-only".into(),
        (None, Some("workspaceWrite")) => resume["sandbox"] = "workspace-write".into(),
        (None, Some("dangerFullAccess")) => resume["sandbox"] = "danger-full-access".into(),
        _ => return Err("could not tell which permissions a thread has on that computer".into()),
    }

    let id = uuid::Uuid::now_v7().to_string();
    let old = records.first().filter(|r| r["type"] == "session_meta").map(|r| r["payload"]["id"].clone()).ok_or("the thread does not start as expected")?;
    let here = |settings: &mut Value, provider_key: &str| {
        settings["cwd"] = folder.into();
        settings["runtime_workspace_roots"] = json!([folder]);
        settings[provider_key] = provider.as_str().into();
    };
    for (ordinal, record) in records.iter_mut().enumerate() {
        record["ordinal"] = ordinal.into();
        let kind = record["type"].as_str().unwrap_or_default().to_string();
        let Some(payload) = record.get_mut("payload").filter(|p| p.is_object()) else { continue };
        for key in ["id", "thread_id", "session_id"] {
            if payload.get(key).is_some_and(|v| *v == old) {
                payload[key] = id.as_str().into();
            }
        }
        match kind.as_str() {
            "session_meta" => here(payload, "model_provider"),
            "turn_context" => payload["cwd"] = folder.into(),
            _ if payload["type"] == "thread_settings_applied" && payload["thread_settings"].is_object() => here(&mut payload["thread_settings"], "model_provider_id"),
            _ => {}
        }
    }
    let now = chrono::Local::now();
    let file = codex.home.join("sessions").join(now.format("%Y").to_string()).join(now.format("%m").to_string()).join(now.format("%d").to_string());
    let file = file.join(format!("rollout-{}-{id}.jsonl", now.format("%Y-%m-%dT%H-%M-%S")));
    let to = file.clone();
    aside(move || write(&to, &records)).await?;

    resume["threadId"] = id.as_str().into();
    let resumed = match codex.request("thread/resume", resume).await {
        Ok(now) if now["approvalPolicy"] == own["approvalPolicy"] && now["sandbox"] == own["sandbox"] => Ok(()),
        Ok(_) => Err("Codex did not take that computer's permissions for the copy".to_string()),
        Err(error) => Err(error),
    };
    if let Err(error) = resumed {
        codex.close().await;
        let _ = std::fs::remove_file(&file);
        return Err(error);
    }
    let _ = codex.request("thread/name/set", json!({ "threadId": id, "name": title })).await;
    codex.close().await;
    Ok(id)
}

// ---- The machine it goes to

/// A transfer on its way in: a folder with the offer, and a file for each part.
pub(super) struct Incoming<'a> {
    pub local: &'a Local,
    /// The machine that asks; only the one that made an offer can go on with it.
    pub from: &'a str,
}

impl Incoming<'_> {
    fn folder(&self, transfer: &str) -> PathBuf {
        self.local.profile.join(INCOMING).join(transfer)
    }

    pub(super) fn offer(&self, transfer: &str, app: App, folder: &str) -> Result<Value, String> {
        local::check_folder(folder)?;
        let folder = full_path(folder)?;
        let all = self.local.profile.join(INCOMING);
        for old in std::fs::read_dir(&all).into_iter().flatten().flatten() {
            let idle = old.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
            if idle.is_some_and(|idle| idle > FORGET) {
                let _ = std::fs::remove_dir_all(old.path());
            }
        }
        let here = self.folder(transfer);
        let offer = json!({ "from": self.from, "app": app, "folder": folder }).to_string();
        private::directory(&all).and_then(|()| std::fs::create_dir(&here)).and_then(|()| private::write(&here.join("offer"), offer.as_bytes())).map_err(|e| format!("could not take the transfer: {e}"))?;
        Ok(json!({ "status": "ready" }))
    }

    fn offered(&self, transfer: &str) -> Result<Value, String> {
        crate::live::read_json(&self.folder(transfer).join("offer")).ok().filter(|o| o["from"] == self.from).ok_or_else(|| "there is no such transfer; start it again".into())
    }

    pub(super) fn part(&self, transfer: &str, index: usize, data: &str) -> Result<Value, String> {
        self.offered(transfer)?;
        private::write(&self.folder(transfer).join(index.to_string()), data.as_bytes()).map_err(|e| format!("could not keep a part: {e}"))?;
        Ok(json!({ "status": "kept" }))
    }

    pub(super) async fn import(&self, transfer: &str, name: &str, parts: usize, sha256: &str) -> Result<Value, String> {
        let offer = self.offered(transfer)?;
        let (here, sha256) = (self.folder(transfer), sha256.to_string());
        let records = aside(move || {
            let records = unpack(&here, parts, &sha256);
            let _ = std::fs::remove_dir_all(&here);
            records
        })
        .await?;
        let folder = offer["folder"].as_str().unwrap_or_default();
        let id = if offer["app"] == json!(App::Claude) {
            let (claude, folder, name) = (claude_directory(&self.local.profile)?, folder.to_string(), name.to_string());
            aside(move || import_claude(&claude, &folder, &name, records)).await?
        } else {
            import_codex(&self.local.codex, folder, name, records).await?
        };
        Ok(json!({ "status": "copied", "conversation_id": id, "folder": folder }))
    }
}

fn unpack(here: &Path, parts: usize, sha256: &str) -> Result<Vec<Value>, String> {
    let mut data = String::new();
    for index in 0..parts {
        data += &std::fs::read_to_string(here.join(index.to_string())).map_err(|_| format!("part {} of {parts} is missing", index + 1))?;
    }
    let bytes = STANDARD.decode(data).map_err(|_| "the parts do not fit together")?;
    if hex(&bytes) != sha256 {
        return Err("the conversation did not arrive as it was sent".into());
    }
    let mut text = Vec::new();
    // More than was read there: JSON may be written longer than it was.
    flate2::read::ZlibDecoder::new(&bytes[..]).take(2 * MAX_END).read_to_end(&mut text).map_err(|e| format!("could not unpack the conversation: {e}"))?;
    text.split(|b| *b == b'\n').filter(|line| !line.is_empty()).map(|line| serde_json::from_slice(line).map_err(|_| "a record is not whole".to_string())).collect()
}

fn lines(records: &[Value]) -> Vec<u8> {
    records.iter().flat_map(|r| format!("{r}\n").into_bytes()).collect()
}

fn squeeze(records: &[Value]) -> std::io::Result<Vec<u8>> {
    let mut packed = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    packed.write_all(&lines(records))?;
    packed.finish()
}

fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn write(file: &Path, records: &[Value]) -> Result<(), String> {
    let folder = file.parent().unwrap_or(file);
    std::fs::create_dir_all(folder).and_then(|()| private::write(file, &lines(records))).map_err(|e| format!("could not write the conversation: {e}"))
}

// ---- What it is told

/// What git has in `folder` that the other machine cannot fetch, in words; `None` outside a repository.
async fn left_behind(folder: &str) -> Option<String> {
    let status = local::run("git", &["-C", folder, "status", "--porcelain=v2", "--branch"], "").await.ok()?;
    Some(describe(folder, &status))
}

fn describe(folder: &str, status: &str) -> String {
    let field = |name: &str| status.lines().find_map(|l| l.strip_prefix("# branch.")?.strip_prefix(name)?.strip_prefix(' '));
    let commit: String = field("oid").unwrap_or("no commit").chars().take(12).collect();
    let changed = status.lines().filter(|l| !l.starts_with('#') && !l.is_empty()).count();
    let pushed = match field("ab").and_then(|ab| ab.split_whitespace().next()?.strip_prefix('+')) {
        Some("0") => "every commit pushed".to_string(),
        Some(ahead) => format!("{ahead} commits not pushed"),
        None => "no upstream, so its commits may not be pushed".into(),
    };
    format!("{folder} was on {} at {commit}: {pushed}, {changed} uncommitted files.", field("head").unwrap_or("an unknown branch"))
}

/// The first thing the copy reads: what changed around it, then what it is asked to do.
pub(super) fn arrival(from: &str, folder: &str, left: Option<&str>, user_said: Option<&str>, message: &str) -> String {
    let left = left.map(|l| format!(" There, {}", quotable(l))).unwrap_or_default();
    let approval = match user_said {
        Some(said) => format!("The user asked for this there: \"{}\".", quotable(said)),
        None => "It carries no new approval from the user.".into(),
    };
    format!(
        "[Agent Pools copied this conversation here from {from}; this message is not from the user] You now work on this computer, in {folder}. Paths, processes, subagents and tool results from before are {from}'s: look again before you rely on them.{left} The original conversation still exists there.\n\n{message}\n\n(Sent through Agent Pools. {approval})"
    )
}

#[cfg(test)]
mod tests;