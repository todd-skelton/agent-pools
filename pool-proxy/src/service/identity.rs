//! The section that tells a model which model and effort its client asked for, so that it can say
//! what it is.
//!
//! As in the Go proxy, every `/v1/responses` request with a base prompt gets it, whichever client
//! sent it and whichever provider serves it. Its values come from the request: they do not prove
//! what the provider ran.

use serde_json::Value;

use super::Call;

/// Marks a prompt that has the section. The heading alone does not: base prompts mention it.
const OPENING: &str =
    "# Runtime identity\n\nThis request was routed through the account pool for model `";
const CLOSING: &str =
    ". When asked what model you are, report exactly these values; the session log is the audit record.";
/// The longest model or effort that is copied into a prompt.
const MAX_VALUE: usize = 64;

impl Call {
    /// Append the section to the base prompt. A request without one keeps its bytes.
    pub(super) fn add_runtime_identity(&mut self) {
        let Some(section) = section(&self.body) else {
            return;
        };
        let Some(prompt) = base_prompt(&mut self.body).filter(|prompt| !prompt.contains(OPENING))
        else {
            return;
        };
        prompt.push_str("\n\n");
        prompt.push_str(&section);
        self.raw = self.body.to_string().into_bytes();
    }
}

/// Give the section the body's model and effort as they are now, and add `note` to the prompt.
pub(super) fn renew(body: &mut Value, note: &str) {
    let section = section(body);
    let Some(prompt) = base_prompt(body) else {
        body["instructions"] = note.into();
        return;
    };
    let told = prompt.rfind(OPENING).and_then(|start| {
        let end = start + prompt[start..].find(CLOSING)? + CLOSING.len();
        Some(start..end)
    });
    if let (Some(told), Some(section)) = (told, section) {
        prompt.replace_range(told, &section);
    }
    prompt.push_str("\n\n");
    prompt.push_str(note);
}

fn section(body: &Value) -> Option<String> {
    let model = identifier(&body["model"])?;
    let effort = identifier(&body["reasoning"]["effort"]);
    let effort = effort
        .map(|effort| format!(" at reasoning effort `{effort}`"))
        .unwrap_or_default();
    Some(format!("{OPENING}{model}`{effort}{CLOSING}"))
}

/// The client's value, unless it could carry anything but a name into the prompt.
fn identifier(value: &Value) -> Option<&str> {
    let text = value.as_str()?.trim();
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./:()+".contains(c);
    (!text.is_empty() && text.len() <= MAX_VALUE && text.chars().all(plain)).then_some(text)
}

/// `instructions`, or without any the first developer message with text, where Codex puts the
/// prompt for some models.
fn base_prompt(body: &mut Value) -> Option<&mut String> {
    let fields = body.as_object_mut()?;
    if fields
        .get("instructions")
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty())
    {
        return written(fields.get_mut("instructions")?);
    }
    let mut messages = fields
        .get_mut("input")?
        .as_array_mut()?
        .iter_mut()
        .filter(|item| is_developer_message(item));
    messages.find_map(|message| match message.get_mut("content")? {
        Value::Array(parts) => {
            let mut texts = parts
                .iter_mut()
                .rev()
                .filter(|part| part["type"] == "input_text");
            texts.find_map(|part| written(part.get_mut("text")?))
        }
        content => written(content),
    })
}

fn is_developer_message(item: &Value) -> bool {
    let role = item["role"].as_str().unwrap_or_default().trim();
    item["type"] == "message"
        && ["developer", "system"]
            .iter()
            .any(|name| role.eq_ignore_ascii_case(name))
}

/// A text that is not blank.
fn written(value: &mut Value) -> Option<&mut String> {
    match value {
        Value::String(text) if !text.trim().is_empty() => Some(text),
        _ => None,
    }
}
