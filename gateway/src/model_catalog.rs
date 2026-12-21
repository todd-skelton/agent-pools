//! Public model capabilities only. Account identities, credentials and probe output stay local.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub const SCHEMA: &str = "agent-pools-model-catalog/v1";
const EFFORTS: &[&str] = &[
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];
const CLAUDE_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const SELECTION_PREFIX: &str = "pool--";

/// When clients compact a pooled conversation, in tokens, by provider. Codex takes it as a
/// model's `auto_compact_token_limit` (it compacts at the smaller of that and 90% of the context
/// window); Claude Code as the model's `autoCompactWindow` (it compacts a little below it). The
/// defaults follow the providers: Codex's 272K window for OpenAI models, and Claude Code's 400K
/// for current 1M-context Claude models. The pool host overrides them in `state/install.json`
/// `autoCompactWindows`; update them there when a provider changes its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoCompact {
    pub openai: u64,
    pub anthropic: u64,
}

impl Default for AutoCompact {
    fn default() -> Self {
        Self { openai: 272_000, anthropic: 400_000 }
    }
}

impl AutoCompact {
    /// Claude Code's smallest auto-compact window.
    pub const MIN: u64 = 100_000;
    pub const MAX: u64 = 10_000_000;

    /// `{"openai": n, "anthropic": n}`; a missing or out-of-range value keeps its default.
    pub fn from_settings(value: Option<&Value>) -> Self {
        let defaults = Self::default();
        let pick = |key: &str, default: u64| {
            value
                .and_then(|v| v.get(key))
                .and_then(Value::as_u64)
                .filter(|n| (Self::MIN..=Self::MAX).contains(n))
                .unwrap_or(default)
        };
        Self { openai: pick("openai", defaults.openai), anthropic: pick("anthropic", defaults.anthropic) }
    }

    /// The window for a catalog provider (`openai`, `anthropic`).
    pub fn for_provider(&self, provider: &str) -> Option<u64> {
        match provider {
            "openai" => Some(self.openai),
            "anthropic" => Some(self.anthropic),
            _ => None,
        }
    }

    /// The window for a raw model id, by its name: `claude-*` is Anthropic's, `gpt-*` and
    /// `codex-*` OpenAI's. Any other id gets none.
    pub fn for_model_id(&self, id: &str) -> Option<u64> {
        if id.starts_with("claude-") {
            Some(self.anthropic)
        } else if id.starts_with("gpt-") || id.starts_with("codex-") {
            Some(self.openai)
        } else {
            None
        }
    }

    /// Codex's model list (`{"models": [...]}`, as `GET /v1/models?client_version=` answers
    /// it) with `auto_compact_token_limit` set on each model that has none of its own. `None`
    /// when the body is not such a list or nothing changed.
    pub fn codex_model_list(&self, body: &[u8]) -> Option<Vec<u8>> {
        let mut doc: Value = serde_json::from_slice(body).ok()?;
        let mut changed = false;
        for model in doc.get_mut("models")?.as_array_mut()? {
            let Some(entry) = model.as_object_mut() else { continue };
            if entry.get("auto_compact_token_limit").is_some_and(|v| !v.is_null()) {
                continue;
            }
            let Some(limit) = entry.get("slug").and_then(Value::as_str).and_then(|id| self.for_model_id(id)) else { continue };
            entry.insert("auto_compact_token_limit".into(), json!(limit));
            changed = true;
        }
        if changed { serde_json::to_vec(&doc).ok() } else { None }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Model {
    pub id: String,
    pub provider: String,
    pub efforts: Vec<String>,
    pub admitted_efforts: Vec<String>,
    /// When a client should compact a conversation on this model, in tokens. Only a catalog
    /// asked for with `?autoCompact=1` carries it, so clients that predate it still parse
    /// the catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact_window: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Catalog {
    pub schema: String,
    pub generated_at: Option<String>,
    pub models: Vec<Model>,
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

impl Catalog {
    pub fn empty() -> Self {
        Self {
            schema: SCHEMA.into(),
            generated_at: None,
            models: vec![],
        }
    }

    pub fn from_registry(registry: &Value) -> Self {
        let mut catalog = Self::empty();
        catalog.generated_at = registry["generatedAt"]
            .as_str()
            .filter(|s| valid_timestamp(s))
            .map(str::to_string);
        if let Some(models) = registry["models"].as_object() {
            for (id, row) in models
                .iter()
                .filter(|(_, row)| row["role"] == "current")
                .take(256)
            {
                let provider = match row["provider"].as_str() {
                    Some("codex") => "openai",
                    Some("claude") => "anthropic",
                    _ => continue,
                };
                if !valid_id(id) {
                    continue;
                }
                let levels = |key: &str| -> Vec<String> {
                    let values: BTreeSet<&str> = row[key]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect();
                    EFFORTS
                        .iter()
                        .filter(|e| values.contains(**e))
                        .map(|e| (*e).into())
                        .collect()
                };
                let efforts = levels("efforts");
                let admitted_efforts = levels("admittedEfforts")
                    .into_iter()
                    .filter(|e| efforts.contains(e))
                    .collect();
                catalog.models.push(Model {
                    id: id.clone(),
                    provider: provider.into(),
                    efforts,
                    admitted_efforts,
                    auto_compact_window: None,
                });
            }
        }
        catalog
    }

    /// Each model's auto-compact window from `policy`, by its provider.
    pub fn with_auto_compact(mut self, policy: &AutoCompact) -> Self {
        for model in &mut self.models {
            model.auto_compact_window = policy.for_provider(&model.provider);
        }
        self
    }

    /// `policy`'s window for each model the catalog gave none (one from a gateway that predates
    /// the field).
    pub fn fill_auto_compact(mut self, policy: &AutoCompact) -> Self {
        for model in &mut self.models {
            if model.auto_compact_window.is_none() {
                model.auto_compact_window = policy.for_provider(&model.provider);
            }
        }
        self
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        let mut ids = BTreeSet::new();
        if self.schema != SCHEMA
            || self.models.is_empty()
            || self.models.len() > 256
            || self
                .generated_at
                .as_ref()
                .is_some_and(|s| !valid_timestamp(s))
        {
            return Err("Invalid or empty model catalog");
        }
        for model in &self.models {
            if !valid_id(&model.id)
                || model.id.starts_with(SELECTION_PREFIX)
                || !ids.insert(&model.id)
                || !matches!(model.provider.as_str(), "openai" | "anthropic")
                || model.efforts.len() > EFFORTS.len()
                || model.efforts.iter().collect::<BTreeSet<_>>().len() != model.efforts.len()
                || model.admitted_efforts.iter().collect::<BTreeSet<_>>().len()
                    != model.admitted_efforts.len()
                || model.efforts.iter().any(|e| !EFFORTS.contains(&e.as_str()))
                || model
                    .admitted_efforts
                    .iter()
                    .any(|e| !model.efforts.contains(e))
                || model
                    .auto_compact_window
                    .is_some_and(|n| !(AutoCompact::MIN..=AutoCompact::MAX).contains(&n))
            {
                return Err("Invalid model capabilities");
            }
        }
        Ok(())
    }

    pub fn picker(&self) -> Value {
        // Explicit pairs also work when the first-party UI does not expose effort for a custom ID.
        json!({"replaceBuiltInOptions":false,"options":self.models.iter().flat_map(|m| {
            m.admitted_efforts.iter().filter(|e| CLAUDE_EFFORTS.contains(&e.as_str())).map(|e| {
                json!({"model":format!("{SELECTION_PREFIX}{}--{e}",m.id),
                    "label":format!("{} / {} / {e}", if m.provider == "openai" {"OpenAI"} else {"Anthropic"}, m.id),
                    "description":"Agent Pools: selects this provider, model and verified reasoning effort together"})
            })
        }).collect::<Vec<_>>()})
    }

    /// Add current request identity, not a stale startup persona. No account identifiers.
    /// Unknown IDs remain byte-for-byte pass-through, preserving normal Claude compatibility.
    pub fn annotate(&self, body: &mut Value) -> Result<Option<Value>, &'static str> {
        let Some(id) = body["model"].as_str().map(str::to_owned) else {
            return Ok(None);
        };
        if let Some(selection) = id.strip_prefix(SELECTION_PREFIX) {
            let (id, effort) = selection
                .rsplit_once("--")
                .ok_or("Invalid pooled model selection")?;
            let model = self
                .models
                .iter()
                .find(|m| m.id == id)
                .ok_or("Unknown pooled model selection; refresh the catalog")?;
            if !model.admitted_efforts.iter().any(|e| e == effort)
                || !CLAUDE_EFFORTS.contains(&effort)
            {
                return Err("Pooled model selection has not been verified; refresh the catalog");
            }
            let object = body.as_object_mut().ok_or("Messages must be an object")?;
            object.insert("model".into(), json!(id));
            let output = object.entry("output_config").or_insert_with(|| json!({}));
            output
                .as_object_mut()
                .ok_or("Invalid Messages output_config field")?
                .insert("effort".into(), json!(effort));
        }
        let id = body["model"].as_str().unwrap();
        let Some(model) = self.models.iter().find(|m| m.id == id) else {
            return Ok(None);
        };
        let effort = body
            .pointer("/output_config/effort")
            .map(|e| e.as_str().ok_or("Reasoning effort must be a string"))
            .transpose()?;
        if effort.is_some_and(|e| !model.efforts.contains(&e.to_string())) {
            return Err("Selected model does not support the requested effort");
        }
        let identity = json!({"provider":model.provider,"model":model.id,"requestedEffort":effort.unwrap_or("provider-default")});
        // Message Threads inherit system/tools from creation. Model and output_config
        // are fixed for that thread; changing them requires a new full-history create.
        if body.pointer("/thread/type").and_then(Value::as_str) == Some("continue") {
            return Ok(Some(identity));
        }
        let instruction = format!(
            "Runtime identity supplied by Agent Pools for this request: provider={}, model={}, requested reasoning effort={}. The host/tool runtime is Claude Code, not the model provider. Report these values when asked; do not infer your identity from earlier turns. Account selection remains private. A requested effort of provider-default does not establish the effective effort.",
            model.provider,
            model.id,
            effort.unwrap_or("provider-default")
        );
        let block = json!({"type":"text","text":instruction});
        let system = body
            .as_object_mut()
            .ok_or("Messages must be an object")?
            .entry("system")
            .or_insert_with(|| json!([]));
        match system {
            Value::String(text) => *system = json!([{"type":"text","text":text}, block]),
            Value::Array(blocks) => blocks.push(block),
            _ => return Err("Invalid Messages system field"),
        }
        Ok(Some(identity))
    }
}

fn valid_timestamp(value: &str) -> bool {
    value.len() <= 40
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || b"TtZz:+-.".contains(&b))
        && pool_core::js::date_parse_value(Some(&json!(value))).is_finite()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn registry() -> Value {
        json!({"models":{"gpt-fixture":{"role":"current","provider":"codex","efforts":["low","high"],"admittedEfforts":["low","ultra"],"accounts":["private@example.test"],"token":"secret"},
            "claude-fixture":{"role":"current","provider":"claude","efforts":["medium"],"admittedEfforts":["medium"]},
            "../unsafe":{"role":"current","provider":"codex","efforts":["low"]}}})
    }
    #[test]
    fn only_current_models_are_registered_even_when_other_versions_are_admitted() {
        let catalog = Catalog::from_registry(&json!({"models":{
            "claude-fable-5-1":{"role":"historical","provider":"claude","efforts":["high"],"admittedEfforts":["high"]},
            "claude-fable-5-2":{"role":"current","provider":"claude","efforts":["high"],"admittedEfforts":["high"]},
            "claude-fable-5-3":{"role":"candidate","provider":"claude","efforts":["high"],"admittedEfforts":["high"]},
            "gpt-6.1-sol":{"role":"historical","provider":"codex","efforts":["high"],"admittedEfforts":["high"]},
            "gpt-6.2-sol":{"role":"current","provider":"codex","efforts":["high"],"admittedEfforts":["high"]},
            "unclassified":{"provider":"codex","efforts":["high"],"admittedEfforts":["high"]}
        }}));
        catalog.validate().unwrap();
        assert_eq!(
            catalog.models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["claude-fable-5-2", "gpt-6.2-sol"]
        );
        assert_eq!(catalog.picker()["options"].as_array().unwrap().len(), 2);
        let mut old = json!({"model":"pool--claude-fable-5-1--high"});
        assert!(catalog.annotate(&mut old).is_err());
        let mut pinned = json!({"model":"claude-fable-5-1"});
        let original = pinned.clone();
        assert!(catalog.annotate(&mut pinned).unwrap().is_none());
        assert_eq!(pinned, original);
    }
    #[test]
    fn projection_is_bounded_and_excludes_private_registry_fields() {
        let c = Catalog::from_registry(&registry());
        c.validate().unwrap();
        let text = serde_json::to_string(&c).unwrap();
        assert!(!text.contains("secret") && !text.contains("private@") && !text.contains("unsafe"));
        assert_eq!(c.models.len(), 2);
        assert_eq!(
            c.models
                .iter()
                .find(|m| m.id == "gpt-fixture")
                .unwrap()
                .admitted_efforts,
            ["low"]
        );
        assert_eq!(c.picker()["options"].as_array().unwrap().len(), 2);
        let mut duplicate = c.clone();
        duplicate.models.push(c.models[0].clone());
        assert!(duplicate.validate().is_err());
        let mut malformed = c;
        malformed.generated_at = Some("private registry text".into());
        assert!(malformed.validate().is_err());
        assert!(
            Catalog::from_registry(&json!({"generatedAt":"private registry text"}))
                .generated_at
                .is_none()
        );
    }
    #[test]
    fn identity_tracks_each_request_and_preserves_tools_and_reasoning() {
        let c = Catalog::from_registry(&registry());
        let mut body = json!({"model":"gpt-fixture","system":"original","messages":[{"role":"assistant","content":[{"type":"thinking","signature":"opaque"}]}],"output_config":{"effort":"high"}});
        let before = body["messages"].clone();
        assert_eq!(
            c.annotate(&mut body).unwrap().unwrap()["provider"],
            "openai"
        );
        assert_eq!(body["messages"], before);
        assert_eq!(body["system"][0]["text"], "original");
        body["output_config"]["effort"] = json!("ultra");
        assert!(c.annotate(&mut body).is_err());
        body["output_config"]["effort"] = json!(true);
        assert!(c.annotate(&mut body).is_err());
        let mut unknown = json!({"model":"unknown","system":"untouched"});
        let before = unknown.clone();
        assert!(c.annotate(&mut unknown).unwrap().is_none());
        assert_eq!(unknown, before);
    }

    #[test]
    fn thread_continuations_inherit_identity_without_mutating_create_only_fields() {
        let c = Catalog::from_registry(&registry());
        let mut body = json!({"model":"pool--claude-fixture--medium",
            "thread":{"type":"continue","previous_message_id":"msg_fixture"},
            "cache_control":{"type":"ephemeral"},
            "messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"tool_fixture","content":"done"}]}]});
        let before = body.clone();
        let identity = c.annotate(&mut body).unwrap().unwrap();
        assert_eq!(identity["requestedEffort"], "medium");
        assert_eq!(body["model"], "claude-fixture");
        assert_eq!(body["output_config"]["effort"], "medium");
        assert!(body.get("system").is_none());
        assert!(body.get("tools").is_none());
        for key in ["thread", "cache_control", "messages"] {
            assert_eq!(body[key], before[key]);
        }
        let mut create = json!({"model":"pool--claude-fixture--medium","thread":{"type":"create"}});
        c.annotate(&mut create).unwrap();
        assert!(create["system"][0]["text"].as_str().unwrap().contains("claude-fixture"));
    }

    #[test]
    fn picker_pairs_resolve_to_real_models_and_efforts_without_faking_capabilities() {
        let c = Catalog::from_registry(&registry());
        for option in c.picker()["options"].as_array().unwrap() {
            assert!(option.get("behavesAs").is_none());
            let mut body = json!({"model":option["model"],"output_config":{"effort":"ultra","format":{"type":"json_schema"}},"messages":[]});
            let identity = c.annotate(&mut body).unwrap().unwrap();
            assert_eq!(body["model"], identity["model"]);
            assert_eq!(body["output_config"]["effort"], identity["requestedEffort"]);
            assert_eq!(body["output_config"]["format"]["type"], "json_schema");
            assert!(
                !body["model"]
                    .as_str()
                    .unwrap()
                    .starts_with(SELECTION_PREFIX)
            );
        }
        for id in [
            "pool--gpt-fixture--high",
            "pool--unknown--low",
            "pool--gpt-fixture--ultra",
            "pool--malformed",
        ] {
            assert!(c.annotate(&mut json!({"model":id})).is_err());
        }
    }

    #[test]
    fn auto_compact_defaults_follow_the_providers_and_settings_override_them() {
        let defaults = AutoCompact::default();
        assert_eq!((defaults.openai, defaults.anthropic), (272_000, 400_000));
        assert_eq!(AutoCompact::from_settings(None), defaults);
        let set = AutoCompact::from_settings(Some(&json!({"openai":300000,"anthropic":500000})));
        assert_eq!((set.openai, set.anthropic), (300_000, 500_000));
        // A value Claude Code would refuse, or one that is not a count, keeps its default.
        let bad = AutoCompact::from_settings(Some(&json!({"openai":50000,"anthropic":"1M"})));
        assert_eq!(bad, defaults);
        assert_eq!(defaults.for_model_id("claude-opus-5-5"), Some(400_000));
        assert_eq!(defaults.for_model_id("gpt-6.2-sol"), Some(272_000));
        assert_eq!(defaults.for_model_id("codex-auto-review"), Some(272_000));
        assert_eq!(defaults.for_model_id("gemini-3-pro"), None);
    }

    #[test]
    fn codex_model_list_gains_a_limit_only_where_the_model_has_none() {
        let list = json!({"models":[
            {"slug":"gpt-6.3-astra","context_window":272000,"auto_compact_token_limit":null},
            {"slug":"claude-opus-5-5","context_window":1000000},
            {"slug":"gpt-7-test","auto_compact_token_limit":123456},
            {"slug":"gemini-3-pro","auto_compact_token_limit":null}
        ],"etag":"kept"});
        let out: Value = serde_json::from_slice(&AutoCompact::default().codex_model_list(&serde_json::to_vec(&list).unwrap()).unwrap()).unwrap();
        assert_eq!(out["models"][0]["auto_compact_token_limit"], 272000);
        assert_eq!(out["models"][1]["auto_compact_token_limit"], 400000);
        assert_eq!(out["models"][2]["auto_compact_token_limit"], 123456);
        assert!(out["models"][3]["auto_compact_token_limit"].is_null());
        assert_eq!(out["etag"], "kept");
        assert_eq!(out["models"][1]["context_window"], 1000000);
        // Nothing to change, or not a Codex list: left as it came.
        assert!(AutoCompact::default().codex_model_list(&serde_json::to_vec(&out).unwrap()).is_none());
        assert!(AutoCompact::default().codex_model_list(br#"{"data":[{"id":"gpt-6.3-astra"}]}"#).is_none());
        assert!(AutoCompact::default().codex_model_list(b"not json").is_none());
    }

    #[test]
    fn catalog_windows_are_serialized_only_when_asked_for() {
        let plain = Catalog::from_registry(&registry());
        assert!(!serde_json::to_string(&plain).unwrap().contains("autoCompactWindow"));
        let windows = plain.clone().with_auto_compact(&AutoCompact::default());
        windows.validate().unwrap();
        let text = serde_json::to_string(&windows).unwrap();
        let parsed: Catalog = serde_json::from_str(&text).unwrap();
        let by_id = |id: &str| parsed.models.iter().find(|m| m.id == id).unwrap().auto_compact_window;
        assert_eq!(by_id("gpt-fixture"), Some(272_000));
        assert_eq!(by_id("claude-fixture"), Some(400_000));
        // A catalog from a gateway that predates the windows gets the defaults; one with its
        // own keeps them.
        let filled = plain.fill_auto_compact(&AutoCompact { openai: 111_111, anthropic: 222_222 });
        assert_eq!(filled.models.iter().find(|m| m.id == "gpt-fixture").unwrap().auto_compact_window, Some(111_111));
        assert_eq!(parsed.fill_auto_compact(&AutoCompact { openai: 111_111, anthropic: 222_222 }).models, windows.models);
        let mut too_small = windows;
        too_small.models[0].auto_compact_window = Some(1_000);
        assert!(too_small.validate().is_err());
    }
}
