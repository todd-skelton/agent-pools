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

/// `gpt-6.3-astra` is family `gpt-astra` at version `6.3`; `claude-opus-5-5` is `claude-opus`
/// at `5-5`. An id without a numeric part has no version.
pub fn family(id: &str) -> (String, String) {
    let numeric = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    let (version, name): (Vec<&str>, Vec<&str>) = id.split('-').partition(|t| numeric(t));
    (name.join("-"), version.join("-"))
}

/// Which model families clients show in their pickers and subagent lists (`install.json`
/// `visibleModelFamilies`, such as `["gpt-astra", "claude-opus", "claude-fable"]`). Only the
/// current version of a listed family is shown, so a promoted version replaces its predecessor
/// without a settings change. Every other model stays usable by name: it is hidden from the
/// lists, never refused. Without the setting every model is shown.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Visibility {
    families: Option<BTreeSet<String>>,
}

impl Visibility {
    /// An array of family names; anything else, or an empty array, shows every model.
    pub fn from_settings(value: Option<&Value>) -> Self {
        let families: Option<BTreeSet<String>> = value.and_then(Value::as_array).map(|list| {
            list.iter().filter_map(Value::as_str).filter(|f| valid_id(f)).map(str::to_string).collect()
        });
        Self { families: families.filter(|f| !f.is_empty()) }
    }

    pub fn families<I: IntoIterator<Item = S>, S: Into<String>>(families: I) -> Self {
        let families: BTreeSet<String> = families.into_iter().map(Into::into).collect();
        Self { families: (!families.is_empty()).then_some(families) }
    }

    /// Whether a model's family is shown.
    pub fn shows(&self, id: &str) -> bool {
        self.families.as_ref().is_none_or(|f| f.contains(&family(id).0))
    }
}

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
    /// Kept out of pickers and subagent lists (the pool's `visibleModelFamilies`), though still
    /// usable by name. Only a catalog asked for with `?visibility=1` carries it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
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
                    hidden: false,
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

    /// Each model hidden unless `visibility` shows its family. A policy that would hide every
    /// model is ignored, so a misspelled family never empties the pickers.
    pub fn with_visibility(mut self, visibility: &Visibility) -> Self {
        if self.models.iter().any(|m| visibility.shows(&m.id)) {
            for model in &mut self.models {
                model.hidden = !visibility.shows(&model.id);
            }
        }
        self
    }

    /// The models pickers and subagent lists show.
    pub fn shown(&self) -> impl Iterator<Item = &Model> {
        self.models.iter().filter(|m| !m.hidden)
    }

    /// Whether a visibility policy is in force (some current model is hidden).
    pub fn hides_any(&self) -> bool {
        self.models.iter().any(|m| m.hidden)
    }

    /// Whether Codex should list `slug`: a current model this catalog shows. Older versions and
    /// models the pool does not count as current (image, review) are hidden, never removed.
    pub fn lists(&self, slug: &str) -> bool {
        !self.hides_any() || self.shown().any(|m| m.id == slug && !m.admitted_efforts.is_empty())
    }

    /// Codex's model list (`{"models": [...]}`) with each entry's `visibility` set to whether
    /// this catalog lists it. `None` when no policy is in force, the body is not such a list,
    /// or nothing changed.
    pub fn codex_visibility(&self, body: &[u8]) -> Option<Vec<u8>> {
        if !self.hides_any() {
            return None;
        }
        let mut doc: Value = serde_json::from_slice(body).ok()?;
        let mut changed = false;
        for model in doc.get_mut("models")?.as_array_mut()? {
            let Some(entry) = model.as_object_mut() else { continue };
            let Some(slug) = entry.get("slug").and_then(Value::as_str) else { continue };
            let want = if self.lists(slug) { "list" } else { "hide" };
            if entry.get("visibility").and_then(Value::as_str) != Some(want) {
                entry.insert("visibility".into(), json!(want));
                changed = true;
            }
        }
        if changed { serde_json::to_vec(&doc).ok() } else { None }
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
        json!({"replaceBuiltInOptions":false,"options":self.shown().flat_map(|m| {
            m.admitted_efforts.iter().filter(|e| CLAUDE_EFFORTS.contains(&e.as_str())).map(|e| {
                json!({"model":format!("{SELECTION_PREFIX}{}--{e}",m.id),
                    "label":format!("{} / {} / {e}", if m.provider == "openai" {"OpenAI"} else {"Anthropic"}, m.id),
                    "description":"Agent Pools: selects this provider, model and verified reasoning effort together"})
            })
        }).collect::<Vec<_>>()})
    }

    /// Add current request identity, not a stale startup persona. No account identifiers.
    /// Unknown IDs remain byte-for-byte pass-through, preserving normal Claude compatibility.
    /// A picker selection is its model's own ID plus an effort, so one the catalog no longer (or
    /// does not yet) list is sent on by that ID: a session keeps the model it picked after the
    /// pool promotes a successor, and the pool decides whether the model exists.
    pub fn annotate(&self, body: &mut Value) -> Result<Option<Value>, &'static str> {
        let Some(id) = body["model"].as_str().map(str::to_owned) else {
            return Ok(None);
        };
        if let Some(selection) = id.strip_prefix(SELECTION_PREFIX) {
            let (id, effort) = selection
                .rsplit_once("--")
                .ok_or("Invalid pooled model selection")?;
            if !valid_id(id) || !CLAUDE_EFFORTS.contains(&effort) {
                return Err("Invalid pooled model selection");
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
        // A session that picked the predecessor keeps it.
        let mut old = json!({"model":"pool--claude-fable-5-1--high"});
        assert!(catalog.annotate(&mut old).unwrap().is_none());
        assert_eq!(old, json!({"model":"claude-fable-5-1","output_config":{"effort":"high"}}));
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
        // Supported but not probed lately: not offered, and not refused either.
        let mut unprobed = json!({"model":"pool--gpt-fixture--high"});
        assert_eq!(c.annotate(&mut unprobed).unwrap().unwrap()["requestedEffort"], "high");
        for id in [
            "pool--gpt-fixture--medium",
            "pool--gpt-fixture--ultra",
            "pool--unknown--sideways",
            "pool--../unsafe--low",
            "pool----low",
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

    fn pool_models() -> Catalog {
        Catalog::from_registry(&json!({"models":{
            "gpt-6.3-astra":{"role":"current","provider":"codex","efforts":["medium","high"],"admittedEfforts":["medium","high"]},
            "gpt-6-luna":{"role":"current","provider":"codex","efforts":["low"],"admittedEfforts":["low"]},
            "claude-opus-5-6":{"role":"current","provider":"claude","efforts":["high"],"admittedEfforts":["high"]},
            "claude-opus-5-5":{"role":"historical","provider":"claude","efforts":["high"],"admittedEfforts":["high"]},
            "claude-fable-5-2":{"role":"current","provider":"claude","efforts":["high"],"admittedEfforts":["high"]},
            "claude-sonnet-5-6":{"role":"current","provider":"claude","efforts":["high"],"admittedEfforts":["high"]}
        }}))
    }

    #[test]
    fn visibility_shows_the_current_version_of_each_listed_family_and_hides_without_refusing() {
        assert_eq!(family("claude-opus-5-6").0, "claude-opus");
        let policy = Visibility::from_settings(Some(&json!(["gpt-astra", "claude-opus", "claude-fable", 7, "../x"])));
        assert_eq!(policy, Visibility::families(["gpt-astra", "claude-opus", "claude-fable"]));
        let c = pool_models().with_visibility(&policy);
        let shown: Vec<&str> = c.shown().map(|m| m.id.as_str()).collect();
        assert_eq!(shown, ["gpt-6.3-astra", "claude-opus-5-6", "claude-fable-5-2"]);
        assert!(c.hides_any());
        let options: Vec<String> = c.picker()["options"].as_array().unwrap().iter().map(|o| o["model"].as_str().unwrap().to_string()).collect();
        assert_eq!(options, ["pool--gpt-6.3-astra--medium", "pool--gpt-6.3-astra--high", "pool--claude-opus-5-6--high", "pool--claude-fable-5-2--high"]);
        // A hidden model still resolves, by its picker id or its own.
        let mut picked = json!({"model":"pool--gpt-6-luna--low"});
        assert_eq!(c.annotate(&mut picked).unwrap().unwrap()["model"], "gpt-6-luna");
        assert!(c.annotate(&mut json!({"model":"claude-sonnet-5-6"})).unwrap().is_some());
        // Only a catalog asked for visibility carries the field, and only where it is set.
        let text = serde_json::to_string(&c).unwrap();
        assert_eq!(text.matches("\"hidden\":true").count(), 2);
        assert!(!serde_json::to_string(&pool_models()).unwrap().contains("hidden"));
        assert_eq!(serde_json::from_str::<Catalog>(&text).unwrap().models, c.models);
        // No setting, an empty one, or one that would hide every model shows everything.
        for none in [Visibility::default(), Visibility::from_settings(Some(&json!([]))), Visibility::from_settings(Some(&json!("gpt-astra"))), Visibility::families(["gpt-astra-typo"])] {
            assert!(!pool_models().with_visibility(&none).hides_any());
        }
    }

    #[test]
    fn codex_lists_only_shown_current_models_and_keeps_every_entry() {
        let list = json!({"models":[
            {"slug":"gpt-6.3-astra","visibility":"list"},
            {"slug":"gpt-6-luna","visibility":"list"},
            {"slug":"gpt-reserve","visibility":"hide"},
            {"slug":"codex-auto-review","visibility":"hide"},
            {"slug":"claude-opus-5-6","visibility":"hide"},
            {"slug":"claude-opus-5-5","visibility":"list"},
            {"slug":"claude-fable-5-2"},
            {"slug":"gpt-image-2","visibility":"list"}
        ]});
        let body = serde_json::to_vec(&list).unwrap();
        assert!(pool_models().codex_visibility(&body).is_none());
        let c = pool_models().with_visibility(&Visibility::families(["gpt-astra", "claude-opus", "claude-fable"]));
        let out: Value = serde_json::from_slice(&c.codex_visibility(&body).unwrap()).unwrap();
        let shown: Vec<(&str, &str)> = out["models"].as_array().unwrap().iter().map(|m| (m["slug"].as_str().unwrap(), m["visibility"].as_str().unwrap())).collect();
        assert_eq!(shown, [
            ("gpt-6.3-astra", "list"), ("gpt-6-luna", "hide"), ("gpt-reserve", "hide"), ("codex-auto-review", "hide"),
            ("claude-opus-5-6", "list"), ("claude-opus-5-5", "hide"), ("claude-fable-5-2", "list"), ("gpt-image-2", "hide"),
        ]);
        assert!(c.codex_visibility(&serde_json::to_vec(&out).unwrap()).is_none());
        assert!(c.codex_visibility(b"not json").is_none());
    }
}
