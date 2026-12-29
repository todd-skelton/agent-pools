//! Reads the list of models an account may use from its provider, with the account's own token.
//!
//! Ported from `proxy-build/pool.patch` (`sdk/cliproxy/live_models.go`). [`crate::host`] decides
//! when a list is read, and keeps and saves what comes back. An error never holds a token or an
//! answer's body.
//!
//! # Where the port knowingly differs
//!
//! - A Claude list that does not end within ten pages is a failed read. Go took what it had, which
//!   would retire the models on the pages it did not see.
//! - The requests name the installed client's version, but not the device Go made up for them
//!   (`X-Stainless-*`, and the terminal in Codex's user agent). `claude-header-defaults` and
//!   `codex-header-defaults` have no effect.
//! - Go adds Claude's descriptions and Codex's dates from its built-in catalog. Here they come from
//!   the lists that are already known, so a model that is new to the pool has none.

use std::pin::pin;

use futures_util::future::{select, Either};
use http::header::{HeaderName, ACCEPT, ACCEPT_ENCODING, AUTHORIZATION, USER_AGENT};
use http::{HeaderMap, HeaderValue, Method};
use reqwest::Url;
use serde_json::Value;

use crate::account_runtime::{parse_time, Credential, Millis};
use crate::config::{provider_urls, CatalogModel, ModelCatalog, ModelList, ThinkingSupport};
use crate::service::{Clock, Transport, TransportError, UpstreamBody, UpstreamRequest};

/// For a whole list, however many pages it has.
const READ_TIME: Millis = 20_000;
const MAX_ANSWER: usize = 8 << 20;
const MAX_PAGES: usize = 10;
const MIN_BUDGET: u64 = 1024;
/// The efforts that requests are checked against, lowest first. Others, such as Codex's `ultra`,
/// stay in the client entries only.
const LEVELS: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

/// Whose list is read, and with what.
pub(crate) struct ListAccount {
    pub(crate) id: String,
    pub(crate) provider: String,
    /// The account that `credential` belongs to, as the catalog names it.
    pub(crate) account: String,
    pub(crate) credential: Credential,
    /// Of the installed client. Codex's selects the models it is told about.
    pub(crate) version: String,
}

/// The client whose version a provider is told; `None` for a provider without lists.
pub(crate) fn client_of(provider: &str) -> Option<&'static str> {
    match provider {
        "claude" => Some("claude-code"),
        "codex" => Some("codex"),
        _ => None,
    }
}

/// The account's list, without the account and the time. One without models is an error.
pub(crate) async fn read<T: Transport>(
    transport: &T,
    clock: &dyn Clock,
    account: &ListAccount,
) -> Result<ModelList, String> {
    let token = account
        .credential
        .token()
        .ok_or("the account has no access token")?;
    let reading = pin!(async {
        match account.provider.as_str() {
            "claude" => read_claude(transport, account, token).await,
            _ => read_codex(transport, account, token).await,
        }
    });
    let list = match select(reading, clock.sleep(READ_TIME)).await {
        Either::Left((read, _)) => read?,
        Either::Right(_) => {
            return Err(format!("no model list within {} seconds", READ_TIME / 1000))
        }
    };
    if list.models.is_empty() {
        return Err("the provider listed no models".into());
    }
    Ok(list)
}

/// Fill in what neither provider says of its models from what is already known of them.
pub(crate) fn complete(list: &mut ModelList, known: &ModelCatalog) {
    for model in &mut list.models {
        for old in known
            .lists
            .values()
            .flat_map(|list| &list.models)
            .filter(|old| old.id == model.id)
        {
            if model.description.is_empty() {
                model.description.clone_from(&old.description);
            }
            if model.created == 0 {
                model.created = old.created;
            }
        }
    }
}

async fn read_claude<T: Transport>(
    transport: &T,
    account: &ListAccount,
    token: &str,
) -> Result<ModelList, String> {
    let agent = format!("claude-cli/{} (external, cli)", account.version);
    let headers = [
        (USER_AGENT, agent.as_str()),
        (HeaderName::from_static("anthropic-version"), "2023-06-01"),
        (
            HeaderName::from_static("anthropic-beta"),
            "oauth-2025-04-20",
        ),
        (HeaderName::from_static("x-app"), "cli"),
    ];
    let mut list = ModelList::default();
    let mut after = String::new();
    for _ in 0..MAX_PAGES {
        let mut url = address(account)?;
        url.query_pairs_mut().append_pair("limit", "1000");
        if !after.is_empty() {
            url.query_pairs_mut().append_pair("after_id", &after);
        }
        let page = get(transport, url, token, &headers).await?;
        let entries = page
            .get("data")
            .and_then(Value::as_array)
            .ok_or("the answer is not a model list")?;
        for model in entries.iter().filter_map(claude_model) {
            if !list.models.iter().any(|known| known.id == model.id) {
                list.models.push(model);
            }
        }
        if page.get("has_more") != Some(&Value::Bool(true)) {
            return Ok(list);
        }
        let last = text(&page, "last_id");
        if last.is_empty() || last == after {
            break;
        }
        after = last.into();
    }
    Err("the model list does not end".into())
}

async fn read_codex<T: Transport>(
    transport: &T,
    account: &ListAccount,
    token: &str,
) -> Result<ModelList, String> {
    let agent = format!("codex-tui/{}", account.version);
    let mut headers = vec![
        (USER_AGENT, agent.as_str()),
        (HeaderName::from_static("originator"), "codex-tui"),
    ];
    let chatgpt_id = account
        .credential
        .metadata()
        .get("account_id")
        .and_then(Value::as_str)
        .map(str::trim);
    if let Some(id) = chatgpt_id.filter(|id| !id.is_empty()) {
        headers.push((HeaderName::from_static("chatgpt-account-id"), id));
    }
    let mut url = address(account)?;
    url.query_pairs_mut()
        .append_pair("client_version", &account.version);
    let mut answer = get(transport, url, token, &headers).await?;
    let Some(Value::Array(entries)) = answer.get_mut("models").map(Value::take) else {
        return Err("the answer is not a model list".into());
    };
    let mut list = ModelList::default();
    for entry in entries {
        let Some(model) = codex_model(&entry) else {
            continue;
        };
        let Value::Object(entry) = entry else {
            continue;
        };
        if !list.models.iter().any(|known| known.id == model.id) {
            list.models.push(model);
            list.templates.push(entry);
        }
    }
    Ok(list)
}

fn address(account: &ListAccount) -> Result<Url, String> {
    let urls = provider_urls(&account.provider).ok_or("the provider has no model lists")?;
    Url::parse(urls.models).map_err(|error| error.to_string())
}

async fn get<T: Transport>(
    transport: &T,
    url: Url,
    token: &str,
    given: &[(HeaderName, &str)],
) -> Result<Value, String> {
    let mut bearer = HeaderValue::try_from(format!("Bearer {token}"))
        .map_err(|_| "the access token is not usable")?;
    bearer.set_sensitive(true);
    let mut headers = HeaderMap::new();
    for (name, value) in given {
        headers.insert(
            name,
            HeaderValue::from_str(value).map_err(|_| format!("the {name} header is not usable"))?,
        );
    }
    headers.insert(AUTHORIZATION, bearer);
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));

    let failed = |error: TransportError| error.0.replace(token, "[redacted]");
    let request = UpstreamRequest {
        method: Method::GET,
        url: url.into(),
        headers,
        body: Vec::new(),
    };
    let mut answer = transport.send(request).await.map_err(failed)?;
    if !answer.status.is_success() {
        return Err(format!(
            "model list returned HTTP {}",
            answer.status.as_u16()
        ));
    }
    let mut body = Vec::new();
    while let Some(piece) = answer.body.chunk().await.map_err(failed)? {
        if body.len() + piece.len() > MAX_ANSWER {
            return Err("the model list is too large".into());
        }
        body.extend_from_slice(&piece);
    }
    // serde's own message can quote the answer.
    serde_json::from_slice(&body).map_err(|_| "the model list is not JSON".into())
}

/// Adaptive thinking takes the listed efforts, and thinking that is `enabled` a token budget.
/// Efforts without adaptive thinking are left out: the model refuses them.
fn claude_model(entry: &Value) -> Option<CatalogModel> {
    let id = text(entry, "id");
    if id.is_empty() || !matches!(text(entry, "type"), "" | "model") {
        return None;
    }
    let supported = |what: &str| {
        let found = entry.pointer(&format!("/capabilities/{what}/supported"));
        found == Some(&Value::Bool(true))
    };
    let output_limit = whole(entry, "max_tokens");
    let (adaptive, budget) = (
        supported("thinking/types/adaptive"),
        supported("thinking/types/enabled"),
    );
    let thinking = (supported("thinking") && (adaptive || budget)).then(|| ThinkingSupport {
        min_budget: budget.then_some(MIN_BUDGET),
        max_budget: output_limit.filter(|_| budget),
        zero_allowed: true,
        dynamic_allowed: adaptive,
        levels: levels(|level| adaptive && supported(&format!("effort/{level}"))),
    });
    let mut input_modalities = vec!["text".to_string()];
    if supported("image_input") {
        input_modalities.push("image".into());
    }
    Some(CatalogModel {
        id: id.into(),
        object: "model".into(),
        created: parse_time(text(entry, "created_at")).map_or(0, |at| at.div_euclid(1000)),
        owned_by: "anthropic".into(),
        kind: "claude".into(),
        display_name: text(entry, "display_name").into(),
        description: String::new(),
        context_length: whole(entry, "max_input_tokens"),
        output_limit,
        input_modalities,
        output_modalities: vec!["text".into()],
        thinking,
    })
}

fn codex_model(entry: &Value) -> Option<CatalogModel> {
    let id = text(entry, "slug");
    if id.is_empty() {
        return None;
    }
    let array = |name: &str| {
        entry
            .get(name)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
    };
    let efforts: Vec<String> = array("supported_reasoning_levels")
        .map(|level| text(level, "effort").to_lowercase())
        .collect();
    let mut levels = levels(|level| efforts.iter().any(|effort| effort == level));
    // Codex's Persistent mode is `disabled` on the wire. It comes last, so that the first level
    // stays the lowest real effort, which `none` falls back to.
    if !levels.is_empty() && efforts.iter().any(|effort| effort == "persistent") {
        levels.push("disabled".into());
    }
    let mut input_modalities: Vec<String> = array("input_modalities")
        .filter_map(Value::as_str)
        .map(|modality| modality.trim().to_string())
        .filter(|modality| !modality.is_empty())
        .collect();
    if input_modalities.is_empty() {
        input_modalities.push("text".into());
    }
    Some(CatalogModel {
        id: id.into(),
        object: "model".into(),
        created: 0,
        owned_by: "openai".into(),
        kind: "openai".into(),
        display_name: text(entry, "display_name").into(),
        description: text(entry, "description").into(),
        context_length: whole(entry, "context_window"),
        output_limit: None,
        input_modalities,
        output_modalities: vec!["text".into()],
        thinking: (!levels.is_empty()).then(|| ThinkingSupport {
            levels,
            ..Default::default()
        }),
    })
}

fn levels(supported: impl Fn(&str) -> bool) -> Vec<String> {
    LEVELS
        .into_iter()
        .filter(|level| supported(level))
        .map(String::from)
        .collect()
}

fn text<'a>(entry: &'a Value, name: &str) -> &'a str {
    entry
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
}

fn whole(entry: &Value, name: &str) -> Option<u64> {
    entry
        .get(name)
        .and_then(Value::as_f64)
        .filter(|n| *n >= 1.0)
        .map(|n| n as u64)
}
