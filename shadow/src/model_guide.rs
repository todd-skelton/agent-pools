//! `model-guide.json`: which model and effort to use for which task, for every machine of the
//! pool. The file is the only place the choice is written down: `GET /api/model-guide` answers
//! from it, and the `agent-pools` skill sends agents there.
//!
//! The file names families as the model picker does (`claude-opus/high`), so a new version needs
//! no edit. The answer names today's models, leaves out what the pool does not offer, and puts
//! the backup first for a task that gives way when its first choice's provider is short.

use std::path::{Path, PathBuf};

use pool_core::js;
use pools_gateway::model_catalog::{Visibility, family};
use serde_json::{Map, Value, json};

use crate::known_resets::document;

pub const FILE: &str = "model-guide.json";
pub const FORMAT: &str = "model-guide/v1";
const HISTORY: &str = "state/model-guide-history";
const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// The recorded guide; `None` when there is no file yet.
pub fn read(root: &Path) -> Result<Option<Value>, String> {
    document(&root.join(FILE))
}

/// `claude-opus/high` as its family and effort.
fn choice(value: &Value) -> Result<(&str, &str), String> {
    let text = value.as_str().ok_or_else(|| format!("not a \"family/effort\": {value}"))?;
    match text.split_once('/') {
        Some((f, e)) if !f.is_empty() && EFFORTS.contains(&e) => Ok((f, e)),
        _ => Err(format!("not a \"family/effort\": {text}")),
    }
}

/// The current model of a picker family, with its registry entry.
fn current<'a>(registry: &'a Value, name: &str) -> Option<(&'a str, &'a Value)> {
    let models = registry["models"].as_object()?;
    models.iter().find(|(id, m)| m["role"] == "current" && family(id).0 == name).map(|(id, m)| (id.as_str(), m))
}

/// What a choice stands for now, or why the pool does not offer it.
fn resolve(value: &Value, registry: &Value, shown: &Visibility) -> Result<Value, String> {
    let (name, effort) = choice(value)?;
    let (id, model) = current(registry, name).ok_or_else(|| format!("{name} has no current model"))?;
    if !shown.shows(id) {
        return Err(format!("{name} is not in visibleModelFamilies"));
    }
    if !model["admittedEfforts"].as_array().is_some_and(|l| l.iter().any(|e| e == effort)) {
        return Err(format!("{id} is not admitted at {effort}"));
    }
    Ok(json!({ "model": id, "effort": effort, "provider": model["provider"] }))
}

/// Refuses a guide that is malformed, names something the pool does not offer, or says two things
/// about one task or family.
pub fn validate(guide: &Value, registry: &Value, settings: &Value) -> Result<(), String> {
    let shown = Visibility::from_settings(settings.get("visibleModelFamilies"));
    if guide["format"] != FORMAT {
        return Err(format!("format is not {FORMAT}"));
    }
    let known = |o: &Map<String, Value>, keys: &[&str]| match o.keys().find(|k| !keys.contains(&k.as_str())) {
        Some(k) => Err(format!("unknown field {k}")),
        None => Ok(()),
    };
    known(guide.as_object().ok_or("not an object")?, &["format", "revision", "approvedBy", "approvedAt", "default", "tasks", "onlyWhenAsked"])?;
    let mut asked = Vec::new();
    for f in guide["onlyWhenAsked"].as_array().ok_or("onlyWhenAsked is not a list")? {
        let name = f.as_str().ok_or("onlyWhenAsked holds a name that is not text")?;
        let (id, _) = current(registry, name).ok_or_else(|| format!("{name} has no current model"))?;
        if !shown.shows(id) {
            return Err(format!("{name} is not in visibleModelFamilies"));
        }
        asked.push(name);
    }
    let offered = |value: &Value| {
        resolve(value, registry, &shown)?;
        match choice(value)?.0 {
            name if asked.contains(&name) => Err(format!("{name} is both a choice and onlyWhenAsked")),
            _ => Ok(()),
        }
    };
    offered(&guide["default"]).map_err(|e| format!("default: {e}"))?;
    let tasks = guide["tasks"].as_array().filter(|t| !t.is_empty()).ok_or("tasks is not a list, or is empty")?;
    let mut seen = std::collections::HashSet::new();
    for t in tasks {
        let name = t["task"].as_str().map(str::trim).filter(|n| !n.is_empty()).ok_or("a task has no name")?;
        let check = || {
            known(t.as_object().ok_or("not an object")?, &["task", "first", "backup", "backupWhenShort"])?;
            if !seen.insert(name.to_lowercase()) {
                return Err("listed twice".to_string());
            }
            offered(&t["first"])?;
            if let Some(b) = t.get("backup") {
                offered(b)?;
                if *b == t["first"] {
                    return Err("the backup is the first choice".into());
                }
            }
            match t.get("backupWhenShort") {
                None | Some(Value::Bool(false)) => Ok(()),
                Some(Value::Bool(true)) if t.get("backup").is_some() => Ok(()),
                Some(_) => Err("backupWhenShort is true or false, and needs a backup".into()),
            }
        };
        let mut check = check;
        check().map_err(|e| format!("{name}: {e}"))?;
    }
    Ok(())
}

/// Whether the advice for a provider leaves nothing for new work, and whether it leaves some.
/// Neither when the pool does not know.
fn room(work: &Value, provider: &Value) -> (bool, bool) {
    let advice = &work["providers"][provider.as_str().unwrap_or_default()]["advice"];
    let spare = advice["conservativeSpareUnitsPerHour"].as_f64();
    match advice["mode"].as_str() {
        Some("burn") => (false, true),
        Some("idle") => (true, false),
        Some("pace") => (spare.is_some_and(|s| s < 0.0), spare.is_some_and(|s| s > 0.0)),
        _ => (false, false),
    }
}

/// `GET /api/model-guide`: for each task the model and effort to `use` and a `backup`, from the
/// file, the registry, the picker's setting and the work advice (`pool_core::work`). `problems`
/// says what was left out because the pool stopped offering it after the guide was written.
pub fn answer(guide: &Value, registry: &Value, settings: &Value, work: &Value, now: f64) -> Value {
    let shown = Visibility::from_settings(settings.get("visibleModelFamilies"));
    let mut problems = Vec::new();
    let mut take = |what: &str, value: Option<&Value>| match resolve(value?, registry, &shown) {
        Ok(r) => Some(r),
        Err(e) => {
            problems.push(format!("{what}: {e}"));
            None
        }
    };
    let default = take("default", guide.get("default"));
    let mut tasks = Vec::new();
    for t in js::values(guide.get("tasks")) {
        let name = t["task"].as_str().unwrap_or_default();
        let (first, backup) = (take(name, t.get("first")), take(name, t.get("backup")));
        let mut row = json!({ "task": name });
        let (mut a, mut b) = match (first, backup) {
            (None, b) => (b, None),
            both => both,
        };
        if let (true, Some(f), Some(s)) = (t["backupWhenShort"] == true, &a, &b) {
            if room(work, &f["provider"]).0 && room(work, &s["provider"]).1 {
                row["reason"] = json!(format!("{} has no quota to spare now", f["provider"].as_str().unwrap_or_default()));
                std::mem::swap(&mut a, &mut b);
            }
        }
        row["use"] = a.unwrap_or(Value::Null);
        row["backup"] = b.unwrap_or(Value::Null);
        tasks.push(row);
    }
    let asked: Vec<Value> = js::values(guide.get("onlyWhenAsked"))
        .into_iter()
        .filter_map(|f| current(registry, f.as_str()?))
        .filter(|(id, _)| shown.shows(id))
        .map(|(id, m)| json!({ "model": id, "provider": m["provider"] }))
        .collect();
    json!({
        "format": FORMAT, "generatedAt": js::iso(now),
        "revision": guide["revision"], "approvedBy": guide["approvedBy"], "approvedAt": guide["approvedAt"],
        "default": default, "tasks": tasks, "onlyWhenAsked": asked, "problems": problems,
    })
}

/// The guide's choices as `registry::wanted_efforts` reads them (`rows.<n>.slots`, by the
/// registry's own family names), so the model refresh keeps each effort the guide names admitted.
pub fn wanted(guide: Option<&Value>, registry: &Value) -> Value {
    let mut slots = Map::new();
    if let Some(guide) = guide {
        let all = js::values(guide.get("tasks")).into_iter().flat_map(|t| [t.get("first"), t.get("backup")]).chain([guide.get("default")]);
        for (name, effort) in all.flatten().filter_map(|c| choice(c).ok()) {
            if let Some((_, m)) = current(registry, name) {
                slots.insert(slots.len().to_string(), json!({ "family": m["family"], "effort": effort }));
            }
        }
    }
    json!({ "rows": { "1": { "slots": slots } } })
}

/// Replaces the guide with `new` once it is valid, keeping the one before in
/// `state/model-guide-history`. Answers the revision written.
pub fn write(root: &Path, new: &Value, by: &str, now: f64) -> Result<u64, String> {
    let need = |rel: &str| document(&root.join(rel))?.ok_or_else(|| format!("{rel} is missing"));
    validate(new, &need("state/model-registry.json")?, &need("state/install.json")?)?;
    let before = read(root)?;
    let revision = before.as_ref().and_then(|b| b["revision"].as_u64()).unwrap_or(0) + 1;
    let save = |rel: PathBuf, doc: &Value| crate::writer::publisher::write_json_atomic(&root.join(&rel), doc).map_err(|e| format!("{}: {e}", rel.display()));
    if let Some(before) = &before {
        std::fs::create_dir_all(root.join(HISTORY)).map_err(|e| format!("{HISTORY}: {e}"))?;
        save(Path::new(HISTORY).join(format!("revision-{}.json", revision - 1)), before)?;
    }
    let mut doc = new.clone();
    doc["revision"] = json!(revision);
    doc["approvedBy"] = json!(by);
    doc["approvedAt"] = json!(js::iso(now));
    save(PathBuf::from(FILE), &doc)?;
    Ok(revision)
}

const USAGE: &str = "usage: model-guide set <root> <file> <approved by> [--live], or model-guide check <root> [--live]";

/// `model-guide`: `set` checks a guide against what the pool offers and records it, `check` checks
/// the recorded one.
pub fn command(args: &[String]) -> std::io::Result<()> {
    let live = args.iter().any(|a| a == "--live");
    let plain: Vec<&str> = args.iter().map(String::as_str).filter(|a| !a.starts_with("--")).collect();
    let open = |root: &str| crate::live::Install::open(Path::new(root), &PathBuf::from(crate::env_or("AGENT_POOLS_ROOT", crate::LIVE_ROOT)), live);
    let fail = std::io::Error::other::<String>;
    match plain.as_slice() {
        ["set", root, file, by] if !by.trim().is_empty() => {
            let install = open(root)?;
            let new = document(Path::new(file)).map_err(fail)?.ok_or_else(|| fail(format!("{file} is missing")))?;
            let revision = write(&install.root, &new, by, crate::watch::now_ms()).map_err(fail)?;
            println!("model guide: revision {revision} recorded");
            Ok(())
        }
        ["check", root] => {
            let install = open(root)?;
            let guide = read(&install.root).map_err(fail)?.ok_or_else(|| fail(format!("{FILE} is missing")))?;
            let registry = document(&install.root.join("state/model-registry.json")).map_err(fail)?.unwrap_or(Value::Null);
            validate(&guide, &registry, &install.settings()).map_err(fail)?;
            println!("model guide: revision {} is valid", guide["revision"]);
            Ok(())
        }
        _ => Err(fail(USAGE.into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> Value {
        let model = |family: &str, provider: &str, role: &str, efforts: &[&str]| json!({ "family": family, "provider": provider, "role": role, "admittedEfforts": efforts });
        json!({ "models": {
            "claude-opus-5-5": model("opus", "claude", "historical", &["low", "medium", "high"]),
            "claude-opus-5-6": model("opus", "claude", "current", &["low", "medium", "high"]),
            "claude-fable-5-2": model("fable", "claude", "current", &["high"]),
            "gpt-6.3-astra": model("astra", "codex", "current", &["high"]),
            "gpt-6.2-sol": model("sol", "codex", "current", &["high"]),
        } })
    }

    fn settings() -> Value {
        json!({ "visibleModelFamilies": ["gpt-astra", "claude-opus", "claude-fable"] })
    }

    fn guide() -> Value {
        json!({
            "format": FORMAT, "default": "claude-opus/medium", "onlyWhenAsked": ["claude-fable"],
            "tasks": [
                { "task": "Hard features", "first": "claude-opus/high", "backup": "gpt-astra/high" },
                { "task": "Routine code", "first": "claude-opus/medium", "backup": "gpt-astra/high", "backupWhenShort": true },
                { "task": "Review", "first": "gpt-astra/high" },
            ],
        })
    }

    fn work(claude: Value, codex: Value) -> Value {
        json!({ "providers": { "claude": { "advice": claude }, "codex": { "advice": codex } } })
    }

    #[test]
    fn names_todays_models_and_gives_way_only_where_the_guide_says() {
        let pace = |spare: f64| json!({ "mode": "pace", "conservativeSpareUnitsPerHour": spare });
        let used = |w: &Value| {
            let a = answer(&guide(), &registry(), &settings(), w, 0.0);
            assert_eq!(a["problems"], json!([]));
            js::values(a.get("tasks")).iter().map(|t| t["use"]["model"].as_str().unwrap().to_string()).collect::<Vec<_>>()
        };
        let (opus, astra) = ("claude-opus-5-6", "gpt-6.3-astra");
        assert_eq!(used(&work(pace(0.6), pace(0.2))), [opus, opus, astra]);
        assert_eq!(used(&work(pace(-0.2), pace(0.2))), [opus, astra, astra]);
        assert_eq!(used(&work(json!({ "mode": "idle" }), json!({ "mode": "burn" }))), [opus, astra, astra]);
        // Both short, or no evidence: the first choice stands.
        assert_eq!(used(&work(pace(-0.2), pace(-0.1))), [opus, opus, astra]);
        assert_eq!(used(&work(pace(-0.2), json!({ "mode": "unknown" }))), [opus, opus, astra]);
        assert_eq!(used(&Value::Null), [opus, opus, astra]);
        let a = answer(&guide(), &registry(), &settings(), &work(pace(-0.2), pace(0.2)), 0.0);
        assert_eq!(a["tasks"][1]["use"], json!({ "model": astra, "effort": "high", "provider": "codex" }));
        assert_eq!(a["tasks"][1]["backup"], json!({ "model": opus, "effort": "medium", "provider": "claude" }));
        assert_eq!(a["tasks"][1]["reason"], "claude has no quota to spare now");
        assert_eq!((&a["default"]["model"], &a["onlyWhenAsked"][0]["model"]), (&json!(opus), &json!("claude-fable-5-2")));
    }

    #[test]
    fn a_model_the_pool_stops_offering_is_left_out_and_reported() {
        let a = answer(&guide(), &registry(), &json!({ "visibleModelFamilies": ["gpt-astra"] }), &Value::Null, 0.0);
        assert_eq!((&a["tasks"][0]["use"]["model"], &a["tasks"][0]["backup"]), (&json!("gpt-6.3-astra"), &Value::Null));
        assert_eq!((&a["default"], &a["onlyWhenAsked"]), (&Value::Null, &json!([])));
        assert_eq!(a["problems"].as_array().unwrap().len(), 3);
        let mut r = registry();
        r["models"]["gpt-6.3-astra"]["admittedEfforts"] = json!([]);
        let a = answer(&guide(), &r, &settings(), &Value::Null, 0.0);
        assert_eq!((&a["tasks"][2]["use"], &a["problems"][2]), (&Value::Null, &json!("Review: gpt-6.3-astra is not admitted at high")));
    }

    #[test]
    fn a_guide_that_contradicts_itself_or_the_pool_is_refused() {
        assert_eq!(validate(&guide(), &registry(), &settings()), Ok(()));
        let refused = |edit: &dyn Fn(&mut Value), why: &str| {
            let mut g = guide();
            edit(&mut g);
            let e = validate(&g, &registry(), &settings()).unwrap_err();
            assert!(e.contains(why), "{e}");
        };
        refused(&|g| g["tasks"][0]["backup"] = json!("gpt-sol/high"), "not in visibleModelFamilies");
        refused(&|g| g["tasks"][0]["first"] = json!("claude-opus/max"), "not admitted at max");
        refused(&|g| g["tasks"][0]["first"] = json!("claude-opus-5-6/high"), "no current model");
        refused(&|g| g["tasks"][0]["first"] = json!("claude-fable/high"), "both a choice and onlyWhenAsked");
        refused(&|g| g["tasks"][0]["backup"] = json!("claude-opus/high"), "the backup is the first choice");
        refused(&|g| g["tasks"][2]["task"] = json!("hard features"), "listed twice");
        refused(&|g| g["tasks"][2]["backupWhenShort"] = json!(true), "needs a backup");
        refused(&|g| g["tasks"][0]["second"] = json!("gpt-astra/high"), "unknown field second");
        refused(&|g| g["tasks"] = json!([]), "tasks");
        refused(&|g| g["default"] = json!("opus"), "family/effort");
    }

    #[test]
    fn a_new_guide_keeps_the_one_before_and_a_refused_one_changes_nothing() {
        let dir = std::env::temp_dir().join(format!("model-guide-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("state")).unwrap();
        assert!(read(&dir).unwrap().is_none());
        assert!(write(&dir, &guide(), "Owner", 0.0).unwrap_err().contains("model-registry.json is missing"));
        std::fs::write(dir.join("state/model-registry.json"), registry().to_string()).unwrap();
        std::fs::write(dir.join("state/install.json"), settings().to_string()).unwrap();
        assert_eq!(write(&dir, &guide(), "Owner", 0.0), Ok(1));
        let first = read(&dir).unwrap().unwrap();
        assert_eq!((&first["revision"], &first["approvedBy"]), (&json!(1), &json!("Owner")));
        let mut bad = guide();
        bad["default"] = json!("gpt-sol/high");
        assert!(write(&dir, &bad, "Owner", 0.0).is_err());
        assert_eq!(read(&dir).unwrap().unwrap(), first);
        assert_eq!(write(&dir, &guide(), "Owner", 0.0), Ok(2));
        assert_eq!(document(&dir.join(HISTORY).join("revision-1.json")).unwrap().unwrap(), first);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_refresh_keeps_the_guides_efforts_admitted() {
        let wanted = pool_core::registry::wanted_efforts(Some(&wanted(Some(&guide()), &registry())), None);
        assert_eq!(wanted, json!({ "opus": ["high", "medium"], "astra": ["high"] }));
    }
}
