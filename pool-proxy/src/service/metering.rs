//! One [`UsageRecord`] for every attempt that reaches an account.
//!
//! A [`Meter`] starts just before a request is sent and records once, before the client can see
//! how the attempt ended. A client that leaves drops the meter, which records too, except when a
//! GPT answer had begun: the Go proxy has no record of those either.
//!
//! Where it knowingly differs from the Go proxy: an answer that breaks off is a 500 for both
//! providers, where Go has a 408 for some of GPT's.

use std::sync::Arc;

use http::HeaderMap;
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use serde_json::Value;

use super::{refusal, Call, Failed, Operation, Picked, Protocol, Shared};
use crate::account_runtime::SessionIdentity;
use crate::usage::{merge_usage, TokenUsage, UsageRecord};

const HANDOFF_ENDPOINT: &str = "native-compaction-handoff";
/// The model of an image tool that names none.
const IMAGE_MODEL: &str = "gpt-image-2";
/// For a failure without a status, such as an unreachable provider.
const NO_STATUS: u16 = 500;
const CLIENT_LEFT: u16 = 499;

/// Who asked, for the records of everything that is sent for it.
pub(super) struct Asker {
    /// Method and path.
    endpoint: String,
    user_agent: String,
    request_id: String,
    session: Option<String>,
    parent_session: Option<String>,
}

impl Asker {
    pub(super) fn new(
        endpoint: String,
        headers: &HeaderMap,
        session: Option<&SessionIdentity>,
    ) -> Arc<Asker> {
        let user_agent = headers
            .get("user-agent")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .into();
        let parent = session.and_then(|session| {
            session
                .parent
                .clone()
                .filter(|parent| is_parent(&session.id, parent))
        });
        let mut random = [0; 4];
        // Without randomness all zeros, as in Go: the id only groups a request's records.
        let _ = SystemRandom::new().fill(&mut random);
        Arc::new(Asker {
            endpoint,
            user_agent,
            request_id: format!("{:08x}", u32::from_be_bytes(random)),
            session: session.map(|session| session.id.clone()),
            parent_session: parent,
        })
    }

    /// The same client, for the summary of a checkpoint it was given.
    pub(super) fn for_handoff(&self) -> Arc<Asker> {
        Arc::new(Asker {
            endpoint: HANDOFF_ENDPOINT.into(),
            user_agent: self.user_agent.clone(),
            request_id: String::new(),
            session: self.session.clone(),
            parent_session: self.parent_session.clone(),
        })
    }

    pub(super) fn route(&self) -> &str {
        &self.endpoint
    }

    pub(super) fn request_id(&self) -> &str {
        &self.request_id
    }
}

/// Whether a session's `parent` is one, and not another kind of name for the same session.
fn is_parent(session: &str, parent: &str) -> bool {
    let kind = |id: &str| id.split_once(':').map(|(kind, _)| kind.to_string());
    !parent.is_empty()
        && session != parent
        && (session.contains(":agent:")
            || (kind(session) == kind(parent) && kind(session).is_none_or(|kind| !kind.is_empty())))
}

/// Records one attempt, once. Empty when nothing is to be recorded or it already is.
pub(super) struct Meter(Option<Box<Open>>);

struct Open {
    shared: Arc<Shared>,
    from: Protocol,
    /// What is known of the attempt so far.
    record: UsageRecord,
    /// Whether the provider began to answer.
    answered: bool,
    /// What a Claude stream has said of its usage.
    seen: Value,
    image_model: String,
}

impl Meter {
    /// Call it when nothing but sending is left: a request refused here is no attempt.
    pub(super) fn start(
        shared: &Arc<Shared>,
        call: &Call,
        picked: &Picked,
        effort: Option<String>,
    ) -> Meter {
        if shared.usage.get().is_none() || call.operation == Operation::CountTokens {
            return Meter(None);
        }
        let tier = call.body["service_tier"]
            .as_str()
            .map(str::trim)
            .filter(|tier| !tier.is_empty());
        let tools = call.body["tools"].as_array().into_iter().flatten();
        let image_model = tools
            .filter(|tool| tool["type"] == "image_generation")
            .find_map(|tool| tool["model"].as_str());
        let asker = &call.asker;
        let record = UsageRecord {
            requested_at: shared.clock.now(),
            provider: picked.provider.provider().into(),
            auth_index: picked.auth_index.clone(),
            model: call.query.model.clone(),
            endpoint: asker.endpoint.clone(),
            user_agent: asker.user_agent.clone(),
            request_id: asker.request_id.clone(),
            session: asker.session.clone(),
            parent_session: asker.parent_session.clone(),
            reasoning_effort: effort,
            service_tier: Some(tier.unwrap_or("auto").into()),
            ..UsageRecord::default()
        };
        Meter(Some(Box::new(Open {
            shared: shared.clone(),
            from: picked.provider,
            record,
            answered: false,
            seen: Value::Null,
            image_model: image_model.unwrap_or(IMAGE_MODEL).into(),
        })))
    }

    /// The provider's status and headers are here.
    pub(super) fn answered(&mut self, headers: &HeaderMap) {
        if let Some(open) = &mut self.0 {
            open.answered = true;
            open.record.response_headers = headers.clone();
        }
    }

    /// An event of the provider's stream. The last one ends the attempt.
    pub(super) fn observe(&mut self, event: &Value) {
        let Some(open) = &mut self.0 else { return };
        match (open.from, event["type"].as_str().unwrap_or_default()) {
            (Protocol::Claude, "message_start") => {
                merge_usage(&mut open.seen, &event["message"]["usage"])
            }
            (Protocol::Claude, "content_block_start") => {
                let block = &event["content_block"];
                if block["type"] == "fallback" {
                    let category = block["trigger"]["category"].as_str();
                    open.record.refusal = Some(refusal::recorded(category));
                    open.record.served_by = block["to"]["model"].as_str().map(String::from);
                }
            }
            (Protocol::Claude, "message_delta") => {
                merge_usage(&mut open.seen, &event["usage"]);
                if let Some(model) = refusal::served_by(event) {
                    open.record.served_by = Some(model.into());
                }
                if let Some(category) = refusal::claude_refusal(event) {
                    open.record.refusal = Some(refusal::recorded(category));
                    open.record.served_by = None;
                }
            }
            (Protocol::Claude, "message_stop") => {
                let tokens = TokenUsage::claude(&open.seen);
                self.end(None, tokens);
            }
            (Protocol::Codex, "response.completed" | "response.incomplete") => {
                let response = &event["response"];
                let tier = [&response["service_tier"], &event["service_tier"]]
                    .into_iter()
                    .find_map(Value::as_str);
                open.record.response_service_tier = tier.map(String::from);
                let drawn = TokenUsage::codex(&response["tool_usage"]["image_gen"]);
                let image = (drawn != TokenUsage::default()).then(|| UsageRecord {
                    model: open.image_model.clone(),
                    tokens: drawn,
                    ..open.record.clone()
                });
                let shared = open.shared.clone();
                self.end(None, TokenUsage::codex(&response["usage"]));
                if let Some(image) = image {
                    push(&shared, image);
                }
            }
            _ => {}
        }
    }

    /// A whole answer that is not a stream.
    pub(super) fn finished(&mut self, answer: &[u8]) {
        /// The rest, which can be many megabytes of pictures, is not kept.
        #[derive(Default, Deserialize)]
        struct Answer {
            #[serde(default)]
            usage: Value,
            #[serde(default)]
            stop_reason: Value,
            #[serde(default)]
            stop_details: Value,
        }
        let Some(open) = &mut self.0 else { return };
        let Answer {
            usage,
            stop_reason,
            stop_details,
        } = serde_json::from_slice(answer).unwrap_or_default();
        if open.from == Protocol::Claude && stop_reason == "refusal" {
            open.record.refusal = Some(refusal::recorded(stop_details["category"].as_str()));
        }
        let tokens = match open.from {
            Protocol::Claude => TokenUsage::claude(&usage),
            Protocol::Codex => TokenUsage::codex(&usage),
        };
        self.end(None, tokens);
    }

    /// Record the failure, and hand it on.
    pub(super) fn failed(&mut self, failed: Failed) -> Failed {
        let status = failed.failure.error.http_status;
        if let (Some(open), Some(code)) = (&mut self.0, refusal::openai_refusal(&failed.error)) {
            open.record.refusal = Some(code.into());
        }
        self.end_early(if status == 0 { NO_STATUS } else { status });
        failed
    }

    /// What Claude had used until then counts. GPT tells only at the end.
    fn end_early(&mut self, status: u16) {
        let Some(open) = &self.0 else { return };
        let tokens = TokenUsage::claude(&open.seen);
        self.end(Some(status), tokens);
    }

    fn end(&mut self, failure: Option<u16>, tokens: TokenUsage) {
        if let Some(open) = self.0.take() {
            push(
                &open.shared,
                UsageRecord {
                    failure,
                    tokens,
                    ..open.record
                },
            );
        }
    }
}

impl Drop for Meter {
    fn drop(&mut self) {
        if self
            .0
            .as_ref()
            .is_some_and(|open| !open.answered || open.from == Protocol::Claude)
        {
            self.end_early(CLIENT_LEFT);
        }
    }
}

fn push(shared: &Shared, mut record: UsageRecord) {
    let now = shared.clock.now();
    record.latency = (now - record.requested_at).max(0);
    if let Some(queue) = shared.usage.get() {
        queue.push(&record, now);
    }
}

/// How hard the model is asked to think, from the body its provider gets.
pub(super) fn effort(of: Protocol, body: &Value) -> Option<String> {
    let text = |value: &Value| {
        value
            .as_str()
            .map(|text| text.trim().to_lowercase())
            .filter(|text| !text.is_empty())
    };
    if of == Protocol::Codex {
        // Codex can change the effort in the middle of a conversation.
        let items = body["input"].as_array().into_iter().flatten().rev();
        let mut updates = items.filter(|item| item["type"] == "configuration_update");
        return updates
            .find_map(|item| text(&item["reasoning"]["effort"]))
            .or_else(|| text(&body["reasoning"]["effort"]));
    }
    let thinking = &body["thinking"];
    let kind = thinking["type"].as_str().unwrap_or_default();
    let level = match (kind, thinking["budget_tokens"].as_i64()) {
        ("disabled", _) => "none",
        ("adaptive" | "auto", _) => return text(&body["output_config"]["effort"]),
        (_, Some(0)) => "none",
        (_, Some(-1)) => "auto",
        (_, Some(..-1)) => return None,
        (_, Some(..=512)) => "minimal",
        (_, Some(..=1024)) => "low",
        (_, Some(..=8192)) => "medium",
        (_, Some(..=24576)) => "high",
        (_, Some(_)) => "xhigh",
        ("enabled", None) => "auto",
        _ => return None,
    };
    Some(level.into())
}
