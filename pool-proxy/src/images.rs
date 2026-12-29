//! Codex's image tool: `POST /v1/images/generations` and `POST /v1/images/edits`.
//!
//! The Codex backend has both endpoints, so a request goes through nearly as it came. Image models
//! are a tool of a signed-in account and on no account's model list: any name is passed on for the
//! provider to judge.
//!
//! Codex sends JSON and reads a whole answer. The Go proxy also takes multipart edits and streams;
//! neither is ported, and both are refused here instead of being sent on half understood.

use http::Method;
use serde_json::Value;

use crate::account_runtime::canonical_model;

pub const DEFAULT_MODEL: &str = "gpt-image-2";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageEndpoint {
    Generations,
    Edits,
}

impl ImageEndpoint {
    pub fn from_route(method: &Method, path: &str) -> Option<ImageEndpoint> {
        match path {
            "/v1/images/generations" if method == Method::POST => Some(ImageEndpoint::Generations),
            "/v1/images/edits" if method == Method::POST => Some(ImageEndpoint::Edits),
            _ => None,
        }
    }

    /// Below the Codex backend's base URL.
    pub fn upstream_path(self) -> &'static str {
        match self {
            ImageEndpoint::Generations => "/images/generations",
            ImageEndpoint::Edits => "/images/edits",
        }
    }
}

/// A request ready for the provider. It has no `Debug`: the body holds the user's pictures.
pub struct ImageRequest {
    pub model: String,
    pub body: Vec<u8>,
}

/// Why a request is refused before any account is asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    pub message: String,
}

pub fn prepare(
    endpoint: ImageEndpoint,
    content_type: Option<&str>,
    raw: Vec<u8>,
) -> Result<ImageRequest, Refusal> {
    let refuse = |code, message: &str| {
        Err(Refusal {
            code,
            message: message.into(),
        })
    };
    let media_type = content_type
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if media_type.starts_with("multipart/") {
        let message =
            "multipart image requests are not supported: send JSON with images[].image_url";
        return refuse("unsupported_content_type", message);
    }
    if endpoint == ImageEndpoint::Edits && media_type != "application/json" {
        return refuse(
            "unsupported_content_type",
            "an image edit must be sent as application/json",
        );
    }
    let mut body = match serde_json::from_slice::<Value>(&raw) {
        Ok(body) if body.is_object() => body,
        Ok(_) => return refuse("invalid_json", "the request body must be a JSON object"),
        Err(error) => {
            return refuse(
                "invalid_json",
                &format!("the request body is not JSON: {error}"),
            )
        }
    };
    if body["prompt"]
        .as_str()
        .is_none_or(|prompt| prompt.trim().is_empty())
    {
        return refuse("missing_prompt", "the request has no prompt");
    }
    if !matches!(body["stream"], Value::Null | Value::Bool(false)) {
        return refuse(
            "unsupported_stream",
            "streamed images are not supported: leave out stream",
        );
    }
    let model = match &body["model"] {
        Value::Null => DEFAULT_MODEL.to_string(),
        Value::String(name) => base_model(name),
        _ => return refuse("invalid_model", "the model must be a string"),
    };
    if body.get("stream").is_none() && body["model"] == model.as_str() {
        return Ok(ImageRequest { model, body: raw });
    }
    if let Some(fields) = body.as_object_mut() {
        fields.shift_remove("stream");
        fields.insert("model".into(), model.as_str().into());
    }
    Ok(ImageRequest {
        model,
        body: body.to_string().into_bytes(),
    })
}

/// The name without a provider in front (`codex/gpt-image-2`) or a suffix.
fn base_model(name: &str) -> String {
    let name = canonical_model(name);
    let base = name
        .rsplit('/')
        .next()
        .filter(|base| !base.trim().is_empty())
        .unwrap_or(name);
    match base.trim() {
        "" => DEFAULT_MODEL.into(),
        base => base.to_ascii_lowercase(),
    }
}

pub fn is_answer(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Value>(bytes).is_ok_and(|answer| answer["data"].is_array())
}
