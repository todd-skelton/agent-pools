//! The answers to `GET /v1/models`, built from the accounts' own model lists.
//!
//! Ported from CLIProxyAPI `5b27856` (`internal/api/server_routes.go`,
//! `internal/client/{codex,claude}/models`, `internal/registry`) and `proxy-build/pool.patch`.
//!
//! | Request | Answer |
//! |---|---|
//! | `client_version` in the query, with or without a value | Codex's catalog, `{"models": [...]}` |
//! | an `Anthropic-Version` header, or a `claude-cli` User-Agent | Anthropic's page, `{"data": [...], "has_more": false, ...}` |
//! | any other | OpenAI's list, `{"object": "list", "data": [...]}` |
//!
//! # Where the port knowingly differs
//!
//! - Only names the service can route are listed. Go shows Anthropic clients the other providers'
//!   models as `claude-fable-5-dd-<id reversed>` and decodes that in later requests; the service
//!   does not, so those models are left out of Anthropic's page. An id with a thinking suffix is
//!   left out of every answer.
//! - A model stays listed while its accounts are blocked. Go drops one whose accounts are all
//!   suspended for something other than quota.
//! - Models are in id order where Go's order is random.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;

use http::HeaderMap;
use serde_json::{json, Map, Value};

use crate::account_runtime::{canonical_model, format_time};
use crate::config::{CatalogModel, LoadedCredential, ModelCatalog, ModelList};

/// The entry that models without one of their own, Claude's among them, start from.
const DEFAULT_TEMPLATE: &str = "gpt-5.5";
/// Names Go makes up for Anthropic clients.
const REVERSED_PREFIX: &str = "claude-fable-5-dd-";
const DEFAULT_INPUT_TOKENS: u64 = 200_000;
const DEFAULT_OUTPUT_TOKENS: u64 = 64_000;
/// The first Codex with the efforts `max` and `ultra`.
const EXTENDED_EFFORTS: &str = "0.144.0";
/// The first Codex that sends `persistent` as the effort `disabled`.
const PERSISTENT_EFFORT: &str = "0.151.0";

type Entry = Map<String, Value>;

// --- Codex's client entries ---

/// Why an entry, or a whole catalog, cannot be served to Codex.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidTemplate {
    /// Empty when the entry has none.
    pub slug: String,
    pub reason: String,
}

impl fmt::Display for InvalidTemplate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Codex model entry {:?}: {}", self.slug, self.reason)
    }
}

impl std::error::Error for InvalidTemplate {}

/// The base catalog of Codex's client entries, `codex_client_models.json` in Go. The accounts'
/// own entries replace those with the same slug.
#[derive(Clone, Debug)]
pub struct CodexTemplates(BTreeMap<String, Entry>);

impl CodexTemplates {
    /// The catalog embedded by the Go proxy. A configured file still overrides it, but the
    /// default must not make Codex model discovery depend on an optional setting.
    pub fn builtin() -> Result<CodexTemplates, InvalidTemplate> {
        Self::parse(include_bytes!("../assets/codex_client_models.json"))
    }

    /// Read `{"models": [...]}`. Every entry must be complete, and `gpt-5.5` must be there.
    pub fn parse(data: &[u8]) -> Result<CodexTemplates, InvalidTemplate> {
        let invalid = |slug: &str, reason: String| InvalidTemplate {
            slug: slug.into(),
            reason,
        };
        let mut root: Value = serde_json::from_slice(data).map_err(|e| {
            invalid(
                "",
                format!("not JSON at line {} column {}", e.line(), e.column()),
            )
        })?;
        let Some(Value::Array(models)) = root.get_mut("models").map(Value::take) else {
            return Err(invalid("", "the catalog has no list of models".into()));
        };
        let mut templates = BTreeMap::new();
        for model in models {
            let Value::Object(entry) = model else {
                return Err(invalid("", "not an object".into()));
            };
            let slug = check(&entry)?;
            if templates.insert(slug.clone(), entry).is_some() {
                return Err(invalid(&slug, "listed twice".into()));
            }
        }
        if !templates.contains_key(DEFAULT_TEMPLATE) {
            return Err(invalid(
                DEFAULT_TEMPLATE,
                "missing, and other models start from it".into(),
            ));
        }
        Ok(CodexTemplates(templates))
    }
}

/// The entry's slug, if Codex can use the entry.
fn check(entry: &Entry) -> Result<String, InvalidTemplate> {
    let slug = text(entry, "slug");
    let fail = |reason: String| {
        Err(InvalidTemplate {
            slug: slug.into(),
            reason,
        })
    };
    let texts = [
        "slug",
        "display_name",
        "description",
        "base_instructions",
        "minimal_client_version",
        "visibility",
        "default_reasoning_level",
    ];
    if let Some(name) = texts.into_iter().find(|name| text(entry, name).is_empty()) {
        return fail(format!("{name} must be text"));
    }
    let whole = |name| {
        entry
            .get(name)
            .and_then(Value::as_f64)
            .filter(|n| n.fract() == 0.0 && *n >= 0.0)
    };
    let (window, most) = (
        whole("context_window").unwrap_or(0.0),
        whole("max_context_window").unwrap_or(0.0),
    );
    if window == 0.0 || most < window {
        return fail("context_window must be positive and at most max_context_window".into());
    }
    if whole("priority").is_none() {
        return fail("priority must be a whole number".into());
    }
    let mut efforts = HashSet::new();
    for level in entry
        .get("supported_reasoning_levels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let effort = level.as_object().map_or("", |level| text(level, "effort"));
        if effort.is_empty() || !efforts.insert(effort) {
            return fail("supported_reasoning_levels must each name another effort".into());
        }
    }
    if !efforts.contains(text(entry, "default_reasoning_level")) {
        return fail("default_reasoning_level must be a supported level".into());
    }
    Ok(slug.into())
}

// --- The answers ---

struct Offered {
    model: CatalogModel,
    /// Of the enabled accounts that offer it.
    providers: BTreeSet<String>,
}

impl Offered {
    fn only(&self, provider: &str) -> bool {
        self.providers.iter().all(|p| p == provider)
    }
}

/// What the accounts offer, ready to answer from. Build it again when the credentials or their
/// lists change. It holds nothing of a credential.
pub struct Models {
    offered: BTreeMap<String, Offered>,
    templates: BTreeMap<String, Entry>,
    rejected: Vec<InvalidTemplate>,
    multi_agent_v2: bool,
}

impl Models {
    /// Without `base`, Codex is answered only while the accounts' own entries cover every model.
    /// `multi_agent_v2` is `codex.optimize-multi-agent-v2` in `proxy.yaml`.
    pub fn new(
        credentials: &[LoadedCredential],
        catalog: &ModelCatalog,
        base: Option<&CodexTemplates>,
        multi_agent_v2: bool,
    ) -> Models {
        let mut lists: Vec<(&LoadedCredential, &ModelList)> = credentials
            .iter()
            .filter_map(|c| Some((c, catalog.list_for(c)?)))
            .collect();

        // The first account by id wins, and a disabled one still counts, as in Go.
        lists.sort_by(|(a, _), (b, _)| a.profile.id.cmp(&b.profile.id));
        let (mut live, mut rejected) = (BTreeMap::new(), Vec::new());
        for entry in lists
            .iter()
            .filter(|(c, _)| c.profile.provider == "codex")
            .flat_map(|(_, l)| &l.templates)
        {
            match check(entry) {
                Ok(slug) => {
                    live.entry(slug).or_insert_with(|| entry.clone());
                }
                Err(error) if rejected.contains(&error) => {}
                Err(error) => rejected.push(error),
            }
        }
        let mut templates = base.map(|base| base.0.clone()).unwrap_or_default();
        templates.extend(live);

        // The newest list wins where two describe the same model.
        lists.sort_by_key(|(_, list)| list.fetched_at);
        let mut offered = BTreeMap::<String, Offered>::new();
        for (credential, list) in lists.into_iter().filter(|(c, _)| !c.profile.disabled) {
            for model in list.models.iter().filter(|m| routable(&m.id)) {
                let known = offered.entry(model.id.clone()).or_insert_with(|| Offered {
                    model: model.clone(),
                    providers: BTreeSet::new(),
                });
                known.model = model.clone();
                known.providers.insert(credential.profile.provider.clone());
            }
        }
        Models {
            offered,
            templates,
            rejected,
            multi_agent_v2,
        }
    }

    /// Entries in the accounts' lists that Codex could not use. The base catalog's stand in.
    pub fn rejected(&self) -> &[InvalidTemplate] {
        &self.rejected
    }

    /// The JSON body for `GET /v1/models`. `None` when Codex asks and a model has no entry to start
    /// from: a list without that model would hide it, and one made up here would misdescribe it.
    pub fn answer(&self, headers: &HeaderMap, query: Option<&str>) -> Option<Value> {
        if let Some(version) = client_version(query) {
            return self.codex(&version);
        }
        let header = |name: &str| headers.get(name).map_or(&b""[..], |value| value.as_bytes());
        if !header("anthropic-version").is_empty()
            || header("user-agent").starts_with(b"claude-cli")
        {
            return Some(self.anthropic());
        }
        Some(self.openai())
    }

    fn openai(&self) -> Value {
        let data: Vec<Value> = self
            .offered
            .values()
            .map(|Offered { model, .. }| {
                let mut out =
                    json!({"id": model.id, "object": "model", "owned_by": model.owned_by});
                if model.created > 0 {
                    out["created"] = model.created.into();
                }
                out
            })
            .collect();
        json!({"object": "list", "data": data})
    }

    fn anthropic(&self) -> Value {
        let mut models: Vec<_> = self
            .offered
            .values()
            .map(|o| &o.model)
            .filter(|m| m.id.starts_with("claude-"))
            .collect();
        models.sort_by(|a, b| (display_name(a), &a.id).cmp(&(display_name(b), &b.id)));
        let data: Vec<Value> = models
            .iter()
            .map(|model| {
                let mut out = json!({
                    "id": model.id,
                    "object": "model",
                    "owned_by": model.owned_by,
                    "type": "model",
                    "display_name": display_name(model),
                    "max_input_tokens": model.context_length.unwrap_or(DEFAULT_INPUT_TOKENS),
                    "max_tokens": model.output_limit.unwrap_or(DEFAULT_OUTPUT_TOKENS),
                });
                if model.created > 0 {
                    out["created_at"] = format_time(model.created.saturating_mul(1000)).into();
                }
                out
            })
            .collect();
        let id = |model: Option<&&CatalogModel>| model.map_or(String::new(), |m| m.id.clone());
        json!({"data": data, "has_more": false, "first_id": id(models.first()), "last_id": id(models.last())})
    }

    /// What `spawn_agent` tells Codex of the models, a line each and those with an entry of their
    /// own first. Empty without the entry the others start from.
    pub fn agent_list(&self) -> String {
        let Some(default) = self.templates.get(DEFAULT_TEMPLATE) else {
            return String::new();
        };
        let (mut own, mut others) = (Vec::new(), Vec::new());
        for (id, Offered { model, .. }) in &self.offered {
            if let Some(entry) = self.templates.get(id) {
                let line = agent_line(
                    id,
                    text(entry, "description"),
                    &entry_efforts(entry),
                    &tier_ids(entry),
                );
                own.push((priority(entry), line));
                continue;
            }
            let levels = model.thinking.iter().flat_map(|thinking| &thinking.levels);
            let efforts: Vec<String> = levels.filter_map(|level| agent_effort(level)).collect();
            let efforts = match usual_effort(&efforts).cloned() {
                Some(usual) => (efforts, usual),
                None => entry_efforts(default),
            };
            let description = Some(model.description.trim())
                .filter(|d| !d.is_empty())
                .unwrap_or(id);
            others.push((
                display_name(model).to_lowercase(),
                agent_line(id, description, &efforts, &[]),
            ));
        }
        // The models came in id order, which both sorts keep among equals.
        own.sort_by_key(|(priority, _)| *priority);
        others.sort_by(|(a, _), (b, _)| a.cmp(b));
        let lines = own
            .into_iter()
            .map(|(_, line)| line)
            .chain(others.into_iter().map(|(_, line)| line));
        lines.collect::<Vec<_>>().join("\n")
    }

    fn codex(&self, version: &str) -> Option<Value> {
        let default = self.templates.get(DEFAULT_TEMPLATE);
        let (mut own, mut others) = (Vec::new(), Vec::new());
        for (id, offered) in &self.offered {
            match self.templates.get(id) {
                Some(template) => own.push(self.own_entry(template, offered, version)),
                None => others.push(self.other_entry(default?, offered, version)),
            }
        }
        // Models without an entry of their own follow the rest, by name.
        others.sort_by_cached_key(|entry| {
            (
                text(entry, "display_name").to_lowercase(),
                text(entry, "slug").to_string(),
            )
        });
        let last = self.templates.values().map(priority).max().unwrap_or(0);
        for (entry, rank) in others.iter_mut().zip(1i64..) {
            entry.insert("priority".into(), (last + 100 * rank).into());
        }
        own.append(&mut others);
        own.sort_by_key(priority);
        Some(json!({"models": own}))
    }

    /// A model that has an entry in the catalog.
    fn own_entry(&self, template: &Entry, offered: &Offered, version: &str) -> Entry {
        let model = &offered.model;
        let mut entry = template.clone();
        entry.insert("slug".into(), model.id.as_str().into());
        for (name, value) in [
            ("display_name", &model.display_name),
            ("description", &model.description),
        ] {
            if !value.trim().is_empty() {
                entry.insert(name.into(), value.trim().into());
            }
        }
        if !offered.only("codex") {
            entry.insert("supports_search_tool".into(), false.into());
            without_codex_backend(&mut entry);
        }
        self.finish(&mut entry, model, version);
        entry
    }

    /// A model that has none, so the default entry says how Codex should treat it.
    fn other_entry(&self, default: &Entry, offered: &Offered, version: &str) -> Entry {
        let model = &offered.model;
        let mut entry = default.clone();
        let description = Some(model.description.trim())
            .filter(|d| !d.is_empty())
            .unwrap_or(&model.id);
        entry.insert("slug".into(), model.id.as_str().into());
        entry.insert("display_name".into(), display_name(model).into());
        entry.insert("description".into(), description.into());
        if let Some(window) = model.context_length {
            entry.insert("context_window".into(), window.into());
            entry.insert("max_context_window".into(), window.into());
        }
        let mut inputs: Vec<String> = Vec::new();
        for input in model
            .input_modalities
            .iter()
            .map(|m| m.trim().to_lowercase())
        {
            if matches!(input.as_str(), "text" | "image") && !inputs.contains(&input) {
                inputs.push(input);
            }
        }
        if !inputs.is_empty() {
            if inputs.iter().any(|input| input == "image") {
                entry.insert("supports_image_detail_original".into(), true.into());
            } else {
                entry.shift_remove("supports_image_detail_original");
            }
            entry.insert("input_modalities".into(), inputs.into());
        }
        if let Some(thinking) = &model.thinking {
            set_efforts(&mut entry, &thinking.levels, version);
        }
        without_codex_backend(&mut entry);
        // Codex then loads tool definitions on demand; the translation to Claude answers its searches.
        let searches = offered.only("claude");
        if searches || entry.get("supports_search_tool") == Some(&Value::Bool(true)) {
            entry.insert("supports_search_tool".into(), searches.into());
        }
        self.finish(&mut entry, model, version);
        entry
    }

    fn finish(&self, entry: &mut Entry, model: &CatalogModel, version: &str) {
        if let Some(limit) = model.output_limit {
            entry.insert("max_tokens".into(), limit.into());
        }
        if self.multi_agent_v2 {
            entry.insert("multi_agent_version".into(), "v2".into());
        }
        keep_known_efforts(entry, version);
    }
}

/// Whether a request for `id` reaches the model of that name.
fn routable(id: &str) -> bool {
    !id.is_empty() && canonical_model(id) == id && !id.starts_with(REVERSED_PREFIX)
}

fn display_name(model: &CatalogModel) -> &str {
    Some(model.display_name.trim())
        .filter(|name| !name.is_empty())
        .unwrap_or(&model.id)
}

fn text<'a>(entry: &'a Entry, name: &str) -> &'a str {
    entry
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
}

fn priority(entry: &Entry) -> i64 {
    entry
        .get("priority")
        .and_then(Value::as_f64)
        .map_or(100, |p| p as i64)
}

/// Take out what only Codex's own backend offers.
fn without_codex_backend(entry: &mut Entry) {
    entry.insert("prefer_websockets".into(), false.into());
    entry.insert("service_tiers".into(), json!([]));
    for name in ["apply_patch_tool_type", "upgrade", "availability_nux"] {
        entry.shift_remove(name);
    }
}

// --- Reasoning efforts ---

fn set_efforts(entry: &mut Entry, levels: &[String], version: &str) {
    let levels: Vec<String> = levels
        .iter()
        .filter_map(|level| known_effort(level, version))
        .collect();
    match usual_effort(&levels) {
        Some(level) => entry.insert("default_reasoning_level".into(), level.as_str().into()),
        None => entry.shift_remove("default_reasoning_level"),
    };
    let levels = levels
        .iter()
        .map(|level| json!({"effort": level, "description": effort_description(level)}));
    entry.insert("supported_reasoning_levels".into(), levels.collect());
}

/// The default for a model whose list states none.
fn usual_effort(levels: &[String]) -> Option<&String> {
    let usual = levels
        .iter()
        .find(|l| *l == "medium")
        .or_else(|| levels.iter().find(|l| *l != "none"));
    usual.or(levels.first())
}

/// Drop the efforts this version of Codex does not know, which it would refuse or send wrongly.
fn keep_known_efforts(entry: &mut Entry, version: &str) {
    let Some(Value::Array(levels)) = entry.get_mut("supported_reasoning_levels") else {
        return;
    };
    let mut efforts = Vec::new();
    levels.retain_mut(|level| {
        let known = level
            .as_object()
            .and_then(|level| known_effort(text(level, "effort"), version));
        let Some(effort) = known else { return false };
        level["effort"] = effort.as_str().into();
        efforts.push(effort);
        true
    });
    let default = known_effort(text(entry, "default_reasoning_level"), version);
    match default
        .filter(|level| efforts.contains(level))
        .or(efforts.into_iter().next())
    {
        Some(level) => entry.insert("default_reasoning_level".into(), level.into()),
        None => entry.shift_remove("default_reasoning_level"),
    };
}

fn known_effort(level: &str, version: &str) -> Option<String> {
    let level = level.trim().to_lowercase();
    let known = match level.as_str() {
        "none" | "minimal" | "low" | "medium" | "high" | "xhigh" => true,
        "max" | "ultra" => at_least(version, EXTENDED_EFFORTS),
        "persistent" => at_least(version, PERSISTENT_EFFORT),
        _ => false,
    };
    known.then_some(level)
}

fn effort_description(level: &str) -> &str {
    match level {
        "none" => "No reasoning",
        "minimal" => "Fastest responses with minimal reasoning",
        "low" => "Fast responses with lighter reasoning",
        "medium" => "Balances speed and reasoning depth for everyday tasks",
        "high" => "Greater reasoning depth for complex problems",
        "xhigh" => "Extra high reasoning depth for complex problems",
        "max" => "Maximum available reasoning depth for complex problems",
        other => other,
    }
}

// --- The list for `spawn_agent` ---

/// An effort Go lists for agents, which does not depend on the client's version.
fn agent_effort(level: &str) -> Option<String> {
    let level = level.trim().to_lowercase();
    matches!(
        level.as_str(),
        "none" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra"
    )
    .then_some(level)
}

/// An entry's efforts and its default.
fn entry_efforts(entry: &Entry) -> (Vec<String>, String) {
    let levels = entry
        .get("supported_reasoning_levels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    let efforts: Vec<String> = levels
        .filter_map(|level| agent_effort(text(level.as_object()?, "effort")))
        .collect();
    let default = agent_effort(text(entry, "default_reasoning_level"))
        .filter(|level| efforts.contains(level));
    let default = default.or(efforts.first().cloned()).unwrap_or_default();
    (efforts, default)
}

fn tier_ids(entry: &Entry) -> Vec<&str> {
    let tiers = entry
        .get("service_tiers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    let mut ids = Vec::new();
    for id in tiers
        .filter_map(Value::as_object)
        .map(|tier| text(tier, "id"))
    {
        if !id.is_empty() && !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

fn agent_line(
    id: &str,
    description: &str,
    (efforts, default): &(Vec<String>, String),
    tiers: &[&str],
) -> String {
    let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut details = Vec::new();
    let description = words(description);
    if !description.is_empty() {
        let end = if description.ends_with(['.', '!', '?']) {
            ""
        } else {
            "."
        };
        details.push(format!("{description}{end}"));
    }
    if !efforts.is_empty() {
        let shown = |effort: &String| {
            if effort == default {
                format!("{effort} (default)")
            } else {
                effort.clone()
            }
        };
        details.push(format!(
            "Reasoning efforts: {}.",
            efforts.iter().map(shown).collect::<Vec<_>>().join(", ")
        ));
    }
    if !tiers.is_empty() {
        details.push(format!("Service tiers: {}.", tiers.join(", ")));
    }
    let id = words(id);
    let id = if id.contains('`') {
        format!("`` {id} ``")
    } else {
        format!("`{id}`")
    };
    format!("- {id}: {}", details.join(" "))
}

// --- Client versions ---

/// The first `client_version` in the query, which may be empty.
fn client_version(query: Option<&str>) -> Option<String> {
    let mut url = reqwest::Url::parse("http://localhost/").ok()?;
    url.set_query(query);
    let found = url.query_pairs().find(|(name, _)| name == "client_version");
    found.map(|(_, value)| value.into_owned())
}

/// A version that is empty or cannot be read counts as current.
fn at_least(version: &str, wanted: &str) -> bool {
    let (Some(version), Some(wanted)) = (numbers(version), numbers(wanted)) else {
        return true;
    };
    let part = |parts: &[i64], i: usize| parts.get(i).copied().unwrap_or(0);
    let mut parts = 0..version.len().max(wanted.len());
    let differs =
        parts.find_map(|i| Some(part(&version, i).cmp(&part(&wanted, i))).filter(|o| o.is_ne()));
    differs != Some(Ordering::Less)
}

/// `v0.144.0-alpha.1` is 0, 144, 0.
fn numbers(version: &str) -> Option<Vec<i64>> {
    let version = version.trim();
    let version = version.strip_prefix(['v', 'V']).unwrap_or(version);
    let version = version.split(['-', '+']).next().unwrap_or_default();
    let parts = version
        .split('.')
        .map(str::trim)
        .filter(|part| !part.is_empty());
    let parts: Vec<i64> = parts
        .map(|part| part.parse().ok().filter(|n| *n >= 0))
        .collect::<Option<_>>()?;
    (!parts.is_empty()).then_some(parts)
}
