//! What each client is told about the models on offer. Every account and entry here is made up.

use http::{HeaderMap, HeaderName, HeaderValue};
use pool_proxy::account_runtime::{AccountProfile, Credential};
use pool_proxy::config::{LoadedCredential, ModelCatalog, ModelList};
use pool_proxy::models::{CodexTemplates, Models};
use serde_json::{json, Value};

const SECRET: &str = "fixture-secret-value";
const CODEX: Option<&str> = Some("client_version=0.179.0");

type Pool = (Vec<LoadedCredential>, ModelCatalog);

fn credential(id: &str, provider: &str) -> LoadedCredential {
    let metadata = json!({"type": provider, "access_token": SECRET, "email": SECRET});
    let profile = AccountProfile {
        id: id.into(),
        auth_index: String::new(),
        provider: provider.into(),
        priority: 0,
        disabled: false,
        models: Default::default(),
        credential: Credential::from_metadata(metadata.as_object().unwrap().clone()),
    };
    LoadedCredential {
        profile,
        path: id.into(),
        catalog_account: format!("{provider}|{SECRET}"),
    }
}

fn list(provider: &str, day: u32, models: Value, templates: Value) -> ModelList {
    serde_json::from_value(json!({
        "provider": provider, "account": format!("{provider}|{SECRET}"),
        "fetched_at": format!("2026-12-{day:02}T00:00:00Z"), "models": models, "templates": templates,
    }))
    .unwrap()
}

fn template(slug: &str, priority: i64) -> Value {
    let levels = ["low", "medium", "max", "ultra", "persistent"]
        .map(|e| json!({"effort": e, "description": e}));
    json!({
        "slug": slug, "display_name": slug, "description": "from the entry", "base_instructions": "be good",
        "minimal_client_version": "0.144.0", "visibility": "list", "priority": priority,
        "context_window": 272000, "max_context_window": 272000,
        "default_reasoning_level": "medium", "supported_reasoning_levels": levels,
        "supports_search_tool": true, "prefer_websockets": true, "apply_patch_tool_type": "freeform",
        "service_tiers": [{"id": "priority"}], "upgrade": null, "availability_nux": null,
        "input_modalities": ["text", "image"], "supports_image_detail_original": true, "unknown_field": 7,
    })
}

fn base() -> CodexTemplates {
    let models = json!({"models": [template("gpt-5.5", 12), template("gpt-old", 40)]});
    CodexTemplates::parse(models.to_string().as_bytes()).unwrap()
}

#[test]
fn the_embedded_codex_catalog_is_valid() {
    let catalog = CodexTemplates::builtin().unwrap();
    let (credentials, model_catalog) = pool();
    let answer = Models::new(&credentials, &model_catalog, Some(&catalog), false)
        .answer(&HeaderMap::new(), CODEX)
        .unwrap();
    assert!(answer["models"].as_array().is_some_and(|models| {
        models.iter().any(|model| {
            model["slug"] == "claude-opus-5-5"
                && model["base_instructions"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
        })
    }));
}

fn opus() -> Value {
    json!({
        "id": "claude-opus-5-5", "created": 1780790400, "owned_by": "anthropic", "type": "claude",
        "display_name": "Claude Opus 5.5", "description": "Premium", "context_length": 1000000,
        "max_completion_tokens": 128000, "supportedInputModalities": ["text", "image"],
        "thinking": {"zero_allowed": true, "levels": ["low", "medium", "high", "max"]},
    })
}

fn haiku() -> Value {
    json!({
        "id": "claude-haiku", "owned_by": "anthropic", "supportedInputModalities": ["text"],
        "thinking": {"min": 1024, "max": 64000},
    })
}

fn sol() -> Value {
    json!({
        "id": "gpt-6-sol", "created": 1790000000, "owned_by": "openai", "display_name": "GPT-6-Sol",
        "context_length": 272000,
    })
}

fn pool() -> Pool {
    let mut catalog = ModelCatalog::default();
    catalog.lists.insert(
        "a.json".into(),
        list("claude", 1, json!([opus(), haiku()]), json!([])),
    );
    catalog.lists.insert(
        "b.json".into(),
        list(
            "codex",
            1,
            json!([sol()]),
            json!([template("gpt-6-sol", 3)]),
        ),
    );
    (
        vec![
            credential("a.json", "claude"),
            credential("b.json", "codex"),
        ],
        catalog,
    )
}

fn models((credentials, catalog): &Pool) -> Models {
    Models::new(credentials, catalog, Some(&base()), true)
}

fn headers(name: &'static str, value: &'static str) -> HeaderMap {
    HeaderMap::from_iter([(
        HeaderName::from_static(name),
        HeaderValue::from_static(value),
    )])
}

fn names(answer: &Value) -> Vec<&str> {
    let (rows, key) = if answer["models"].is_array() {
        (&answer["models"], "slug")
    } else {
        (&answer["data"], "id")
    };
    rows.as_array()
        .unwrap()
        .iter()
        .map(|row| row[key].as_str().unwrap())
        .collect()
}

fn entry<'a>(answer: &'a Value, slug: &str) -> &'a Value {
    answer["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["slug"] == slug)
        .unwrap()
}

#[test]
fn the_request_chooses_the_shape() {
    let models = models(&pool());
    let shape = |headers: HeaderMap, query| {
        let answer = models.answer(&headers, query).unwrap();
        match (
            answer.get("models"),
            answer.get("has_more"),
            answer.get("object"),
        ) {
            (Some(_), None, None) => "codex",
            (None, Some(_), None) => "anthropic",
            (None, None, Some(_)) => "openai",
            _ => "mixed",
        }
    };
    assert_eq!(shape(HeaderMap::new(), None), "openai");
    assert_eq!(
        shape(headers("user-agent", "curl/8"), Some("limit=5")),
        "openai"
    );
    assert_eq!(shape(headers("anthropic-version", ""), None), "openai");
    assert_eq!(
        shape(headers("anthropic-version", "2023-06-01"), None),
        "anthropic"
    );
    assert_eq!(
        shape(headers("user-agent", "claude-cli/2.1"), None),
        "anthropic"
    );
    for query in [
        "client_version",
        "client_version=",
        "a=b&client_version=0.1",
        "client%5Fversion=1",
    ] {
        assert_eq!(
            shape(headers("user-agent", "claude-cli/2.1"), Some(query)),
            "codex",
            "{query}"
        );
    }
}

#[test]
fn openai_clients_get_four_fields() {
    let expected = json!({"object": "list", "data": [
        {"id": "claude-haiku", "object": "model", "owned_by": "anthropic"},
        {"id": "claude-opus-5-5", "object": "model", "owned_by": "anthropic", "created": 1780790400},
        {"id": "gpt-6-sol", "object": "model", "owned_by": "openai", "created": 1790000000},
    ]});
    assert_eq!(
        models(&pool()).answer(&HeaderMap::new(), None).unwrap(),
        expected
    );
}

#[test]
fn anthropic_clients_get_claude_models_only() {
    let anthropic = headers("anthropic-version", "2023-06-01");
    let expected = json!({"has_more": false, "first_id": "claude-opus-5-5", "last_id": "claude-haiku", "data": [
        {"id": "claude-opus-5-5", "object": "model", "owned_by": "anthropic", "type": "model",
         "display_name": "Claude Opus 5.5", "created_at": "2026-06-07T00:00:00Z",
         "max_input_tokens": 1000000, "max_tokens": 128000},
        {"id": "claude-haiku", "object": "model", "owned_by": "anthropic", "type": "model",
         "display_name": "claude-haiku", "max_input_tokens": 200000, "max_tokens": 64000},
    ]});
    assert_eq!(models(&pool()).answer(&anthropic, None).unwrap(), expected);

    let none = models(&(Vec::new(), ModelCatalog::default()));
    assert_eq!(
        none.answer(&anthropic, None).unwrap(),
        json!({"data": [], "has_more": false, "first_id": "", "last_id": ""})
    );
}

#[test]
fn codex_gets_the_accounts_own_entry() {
    let answer = models(&pool()).answer(&HeaderMap::new(), CODEX).unwrap();
    let mut expected = template("gpt-6-sol", 3);
    expected["display_name"] = "GPT-6-Sol".into();
    expected["multi_agent_version"] = "v2".into();
    assert_eq!(answer["models"][0], expected);
}

#[test]
fn codex_gets_claude_models_built_from_the_default_entry() {
    let answer = models(&pool()).answer(&HeaderMap::new(), CODEX).unwrap();
    // After the highest priority in the catalog, by lowercase display name ("claude opus 5.5" first).
    assert_eq!(
        names(&answer),
        ["gpt-6-sol", "claude-opus-5-5", "claude-haiku"]
    );
    let (opus, haiku) = (&answer["models"][1], &answer["models"][2]);
    assert_eq!(
        (&opus["priority"], &haiku["priority"]),
        (&json!(140), &json!(240))
    );

    let mut expected = template("claude-opus-5-5", 140);
    let levels = json!([
        {"effort": "low", "description": "Fast responses with lighter reasoning"},
        {"effort": "medium", "description": "Balances speed and reasoning depth for everyday tasks"},
        {"effort": "high", "description": "Greater reasoning depth for complex problems"},
        {"effort": "max", "description": "Maximum available reasoning depth for complex problems"},
    ]);
    for (name, value) in [
        ("display_name", json!("Claude Opus 5.5")),
        ("description", json!("Premium")),
        ("context_window", json!(1000000)),
        ("max_context_window", json!(1000000)),
        ("max_tokens", json!(128000)),
        ("prefer_websockets", json!(false)),
        ("service_tiers", json!([])),
        ("multi_agent_version", json!("v2")),
        ("supported_reasoning_levels", levels),
    ] {
        expected[name] = value;
    }
    for name in ["apply_patch_tool_type", "upgrade", "availability_nux"] {
        expected.as_object_mut().unwrap().remove(name);
    }
    assert_eq!(opus, &expected);

    // Thinks by budget, so it has no efforts, and reads no images.
    assert_eq!(haiku["supported_reasoning_levels"], json!([]));
    assert_eq!(haiku["description"], "claude-haiku");
    assert_eq!(haiku["input_modalities"], json!(["text"]));
    assert!(haiku.get("default_reasoning_level").is_none());
    assert!(haiku.get("supports_image_detail_original").is_none());
}

#[test]
fn an_older_codex_is_not_told_of_newer_efforts() {
    let models = models(&pool());
    let sol = |version: &str| -> Vec<String> {
        let answer = models
            .answer(
                &HeaderMap::new(),
                Some(&format!("client_version={version}")),
            )
            .unwrap();
        let levels = entry(&answer, "gpt-6-sol")["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .clone();
        levels
            .iter()
            .map(|level| level["effort"].as_str().unwrap().into())
            .collect()
    };
    assert_eq!(sol("0.137.0"), ["low", "medium"]);
    assert_eq!(sol("0.143.9"), ["low", "medium"]);
    assert_eq!(sol("0.144.0-alpha.1"), ["low", "medium", "max", "ultra"]);
    for current in ["0.151", "v1.0.0", "", "unknown", "0.x.1"] {
        assert_eq!(
            sol(current),
            ["low", "medium", "max", "ultra", "persistent"],
            "{current}"
        );
    }
}

#[test]
fn a_default_effort_the_client_lacks_is_replaced() {
    let mut pool = pool();
    let list = pool.1.lists.get_mut("b.json").unwrap();
    list.templates[0].insert("default_reasoning_level".into(), "max".into());
    let answer = models(&pool)
        .answer(&HeaderMap::new(), Some("client_version=0.137.0"))
        .unwrap();
    assert_eq!(answer["models"][0]["default_reasoning_level"], "low");
}

#[test]
fn disabled_accounts_and_other_accounts_lists_offer_nothing() {
    let mut pool = pool();
    pool.0[0].profile.disabled = true;
    pool.0[1].catalog_account = "codex|someone else".into();
    let models = models(&pool);
    assert!(names(&models.answer(&HeaderMap::new(), None).unwrap()).is_empty());
    assert!(names(&models.answer(&HeaderMap::new(), CODEX).unwrap()).is_empty());
}

#[test]
fn a_model_on_several_accounts_is_listed_once_from_the_newest_list() {
    let mut pool = pool();
    let mut newer = opus();
    newer["display_name"] = "Newer".into();
    pool.0.insert(0, credential("0.json", "claude"));
    pool.1.lists.insert(
        "0.json".into(),
        list("claude", 2, json!([newer]), json!([])),
    );
    let answer = models(&pool)
        .answer(&headers("anthropic-version", "1"), None)
        .unwrap();
    assert_eq!(names(&answer), ["claude-opus-5-5", "claude-haiku"]);
    assert_eq!(answer["data"][0]["display_name"], "Newer");
}

#[test]
fn names_the_service_cannot_route_are_never_listed() {
    let mut pool = pool();
    let named = |id: &str| json!({"id": id, "owned_by": "anthropic"});
    let offered = json!([
        opus(),
        named("claude-opus-5-5(high)"),
        named("claude-fable-5-dd-los-6-tpg")
    ]);
    pool.1
        .lists
        .insert("a.json".into(), list("claude", 1, offered, json!([])));
    let models = models(&pool);
    for (headers, query, expected) in [
        (
            HeaderMap::new(),
            None,
            &["claude-opus-5-5", "gpt-6-sol"][..],
        ),
        (
            headers("anthropic-version", "1"),
            None,
            &["claude-opus-5-5"],
        ),
        (HeaderMap::new(), CODEX, &["gpt-6-sol", "claude-opus-5-5"]),
    ] {
        assert_eq!(names(&models.answer(&headers, query).unwrap()), expected);
    }
}

#[test]
fn an_incomplete_entry_is_reported_and_not_served() {
    let mut pool = pool();
    let mut broken = template("gpt-6-sol", 3);
    broken["context_window"] = json!(0);
    pool.1.lists.insert(
        "b.json".into(),
        list("codex", 1, json!([sol()]), json!([broken])),
    );
    let models = models(&pool);
    assert_eq!(models.rejected().len(), 1);
    assert!(models.rejected()[0].to_string().contains("gpt-6-sol"));
    // Built from the default entry instead.
    let answer = models.answer(&HeaderMap::new(), CODEX).unwrap();
    let sol = entry(&answer, "gpt-6-sol");
    assert_eq!(
        (&sol["context_window"], &sol["supports_search_tool"]),
        (&json!(272000), &json!(false))
    );
}

#[test]
fn a_base_catalog_must_be_usable() {
    let error = |value: Value| {
        CodexTemplates::parse(value.to_string().as_bytes())
            .unwrap_err()
            .to_string()
    };
    assert!(error(json!({})).contains("no list"));
    assert!(error(json!({"models": [template("gpt-6-sol", 1)]})).contains("gpt-5.5"));
    assert!(
        error(json!({"models": [template("gpt-5.5", 1), template("gpt-5.5", 1)]}))
            .contains("twice")
    );
    let mut entry = template("gpt-5.5", 1);
    entry["default_reasoning_level"] = "xhigh".into();
    assert!(error(json!({"models": [entry]})).contains("default_reasoning_level"));
    assert!(CodexTemplates::parse(b"{").is_err());
}

#[test]
fn no_answer_holds_anything_of_a_credential() {
    let models = models(&pool());
    for (headers, query) in [
        (HeaderMap::new(), None),
        (headers("anthropic-version", "1"), None),
        (HeaderMap::new(), CODEX),
    ] {
        assert!(!models
            .answer(&headers, query)
            .unwrap()
            .to_string()
            .contains(SECRET));
    }
}

#[test]
fn without_a_base_catalog_codex_is_answered_only_if_every_model_has_an_entry() {
    let (mut credentials, catalog) = pool();
    let ask = |credentials: &[LoadedCredential], query| {
        Models::new(credentials, &catalog, None, true).answer(&HeaderMap::new(), query)
    };
    assert_eq!(ask(&credentials, CODEX), None);
    assert!(ask(&credentials, None).is_some());
    credentials.remove(0);
    assert_eq!(names(&ask(&credentials, CODEX).unwrap()), ["gpt-6-sol"]);
}

#[test]
fn spawn_agent_lists_every_model() {
    let expected = [
        "- `gpt-6-sol`: from the entry. Reasoning efforts: low, medium (default), max, ultra. Service tiers: priority.",
        "- `claude-opus-5-5`: Premium. Reasoning efforts: low, medium (default), high, max.",
        // Its list names no efforts, so the default entry's stay, as in Go.
        "- `claude-haiku`: claude-haiku. Reasoning efforts: low, medium (default), max, ultra.",
    ];
    let (credentials, catalog) = pool();
    assert_eq!(
        models(&(credentials.clone(), catalog.clone())).agent_list(),
        expected.join("\n")
    );
    assert_eq!(
        Models::new(&credentials, &catalog, None, true).agent_list(),
        ""
    );
}

#[test]
fn the_spawn_agent_list_is_in_order_and_on_one_line_each() {
    let mut pool = pool();
    let named = |id: &str, name: &str, description: &str, levels: Value| json!({"id": id, "display_name": name, "description": description, "thinking": {"levels": levels}});
    let offered = json!([
        named(
            "m-1",
            "beta",
            "Two\n  lines!",
            json!(["none", " High ", "persistent", "max"])
        ),
        named("m-2", "Alpha", "Ends?", json!(["none"])),
        named("m-`3", "alpha", " ", json!(["minimal"])),
    ]);
    pool.1
        .lists
        .insert("a.json".into(), list("claude", 1, offered, json!([])));
    let mut old = template("gpt-old", 3);
    old["default_reasoning_level"] = "persistent".into();
    old["service_tiers"] = json!([{"id": "fast"}, {"id": " fast "}, {"id": ""}, {"id": "flex"}]);
    let codex = json!([named("gpt-old", "", "ignored", json!([])), sol()]);
    pool.1.lists.insert(
        "b.json".into(),
        list("codex", 1, codex, json!([template("gpt-6-sol", 3), old])),
    );
    let expected = [
        "- `gpt-6-sol`: from the entry. Reasoning efforts: low, medium (default), max, ultra. Service tiers: priority.",
        "- `gpt-old`: from the entry. Reasoning efforts: low (default), medium, max, ultra. Service tiers: fast, flex.",
        "- `m-2`: Ends? Reasoning efforts: none (default).",
        "- `` m-`3 ``: m-`3. Reasoning efforts: low, medium (default), max, ultra.",
        "- `m-1`: Two lines! Reasoning efforts: none, high (default), max.",
    ];
    let list = models(&pool).agent_list();
    assert_eq!(list.lines().collect::<Vec<_>>(), expected);
}
