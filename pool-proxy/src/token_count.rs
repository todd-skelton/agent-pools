//! Claude's token counting, `POST /v1/messages/count_tokens`.
//!
//! Anthropic counts; this module fits a client's request to what that endpoint takes. The Go
//! proxy also estimates counts for GPT models with a local tokenizer. That is not ported, and
//! [`Service::count_tokens`](crate::service::Service::count_tokens) says so to the client.
//!
//! As for `/v1/messages` here, requests are not disguised as Claude Code's: the Go proxy moves the
//! system prompt of any other client into its messages, and repairs cache breakpoints and
//! thinking signatures.

use http::{HeaderMap, HeaderValue};
use serde_json::Value;

pub const UPSTREAM_PATH: &str = "/v1/messages/count_tokens?beta=true";

const BETA_HEADER: &str = "anthropic-beta";
const CLAUDE_CODE_BETA: &str = "claude-code-20250219";
const OAUTH_BETA: &str = "oauth-2025-04-20";
const TOKEN_COUNTING_BETA: &str = "token-counting-2024-11-01";
/// Anthropic refuses the first three here, although `/v1/messages` takes them. `betas` belongs in
/// the header.
const REFUSED_FIELDS: [&str; 4] = ["metadata", "context_management", "diagnostics", "betas"];
/// Starts the system block in which Claude Code describes each single request.
const ATTRIBUTION: &str = "x-anthropic-billing-header:";

/// The request as Anthropic counts it. One that needs no change keeps its bytes.
pub fn upstream_body(raw: &[u8], body: &Value) -> Vec<u8> {
    let mut out = body.clone();
    if let Some(fields) = out.as_object_mut() {
        for field in REFUSED_FIELDS {
            fields.shift_remove(field);
        }
        let drop_system = match fields.get_mut("system") {
            Some(Value::String(text)) => is_attribution(text),
            Some(Value::Array(blocks)) => {
                let before = blocks.len();
                blocks.retain(|block| {
                    block["type"] != "text" || !block["text"].as_str().is_some_and(is_attribution)
                });
                blocks.is_empty() && before > 0
            }
            _ => false,
        };
        if drop_system {
            fields.shift_remove("system");
        }
    }
    if out == *body {
        raw.to_vec()
    } else {
        out.to_string().into_bytes()
    }
}

fn is_attribution(text: &str) -> bool {
    text.trim_start().starts_with(ATTRIBUTION)
}

/// Finish the beta header: add the body's `betas` and the one for counting, and put the sign-in's
/// beta where Claude Code has it.
pub fn set_betas(headers: &mut HeaderMap, body: &Value) {
    fn add(betas: &mut Vec<String>, beta: &str) {
        let beta = beta.trim();
        if !beta.is_empty() && !betas.iter().any(|known| known == beta) {
            betas.push(beta.into());
        }
    }
    let mut betas = Vec::new();
    for value in headers
        .get_all(BETA_HEADER)
        .iter()
        .filter_map(|value| value.to_str().ok())
    {
        value.split(',').for_each(|beta| add(&mut betas, beta));
    }
    if betas.last().is_some_and(|last| last == OAUTH_BETA) {
        betas.pop();
        let at = usize::from(betas.first().is_some_and(|first| first == CLAUDE_CODE_BETA));
        betas.insert(at, OAUTH_BETA.into());
    }
    match &body["betas"] {
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .for_each(|beta| add(&mut betas, beta)),
        Value::String(beta) => add(&mut betas, beta),
        _ => {}
    }
    add(&mut betas, TOKEN_COUNTING_BETA);
    if let Ok(value) = HeaderValue::from_str(&betas.join(",")) {
        headers.insert(BETA_HEADER, value);
    }
}

pub fn is_answer(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Value>(bytes).is_ok_and(|answer| answer["input_tokens"].is_u64())
}

/// Whether a 404 says the account lacks the model. Any other only says that counting is not
/// offered, and the model still answers messages.
pub fn names_model(kind: &str, code: Option<&str>, message: &str, model: &str) -> bool {
    let missing = |id: &str| {
        matches!(
            id.trim().to_ascii_lowercase().as_str(),
            "model_not_found" | "model_not_found_error"
        )
    };
    missing(kind)
        || code.is_some_and(missing)
        || message.to_lowercase().contains(&model.to_lowercase())
}
