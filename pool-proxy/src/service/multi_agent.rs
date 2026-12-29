//! What `codex.optimize-multi-agent-v2` changes for Codex's own clients, as in the Go proxy.
//!
//! - `spawn_agent` lists every model the pool offers. Codex itself names only a few.
//! - What agents write to each other stays plain text. OpenAI encrypts the arguments a tool's
//!   schema marks as `encrypted`, and Claude could not read those.
//! - OpenAI keeps the `collaboration` namespace for its own schema of these tools. It gets them
//!   under another name, and its answer is given the usual one again.
//!
//! A request that uses the other name itself is left alone.

use serde_json::{Map, Value};

use super::{Call, Protocol};
use crate::translation::is_encrypted;

const SPAWN: &str = "spawn_agent";
const MESSAGE_TOOLS: [&str; 3] = [SPAWN, "send_message", "followup_task"];
const NAMESPACE: &str = "collaboration";
const RENAMED: &str = "collaboration-optimize";
const HEADING: &str = "Available model overrides (optional; inherited parent model is preferred):";
/// The model list goes before the line with this.
const MARKER: &str = "Spawns an agent";

impl Call {
    /// Whether Codex itself sent it. Codex calls itself after the app that started it
    /// (`codex_chatgpt_android_remote`, `codex_exec`, any name an app gives), so what counts is the
    /// header it describes its turn with. Go knew only the names here, and Claude agents failed
    /// under every other.
    pub(super) fn is_from_codex(&self) -> bool {
        let agent = self.header("user-agent").unwrap_or_default().trim();
        self.client == Protocol::Codex
            && (self.headers.contains_key("x-codex-turn-metadata")
                || agent == "codex_cli_rs"
                || ["Codex Desktop/", "codex-tui/", "codex_cli_rs/"]
                    .iter()
                    .any(|name| agent.starts_with(name)))
    }

    /// Prepare the tools for whichever provider gets the request. One without them keeps its bytes.
    pub(super) fn prepare_agent_tools(&mut self, models: &str) {
        if self.is_from_codex() && prepare(&mut self.body, models) {
            self.raw = self.body.to_string().into_bytes();
        }
    }
}

fn prepare(body: &mut Value, models: &str) -> bool {
    if is_name_taken(body) {
        return false;
    }
    let mut changed = false;
    for tools in tool_lists(body) {
        each_tool(tools, &mut |tool| {
            if !is_message_tool(tool) {
                return;
            }
            if let (SPAWN, Some(Value::String(description))) =
                (trimmed(tool, "name"), tool.get("description"))
            {
                let listed = with_models(description, models);
                if listed != *description {
                    tool["description"] = listed.into();
                    changed = true;
                }
            }
            let message = tool
                .pointer_mut("/parameters/properties/message")
                .and_then(Value::as_object_mut);
            changed |= message.is_some_and(|message| message.shift_remove("encrypted").is_some());
        });
    }
    changed
}

/// Make a request from [`Call::is_from_codex`] one that OpenAI takes. Whether its answer needs
/// [`restore`].
pub(super) fn rename(body: &mut Value) -> bool {
    if is_name_taken(body) {
        return false;
    }
    unwrap_messages(body);
    let mut renamed = false;
    for tools in tool_lists(body) {
        each_tool(tools, &mut |tool| {
            let holds_message_tool = |tools: &Vec<Value>| tools.iter().any(is_message_tool);
            if trimmed(tool, "type") == "namespace"
                && trimmed(tool, "name") == NAMESPACE
                && tool
                    .get("tools")
                    .and_then(Value::as_array)
                    .is_some_and(holds_message_tool)
            {
                tool["name"] = RENAMED.into();
                renamed = true;
            }
        });
    }
    renamed
}

/// Agents' messages that are plain text in a wrapper for encrypted ones. What OpenAI did encrypt
/// it must get back as it is.
fn unwrap_messages(body: &mut Value) {
    let items = body
        .get_mut("input")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten();
    for item in items.filter(|item| trimmed(item, "type") == "agent_message") {
        for part in item
            .get_mut("content")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            if trimmed(part, "type") != "encrypted_content" {
                continue;
            }
            let Some(fields) = part.as_object_mut() else {
                continue;
            };
            let text = match fields.get("encrypted_content") {
                Some(Value::String(text)) if !is_encrypted(text) => text.clone(),
                _ => continue,
            };
            fields.insert("type".into(), "input_text".into());
            fields.insert("text".into(), text.into());
            fields.shift_remove("encrypted_content");
        }
    }
}

/// Undo [`rename`] in an event of the answer. Whether anything changed.
pub(super) fn restore(value: &mut Value) -> bool {
    match value {
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |changed, item| restore(item) | changed),
        Value::Object(fields) => {
            let is_output = matches!(
                kind(fields),
                "function_call_output" | "custom_tool_call_output"
            );
            let mut changed = restore_name(fields);
            for (key, value) in fields {
                // These hold what the model or a tool wrote.
                if !matches!(key.as_str(), "arguments" | "input") && !(is_output && key == "output")
                {
                    changed |= restore(value);
                }
            }
            changed
        }
        _ => false,
    }
}

fn restore_name(fields: &mut Map<String, Value>) -> bool {
    let is_call = matches!(kind(fields), "function_call" | "custom_tool_call");
    let is_namespace = kind(fields) == "namespace";
    let mut changed = false;
    if is_call && fields.get("namespace").is_some_and(|name| name == RENAMED) {
        fields.insert("namespace".into(), NAMESPACE.into());
        changed = true;
    }
    let Some(rest) = fields
        .get("name")
        .and_then(Value::as_str)
        .and_then(|name| name.strip_prefix(RENAMED))
    else {
        return changed;
    };
    // OpenAI may also give the namespace as part of the name.
    let name = match (rest.strip_prefix('.'), rest.strip_prefix("__")) {
        _ if is_namespace && rest.is_empty() => NAMESPACE.to_string(),
        (Some(tool), _) if is_call && !tool.is_empty() => {
            let tool = tool.to_string();
            fields.insert("namespace".into(), NAMESPACE.into());
            tool
        }
        (_, Some(tool)) if is_call => format!("{NAMESPACE}__{tool}"),
        _ => return changed,
    };
    fields.insert("name".into(), name.into());
    true
}

fn kind(fields: &Map<String, Value>) -> &str {
    fields
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
}

// --- Tools ---

fn trimmed<'a>(value: &'a Value, key: &str) -> &'a str {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
}

fn is_message_tool(tool: &Value) -> bool {
    trimmed(tool, "type") == "function" && MESSAGE_TOOLS.contains(&trimmed(tool, "name"))
}

fn is_name_taken(body: &mut Value) -> bool {
    let mut taken = false;
    for tools in tool_lists(body) {
        each_tool(tools, &mut |tool| {
            let rest = trimmed(tool, "name").strip_prefix(RENAMED);
            taken |= rest.is_some_and(|rest| {
                rest.is_empty() || rest.starts_with("__") || rest.starts_with('.')
            });
        });
    }
    taken
}

/// `tools`, and those that `additional_tools` items add.
fn tool_lists(body: &mut Value) -> Vec<&mut Vec<Value>> {
    let mut lists = Vec::new();
    for (key, value) in body.as_object_mut().into_iter().flatten() {
        match (key.as_str(), value) {
            ("tools", Value::Array(tools)) => lists.push(tools),
            ("input", Value::Array(items)) => {
                let adding = items
                    .iter_mut()
                    .filter(|item| trimmed(item, "type") == "additional_tools");
                lists.extend(adding.filter_map(|item| item.get_mut("tools")?.as_array_mut()));
            }
            _ => {}
        }
    }
    lists
}

/// Visit the tools, each namespace before those in it.
fn each_tool(tools: &mut [Value], visit: &mut dyn FnMut(&mut Value)) {
    for tool in tools {
        visit(tool);
        if trimmed(tool, "type") == "namespace" {
            if let Some(Value::Array(inner)) = tool.get_mut("tools") {
                each_tool(inner, visit);
            }
        }
    }
}

// --- The model list ---

/// The description of `spawn_agent` with `models` in place of any list it has.
fn with_models(description: &str, models: &str) -> String {
    if models.is_empty() {
        return description.into();
    }
    let (mut text, indent) = without_models(description);
    let section = format!("{indent}{HEADING}\n{models}");
    if let Some(at) = text.find(MARKER) {
        let line = text[..at].rfind('\n').map_or(0, |end| end + 1);
        text.insert_str(line, &format!("{section}\n"));
    } else {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push_str("\n\n");
        }
        text.push_str(&section);
    }
    text
}

/// The description without its lists, and the first one's indent.
fn without_models(description: &str) -> (String, &str) {
    let (mut kept, mut indent) = (String::new(), "");
    let mut lines = description.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        if line.trim() != HEADING {
            kept.push_str(line);
            continue;
        }
        if indent.is_empty() {
            indent = &line[..line.find(HEADING).unwrap_or(0)];
        }
        while lines
            .next_if(|line| line.trim().starts_with("- "))
            .is_some()
        {}
    }
    (kept, indent)
}
