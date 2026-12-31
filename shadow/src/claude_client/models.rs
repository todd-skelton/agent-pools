//! Native provisioning of the shared catalog and named, explicitly configured Claude agents.
//! No login, workspace trust, tool permission or selected/default model is changed here. While
//! the pool hides models (`visibleModelFamilies`), `availableModels` is set to the models it
//! shows, so Claude Code's own lineup follows the pool too; disable restores the user's.
use super::private;
use futures_util::StreamExt;
use pools_gateway::model_catalog::{AutoCompact, Catalog};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

const STATE: &str = "model-picker-state.json";
/// Claude Code's own setting.
const SWITCH: &str = "switchModelsOnFlag";
const LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

fn invalid(message: &str) -> std::io::Error {
    std::io::Error::other(message)
}

/// The version-free name an agent is known by: `gpt-6.3-astra` is `astra`, `claude-opus-5-5` is
/// `opus`. A version bump rewrites the same agent file, so prompts and skills that name
/// `pool-astra-high` keep working. An id without a version, or two current models that would
/// share a name, keep the full id.
fn agent_names(catalog: &Catalog) -> BTreeMap<&str, String> {
    let short = |id: &str| {
        let (name, version) = crate::codex_catalog::family(id);
        if version.is_empty() {
            return id.to_string();
        }
        let name = name.strip_prefix("gpt-").or_else(|| name.strip_prefix("claude-")).unwrap_or(&name).to_string();
        if name.is_empty() { id.to_string() } else { name }
    };
    let mut seen = BTreeMap::<String, usize>::new();
    for model in &catalog.models {
        *seen.entry(short(&model.id)).or_default() += 1;
    }
    catalog
        .models
        .iter()
        .map(|m| {
            let name = short(&m.id);
            (m.id.as_str(), if seen[&name] == 1 { name } else { m.id.clone() })
        })
        .collect()
}

fn agents(catalog: &Catalog) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    let names = agent_names(catalog);
    for model in catalog.shown() {
        for effort in model
            .admitted_efforts
            .iter()
            .filter(|e| LEVELS.contains(&e.as_str()))
        {
            let name = format!("pool-{}-{effort}", names[model.id.as_str()]);
            let window = model.auto_compact_window.map(|n| format!("autoCompactWindow: {n}\n")).unwrap_or_default();
            let text = format!(
                "---\nname: {name}\ndescription: Agent Pools {}/{}, {effort} effort. Only when named or picked from the pool's model guide.\nmodel: {}\neffort: {effort}\n{window}---\n\nYou are a delegated coding agent hosted by Claude Code. Your configured inference provider is {}, model {}, reasoning effort {effort}. Follow the runtime identity supplied with each request if the caller explicitly overrides this selection. Preserve inherited permission rules. Inspect and verify the assigned work, stay within its scope, and report results and changed files to the parent. Do not infer your provider from the Claude Code host name.\n",
                model.provider, model.id, model.id, model.provider, model.id
            );
            files.insert(format!("{name}.md"), text);
        }
    }
    files
}

/// Each OpenAI picker choice's auto-compact window, keyed by its `pool--<model>--<effort>` id as
/// `modelSettings` names it, and by the plain model id too (`--model gpt-…`, `/model gpt-…`
/// and the pool subagents' `model:` reach the splitter that way). Claude Code knows nothing of
/// an OpenAI model's window (it assumes 1M for an id it does not recognize, or the profile's
/// own `autoCompactWindow`), so without this a GPT session runs far past its real window before
/// compacting. Claude choices are left to Claude Code's own per-model default: it reads a
/// `pool--claude-…` entry as the Claude model's own, so writing one would also set the window
/// of that model used directly.
fn compact_windows(catalog: &Catalog) -> BTreeMap<String, u64> {
    let windows: BTreeMap<&str, u64> = catalog
        .models
        .iter()
        .filter(|m| m.provider == "openai")
        .filter_map(|m| Some((m.id.as_str(), m.auto_compact_window?)))
        .collect();
    let mut out = BTreeMap::new();
    for option in catalog.picker()["options"].as_array().into_iter().flatten() {
        let Some(id) = option["model"].as_str() else { continue };
        let Some(model) = id.strip_prefix("pool--").and_then(|rest| rest.rsplit_once("--")).map(|(model, _)| model) else { continue };
        let Some(&window) = windows.get(model) else { continue };
        out.insert(id.to_string(), window);
        out.insert(model.to_string(), window);
    }
    out
}

/// `settings.modelSettings[id].autoCompactWindow`.
fn saved_window<'a>(settings: &'a Value, id: &str) -> Option<&'a Value> {
    settings.get("modelSettings")?.get(id)?.get("autoCompactWindow")
}

/// Brings the windows this provisioning owns in `settings.modelSettings` from `owned` to
/// `desired` and answers the ones it owns afterwards. A window the user changed or set
/// (through `/autocompact` or by hand) is theirs: it is never changed or removed. An entry
/// left empty is removed, and `modelSettings` too when it was not there before.
fn reconcile_windows(settings: &mut Value, owned: &BTreeMap<String, u64>, desired: &BTreeMap<String, u64>, had_model_settings: bool) -> std::io::Result<BTreeMap<String, u64>> {
    if settings.get("modelSettings").is_some_and(|m| !m.is_object()) {
        return Err(invalid("Claude settings modelSettings must be an object; left untouched"));
    }
    let mut kept = BTreeMap::new();
    for (id, value) in owned {
        if saved_window(settings, id) != Some(&json!(value)) {
            continue;
        }
        let entries = settings["modelSettings"].as_object_mut().unwrap();
        let entry = entries.get_mut(id).and_then(Value::as_object_mut).unwrap();
        entry.remove("autoCompactWindow");
        if entry.is_empty() {
            entries.remove(id);
        }
    }
    for (id, value) in desired {
        if saved_window(settings, id).is_some() {
            continue;
        }
        let root = settings.as_object_mut().unwrap();
        let entries = root.entry("modelSettings").or_insert_with(|| json!({})).as_object_mut().unwrap();
        let entry = entries.entry(id.clone()).or_insert_with(|| json!({}));
        let Some(entry) = entry.as_object_mut() else { continue };
        entry.insert("autoCompactWindow".into(), json!(value));
        kept.insert(id.clone(), *value);
    }
    if !had_model_settings && settings.get("modelSettings").is_some_and(|m| m.as_object().is_some_and(serde_json::Map::is_empty)) {
        settings.as_object_mut().unwrap().remove("modelSettings");
    }
    Ok(kept)
}

/// The models Claude Code goes on with when `model`'s safeguards flag a request, one for each kind
/// (<https://code.claude.com/docs/en/model-config#automatic-model-fallback>). Without one of them on
/// the list the session stops with the refusal.
fn fallbacks(model: &str) -> &'static [&'static str] {
    match model {
        "claude-fable-5-2" => &["claude-opus-4-8", "claude-opus-5", "claude-fable-5-1"],
        "claude-opus-5-6" => &["claude-opus-4-8", "claude-opus-5", "claude-opus-5-5"],
        "claude-fable-5-1" | "claude-fable-5" | "claude-opus-5-5" => &["claude-opus-4-8", "claude-opus-5"],
        "claude-opus-5" => &["claude-opus-4-8"],
        "claude-sonnet-5-6" => &["claude-sonnet-5", "claude-sonnet-5-5"],
        "claude-sonnet-5-5" => &["claude-sonnet-5"],
        _ => &[],
    }
}

/// Has Claude Code switch models after a flagged request without asking, which would stop a session
/// nobody watches. Answers whether the setting is this program's: only one the user never set is, and
/// one the user changes is theirs from then on.
fn reconcile_switch(settings: &mut Value, owned: Option<bool>, disable: bool) -> Option<bool> {
    let root = settings.as_object_mut().unwrap();
    let ours = match owned {
        None => !root.contains_key(SWITCH),
        Some(ours) => ours && root.get(SWITCH) == Some(&Value::Bool(true)),
    };
    if disable {
        if ours && owned.is_some() {
            root.remove(SWITCH);
        }
        return None;
    }
    if ours {
        root.insert(SWITCH.into(), json!(true));
    }
    Some(ours)
}

/// The `availableModels` the pool's visibility policy asks for: each shown model's plain id, what
/// Claude Code falls back to from it, and its picker choices. `None` while the pool shows every model.
fn allowlist(catalog: &Catalog) -> Option<Value> {
    if !catalog.hides_any() {
        return None;
    }
    let mut ids: Vec<String> = catalog.shown().map(|m| m.id.clone()).collect();
    // Claude Code moves a flagged request only to a model on this list.
    for model in catalog.shown() {
        for fallback in fallbacks(&model.id) {
            if !ids.iter().any(|id| id == fallback) {
                ids.push(fallback.to_string());
            }
        }
    }
    ids.extend(catalog.picker()["options"].as_array().into_iter().flatten().filter_map(|o| o["model"].as_str().map(str::to_string)));
    Some(json!(ids))
}

/// Brings `settings.availableModels` to `desired` and answers the state to keep for it
/// (`{"had", "previous", "applied"}`). The list is owned only while it is the one last
/// applied: once the user changes it, it is theirs (`{"applied": null}`) until disable. With
/// `desired` `None` an owned list goes back to what it was before the first run.
fn reconcile_allowlist(settings: &mut Value, owned: Option<&Value>, desired: Option<Value>, disable: bool) -> Option<Value> {
    let root = settings.as_object_mut().unwrap();
    if let Some(o) = owned
        && (o["applied"].is_null() || root.get("availableModels") != Some(&o["applied"]))
    {
        return (!disable).then(|| json!({"applied": null}));
    }
    let (had, previous) = owned.map_or_else(
        || (root.contains_key("availableModels"), root.get("availableModels").cloned().unwrap_or(Value::Null)),
        |o| (o["had"] == true, o["previous"].clone()),
    );
    match desired {
        Some(list) => {
            root.insert("availableModels".into(), list.clone());
            Some(json!({"had": had, "previous": previous, "applied": list}))
        }
        None => {
            if owned.is_some() {
                if had {
                    root.insert("availableModels".into(), previous);
                } else {
                    root.remove("availableModels");
                }
            }
            None
        }
    }
}

fn owned_file(name: &str) -> bool {
    name.len() <= 200
        && name
            .strip_prefix("pool-")
            .and_then(|s| s.strip_suffix(".md"))
            .is_some_and(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
}

/// Where the catalog is read: `catalogOrigin` when the pool's inference origin is not its
/// gateway (a pool whose proxy and gateway are served on different ports), else `poolOrigin`.
pub(super) fn catalog_origin(config: &Value) -> &str {
    config["catalogOrigin"].as_str().unwrap_or_else(|| config["poolOrigin"].as_str().unwrap_or_default())
}

/// `GET <path>` from the pool's gateway with this machine's key: the status and at most `limit`
/// bytes of the answer.
pub(super) async fn pool_get(profile: &Path, path: &str, limit: usize, timeout: Duration) -> std::io::Result<(u16, Vec<u8>)> {
    pool_call(profile, &super::key::default_file(profile), reqwest::Method::GET, path, None, limit, timeout).await
}

/// `pool_get` with any method, JSON body and key file.
pub(super) async fn pool_call(
    profile: &Path,
    key_file: &Path,
    method: reqwest::Method,
    path: &str,
    body: Option<&Value>,
    limit: usize,
    timeout: Duration,
) -> std::io::Result<(u16, Vec<u8>)> {
    let config = super::config(profile)?;
    let origin = catalog_origin(&config);
    let url = reqwest::Url::parse(origin).map_err(|_| invalid("Invalid pool origin"))?;
    let local = url.host_str().is_some_and(|h| {
        h == "localhost" || h.parse::<std::net::IpAddr>().is_ok_and(|a| a.is_loopback())
    });
    if !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || !(url.scheme() == "https" || (url.scheme() == "http" && local))
    {
        return Err(invalid("Catalog requires HTTPS or loopback HTTP origin"));
    }
    let key = super::key::read(key_file)?;
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(timeout)
        .build()
        .map_err(|_| invalid("Catalog client unavailable"))?;
    let mut request = http.request(method, format!("{}{path}", origin.trim_end_matches('/'))).bearer_auth(key);
    if let Some(body) = body {
        request = request.header("content-type", "application/json").body(body.to_string());
    }
    let response = request
        .send()
        .await
        .map_err(|e| {
            // Whoever may send something once only has to know that this never went out.
            let kind = if e.is_connect() { std::io::ErrorKind::ConnectionRefused } else { std::io::ErrorKind::Other };
            std::io::Error::new(kind, "Pool gateway unavailable")
        })?;
    let status = response.status().as_u16();
    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| invalid("Pool gateway transfer failed"))?;
        if bytes.len() + chunk.len() > limit {
            return Err(invalid("Pool gateway answer exceeds size limit"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((status, bytes))
}

pub(super) async fn fetch(profile: &Path) -> std::io::Result<Catalog> {
    let (status, bytes) = pool_get(profile, "/v1/agent-pools/models?autoCompact=1&visibility=1", 1024 * 1024, Duration::from_secs(30)).await?;
    if !(200..300).contains(&status) {
        return Err(invalid("Pool model catalog rejected; no settings changed"));
    }
    let catalog: Catalog = serde_json::from_slice(&bytes).map_err(|_| invalid("Invalid pool model catalog"))?;
    // A gateway that predates the windows sends none; the defaults stand in.
    Ok(catalog.fill_auto_compact(&AutoCompact::default()))
}

pub(crate) fn parse(path: &Path) -> std::io::Result<Catalog> {
    if std::fs::metadata(path)?.len() > 1024 * 1024 {
        return Err(invalid("Catalog exceeds size limit"));
    }
    let value = crate::live::read_json(path)?;
    if value["schema"] == pools_gateway::model_catalog::SCHEMA {
        serde_json::from_value(value).map_err(|_| invalid("Invalid model catalog"))
    } else {
        Ok(Catalog::from_registry(&value))
    }
}

pub async fn command(args: &[String]) -> std::io::Result<()> {
    if !(3..=4).contains(&args.len())
        || !matches!(args[0].as_str(), "configure" | "preview" | "disable")
    {
        return Err(invalid(
            "Usage: claude-models configure|preview|disable <client-dir> <claude-config-dir> [catalog-or-registry.json]",
        ));
    }
    let profile = Path::new(&args[1]);
    let config = std::fs::canonicalize(&args[2])?;
    if !config.is_dir() {
        return Err(invalid("Claude config must be an existing directory"));
    }
    if args[0] == "disable" {
        if args.len() != 3 {
            return Err(invalid("Disable does not accept a catalog argument"));
        }
        println!("{}", install(profile, &config, None)?);
        super::skill::remove(&config);
        super::bridge::tools::remove(profile).await;
        super::bridge::wake::remove(profile).await;
        super::notice::remove(profile, &config);
        return Ok(());
    }
    let catalog = match args.get(3) {
        Some(path) => parse(Path::new(path))?.fill_auto_compact(&AutoCompact::default()),
        None => fetch(profile).await?,
    };
    catalog.validate().map_err(invalid)?;
    if args[0] == "preview" {
        println!(
            "{}",
            json!({"schema":catalog.schema,"models":catalog.picker()["options"].as_array().map_or(0, Vec::len),"agents":agents(&catalog).len(),"changesApplied":false})
        );
        return Ok(());
    }
    println!("{}", install(profile, &config, Some(catalog))?);
    super::skill::provide(profile, &config);
    Ok(())
}

/// What one catalog refresh did to the Claude profile.
pub enum Refresh {
    Unchanged,
    Changed { catalog: Catalog, summary: Value },
}

/// Whether `claude-models configure` manages this profile (and was not disabled since). The
/// splitter's periodic refresh re-provisions only such a profile; nothing is opted in by it.
pub fn managed(profile: &Path) -> bool {
    profile.join(STATE).exists()
}

/// The Claude config directory `configure` manages for this profile, if any.
pub(super) fn managed_directory(profile: &Path) -> Option<PathBuf> {
    let state = crate::live::read_json(&profile.join(STATE)).ok()?;
    state["configDirectory"].as_str().map(PathBuf::from)
}

/// The splitter's periodic refresh: when the pool's current models change (a promoted version
/// replaces its predecessor, an effort is admitted or withdrawn), re-provision a managed profile
/// with the same checks as a manual run. An unchanged catalog writes nothing.
pub(super) fn apply(profile: &Path, catalog: Catalog) -> std::io::Result<Refresh> {
    let state = crate::live::read_json(&profile.join(STATE))?;
    let config = state["configDirectory"]
        .as_str()
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .ok_or_else(|| invalid("Managed model settings name no Claude config directory"))?;
    catalog.validate().map_err(invalid)?;
    let current = crate::live::read_json(&profile.join("model-catalog.json"))
        .ok()
        .and_then(|v| serde_json::from_value::<Catalog>(v).ok());
    // The registry's timestamp changes every hour; only the models matter.
    if current.is_some_and(|c| c.models == catalog.models) {
        return Ok(Refresh::Unchanged);
    }
    let summary = install(profile, &config, Some(catalog.clone()))?;
    Ok(Refresh::Changed { catalog, summary })
}

fn install(profile: &Path, config: &Path, catalog: Option<Catalog>) -> std::io::Result<Value> {
    let settings_path = config.join("settings.json");
    let original = std::fs::read(&settings_path)?;
    let mut settings: Value =
        serde_json::from_slice(original.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&original))
            .map_err(|_| invalid("Invalid Claude settings"))?;
    if !settings.is_object() {
        return Err(invalid("Claude settings must be an object"));
    }
    let state_path = profile.join(STATE);
    let previous = if state_path.exists() {
        Some(crate::live::read_json(&state_path)?)
    } else {
        None
    };
    if let Some(state) = &previous
        && (state["schema"] != "agent-pools-claude-model-settings/v1"
            || state["configDirectory"] != config.to_string_lossy().as_ref()
            || settings.get("modelPicker") != state.get("appliedPicker")
            || !state["appliedPicker"].is_object()
            || !state["hadPicker"].is_boolean()
            || state.get("previousPicker").is_none()
            || !state["files"].is_object())
    {
        return Err(invalid(
            "Managed model picker changed or belongs to another profile; left untouched",
        ));
    }
    if previous.is_none() && profile.join("model-catalog.json").exists() {
        return Err(invalid(
            "Unmanaged model catalog already exists; left untouched",
        ));
    }
    let directory = config.join("agents");
    let old_files = previous
        .as_ref()
        .and_then(|s| s["files"].as_object())
        .cloned()
        .unwrap_or_default();
    for (name, expected) in &old_files {
        if !owned_file(name)
            || !expected.is_string()
            || std::fs::read_to_string(directory.join(name))
                .ok()
                .as_deref()
                != expected.as_str()
        {
            return Err(invalid(
                "Generated agent changed or has an unsafe name; left untouched",
            ));
        }
    }
    let desired = catalog.as_ref().map(agents).unwrap_or_default();
    // An existing file byte-identical to the generated one holds nothing to lose: it is taken
    // over (a copy made by hand, or by a run whose state was lost). Anything else is the user's.
    for (name, text) in &desired {
        let path = directory.join(name);
        if path.exists()
            && !old_files.contains_key(name)
            && std::fs::read(&path).ok().as_deref() != Some(text.as_bytes())
        {
            return Err(invalid(
                "Agent filename collision; existing agent left untouched",
            ));
        }
    }
    let (had_picker, old_picker) = previous.as_ref().map_or_else(
        || {
            (
                settings.get("modelPicker").is_some(),
                settings["modelPicker"].clone(),
            )
        },
        |s| (s["hadPicker"] == true, s["previousPicker"].clone()),
    );
    // The auto-compact windows a previous run wrote, and whether `modelSettings` was there
    // before the first one (a state from before windows were managed has neither).
    let owned_windows: BTreeMap<String, u64> = previous
        .as_ref()
        .and_then(|s| s["autoCompactWindows"].as_object())
        .map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_u64()?))).collect())
        .unwrap_or_default();
    let had_model_settings = previous
        .as_ref()
        .and_then(|s| s["hadModelSettings"].as_bool())
        .unwrap_or_else(|| settings.get("modelSettings").is_some());
    let owned_allowlist = previous.as_ref().and_then(|s| s.get("availableModels")).filter(|v| v.is_object()).cloned();
    let owned_switch = previous.as_ref().and_then(|s| s[SWITCH].as_bool());
    let next_state = if let Some(catalog) = &catalog {
        settings["modelPicker"] = catalog.picker();
        let windows = reconcile_windows(&mut settings, &owned_windows, &compact_windows(catalog), had_model_settings)?;
        let allowed = reconcile_allowlist(&mut settings, owned_allowlist.as_ref(), allowlist(catalog), false);
        let mut state = json!({"schema":"agent-pools-claude-model-settings/v1","configDirectory":config.to_string_lossy(),"hadPicker":had_picker,"previousPicker":old_picker,"appliedPicker":settings["modelPicker"],"files":desired,"autoCompactWindows":windows,"hadModelSettings":had_model_settings});
        if let Some(allowed) = allowed {
            state["availableModels"] = allowed;
        }
        state[SWITCH] = json!(reconcile_switch(&mut settings, owned_switch, false));
        Some(state)
    } else {
        if previous.is_none() {
            return Err(invalid("No managed model settings to disable"));
        }
        if had_picker {
            settings["modelPicker"] = old_picker;
        } else {
            settings.as_object_mut().unwrap().remove("modelPicker");
        }
        reconcile_windows(&mut settings, &owned_windows, &BTreeMap::new(), had_model_settings)?;
        reconcile_allowlist(&mut settings, owned_allowlist.as_ref(), None, true);
        reconcile_switch(&mut settings, owned_switch, true);
        None
    };
    private::directory(profile)?;
    std::fs::create_dir_all(&directory)?;
    let backup = profile
        .join("backups")
        .join(format!("models-{}", uuid::Uuid::new_v4().simple()));
    private::directory(&backup)?;
    private::write(&backup.join("settings.json"), &original)?;
    let mut writes: BTreeMap<PathBuf, Option<Vec<u8>>> = BTreeMap::new();
    writes.insert(
        settings_path.clone(),
        Some(serde_json::to_vec_pretty(&settings)?),
    );
    for name in old_files.keys() {
        writes.insert(directory.join(name), None);
    }
    for (name, text) in &desired {
        writes.insert(directory.join(name), Some(text.as_bytes().to_vec()));
    }
    writes.insert(
        state_path,
        next_state
            .map(|s| serde_json::to_vec_pretty(&s))
            .transpose()?,
    );
    writes.insert(
        profile.join("model-catalog.json"),
        catalog
            .as_ref()
            .map(serde_json::to_vec_pretty)
            .transpose()?,
    );
    let before: BTreeMap<_, _> = writes
        .keys()
        .map(|p| match std::fs::symlink_metadata(p) {
            Ok(m) if m.is_file() && !m.file_type().is_symlink() => {
                Ok((p.clone(), Some(std::fs::read(p)?)))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((p.clone(), None)),
            _ => Err(invalid(
                "Model provisioning target is not a regular writable file; left untouched",
            )),
        })
        .collect::<std::io::Result<_>>()?;
    if std::fs::read(&settings_path)? != original {
        return Err(invalid(
            "Claude settings changed during provisioning; left untouched",
        ));
    }
    let apply = |path: &Path, bytes: &Option<Vec<u8>>| -> std::io::Result<()> {
        match bytes {
            Some(b) => private::write(path, b),
            None if path.exists() => std::fs::remove_file(path),
            None => Ok(()),
        }
    };
    for (path, bytes) in &writes {
        if let Err(error) = apply(path, bytes) {
            let mut rollback_failed = false;
            for (path, bytes) in &before {
                rollback_failed |= apply(path, bytes).is_err();
            }
            return Err(if rollback_failed {
                invalid("Model provisioning and rollback failed; protected backup retained")
            } else {
                error
            });
        }
    }
    Ok(json!({"models":catalog.as_ref().map_or(0, |c| c.picker()["options"].as_array().map_or(0, Vec::len)),"agents":desired.len(),"permissionsChanged":false,"loginChanged":false,"trustChanged":false,"restartRequired":true}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn catalog_origin_prefers_its_own_setting() {
        let pool = json!({"poolOrigin":"https://pool.example.ts.net:8317"});
        assert_eq!(catalog_origin(&pool), "https://pool.example.ts.net:8317");
        let both = json!({"poolOrigin":"https://pool.example.ts.net:8317","catalogOrigin":"https://pool.example.ts.net:8330"});
        assert_eq!(catalog_origin(&both), "https://pool.example.ts.net:8330");
    }

    #[test]
    fn generated_agents_are_explicit_and_do_not_grant_permissions() {
        let c = Catalog::from_registry(
            &json!({"models":{"gpt-test":{"role":"current","provider":"codex","efforts":["low","high"],"admittedEfforts":["high"]},
                "gpt-retired":{"role":"historical","provider":"codex","efforts":["high"],"admittedEfforts":["high"]}}}),
        );
        let files = agents(&c);
        assert_eq!(files.len(), 1);
        let text = &files["pool-gpt-test-high.md"];
        assert!(text.contains("model: gpt-test\neffort: high"));
        // Every session lists each agent's description, so it stays one short line.
        let description = text
            .lines()
            .find_map(|l| l.strip_prefix("description: "))
            .unwrap();
        assert!(
            description.starts_with("Agent Pools ")
                && description.ends_with("/gpt-test, high effort. Only when named or picked from the pool's model guide.")
        );
        assert!(!text.contains("permissionMode:") && !text.contains("allowedTools:"));
        assert!(!owned_file("pool-../escape.md"));
        assert!(!owned_file("unowned.md"));
    }
    #[test]
    fn refresh_reprovisions_only_when_current_models_change() {
        let root = std::env::temp_dir().join(format!(
            "claude-model-refresh-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let profile = root.join("client");
        let config = root.join("claude");
        std::fs::create_dir_all(&config).unwrap();
        let config = std::fs::canonicalize(config).unwrap();
        std::fs::write(config.join("settings.json"), r#"{"model":"original"}"#).unwrap();
        let catalog = |id: &str, at: &str| {
            Catalog::from_registry(&json!({"generatedAt":at,"models":{
                id:{"role":"current","provider":"codex","efforts":["medium","high"],"admittedEfforts":["high"]}}}))
        };
        install(&profile, &config, Some(catalog("gpt-6.2-test", "2026-12-11T18:15:00.000Z"))).unwrap();
        let backups = || std::fs::read_dir(profile.join("backups")).unwrap().count();
        let before = backups();
        // A new registry timestamp with the same models writes nothing.
        assert!(matches!(
            apply(&profile, catalog("gpt-6.2-test", "2026-12-11T19:15:00.000Z")).unwrap(),
            Refresh::Unchanged
        ));
        assert_eq!(backups(), before);
        // A promoted version replaces its predecessor's agents and picker entries.
        let Refresh::Changed { catalog: applied, .. } =
            apply(&profile, catalog("gpt-6.3-test", "2026-12-11T20:15:00.000Z")).unwrap()
        else {
            panic!("expected a change");
        };
        assert_eq!(applied.models[0].id, "gpt-6.3-test");
        // The agent keeps its version-free name; only the model it pins changes.
        let agent = config.join("agents/pool-test-high.md");
        assert!(std::fs::read_to_string(&agent).unwrap().contains("model: gpt-6.3-test\n"));
        assert_eq!(std::fs::read_dir(config.join("agents")).unwrap().count(), 1);
        let settings = crate::live::read_json(&config.join("settings.json")).unwrap();
        assert_eq!(settings["model"], "original");
        assert_eq!(settings["modelPicker"]["options"][0]["model"], "pool--gpt-6.3-test--high");
        // A user edit to a generated agent still stops provisioning, as a manual run does.
        std::fs::write(&agent, "user edit").unwrap();
        assert!(apply(&profile, catalog("gpt-6.4-test", "2026-12-11T21:15:00.000Z")).is_err());
        assert_eq!(std::fs::read_to_string(&agent).unwrap(), "user edit");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn agents_are_named_by_family_without_a_version() {
        let c = Catalog::from_registry(&json!({"models":{
            "gpt-6.3-astra":{"role":"current","provider":"codex","efforts":["high"],"admittedEfforts":["high"]},
            "claude-opus-5-5":{"role":"current","provider":"claude","efforts":["high"],"admittedEfforts":["high"]},
            "codex-auto-review":{"role":"current","provider":"codex","efforts":["high"],"admittedEfforts":["high"]},
            "gpt-7-luna":{"role":"current","provider":"codex","efforts":["low"],"admittedEfforts":["low"]},
            "claude-7-luna":{"role":"current","provider":"claude","efforts":["low"],"admittedEfforts":["low"]}}}));
        let files = agents(&c);
        let names: Vec<&str> = files.keys().map(String::as_str).collect();
        assert_eq!(names, ["pool-astra-high.md", "pool-claude-7-luna-low.md", "pool-codex-auto-review-high.md", "pool-gpt-7-luna-low.md", "pool-opus-high.md"]);
        assert!(files["pool-astra-high.md"].contains("model: gpt-6.3-astra\n"));
    }

    #[test]
    fn a_profile_is_managed_only_after_configure() {
        let profile = std::env::temp_dir().join(format!(
            "claude-model-unmanaged-{}",
            uuid::Uuid::new_v4().simple()
        ));
        assert!(!managed(&profile));
        assert!(!profile.exists());
    }

    fn windowed() -> Catalog {
        Catalog::from_registry(&json!({"models":{
            "gpt-test":{"role":"current","provider":"codex","efforts":["medium","high"],"admittedEfforts":["medium","high"]},
            "claude-test-5":{"role":"current","provider":"claude","efforts":["high"],"admittedEfforts":["high"]}}}))
        .with_auto_compact(&AutoCompact::default())
    }

    #[test]
    fn agents_carry_their_auto_compact_window() {
        let files = agents(&windowed());
        assert!(files["pool-gpt-test-high.md"].contains("model: gpt-test\neffort: high\nautoCompactWindow: 272000\n---\n"));
        assert!(files["pool-test-high.md"].contains("model: claude-test-5\neffort: high\nautoCompactWindow: 400000\n---\n"));
        // A catalog without windows writes the frontmatter as before.
        let plain = agents(&Catalog::from_registry(&json!({"models":{"gpt-test":{"role":"current","provider":"codex","efforts":["high"],"admittedEfforts":["high"]}}})));
        assert!(!plain["pool-gpt-test-high.md"].contains("autoCompactWindow"));
    }

    #[test]
    fn openai_choices_get_a_window_the_user_can_still_change() {
        let root = std::env::temp_dir().join(format!("claude-model-windows-{}", uuid::Uuid::new_v4().simple()));
        let profile = root.join("client");
        let config = root.join("claude");
        std::fs::create_dir_all(&config).unwrap();
        let config = std::fs::canonicalize(config).unwrap();
        let settings = json!({"model":"original","modelSettings":{"claude-opus-5-5":{"effortLevel":"high"}}});
        std::fs::write(config.join("settings.json"), serde_json::to_vec(&settings).unwrap()).unwrap();
        install(&profile, &config, Some(windowed())).unwrap();
        let read = || crate::live::read_json(&config.join("settings.json")).unwrap();
        let applied = read();
        let model_settings = applied["modelSettings"].as_object().unwrap();
        assert_eq!(model_settings["pool--gpt-test--medium"], json!({"autoCompactWindow":272000}));
        assert_eq!(model_settings["pool--gpt-test--high"], json!({"autoCompactWindow":272000}));
        // The plain id (`--model gpt-test`, a subagent's `model:`) gets the same window, once.
        assert_eq!(model_settings["gpt-test"], json!({"autoCompactWindow":272000}));
        assert_eq!(model_settings.len(), 4);
        // Claude choices keep Claude Code's own per-model default; the user's entry is kept.
        assert!(!model_settings.keys().any(|k| k.contains("claude-test")));
        assert_eq!(model_settings["claude-opus-5-5"], json!({"effortLevel":"high"}));
        // A new window from the pool replaces the one written before.
        let wider = windowed().with_auto_compact(&AutoCompact { openai: 300_000, anthropic: 400_000 });
        install(&profile, &config, Some(wider.clone())).unwrap();
        assert_eq!(read()["modelSettings"]["pool--gpt-test--high"]["autoCompactWindow"], 300000);
        assert_eq!(read()["modelSettings"]["gpt-test"]["autoCompactWindow"], 300000);
        // `/autocompact 500k` on one choice is the user's from then on.
        let mut edited = read();
        edited["modelSettings"]["pool--gpt-test--high"]["autoCompactWindow"] = json!(500000);
        edited["modelSettings"]["pool--gpt-test--high"]["effortLevel"] = json!("high");
        std::fs::write(config.join("settings.json"), serde_json::to_vec(&edited).unwrap()).unwrap();
        install(&profile, &config, Some(windowed())).unwrap();
        let after = read();
        assert_eq!(after["modelSettings"]["pool--gpt-test--high"], json!({"autoCompactWindow":500000,"effortLevel":"high"}));
        assert_eq!(after["modelSettings"]["pool--gpt-test--medium"]["autoCompactWindow"], 272000);
        // Disable removes only the windows it wrote, and keeps the user's.
        install(&profile, &config, None).unwrap();
        let restored = read();
        assert!(restored.get("modelPicker").is_none());
        assert_eq!(restored["modelSettings"], json!({"claude-opus-5-5":{"effortLevel":"high"},"pool--gpt-test--high":{"autoCompactWindow":500000,"effortLevel":"high"}}));
        std::fs::remove_dir_all(root).unwrap();
    }

    fn shown_only_claude() -> Catalog {
        windowed().with_visibility(&pools_gateway::model_catalog::Visibility::families(["claude-test"]))
    }

    #[test]
    fn the_pool_visibility_policy_sets_the_picker_agents_and_allowlist() {
        let root = std::env::temp_dir().join(format!("claude-model-visibility-{}", uuid::Uuid::new_v4().simple()));
        let profile = root.join("client");
        let config = root.join("claude");
        std::fs::create_dir_all(&config).unwrap();
        let config = std::fs::canonicalize(config).unwrap();
        let settings = json!({"model":"original","availableModels":["claude-sonnet-5-5"]});
        std::fs::write(config.join("settings.json"), serde_json::to_vec(&settings).unwrap()).unwrap();
        let read = || crate::live::read_json(&config.join("settings.json")).unwrap();
        install(&profile, &config, Some(shown_only_claude())).unwrap();
        let applied = read();
        assert_eq!(applied["availableModels"], json!(["claude-test-5", "pool--claude-test-5--high"]));
        assert_eq!(applied["modelPicker"]["options"].as_array().unwrap().len(), 1);
        assert!(applied.get("modelSettings").is_none(), "a hidden GPT model gets no window");
        let agents: Vec<String> = std::fs::read_dir(config.join("agents")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(agents, ["pool-test-high.md"]);
        // Again: nothing to change. Without the policy, the user's list comes back.
        install(&profile, &config, Some(shown_only_claude())).unwrap();
        assert_eq!(read()["availableModels"], applied["availableModels"]);
        install(&profile, &config, Some(windowed())).unwrap();
        assert_eq!(read()["availableModels"], json!(["claude-sonnet-5-5"]));
        assert_eq!(read()["modelPicker"]["options"].as_array().unwrap().len(), 3);
        // A list the user changes after it was applied is theirs, through disable too.
        install(&profile, &config, Some(shown_only_claude())).unwrap();
        let mut edited = read();
        edited["availableModels"] = json!(["claude-test-5"]);
        std::fs::write(config.join("settings.json"), serde_json::to_vec(&edited).unwrap()).unwrap();
        install(&profile, &config, Some(shown_only_claude())).unwrap();
        assert_eq!(read()["availableModels"], json!(["claude-test-5"]));
        install(&profile, &config, None).unwrap();
        assert_eq!(read()["availableModels"], json!(["claude-test-5"]));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_flagged_request_can_go_on_without_asking_unless_the_user_chose_otherwise() {
        let model = |id: &str, family: &str| json!({"id":id,"provider":"anthropic","efforts":["high"],"admittedEfforts":["high"],"hidden":family == "x"});
        let catalog: Catalog = serde_json::from_value(json!({"schema":pools_gateway::model_catalog::SCHEMA,"generatedAt":null,
            "models":[model("claude-opus-5-6", ""), model("claude-sonnet-5-6", "x")]})).unwrap();
        let list = allowlist(&catalog).unwrap();
        let list: Vec<&str> = list.as_array().unwrap().iter().filter_map(Value::as_str).filter(|id| !id.starts_with("pool--")).collect();
        assert_eq!(list, ["claude-opus-5-6", "claude-opus-4-8", "claude-opus-5", "claude-opus-5-5"]);

        let mut settings = json!({});
        assert_eq!(reconcile_switch(&mut settings, None, false), Some(true));
        assert_eq!(settings, json!({"switchModelsOnFlag": true}));
        assert_eq!(reconcile_switch(&mut settings, Some(true), true), None);
        assert_eq!(settings, json!({}));
        // Taken out or changed by the user after it was set, or there before.
        assert_eq!(reconcile_switch(&mut settings, Some(true), false), Some(false));
        assert_eq!(settings, json!({}));
        for (chosen, owned) in [(false, Some(true)), (false, None), (true, None)] {
            let mut settings = json!({"switchModelsOnFlag": chosen});
            assert_eq!(reconcile_switch(&mut settings, owned, false), Some(false));
            reconcile_switch(&mut settings, Some(false), true);
            assert_eq!(settings, json!({"switchModelsOnFlag": chosen}));
        }
    }

    #[test]
    fn an_allowlist_the_pool_added_is_removed_on_disable() {
        let root = std::env::temp_dir().join(format!("claude-model-visibility-{}", uuid::Uuid::new_v4().simple()));
        let profile = root.join("client");
        let config = root.join("claude");
        std::fs::create_dir_all(&config).unwrap();
        let config = std::fs::canonicalize(config).unwrap();
        let settings = json!({"model":"original"});
        std::fs::write(config.join("settings.json"), serde_json::to_vec(&settings).unwrap()).unwrap();
        install(&profile, &config, Some(shown_only_claude())).unwrap();
        assert!(crate::live::read_json(&config.join("settings.json")).unwrap()["availableModels"].is_array());
        install(&profile, &config, None).unwrap();
        assert_eq!(crate::live::read_json(&config.join("settings.json")).unwrap(), settings);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn model_settings_added_only_for_windows_are_removed_on_disable() {
        let root = std::env::temp_dir().join(format!("claude-model-windows-{}", uuid::Uuid::new_v4().simple()));
        let profile = root.join("client");
        let config = root.join("claude");
        std::fs::create_dir_all(&config).unwrap();
        let config = std::fs::canonicalize(config).unwrap();
        let settings = json!({"model":"original"});
        std::fs::write(config.join("settings.json"), serde_json::to_vec(&settings).unwrap()).unwrap();
        install(&profile, &config, Some(windowed())).unwrap();
        assert!(crate::live::read_json(&config.join("settings.json")).unwrap()["modelSettings"].is_object());
        install(&profile, &config, None).unwrap();
        assert_eq!(crate::live::read_json(&config.join("settings.json")).unwrap(), settings);
        // A `modelSettings` that is not an object is the user's problem to fix, never overwritten.
        let broken = json!({"modelSettings":"oops"});
        std::fs::write(config.join("settings.json"), serde_json::to_vec(&broken).unwrap()).unwrap();
        assert!(install(&profile, &config, Some(windowed())).is_err());
        assert_eq!(crate::live::read_json(&config.join("settings.json")).unwrap(), broken);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn settings_install_is_idempotent_preserves_auth_and_detects_user_edits() {
        let root = std::env::temp_dir().join(format!(
            "claude-model-settings-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let profile = root.join("client");
        let config = root.join("claude");
        std::fs::create_dir_all(&config).unwrap();
        let config = std::fs::canonicalize(config).unwrap();
        let settings = json!({"env":{"HTTPS_PROXY":"private-local-proxy"},"permissions":{"deny":["Read(.env)"]},"model":"original","effortLevel":"high"});
        std::fs::write(
            config.join("settings.json"),
            serde_json::to_vec(&settings).unwrap(),
        )
        .unwrap();
        std::fs::write(config.join(".claude.json"), "trust-untouched").unwrap();
        let c = Catalog::from_registry(
            &json!({"models":{"gpt-test":{"role":"current","provider":"codex","efforts":["high"],"admittedEfforts":["high"]}}}),
        );
        install(&profile, &config, Some(c.clone())).unwrap();
        install(&profile, &config, Some(c.clone())).unwrap();
        let mut actual = crate::live::read_json(&config.join("settings.json")).unwrap();
        actual.as_object_mut().unwrap().remove("modelPicker");
        assert_eq!(actual.as_object_mut().unwrap().remove(SWITCH), Some(json!(true)));
        assert_eq!(actual, settings);
        assert_eq!(
            std::fs::read_to_string(config.join(".claude.json")).unwrap(),
            "trust-untouched"
        );
        let agent = config.join("agents/pool-gpt-test-high.md");
        let generated = std::fs::read(&agent).unwrap();
        let generated_copy = generated.clone();
        std::fs::write(&agent, "user edit").unwrap();
        assert!(install(&profile, &config, Some(c.clone())).is_err());
        assert_eq!(std::fs::read_to_string(&agent).unwrap(), "user edit");
        std::fs::write(&agent, generated).unwrap();
        install(&profile, &config, None).unwrap();
        assert_eq!(
            crate::live::read_json(&config.join("settings.json")).unwrap(),
            settings
        );
        assert!(!agent.exists() && !profile.join("model-catalog.json").exists());
        let before = std::fs::read(config.join("settings.json")).unwrap();
        std::fs::create_dir(profile.join("model-catalog.json")).unwrap();
        assert!(install(&profile, &config, Some(c.clone())).is_err());
        assert_eq!(std::fs::read(config.join("settings.json")).unwrap(), before);
        std::fs::remove_dir(profile.join("model-catalog.json")).unwrap();
        std::fs::write(&agent, "existing user agent").unwrap();
        assert!(install(&profile, &config, Some(c.clone())).is_err());
        assert_eq!(
            std::fs::read_to_string(&agent).unwrap(),
            "existing user agent"
        );
        assert_eq!(std::fs::read(config.join("settings.json")).unwrap(), before);
        std::fs::remove_file(&agent).unwrap();
        // A byte-identical copy of the generated agent is taken over, not a collision.
        std::fs::write(&agent, &generated_copy).unwrap();
        install(&profile, &config, Some(c.clone())).unwrap();
        let state = std::fs::read(profile.join(STATE)).unwrap();
        let mut invalid_state: Value = serde_json::from_slice(&state).unwrap();
        invalid_state["files"] = json!(null);
        std::fs::write(profile.join(STATE), invalid_state.to_string()).unwrap();
        assert!(install(&profile, &config, Some(c)).is_err());
        std::fs::write(profile.join(STATE), state).unwrap();
        install(&profile, &config, None).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
}
