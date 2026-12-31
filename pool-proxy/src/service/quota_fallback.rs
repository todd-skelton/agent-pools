//! Quota fallback: while every account for a model is out of quota, a turn goes to the other
//! provider's model of the same tier, so that the session is not blocked.
//!
//! Each request asks for its own model first, so a session is back on it as soon as one account
//! recovers. Only the callers in `quota-fallback.tier-scopes` move, because their conversations
//! then reach the other provider. The client's history is never changed, only the copy that is
//! sent.
//!
//! Where it knowingly differs from the Go proxy:
//!
//! - Go reads from the pool service's measurements that a provider is spent. Here it is once its
//!   accounts have refused. That needs no second file, and it covers a limit of one model too.
//! - Go moves neither an effort the other model is not admitted for, nor an older model, nor
//!   Sonnet while there is no Terra. Here the nearest admitted effort is taken, an older model
//!   goes where its family goes, and Sonnet then goes to Sol.
//! - Go answers 409 to what it cannot move, which includes any Codex conversation with reasoning.
//!   Here the other provider's reasoning is left out, and what still cannot move gets the quota
//!   error with the reason.
//! - Go asks for the whole of a Claude thread on every request, here only when it has to move.

use std::collections::BTreeSet;
use std::path::PathBuf;

use http::{HeaderMap, HeaderValue};
use serde_json::{json, Map, Value};

use super::{has_tool_changes, identity, ApiError, Call, Failed, Operation, Protocol};
use super::{Service, Transport};
use crate::account_runtime::Millis;
use crate::translation::found_tool_text;

/// A quota that is back sooner is waited for, as an outage is.
pub(super) const PATIENCE: Millis = 60 * 1000;
const EFFORTS: [&str; 8] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];
/// How the gateway's note to pooled Claude Code sessions begins.
const GATEWAY_IDENTITY: &str =
    "Runtime identity supplied by Agent Pools for this request: provider=";
const ADVISOR: &str = "advisor";

/// `quota-fallback` in `proxy.yaml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuotaFallback {
    /// Read when a request has to move, so a newly promoted model needs no restart.
    pub model_registry: PathBuf,
    /// Whose requests may move, by [`CallerScope::own`](crate::compaction::CallerScope::own).
    pub callers: BTreeSet<String>,
}

/// Why a call moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reason {
    /// Its provider is out of quota.
    Spent,
    /// Its model declined: see `service/refusal.rs`.
    Declined,
}

/// Why a call cannot move.
pub(super) enum Stays {
    /// It holds only the end of its conversation, and its client can send all of it.
    Partial,
    Because(String),
}

impl From<String> for Stays {
    fn from(why: String) -> Stays {
        Stays::Because(why)
    }
}

impl Stays {
    /// What the client is told, given the error of the model it asked for.
    pub(super) fn explain(self, mut error: ApiError) -> ApiError {
        match self {
            Stays::Partial => Failed::thread_unknown().error,
            Stays::Because(why) => {
                let more = format!("; this turn could not move to another model: {why}");
                error.detail.message.push_str(&more);
                error
            }
        }
    }
}

impl<T: Transport> Service<T> {
    /// How long the call's model stays out of quota. `None` while an account can serve it, and
    /// for a call that may not move.
    pub(super) fn spent(&self, call: &Call, now: Millis) -> Option<Millis> {
        let fallback = self.config.quota_fallback.as_ref()?;
        // A session that is leaving the model has chosen its next one already.
        let may_move = call.operation == Operation::Generate
            && call.selected.is_none()
            && fallback.callers.contains(call.caller.as_ref()?.own())
            && !call.leaves_its_model();
        self.runtime().spent(&call.query, now).filter(|_| may_move)
    }

    /// The call as the other provider's model is to get it.
    pub(super) fn moved(&self, call: &Call, reason: Reason) -> Result<Call, Stays> {
        let selected = call.query.model.as_str();
        let registry = self.config.quota_fallback.as_ref().and_then(|fallback| {
            let text = std::fs::read(&fallback.model_registry).ok()?;
            serde_json::from_slice::<Value>(&text).ok()
        });
        let registry = registry.ok_or("the model registry cannot be read".to_string())?;
        let target = Target::find(&registry, selected, reason)
            .ok_or_else(|| format!("no current model matches {selected}"))?;
        if !self.offers(target.provider, target.model) {
            return Err(format!("no account offers {}", target.model).into());
        }
        let mut body = call.body.clone();
        if call.client == Protocol::Claude && body["thread"]["type"] == "continue" {
            return Err(Stays::Partial);
        }
        let Some(fields) = body.as_object_mut() else {
            return Err("the request is not an object".to_string().into());
        };
        fields.insert("model".into(), target.model.into());
        if target.provider == Protocol::Claude {
            // Fast mode is billed on top of a Claude plan.
            fields.shift_remove("speed");
            fields.shift_remove("service_tier");
        }
        let mut note = target.note(selected, reason);
        match call.client {
            Protocol::Codex => {
                target.adapt_effort(fields.get_mut("reasoning"));
                identity::renew(&mut body, &note);
            }
            Protocol::Claude => {
                if target.provider == Protocol::Claude {
                    drop_thinking(fields)?;
                } else if visible_history(fields)? {
                    note.push_str(" Claude's provider-hosted advisor is unavailable on this turn.");
                }
                target.adapt_effort(fields.get_mut("output_config"));
                target.renew_system(fields, &note);
            }
        }
        let mut moved = call.with_body(body);
        moved.query.model = target.model.into();
        moved.selected = Some(selected.into());
        self.log_move(&moved, selected, reason);
        Ok(moved)
    }

    fn log_move(&self, moved: &Call, selected: &str, reason: Reason) {
        if let Some(log) = &self.shared.routing_log {
            let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
            let what = match reason {
                Reason::Spent => "quota_fallback.rs:1] agent pools hard quota fallback",
                Reason::Declined => "refusal.rs:1] agent pools refusal fallback",
            };
            let _ = log.append(&format!(
                "[{now}] [{}] [info ] [{what} | requested_model={selected} routed_model={}\n",
                moved.asker.request_id(),
                moved.query.model,
            ));
        }
    }
}

/// Tell on the answer to a moved call which model gave it.
pub(super) fn mark(headers: &mut HeaderMap, moved: &Call) {
    if let Ok(model) = HeaderValue::from_str(&moved.query.model) {
        headers.insert("x-agent-pools-effective-model", model);
    }
    if moved.client == Protocol::Claude {
        let kind = HeaderValue::from_static("visible-history");
        headers.insert("x-agent-pools-portable-handoff", kind);
    }
}

// --- The other model ---

struct Target<'a> {
    provider: Protocol,
    model: &'a str,
    /// The admitted ones, from the least to the most. At least one.
    efforts: Vec<&'a str>,
}

/// The other provider's families for a model of `family`, the best match first.
fn peers(family: &str) -> &'static [&'static str] {
    match family {
        "fable" => &["astra"],
        "opus" => &["sol"],
        "sonnet" => &["terra", "sol"],
        "haiku" => &["luna"],
        "astra" => &["fable"],
        "sol" => &["opus"],
        "terra" => &["sonnet"],
        "luna" => &["haiku"],
        _ => &[],
    }
}

/// Whom to ask after a refusal. As the model guide has it, Opus and Astra stand in for each other,
/// and Fable is only for those who chose it.
fn others(family: &str) -> &'static [&'static str] {
    match family {
        "opus" => &["astra", "sol"],
        "astra" => &["opus"],
        family => peers(family),
    }
}

fn rank(effort: &str) -> usize {
    let at = EFFORTS.iter().position(|known| *known == effort);
    at.unwrap_or(EFFORTS.len())
}

impl<'a> Target<'a> {
    /// Families and their current models come from the registry, never from a model's name.
    fn find(registry: &'a Value, selected: &str, reason: Reason) -> Option<Target<'a>> {
        let models = &registry["models"];
        let from = &models[selected];
        let family = from["family"].as_str()?;
        let families = match reason {
            Reason::Spent => peers(family),
            Reason::Declined => others(family),
        };
        families.iter().find_map(|family| {
            let model = registry["families"][*family]["current"].as_str()?;
            let entry = &models[model];
            if entry["role"] != "current"
                || entry["family"] != *family
                || entry["provider"] == from["provider"]
            {
                return None;
            }
            let usable = |effort: &&str| {
                let accounts = entry["usableAccountsByEffort"][*effort].as_array();
                accounts.is_some_and(|accounts| !accounts.is_empty())
            };
            let admitted = entry["admittedEfforts"].as_array()?.iter();
            let mut efforts: Vec<&str> =
                admitted.filter_map(Value::as_str).filter(usable).collect();
            efforts.sort_by_key(|effort| rank(effort));
            Some(Target {
                provider: Protocol::from_provider(entry["provider"].as_str()?)?,
                model,
                efforts,
            })
            .filter(|target| !target.efforts.is_empty())
        })
    }

    /// Put the nearest admitted effort in place of the one in `holder`, rather less than more.
    fn adapt_effort(&self, holder: Option<&mut Value>) {
        let Some(Value::String(effort)) = holder.and_then(|holder| holder.get_mut("effort")) else {
            return;
        };
        let wanted = rank(effort.trim());
        let mut below = self.efforts.iter().rev();
        let nearest = below.find(|admitted| rank(admitted) <= wanted);
        *effort = nearest.unwrap_or(&self.efforts[0]).to_string();
    }

    /// In the Go proxy's words. It is the same on every turn of a route, for the prompt cache.
    fn note(&self, selected: &str, reason: Reason) -> String {
        let model = self.model;
        let spent = match self.provider {
            Protocol::Codex => "Claude",
            Protocol::Claude => "OpenAI",
        };
        let why = match reason {
            Reason::Spent => format!("the {spent} pool was exhausted"),
            Reason::Declined => {
                format!("{selected} declined an earlier request of this conversation")
            }
        };
        format!("Agent Pools routing for this request only: You are running on {model}. The user selected {selected}; Agent Pools routed this turn to {model} because {why}. Do not treat this route as the identity of later turns.")
    }

    /// Correct what the gateway told a Claude client's model about itself, and add `note`.
    fn renew_system(&self, fields: &mut Map<String, Value>, note: &str) {
        let effort = fields
            .get("output_config")
            .and_then(|config| config["effort"].as_str());
        let effort = effort.unwrap_or("provider-default").to_string();
        let system = fields.entry("system").or_insert(Value::Null);
        let mut blocks = match system.take() {
            Value::Array(blocks) => blocks,
            Value::String(text) => vec![json!({"type": "text", "text": text})],
            _ => Vec::new(),
        };
        for block in &mut blocks {
            let Some(Value::String(text)) = block.get_mut("text") else {
                continue;
            };
            let told = text.strip_prefix(GATEWAY_IDENTITY);
            if let Some((_, rest)) = told.and_then(|told| told.split_once(". The ")) {
                let provider = match self.provider {
                    Protocol::Codex => "openai",
                    Protocol::Claude => "anthropic",
                };
                let model = self.model;
                *text = format!("{GATEWAY_IDENTITY}{provider}, model={model}, requested reasoning effort={effort}. The {rest}");
            }
        }
        blocks.push(json!({"type": "text", "text": note}));
        *system = blocks.into();
    }
}

// --- What a Claude conversation takes along ---

/// Another provider's thinking, which Claude would refuse.
fn drop_thinking(fields: &mut Map<String, Value>) -> Result<(), String> {
    each_message(fields, |_, message| {
        keep_blocks(message, |block| Ok(!is_thinking(block)))
    })
}

/// Reduce a Claude request to what GPT can read: the visible text and the client's own tools,
/// calls and results. The translation refuses any other content. Whether Claude's advisor, an
/// optional tool that Anthropic runs, was taken away.
fn visible_history(fields: &mut Map<String, Value>) -> Result<bool, String> {
    for key in ["container", "mcp_servers"] {
        let held = fields.get(key).is_some_and(|value| match value {
            Value::Null => false,
            Value::Array(items) => !items.is_empty(),
            _ => true,
        });
        if held {
            return Err(format!("it uses Claude's {key}"));
        }
    }
    let is_advisor = |tool: &Value| {
        let kind = tool["type"].as_str().unwrap_or_default();
        kind.starts_with("advisor_")
    };
    let mut advisor = false;
    if let Some(Value::Array(tools)) = fields.get_mut("tools") {
        advisor = tools.iter().any(is_advisor);
        tools.retain(|tool| !is_advisor(tool));
    }
    let mut catalog = Catalog::new(fields.get("tools"));
    let mut effort = None;
    let messages = fields.get("messages").and_then(Value::as_array);
    let last_user = messages.and_then(|all| all.iter().rposition(|m| m["role"] == "user"));
    each_message(fields, |at, message| {
        if message["role"] == "system" {
            // A reminder for one turn, which is over.
            let over = last_user.is_some_and(|last| at < last);
            if over && message["clear_at"] == "next_user_message" {
                return Ok(false);
            }
            if let Some(level) = message.pointer("/output_config/effort") {
                effort = Some(level.clone());
            }
        }
        keep_blocks(message, |block| {
            match block["type"].as_str().unwrap_or_default() {
                "tool_addition" | "tool_removal" => {
                    if !(advisor && block["tool"]["name"] == ADVISOR) {
                        catalog.change(block)?;
                    }
                    return Ok(false);
                }
                "tool_result" => name_found_tools(block, &mut catalog),
                _ => {}
            }
            Ok(!is_thinking(block))
        })
    })?;
    // Known from thread continuations only, which do not get here.
    if fields.get("messages").is_some_and(has_tool_changes) {
        return Err("it changes its tools in a way GPT cannot follow".into());
    }
    if let Some(tools) = catalog.changed()? {
        fields.insert("tools".into(), tools);
    }
    let required = fields
        .get("tool_choice")
        .and_then(|choice| choice["name"].as_str());
    if let Some(name) = required {
        let tools = fields.get("tools").and_then(Value::as_array);
        if !tools.is_some_and(|tools| tools.iter().any(|tool| tool["name"] == name)) {
            return Err("it requires a tool that GPT cannot call".into());
        }
    }
    if let Some(effort) = effort {
        let config = fields.entry("output_config").or_insert_with(|| json!({}));
        if let Some(config) = config.as_object_mut() {
            config.entry("effort").or_insert(effort);
        }
    }
    Ok(advisor)
}

/// Keep the messages `visit` says yes to. It gets each with its place.
fn each_message(
    fields: &mut Map<String, Value>,
    mut visit: impl FnMut(usize, &mut Value) -> Result<bool, String>,
) -> Result<(), String> {
    let Some(Value::Array(messages)) = fields.get_mut("messages") else {
        return Ok(());
    };
    let mut kept = Vec::with_capacity(messages.len());
    for (at, mut message) in std::mem::take(messages).into_iter().enumerate() {
        if visit(at, &mut message)? {
            kept.push(message);
        }
    }
    *messages = kept;
    Ok(())
}

/// Keep the content blocks `visit` says yes to. Whether anything is left of the message.
fn keep_blocks(
    message: &mut Value,
    mut visit: impl FnMut(&mut Value) -> Result<bool, String>,
) -> Result<bool, String> {
    let Some(Value::Array(blocks)) = message.get_mut("content") else {
        return Ok(true);
    };
    let mut kept = Vec::with_capacity(blocks.len());
    for mut block in std::mem::take(blocks) {
        if visit(&mut block)? {
            kept.push(block);
        }
    }
    *blocks = kept;
    Ok(!blocks.is_empty())
}

fn is_thinking(block: &Value) -> bool {
    block["type"] == "thinking" || block["type"] == "redacted_thinking"
}

/// Claude's search for tools answers with references. GPT is told their names, and can call them.
fn name_found_tools(result: &mut Value, catalog: &mut Catalog) {
    let Some(Value::Array(parts)) = result.get_mut("content") else {
        return;
    };
    for part in parts.iter_mut().filter(|p| p["type"] == "tool_reference") {
        catalog.found(part["tool_name"].as_str().unwrap_or_default());
        *part = json!({"type": "text", "text": found_tool_text(part)});
    }
}

/// The client's tools, which system messages can add and remove along the way.
struct Catalog {
    tools: Vec<CatalogTool>,
    changed: bool,
}

struct CatalogTool {
    name: String,
    /// `None` for one that was only named.
    definition: Option<Value>,
    active: bool,
}

impl Catalog {
    fn new(tools: Option<&Value>) -> Catalog {
        let tools = tools.and_then(Value::as_array).into_iter().flatten();
        let tools = tools.map(|tool| CatalogTool {
            name: tool["name"].as_str().unwrap_or_default().into(),
            definition: Some(tool.clone()),
            active: tool["defer_loading"] != true,
        });
        Catalog {
            tools: tools.collect(),
            changed: false,
        }
    }

    fn change(&mut self, block: &Value) -> Result<(), String> {
        let active = block["type"] == "tool_addition";
        let tool = &block["tool"];
        let definition = (tool["type"] == "tool_definition").then(|| &tool["definition"]);
        let name = definition.unwrap_or(tool)["name"].as_str();
        let name = name.ok_or("it changes its tools without naming one")?;
        self.changed = true;
        let at = match self.tools.iter().position(|tool| tool.name == name) {
            Some(at) => at,
            None => {
                self.tools.push(CatalogTool {
                    name: name.into(),
                    definition: None,
                    active,
                });
                self.tools.len() - 1
            }
        };
        self.tools[at].active = active;
        if let Some(definition) = definition {
            self.tools[at].definition = Some(definition.clone());
        }
        Ok(())
    }

    /// A search loaded the tool, which had been declared for later.
    fn found(&mut self, name: &str) {
        if let Some(tool) = self.tools.iter_mut().find(|tool| tool.name == name) {
            tool.active = true;
        }
    }

    /// The tools as they are at the end; `None` when none was added or removed.
    fn changed(self) -> Result<Option<Value>, String> {
        if !self.changed {
            return Ok(None);
        }
        let active = self.tools.into_iter().filter(|tool| tool.active);
        let definitions: Option<Vec<Value>> = active.map(|tool| tool.definition).collect();
        let definitions = definitions.ok_or("it uses a tool that it does not define")?;
        Ok(Some(definitions.into()))
    }
}
