//! Shows the pool's alerts (an account that needs a new sign-in, a provider's outage) as this
//! machine's notifications: the pool usually runs where nobody sits. The pool answers only the
//! machines its `install.json` `alertMachines` names, so any other one asks once an hour.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use super::bridge::Settings;

const PATH: &str = "/v1/agent-pools/alerts";
/// The time of the last alert this machine showed, or of the pool's last one when it began.
const SEEN: &str = "alerts.json";
const EVERY: Duration = Duration::from_secs(60);
/// After a refusal: this machine is not named, the pool's build has no alerts yet, or the key is
/// refused, which counts towards the gateway's lockout of this address.
const REFUSED: Duration = Duration::from_secs(3600);

/// Asks the pool for alerts for as long as the splitter runs.
pub(super) async fn show(profile: std::path::PathBuf) {
    let mut last = None;
    loop {
        let (state, pause) = match check(&profile, |title, body| async move { crate::live::notify::toast(&title, &body).await }).await {
            Ok(200) => ("showing".to_string(), EVERY),
            Ok(status @ (401 | 403 | 404 | 429)) => (format!("the pool answered HTTP {status}"), REFUSED),
            Ok(status) => (format!("the pool answered HTTP {status}"), EVERY),
            Err(e) => (e.to_string(), EVERY),
        };
        // A change of state once, not every pass.
        if last.as_ref() != Some(&state) {
            super::log(&profile, json!({"route":"alerts","state":state}));
            last = Some(state);
        }
        tokio::time::sleep(pause).await;
    }
}

/// One pass: shows each alert since the last one shown. An alert that did not show is asked for
/// again on the next pass.
async fn check<F: Future<Output = Result<(), String>>>(profile: &Path, toast: impl Fn(String, String) -> F) -> std::io::Result<u16> {
    let settings = Settings::read(profile)?;
    let seen = std::fs::read(profile.join(SEEN)).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).and_then(|v| v["latest"].as_str().map(str::to_string));
    let path = match &seen {
        Some(seen) => format!("{PATH}?after={seen}"),
        None => PATH.into(),
    };
    let (status, bytes) = super::models::pool_call(profile, &settings.key(profile), reqwest::Method::GET, &path, None, 256 * 1024, Duration::from_secs(20)).await?;
    if status != 200 {
        return Ok(status);
    }
    let answer: Value = serde_json::from_slice(&bytes)?;
    let save = |at: &str| super::private::write(&profile.join(SEEN), json!({ "latest": at }).to_string().as_bytes());
    for alert in answer["alerts"].as_array().into_iter().flatten() {
        let text = |k: &str| alert[k].as_str().unwrap_or_default().to_string();
        toast(text("title"), text("body")).await.map_err(std::io::Error::other)?;
        save(&text("at"))?;
    }
    if seen.is_none() {
        save(answer["latest"].as_str().unwrap_or_default())?;
    }
    Ok(status)
}

/// A made-up machine and the gateway over real sockets. DPAPI seals the key, so Windows only.
#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn a_named_machine_shows_each_new_alert_once() {
        let root = std::env::temp_dir().join(format!("alerts-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("toasts.jsonl");
        let raise = |at: &str, title: &str| {
            use std::io::Write;
            let mut log = std::fs::OpenOptions::new().create(true).append(true).open(&file).unwrap();
            writeln!(log, "{}", json!({"at":at,"type":"toast","title":title,"body":"b"})).unwrap();
        };
        let mut config = pools_gateway::Config::new("pool.example.test", "http://127.0.0.1:9", "http://127.0.0.1:9");
        config.machine_hosts = vec!["127.0.0.1".into()];
        let clients = vec![pools_gateway::Client { name: "desktop".into(), key_sha256: pools_gateway::sha256("desktop-key") }];
        config.clients = Arc::new(move || clients.clone());
        let named: Arc<Mutex<Vec<String>>> = Arc::default();
        let (machines, log) = (named.clone(), file.clone());
        config.alerts = Arc::new(move || pools_gateway::alerts::Alerts { file: Some(log.clone()), machines: machines.lock().unwrap().clone() });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let app = pools_gateway::app(config).unwrap();
        tokio::spawn(corten::serve_on(vec![listener], app));
        std::fs::write(root.join("splitter.json"), json!({"schema":"claude-splitter/v1","poolOrigin":origin,"port":8319}).to_string()).unwrap();
        std::fs::write(root.join("pool-key.dpapi"), crate::live::ops::dpapi::protect(b"desktop-key").unwrap()).unwrap();

        let shown: Arc<Mutex<Vec<String>>> = Arc::default();
        let toast = |title: String, _: String| {
            shown.lock().unwrap().push(title);
            std::future::ready(Ok(()))
        };
        raise("2026-01-01T00:00:00.000Z", "old");
        assert_eq!(check(&root, toast).await.unwrap(), 404);
        named.lock().unwrap().push("Desktop".into());
        assert_eq!(check(&root, toast).await.unwrap(), 200);
        assert!(shown.lock().unwrap().is_empty(), "alerts from before this machine was named stay quiet");

        raise("2026-01-02T00:00:00.000Z", "one");
        raise("2026-01-02T00:00:01.000Z", "two");
        let failed = check(&root, |title: String, _: String| std::future::ready(if title == "two" { Err("no".into()) } else { Ok(()) })).await;
        assert!(failed.is_err());
        for _ in 0..2 {
            assert_eq!(check(&root, toast).await.unwrap(), 200);
        }
        assert_eq!(*shown.lock().unwrap(), ["two"], "the one that did not show, and only once");
        std::fs::remove_dir_all(root).unwrap();
    }
}
