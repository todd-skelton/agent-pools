//! Pure translation between Codex Responses and Claude Messages.
//!
//! Each protocol is read into the normalized types below and written from them, so neither side
//! knows the other. The reference is the patched Go proxy (`proxy-build/pool.patch` on upstream
//! CLIProxyAPI 5b27856). This slice covers text, reasoning, function and freeform tool calls with
//! their results, images, readable messages between Codex agents, stop reasons, usage, and stream
//! errors. For Codex clients of Claude it also covers namespaced tools, `additional_tools`, the
//! tool search Codex runs itself, and Claude's web search with its citations. For Claude clients of
//! Codex it also covers PDFs, and tools that are added, removed or found along the way.
//!
//! Reasoning is sealed by the provider that produced it. A seal the target did not issue would
//! fail the whole request, so reasoning from another provider is left out, as in the Go proxy.
//!
//! Content outside the slice (other documents, structured output, cache breakpoints on the Codex
//! side, and server tools for Claude clients of Codex) is refused with [`TranslateError::Unsupported`].
//! Request options the Go proxy itself ignores (`store`, `include`, `metadata`, `temperature`,
//! ...) are ignored here.
//!
//! There is no I/O, clock, or randomness: callers pass timestamps and limits in, and add Claude's
//! `metadata.user_id` themselves. Values are JSON, not bytes, so key order survives only when
//! `serde_json` is built with `preserve_order`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;

use serde_json::{json, Map, Value};

use crate::claude_image;

/// The Responses API limit for tool names and call IDs.
const MAX_RESPONSES_NAME: usize = 64;
/// Marks an `encrypted_content` that carries Claude's `redacted_thinking` data.
const REDACTED_PREFIX: &str = "claude-redacted-thinking:";
/// How the note begins that tells the user another model goes on after a refusal. It is a message
/// of its own, which Claude is not sent back.
const NOTE: &str = "[Agent Pools] ";
/// Reasoning efforts from lowest to highest.
const EFFORTS: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];
/// Claude's name for the tool search that Codex runs itself.
const TOOL_SEARCH: &str = "tool_search";
const WEB_SEARCH: &str = "web_search";
const PDF: &str = "application/pdf";
/// Anthropic requires server tool IDs to start with this.
const SERVER_TOOL_PREFIX: &str = "srvtoolu_";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranslateError {
    /// The payload does not have the shape its protocol requires.
    Invalid { at: String, expected: &'static str },
    /// The payload is valid but outside this slice.
    Unsupported { at: String, what: String },
}

/// Add the default Claude prompt-cache breakpoints used for translated callers.
///
/// Native Claude clients place these themselves. Responses callers do not have a
/// Claude cache-control field, so the proxy owns placement: one stable system
/// breakpoint and one rolling breakpoint on the latest eligible turn. This is
/// intentionally applied to the translated Claude body, before the service adds
/// its Claude-Code identity blocks.
///
/// Anthropic refuses a longer lifetime after a shorter one, so every breakpoint of a
/// request has to use the same `lifetime`.
pub fn ensure_claude_cache_control(body: &mut Value, lifetime: CacheLifetime) {
    let marker = || lifetime.marker();

    let system_has_marker = body
        .get("system")
        .and_then(Value::as_array)
        .is_some_and(|blocks| {
            blocks
                .iter()
                .any(|block| block.get("cache_control").is_some())
        });
    if let Some(blocks) = body.get_mut("system").and_then(Value::as_array_mut) {
        if !blocks.is_empty() && !system_has_marker {
            if let Some(last) = blocks.last_mut().and_then(Value::as_object_mut) {
                last.insert("cache_control".into(), marker());
            }
        }
    }

    // If there is no cacheable system prefix, keep tool definitions resident.
    // Deferred tools cannot carry a breakpoint.
    let system_cacheable = body
        .get("system")
        .and_then(Value::as_array)
        .is_some_and(|blocks| !blocks.is_empty());
    if !system_cacheable {
        if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
            let has_marker = tools.iter().any(|tool| tool.get("cache_control").is_some());
            if !has_marker {
                if let Some(tool) = tools
                    .iter_mut()
                    .rev()
                    .find(|tool| tool["defer_loading"] != true)
                {
                    if let Some(tool) = tool.as_object_mut() {
                        tool.insert("cache_control".into(), marker());
                    }
                }
            }
        }
    }

    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let mut latest = None;
    for (index, message) in messages.iter().enumerate() {
        let role = message["role"].as_str().unwrap_or_default();
        if !matches!(role, "user" | "assistant") {
            continue;
        }
        let eligible = match &message["content"] {
            Value::String(_) => true,
            Value::Array(parts) if !parts.is_empty() => {
                role != "assistant"
                    || parts.last().is_none_or(|part| {
                        !matches!(
                            part["type"].as_str(),
                            Some("thinking" | "redacted_thinking")
                        )
                    })
            }
            _ => false,
        };
        if eligible {
            latest = Some(index);
        }
    }
    let Some(index) = latest else { return };
    let message = &mut messages[index];
    let has_marker = match &message["content"] {
        Value::Array(parts) => parts.iter().any(|part| part.get("cache_control").is_some()),
        _ => false,
    };
    if has_marker {
        return;
    }
    match &mut message["content"] {
        Value::String(text) => {
            let text = std::mem::take(text);
            message["content"] = json!([{"type": "text", "text": text, "cache_control": marker()}]);
        }
        Value::Array(parts) => {
            if let Some(last) = parts.last_mut().and_then(Value::as_object_mut) {
                last.insert("cache_control".into(), marker());
            }
        }
        _ => {}
    }
}

/// How long Anthropic keeps a cached prefix after its last use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheLifetime {
    FiveMinutes,
    OneHour,
}

impl CacheLifetime {
    pub fn marker(self) -> Value {
        match self {
            Self::FiveMinutes => json!({"type": "ephemeral"}),
            Self::OneHour => json!({"type": "ephemeral", "ttl": "1h"}),
        }
    }
}

impl fmt::Display for TranslateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid { at, expected } => write!(f, "{at}: expected {expected}"),
            Self::Unsupported { at, what } => write!(f, "{at}: {what} is not translated"),
        }
    }
}

impl std::error::Error for TranslateError {}

type Result<T> = std::result::Result<T, TranslateError>;

fn invalid<T>(at: impl Into<String>, expected: &'static str) -> Result<T> {
    Err(TranslateError::Invalid {
        at: at.into(),
        expected,
    })
}

fn unsupported<T>(at: impl Into<String>, what: impl Into<String>) -> Result<T> {
    Err(TranslateError::Unsupported {
        at: at.into(),
        what: what.into(),
    })
}

// Normalized request

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Part {
    Text(String),
    /// Text with the Claude citations behind it, which Claude takes back only unchanged.
    Cited {
        text: String,
        citations: Vec<Value>,
    },
    Image(Image),
    /// A PDF, in Base64.
    Pdf(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Image {
    Base64 { media_type: String, data: String },
    Url(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum ToolInput {
    /// A JSON object.
    Json(Value),
    /// The input of a freeform ("custom") Codex tool.
    Freeform(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum ToolOutput {
    Text(String),
    Parts(Vec<Part>),
    /// The names of the tools a tool search found.
    Found(Vec<String>),
}

/// Ties reasoning to its provider, which needs it back unchanged to continue from that reasoning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seal {
    /// Claude's `signature` or Codex's `encrypted_content`; empty when there was none.
    Signature(String),
    /// The data of a Claude `redacted_thinking` block, which has no readable text.
    Redacted(String),
}

/// One conversation entry, in source order.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    /// System-level text inside the conversation.
    System(Vec<String>),
    Message {
        role: Role,
        parts: Vec<Part>,
    },
    /// The assistant's reasoning, or the summary of it that the provider showed.
    Reasoning {
        text: String,
        seal: Seal,
    },
    ToolCall {
        id: String,
        name: String,
        input: ToolInput,
    },
    /// `call_id` is `None` for the standalone outputs Codex seeds a delegated thread with.
    ToolResult {
        call_id: Option<String>,
        output: ToolOutput,
        is_error: bool,
    },
    /// A web search the provider ran, with its results as the client kept them.
    WebSearch {
        id: String,
        query: String,
        results: Value,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum ToolKind {
    /// Holds the parameter schema; `Null` when none was declared.
    Function(Value),
    Freeform,
    /// The tool search Codex runs itself. Holds the parameter schema.
    ToolSearch(Value),
    /// Claude's own web search. Holds the options of its declaration.
    WebSearch(Map<String, Value>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Tool {
    pub name: String,
    pub description: Option<String>,
    pub kind: ToolKind,
    /// Found by a tool search: Claude loads it only where a search result refers to it.
    pub deferred: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolChoice {
    Auto,
    None,
    Required,
    Named(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effort {
    Off,
    /// The model decides.
    Auto,
    /// A lowercase level name.
    Level(String),
    /// Thinking tokens.
    Budget(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Summary {
    Omitted,
    Auto,
    Concise,
    Detailed,
}

/// What the client asked for; `None` leaves the choice to the target's default.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReasoningConfig {
    pub effort: Option<Effort>,
    pub summary: Option<Summary>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    pub system: Vec<String>,
    pub items: Vec<Item>,
    pub tools: Vec<Tool>,
    pub tool_choice: Option<ToolChoice>,
    pub max_output_tokens: Option<u64>,
    pub parallel_tool_calls: bool,
    /// Codex `service_tier: priority`, Claude `speed: fast`.
    pub fast: bool,
    pub reasoning: ReasoningConfig,
}

/// What the model catalog says about the target's reasoning.
#[derive(Clone, Copy, Debug, Default)]
pub enum Thinking<'a> {
    /// The model is not in the catalog. The setting is passed on for the upstream to judge.
    #[default]
    Unknown,
    /// The model does not reason, so any setting is left out.
    Unsupported,
    Supported(ThinkingLimits<'a>),
}

/// The catalog's `thinking` entry. Zero budgets mean the model has no budget range.
#[derive(Clone, Copy, Debug, Default)]
pub struct ThinkingLimits<'a> {
    /// Effort levels. A Claude model without any takes a token budget instead.
    pub levels: &'a [String],
    pub min_budget: u64,
    pub max_budget: u64,
    /// Whether reasoning can be turned off.
    pub zero_allowed: bool,
    /// Whether the model can pick its own budget.
    pub dynamic_allowed: bool,
}

/// The Claude model a request is written for.
#[derive(Clone, Copy, Debug)]
pub struct ClaudeTarget<'a> {
    pub model: &'a str,
    /// The model's output limit from the live or static catalog, when known.
    pub output_limit: Option<u64>,
    pub thinking: Thinking<'a>,
    pub stream: bool,
}

/// The Codex model a request is written for.
#[derive(Clone, Copy, Debug)]
pub struct CodexTarget<'a> {
    pub model: &'a str,
    pub thinking: Thinking<'a>,
}

/// Translate a Codex Responses request into a Claude Messages request.
pub fn responses_request_to_claude(body: &Value, target: ClaudeTarget<'_>) -> Result<Value> {
    Request::from_responses(body)?.to_claude(target)
}

/// Translate a Claude Messages request into a Codex Responses request.
pub fn claude_request_to_responses(body: &Value, target: CodexTarget<'_>) -> Result<Value> {
    Request::from_claude(body)?.to_responses(target)
}

// JSON helpers

fn get_str<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn need_str<'a>(value: &'a Value, key: &str, at: &str) -> Result<&'a str> {
    match value.get(key).and_then(Value::as_str) {
        Some(text) => Ok(text),
        None => invalid(format!("{at}.{key}"), "a string"),
    }
}

fn need_name<'a>(value: &'a Value, key: &str, at: &str) -> Result<&'a str> {
    match need_str(value, key, at)?.trim() {
        "" => invalid(format!("{at}.{key}"), "a non-empty string"),
        name => Ok(name),
    }
}

fn need_u64(value: &Value, key: &str, at: &str) -> Result<u64> {
    match value.get(key).and_then(Value::as_u64) {
        Some(number) => Ok(number),
        None => invalid(format!("{at}.{key}"), "a non-negative integer"),
    }
}

/// The value under `key`, treating JSON null as absent.
fn present<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.get(key).filter(|v| !v.is_null())
}

fn array<'a>(value: &'a Value, key: &str) -> Result<&'a [Value]> {
    match present(value, key) {
        None => Ok(&[]),
        Some(Value::Array(items)) => Ok(items),
        Some(_) => invalid(key, "an array"),
    }
}

fn blank(text: &str) -> bool {
    text.trim().is_empty()
}

fn text_block(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

fn type_label(value: &Value) -> String {
    match get_str(value, "type") {
        "" => "no type".into(),
        kind => format!("type {kind:?}"),
    }
}

// Responses request -> normalized

impl Request {
    pub fn from_responses(body: &Value) -> Result<Self> {
        if !body.is_object() {
            return invalid("request", "an object");
        }
        if present(body, "previous_response_id").is_some() {
            return unsupported("previous_response_id", "stored conversation state");
        }

        let format = body.get("text").and_then(|t| present(t, "format"));
        let format = match format.or_else(|| present(body, "response_format")) {
            Some(format) => structured_output_instruction(format)?,
            None => None,
        };

        let tools = ResponsesTools::read(body)?;
        let mut request = Request {
            system: Vec::new(),
            items: Vec::new(),
            tools: Vec::new(),
            tool_choice: responses_tool_choice(body, &tools)?,
            max_output_tokens: match present(body, "max_output_tokens") {
                Some(_) => Some(need_u64(body, "max_output_tokens", "request")?),
                None => None,
            },
            parallel_tool_calls: body
                .get("parallel_tool_calls")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            fast: get_str(body, "service_tier") == "priority",
            reasoning: responses_reasoning_config(body)?,
        };
        request.system.extend(
            present(body, "instructions")
                .and_then(Value::as_str)
                .map(String::from),
        );
        request.system.extend(format);
        let mut unanswered = HashMap::new();
        for (i, item) in array(body, "input")?.iter().enumerate() {
            // A tool search has its own output type, so no other output can be mistaken for it.
            let search = get_str(item, "type") == "tool_search_call";
            let own_name = get_str(item, "name").trim();
            let Some(item) = responses_item(item, &format!("input[{i}]"), &unanswered, &tools)?
            else {
                continue;
            };
            match &item {
                Item::ToolCall { id, .. } if !search => {
                    unanswered.insert(id.clone(), own_name.to_string());
                }
                Item::ToolResult {
                    call_id: Some(id), ..
                } => {
                    unanswered.remove(id);
                }
                _ => {}
            }
            request.items.push(item);
        }
        request.tools = tools.0.into_iter().map(|declared| declared.tool).collect();
        Ok(request)
    }
}

/// What the Go proxy asks Claude for in place of a response format: Claude gets it as text.
fn structured_output_instruction(format: &Value) -> Result<Option<String>> {
    const ONLY_JSON: &str = "Do not include any explanations, markdown code blocks (such as ```json), or any text outside of the JSON object.";
    let any_object = || {
        Ok(Some(format!(
            "You must format your entire response as a valid JSON object. {ONLY_JSON}"
        )))
    };
    match get_str(format, "type") {
        "text" => return Ok(None),
        "json_object" => return any_object(),
        "json_schema" => {}
        _ => {
            return unsupported(
                "text.format",
                format!("a format with {}", type_label(format)),
            )
        }
    }
    // Chat clients nest these under `json_schema`; Responses clients do not.
    let nested = &format["json_schema"];
    let Some(schema) = present(nested, "schema").or_else(|| present(format, "schema")) else {
        return any_object();
    };
    let mut text = String::from(
        "You must format your entire response as valid JSON that conforms strictly to the following JSON schema:\n",
    );
    for (label, key) in [
        ("Schema Name", "name"),
        ("Schema Description", "description"),
    ] {
        let value = [nested, format]
            .into_iter()
            .map(|from| get_str(from, key).trim())
            .find(|value| !value.is_empty());
        if let Some(value) = value {
            text.push_str(&format!("{label}: {value}\n"));
        }
    }
    text.push_str(&format!("JSON Schema:\n{schema}\n{ONLY_JSON}"));
    Ok(Some(text))
}

fn responses_reasoning_config(body: &Value) -> Result<ReasoningConfig> {
    let Some(reasoning) = present(body, "reasoning") else {
        return Ok(ReasoningConfig::default());
    };
    let effort = match present(reasoning, "effort") {
        None => None,
        Some(Value::String(effort)) => match effort.trim().to_ascii_lowercase().as_str() {
            "" => None,
            "none" => Some(Effort::Off),
            "auto" => Some(Effort::Auto),
            level => Some(Effort::Level(level.to_string())),
        },
        Some(_) => return invalid("reasoning.effort", "a string"),
    };
    let summary =
        ["summary", "generate_summary"]
            .iter()
            .find_map(|key| match reasoning.get(key)? {
                Value::Null => Some(Summary::Omitted),
                Value::String(detail) => match detail.trim().to_ascii_lowercase().as_str() {
                    "none" => Some(Summary::Omitted),
                    "auto" => Some(Summary::Auto),
                    "concise" => Some(Summary::Concise),
                    "detailed" => Some(Summary::Detailed),
                    _ => None,
                },
                _ => None,
            });
    Ok(ReasoningConfig { effort, summary })
}

/// The summary, or the full text when there is no summary.
fn responses_reasoning_text(item: &Value) -> Result<String> {
    for key in ["summary", "content"] {
        let parts = array(item, key)?;
        let text: String = parts
            .iter()
            .map(|part| part.as_str().unwrap_or_else(|| get_str(part, "text")))
            .collect();
        if !text.is_empty() {
            return Ok(text);
        }
    }
    Ok(String::new())
}

/// `None` for an item that adds nothing to the conversation. `unanswered` maps the ID of each open
/// call to the name it was made with.
fn responses_item(
    item: &Value,
    at: &str,
    unanswered: &HashMap<String, String>,
    tools: &ResponsesTools,
) -> Result<Option<Item>> {
    refuse_cache_control(item, at)?;
    match get_str(item, "type") {
        // Always the user's turn, whatever `role` says.
        "agent_message" => return responses_agent_message(item, at).map(Some),
        // `ResponsesTools` holds what it declares.
        "additional_tools" if present(item, "content").is_none() => return Ok(None),
        _ => {}
    }
    let role = get_str(item, "role").trim().to_ascii_lowercase();
    if matches!(role.as_str(), "system" | "developer") {
        return Ok(Some(Item::System(responses_system(item, at)?)));
    }
    let kind = match get_str(item, "type") {
        "" if !role.is_empty() => "message",
        kind => kind,
    };
    let item = match kind {
        "message" => responses_message(item, &role, at)?,
        "reasoning" => {
            let encrypted = get_str(item, "encrypted_content").trim();
            let seal = match encrypted.strip_prefix(REDACTED_PREFIX) {
                Some(data) => Seal::Redacted(data.trim().to_string()),
                None => Seal::Signature(encrypted.to_string()),
            };
            Item::Reasoning {
                text: responses_reasoning_text(item)?,
                seal,
            }
        }
        "function_call" | "custom_tool_call" => {
            let input = if kind == "custom_tool_call" {
                ToolInput::Freeform(need_str(item, "input", at)?.to_string())
            } else {
                // Claude only takes objects; the Go proxy sends {} for anything else.
                let parsed = serde_json::from_str::<Value>(need_str(item, "arguments", at)?).ok();
                ToolInput::Json(parsed.filter(Value::is_object).unwrap_or_else(|| json!({})))
            };
            let id = need_name(item, "call_id", at)?.to_string();
            Item::ToolCall {
                id,
                name: responses_called_name(item, at)?,
                input,
            }
        }
        "tool_search_call" => {
            // A search that OpenAI ran has no call_id, and no result Claude could pair it with.
            let id = get_str(item, "call_id").trim();
            if id.is_empty() {
                return Ok(None);
            }
            let input = ToolInput::Json(tool_search_arguments(&item["arguments"]));
            Item::ToolCall {
                id: id.to_string(),
                name: TOOL_SEARCH.into(),
                input,
            }
        }
        "tool_search_output" => {
            let call_id = Some(get_str(item, "call_id").trim())
                .filter(|id| !id.is_empty())
                .map(String::from);
            Item::ToolResult {
                call_id,
                output: ToolOutput::Found(tools.found_by(item, at)?),
                is_error: false,
            }
        }
        "web_search_call" => {
            // Claude takes a search back only with an ID that its result can name.
            let Some(id) = claude_server_tool_id(get_str(item, "id")) else {
                return Ok(None);
            };
            let action = &item["action"];
            // Searches that OpenAI ran may list several queries or open a page instead.
            let query = [
                get_str(action, "query"),
                action["queries"][0].as_str().unwrap_or(""),
                get_str(action, "url"),
            ]
            .into_iter()
            .map(str::trim)
            .find(|query| !query.is_empty())
            .unwrap_or_default();
            Item::WebSearch {
                id,
                query: query.to_string(),
                results: item["results"].clone(),
            }
        }
        "function_call_output" | "custom_tool_call_output" => {
            let call_id = responses_output_call_id(item, at, unanswered)?;
            let output = match item.get("output") {
                Some(Value::String(text)) => ToolOutput::Text(text.clone()),
                Some(Value::Array(parts)) => ToolOutput::Parts(
                    parts
                        .iter()
                        .enumerate()
                        .map(|(i, part)| responses_part(part, &format!("{at}.output[{i}]")))
                        .collect::<Result<_>>()?,
                ),
                _ => return invalid(format!("{at}.output"), "a string or an array"),
            };
            Item::ToolResult {
                call_id,
                output,
                is_error: false,
            }
        }
        _ => return unsupported(at, format!("an input item with {}", type_label(item))),
    };
    Ok(Some(item))
}

/// The arguments of a tool search as an object. Codex writes one, or a string that holds one.
fn tool_search_arguments(arguments: &Value) -> Value {
    let parsed = match arguments {
        Value::String(text) => serde_json::from_str(text).unwrap_or_default(),
        other => other.clone(),
    };
    if parsed.is_object() {
        parsed
    } else {
        json!({})
    }
}

/// The ID of Claude's `server_tool_use` block behind a `web_search_call`, whose ID may also come
/// from OpenAI. Anthropic allows only letters, digits, and underscores after the prefix.
fn claude_server_tool_id(id: &str) -> Option<String> {
    let id = id.trim();
    let id = id.strip_prefix("ws_").unwrap_or(id);
    let id = id.strip_prefix(SERVER_TOOL_PREFIX).unwrap_or(id);
    let id: String = id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    (!id.is_empty()).then(|| format!("{SERVER_TOOL_PREFIX}{id}"))
}

/// The name a call or a tool choice uses, with its namespace.
fn responses_called_name(value: &Value, at: &str) -> Result<String> {
    let name = need_name(value, "name", at)?;
    Ok(match get_str(value, "namespace").trim() {
        "" => name.to_string(),
        namespace => qualified_name(namespace, name),
    })
}

/// Claude has no namespaces, so the namespace becomes a prefix unless the name already has it.
fn qualified_name(namespace: &str, name: &str) -> String {
    let prefixed = name
        .strip_prefix(namespace)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with("__"));
    if prefixed || name.starts_with("mcp__") {
        name.to_string()
    } else if namespace.ends_with("__") {
        format!("{namespace}{name}")
    } else {
        format!("{namespace}__{name}")
    }
}

/// Codex adds outputs that answer no call, such as messages from other threads, also while calls
/// are open. They carry the name of their tool. The Go proxy also accepts aliases of `call_id` and
/// guesses the call of an output that could belong to an open one. Both are refused here instead of
/// attaching an output to the wrong call.
fn responses_output_call_id(
    item: &Value,
    at: &str,
    unanswered: &HashMap<String, String>,
) -> Result<Option<String>> {
    let id = get_str(item, "call_id").trim();
    if !id.is_empty() {
        return Ok(Some(id.to_string()));
    }
    let own_id = get_str(item, "id").trim();
    let alias = ["tool_call_id", "callId"]
        .iter()
        .any(|key| !blank(get_str(item, key)))
        || !(own_id.is_empty() || own_id.starts_with("fco_"));
    let name = get_str(item, "name").trim();
    let ambiguous =
        !unanswered.is_empty() && (name.is_empty() || unanswered.values().any(|open| open == name));
    if alias || ambiguous {
        return unsupported(at, "a tool output that does not name its call in call_id");
    }
    Ok(None)
}

fn responses_system(item: &Value, at: &str) -> Result<Vec<String>> {
    match item.get("content") {
        Some(Value::String(text)) => Ok(vec![text.clone()]),
        Some(Value::Array(parts)) => parts
            .iter()
            .enumerate()
            .map(|(i, part)| {
                let at = format!("{at}.content[{i}]");
                refuse_cache_control(part, &at)?;
                match get_str(part, "type") {
                    "input_text" | "output_text" | "text" => {
                        Ok(need_str(part, "text", &at)?.to_string())
                    }
                    _ => unsupported(at, format!("system content with {}", type_label(part))),
                }
            })
            .collect(),
        _ => invalid(format!("{at}.content"), "a string or an array"),
    }
}

fn responses_message(item: &Value, role: &str, at: &str) -> Result<Item> {
    let named = if role == "assistant" {
        Role::Assistant
    } else {
        Role::User
    };
    let parts = match item.get("content") {
        Some(Value::String(text)) => {
            return Ok(Item::Message {
                role: named,
                parts: vec![Part::Text(text.clone())],
            });
        }
        Some(Value::Array(parts)) => parts,
        _ => return invalid(format!("{at}.content"), "a string or an array"),
    };
    // As in the Go proxy, the part types decide the role and `role` is the fallback.
    let mut role = None;
    let mut out = Vec::with_capacity(parts.len());
    for (i, part) in parts.iter().enumerate() {
        match get_str(part, "type") {
            "input_text" => role = Some(Role::User),
            "output_text" | "refusal" => role = Some(Role::Assistant),
            "input_image" => role = role.or(Some(Role::User)),
            _ => {}
        }
        out.push(match responses_part(part, &format!("{at}.content[{i}]"))? {
            Part::Text(text) => match claude_citations(part) {
                citations if citations.is_empty() => Part::Text(text),
                citations => Part::Cited { text, citations },
            },
            other => other,
        });
    }
    Ok(Item::Message {
        role: role.unwrap_or(named),
        parts: out,
    })
}

/// The annotations that came from Claude. It rejects a citation without its `encrypted_index`, so
/// those of other providers are left out and only their text stays.
fn claude_citations(part: &Value) -> Vec<Value> {
    let annotations = part
        .get("annotations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    annotations
        .filter(|annotation| !blank(get_str(annotation, "encrypted_index")))
        .cloned()
        .collect()
}

/// A task or message from another Codex agent. As in the Go proxy, the request is refused when any
/// part of it cannot be read: Claude would otherwise work from an incomplete task.
fn responses_agent_message(item: &Value, at: &str) -> Result<Item> {
    let at = format!("{at}.content");
    let parts = match item.get("content") {
        Some(Value::String(text)) if !blank(text) => vec![readable(Part::Text(text.clone()), &at)?],
        Some(Value::Array(parts)) if !parts.is_empty() => parts
            .iter()
            .enumerate()
            .map(|(i, part)| responses_agent_part(part, &format!("{at}[{i}]")))
            .collect::<Result<_>>()?,
        Some(Value::String(_) | Value::Array(_)) => {
            return unsupported(at, "an empty agent message")
        }
        _ => return invalid(at, "a string or an array"),
    };
    Ok(Item::Message {
        role: Role::User,
        parts,
    })
}

fn responses_agent_part(part: &Value, at: &str) -> Result<Part> {
    refuse_cache_control(part, at)?;
    match get_str(part, "type") {
        "input_text" if part.get("encrypted_content").is_some() => {
            unsupported(at, "agent text that also has encrypted content")
        }
        "input_text" => readable(responses_part(part, at)?, at),
        // Despite its name, this holds plain text unless OpenAI encrypted it.
        "encrypted_content" => match need_str(part, "encrypted_content", at)? {
            text if blank(text) => unsupported(at, "an empty agent message"),
            text => readable(Part::Text(text.to_string()), at),
        },
        _ => unsupported(at, format!("agent content with {}", type_label(part))),
    }
}

/// Refuses text that only OpenAI can decrypt, also when the token is damaged.
fn readable(part: Part, at: &str) -> Result<Part> {
    if matches!(&part, Part::Text(text) if is_encrypted(text)) {
        return unsupported(at, "an encrypted agent message");
    }
    Ok(part)
}

/// Whether an agent's message is one that only OpenAI can decrypt, or what is left of one.
pub(crate) fn is_encrypted(text: &str) -> bool {
    let text = text.trim();
    text.starts_with("gAAAA") || is_fernet(text.trim_end_matches('='))
}

fn responses_part(part: &Value, at: &str) -> Result<Part> {
    refuse_cache_control(part, at)?;
    match get_str(part, "type") {
        "input_text" | "output_text" => Ok(Part::Text(need_str(part, "text", at)?.to_string())),
        // Claude has no refusal block; the text keeps the turn intact.
        "refusal" => Ok(Part::Text(need_str(part, "refusal", at)?.to_string())),
        "input_image" => {
            let url = match get_str(part, "image_url") {
                "" => get_str(part, "url"),
                url => url,
            };
            if url.is_empty() {
                return unsupported(at, "an image without a URL");
            }
            let Some(inline) = url.strip_prefix("data:") else {
                return Ok(Part::Image(Image::Url(url.to_string())));
            };
            match inline.split_once(";base64,") {
                Some((media_type, data)) if !data.is_empty() => Ok(Part::Image(Image::Base64 {
                    media_type: if media_type.is_empty() {
                        "application/octet-stream"
                    } else {
                        media_type
                    }
                    .into(),
                    data: data.to_string(),
                })),
                _ => invalid(format!("{at}.image_url"), "a base64 data URL with content"),
            }
        }
        _ => unsupported(at, format!("content with {}", type_label(part))),
    }
}

fn refuse_cache_control(value: &Value, at: &str) -> Result<()> {
    match present(value, "cache_control") {
        Some(_) => unsupported(format!("{at}.cache_control"), "a cache breakpoint"),
        None => Ok(()),
    }
}

/// `None` for a tool Claude is not told about: `apply_patch`, a tool search that OpenAI would run,
/// and a web search that may only use OpenAI's cache.
fn responses_tool(tool: &Value, at: &str) -> Result<Option<Tool>> {
    refuse_cache_control(tool, at)?;
    let parameters = || tool.get("parameters").cloned().unwrap_or_default();
    let description = present(tool, "description")
        .and_then(Value::as_str)
        .map(String::from);
    let kind = match get_str(tool, "type").trim() {
        "function" => ToolKind::Function(parameters()),
        "custom" if get_str(tool, "name").trim() == "apply_patch" => return Ok(None),
        "custom" => ToolKind::Freeform,
        TOOL_SEARCH if get_str(tool, "execution") != "client" => return Ok(None),
        TOOL_SEARCH => {
            let kind = ToolKind::ToolSearch(parameters());
            return Ok(Some(Tool {
                name: TOOL_SEARCH.into(),
                description,
                kind,
                deferred: false,
            }));
        }
        WEB_SEARCH
            if tool
                .get("external_web_access")
                .is_some_and(|access| access != &json!(true)) =>
        {
            return Ok(None);
        }
        WEB_SEARCH => {
            let kind = ToolKind::WebSearch(web_search_options(tool, at)?);
            return Ok(Some(Tool {
                name: WEB_SEARCH.into(),
                description,
                kind,
                deferred: false,
            }));
        }
        _ => return unsupported(at, format!("a tool with {}", type_label(tool))),
    };
    Ok(Some(Tool {
        name: need_name(tool, "name", at)?.to_string(),
        description,
        kind,
        deferred: false,
    }))
}

/// The options Claude's web search shares with OpenAI's. Others only tune OpenAI's and are left
/// out, as in the Go proxy, except for limits that Claude would then ignore.
fn web_search_options(tool: &Value, at: &str) -> Result<Map<String, Value>> {
    if !matches!(get_str(tool, "name").trim(), "" | WEB_SEARCH) {
        return unsupported(format!("{at}.name"), "a renamed web search");
    }
    let mut options = Map::new();
    if present(tool, "max_uses").is_some() {
        options.insert("max_uses".into(), json!(need_u64(tool, "max_uses", at)?));
    }
    if let Some(filters) = present(tool, "filters") {
        if !array(filters, "blocked_domains")?.is_empty() {
            return unsupported(
                format!("{at}.filters.blocked_domains"),
                "a list of blocked domains",
            );
        }
        if present(filters, "allowed_domains").is_some() {
            options.insert(
                "allowed_domains".into(),
                json!(array(filters, "allowed_domains")?),
            );
        }
    }
    match present(tool, "user_location") {
        None => {}
        Some(location) if location.is_object() => {
            options.insert("user_location".into(), location.clone());
        }
        Some(_) => return invalid(format!("{at}.user_location"), "an object"),
    }
    Ok(options)
}

/// Where a Responses request declares a tool. For the same name the earlier variant wins.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ToolSource {
    Tools,
    AdditionalTools,
    ToolSearch,
}

/// A tool of a Responses request under the name Claude gets.
#[derive(Debug)]
struct DeclaredTool {
    tool: Tool,
    source: ToolSource,
    /// The namespace and the name inside it.
    origin: Option<(String, String)>,
}

impl DeclaredTool {
    fn read(tool: &Value, at: &str, source: ToolSource, out: &mut Vec<Self>) -> Result<()> {
        refuse_cache_control(tool, at)?;
        let deferred = source == ToolSource::ToolSearch;
        if get_str(tool, "type").trim() != "namespace" {
            if let Some(tool) = responses_tool(tool, at)? {
                out.push(Self {
                    tool: Tool { deferred, ..tool },
                    source,
                    origin: None,
                });
            }
            return Ok(());
        }
        let namespace = need_name(tool, "name", at)?;
        for (i, child) in array(tool, "tools")?.iter().enumerate() {
            let at = format!("{at}.tools[{i}]");
            if !matches!(get_str(child, "type").trim(), "function" | "custom") {
                return unsupported(at, format!("a namespaced tool with {}", type_label(child)));
            }
            if let Some(tool) = responses_tool(child, &at)? {
                let name = qualified_name(namespace, &tool.name);
                let origin = Some((namespace.to_string(), tool.name));
                out.push(Self {
                    tool: Tool {
                        name,
                        deferred,
                        ..tool
                    },
                    source,
                    origin,
                });
            }
        }
        Ok(())
    }
}

/// The tools of a Responses request, one for each name, in the order they were declared.
#[derive(Debug)]
struct ResponsesTools(Vec<DeclaredTool>);

impl ResponsesTools {
    fn read(body: &Value) -> Result<Self> {
        let mut all = Vec::new();
        for (i, tool) in array(body, "tools")?.iter().enumerate() {
            DeclaredTool::read(tool, &format!("tools[{i}]"), ToolSource::Tools, &mut all)?;
        }
        for (i, item) in array(body, "input")?.iter().enumerate() {
            let source = match get_str(item, "type") {
                "additional_tools" => ToolSource::AdditionalTools,
                "tool_search_output" => ToolSource::ToolSearch,
                _ => continue,
            };
            for (j, tool) in array(item, "tools")?.iter().enumerate() {
                DeclaredTool::read(tool, &format!("input[{i}].tools[{j}]"), source, &mut all)?;
            }
        }
        // Within a source, a tool of its own wins over one in a namespace, then the first wins.
        let mut best: HashMap<String, (ToolSource, bool, usize)> = HashMap::new();
        for (i, declared) in all.iter().enumerate() {
            let rank = (declared.source, declared.origin.is_some(), i);
            best.entry(declared.tool.name.clone())
                .and_modify(|best| *best = rank.min(*best))
                .or_insert(rank);
        }
        let mut index = 0..;
        all.retain(|declared| Some(best[&declared.tool.name].2) == index.next());
        Ok(Self(all))
    }

    fn get(&self, name: &str) -> Option<&DeclaredTool> {
        self.0.iter().find(|declared| declared.tool.name == name)
    }

    /// A tool choice may leave the namespace out.
    fn chosen(&self, name: String) -> String {
        if self
            .get(&name)
            .is_some_and(|declared| declared.origin.is_none())
        {
            return name;
        }
        let inside = |declared: &&DeclaredTool| {
            declared
                .origin
                .as_ref()
                .is_some_and(|(_, own)| *own == name)
        };
        self.0
            .iter()
            .find(inside)
            .map_or(name.clone(), |declared| declared.tool.name.clone())
    }

    /// The names of the tools a `tool_search_output` lists, once each. Anthropic rejects a
    /// reference to a tool that the request does not declare.
    fn found_by(&self, item: &Value, at: &str) -> Result<Vec<String>> {
        let mut listed = Vec::new();
        for (i, tool) in array(item, "tools")?.iter().enumerate() {
            DeclaredTool::read(
                tool,
                &format!("{at}.tools[{i}]"),
                ToolSource::ToolSearch,
                &mut listed,
            )?;
        }
        let mut found = Vec::new();
        for DeclaredTool {
            tool: Tool { name, .. },
            ..
        } in listed
        {
            let kind = self.get(&name).map(|declared| &declared.tool.kind);
            if matches!(kind, Some(ToolKind::Function(_) | ToolKind::Freeform))
                && !found.contains(&name)
            {
                found.push(name);
            }
        }
        Ok(found)
    }
}

fn responses_tool_choice(body: &Value, tools: &ResponsesTools) -> Result<Option<ToolChoice>> {
    let Some(choice) = present(body, "tool_choice") else {
        return Ok(None);
    };
    Ok(Some(match (choice.as_str(), get_str(choice, "type")) {
        (Some("auto"), _) => ToolChoice::Auto,
        (Some("none"), _) => ToolChoice::None,
        (Some("required"), _) => ToolChoice::Required,
        (None, "function" | "custom") => {
            ToolChoice::Named(tools.chosen(responses_called_name(choice, "tool_choice")?))
        }
        _ => return unsupported("tool_choice", choice.to_string()),
    }))
}

// Normalized -> Claude request

struct ClaudeMessage {
    role: &'static str,
    content: Value,
}

/// Groups items into Claude turns: consecutive items of one role share a message, and an
/// assistant message ends with its tool calls.
#[derive(Default)]
struct ClaudeTurns {
    messages: Vec<ClaudeMessage>,
    /// Anthropic takes a system turn only right before an assistant message or at the end, so
    /// one waits here for the next assistant message.
    held_system: Vec<ClaudeMessage>,
    role: Option<Role>,
    parts: Vec<Value>,
    tool_uses: Vec<Value>,
}

impl ClaudeTurns {
    fn add(&mut self, role: Role, blocks: Vec<Value>) {
        if !blocks.is_empty() {
            self.turn(role);
            self.parts.extend(blocks);
        }
    }

    fn add_tool_use(&mut self, block: Value) {
        self.turn(Role::Assistant);
        self.tool_uses.push(block);
    }

    /// Reasoning separates tool calls, which otherwise collect at the end of the message. Of
    /// thinking blocks in a row only the last is kept.
    fn add_reasoning(&mut self, block: Value) {
        self.turn(Role::Assistant);
        self.parts.append(&mut self.tool_uses);
        if block["type"] == "thinking"
            && self
                .parts
                .last()
                .is_some_and(|last| last["type"] == "thinking")
        {
            self.parts.pop();
        }
        self.parts.push(block);
    }

    /// Another model went on here in the middle of an answer. Claude refuses thinking from both of
    /// them in one message.
    fn fell_back(&mut self) {
        if self.role == Some(Role::Assistant) {
            self.parts.retain(|block| {
                !matches!(get_str(block, "type"), "thinking" | "redacted_thinking")
            });
        }
    }

    fn turn(&mut self, role: Role) {
        if self.role != Some(role) {
            self.flush();
        }
        self.role = Some(role);
    }

    fn flush(&mut self) {
        let Some(role) = self.role.take() else { return };
        let mut blocks = std::mem::take(&mut self.parts);
        blocks.append(&mut self.tool_uses);
        let content = claude_content(blocks);
        let role = match role {
            Role::User => "user",
            Role::Assistant => {
                self.messages.append(&mut self.held_system);
                "assistant"
            }
        };
        self.messages.push(ClaudeMessage { role, content });
    }
}

/// A single text block is sent as a plain string.
fn claude_content(blocks: Vec<Value>) -> Value {
    match blocks.as_slice() {
        [only] if only["type"] == "text" && only.get("citations").is_none() => only["text"].clone(),
        _ => Value::Array(blocks),
    }
}

impl Request {
    pub fn to_claude(&self, target: ClaudeTarget<'_>) -> Result<Value> {
        let text_blocks = |texts: &[String]| -> Vec<Value> {
            texts
                .iter()
                .filter(|t| !blank(t))
                .map(|t| text_block(t))
                .collect()
        };
        let mut system = text_blocks(&self.system);
        let mut turns = ClaudeTurns::default();
        let mut started = false;
        let mut called = HashSet::new();
        let mut answered = HashSet::new();
        // A repeated output keeps the place of the first and the content of the last. A repeated
        // search result stays as it was first sent, for the prompt cache.
        let last_output: HashMap<&str, &ToolOutput> = self
            .items
            .iter()
            .filter_map(|item| match item {
                Item::ToolResult {
                    output: ToolOutput::Found(_),
                    ..
                } => None,
                Item::ToolResult {
                    call_id: Some(id),
                    output,
                    ..
                } => Some((id.as_str(), output)),
                _ => None,
            })
            .collect();

        for item in &self.items {
            started |= !matches!(item, Item::System(_));
            match item {
                Item::System(texts) => {
                    let blocks = text_blocks(texts);
                    // Hoisting a mid-conversation system item would shift every later message and
                    // lose the prompt cache, so it stays in place on models that accept it there.
                    if started && !blocks.is_empty() && accepts_mid_system(target.model) {
                        turns.flush();
                        turns.held_system.push(ClaudeMessage {
                            role: "system",
                            content: Value::Array(blocks),
                        });
                    } else {
                        system.extend(blocks);
                    }
                }
                Item::Message {
                    role: Role::Assistant,
                    parts,
                } if matches!(parts.as_slice(), [Part::Text(text)] if is_note(text)) => {
                    turns.fell_back()
                }
                Item::Message { role, parts } => turns.add(*role, claude_parts(parts)),
                Item::Reasoning { text, seal } => {
                    let block = match seal {
                        Seal::Redacted(data) if data.is_empty() => None,
                        Seal::Redacted(data) => Some(json!({"type": "redacted_thinking", "data": data})),
                        Seal::Signature(signature) => claude_signature(signature)
                            .map(|signature| json!({"type": "thinking", "thinking": text, "signature": signature})),
                    };
                    if let Some(block) = block {
                        turns.add_reasoning(block);
                    }
                }
                Item::ToolCall { id, name, input } => {
                    let id = claude_tool_id(id);
                    let input = match input {
                        ToolInput::Json(input) => input.clone(),
                        ToolInput::Freeform(text) => json!({"input": text}),
                    };
                    turns.add_tool_use(
                        json!({"type": "tool_use", "id": id, "name": name, "input": input}),
                    );
                    called.insert(id);
                }
                Item::ToolResult {
                    call_id,
                    output,
                    is_error,
                } => {
                    let mut output = output;
                    if let Some(id) = call_id {
                        if !answered.insert(id.as_str()) {
                            continue;
                        }
                        output = last_output.get(id.as_str()).copied().unwrap_or(output);
                    }
                    let blocks = match output {
                        ToolOutput::Text(text) if blank(text) => Vec::new(),
                        ToolOutput::Text(text) => vec![text_block(text)],
                        ToolOutput::Parts(parts) => claude_parts(parts),
                        ToolOutput::Found(names) => found_tools_text(names).into_iter().collect(),
                    };
                    let id = call_id
                        .as_deref()
                        .map(claude_tool_id)
                        .filter(|id| called.contains(id));
                    let Some(id) = id else {
                        // Claude rejects a result without its call; keep the output as text.
                        turns.add(Role::User, blocks);
                        continue;
                    };
                    let content = match (output, blocks.as_slice()) {
                        (ToolOutput::Text(text), _) => json!(text),
                        (ToolOutput::Found(names), _) => found_tools(names),
                        (_, []) => json!(""),
                        (_, [only]) if only["type"] == "text" => only["text"].clone(),
                        _ => Value::Array(blocks),
                    };
                    let mut result =
                        json!({"type": "tool_result", "tool_use_id": id, "content": content});
                    if *is_error {
                        result["is_error"] = json!(true);
                    }
                    turns.add(Role::User, vec![result]);
                }
                Item::WebSearch { id, query, results } => {
                    turns.add(Role::Assistant, claude_web_search(id, query, results));
                }
            }
        }
        turns.flush();

        let ClaudeTurns {
            mut messages,
            held_system,
            ..
        } = turns;
        let had_messages = !messages.is_empty();
        strip_trailing_thinking(&mut messages);
        if rejects_prefill(target.model) && messages.last().is_some_and(|m| m.role == "assistant") {
            messages.pop();
        }
        let mut messages = repair_tool_pairing(messages);
        if !messages.is_empty() {
            messages.extend(held_system);
        } else if had_messages || !system.is_empty() {
            messages.push(ClaudeMessage {
                role: "user",
                content: json!([text_block("")]),
            });
        }

        let limit = target.output_limit.filter(|limit| *limit > 0);
        let max_tokens = match self.max_output_tokens {
            Some(asked) => limit.map_or(asked, |limit| asked.min(limit)),
            None => limit.unwrap_or(if target.model.to_ascii_lowercase().contains("fable") {
                64000
            } else {
                32000
            }),
        };
        let messages: Vec<Value> = messages
            .into_iter()
            .map(|m| json!({"role": m.role, "content": m.content}))
            .collect();
        let mut out = json!({
            "model": target.model,
            "max_tokens": max_tokens,
            "messages": messages,
            "stream": target.stream,
        });
        if self.fast {
            out["speed"] = json!("fast");
        }
        if !system.is_empty() {
            out["system"] = Value::Array(system);
        }
        if !self.tools.is_empty() {
            out["tools"] = self.claude_tools().into();
        }
        match &self.tool_choice {
            Some(ToolChoice::Auto) => out["tool_choice"] = json!({"type": "auto"}),
            Some(ToolChoice::Required) if !self.tools.is_empty() => {
                out["tool_choice"] = json!({"type": "any"})
            }
            Some(ToolChoice::Named(name)) if self.tools.iter().any(|t| t.name == *name) => {
                out["tool_choice"] = json!({"type": "tool", "name": name});
            }
            _ => {}
        }
        // Claude refuses to think when the request forces a tool call.
        let forced = out
            .get("tool_choice")
            .is_some_and(|c| matches!(get_str(c, "type"), "any" | "tool"));
        if !forced {
            let (thinking, effort) = claude_thinking(&self.reasoning, target.thinking, max_tokens)?;
            if let Some(thinking) = thinking {
                out["thinking"] = thinking;
            }
            if let Some(effort) = effort {
                out["output_config"] = json!({"effort": effort});
            }
        }
        Ok(out)
    }

    fn claude_tools(&self) -> Vec<Value> {
        // Anthropic rejects a request whose tools are all deferred.
        let defer = self.tools.iter().any(|tool| !tool.deferred);
        let mut tools = Vec::with_capacity(self.tools.len() + 1);
        for tool in &self.tools {
            let mut declaration = claude_tool(tool);
            if defer && tool.deferred {
                declaration["defer_loading"] = json!(true);
            }
            tools.push(declaration);
        }
        // Anthropic changes the start of the prompt as soon as any tool is deferred. With this one,
        // which nothing refers to, it is the same before and after the first search, so the prompt
        // cache survives the search.
        if self
            .tools
            .iter()
            .any(|tool| matches!(tool.kind, ToolKind::ToolSearch(_)))
        {
            tools.push(json!({
                "name": "tool_search_placeholder",
                "description": "Never loaded.",
                "input_schema": {"type": "object", "properties": {}},
                "defer_loading": true,
            }));
        }
        tools
    }
}

/// The result of a tool search, which makes Claude load the tools it refers to.
fn found_tools(names: &[String]) -> Value {
    if names.is_empty() {
        return json!("No matching tools were found.");
    }
    names
        .iter()
        .map(|name| json!({"type": "tool_reference", "tool_name": name}))
        .collect()
}

/// Stands in for references that cannot be sent because their search is not right before them.
fn found_tools_text(names: &[String]) -> Option<Value> {
    let list = names.join(", ");
    (!names.is_empty()).then(|| {
        text_block(&format!(
            "An earlier tool search found: {list}. Search again to load any of them."
        ))
    })
}

/// The pair of blocks that stands for a search Claude ran.
fn claude_web_search(id: &str, query: &str, results: &Value) -> Vec<Value> {
    let input = if query.is_empty() {
        json!({})
    } else {
        json!({"query": query})
    };
    let content = match results {
        Value::Object(_) => results.clone(),
        Value::Array(results) => results
            .iter()
            .filter_map(claude_web_search_result)
            .collect(),
        _ => json!([]),
    };
    vec![
        json!({"type": "server_tool_use", "id": id, "name": WEB_SEARCH, "input": input}),
        json!({"type": "web_search_tool_result", "tool_use_id": id, "content": content}),
    ]
}

/// Anthropic rejects the request when a result lacks the `encrypted_content` it came with, but it
/// accepts a search without results.
fn claude_web_search_result(result: &Value) -> Option<Value> {
    if get_str(result, "type") == "web_search_tool_result_error" {
        return Some(result.clone());
    }
    if blank(get_str(result, "encrypted_content")) {
        return None;
    }
    let mut result = result.clone();
    result["type"] = json!("web_search_result");
    Some(result)
}

/// The level itself when the model has it, otherwise the nearest one, the lower on a tie.
fn supported_effort(level: &str, supported: &[String]) -> Result<String> {
    if supported
        .iter()
        .any(|s| s.trim().eq_ignore_ascii_case(level))
    {
        return Ok(level.to_string());
    }
    let rank = |level: &str| {
        EFFORTS
            .iter()
            .position(|e| e.eq_ignore_ascii_case(level.trim()))
    };
    let nearest = rank(level).and_then(|asked| {
        supported
            .iter()
            .filter_map(|s| rank(s))
            .min_by_key(|rank| (rank.abs_diff(asked), *rank))
    });
    match nearest {
        Some(rank) => Ok(EFFORTS[rank].to_string()),
        None => invalid("reasoning effort", "a level the model supports"),
    }
}

/// Claude's `thinking` object and its `output_config.effort`.
fn claude_thinking(
    config: &ReasoningConfig,
    thinking: Thinking<'_>,
    max_tokens: u64,
) -> Result<(Option<Value>, Option<String>)> {
    let (limits, known) = match thinking {
        Thinking::Unsupported => return Ok((None, None)),
        Thinking::Unknown => (ThinkingLimits::default(), false),
        Thinking::Supported(limits) => (limits, true),
    };
    let (min, max) = (limits.min_budget, limits.max_budget);
    let adaptive = !limits.levels.is_empty();
    let budget = |tokens: u64| {
        let mut tokens = if max > 0 {
            tokens.min(max).max(min)
        } else {
            tokens
        };
        // Claude wants the budget below max_tokens. When that would go under the model's minimum
        // the Go proxy leaves the conflict for Claude to report.
        if known && max_tokens > 0 && tokens >= max_tokens && max_tokens > min {
            tokens = max_tokens - 1;
        }
        json!({"type": "enabled", "budget_tokens": tokens})
    };

    let mut effort = None;
    let mut thinking = match &config.effort {
        None => None,
        Some(Effort::Off) => return Ok((Some(json!({"type": "disabled"})), None)),
        Some(Effort::Auto) if adaptive => Some(json!({"type": "adaptive"})),
        Some(Effort::Auto) if known && !limits.dynamic_allowed => Some(budget((min + max) / 2)),
        Some(Effort::Auto) => Some(json!({"type": "enabled"})),
        Some(Effort::Budget(tokens)) => Some(budget(*tokens)),
        Some(Effort::Level(level)) if adaptive => {
            let has_max = limits
                .levels
                .iter()
                .any(|l| l.trim().eq_ignore_ascii_case("max"));
            let level = match level.as_str() {
                "minimal" => "low",
                "xhigh" | "max" if has_max => "max",
                "xhigh" | "max" => "high",
                level => level,
            };
            effort = Some(supported_effort(level, limits.levels)?);
            Some(json!({"type": "adaptive"}))
        }
        Some(Effort::Level(level)) => match level.as_str() {
            "minimal" => Some(budget(512)),
            "low" => Some(budget(1024)),
            "medium" => Some(budget(8192)),
            "high" => Some(budget(24576)),
            "xhigh" => Some(budget(32768)),
            "max" => Some(budget(128_000)),
            // As in the Go proxy, the model's default applies.
            _ => None,
        },
    };
    let shown = config.summary.map(|summary| summary != Summary::Omitted);
    if thinking.is_none() && shown == Some(true) {
        // A summary needs thinking to be on.
        if adaptive {
            thinking = Some(json!({"type": "adaptive"}));
        } else if min > 0 && max_tokens > min {
            thinking = Some(json!({"type": "enabled", "budget_tokens": min}));
        }
    }
    if let (Some(thinking), Some(shown)) = (&mut thinking, shown) {
        thinking["display"] = json!(if shown { "summarized" } else { "omitted" });
    }
    Ok((thinking, effort))
}

/// Claude rejects a conversation that ends in thinking.
fn strip_trailing_thinking(messages: &mut Vec<ClaudeMessage>) {
    let Some(ClaudeMessage {
        role: "assistant",
        content,
    }) = messages.last_mut()
    else {
        return;
    };
    let Value::Array(blocks) = content else {
        return;
    };
    let is_thinking =
        |block: &Value| matches!(get_str(block, "type"), "thinking" | "redacted_thinking");
    let kept = blocks
        .iter()
        .rposition(|block| !is_thinking(block))
        .map_or(0, |last| last + 1);
    if kept == 0 {
        messages.pop();
    } else if kept < blocks.len() {
        blocks.truncate(kept);
        *content = claude_content(std::mem::take(blocks));
    }
}

/// Claude rejects blank text blocks; Codex sends one ahead of an uncaptioned image.
fn claude_parts(parts: &[Part]) -> Vec<Value> {
    let block = |part: &Part| match part {
        Part::Text(text) | Part::Cited { text, .. } if blank(text) => None,
        Part::Text(text) => Some(text_block(text)),
        Part::Cited { text, citations } => {
            Some(json!({"type": "text", "text": text, "citations": citations}))
        }
        Part::Image(Image::Url(url)) => {
            Some(json!({"type": "image", "source": {"type": "url", "url": url}}))
        }
        Part::Image(Image::Base64 { media_type, data }) => {
            Some(claude_image::block(media_type, data))
        }
        Part::Pdf(data) => Some(json!({
            "type": "document",
            "source": {"type": "base64", "media_type": PDF, "data": data},
        })),
    };
    parts.iter().filter_map(block).collect()
}

fn claude_tool(tool: &Tool) -> Value {
    let schema = match &tool.kind {
        ToolKind::Freeform => {
            json!({"type": "object", "properties": {"input": {"type": "string"}}, "required": ["input"]})
        }
        ToolKind::Function(schema) | ToolKind::ToolSearch(schema) => claude_schema(schema),
        ToolKind::WebSearch(options) => {
            let mut declaration = options.clone();
            declaration.insert("type".into(), json!("web_search_20250305"));
            declaration.insert("name".into(), json!(tool.name));
            return Value::Object(declaration);
        }
    };
    let description = tool.description.as_deref().unwrap_or_default();
    json!({"name": tool.name, "description": description, "input_schema": schema})
}

/// Claude takes no union at the root of a tool schema. As in the Go proxy, the properties of every
/// branch are offered instead, and only what each branch of an `allOf` requires stays required.
fn claude_schema(schema: &Value) -> Value {
    let mut root = schema.as_object().cloned().unwrap_or_default();
    let object = |value: Option<&Value>| {
        value
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    };
    let mut properties = object(root.get("properties"));
    for union in ["anyOf", "oneOf", "allOf"] {
        let Some(Value::Array(branches)) = root.remove(union) else {
            continue;
        };
        for branch in branches {
            let is_object = match branch.get("type") {
                None => true,
                Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind == "object"),
                Some(kind) => kind == "object",
            };
            if !is_object {
                continue;
            }
            for (name, property) in object(branch.get("properties")) {
                properties.entry(name).or_insert(property);
            }
            if union == "allOf" {
                let mut required = root
                    .get("required")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for name in branch
                    .get("required")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if !required.contains(name) {
                        required.push(name.clone());
                    }
                }
                if !required.is_empty() {
                    root.insert("required".into(), required.into());
                }
            }
        }
    }
    root.insert("type".into(), json!("object"));
    root.insert("properties".into(), properties.into());
    Value::Object(root)
}

fn claude_tool_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn accepts_mid_system(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    !matches!(
        model.rsplit('/').next().unwrap_or_default(),
        "claude-3-5-haiku-20241022"
            | "claude-3-5-haiku-latest"
            | "claude-3-7-sonnet-20250219"
            | "claude-3-7-sonnet-latest"
            | "claude-haiku-4-5"
            | "claude-haiku-4-5-20251001"
            | "claude-opus-4"
            | "claude-opus-4-20250514"
            | "claude-opus-4-1"
            | "claude-opus-4-1-20250805"
            | "claude-opus-4-5"
            | "claude-opus-4-5-20251101"
            | "claude-opus-4-6"
            | "claude-opus-4-7"
            | "claude-sonnet-4"
            | "claude-sonnet-4-20250514"
            | "claude-sonnet-4-5"
            | "claude-sonnet-4-5-20250929"
            | "claude-sonnet-4-6"
    )
}

/// Model families that reject a conversation ending in an assistant message.
fn rejects_prefill(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    ["fable", "opus-5", "sonnet-4-6"]
        .iter()
        .any(|family| model.contains(family))
}

fn tool_use_ids(message: &ClaudeMessage) -> Vec<String> {
    match &message.content {
        Value::Array(blocks) if message.role == "assistant" => blocks
            .iter()
            .filter(|b| b["type"] == "tool_use")
            .map(|b| get_str(b, "id").to_string())
            .collect(),
        _ => Vec::new(),
    }
}

/// Claude requires every tool call to be answered at the start of the very next user message.
/// Interrupted calls get a synthesized error, results are moved ahead of other content, and an
/// output that arrived turns later becomes text where it arrived.
fn repair_tool_pairing(mut messages: Vec<ClaudeMessage>) -> Vec<ClaudeMessage> {
    let late = late_results_to_text(&mut messages);
    let mut out: Vec<ClaudeMessage> = Vec::with_capacity(messages.len() + 1);
    let mut messages = messages.into_iter().peekable();
    while let Some(message) = messages.next() {
        let ids = tool_use_ids(&message);
        out.push(message);
        if ids.is_empty() {
            continue;
        }
        let blocks = match messages
            .next_if(|next| next.role == "user")
            .map(|next| next.content)
        {
            Some(Value::Array(blocks)) => blocks,
            Some(Value::String(text)) => vec![text_block(&text)],
            _ => Vec::new(),
        };
        let (results, others): (Vec<_>, Vec<_>) =
            blocks.into_iter().partition(|b| b["type"] == "tool_result");
        let mut content: Vec<Value> = ids
            .iter()
            .filter(|id| results.iter().all(|r| r["tool_use_id"] != id.as_str()))
            .map(|id| {
                let note = if late.contains(id) {
                    "The output of this tool call arrived later in the conversation and is included there as text."
                } else {
                    "Tool call was interrupted before any output was recorded."
                };
                json!({"type": "tool_result", "tool_use_id": id, "is_error": true, "content": note})
            })
            .collect();
        content.extend(results);
        content.extend(others);
        out.push(ClaudeMessage {
            role: "user",
            content: Value::Array(content),
        });
    }
    out
}

/// Rewrites every tool result whose call is not in the message right before it, and returns the
/// IDs of those calls.
fn late_results_to_text(messages: &mut [ClaudeMessage]) -> HashSet<String> {
    let mut late = HashSet::new();
    let mut previous: Vec<String> = Vec::new();
    for message in messages {
        let calls = tool_use_ids(message);
        if let (true, Value::Array(blocks)) = (message.role == "user", &mut message.content) {
            let mut kept = Vec::with_capacity(blocks.len());
            for block in blocks.drain(..) {
                let id = get_str(&block, "tool_use_id").to_string();
                if block["type"] != "tool_result" || previous.contains(&id) {
                    kept.push(block);
                    continue;
                }
                let kind = if block["is_error"] == true {
                    "Error output"
                } else {
                    "Output"
                };
                let header = format!(
                    "{kind} of tool call {id}, which arrived after the conversation moved on:"
                );
                match &block["content"] {
                    Value::Array(parts) => {
                        // Claude takes references only in the result of a search.
                        let (references, parts): (Vec<_>, Vec<_>) = parts
                            .iter()
                            .cloned()
                            .partition(|part| part["type"] == "tool_reference");
                        let found: Vec<_> = references
                            .iter()
                            .map(|r| get_str(r, "tool_name").to_string())
                            .collect();
                        kept.push(text_block(&header));
                        kept.extend(parts);
                        kept.extend(found_tools_text(&found));
                    }
                    content => match content.as_str().unwrap_or_default() {
                        text if blank(text) => kept.push(text_block(&header)),
                        text => kept.push(text_block(&format!("{header}\n{text}"))),
                    },
                }
                late.insert(id);
            }
            *blocks = kept;
        }
        previous = calls;
    }
    late
}

// Claude request -> normalized

impl Request {
    pub fn from_claude(body: &Value) -> Result<Self> {
        if !body.is_object() {
            return invalid("request", "an object");
        }

        if body
            .get("output_config")
            .and_then(|c| present(c, "format"))
            .is_some()
        {
            return unsupported("output_config.format", "structured output");
        }
        let choice = present(body, "tool_choice");
        let tier = get_str(body, "service_tier").trim().to_ascii_lowercase();
        let mut request = Request {
            system: match present(body, "system") {
                Some(system) => claude_system(system, "system")?,
                None => Vec::new(),
            },
            items: claude_items(array(body, "messages")?)?,
            tools: Vec::new(),
            tool_choice: match choice.map(|c| (c, get_str(c, "type"))) {
                None => None,
                Some((_, "auto")) => Some(ToolChoice::Auto),
                Some((_, "none")) => Some(ToolChoice::None),
                Some((_, "any")) => Some(ToolChoice::Required),
                Some((c, "tool")) => Some(ToolChoice::Named(
                    need_name(c, "name", "tool_choice")?.to_string(),
                )),
                Some(_) => return invalid("tool_choice.type", "auto, none, any or tool"),
            },
            max_output_tokens: match present(body, "max_tokens") {
                Some(_) => Some(need_u64(body, "max_tokens", "request")?),
                None => None,
            },
            parallel_tool_calls: !choice.is_some_and(|c| c["disable_parallel_tool_use"] == true),
            fast: get_str(body, "speed") == "fast" || matches!(tier.as_str(), "fast" | "priority"),
            reasoning: claude_reasoning_config(body)?,
        };
        for (at, tool) in current_claude_tools(body)? {
            request.tools.push(claude_tool_declaration(tool, &at)?);
        }
        Ok(request)
    }
}

/// The tools a Claude conversation has at its end, each with its place in the request: the declared
/// ones, and what system messages added or removed since. Codex takes one list for the whole
/// conversation. A tool keeps its place in it, so that later turns still find their prompt cached.
fn current_claude_tools(body: &Value) -> Result<Vec<(String, &Value)>> {
    struct Known<'a> {
        at: String,
        tool: &'a Value,
        removed: bool,
    }
    let declared = array(body, "tools")?.iter().enumerate();
    let mut known: Vec<Known> = declared
        .map(|(i, tool)| Known {
            at: format!("tools[{i}]"),
            tool,
            removed: false,
        })
        .collect();
    for (i, message) in array(body, "messages")?.iter().enumerate() {
        let Some(blocks) = message["content"].as_array() else {
            continue;
        };
        if message["role"] != "system" {
            continue;
        }
        for (j, block) in blocks.iter().enumerate().filter(|(_, b)| changes_tools(b)) {
            let at = format!("messages[{i}].content[{j}].tool");
            let change = &block["tool"];
            let removed = block["type"] == "tool_removal";
            let (at, tool, defined) = match get_str(change, "type") {
                "tool_definition" => (format!("{at}.definition"), &change["definition"], true),
                "tool_reference" => (at, change, false),
                _ => return unsupported(at, format!("a tool with {}", type_label(change))),
            };
            let name = need_name(tool, "name", &at)?;
            match known.iter_mut().find(|k| get_str(k.tool, "name") == name) {
                Some(entry) => {
                    entry.removed = removed;
                    if defined {
                        (entry.at, entry.tool) = (at, tool);
                    }
                }
                None if defined => known.push(Known { at, tool, removed }),
                None if removed => {}
                None => return unsupported(at, "a tool without a definition"),
            }
        }
    }
    let current = known.into_iter().filter(|k| !k.removed);
    Ok(current.map(|k| (k.at, k.tool)).collect())
}

fn changes_tools(block: &Value) -> bool {
    matches!(get_str(block, "type"), "tool_addition" | "tool_removal")
}

/// Claude's search for tools answers with references. Codex is told the names.
pub(crate) fn found_tool_text(reference: &Value) -> String {
    let known = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let name = get_str(reference, "tool_name");
    if (1..=128).contains(&name.len()) && name.chars().all(known) {
        format!("[Referenced tool: {name}]")
    } else {
        "[Referenced tool]".into()
    }
}

/// Like the Go proxy, reads `output_config.effort` only next to adaptive thinking.
fn claude_reasoning_config(body: &Value) -> Result<ReasoningConfig> {
    let Some(thinking) = present(body, "thinking") else {
        return Ok(ReasoningConfig::default());
    };
    let effort = match get_str(thinking, "type") {
        "disabled" => Some(Effort::Off),
        "enabled" => match present(thinking, "budget_tokens") {
            None => None,
            Some(_) => match need_u64(thinking, "budget_tokens", "thinking")? {
                0 => Some(Effort::Off),
                tokens => Some(Effort::Budget(tokens)),
            },
        },
        "adaptive" | "auto" => {
            let effort = body
                .get("output_config")
                .map_or("", |config| get_str(config, "effort"));
            match effort.trim().to_ascii_lowercase().as_str() {
                "" => Some(Effort::Auto),
                "none" => Some(Effort::Off),
                level => Some(Effort::Level(level.to_string())),
            }
        }
        _ => return invalid("thinking.type", "adaptive, enabled or disabled"),
    };
    let summary = match get_str(thinking, "display")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        _ if effort == Some(Effort::Off) => None,
        "summarized" => Some(Summary::Auto),
        "omitted" => Some(Summary::Omitted),
        _ => None,
    };
    Ok(ReasoningConfig { effort, summary })
}

/// System text without Claude Code's per-request billing block.
fn claude_system(content: &Value, at: &str) -> Result<Vec<String>> {
    let mut texts = Vec::new();
    match content {
        Value::String(text) => texts.push(text.clone()),
        Value::Array(blocks) => {
            for (i, block) in blocks.iter().enumerate() {
                let at = format!("{at}[{i}]");
                if get_str(block, "type") != "text" {
                    return unsupported(at, format!("system content with {}", type_label(block)));
                }
                texts.push(need_str(block, "text", &at)?.to_string());
            }
        }
        _ => return invalid(at, "a string or an array"),
    }
    texts.retain(|t| !t.is_empty() && !t.trim_start().starts_with("x-anthropic-billing-header:"));
    Ok(texts)
}

fn claude_items(messages: &[Value]) -> Result<Vec<Item>> {
    let mut items = Vec::new();
    let mut pending_calls: Vec<String> = Vec::new();
    // A system turn between a tool call and its result waits until the results are out.
    let mut held_system: Vec<Item> = Vec::new();
    for (i, message) in messages.iter().enumerate() {
        let at = format!("messages[{i}]");
        let Some(content) = message.get("content") else {
            return invalid(format!("{at}.content"), "a string or an array");
        };
        let role = match get_str(message, "role") {
            "user" => Role::User,
            "assistant" => Role::Assistant,
            "system" => {
                let at = format!("{at}.content");
                let texts = match content {
                    // `current_claude_tools` reads the changes of the tools.
                    Value::Array(blocks) if blocks.iter().any(changes_tools) => {
                        let rest = blocks.iter().filter(|b| !changes_tools(b)).cloned();
                        claude_system(&rest.collect(), &at)?
                    }
                    _ => claude_system(content, &at)?,
                };
                if texts.iter().any(|t| !blank(t)) {
                    let target = if pending_calls.is_empty() {
                        &mut items
                    } else {
                        &mut held_system
                    };
                    target.push(Item::System(texts));
                }
                continue;
            }
            _ => return invalid(format!("{at}.role"), "user, assistant or system"),
        };
        let calls = std::mem::take(&mut pending_calls);
        match content {
            Value::String(text) => items.push(Item::Message {
                role,
                parts: vec![Part::Text(text.clone())],
            }),
            Value::Array(blocks) => {
                let mut parts = Vec::new();
                for (j, block) in align_tool_results(blocks, &calls).into_iter().enumerate() {
                    let at = format!("{at}.content[{j}]");
                    match get_str(block, "type") {
                        "tool_use" if role == Role::Assistant => {
                            flush_parts(&mut items, role, &mut parts);
                            let input = match block.get("input") {
                                Some(input) if input.is_object() => ToolInput::Json(input.clone()),
                                _ => return invalid(format!("{at}.input"), "an object"),
                            };
                            let id = need_name(block, "id", &at)?.to_string();
                            pending_calls.push(id.clone());
                            items.push(Item::ToolCall {
                                id,
                                name: need_name(block, "name", &at)?.into(),
                                input,
                            });
                        }
                        "thinking" | "redacted_thinking" if role == Role::Assistant => {
                            flush_parts(&mut items, role, &mut parts);
                            let seal = match get_str(block, "type") {
                                "thinking" => {
                                    Seal::Signature(get_str(block, "signature").to_string())
                                }
                                _ => Seal::Redacted(get_str(block, "data").to_string()),
                            };
                            items.push(Item::Reasoning {
                                text: get_str(block, "thinking").to_string(),
                                seal,
                            });
                        }
                        "tool_result" if role == Role::User => {
                            flush_parts(&mut items, role, &mut parts);
                            items.push(claude_tool_result(block, &at)?);
                        }
                        _ => {
                            items.append(&mut held_system);
                            parts.push(claude_part(block, &at)?);
                        }
                    }
                }
                flush_parts(&mut items, role, &mut parts);
            }
            _ => return invalid(format!("{at}.content"), "a string or an array"),
        }
        items.append(&mut held_system);
    }
    items.append(&mut held_system);
    Ok(items)
}

fn flush_parts(items: &mut Vec<Item>, role: Role, parts: &mut Vec<Part>) {
    if !parts.is_empty() {
        items.push(Item::Message {
            role,
            parts: std::mem::take(parts),
        });
    }
}

fn claude_part(block: &Value, at: &str) -> Result<Part> {
    match get_str(block, "type") {
        "text" => Ok(Part::Text(need_str(block, "text", at)?.to_string())),
        "image" => {
            let source = &block["source"];
            let at = format!("{at}.source");
            match get_str(source, "type") {
                "base64" => Ok(Part::Image(Image::Base64 {
                    media_type: need_name(source, "media_type", &at)?.to_string(),
                    data: need_name(source, "data", &at)?.to_string(),
                })),
                "url" => Ok(Part::Image(Image::Url(
                    need_name(source, "url", &at)?.to_string(),
                ))),
                _ => unsupported(at, format!("an image source with {}", type_label(source))),
            }
        }
        "document" => {
            let source = &block["source"];
            let at = format!("{at}.source");
            let media_type = get_str(source, "media_type").trim();
            match get_str(source, "type") {
                "base64" if media_type.eq_ignore_ascii_case(PDF) => {
                    Ok(Part::Pdf(need_name(source, "data", &at)?.to_string()))
                }
                "text" => Ok(Part::Text(need_str(source, "data", &at)?.to_string())),
                _ => unsupported(at, format!("a document source with {}", type_label(source))),
            }
        }
        _ => unsupported(at, format!("content with {}", type_label(block))),
    }
}

fn claude_tool_result(block: &Value, at: &str) -> Result<Item> {
    let output = match present(block, "content") {
        None => ToolOutput::Text(String::new()),
        Some(Value::String(text)) => ToolOutput::Text(text.clone()),
        Some(Value::Array(parts)) => ToolOutput::Parts(
            parts
                .iter()
                .enumerate()
                .map(|(i, part)| match get_str(part, "type") {
                    "tool_reference" => Ok(Part::Text(found_tool_text(part))),
                    _ => claude_part(part, &format!("{at}.content[{i}]")),
                })
                .collect::<Result<_>>()?,
        ),
        Some(_) => return invalid(format!("{at}.content"), "a string or an array"),
    };
    Ok(Item::ToolResult {
        call_id: Some(need_name(block, "tool_use_id", at)?.to_string()),
        output,
        is_error: block["is_error"] == true,
    })
}

/// Puts the results in the order of their calls when they match one to one.
fn align_tool_results<'a>(blocks: &'a [Value], calls: &[String]) -> Vec<&'a Value> {
    let mut ordered: Vec<&Value> = blocks.iter().collect();
    let slots: Vec<usize> = (0..blocks.len())
        .filter(|i| blocks[*i]["type"] == "tool_result")
        .collect();
    if slots.len() != calls.len() {
        return ordered;
    }
    let mut free = slots.clone();
    let mut matched = Vec::with_capacity(calls.len());
    for call in calls {
        let Some(k) = free
            .iter()
            .position(|i| blocks[*i]["tool_use_id"] == call.as_str())
        else {
            return ordered;
        };
        matched.push(free.remove(k));
    }
    for (slot, source) in slots.into_iter().zip(matched) {
        ordered[slot] = &blocks[source];
    }
    ordered
}

fn claude_tool_declaration(tool: &Value, at: &str) -> Result<Tool> {
    const KNOWN: [&str; 8] = [
        "type",
        "name",
        "description",
        "input_schema",
        "strict",
        "cache_control",
        "defer_loading",
        "eager_input_streaming",
    ];
    if !matches!(get_str(tool, "type"), "" | "custom" | "function") {
        return unsupported(at, format!("a tool with {}", type_label(tool)));
    }
    if let Some(key) = tool
        .as_object()
        .and_then(|t| t.keys().find(|k| !KNOWN.contains(&k.as_str())))
    {
        return unsupported(format!("{at}.{key}"), "this tool field");
    }
    Ok(Tool {
        name: need_name(tool, "name", at)?.to_string(),
        description: present(tool, "description")
            .and_then(Value::as_str)
            .map(String::from),
        kind: ToolKind::Function(tool.get("input_schema").cloned().unwrap_or_default()),
        deferred: false,
    })
}

// Normalized -> Responses request

impl Request {
    pub fn to_responses(&self, target: CodexTarget<'_>) -> Result<Value> {
        let names = short_names(self.tools.iter().map(|t| t.name.as_str()));
        let short = |name: &str| names.get(name).cloned().unwrap_or_else(|| short_name(name));
        let mut input = Vec::with_capacity(self.items.len() + 1);
        let system: Vec<Value> = self
            .system
            .iter()
            .filter(|t| !t.is_empty())
            .map(|t| json!({"type": "input_text", "text": t}))
            .collect();
        if !system.is_empty() {
            input.push(json!({"type": "message", "role": "developer", "content": system}));
        }
        let mut left_out = false;
        for item in &self.items {
            // The assistant text around reasoning that is left out stays one message.
            let rejoin = std::mem::take(&mut left_out);
            let entry = match item {
                Item::System(texts) => {
                    let text = format!(
                        "<system-reminder>\n{}\n</system-reminder>",
                        texts.join("\n")
                    );
                    json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]})
                }
                Item::Message { role, parts } => {
                    let (role, text_type) = match role {
                        Role::User => ("user", "input_text"),
                        Role::Assistant => ("assistant", "output_text"),
                    };
                    let mut parts = responses_parts(parts, text_type)?;
                    if let Some(last) = input
                        .last_mut()
                        .filter(|last| rejoin && role == "assistant" && last["role"] == role)
                    {
                        if let Some(content) = last["content"].as_array_mut() {
                            content.append(&mut parts);
                            continue;
                        }
                    }
                    json!({"type": "message", "role": role, "content": parts})
                }
                Item::Reasoning { seal, .. } => {
                    let signature = match seal {
                        Seal::Signature(signature) => codex_signature(signature),
                        Seal::Redacted(_) => None,
                    };
                    let Some(signature) = signature else {
                        left_out = true;
                        continue;
                    };
                    json!({"type": "reasoning", "summary": [], "content": null, "encrypted_content": signature})
                }
                Item::ToolCall {
                    id,
                    name,
                    input: ToolInput::Json(arguments),
                } => json!({
                    "type": "function_call",
                    "call_id": responses_call_id(id)?,
                    "name": short(name),
                    "arguments": arguments.to_string(),
                }),
                Item::ToolCall { name, .. } => {
                    return unsupported(
                        format!("tool call {name}"),
                        "a freeform tool call to Codex",
                    );
                }
                // Responses has no error flag on an output; like the Go proxy, is_error is lost.
                Item::ToolResult {
                    call_id, output, ..
                } => {
                    let Some(id) = call_id else {
                        return unsupported("tool result", "a tool output without a call");
                    };
                    let output = match output {
                        ToolOutput::Text(text) => json!(text),
                        ToolOutput::Parts(parts) if parts.is_empty() => json!(""),
                        ToolOutput::Parts(parts) => responses_parts(parts, "input_text")?.into(),
                        ToolOutput::Found(_) => {
                            return unsupported("tool result", "a tool search result to Codex")
                        }
                    };
                    json!({"type": "function_call_output", "call_id": responses_call_id(id)?, "output": output})
                }
                Item::WebSearch { id, .. } => return unsupported(id, "a web search to Codex"),
            };
            input.push(entry);
        }

        let mut out = json!({
            "model": target.model,
            "instructions": "",
            "input": input,
            "parallel_tool_calls": self.parallel_tool_calls,
            "stream": true,
            "store": false,
            "include": ["reasoning.encrypted_content"],
        });
        if let Some(reasoning) = codex_reasoning(&self.reasoning, target.thinking)? {
            out["reasoning"] = reasoning;
        }
        if self.fast {
            out["service_tier"] = json!("priority");
        }
        if !self.tools.is_empty() {
            let mut tools = Vec::with_capacity(self.tools.len());
            for tool in &self.tools {
                let ToolKind::Function(schema) = &tool.kind else {
                    return unsupported(
                        format!("tool {}", tool.name),
                        "a tool that is not a function for Codex",
                    );
                };
                let mut entry = json!({"type": "function", "name": short(&tool.name)});
                if let Some(description) = &tool.description {
                    entry["description"] = json!(description);
                }
                entry["parameters"] = responses_parameters(schema);
                entry["strict"] = json!(false);
                tools.push(entry);
            }
            out["tools"] = tools.into();
            out["tool_choice"] = match &self.tool_choice {
                None | Some(ToolChoice::Auto) => json!("auto"),
                Some(ToolChoice::None) => json!("none"),
                Some(ToolChoice::Required) => json!("required"),
                Some(ToolChoice::Named(name)) => json!({"type": "function", "name": short(name)}),
            };
        }
        Ok(out)
    }
}

/// Codex's `reasoning` object.
fn codex_reasoning(config: &ReasoningConfig, thinking: Thinking<'_>) -> Result<Option<Value>> {
    let level = match &config.effort {
        None => "medium",
        Some(Effort::Off) => "none",
        Some(Effort::Auto) => "xhigh",
        Some(Effort::Level(level)) => level.as_str(),
        Some(Effort::Budget(tokens)) => match *tokens {
            ..=512 => "minimal",
            513..=1024 => "low",
            1025..=8192 => "medium",
            8193..=24576 => "high",
            _ => "xhigh",
        },
    };
    let level = match thinking {
        Thinking::Unsupported => return Ok(None),
        Thinking::Supported(ThinkingLimits {
            levels: levels @ [lowest, ..],
            zero_allowed,
            ..
        }) => {
            let can_stop =
                zero_allowed || levels.iter().any(|l| l.trim().eq_ignore_ascii_case("none"));
            match level {
                "none" if can_stop => level.to_string(),
                "none" => lowest.clone(),
                level => supported_effort(level, levels)?,
            }
        }
        _ => level.to_string(),
    };
    let mut reasoning = json!({"effort": level});
    match config.summary {
        // Codex omits summaries unless asked.
        None | Some(Summary::Omitted) => {}
        Some(Summary::Auto) => reasoning["summary"] = json!("auto"),
        Some(Summary::Concise) => reasoning["summary"] = json!("concise"),
        Some(Summary::Detailed) => reasoning["summary"] = json!("detailed"),
    }
    Ok(Some(reasoning))
}

fn responses_parts(parts: &[Part], text_type: &str) -> Result<Vec<Value>> {
    parts
        .iter()
        .map(|part| match part {
            Part::Text(text) => Ok(json!({"type": text_type, "text": text})),
            Part::Cited { .. } => unsupported("text", "a Claude citation for Codex"),
            Part::Image(Image::Base64 { media_type, data }) => {
                Ok(json!({"type": "input_image", "image_url": format!("data:{media_type};base64,{data}")}))
            }
            Part::Pdf(data) => Ok(json!({
                "type": "input_file",
                "filename": "document.pdf",
                "file_data": format!("data:{PDF};base64,{data}"),
            })),
            // The Go proxy drops these, so there is no behavior to match.
            Part::Image(Image::Url(_)) => unsupported("image", "an image URL for Codex"),
        })
        .collect()
}

/// The Go proxy replaces a longer ID with a SHA-256 based one.
fn responses_call_id(id: &str) -> Result<&str> {
    if id.len() > MAX_RESPONSES_NAME {
        return unsupported(format!("tool call {id}"), "a call ID over 64 bytes");
    }
    Ok(id)
}

fn truncated(text: &str, limit: usize) -> &str {
    let mut end = limit.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// `mcp__server__tool` keeps its last segment; any other long name is cut.
fn short_name(name: &str) -> String {
    if name.len() > MAX_RESPONSES_NAME && name.starts_with("mcp__") {
        if let Some(last) = name.rfind("__") {
            return truncated(&format!("mcp__{}", &name[last + 2..]), MAX_RESPONSES_NAME)
                .to_string();
        }
    }
    truncated(name, MAX_RESPONSES_NAME).to_string()
}

/// Original tool name -> unique name within the Responses limit.
fn short_names<'a>(names: impl Iterator<Item = &'a str>) -> HashMap<String, String> {
    let mut used = HashSet::new();
    let mut map = HashMap::new();
    for name in names {
        let base = short_name(name);
        let mut candidate = base.clone();
        let mut n = 0;
        while !used.insert(candidate.clone()) {
            n += 1;
            let suffix = format!("_{n}");
            candidate = format!(
                "{}{suffix}",
                truncated(&base, MAX_RESPONSES_NAME - suffix.len())
            );
        }
        map.insert(name.to_string(), candidate);
    }
    map
}

fn responses_parameters(schema: &Value) -> Value {
    let mut schema = schema.clone();
    strip_schema_dialect(&mut schema);
    let Value::Object(root) = &mut schema else {
        return json!({"type": "object", "properties": {}});
    };
    let is_object = match root.get("type") {
        None | Some(Value::Null) => None,
        Some(Value::String(kind)) if kind.is_empty() => None,
        Some(Value::String(kind)) => Some(kind == "object"),
        Some(Value::Array(kinds)) => Some(kinds.iter().any(|kind| kind == "object")),
        Some(_) => Some(false),
    };
    if is_object.is_none() {
        root.insert("type".into(), json!("object"));
    }
    if is_object.unwrap_or(true) && root.get("properties").is_none_or(Value::is_null) {
        root.insert("properties".into(), json!({}));
    }
    schema
}

/// Removes `$schema`, `$id`, and patterns with `\p{..}` escapes, which the upstream validator
/// rejects. Only schema positions are visited, so a property named `$id` survives.
fn strip_schema_dialect(schema: &mut Value) {
    const MAPS: [&str; 6] = [
        "properties",
        "$defs",
        "definitions",
        "patternProperties",
        "dependentSchemas",
        "dependencies",
    ];
    const NESTED: [&str; 16] = [
        "items",
        "prefixItems",
        "contains",
        "additionalProperties",
        "propertyNames",
        "unevaluatedProperties",
        "unevaluatedItems",
        "additionalItems",
        "contentSchema",
        "anyOf",
        "oneOf",
        "allOf",
        "not",
        "if",
        "then",
        "else",
    ];
    match schema {
        Value::Array(items) => items.iter_mut().for_each(strip_schema_dialect),
        Value::Object(map) => {
            map.retain(|key, value| match key.as_str() {
                "$schema" | "$id" => false,
                "pattern" => !value.as_str().is_some_and(has_unicode_property),
                _ => true,
            });
            for (key, value) in map.iter_mut() {
                if MAPS.contains(&key.as_str()) {
                    if let Value::Object(children) = value {
                        if key == "patternProperties" {
                            children.retain(|pattern, _| !has_unicode_property(pattern));
                        }
                        children.values_mut().for_each(strip_schema_dialect);
                    }
                } else if NESTED.contains(&key.as_str()) {
                    strip_schema_dialect(value);
                }
            }
        }
        _ => {}
    }
}

fn has_unicode_property(pattern: &str) -> bool {
    let bytes = pattern.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        if matches!(bytes.get(i + 1), Some(b'p' | b'P')) && bytes.get(i + 2) == Some(&b'{') {
            return true;
        }
        i += 2;
    }
    false
}

// Reasoning signatures. These checks tell the issuers apart by structure; only the issuer can
// tell whether a signature is genuine.

/// The signature in the form Claude takes, or `None` when Claude did not issue it.
fn claude_signature(signature: &str) -> Option<String> {
    const NAMES: [&str; 8] = [
        "claude",
        "anthropic",
        "cais",
        "claude-cais",
        "claude_cais",
        "ccmax",
        "claude-code-max",
        "claude_code_max",
    ];
    let signature = without_issuer(signature, &NAMES)?;
    let payload = decode_base64(signature, false)?;
    let valid = match payload.first()? {
        0x12 => is_claude_payload(&payload)?,
        0x08 => is_claude_cais_payload(&payload)?,
        // The first form, encoded twice.
        b'E' => {
            let inner = String::from_utf8(payload).ok()?;
            return is_claude_payload(&decode_base64(&inner, false)?)?.then_some(inner);
        }
        _ => false,
    };
    valid.then(|| signature.to_string())
}

/// The `encrypted_content` Codex takes, or `None` when Codex did not issue it.
fn codex_signature(signature: &str) -> Option<String> {
    let signature = without_issuer(signature, &["openai", "gpt", "codex"])?;
    is_codex_reasoning(signature).then(|| signature.to_string())
}

/// Whether an `encrypted_content` has the form Codex gives its reasoning.
pub(crate) fn is_codex_reasoning(encrypted: &str) -> bool {
    encrypted.starts_with("gAAAA") && is_fernet(encrypted)
}

/// Whether this is a Fernet token: version, 8-byte time, 16-byte IV, AES blocks, 32-byte MAC.
fn is_fernet(token: &str) -> bool {
    decode_base64(token, true).is_some_and(|payload| {
        let blocks = payload.len().saturating_sub(1 + 8 + 16 + 32);
        payload.first() == Some(&0x80) && blocks > 0 && blocks % 16 == 0
    })
}

/// Removes the `issuer#` prefix the Go proxy may have put in front.
fn without_issuer<'a>(signature: &'a str, names: &[&str]) -> Option<&'a str> {
    match signature.trim().split_once('#') {
        None => Some(signature.trim()),
        Some((issuer, rest)) => names
            .contains(&issuer.trim().to_ascii_lowercase().as_str())
            .then(|| rest.trim()),
    }
}

/// Padding is optional in the URL-safe alphabet and required in the standard one.
fn decode_base64(text: &str, url_safe: bool) -> Option<Vec<u8>> {
    let digits = text.trim_end_matches('=');
    let padding = text.len() - digits.len();
    let padded = padding <= 2 && text.len().is_multiple_of(4);
    let bare = url_safe && padding == 0 && digits.len() % 4 != 1;
    if !padded && !bare {
        return None;
    }
    let (digit_62, digit_63) = if url_safe { (b'-', b'_') } else { (b'+', b'/') };
    let mut out = Vec::with_capacity(digits.len() * 3 / 4);
    let (mut bits, mut count) = (0u32, 0);
    for byte in digits.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            _ if byte == digit_62 => 62,
            _ if byte == digit_63 => 63,
            _ => return None,
        };
        bits = bits << 6 | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    Some(out)
}

fn is_claude_payload(payload: &[u8]) -> Option<bool> {
    if payload.first() != Some(&0x12) {
        return Some(false);
    }
    let container = ProtoFields::read(payload, &[], &[2])?.bytes(2)?;
    let channel = ProtoFields::read(container, &[], &[1])?.bytes(1)?;
    let channel = ProtoFields::read(channel, &[1, 2, 7], &[6])?;
    let model_is_text = channel
        .bytes(6)
        .is_none_or(|model| std::str::from_utf8(model).is_ok());
    Some(channel.varint(1).is_some() && model_is_text)
}

/// The envelope of newer Claude models. From version 4 on, the signature moved to the container
/// and the model name is gone.
fn is_claude_cais_payload(payload: &[u8]) -> Option<bool> {
    let envelope = ProtoFields::read(payload, &[1, 3], &[2])?;
    let container = ProtoFields::read(envelope.bytes(2)?, &[], &[1, 5])?;
    let channel = ProtoFields::read(container.bytes(1)?, &[1, 3, 7], &[5, 6, 8, 11])?;
    let moved = envelope.varint(1)? >= 4;

    let signature = channel.bytes(5).or(container.bytes(5).filter(|_| moved));
    let model = channel
        .bytes(6)
        .map(|model| std::str::from_utf8(model).is_ok_and(|m| m.starts_with("claude-")));
    let kind = channel.bytes(8);
    let kind_fits = if moved {
        matches!(kind, Some(b"thinking" | b"narration"))
    } else {
        kind.is_none_or(|kind| std::str::from_utf8(kind).is_ok())
    };
    Some(
        channel.varint(1).is_some()
            && signature.is_some_and(|signature| !signature.is_empty())
            && model.unwrap_or(moved)
            && kind_fits
            && channel.bytes(11).is_none_or(is_uuid),
    )
}

fn is_uuid(text: &[u8]) -> bool {
    text.len() == 36
        && text.iter().enumerate().all(|(i, byte)| match i {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

/// The last value of each field of a protobuf message.
struct ProtoFields<'a> {
    varints: HashMap<u64, u64>,
    bytes: HashMap<u64, &'a [u8]>,
}

impl<'a> ProtoFields<'a> {
    /// `None` when the message is malformed or a listed field has another type.
    fn read(mut message: &'a [u8], varints: &[u64], bytes: &[u64]) -> Option<Self> {
        let mut fields = Self {
            varints: HashMap::new(),
            bytes: HashMap::new(),
        };
        while !message.is_empty() {
            let tag = take_varint(&mut message)?;
            let field = tag >> 3;
            if !(1..1 << 29).contains(&field) {
                return None;
            }
            let wire_type = tag & 7;
            if varints.contains(&field) && wire_type != 0
                || bytes.contains(&field) && wire_type != 2
            {
                return None;
            }
            match wire_type {
                0 => {
                    fields.varints.insert(field, take_varint(&mut message)?);
                }
                1 => {
                    take_bytes(&mut message, 8)?;
                }
                2 => {
                    let len = take_varint(&mut message)?;
                    fields.bytes.insert(field, take_bytes(&mut message, len)?);
                }
                5 => {
                    take_bytes(&mut message, 4)?;
                }
                _ => return None,
            }
        }
        Some(fields)
    }

    fn varint(&self, field: u64) -> Option<u64> {
        self.varints.get(&field).copied()
    }

    fn bytes(&self, field: u64) -> Option<&'a [u8]> {
        self.bytes.get(&field).copied()
    }
}

fn take_bytes<'a>(message: &mut &'a [u8], len: u64) -> Option<&'a [u8]> {
    let (taken, rest) = message.split_at_checked(usize::try_from(len).ok()?)?;
    *message = rest;
    Some(taken)
}

fn take_varint(message: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let byte = take_bytes(message, 1)?[0];
        if shift == 63 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}

// Normalized stream

/// Token counts in Claude's terms: `input` leaves out cache reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    StopSequence,
    /// `refusal`, `pause_turn`, `model_context_window_exceeded`, or a reason added since.
    Other(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct StreamError {
    pub kind: String,
    pub code: Option<String>,
    pub message: String,
    /// Any other fields of the error object, such as `resets_at`.
    pub extra: Map<String, Value>,
}

/// One step of a response. `block` numbers a content block in the order it was opened.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Started {
        id: String,
        model: String,
    },
    TextStarted {
        block: u64,
    },
    TextDelta {
        block: u64,
        text: String,
    },
    /// `seal` may still be an empty signature here.
    ReasoningStarted {
        block: u64,
        seal: Seal,
    },
    ReasoningDelta {
        block: u64,
        text: String,
    },
    /// Replaces the signature the block started with.
    ReasoningSignature {
        block: u64,
        signature: String,
    },
    ToolCallStarted {
        block: u64,
        id: String,
        name: String,
    },
    /// A piece of the call's JSON input.
    ToolInputDelta {
        block: u64,
        json: String,
    },
    /// A source for the text of a block.
    Citation {
        block: u64,
        citation: Value,
    },
    /// A web search the provider runs. Its input follows as `ToolInputDelta`s.
    WebSearchStarted {
        block: u64,
        id: String,
    },
    /// What the search with this ID returned. It arrives in a block of its own, whose
    /// `BlockStopped` follows.
    WebSearchResults {
        id: String,
        results: Value,
    },
    BlockStopped {
        block: u64,
    },
    /// Claude's own fallback: `from` declined, and `to` writes what follows.
    FellBack {
        from: String,
        to: String,
        category: Option<String>,
    },
    Finished {
        stop: StopReason,
        stop_sequence: Option<String>,
        usage: Option<Usage>,
    },
    Failed(StreamError),
}

fn stream_error(detail: &Value, outer: &Value) -> StreamError {
    let first = |inner: &str, outer_key: &str| {
        [
            get_str(detail, inner).trim(),
            get_str(outer, outer_key).trim(),
        ]
        .into_iter()
        .find(|s| !s.is_empty())
        .map(String::from)
    };
    let kind = first("type", "error_type").unwrap_or_else(|| "api_error".into());
    let code = first("code", "code");
    let message = first("message", "message")
        .or_else(|| code.clone())
        .unwrap_or_else(|| kind.clone());
    let mut extra = detail.as_object().cloned().unwrap_or_default();
    extra.retain(|key, _| !matches!(key.as_str(), "type" | "code" | "message"));
    StreamError {
        kind,
        code,
        message,
        extra,
    }
}

/// Reads the JSON payloads of a Claude Messages stream.
#[derive(Debug, Default)]
pub struct ClaudeReader {
    started: bool,
    finished: bool,
    open: Option<u64>,
    usage: Option<Usage>,
    stop: Option<StopReason>,
    stop_sequence: Option<String>,
}

impl ClaudeReader {
    pub fn read(&mut self, event: &Value) -> Result<Vec<Event>> {
        let kind = need_str(event, "type", "event")?;
        if self.finished {
            return invalid(kind, "no event after the end of the stream");
        }
        if !self.started && !matches!(kind, "message_start" | "ping" | "error") {
            return invalid(kind, "message_start first");
        }
        match kind {
            "ping" => Ok(Vec::new()),
            "error" => {
                self.finished = true;
                Ok(vec![Event::Failed(stream_error(&event["error"], event))])
            }
            "message_start" => {
                if std::mem::replace(&mut self.started, true) {
                    return invalid(kind, "a single message_start");
                }
                let message = &event["message"];
                self.merge_usage(message);
                Ok(vec![Event::Started {
                    id: need_str(message, "id", "message")?.to_string(),
                    model: get_str(message, "model").to_string(),
                }])
            }
            "content_block_start" => {
                let block = need_u64(event, "index", kind)?;
                if self.open.is_some() {
                    return invalid(kind, "the previous block to be stopped");
                }
                let content = &event["content_block"];
                let events = match get_str(content, "type") {
                    "text" => {
                        let mut events = vec![Event::TextStarted { block }];
                        if !get_str(content, "text").is_empty() {
                            events.push(Event::TextDelta {
                                block,
                                text: get_str(content, "text").into(),
                            });
                        }
                        events
                    }
                    "thinking" => {
                        let seal = Seal::Signature(get_str(content, "signature").to_string());
                        let mut events = vec![Event::ReasoningStarted { block, seal }];
                        if !get_str(content, "thinking").is_empty() {
                            events.push(Event::ReasoningDelta {
                                block,
                                text: get_str(content, "thinking").into(),
                            });
                        }
                        events
                    }
                    "redacted_thinking" => {
                        let seal = Seal::Redacted(get_str(content, "data").to_string());
                        vec![Event::ReasoningStarted { block, seal }]
                    }
                    kind @ ("tool_use" | "server_tool_use") => {
                        let id = need_name(content, "id", kind)?.to_string();
                        let name = need_name(content, "name", kind)?.to_string();
                        if content["input"]
                            .as_object()
                            .is_some_and(|input| !input.is_empty())
                        {
                            return unsupported(kind, "tool input sent ahead of its deltas");
                        }
                        match (kind, name.as_str()) {
                            ("tool_use", _) => vec![Event::ToolCallStarted { block, id, name }],
                            (_, WEB_SEARCH) => vec![Event::WebSearchStarted { block, id }],
                            _ => return unsupported(kind, format!("the server tool {name:?}")),
                        }
                    }
                    kind @ "web_search_tool_result" => {
                        let id = need_name(content, "tool_use_id", kind)?.to_string();
                        vec![Event::WebSearchResults {
                            id,
                            results: content["content"].clone(),
                        }]
                    }
                    "fallback" => vec![Event::FellBack {
                        from: get_str(&content["from"], "model").into(),
                        to: get_str(&content["to"], "model").into(),
                        category: content["trigger"]["category"].as_str().map(String::from),
                    }],
                    _ => return unsupported(kind, format!("a block with {}", type_label(content))),
                };
                self.open = Some(block);
                Ok(events)
            }
            "content_block_delta" => {
                let block = self.open_block(event, kind)?;
                let delta = &event["delta"];
                match get_str(delta, "type") {
                    "text_delta" => Ok(vec![Event::TextDelta {
                        block,
                        text: need_str(delta, "text", kind)?.into(),
                    }]),
                    "thinking_delta" => Ok(vec![Event::ReasoningDelta {
                        block,
                        text: need_str(delta, "thinking", kind)?.into(),
                    }]),
                    "signature_delta" => Ok(vec![Event::ReasoningSignature {
                        block,
                        signature: need_str(delta, "signature", kind)?.into(),
                    }]),
                    "input_json_delta" => Ok(vec![Event::ToolInputDelta {
                        block,
                        json: need_str(delta, "partial_json", kind)?.into(),
                    }]),
                    "citations_delta" => match delta.get("citation") {
                        Some(citation) if citation.is_object() => Ok(vec![Event::Citation {
                            block,
                            citation: citation.clone(),
                        }]),
                        _ => invalid(format!("{kind}.citation"), "an object"),
                    },
                    _ => unsupported(kind, format!("a delta with {}", type_label(delta))),
                }
            }
            "content_block_stop" => {
                let block = self.open_block(event, kind)?;
                self.open = None;
                Ok(vec![Event::BlockStopped { block }])
            }
            "message_delta" => {
                self.merge_usage(event);
                let delta = &event["delta"];
                if let Some(reason) = present(delta, "stop_reason").and_then(Value::as_str) {
                    self.stop = Some(match reason {
                        "end_turn" => StopReason::EndTurn,
                        "tool_use" => StopReason::ToolUse,
                        "max_tokens" => StopReason::MaxTokens,
                        "stop_sequence" => StopReason::StopSequence,
                        other => StopReason::Other(other.to_string()),
                    });
                }
                if let Some(sequence) = present(delta, "stop_sequence").and_then(Value::as_str) {
                    self.stop_sequence = Some(sequence.to_string());
                }
                Ok(Vec::new())
            }
            "message_stop" => {
                let Some(stop) = self.stop.take() else {
                    return invalid(kind, "a stop_reason before message_stop");
                };
                self.finished = true;
                Ok(vec![Event::Finished {
                    stop,
                    stop_sequence: self.stop_sequence.take(),
                    usage: self.usage,
                }])
            }
            _ => unsupported(kind, "this stream event"),
        }
    }

    fn open_block(&self, event: &Value, kind: &str) -> Result<u64> {
        let block = need_u64(event, "index", kind)?;
        if self.open != Some(block) {
            return invalid(kind, "the index of the open block");
        }
        Ok(block)
    }

    /// Later counts replace earlier ones field by field.
    fn merge_usage(&mut self, holder: &Value) {
        let Some(reported) = present(holder, "usage") else {
            return;
        };
        let usage = self.usage.get_or_insert_with(Usage::default);
        for (key, field) in [
            ("input_tokens", &mut usage.input),
            ("output_tokens", &mut usage.output),
            ("cache_read_input_tokens", &mut usage.cache_read),
            ("cache_creation_input_tokens", &mut usage.cache_write),
        ] {
            if let Some(count) = reported.get(key).and_then(Value::as_u64) {
                *field = count;
            }
        }
        let thinking = reported
            .get("output_tokens_details")
            .and_then(|d| d.get("thinking_tokens"));
        usage.reasoning = thinking.and_then(Value::as_u64).or(usage.reasoning);
    }
}

#[derive(Debug)]
struct ResponsesCall {
    id: String,
    arguments: String,
}

#[derive(Debug)]
struct ResponsesBlock {
    block: u64,
    stopped: bool,
    call: Option<ResponsesCall>,
    /// What a reasoning block ends with; empty for other blocks.
    signature: String,
}

/// Output index, and content index for text.
type BlockKey = (u64, Option<u64>);

/// Reads the JSON payloads of a Codex Responses stream.
#[derive(Debug, Default)]
pub struct ResponsesReader {
    started: bool,
    finished: bool,
    blocks: BTreeMap<BlockKey, ResponsesBlock>,
    next_block: u64,
    /// The `encrypted_content` each reasoning item was announced with. The finished item has the
    /// final one; this is used only when that is missing.
    announced: HashMap<u64, String>,
}

impl ResponsesReader {
    pub fn read(&mut self, event: &Value) -> Result<Vec<Event>> {
        let kind = need_str(event, "type", "event")?;
        if self.finished {
            return invalid(kind, "no event after the end of the stream");
        }
        let mut out = Vec::new();
        match kind {
            "response.in_progress"
            | "response.metadata"
            | "codex.rate_limits"
            | "codex.response.metadata" => {}
            "error" | "response.failed" => {
                let nested = event.get("response").and_then(|r| present(r, "error"));
                self.finished = true;
                out.push(Event::Failed(stream_error(
                    nested.unwrap_or(&event["error"]),
                    event,
                )));
            }
            "response.created" => {
                if std::mem::replace(&mut self.started, true) {
                    return invalid(kind, "a single response.created");
                }
                let response = &event["response"];
                let id = need_str(response, "id", "response")?.to_string();
                out.push(Event::Started {
                    id,
                    model: get_str(response, "model").to_string(),
                });
            }
            _ if !self.started => return invalid(kind, "response.created first"),
            "response.output_item.added" => match get_str(&event["item"], "type") {
                "message" => {}
                "reasoning" => {
                    let index = need_u64(event, "output_index", kind)?;
                    self.announced.insert(
                        index,
                        get_str(&event["item"], "encrypted_content").to_string(),
                    );
                }
                "function_call" => {
                    let index = need_u64(event, "output_index", kind)?;
                    let block = self.start_call(index, &event["item"], &mut out)?;
                    // Clients of the Go proxy see an empty first delta.
                    out.push(Event::ToolInputDelta {
                        block,
                        json: String::new(),
                    });
                    self.complete_arguments(
                        (index, None),
                        get_str(&event["item"], "arguments"),
                        &mut out,
                    );
                }
                _ => {
                    return unsupported(
                        kind,
                        format!("an output item with {}", type_label(&event["item"])),
                    )
                }
            },
            "response.content_part.added" => {
                if get_str(&event["part"], "type") != "output_text" {
                    return unsupported(
                        kind,
                        format!("a part with {}", type_label(&event["part"])),
                    );
                }
                self.text_block(event, kind, &mut out)?;
            }
            "response.output_text.delta" => {
                let block = self.text_block(event, kind, &mut out)?;
                out.push(Event::TextDelta {
                    block,
                    text: need_str(event, "delta", kind)?.to_string(),
                });
            }
            "response.reasoning_summary_part.added" => {
                let index = need_u64(event, "output_index", kind)?;
                let continued = self.blocks.contains_key(&(index, None));
                let block = self.reasoning_block(index, kind, &mut out)?;
                // Claude gets the parts of a summary as one text.
                if continued {
                    out.push(Event::ReasoningDelta {
                        block,
                        text: "\n\n".into(),
                    });
                }
            }
            "response.reasoning_summary_text.delta" => {
                let block =
                    self.reasoning_block(need_u64(event, "output_index", kind)?, kind, &mut out)?;
                let text = need_str(event, "delta", kind)?;
                if !text.is_empty() {
                    out.push(Event::ReasoningDelta {
                        block,
                        text: text.to_string(),
                    });
                }
            }
            // These repeat text that has already been streamed.
            "response.output_text.done"
            | "response.reasoning_summary_text.done"
            | "response.reasoning_summary_part.done" => {}
            "response.content_part.done" => {
                let index = need_u64(event, "output_index", kind)?;
                self.stop(
                    (index, Some(need_u64(event, "content_index", kind)?)),
                    &mut out,
                );
            }
            "response.function_call_arguments.delta" => {
                let key = (need_u64(event, "output_index", kind)?, None);
                let delta = need_str(event, "delta", kind)?;
                match self.blocks.get_mut(&key) {
                    Some(ResponsesBlock {
                        block,
                        stopped: false,
                        call: Some(call),
                        ..
                    }) => {
                        call.arguments.push_str(delta);
                        out.push(Event::ToolInputDelta {
                            block: *block,
                            json: delta.to_string(),
                        });
                    }
                    _ => return invalid(kind, "the output_index of an open function call"),
                }
            }
            "response.function_call_arguments.done" => {
                let key = (need_u64(event, "output_index", kind)?, None);
                self.complete_arguments(key, need_str(event, "arguments", kind)?, &mut out);
            }
            "response.output_item.done" => {
                let index = need_u64(event, "output_index", kind)?;
                self.item_done(index, &event["item"], kind, &mut out)?;
            }
            "response.completed" | "response.incomplete" => {
                self.finish(&event["response"], &mut out)?
            }
            _ => return unsupported(kind, "this stream event"),
        }
        Ok(out)
    }

    fn open(&mut self, key: BlockKey, call: Option<ResponsesCall>) -> u64 {
        let block = self.next_block;
        self.next_block += 1;
        self.blocks.insert(
            key,
            ResponsesBlock {
                block,
                stopped: false,
                call,
                signature: String::new(),
            },
        );
        block
    }

    /// The open reasoning block of an output item, started if there is none.
    fn reasoning_block(&mut self, index: u64, kind: &str, out: &mut Vec<Event>) -> Result<u64> {
        let key = (index, None);
        match self.blocks.get(&key) {
            Some(ResponsesBlock {
                block,
                stopped: false,
                call: None,
                ..
            }) => Ok(*block),
            Some(_) => invalid(kind, "the output_index of an open reasoning item"),
            None => {
                let block = self.open(key, None);
                if let (Some(open), Some(signature)) =
                    (self.blocks.get_mut(&key), self.announced.remove(&index))
                {
                    open.signature = signature;
                }
                out.push(Event::ReasoningStarted {
                    block,
                    seal: Seal::Signature(String::new()),
                });
                Ok(block)
            }
        }
    }

    fn stop(&mut self, key: BlockKey, out: &mut Vec<Event>) {
        if let Some(open) = self.blocks.get_mut(&key).filter(|b| !b.stopped) {
            open.stopped = true;
            let signature = std::mem::take(&mut open.signature);
            if !signature.is_empty() {
                out.push(Event::ReasoningSignature {
                    block: open.block,
                    signature,
                });
            }
            out.push(Event::BlockStopped { block: open.block });
        }
    }

    fn text_block(&mut self, event: &Value, kind: &str, out: &mut Vec<Event>) -> Result<u64> {
        let key = (
            need_u64(event, "output_index", kind)?,
            Some(need_u64(event, "content_index", kind)?),
        );
        match self.blocks.get(&key) {
            Some(open) if !open.stopped => Ok(open.block),
            Some(_) => invalid(kind, "a content part that is still open"),
            None => {
                let block = self.open(key, None);
                out.push(Event::TextStarted { block });
                Ok(block)
            }
        }
    }

    fn start_call(&mut self, index: u64, item: &Value, out: &mut Vec<Event>) -> Result<u64> {
        let id = need_name(item, "call_id", "function_call")?.to_string();
        let name = need_name(item, "name", "function_call")?.to_string();
        if !blank(get_str(item, "namespace")) {
            return unsupported(name, "a namespaced tool call");
        }
        if self.blocks.contains_key(&(index, None)) {
            return invalid("function_call.output_index", "an unused output index");
        }
        let block = self.open(
            (index, None),
            Some(ResponsesCall {
                id: id.clone(),
                arguments: String::new(),
            }),
        );
        out.push(Event::ToolCallStarted { block, id, name });
        Ok(block)
    }

    /// Emits what the full arguments add to the deltas. As in the Go proxy, streamed deltas win
    /// over a final value that contradicts them.
    fn complete_arguments(&mut self, key: BlockKey, full: &str, out: &mut Vec<Event>) {
        if let Some(ResponsesBlock {
            block,
            stopped: false,
            call: Some(call),
            ..
        }) = self.blocks.get_mut(&key)
        {
            if let Some(rest) = full
                .strip_prefix(call.arguments.as_str())
                .filter(|rest| !rest.is_empty())
            {
                out.push(Event::ToolInputDelta {
                    block: *block,
                    json: rest.to_string(),
                });
                call.arguments = full.to_string();
            }
        }
    }

    fn item_done(
        &mut self,
        index: u64,
        item: &Value,
        kind: &str,
        out: &mut Vec<Event>,
    ) -> Result<()> {
        match get_str(item, "type") {
            "message" => {
                // Only a message that never streamed is read from its final item.
                if self.blocks.keys().any(|(i, _)| *i == index) {
                    return Ok(());
                }
                for (i, part) in array(item, "content")?.iter().enumerate() {
                    if get_str(part, "type") != "output_text" {
                        return unsupported(kind, format!("a part with {}", type_label(part)));
                    }
                    let text = need_str(part, "text", kind)?;
                    if !text.is_empty() {
                        let key = (index, Some(i as u64));
                        let block = self.open(key, None);
                        out.push(Event::TextStarted { block });
                        out.push(Event::TextDelta {
                            block,
                            text: text.to_string(),
                        });
                        self.stop(key, out);
                    }
                }
            }
            "reasoning" => {
                let key = (index, None);
                let signature = get_str(item, "encrypted_content");
                let announced = self
                    .announced
                    .get(&index)
                    .is_some_and(|signature| !signature.is_empty());
                // Without a summary the block only carries the signature for the next turn.
                if self.blocks.contains_key(&key) || announced || !signature.is_empty() {
                    self.reasoning_block(index, kind, out)?;
                    if let Some(open) = self.blocks.get_mut(&key).filter(|_| !signature.is_empty())
                    {
                        open.signature = signature.to_string();
                    }
                    self.stop(key, out);
                }
            }
            "function_call" => {
                if !self.blocks.contains_key(&(index, None)) {
                    self.start_call(index, item, out)?;
                }
                self.complete_arguments((index, None), get_str(item, "arguments"), out);
                self.stop((index, None), out);
            }
            _ => return unsupported(kind, format!("an output item with {}", type_label(item))),
        }
        Ok(())
    }

    fn finish(&mut self, response: &Value, out: &mut Vec<Event>) -> Result<()> {
        // A call whose item events never arrived is only in the final output.
        for item in array(response, "output")?
            .iter()
            .filter(|item| get_str(item, "type") == "function_call")
        {
            let id = get_str(item, "call_id").trim();
            let known = self
                .blocks
                .iter()
                .find(|(_, b)| b.call.as_ref().is_some_and(|c| c.id == id));
            let index = match known.map(|(key, _)| key.0) {
                Some(index) => index,
                None => {
                    let index = self.blocks.keys().next_back().map_or(0, |key| key.0 + 1);
                    self.start_call(index, item, out)?;
                    index
                }
            };
            self.complete_arguments((index, None), get_str(item, "arguments"), out);
            self.stop((index, None), out);
        }
        for key in self.blocks.keys().copied().collect::<Vec<_>>() {
            self.stop(key, out);
        }

        let stop_sequence = present(response, "stop_sequence")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let incomplete = response
            .get("incomplete_details")
            .map_or("", |details| get_str(details, "reason"));
        let reason = match get_str(response, "stop_reason") {
            "stop" if stop_sequence.is_some() => "stop_sequence",
            "" if !incomplete.is_empty() => incomplete,
            "" if stop_sequence.is_some() => "stop_sequence",
            reason => reason,
        };
        let stop = if self.blocks.values().any(|b| b.call.is_some()) {
            StopReason::ToolUse
        } else {
            match reason {
                "max_tokens" | "max_output_tokens" => StopReason::MaxTokens,
                "stop_sequence" => StopReason::StopSequence,
                "content_filter" => StopReason::Other("refusal".into()),
                "pause_turn" | "refusal" | "model_context_window_exceeded" => {
                    StopReason::Other(reason.into())
                }
                _ => StopReason::EndTurn,
            }
        };
        self.finished = true;
        out.push(Event::Finished {
            stop,
            stop_sequence,
            usage: present(response, "usage").map(responses_usage),
        });
        Ok(())
    }
}

fn responses_usage(usage: &Value) -> Usage {
    let count =
        |holder: Option<&Value>, key: &str| holder.and_then(|h| h.get(key)).and_then(Value::as_u64);
    let details = usage.get("input_tokens_details");
    let cache_read = count(details, "cached_tokens").unwrap_or(0);
    let output = count(Some(usage), "output_tokens").unwrap_or(0);
    Usage {
        input: count(Some(usage), "input_tokens")
            .unwrap_or(0)
            .saturating_sub(cache_read),
        output,
        cache_read,
        cache_write: count(details, "cache_write_tokens")
            .filter(|tokens| *tokens > 0)
            .or_else(|| count(details, "cache_creation_tokens"))
            .unwrap_or(0),
        reasoning: count(usage.get("output_tokens_details"), "reasoning_tokens")
            .map(|tokens| tokens.min(output)),
    }
}

// Normalized stream -> Claude

#[derive(Debug)]
struct QueuedBlock {
    block: u64,
    start: Value,
    deltas: Vec<Value>,
    stopped: bool,
}

/// Writes the payloads of a Claude Messages stream. Claude has one open block at a time, so
/// blocks that Codex streams in parallel are queued and sent one after the other.
#[derive(Debug)]
pub struct ClaudeWriter {
    shown_model: Option<String>,
    original_names: HashMap<String, String>,
    queue: VecDeque<QueuedBlock>,
    next_index: u64,
}

impl ClaudeWriter {
    /// `request` is the client's original Claude request, needed to restore shortened tool names.
    /// `shown_model` replaces the serving model's name in the response.
    pub fn new(request: &Value, shown_model: Option<String>) -> Result<Self> {
        let names = short_names(
            current_claude_tools(request)?
                .iter()
                .map(|(_, t)| get_str(t, "name"))
                .filter(|n| !n.is_empty()),
        );
        Ok(Self {
            shown_model,
            original_names: names
                .into_iter()
                .map(|(original, short)| (short, original))
                .collect(),
            queue: VecDeque::new(),
            next_index: 0,
        })
    }

    pub fn write(&mut self, event: &Event) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        match event {
            Event::Started { id, model } => out.push(json!({"type": "message_start", "message": {
                "id": id,
                "type": "message",
                "role": "assistant",
                "model": self.shown_model.as_ref().unwrap_or(model),
                "content": [],
                "stop_reason": null,
                "stop_sequence": null,
                "usage": {"input_tokens": 0, "output_tokens": 0},
            }})),
            Event::TextStarted { block } => self.start(*block, text_block(""), &mut out),
            Event::ToolCallStarted { block, id, name } => {
                let id = claude_tool_id(id);
                responses_call_id(&id)?;
                let name = self.original_names.get(name).unwrap_or(name);
                self.start(
                    *block,
                    json!({"type": "tool_use", "id": id, "name": name, "input": {}}),
                    &mut out,
                );
            }
            Event::ReasoningStarted { block, seal } => {
                let start = match seal {
                    Seal::Signature(_) => json!({"type": "thinking", "thinking": ""}),
                    Seal::Redacted(data) => json!({"type": "redacted_thinking", "data": data}),
                };
                self.start(*block, start, &mut out);
                if let Seal::Signature(signature) = seal {
                    if !signature.is_empty() {
                        self.delta(
                            *block,
                            json!({"type": "signature_delta", "signature": signature}),
                            &mut out,
                        )?;
                    }
                }
            }
            Event::ReasoningDelta { block, text } => {
                self.delta(
                    *block,
                    json!({"type": "thinking_delta", "thinking": text}),
                    &mut out,
                )?;
            }
            Event::ReasoningSignature { block, signature } => {
                self.delta(
                    *block,
                    json!({"type": "signature_delta", "signature": signature}),
                    &mut out,
                )?;
            }
            Event::TextDelta { block, text } => {
                self.delta(
                    *block,
                    json!({"type": "text_delta", "text": text}),
                    &mut out,
                )?;
            }
            Event::ToolInputDelta { block, json: delta } => {
                self.delta(
                    *block,
                    json!({"type": "input_json_delta", "partial_json": delta}),
                    &mut out,
                )?;
            }
            Event::Citation { .. }
            | Event::WebSearchStarted { .. }
            | Event::WebSearchResults { .. } => {
                return unsupported("response", "a web search or its citations for Claude");
            }
            // Only Claude falls back so, and its own clients read its stream as it is.
            Event::FellBack { .. } => return unsupported("response", "a fallback for Claude"),
            Event::BlockStopped { block } => {
                let Some(queued) = self.queue.iter_mut().find(|q| q.block == *block) else {
                    return invalid("block stop", "an open block");
                };
                queued.stopped = true;
                self.advance(&mut out);
            }
            Event::Finished {
                stop,
                stop_sequence,
                usage,
            } => {
                if !self.queue.is_empty() {
                    return invalid("end of response", "every block to be stopped");
                }
                let stop = match stop {
                    StopReason::EndTurn => "end_turn",
                    StopReason::ToolUse => "tool_use",
                    StopReason::MaxTokens => "max_tokens",
                    StopReason::StopSequence => "stop_sequence",
                    StopReason::Other(reason) => reason,
                };
                out.push(json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": stop, "stop_sequence": stop_sequence},
                    "usage": claude_usage(usage.unwrap_or_default()),
                }));
                out.push(json!({"type": "message_stop"}));
            }
            Event::Failed(error) => {
                let refused = error.code.as_deref() == Some("cyber_policy")
                    || error.kind == "invalid_request";
                let kind = if refused {
                    "invalid_request_error"
                } else {
                    &error.kind
                };
                out.push(
                    json!({"type": "error", "error": {"type": kind, "message": error.message}}),
                );
            }
        }
        Ok(out)
    }

    fn start(&mut self, block: u64, start: Value, out: &mut Vec<Value>) {
        if self.queue.is_empty() {
            out.push(json!({"type": "content_block_start", "index": self.next_index, "content_block": start}));
        }
        self.queue.push_back(QueuedBlock {
            block,
            start,
            deltas: Vec::new(),
            stopped: false,
        });
    }

    fn delta(&mut self, block: u64, delta: Value, out: &mut Vec<Value>) -> Result<()> {
        match self
            .queue
            .iter()
            .position(|q| q.block == block && !q.stopped)
        {
            Some(0) => {
                out.push(json!({"type": "content_block_delta", "index": self.next_index, "delta": delta}));
            }
            Some(i) => self.queue[i].deltas.push(delta),
            None => return invalid("delta", "an open block"),
        }
        Ok(())
    }

    /// Closes the front block once it has stopped and sends what the ones behind it have so far.
    fn advance(&mut self, out: &mut Vec<Value>) {
        while self.queue.front().is_some_and(|q| q.stopped) {
            self.queue.pop_front();
            out.push(json!({"type": "content_block_stop", "index": self.next_index}));
            self.next_index += 1;
            if let Some(next) = self.queue.front_mut() {
                let index = self.next_index;
                out.push(json!({"type": "content_block_start", "index": index, "content_block": next.start}));
                for delta in next.deltas.drain(..) {
                    out.push(
                        json!({"type": "content_block_delta", "index": index, "delta": delta}),
                    );
                }
            }
        }
    }
}

fn claude_usage(usage: Usage) -> Value {
    let mut out = json!({"input_tokens": usage.input, "output_tokens": usage.output});
    if usage.cache_read > 0 {
        out["cache_read_input_tokens"] = json!(usage.cache_read);
    }
    if usage.cache_write > 0 {
        out["cache_creation_input_tokens"] = json!(usage.cache_write);
    }
    if let Some(tokens) = usage.reasoning {
        out["output_tokens_details"] = json!({"thinking_tokens": tokens});
    }
    out
}

// Normalized stream -> Responses

#[derive(Debug)]
enum OpenItem {
    Text {
        id: String,
        text: String,
        annotations: Vec<Value>,
    },
    Reasoning {
        id: String,
        text: String,
        encrypted: String,
        text_done: bool,
    },
    Call {
        call: Call,
        input: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CallKind {
    Function,
    Freeform,
    ToolSearch,
}

/// A tool call as Codex knows it, with the namespace apart from the name.
#[derive(Debug)]
struct Call {
    id: String,
    name: String,
    namespace: Option<String>,
    kind: CallKind,
}

/// A web search whose results have not arrived, or have only just.
#[derive(Debug)]
struct OpenSearch {
    block: u64,
    index: usize,
    id: String,
    input: String,
    results: Option<Value>,
}

/// Writes the payloads of a Codex Responses stream. An item stays open until the next one starts
/// or the response ends, because its final status and phase depend on the stop reason. A web search
/// also stays open past other items until its results are in.
#[derive(Debug)]
pub struct ResponsesWriter {
    request: Value,
    created_at: i64,
    tools: ResponsesTools,
    sequence: u64,
    response_id: String,
    messages: usize,
    reasoning_bytes: usize,
    /// The block, the output index, and the item.
    open: Option<(u64, usize, OpenItem)>,
    searches: Vec<OpenSearch>,
    /// Every item in the order it was started; null until it is closed.
    output: Vec<Value>,
    /// Why Claude declined, once it has.
    declined: Option<String>,
    /// Whether Codex is to ask again after a refusal, for another model to go on.
    goes_on: bool,
    /// A note ahead of the answer.
    announce: Option<String>,
}

impl ResponsesWriter {
    /// `request` is the client's original Responses request, which the final event echoes.
    pub fn new(request: &Value, created_at: i64) -> Result<Self> {
        Ok(Self {
            request: request.clone(),
            created_at,
            tools: ResponsesTools::read(request)?,
            sequence: 0,
            response_id: String::new(),
            messages: 0,
            reasoning_bytes: 0,
            open: None,
            searches: Vec::new(),
            output: Vec::new(),
            declined: None,
            goes_on: false,
            announce: None,
        })
    }

    pub fn write(&mut self, event: &Event) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        let index = self.open.as_ref().map_or(0, |(_, index, _)| *index);
        match event {
            Event::Started { id, model } => {
                self.response_id = id.clone();
                let model = match get_str(&self.request, "model") {
                    "" => model.as_str(),
                    asked => asked,
                };
                let response = json!({
                    "id": id, "object": "response", "created_at": self.created_at,
                    "status": "in_progress", "output": [], "model": model,
                });
                let mut created = response.clone();
                created["background"] = json!(false);
                created["error"] = Value::Null;
                self.emit(&mut out, "response.created", json!({"response": created}));
                self.emit(
                    &mut out,
                    "response.in_progress",
                    json!({"response": response}),
                );
                if let Some(text) = self.announce.take() {
                    self.note(&text, &mut out);
                }
            }
            Event::TextStarted { block } => {
                self.close_items(None, &mut out);
                let id = format!("msg_{}_{}", self.response_id, self.messages);
                self.messages += 1;
                let index = self.reserve_output();
                let item = json!({
                    "id": id, "type": "message", "status": "in_progress",
                    "content": [], "role": "assistant", "phase": "commentary",
                });
                self.emit(
                    &mut out,
                    "response.output_item.added",
                    json!({"output_index": index, "item": item}),
                );
                self.emit(
                    &mut out,
                    "response.content_part.added",
                    json!({"item_id": id, "output_index": index, "content_index": 0, "part": output_text("")}),
                );
                self.open = Some((
                    *block,
                    index,
                    OpenItem::Text {
                        id,
                        text: String::new(),
                        annotations: Vec::new(),
                    },
                ));
            }
            Event::TextDelta { block, text } => {
                let id = match &mut self.open {
                    Some((open, _, OpenItem::Text { id, text: all, .. })) if open == block => {
                        all.push_str(text);
                        id.clone()
                    }
                    _ => return invalid("text delta", "the open text block"),
                };
                self.emit(
                    &mut out,
                    "response.output_text.delta",
                    json!({"item_id": id, "output_index": index, "content_index": 0, "delta": text, "logprobs": []}),
                );
            }
            Event::Citation { block, citation } => match &mut self.open {
                Some((open, _, OpenItem::Text { annotations, .. })) if open == block => {
                    annotations.push(citation.clone());
                }
                _ => return invalid("citation", "the open text block"),
            },
            Event::ReasoningStarted { block, seal } => {
                self.close_items(None, &mut out);
                let index = self.reserve_output();
                let id = format!("rs_{}_{block}", self.response_id);
                let encrypted = match seal {
                    Seal::Signature(signature) => signature.clone(),
                    Seal::Redacted(data) if data.is_empty() => String::new(),
                    Seal::Redacted(data) => format!("{REDACTED_PREFIX}{data}"),
                };
                let item = json!({
                    "id": id, "type": "reasoning", "status": "in_progress",
                    "encrypted_content": encrypted, "summary": [],
                });
                self.emit(
                    &mut out,
                    "response.output_item.added",
                    json!({"output_index": index, "item": item}),
                );
                self.emit(
                    &mut out,
                    "response.reasoning_summary_part.added",
                    json!({"item_id": id, "output_index": index, "summary_index": 0, "part": summary_text("")}),
                );
                let item = OpenItem::Reasoning {
                    id,
                    text: String::new(),
                    encrypted,
                    text_done: false,
                };
                self.open = Some((*block, index, item));
            }
            Event::ReasoningDelta { block, text } => {
                let id = match &mut self.open {
                    Some((open, _, OpenItem::Reasoning { id, text: all, .. })) if open == block => {
                        all.push_str(text);
                        id.clone()
                    }
                    _ => return invalid("thinking delta", "the open thinking block"),
                };
                self.emit(
                    &mut out,
                    "response.reasoning_summary_text.delta",
                    json!({"item_id": id, "output_index": index, "summary_index": 0, "delta": text}),
                );
            }
            Event::ReasoningSignature { block, signature } => match &mut self.open {
                Some((open, _, OpenItem::Reasoning { encrypted, .. })) if open == block => {
                    if !signature.is_empty() {
                        encrypted.clone_from(signature);
                    }
                }
                _ => return invalid("signature delta", "the open thinking block"),
            },
            Event::ToolCallStarted { block, id, name } => {
                self.close_items(None, &mut out);
                let index = self.reserve_output();
                let call = self.call(id, name);
                let item = call_item(&call, "", "in_progress");
                self.emit(
                    &mut out,
                    "response.output_item.added",
                    json!({"output_index": index, "item": item}),
                );
                self.open = Some((
                    *block,
                    index,
                    OpenItem::Call {
                        call,
                        input: String::new(),
                    },
                ));
            }
            Event::WebSearchStarted { block, id } => {
                self.close_items(None, &mut out);
                let index = self.reserve_output();
                let search = OpenSearch {
                    block: *block,
                    index,
                    id: id.clone(),
                    input: String::new(),
                    results: None,
                };
                let item = search_item(&search, "in_progress");
                self.emit(
                    &mut out,
                    "response.output_item.added",
                    json!({"output_index": index, "item": item}),
                );
                self.searches.push(search);
            }
            Event::WebSearchResults { id, results } => {
                self.close_items(None, &mut out);
                // As in the Go proxy, results of a search from an earlier response are left out.
                if let Some(search) = self.searches.iter_mut().find(|search| search.id == *id) {
                    search.results = kept_search_results(results);
                }
            }
            Event::ToolInputDelta { block, json: delta } => {
                if let Some(search) = self
                    .searches
                    .iter_mut()
                    .find(|search| search.block == *block)
                {
                    search.input.push_str(delta);
                    return Ok(out);
                }
                let (id, kind) = match &mut self.open {
                    Some((open, _, OpenItem::Call { call, input })) if open == block => {
                        input.push_str(delta);
                        (format!("fc_{}", call.id), call.kind)
                    }
                    _ => return invalid("tool input delta", "the open tool call"),
                };
                // A freeform input is wrapped in JSON on Claude's side and sent once complete, and
                // Codex takes the arguments of a tool search only as a whole.
                if kind == CallKind::Function {
                    self.emit(
                        &mut out,
                        "response.function_call_arguments.delta",
                        json!({"item_id": id, "output_index": index, "delta": delta}),
                    );
                }
            }
            Event::BlockStopped { .. } => self.finish_reasoning_text(&mut out),
            Event::FellBack { from, to, category } => {
                self.close_items(None, &mut out);
                let why = category.as_deref().unwrap_or(NO_CATEGORY);
                self.note(
                    &format!("{from} declined this ({why}). {to} goes on."),
                    &mut out,
                );
            }
            Event::Finished { stop, usage, .. } => {
                let refused = is_refusal(stop);
                if refused {
                    self.drop_open_call();
                }
                self.close_items(Some(stop), &mut out);
                match self.no_answer(stop) {
                    Some(_) if refused && self.goes_on => {
                        let why = self.declined.as_deref().unwrap_or(NO_CATEGORY);
                        self.note(&other_provider_goes_on("Claude", why), &mut out);
                        self.finish("completed", Value::Null, *usage, &mut out);
                    }
                    Some(why) => {
                        let error = json!({"code": "invalid_prompt", "message": why});
                        self.finish("failed", error, *usage, &mut out);
                    }
                    None if *stop == StopReason::MaxTokens => {
                        self.finish("incomplete", Value::Null, *usage, &mut out)
                    }
                    None => self.finish("completed", Value::Null, *usage, &mut out),
                }
            }
            Event::Failed(error) => {
                // The Go proxy numbers this event with the count of frames before it.
                out.push(json!({
                    "type": "response.failed",
                    "sequence_number": self.sequence,
                    "response": {"status": "failed", "error": codex_error(error)},
                }));
            }
        }
        Ok(out)
    }

    fn emit(&mut self, out: &mut Vec<Value>, kind: &str, fields: Value) {
        self.sequence += 1;
        let mut event = json!({"type": kind, "sequence_number": self.sequence});
        if let (Some(event), Value::Object(fields)) = (event.as_object_mut(), fields) {
            event.extend(fields);
        }
        out.push(event);
    }

    /// The output index of a new item.
    fn reserve_output(&mut self) -> usize {
        self.output.push(Value::Null);
        self.output.len() - 1
    }

    /// The call as Codex declared its tool. Claude only knows the qualified name.
    fn call(&self, id: &str, name: &str) -> Call {
        let declared = self.tools.get(name);
        let kind = match declared.map(|declared| &declared.tool.kind) {
            Some(ToolKind::Freeform) => CallKind::Freeform,
            Some(ToolKind::ToolSearch(_)) => CallKind::ToolSearch,
            _ => CallKind::Function,
        };
        let (namespace, name) = match declared.and_then(|declared| declared.origin.clone()) {
            Some((namespace, name)) => (Some(namespace), name),
            None => (None, name.to_string()),
        };
        Call {
            id: id.to_string(),
            name,
            namespace,
            kind,
        }
    }

    /// Codex learns that the reasoning text is complete as soon as its block stops.
    fn finish_reasoning_text(&mut self, out: &mut Vec<Value>) {
        let Some((
            _,
            index,
            OpenItem::Reasoning {
                id,
                text,
                text_done,
                ..
            },
        )) = &mut self.open
        else {
            return;
        };
        if std::mem::replace(text_done, true) {
            return;
        }
        let (id, text, index) = (id.clone(), text.clone(), *index);
        self.emit(
            out,
            "response.reasoning_summary_text.done",
            json!({"item_id": id, "output_index": index, "summary_index": 0, "text": text}),
        );
        self.emit(
            out,
            "response.reasoning_summary_part.done",
            json!({"item_id": id, "output_index": index, "summary_index": 0, "part": summary_text(&text)}),
        );
    }

    /// `stop` is `None` when another block follows.
    fn close_items(&mut self, stop: Option<&StopReason>, out: &mut Vec<Value>) {
        self.close_item(stop, out);
        let (closed, open) = std::mem::take(&mut self.searches)
            .into_iter()
            .partition(|search: &OpenSearch| stop.is_some() || search.results.is_some());
        self.searches = open;
        for search in closed {
            self.close_output(search.index, search_item(&search, final_status(stop)), out);
        }
    }

    fn close_output(&mut self, index: usize, item: Value, out: &mut Vec<Value>) {
        self.emit(
            out,
            "response.output_item.done",
            json!({"output_index": index, "item": item}),
        );
        self.output[index] = item;
    }

    fn close_item(&mut self, stop: Option<&StopReason>, out: &mut Vec<Value>) {
        self.finish_reasoning_text(out);
        let Some((_, index, item)) = self.open.take() else {
            return;
        };
        let status = final_status(stop);
        let item = match item {
            OpenItem::Text {
                id,
                text,
                annotations,
            } => {
                let mut part = output_text(&text);
                part["annotations"] = annotations.into();
                self.emit(
                    out,
                    "response.output_text.done",
                    json!({"item_id": id, "output_index": index, "content_index": 0, "text": text, "logprobs": []}),
                );
                self.emit(
                    out,
                    "response.content_part.done",
                    json!({"item_id": id, "output_index": index, "content_index": 0, "part": part}),
                );
                let phase = match stop {
                    Some(StopReason::EndTurn | StopReason::StopSequence) => "final_answer",
                    _ => "commentary",
                };
                json!({
                    "id": id, "type": "message", "status": status,
                    "content": [part], "role": "assistant", "phase": phase,
                })
            }
            OpenItem::Reasoning {
                id,
                text,
                encrypted,
                ..
            } => {
                self.reasoning_bytes += text.len();
                json!({
                    "id": id, "type": "reasoning", "status": status,
                    "encrypted_content": encrypted, "summary": [summary_text(&text)],
                })
            }
            OpenItem::Call {
                call:
                    call @ Call {
                        kind: CallKind::ToolSearch,
                        ..
                    },
                input,
            } => call_item(&call, &input, status),
            OpenItem::Call {
                call:
                    call @ Call {
                        kind: CallKind::Freeform,
                        ..
                    },
                input,
            } => {
                let input = unwrap_freeform(&input);
                self.emit(
                    out,
                    "response.custom_tool_call_input.done",
                    json!({"item_id": format!("ctc_{}", call.id), "output_index": index, "input": input}),
                );
                call_item(&call, &input, status)
            }
            OpenItem::Call { call, mut input } => {
                if input.is_empty() && status == "completed" {
                    input.push_str("{}");
                }
                self.emit(
                    out,
                    "response.function_call_arguments.done",
                    json!({"item_id": format!("fc_{}", call.id), "output_index": index, "arguments": input}),
                );
                call_item(&call, &input, status)
            }
        };
        self.close_output(index, item, out);
    }

    /// A message to the user that is no part of the answer.
    fn note(&mut self, text: &str, out: &mut Vec<Value>) {
        let id = format!("msg_{}_{}", self.response_id, self.messages);
        self.messages += 1;
        let index = self.reserve_output();
        let item = note_item(&id, text);
        self.emit(
            out,
            "response.output_item.added",
            json!({"output_index": index, "item": item}),
        );
        self.close_output(index, item, out);
    }

    /// A refusal can cut off the input of a tool call, which must not run then.
    fn drop_open_call(&mut self) {
        if matches!(self.open, Some((_, _, OpenItem::Call { .. }))) {
            self.open = None;
        }
    }

    /// Why the user got no answer. Codex shows nothing at all for a completed response without
    /// output; an error with the code `invalid_prompt` it shows at once, without trying again.
    fn no_answer(&self, stop: &StopReason) -> Option<String> {
        // Codex does not show thinking as an answer either.
        let silent = |item: &Value| {
            item["type"] == "reasoning" || is_note(get_str(&item["content"][0], "text"))
        };
        match stop {
            stop if is_refusal(stop) => {
                let why = self.declined.as_deref().unwrap_or(NO_CATEGORY);
                Some(format!("Claude declined to answer this (stop reason: refusal, {why}). Put it another way, or switch this thread to another model."))
            }
            StopReason::EndTurn if self.output.iter().all(silent) => Some(
                "Claude ended its turn without an answer. Send the message again in other words, or switch this thread to another model.".into(),
            ),
            _ => None,
        }
    }

    fn finish(&mut self, status: &str, error: Value, usage: Option<Usage>, out: &mut Vec<Value>) {
        const ECHOED: [&str; 20] = [
            "instructions",
            "max_output_tokens",
            "max_tool_calls",
            "model",
            "parallel_tool_calls",
            "previous_response_id",
            "prompt_cache_key",
            "reasoning",
            "safety_identifier",
            "service_tier",
            "store",
            "temperature",
            "text",
            "tool_choice",
            "tools",
            "top_logprobs",
            "top_p",
            "truncation",
            "user",
            "metadata",
        ];
        let mut response = json!({
            "id": self.response_id, "object": "response", "created_at": self.created_at,
            "status": status, "background": false, "error": error,
        });
        if status == "incomplete" {
            response["incomplete_details"] = json!({"reason": "max_output_tokens"});
        }
        if status == "completed" && self.goes_on {
            // Codex then asks again in the same turn.
            response["end_turn"] = json!(false);
        }
        for key in ECHOED {
            if let Some(value) = self.request.get(key) {
                response[key] = value.clone();
            }
        }
        // A tool call that a refusal cut off leaves its place empty.
        self.output.retain(|item| !item.is_null());
        if !self.output.is_empty() {
            response["output"] = std::mem::take(&mut self.output).into();
        }
        if let Some(usage) = usage {
            let input = usage.input + usage.cache_write + usage.cache_read;
            // The Go proxy's estimate when Claude does not report the count.
            let reasoning = usage.reasoning.unwrap_or(self.reasoning_bytes as u64 / 4);
            response["usage"] = json!({
                "input_tokens": input,
                "input_tokens_details": {"cached_tokens": usage.cache_read},
                "output_tokens": usage.output,
                "output_tokens_details": {"reasoning_tokens": reasoning},
                "total_tokens": input + usage.output,
            });
        }
        self.emit(
            out,
            &format!("response.{status}"),
            json!({"response": response}),
        );
    }
}

/// For a refusal that names no category.
pub(crate) const NO_CATEGORY: &str = "no category given";

fn is_refusal(stop: &StopReason) -> bool {
    matches!(stop, StopReason::Other(reason) if reason == "refusal")
}

/// Whether a message is a note of the pool's and not the model's.
pub(crate) fn is_note(text: &str) -> bool {
    text.starts_with(NOTE)
}

pub(crate) fn other_provider_goes_on(declined: &str, why: &str) -> String {
    let other = if declined == "Claude" {
        "GPT"
    } else {
        "Claude"
    };
    format!("{declined} declined this ({why}). {other} goes on.")
}

pub(crate) fn note_item(id: &str, text: &str) -> Value {
    json!({
        "id": id, "type": "message", "status": "completed",
        "content": [output_text(&format!("{NOTE}{text}"))], "role": "assistant", "phase": "commentary",
    })
}

fn summary_text(text: &str) -> Value {
    json!({"type": "summary_text", "text": text})
}

fn output_text(text: &str) -> Value {
    json!({"type": "output_text", "annotations": [], "logprobs": [], "text": text})
}

/// The status of an item that ends now. `stop` is `None` when another block follows.
fn final_status(stop: Option<&StopReason>) -> &'static str {
    if stop == Some(&StopReason::MaxTokens) {
        "incomplete"
    } else {
        "completed"
    }
}

fn call_item(call: &Call, input: &str, status: &str) -> Value {
    let Call {
        id,
        name,
        namespace,
        kind,
    } = call;
    let mut item = match kind {
        CallKind::ToolSearch => {
            let arguments = tool_search_arguments(&json!(input));
            return json!({
                "id": format!("tsc_{id}"), "type": "tool_search_call", "status": status,
                "execution": "client", "call_id": id, "arguments": arguments,
            });
        }
        CallKind::Freeform => json!({
            "id": format!("ctc_{id}"), "type": "custom_tool_call", "status": status,
            "input": input, "call_id": id, "name": name,
        }),
        CallKind::Function => json!({
            "id": format!("fc_{id}"), "type": "function_call", "status": status,
            "arguments": input, "call_id": id, "name": name,
        }),
    };
    if let Some(namespace) = namespace {
        item["namespace"] = json!(namespace);
    }
    item
}

/// One item stands for both of Claude's blocks: the search and its results.
fn search_item(search: &OpenSearch, status: &str) -> Value {
    let input = serde_json::from_str::<Value>(&search.input).unwrap_or_default();
    let mut item = json!({
        "id": format!("ws_{}", search.id), "type": "web_search_call", "status": status,
        "action": {"type": "search", "query": get_str(&input, "query").trim()},
    });
    if let Some(results) = &search.results {
        item["results"] = results.clone();
    }
    item
}

/// Results go to the client unchanged, because Claude takes them back only that way.
fn kept_search_results(results: &Value) -> Option<Value> {
    let usable = |result: &&Value| {
        get_str(result, "type") == "web_search_tool_result_error" || !blank(get_str(result, "url"))
    };
    match results {
        Value::Object(_) => Some(results.clone()),
        Value::Array(results) => Some(results.iter().filter(usable).cloned().collect()),
        _ => None,
    }
}

/// The text inside `{"input": "..."}`, also when the output limit cut the JSON short.
fn unwrap_freeform(arguments: &str) -> String {
    if let Ok(parsed) = serde_json::from_str::<Value>(arguments) {
        return match parsed.get("input") {
            Some(Value::String(text)) => text.clone(),
            Some(other) => other.to_string(),
            None => arguments.to_string(),
        };
    }
    let partial = arguments
        .split_once("\"input\"")
        .and_then(|(_, rest)| rest.trim_start().strip_prefix(':'))
        .and_then(|rest| rest.trim_start().strip_prefix('"'));
    let Some(mut partial) = partial else {
        return arguments.to_string();
    };
    // An escape sequence, at most a surrogate pair of 12 bytes, may be cut in half.
    for _ in 0..=12 {
        if let Ok(text) = serde_json::from_str::<String>(&format!("\"{partial}\"")) {
            return text;
        }
        let Some((last, _)) = partial.char_indices().next_back() else {
            break;
        };
        partial = &partial[..last];
    }
    arguments.to_string()
}

/// Codex gives a turn up on overload codes and on any 429 that is not a usage limit, so those are
/// presented as a server error, which it retries.
fn codex_error(error: &StreamError) -> Value {
    let kind = error.kind.to_ascii_lowercase();
    let code = error
        .code
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let overloaded = matches!(code.as_str(), "server_is_overloaded" | "slow_down");
    let usage_limit = [&kind, &code]
        .iter()
        .any(|s| matches!(s.as_str(), "usage_limit_reached" | "usage_not_included"));
    let rate_limited =
        !usage_limit && (kind == "rate_limit_error" || code == "rate_limit_exceeded");

    let mut detail = error.extra.clone();
    detail.insert("type".into(), json!(error.kind));
    detail.insert("message".into(), json!(error.message));
    if let Some(code) = &error.code {
        detail.insert("code".into(), json!(code));
    }
    if overloaded || rate_limited {
        detail.insert("type".into(), json!("server_error"));
        detail.insert("code".into(), json!("internal_server_error"));
    }
    if rate_limited && !overloaded && !error.message.starts_with("upstream rate limited") {
        detail.insert(
            "message".into(),
            json!(format!(
                "upstream rate limited, retry later: {}",
                error.message
            )),
        );
    }
    Value::Object(detail)
}

// Stream translators

/// Claude Messages stream -> Codex Responses stream.
#[derive(Debug)]
pub struct ClaudeToResponses {
    reader: ClaudeReader,
    writer: ResponsesWriter,
}

impl ClaudeToResponses {
    pub fn new(request: &Value, created_at: i64) -> Result<Self> {
        Ok(Self {
            reader: ClaudeReader::default(),
            writer: ResponsesWriter::new(request, created_at)?,
        })
    }

    pub fn push(&mut self, event: &Value) -> Result<Vec<Value>> {
        translate(self.reader.read(event)?, |event| self.writer.write(event))
    }

    /// Tell the user this ahead of the answer.
    pub fn announce(&mut self, text: Option<String>) {
        self.writer.announce = text;
    }

    /// Claude declined, for a reason of this category. With `goes_on` Codex is not told of a
    /// failure but to ask again, which is for the caller to send to another model.
    pub fn declined(&mut self, category: Option<&str>, goes_on: bool) {
        self.writer.declined = category.map(String::from);
        self.writer.goes_on = goes_on;
    }

    /// Whether the response ended or failed. An upstream that closes before this was cut off.
    pub fn finished(&self) -> bool {
        self.reader.finished
    }
}

/// Codex Responses stream -> Claude Messages stream.
#[derive(Debug)]
pub struct ResponsesToClaude {
    reader: ResponsesReader,
    writer: ClaudeWriter,
}

impl ResponsesToClaude {
    pub fn new(request: &Value, shown_model: Option<String>) -> Result<Self> {
        Ok(Self {
            reader: ResponsesReader::default(),
            writer: ClaudeWriter::new(request, shown_model)?,
        })
    }

    pub fn push(&mut self, event: &Value) -> Result<Vec<Value>> {
        translate(self.reader.read(event)?, |event| self.writer.write(event))
    }

    /// Whether the response ended or failed. An upstream that closes before this was cut off.
    pub fn finished(&self) -> bool {
        self.reader.finished
    }
}

fn translate(
    events: Vec<Event>,
    mut write: impl FnMut(&Event) -> Result<Vec<Value>>,
) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for event in &events {
        out.extend(write(event)?);
    }
    Ok(out)
}

/// One payload as a server-sent event. Both protocols name the event after its `type`.
pub fn sse_frame(payload: &Value) -> String {
    format!("event: {}\ndata: {payload}\n\n", get_str(payload, "type"))
}
