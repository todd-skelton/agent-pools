//! Keeps a Codex model catalog (`model_catalog_json`, the desktop picker's list) on the pool's
//! current models. When the pool promotes a new version of a family the catalog already lists,
//! the listed predecessor's entry is copied under the new id (its name's version changed, every
//! other field kept) and the predecessor is hidden, so threads pinned to it keep its metadata.
//! A family the catalog does not list is a new model, not a version bump, and is left alone.
//! Under the pool's `visibleModelFamilies` (a catalog with hidden models), only the shown
//! current models stay listed; every other entry is hidden, never removed, so it still works
//! by name.
use pools_gateway::model_catalog::Catalog;
pub(crate) use pools_gateway::model_catalog::family;
use serde_json::{Value, json};
use std::path::Path;

fn slug(m: &Value) -> &str {
    m["slug"].as_str().unwrap_or_default()
}

fn listed(m: &Value) -> bool {
    m["visibility"] == "list"
}

/// Brings `doc` (`{"models": [...]}`) to `catalog`'s current models and says what changed.
pub fn sync(doc: &mut Value, catalog: &Catalog) -> Result<Vec<Value>, &'static str> {
    let models = doc.get_mut("models").and_then(Value::as_array_mut).ok_or("Codex model catalog has no models list")?;
    let mut changes = Vec::new();
    let policy = catalog.hides_any();
    for current in catalog.shown().filter(|m| !m.admitted_efforts.is_empty()) {
        let (name, version) = family(&current.id);
        if version.is_empty() {
            continue;
        }
        let siblings: Vec<usize> = (0..models.len())
            .filter(|&i| slug(&models[i]) != current.id && { let (n, v) = family(slug(&models[i])); n == name && !v.is_empty() })
            .collect();
        let shown: Vec<usize> = siblings.iter().copied().filter(|&i| listed(&models[i])).collect();
        // A family the pool shows is brought in from a hidden predecessor too.
        let Some(&template) = shown.first().or(if policy { siblings.first() } else { None }) else { continue };
        let hidden: Vec<String> = shown.iter().map(|&i| slug(&models[i]).to_string()).collect();
        for &i in &shown {
            models[i]["visibility"] = json!("hide");
        }
        if let Some(i) = models.iter().position(|m| slug(m) == current.id) {
            if shown.is_empty() && listed(&models[i]) {
                continue;
            }
            models[i]["visibility"] = json!("list");
            changes.push(json!({"shown":current.id,"hidden":hidden}));
            continue;
        }
        let from = slug(&models[template]).to_string();
        let mut entry = models[template].clone();
        let old = family(&from).1.replace('-', ".");
        let display = entry["display_name"].as_str().unwrap_or_default();
        entry["display_name"] = json!(if display.contains(&old) { display.replace(&old, &version.replace('-', ".")) } else { current.id.clone() });
        entry["slug"] = json!(current.id);
        entry["visibility"] = json!("list");
        models.insert(template, entry);
        changes.push(json!({"added":current.id,"from":from,"hidden":hidden}));
    }
    if policy {
        for model in models.iter_mut() {
            let want = if catalog.lists(slug(model)) { "list" } else { "hide" };
            if model["visibility"] != want {
                model["visibility"] = json!(want);
                changes.push(json!({"visibility":want,"model":slug(model)}));
            }
        }
    }
    Ok(changes)
}

/// `sync` on a catalog file, written (with the previous copy kept as `<file>.bak`) only when
/// something changed. Line endings and a final newline are kept as they were.
pub fn sync_file(path: &Path, catalog: &Catalog) -> std::io::Result<Vec<Value>> {
    let original = std::fs::read_to_string(path)?;
    let mut doc: Value = serde_json::from_str(original.trim_start_matches('\u{feff}')).map_err(|_| std::io::Error::other("Invalid Codex model catalog"))?;
    let changes = sync(&mut doc, catalog).map_err(std::io::Error::other)?;
    if changes.is_empty() {
        return Ok(changes);
    }
    let mut text = serde_json::to_string_pretty(&doc)?;
    if original.ends_with('\n') {
        text.push('\n');
    }
    if original.contains("\r\n") {
        text = text.replace('\n', "\r\n");
    }
    let name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| std::io::Error::other("Invalid Codex model catalog path"))?;
    std::fs::write(path.with_file_name(format!("{name}.bak")), &original)?;
    let temp = path.with_file_name(format!("{name}.{}.tmp", std::process::id()));
    std::fs::write(&temp, text)?;
    std::fs::rename(&temp, path).inspect_err(|_| { let _ = std::fs::remove_file(&temp); })?;
    Ok(changes)
}

/// `codex-models sync|preview <models-catalog.json> <pool-catalog-or-registry.json>`.
pub fn command(args: &[String]) -> std::io::Result<()> {
    let [action, target, source] = args else {
        return Err(std::io::Error::other("Usage: codex-models sync|preview <codex-model-catalog.json> <pool-catalog-or-registry.json>"));
    };
    let catalog = crate::claude_client::models::parse(Path::new(source))?;
    catalog.validate().map_err(std::io::Error::other)?;
    let changes = match action.as_str() {
        "sync" => sync_file(Path::new(target), &catalog)?,
        "preview" => {
            let mut doc = crate::live::read_json(Path::new(target))?;
            sync(&mut doc, &catalog).map_err(std::io::Error::other)?
        }
        _ => return Err(std::io::Error::other("Usage: codex-models sync|preview <codex-model-catalog.json> <pool-catalog-or-registry.json>")),
    };
    println!("{}", json!({"changed":!changes.is_empty(),"applied":action == "sync","changes":changes}));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog(current: &[(&str, &[&str])]) -> Catalog {
        let models: serde_json::Map<String, Value> = current
            .iter()
            .map(|(id, admitted)| (id.to_string(), json!({"role":"current","provider":if id.starts_with("claude") {"claude"} else {"codex"},"efforts":["low","medium","high"],"admittedEfforts":admitted})))
            .collect();
        Catalog::from_registry(&json!({ "models": models }))
    }

    fn doc() -> Value {
        json!({"models":[
            {"slug":"gpt-6.2-astra","display_name":"GPT 6.2 Astra","visibility":"list","priority":1,"context_window":272000},
            {"slug":"gpt-6.2-sol","display_name":"GPT 6.2 Sol","visibility":"list","priority":2},
            {"slug":"claude-opus-5-5","display_name":"Claude Opus 5.5","visibility":"list","priority":6},
            {"slug":"codex-auto-review","display_name":"Codex Auto Review","visibility":"hide","priority":43}
        ]})
    }

    #[test]
    fn families_and_versions() {
        assert_eq!(family("gpt-6.3-astra"), ("gpt-astra".into(), "6.3".into()));
        assert_eq!(family("claude-opus-5-5"), ("claude-opus".into(), "5-5".into()));
        assert_eq!(family("gpt-6-luna"), ("gpt-luna".into(), "6".into()));
        assert_eq!(family("codex-auto-review"), ("codex-auto-review".into(), String::new()));
    }

    #[test]
    fn a_promoted_version_takes_its_predecessors_place() {
        let mut d = doc();
        let c = catalog(&[("gpt-6.3-astra", &["high"]), ("gpt-6.2-sol", &["high"]), ("claude-opus-5-6", &["high"]), ("gpt-7-nova", &["high"])]);
        let changes = sync(&mut d, &c).unwrap();
        assert_eq!(changes.len(), 2, "{changes:?}");
        let m = d["models"].as_array().unwrap();
        let slugs: Vec<&str> = m.iter().map(slug).collect();
        assert_eq!(slugs, ["gpt-6.3-astra", "gpt-6.2-astra", "gpt-6.2-sol", "claude-opus-5-6", "claude-opus-5-5", "codex-auto-review"]);
        assert_eq!(m[0]["display_name"], "GPT 6.3 Astra");
        assert_eq!(m[0]["visibility"], "list");
        assert_eq!(m[0]["priority"], 1);
        assert_eq!(m[0]["context_window"], 272000);
        assert_eq!(m[1]["visibility"], "hide");
        assert_eq!(m[3]["display_name"], "Claude Opus 5.6");
        assert_eq!(m[4]["visibility"], "hide");
        // A family the catalog never listed (gpt-nova) is not added; a second run changes nothing.
        assert!(sync(&mut d, &c).unwrap().is_empty());
    }

    #[test]
    fn an_unadmitted_or_already_listed_model_changes_nothing_and_a_hidden_one_is_shown() {
        let mut d = doc();
        assert!(sync(&mut d, &catalog(&[("gpt-6.3-astra", &[]), ("gpt-6.2-sol", &["high"])])).unwrap().is_empty());
        assert_eq!(d, doc());
        d["models"].as_array_mut().unwrap().insert(0, json!({"slug":"gpt-6.3-astra","display_name":"GPT 6.3 Astra","visibility":"hide"}));
        let changes = sync(&mut d, &catalog(&[("gpt-6.3-astra", &["high"])])).unwrap();
        assert_eq!(changes, [json!({"shown":"gpt-6.3-astra","hidden":["gpt-6.2-astra"]})]);
        assert_eq!(d["models"][0]["visibility"], "list");
        assert_eq!(d["models"][1]["visibility"], "hide");
    }

    #[test]
    fn the_pool_visibility_policy_lists_only_shown_current_models_and_hides_the_rest() {
        use pools_gateway::model_catalog::Visibility;
        let mut d = doc();
        d["models"].as_array_mut().unwrap().push(json!({"slug":"claude-fable-5-1","display_name":"Claude Fable 5.1","visibility":"hide","priority":7}));
        d["models"].as_array_mut().unwrap().push(json!({"slug":"gpt-image-2","display_name":"GPT Image 2","visibility":"list","priority":50}));
        let c = catalog(&[("gpt-6.3-astra", &["high"]), ("gpt-6.2-sol", &["high"]), ("claude-opus-5-6", &["high"]), ("claude-fable-5-2", &["high"])])
            .with_visibility(&Visibility::families(["gpt-astra", "claude-opus", "claude-fable"]));
        assert!(!sync(&mut d, &c).unwrap().is_empty());
        let m = d["models"].as_array().unwrap();
        let listed: Vec<&str> = m.iter().filter(|e| listed(e)).map(slug).collect();
        assert_eq!(listed, ["gpt-6.3-astra", "claude-opus-5-6", "claude-fable-5-2"]);
        // Every entry is kept, hidden, so pinned threads and models used by name still work.
        for kept in ["gpt-6.2-astra", "gpt-6.2-sol", "claude-opus-5-5", "codex-auto-review", "claude-fable-5-1", "gpt-image-2"] {
            assert_eq!(m.iter().find(|e| slug(e) == kept).unwrap()["visibility"], "hide", "{kept}");
        }
        // A shown family is brought in from a hidden predecessor.
        assert_eq!(m.iter().find(|e| slug(e) == "claude-fable-5-2").unwrap()["display_name"], "Claude Fable 5.2");
        assert!(sync(&mut d, &c).unwrap().is_empty());
        // Without the policy, the file is left as the owner has it.
        let before = d.clone();
        assert!(sync(&mut d, &catalog(&[("gpt-6.3-astra", &["high"])])).unwrap().is_empty());
        assert_eq!(d, before);
    }

    #[test]
    fn the_file_is_written_only_on_change_and_keeps_its_line_endings() {
        let dir = std::env::temp_dir().join(format!("codex-catalog-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("models.json");
        let original = format!("{}\n", serde_json::to_string_pretty(&doc()).unwrap()).replace('\n', "\r\n");
        std::fs::write(&path, &original).unwrap();
        assert!(sync_file(&path, &catalog(&[("gpt-6.2-sol", &["high"])])).unwrap().is_empty());
        assert!(!dir.join("models.json.bak").exists());
        assert_eq!(sync_file(&path, &catalog(&[("gpt-6.3-astra", &["high"])])).unwrap().len(), 1);
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.ends_with("}\r\n") && !written.replace("\r\n", "").contains('\n'));
        assert!(written.contains("\"gpt-6.3-astra\""));
        assert_eq!(std::fs::read_to_string(dir.join("models.json.bak")).unwrap(), original);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
