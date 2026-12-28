//! `claude-settings`: points Claude Code at this client's splitter, and back. The Windows installer
//! does the same with `ops/ClaudeSplitConfig.ps1`; the record it keeps has the same form.

use std::path::Path;

use serde_json::{Map, Value, json};

use super::{private, projects};

const RECORD: &str = "claude-settings-rollback.json";
const USAGE: &str = "usage: claude-settings apply|restore <client-dir> <Claude-config-dir>";

fn invalid(message: impl Into<String>) -> std::io::Error {
    std::io::Error::other(message.into())
}

fn entry(of: &Map<String, Value>, name: &str) -> Value {
    json!({ "present": of.contains_key(name), "value": of.get(name) })
}

fn put(of: &mut Map<String, Value>, name: &str, entry: &Value) {
    if entry["present"] == true {
        of.insert(name.into(), entry["value"].clone());
    } else {
        of.shift_remove(name);
    }
}

pub fn command(args: &[String]) -> std::io::Result<()> {
    let [action, profile, claude] = args else { return Err(invalid(USAGE)) };
    let (profile, claude) = (std::path::absolute(profile)?, std::path::absolute(claude)?);
    match action.as_str() {
        "apply" => apply(&profile, &claude),
        "restore" => restore(&profile, &claude),
        _ => Err(invalid(USAGE)),
    }
}

fn read(file: &Path) -> std::io::Result<Map<String, Value>> {
    if !file.exists() {
        return Ok(Map::new());
    }
    match crate::live::read_json(file)? {
        Value::Object(settings) => Ok(settings),
        _ => Err(invalid("Claude's settings are not an object; left untouched")),
    }
}

fn save(profile: &Path, file: &Path, settings: &Map<String, Value>) -> std::io::Result<()> {
    if let Ok(before) = std::fs::read(file) {
        let backup = profile.join("backups").join(format!("settings-{}", uuid::Uuid::new_v4().simple()));
        private::directory(&backup)?;
        private::write(&backup.join("settings.json"), &before)?;
    }
    private::write(file, &serde_json::to_vec_pretty(settings)?)
}

fn record(profile: &Path, file: &Path) -> std::io::Result<Option<Value>> {
    let path = profile.join(RECORD);
    if !path.exists() {
        return Ok(None);
    }
    let record = crate::live::read_json(&path)?;
    if record["settingsPath"].as_str().is_none_or(|p| Path::new(p) != file) {
        return Err(invalid("The settings record belongs to another Claude profile"));
    }
    Ok(Some(record))
}

fn apply(profile: &Path, claude: &Path) -> std::io::Result<()> {
    let mut route = projects::routing_environment(profile, claude)?;
    // Claude finds its settings by it; it is no setting.
    route.remove("CLAUDE_CONFIG_DIR");
    let cleared = projects::removed_environment().iter().copied().chain(["CLAUDE_CONFIG_DIR"]);
    std::fs::create_dir_all(claude)?;
    let file = claude.join("settings.json");
    let mut settings = read(&file)?;
    let env = settings.entry("env").or_insert_with(|| json!({})).as_object_mut().ok_or_else(|| invalid("Claude's env settings are not an object; left untouched"))?;
    let names: Vec<String> = route.keys().cloned().chain(cleared.map(String::from)).collect();
    let mut previous = Map::new();
    for name in &names {
        previous.insert(name.clone(), entry(env, name));
        env.shift_remove(name);
    }
    env.extend(route.into_iter().map(|(name, value)| (name, value.into())));
    let applied: Map<String, Value> = names.iter().map(|n| (n.clone(), entry(env, n))).collect();
    let helper = entry(&settings, "apiKeyHelper");
    settings.shift_remove("apiKeyHelper");
    let mut kept = record(profile, &file)?.unwrap_or_else(|| json!({ "settingsPath": file, "previous": previous, "apiKeyHelper": helper }));
    kept["applied"] = applied.into();
    private::write(&profile.join(RECORD), kept.to_string().as_bytes())?;
    save(profile, &file, &settings)?;
    println!("Claude Code now sends its model requests through this client.");
    Ok(())
}

fn restore(profile: &Path, claude: &Path) -> std::io::Result<()> {
    let file = claude.join("settings.json");
    let Some(record) = record(profile, &file)? else {
        println!("Claude's settings were not changed by this client.");
        return Ok(());
    };
    let mut settings = read(&file)?;
    let mut env = settings.get("env").and_then(Value::as_object).cloned().unwrap_or_default();
    for (name, applied) in record["applied"].as_object().into_iter().flatten() {
        if entry(&env, name) != *applied {
            return Err(invalid(format!("Claude's setting {name} changed since; nothing was restored")));
        }
    }
    for (name, previous) in record["previous"].as_object().into_iter().flatten() {
        put(&mut env, name, previous);
    }
    if env.is_empty() {
        settings.shift_remove("env");
    } else {
        settings.insert("env".into(), env.into());
    }
    if !settings.contains_key("apiKeyHelper") {
        put(&mut settings, "apiKeyHelper", &record["apiKeyHelper"]);
    }
    save(profile, &file, &settings)?;
    std::fs::remove_file(profile.join(RECORD))?;
    println!("Claude's settings are as they were before this client.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_is_routed_through_the_client_and_gets_its_settings_back() {
        let root = std::env::temp_dir().join(format!("claude-settings-{}", uuid::Uuid::new_v4().simple()));
        let (profile, claude) = (root.join("client"), root.join("claude"));
        for d in [&profile, &claude] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(profile.join("splitter.json"), json!({"schema":"claude-splitter/v1","poolOrigin":"https://pool.example.ts.net:8330","port":8326}).to_string()).unwrap();
        std::fs::write(profile.join("proxy-key.txt"), "k".repeat(64)).unwrap();
        let file = claude.join("settings.json");
        let own = json!({"model":"opus","env":{"MINE":"1","ANTHROPIC_BASE_URL":"https://elsewhere.example","HTTPS_PROXY":"http://own"},"apiKeyHelper":"mine"});
        std::fs::write(&file, own.to_string()).unwrap();
        for _ in 0..2 {
            apply(&profile, &claude).unwrap();
        }
        let now = crate::live::read_json(&file).unwrap();
        assert_eq!((&now["env"]["MINE"], &now["env"]["HTTPS_PROXY"]), (&json!("1"), &json!(format!("http://probe:{}@127.0.0.1:8326", "k".repeat(64)))));
        assert!(now["env"]["ANTHROPIC_BASE_URL"].is_null() && now["apiKeyHelper"].is_null(), "{now}");
        // A later edit of the user's is not undone.
        let mut edited = now.clone();
        edited["env"]["HTTPS_PROXY"] = json!("http://later");
        std::fs::write(&file, edited.to_string()).unwrap();
        assert!(restore(&profile, &claude).is_err());
        std::fs::write(&file, now.to_string()).unwrap();
        restore(&profile, &claude).unwrap();
        assert_eq!(crate::live::read_json(&file).unwrap(), own);

        // A profile that had no settings.
        let fresh = root.join("fresh");
        apply(&profile, &fresh).unwrap();
        assert!(restore(&profile, &claude).is_err(), "another profile's record");
        restore(&profile, &fresh).unwrap();
        assert_eq!(crate::live::read_json(&fresh.join("settings.json")).unwrap(), json!({}));
        std::fs::remove_dir_all(root).unwrap();
    }
}
