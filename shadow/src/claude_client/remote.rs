//! Keeps Codex on this machine reachable from its user's phone: with `"codexRemote": true` in
//! `splitter.json`, Codex's own daemon runs with remote control on, as `projects` does for Claude.
//!
//! It only does so while Codex uses this pool by default and is signed in with ChatGPT. Signing in and
//! pairing the phone stay with the user. When Codex's default provider becomes another, remote control is
//! turned off again, so that a phone starts nothing outside the pool. Linux only: on Windows the ChatGPT
//! app is what a phone connects to.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};

use super::bridge::{Codex, Settings};
use super::private;

const SETTING: &str = "codexRemote";
/// There while this client has remote control turned on.
const STATE: &str = "codex-remote.json";
const FIRST: Duration = Duration::from_secs(10);
const EVERY: Duration = Duration::from_secs(5 * 60);
/// A first start copies the program and took 24 seconds.
const COMMAND: Duration = Duration::from_secs(120);
const USAGE: &str = "usage: codex-remote on|off|sync <client-dir>";

fn invalid(message: impl Into<String>) -> std::io::Error {
    std::io::Error::other(message.into())
}

/// Whether the provider Codex uses by default is this client's pool, whatever it is called.
fn pooled(codex: &Value, client: &Value) -> bool {
    let origin = |url: &Value| Some(reqwest::Url::parse(url.as_str()?).ok()?.origin());
    let provider = codex["model_provider"].as_str().unwrap_or_default();
    let used = origin(&codex["model_providers"][provider]["base_url"]);
    used.is_some() && ["poolOrigin", "catalogOrigin"].iter().any(|k| origin(&client[*k]) == used)
}

/// What Codex says of its sign-in, its settings and its administrator's requirements.
async fn facts(program: &str) -> Result<[Value; 3], String> {
    let mut codex = Codex::start(program).await?;
    let answers = async {
        let account = codex.request("account/read", json!({})).await?["account"].take();
        let config = codex.request("config/read", json!({})).await?["config"].take();
        let rules = codex.request("configRequirements/read", json!({})).await?["requirements"].take();
        Ok([account, config, rules])
    }
    .await;
    codex.close().await;
    answers
}

/// Runs a Codex command; what it printed, or its error.
async fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let what = format!("codex {}", args.join(" "));
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args).stdin(Stdio::null()).kill_on_drop(true);
    crate::live::machine::hide_window(&mut cmd);
    let out = tokio::time::timeout(COMMAND, cmd.output()).await.map_err(|_| format!("{what} took too long"))?.map_err(|e| format!("{what}: {e}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    let error = said.lines().find_map(|l| l.strip_prefix("Error: ")).unwrap_or("failed");
    Err(format!("{what}: {}", error.chars().take(300).collect::<String>()))
}

/// Turns remote control off, for which Codex restarts its daemon.
async fn turn_off(profile: &Path, program: &str) -> std::io::Result<()> {
    run(program, &["app-server", "daemon", "disable-remote-control"]).await.map_err(invalid)?;
    std::fs::remove_file(profile.join(STATE))
}

/// One pass; the state it leaves Codex in.
async fn pass(profile: &Path, program: &str) -> std::io::Result<String> {
    let client = super::config(profile)?;
    let on = profile.join(STATE).exists();
    if client[SETTING] != true {
        if on {
            turn_off(profile, program).await?;
        }
        return Ok("off".into());
    }
    let [account, config, rules] = facts(program).await.map_err(invalid)?;
    if !pooled(&config, &client) {
        if on {
            turn_off(profile, program).await?;
        }
        return Ok("off: Codex's default provider is not this pool".into());
    }
    if rules["allowRemoteControl"] == false {
        return Ok("off: this machine's Codex requirements do not allow remote control".into());
    }
    if account["type"] != "chatgpt" {
        return Ok("needs-login: sign in with `codex login --device-auth`".into());
    }
    private::write(&profile.join(STATE), json!({"remoteControl":true}).to_string().as_bytes())?;
    // Does nothing but report when it runs already.
    let answer = run(program, &["remote-control", "start", "--json"]).await.map_err(invalid)?;
    let answer: Value = answer.lines().last().and_then(|l| serde_json::from_str(l).ok()).ok_or_else(|| invalid("codex remote-control start did not answer with JSON"))?;
    let status = answer["status"].as_str().unwrap_or("unknown");
    let name = answer["serverName"].as_str().unwrap_or("this machine");
    let mut state = format!("{status}: {name}");
    if rules["allowedModelProviders"].is_null() {
        state += "; no Codex requirement keeps a thread from choosing another provider";
    }
    Ok(state)
}

/// Keeps Codex reachable for as long as the splitter runs.
pub(super) async fn keep(profile: PathBuf) {
    if !cfg!(target_os = "linux") {
        return std::future::pending().await;
    }
    let mut last = "off".to_string();
    tokio::time::sleep(FIRST).await;
    loop {
        let state = match Settings::read(&profile) {
            Ok(settings) => pass(&profile, &settings.program("codex")).await,
            Err(e) => Err(e),
        };
        let state = state.unwrap_or_else(|e| format!("error: {e}"));
        // A change of state once, not every pass.
        if last != state {
            super::log(&profile, json!({"route":"codex-remote","state":state}));
            last = state;
        }
        tokio::time::sleep(EVERY).await;
    }
}

fn set(profile: &Path, on: bool) -> std::io::Result<()> {
    let mut config = super::config(profile)?;
    config[SETTING] = on.into();
    private::write(&profile.join("splitter.json"), &serde_json::to_vec_pretty(&config)?)
}

/// `codex-remote on|off|sync <client-dir>`: changes the setting, and does one pass now.
pub async fn command(args: &[String]) -> std::io::Result<()> {
    let [action, profile] = args else { return Err(invalid(USAGE)) };
    if !cfg!(target_os = "linux") {
        return Err(invalid("codex-remote is for Linux; on Windows a phone connects to the ChatGPT app"));
    }
    let profile = std::path::absolute(profile)?;
    match action.as_str() {
        "on" => set(&profile, true)?,
        "off" => set(&profile, false)?,
        "sync" => {}
        _ => return Err(invalid(USAGE)),
    }
    let program = Settings::read(&profile)?.program("codex");
    println!("Codex remote control: {}", pass(&profile, &program).await?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pool_is_known_by_its_address() {
        let client = json!({"poolOrigin":"https://pool.example.ts.net:8317","catalogOrigin":"https://pool.example.ts.net:8330"});
        let codex = |provider: &str, url: &str| json!({"model_provider":provider,"model_providers":{"mine":{"base_url":url}}});
        for url in ["https://pool.example.ts.net:8317/v1", "https://pool.example.ts.net:8330/v1"] {
            assert!(pooled(&codex("mine", url), &client), "{url}");
        }
        for url in ["https://pool.example.ts.net/v1", "http://pool.example.ts.net:8317/v1", "https://pool.example.ts.net.evil.test:8317/v1", "", "x"] {
            assert!(!pooled(&codex("mine", url), &client), "{url}");
        }
        // Codex's own provider, named or by default, has no address of its own here.
        assert!(!pooled(&codex("openai", "https://pool.example.ts.net:8317/v1"), &client));
        assert!(!pooled(&json!({"model_provider":null,"model_providers":{}}), &json!({"poolOrigin":"https://pool.example.ts.net:8317"})));
    }

    /// A stand-in for Codex's command, which notes what it was given.
    #[cfg(unix)]
    #[tokio::test]
    async fn codex_is_reachable_only_when_signed_in_and_on_the_pool() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("client-remote-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let put = |name: &str, text: &str| std::fs::write(root.join(name), text).unwrap();
        let script = r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
if [ "$*" != app-server ]; then
  echo "$*" >> got
  [ ! -f broken ] || { echo 'Error: the connection is errored.' >&2; exit 1; }
  echo '{"status":"connected","serverName":"box"}'
  exit
fi
while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"id":\([0-9]*\).*/\1/p')
  case $line in
    *account/read*) answer="{\"account\":$(cat account)}" ;;
    *config/read*) answer="{\"config\":$(cat config)}" ;;
    *configRequirements/read*) answer="{\"requirements\":$(cat rules)}" ;;
    *) answer='{}' ;;
  esac
  [ -z "$id" ] || echo "{\"id\":$id,\"result\":$answer}"
done
"#;
        put("codex", script);
        std::fs::set_permissions(root.join("codex"), std::fs::Permissions::from_mode(0o700)).unwrap();
        let program = root.join("codex").to_string_lossy().into_owned();
        let pool = r#"{"model_provider":"p","model_providers":{"p":{"base_url":"https://pool.example.ts.net:8330/v1"}}}"#;
        put("splitter.json", r#"{"schema":"claude-splitter/v1","poolOrigin":"https://pool.example.ts.net:8330","port":8326}"#);
        put("config", pool);
        put("rules", "null");
        put("account", "null");
        let state = async || pass(&root, &program).await.map_err(|e| e.to_string());
        let got = || std::fs::read_to_string(root.join("got")).unwrap_or_default().lines().map(String::from).collect::<Vec<_>>();
        const START: &str = "remote-control start --json";
        const STOP: &str = "app-server daemon disable-remote-control";

        assert_eq!(state().await.unwrap(), "off");
        set(&root, true).unwrap();
        assert!(state().await.unwrap().starts_with("needs-login"));
        put("account", r#"{"type":"chatgpt"}"#);
        put("config", r#"{"model_provider":null,"model_providers":{}}"#);
        assert!(state().await.unwrap().starts_with("off: Codex's default provider"));
        assert!(got().is_empty(), "{:?}", got());

        put("config", pool);
        assert!(state().await.unwrap().starts_with("connected: box; no Codex requirement"));
        put("rules", r#"{"allowedModelProviders":["p"]}"#);
        assert_eq!(state().await.unwrap(), "connected: box");
        assert_eq!(got(), [START, START]);
        put("broken", "");
        assert_eq!(state().await.unwrap_err(), "codex remote-control start --json: the connection is errored.");
        std::fs::remove_file(root.join("broken")).unwrap();

        // Leaving the pool closes the way in, once; coming back opens it.
        put("config", r#"{"model_provider":"openai","model_providers":{}}"#);
        for _ in 0..2 {
            assert!(state().await.unwrap().starts_with("off"));
        }
        put("config", pool);
        assert_eq!(state().await.unwrap(), "connected: box");
        set(&root, false).unwrap();
        for _ in 0..2 {
            assert_eq!(state().await.unwrap(), "off");
        }
        assert_eq!(got()[3..], [STOP, START, STOP]);
        std::fs::remove_dir_all(root).unwrap();
    }
}
