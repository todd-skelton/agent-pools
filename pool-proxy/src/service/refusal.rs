//! What happens after a model declines a request of Codex's, so that its turn and its goal go on.
//!
//! - Claude first falls back by itself, inside the same answer: `fallbacks: "default"`, as
//!   Anthropic documents it. Claude Code does that on its own, so only Codex's requests get it.
//! - What is still declined goes to a model of the other provider, once. That model has its own
//!   safeguards, and its refusal is final. The session stays there for [`STAY`], so
//!   that the model that declined is not asked the same with every request.
//! - Only a category in [`MOVES`] moves. The others, among them `general_harms`,
//!   `reasoning_extraction` and OpenAI's `misalignment_policy_violation`, stop the turn.
//! - Only callers that quota fallback may move are moved, for the same reason: their conversation
//!   reaches the other provider.
//!
//! A refusal in the middle of an answer cannot be taken back. Codex is then told that the turn is
//! not over (`end_turn: false`), and its next request moves.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use super::quota_fallback::Reason;
use super::{ApiError, Call, Failed, Operation, Protocol, Service, Shared, Stays, Transport};
use crate::account_runtime::Millis;
use crate::translation::{note_item, other_provider_goes_on, NO_CATEGORY};

pub(super) const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
/// How long a session stays away from the model that declined. After that it is asked again, since
/// a compaction may have taken out what it declined.
const STAY: Millis = 6 * 3600 * 1000;
/// Claude's categories, and OpenAI's error codes, for which another model may be asked.
const MOVES: [&str; 6] = [
    "cyber",
    "cryptanalysis",
    "bio",
    "frontier_llm",
    "cyber_policy",
    "bio_policy",
];
const OPENAI_REFUSALS: [&str; 3] = [
    "cyber_policy",
    "bio_policy",
    "misalignment_policy_violation",
];

/// The sessions a model has declined, and when.
#[derive(Default)]
pub(super) struct Declined(BTreeMap<String, Millis>);

/// Whether Anthropic has a fallback for the model.
pub(super) fn can_fall_back(model: &str) -> bool {
    ["claude-fable-5", "claude-opus-5", "claude-sonnet-5-"]
        .iter()
        .any(|family| model.starts_with(family))
}

/// The category of the refusal a Claude stream's event reports; `Some(None)` when it names none.
pub(super) fn claude_refusal(event: &Value) -> Option<Option<&str>> {
    let delta = &event["delta"];
    (event["type"] == "message_delta" && delta["stop_reason"] == "refusal")
        .then(|| delta["stop_details"]["category"].as_str())
}

/// OpenAI's code when the failure is a refusal.
pub(super) fn openai_refusal(error: &ApiError) -> Option<&str> {
    let code = error.detail.code.as_deref()?;
    OPENAI_REFUSALS.contains(&code).then_some(code)
}

/// The model that answered in the place of the one that was asked, from an event's usage.
pub(super) fn served_by(event: &Value) -> Option<&str> {
    let attempts = event["usage"]["iterations"].as_array()?;
    let last = attempts.iter().rev();
    last.filter(|attempt| attempt["type"] == "fallback_message")
        .find_map(|attempt| attempt["model"].as_str())
}

fn may_move(category: Option<&str>) -> bool {
    category.is_none_or(|category| MOVES.contains(&category))
}

impl Shared {
    /// Note that the model declined. Whether the session's next request goes to another one.
    pub(super) fn decline(&self, key: Option<&str>, category: Option<&str>) -> bool {
        let Some(key) = key.filter(|_| may_move(category)) else {
            return false;
        };
        let now = self.clock.now();
        let mut declined = self.declined();
        declined.0.retain(|_, since| now - *since < STAY);
        declined.0.insert(key.into(), now);
        true
    }
}

impl Call {
    /// What a refusal of this call is remembered under. `None` when it may not move.
    pub(super) fn refusal_key(&self, callers: Option<&super::QuotaFallback>) -> Option<String> {
        let caller = self.caller.as_ref()?.own();
        let movable = self.operation == Operation::Generate
            && self.selected.is_none()
            && self.is_from_codex()
            && !self.leaves_its_model()
            && callers?.callers.contains(caller);
        let session = self.query.session.as_ref().filter(|_| movable)?;
        Some(format!("{caller} {} {}", session.id, self.query.model))
    }
}

impl<T: Transport> Service<T> {
    pub(super) fn refusal_key(&self, call: &Call) -> Option<String> {
        call.refusal_key(self.config.quota_fallback.as_ref())
    }

    /// Whether the session's model has lately declined.
    pub(super) fn was_declined(&self, call: &Call) -> bool {
        let Some(key) = self.refusal_key(call) else {
            return false;
        };
        let now = self.shared.clock.now();
        let since = self.shared.declined().0.get(&key).copied();
        since.is_some_and(|since| now - since < STAY)
    }

    /// The call for the other provider's model. `category` when this very request was declined,
    /// and the user has not been told.
    pub(super) fn second_opinion(
        &self,
        call: &Call,
        category: Option<&str>,
    ) -> Result<Call, ApiError> {
        let mut moved = self.moved(call, Reason::Declined).map_err(|why| {
            let why = match why {
                Stays::Because(why) => why,
                Stays::Partial => "it holds only the end of its conversation".into(),
            };
            let model = &call.query.model;
            let message = format!("{model} declined this, and it could not go to another model: {why}. Put it another way, or switch this thread to another model.");
            ApiError::new(call.client, 400, "invalid_prompt", message)
        })?;
        moved.announce = category.map(|why| other_provider_goes_on("GPT", why));
        Ok(moved)
    }

    /// Claude would not summarize the conversation, and quoting it would not change that.
    pub(super) fn declined_summary(&self, call: &Call) -> Option<Failed> {
        self.was_declined(call).then(|| {
            Failed::request(ApiError::new(
                call.client,
                400,
                "invalid_prompt",
                "Claude declined to summarize this conversation",
            ))
        })
    }
}

/// How an answer of GPT's that was declined half-way ends for Codex, which then asks again.
pub(super) fn unfinished(response_id: &str, category: &str, sequence: u64) -> Vec<Value> {
    let text = other_provider_goes_on("GPT", category);
    let item = note_item(&format!("msg_{response_id}_declined"), &text);
    // Past any index the answer has used.
    let index = 1_000_000;
    vec![
        json!({"type": "response.output_item.added", "sequence_number": sequence + 1, "output_index": index, "item": item}),
        json!({"type": "response.output_item.done", "sequence_number": sequence + 2, "output_index": index, "item": item}),
        json!({"type": "response.completed", "sequence_number": sequence + 3, "response": {
            "id": response_id, "object": "response", "status": "completed", "end_turn": false, "output": [],
        }}),
    ]
}

/// A refusal's category as a record has it.
pub(super) fn recorded(category: Option<&str>) -> String {
    category.unwrap_or(NO_CATEGORY).into()
}

/// Only GPT's answers, which pass through as they came, are ended here.
pub(super) fn ends_unfinished(from: Protocol, client: Protocol) -> bool {
    from == Protocol::Codex && client == Protocol::Codex
}
