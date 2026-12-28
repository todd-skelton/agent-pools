//! Puts the MCP server in the user's Claude and Codex settings, so a machine needs no commands of
//! its own. Once for each app: an entry the user had stays as it is, and one the user removes
//! stays removed. The apps' own commands write their settings, which both also write as they run.

use std::path::Path;

use serde_json::{Map, Value, json};

use super::super::{private, skill};
use super::Settings;
use super::local::run;

const NAME: &str = "agent-pools";
/// By app: `added`, or `kept` when there already was an entry.
const STATE: &str = "bridge-tools.json";

fn state(profile: &Path) -> Map<String, Value> {
    crate::live::read_json(&profile.join(STATE)).ok().and_then(|s| s.as_object().cloned()).unwrap_or_default()
}

/// Adds the server to each app that was not done yet. Messages work on without it, so a failure is
/// only logged; the next start tries again.
pub(in super::super) async fn provide(profile: &Path) {
    // Another profile (a second one, a test's) is not where this user's apps look.
    let Some(claude) = super::super::models::managed_directory(profile).filter(|c| skill::users_own(c)) else { return };
    let Ok(settings) = Settings::read(profile) else { return };
    let codex = skill::apps(&claude).len() > 1;
    add(profile, &settings.program("claude"), codex.then(|| settings.program("codex")).as_deref()).await;
}

async fn add(profile: &Path, claude: &str, codex: Option<&str>) {
    let mut done = state(profile);
    for (app, program) in [("claude", Some(claude)), ("codex", codex)] {
        let Some(program) = program.filter(|_| !done.contains_key(app)) else { continue };
        let added = if app == "claude" { to_claude(profile, program).await } else { to_codex(profile, program).await };
        let state = match added {
            Ok(added) => {
                let state = if added { "added" } else { "kept" };
                done.insert(app.into(), state.into());
                let _ = private::write(&profile.join(STATE), Value::from(done.clone()).to_string().as_bytes());
                state.to_string()
            }
            Err(e) => e,
        };
        super::super::log(profile, json!({"route":"bridge-tools","app":app,"state":state}));
    }
}

/// The server's command line; Windows starts a batch file through `cmd`.
fn server(profile: &Path) -> Vec<String> {
    let bridge = super::super::update::launcher_file(profile, "bridge").to_string_lossy().into_owned();
    let shell: &[&str] = if cfg!(windows) { &["cmd", "/d", "/c"] } else { &[] };
    shell.iter().map(ToString::to_string).chain([bridge]).collect()
}

async fn to_claude(profile: &Path, program: &str) -> Result<bool, String> {
    let server = server(profile);
    let args: Vec<&str> = ["mcp", "add", "--scope", "user", NAME, "--"].into_iter().chain(server.iter().map(String::as_str)).collect();
    match run(program, &args, "").await {
        Ok(_) => Ok(true),
        Err(e) if e.contains("already exists") => Ok(false),
        Err(e) => Err(e),
    }
}

/// Codex's `add` replaces an entry, so it is asked for one first.
async fn to_codex(profile: &Path, program: &str) -> Result<bool, String> {
    let listed = run(program, &["mcp", "list", "--json"], "").await?;
    let listed: Vec<Value> = serde_json::from_str(&listed).map_err(|_| "codex mcp list did not answer with JSON")?;
    if listed.iter().any(|s| s["name"] == NAME) {
        return Ok(false);
    }
    let server = server(profile);
    let args: Vec<&str> = ["mcp", "add", NAME, "--"].into_iter().chain(server.iter().map(String::as_str)).collect();
    run(program, &args, "").await.map(|_| true)
}

/// Takes out what [`provide`] added.
pub(in super::super) async fn remove(profile: &Path) {
    let done = state(profile);
    let Ok(settings) = Settings::read(profile) else { return };
    if done.get("claude").is_some_and(|s| s == "added") {
        let _ = run(&settings.program("claude"), &["mcp", "remove", NAME, "-s", "user"], "").await;
    }
    if done.get("codex").is_some_and(|s| s == "added") {
        let _ = run(&settings.program("codex"), &["mcp", "remove", NAME], "").await;
    }
    let _ = std::fs::remove_file(profile.join(STATE));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in named `name` that notes its arguments and then runs `script`.
    fn stand_in(profile: &Path, name: &str, script: &str) -> String {
        let file = profile.join(if cfg!(windows) { format!("{name}.cmd") } else { name.into() });
        let text = if cfg!(windows) {
            format!("@echo {name} %*>> \"%~dp0calls\"\r\n{script}\r\n")
        } else {
            format!("#!/bin/sh\necho \"{name} $*\" >> \"$(dirname \"$0\")/calls\"\n{script}\n")
        };
        private::write_program(&file, text.as_bytes()).unwrap();
        file.to_string_lossy().into_owned()
    }

    /// Stand-ins that note each call and answer as the real commands do.
    #[tokio::test]
    async fn each_app_is_set_up_once_and_an_entry_of_the_users_is_kept() {
        let profile = std::env::temp_dir().join(format!("bridge-tools-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&profile).unwrap();
        let app = |name: &str, windows: &str, unix: &str| stand_in(&profile, name, if cfg!(windows) { windows } else { unix });
        let calls = || std::fs::read_to_string(profile.join("calls")).unwrap_or_default();

        // A failure is tried again at the next start; what is done is not.
        let claude = app("claude", "@echo no network 1>&2 & exit /b 1", "echo no network >&2; exit 1");
        let codex = app("codex", "@if \"%2\"==\"list\" echo [{\"name\":\"other\"}]", "if [ \"$2\" = list ]; then echo '[{\"name\":\"other\"}]'; fi");
        add(&profile, &claude, Some(&codex)).await;
        assert_eq!(Value::from(state(&profile)), json!({ "codex": "added" }), "{}", calls());
        let server = if cfg!(windows) { format!("cmd /d /c {}", profile.join("bridge.cmd").display()) } else { profile.join("bridge.sh").display().to_string() };
        assert!(calls().contains(&format!("codex mcp add agent-pools -- {server}")), "{}", calls());
        app("claude", "@echo MCP server agent-pools already exists in user config 1>&2 & exit /b 1", "echo MCP server agent-pools already exists in user config >&2; exit 1");
        std::fs::remove_file(profile.join("calls")).unwrap();
        add(&profile, &claude, Some(&codex)).await;
        assert_eq!(Value::from(state(&profile)), json!({ "claude": "kept", "codex": "added" }));
        assert_eq!(calls().lines().count(), 1, "{}", calls());
        assert!(calls().contains(&format!("claude mcp add --scope user agent-pools -- {server}")), "{}", calls());

        // Codex's own `add` would replace the user's entry.
        std::fs::remove_file(profile.join(STATE)).unwrap();
        std::fs::remove_file(profile.join("calls")).unwrap();
        app("codex", "@echo [{\"name\":\"agent-pools\"}]", "echo '[{\"name\":\"agent-pools\"}]'");
        add(&profile, &claude, Some(&codex)).await;
        assert!(!calls().contains("codex mcp add"), "{}", calls());

        // Only what was added is taken out.
        std::fs::write(profile.join("splitter.json"), json!({"schema":"claude-splitter/v1","poolOrigin":"http://127.0.0.1:1","port":8319,"bridge":{"claude":claude,"codex":codex}}).to_string()).unwrap();
        std::fs::write(profile.join(STATE), json!({ "claude": "kept", "codex": "added" }).to_string()).unwrap();
        std::fs::remove_file(profile.join("calls")).unwrap();
        remove(&profile).await;
        assert_eq!(calls().trim(), "codex mcp remove agent-pools");
        assert!(!profile.join(STATE).exists());
        std::fs::remove_dir_all(profile).unwrap();
    }
}
