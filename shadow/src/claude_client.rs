//! Native client-side lifecycle for the Claude splitter. It uses its own protected client
//! directory on a pool host or a remote workstation, not the pool host's shared auth/state.
//! The PowerShell installer is provisioning only; no PowerShell or Node runs in service.
mod alerts;
pub mod bridge;
mod certificates;
pub mod data;
pub mod desktop_picker;
pub mod instructions;
mod key;
pub mod maintenance;
mod notice;
mod private;
pub mod remote;
pub mod service;
pub mod settings;
mod skill;
pub mod projects;
pub mod models;
pub mod update;

use base64::Engine;
use pools_gateway::claude_split;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

struct Shutdown(claude_split::Handle);
impl Drop for Shutdown {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}

fn config(profile: &Path) -> std::io::Result<Value> {
    let c = crate::live::read_json(&profile.join("splitter.json"))?;
    if c["schema"] != "claude-splitter/v1" || c["poolOrigin"].as_str().is_none() || c["port"].as_u64().is_none_or(|p| !(1024..=65535).contains(&p)) {
        return Err(std::io::Error::other("Invalid splitter.json schema, poolOrigin or port"));
    }
    if c.get("catalogOrigin").is_some_and(|o| !o.is_string()) {
        return Err(std::io::Error::other("Invalid splitter.json catalogOrigin"));
    }
    if c.get("codexCatalog").is_some_and(|o| o.as_str().is_none_or(|p| !Path::new(p).is_absolute())) {
        return Err(std::io::Error::other("Invalid splitter.json codexCatalog; it must be an absolute path"));
    }
    if c.get("autoUpdate").is_some_and(|o| !o.is_boolean()) {
        return Err(std::io::Error::other("Invalid splitter.json autoUpdate; it must be true or false"));
    }
    if c.get("instructions").is_some_and(|o| !o.is_boolean()) {
        return Err(std::io::Error::other("Invalid splitter.json instructions; it must be true or false"));
    }
    if c.get("codexRemote").is_some_and(|o| !o.is_boolean()) {
        return Err(std::io::Error::other("Invalid splitter.json codexRemote; it must be true or false"));
    }
    Ok(c)
}

/// What the periodic catalog refresh keeps current: the Claude profile, when
/// `claude-models configure` manages it, and the Codex model catalog `codexCatalog` names.
/// `None` when there is nothing to do, so the pool is not asked.
fn refresh_targets(profile: &Path) -> std::io::Result<Option<(bool, Option<PathBuf>)>> {
    let codex = config(profile)?["codexCatalog"].as_str().map(PathBuf::from);
    let managed = models::managed(profile);
    Ok((managed || codex.is_some()).then_some((managed, codex)))
}

fn proxy_key(profile: &Path, create: bool) -> std::io::Result<String> {
    let p = profile.join("proxy-key.txt");
    if create && !p.exists() {
        private::write(&p, format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple()).as_bytes())?;
    }
    let key = std::fs::read_to_string(p)?;
    if key.len() < 32 || key.contains(['\r', '\n']) {
        return Err(std::io::Error::other("Invalid local proxy key"));
    }
    Ok(key)
}

fn log(profile: &Path, details: Value) {
    let path = profile.join("splitter-events.jsonl");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 5 * 1024 * 1024) {
        // Metadata only; at most two bounded files, as the prototype kept.
        let old = profile.join("splitter-events.jsonl.1");
        if old.exists() {
            let _ = std::fs::remove_file(&old);
        }
        let _ = std::fs::rename(&path, old);
    }
    let _ = crate::writer::io::append_event(&path, "claude-split", details);
}

/// The built-in auto-mode rules of the Claude Code installed now (`claude auto-mode defaults`).
async fn current_rules(claude: &str) -> Result<Value, &'static str> {
    let mut cmd = tokio::process::Command::new(claude);
    cmd.args(["auto-mode", "defaults"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    crate::live::machine::hide_window(&mut cmd);
    let out = tokio::time::timeout(Duration::from_secs(60), cmd.output())
        .await
        .map_err(|_| "claude auto-mode defaults timed out")?
        .map_err(|_| "claude could not be started")?;
    if !out.status.success() {
        return Err("claude auto-mode defaults failed");
    }
    let rules: Value = serde_json::from_slice(&out.stdout).map_err(|_| "claude auto-mode defaults is not JSON")?;
    claude_split::classifier::valid_defaults(&rules).then_some(rules).ok_or("claude auto-mode defaults has no rule lists")
}

fn rule_counts(rules: &Value) -> Value {
    ["allow", "soft_deny", "hard_deny", "environment"].iter().map(|k| (k.to_string(), json!(rules[k].as_array().map_or(0, Vec::len)))).collect()
}

/// Where the reviewer's rules come from: the installed Claude Code, read again each hour so an
/// update reaches the reviewer, and the last good copy for when Claude Code cannot answer.
struct Rules {
    settings: Arc<claude_split::classifier::Settings>,
    claude: String,
    copy: PathBuf,
}

impl Rules {
    async fn refresh(&self, profile: &Path) {
        match current_rules(&self.claude).await {
            Ok(rules) => {
                let counts = rule_counts(&rules);
                let text = serde_json::to_vec_pretty(&rules).unwrap_or_default();
                if self.settings.set_defaults(rules) {
                    let saved = private::write(&self.copy, &text).is_ok();
                    log(profile, json!({"route":"gpt-classifier-rules","source":"claude","changed":true,"saved":saved,"counts":counts}));
                }
            }
            Err(error) => log(profile, json!({"route":"gpt-classifier-rules","error":error})),
        }
    }
}

pub async fn run(command: &str, profile: &Path) -> std::io::Result<()> {
    if command == "init-claude-split" {
        private::directory(profile)?;
        config(profile)?;
        proxy_key(profile, true)?;
        certificates::ensure(profile)?;
        let c = config(profile)?;
        if desktop_picker::settings(&c, c["port"].as_u64().unwrap() as u16).map_err(std::io::Error::other)?.is_some() {
            desktop_picker::ensure(profile)?;
        }
        println!("Initialized native Agent Pools Claude client; no system proxy or trust store changed.");
        return Ok(());
    }
    let c = config(profile)?;
    let key = proxy_key(profile, false)?;
    let port = c["port"].as_u64().unwrap() as u16;
    if command == "check-claude-split" {
        return check(profile, port, &key).await;
    }
    // The key has no command-line or environment counterpart.
    let pool_key = key::read(&key::default_file(profile))?;
    // Bind before touching certificates/state. An existing proxy is never adopted or killed.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    private::directory(profile)?;
    let (tls, exp) = certificates::ensure(profile)?;
    let mut cfg = claude_split::Config::new(c["poolOrigin"].as_str().unwrap(), &pool_key, &key, tls, exp);
    let catalog_path = profile.join("model-catalog.json");
    if catalog_path.exists() {
        let catalog: pools_gateway::model_catalog::Catalog = serde_json::from_value(crate::live::read_json(&catalog_path)?)
            .map_err(|_| std::io::Error::other("Invalid Claude pool model catalog"))?;
        catalog.validate().map_err(std::io::Error::other)?;
        cfg.model_catalog = Some(catalog);
    }
    // Opt-in: `"gptClassifier":{}`. Optional `"model"` and `"effort"` name a separate reviewer
    // model; without them the proposing model reviews its own calls. The rules come from
    // `claude auto-mode defaults` (optional `"claude"`: the program, else `claude` on PATH); the
    // last good copy is kept in `"defaultsFile"` (else auto-mode-defaults.json in the profile).
    let gc = &c["gptClassifier"];
    let mut rules = None;
    if gc.is_object() {
        let model = gc["model"].as_str().map(String::from);
        let effort = gc["effort"].as_str().map(String::from);
        if effort.is_some() && model.is_none() {
            return Err(std::io::Error::other("gptClassifier effort needs a model"));
        }
        let claude = gc["claude"].as_str().unwrap_or("claude").to_string();
        let copy = gc["defaultsFile"].as_str().map_or_else(|| profile.join("auto-mode-defaults.json"), PathBuf::from);
        // Start on the saved copy when there is one (the hourly refresh reads Claude Code at
        // once); otherwise wait for Claude Code.
        let saved = crate::live::read_json(&copy).ok().filter(claude_split::classifier::valid_defaults);
        let initial = match saved {
            Some(saved) => Some(saved),
            None => match current_rules(&claude).await {
                Ok(current) => {
                    let _ = private::write(&copy, &serde_json::to_vec_pretty(&current).unwrap_or_default());
                    Some(current)
                }
                Err(error) => {
                    log(profile, json!({"route":"gpt-classifier-rules","error":error}));
                    None
                }
            },
        };
        // Without rules there is no review: Claude Code then uses its own classifier.
        match initial {
            Some(initial) => {
                let mut settings = claude_split::classifier::Settings::new(initial);
                settings.model = model;
                settings.effort = effort;
                let settings = Arc::new(settings);
                cfg.gpt_classifier = Some(settings.clone());
                rules = Some(Rules { settings, claude, copy });
            }
            None => log(profile, json!({"route":"gpt-classifier-unavailable","error":"No auto-mode rules"})),
        }
    }
    let log_profile = profile.to_path_buf();
    let observe: claude_split::Observe = Arc::new(move |event| log(&log_profile, event));
    cfg.observe = observe.clone();
    // The desktop picker listener is optional: anything wrong with it is logged and the splitter
    // runs without it.
    let picker = match desktop_picker::settings(&c, port) {
        Ok(Some(settings)) => match desktop_picker::prepare(profile, &settings, cfg.model_catalog.as_ref(), observe).await {
            Ok(picker) => {
                log(profile, json!({"route":"desktop-picker-start","port":settings.port,"surfaces":settings.surfaces}));
                Some(picker)
            }
            Err(error) => {
                log(profile, json!({"route":"desktop-picker-unavailable","error":error}));
                None
            }
        },
        Ok(None) => None,
        Err(error) => {
            log(profile, json!({"route":"desktop-picker-unavailable","error":error}));
            None
        }
    };
    let picker_tls = picker.as_ref().map(|(_, _, h)| h.clone());
    let picker_handle = picker_tls.clone();
    let (app, handle) = claude_split::app(cfg).map_err(std::io::Error::other)?;
    let project_profile = profile.to_path_buf();
    let app = app.task("claude-projects", move |signal| async move { projects::supervise(project_profile, async { signal.aborted().await; }).await });
    let bridge_profile = profile.to_path_buf();
    let app = app.task("bridge", move |signal| async move {
        tokio::select! {
            _ = async {
                let tools = async {
                    if update::standalone() {
                        bridge::tools::provide(&bridge_profile).await;
                    }
                };
                tokio::join!(tools, bridge::receive(bridge_profile.clone()), bridge::archive::keep(&bridge_profile))
            } => {}
            _ = signal.aborted() => {}
        }
    });
    let notice_profile = profile.to_path_buf();
    let app = app.task("quota-notice", move |signal| async move {
        tokio::select! {
            _ = async {
                if update::standalone() {
                    notice::provide(&notice_profile);
                }
                notice::watch(notice_profile).await
            } => {}
            _ = signal.aborted() => {}
        }
    });
    let instructions_profile = profile.to_path_buf();
    let app = app.task("instructions", move |signal| async move {
        tokio::select! {
            _ = async {
                if !update::standalone() {
                    return std::future::pending().await;
                }
                instructions::keep(instructions_profile).await
            } => {}
            _ = signal.aborted() => {}
        }
    });
    let wake_profile = profile.to_path_buf();
    let app = app.task("codex-wake", move |signal| async move {
        tokio::select! {
            _ = async {
                if !update::standalone() {
                    return std::future::pending().await;
                }
                bridge::wake::keep(&wake_profile).await
            } => {}
            _ = signal.aborted() => {}
        }
    });
    let refused_profile = profile.to_path_buf();
    let app = app.task("codex-refusals", move |signal| async move {
        tokio::select! {
            _ = async {
                if !update::standalone() {
                    return std::future::pending().await;
                }
                bridge::refused::keep(&refused_profile).await
            } => {}
            _ = signal.aborted() => {}
        }
    });
    let remote_profile = profile.to_path_buf();
    let app = app.task("codex-remote", move |signal| async move {
        tokio::select! {
            _ = async {
                if !update::standalone() {
                    return std::future::pending().await;
                }
                remote::keep(remote_profile).await
            } => {}
            _ = signal.aborted() => {}
        }
    });
    let maintenance_profile = profile.to_path_buf();
    let app = app.task("maintenance", move |signal| async move {
        tokio::select! {
            _ = async {
                if !update::standalone() {
                    return std::future::pending().await;
                }
                maintenance::keep(maintenance_profile).await
            } => {}
            _ = signal.aborted() => {}
        }
    });
    let app = if cfg!(windows) {
        let alerts_profile = profile.to_path_buf();
        app.task("alerts", move |signal| async move {
            tokio::select! {
                _ = alerts::show(alerts_profile) => {}
                _ = signal.aborted() => {}
            }
        })
    } else {
        app
    };
    let app = match picker {
        Some((listener, picker, _)) => {
            let picker_profile = profile.to_path_buf();
            app.task("desktop-picker", move |signal| async move {
                tokio::select! {
                    r = desktop_picker::serve(listener, picker) => log(&picker_profile, json!({"route":"desktop-picker-stopped","error":r.err()})),
                    _ = signal.aborted() => {}
                }
            })
        }
        None => app,
    };
    let _shutdown = Shutdown(handle.clone());
    let state_path = profile.join("probe-proxy.json");
    private::write(&state_path, json!({"schema":"claude-splitter/v1","runtime":"pools-rs","port":port,"pid":std::process::id(),"instanceId":handle.instance_id(),"proxyKey":key,"poolOrigin":c["poolOrigin"]}).to_string().as_bytes())?;
    println!("Agent Pools Claude splitter on 127.0.0.1:{port}");
    if update::standalone()
        && let Err(error) = update::write_launchers(profile)
    {
        log(profile, json!({"route":"client-update-launcher","error":error.to_string()}));
    }
    // A new build brings its own text of the agents' guide.
    if update::standalone()
        && let Some(directory) = models::managed_directory(profile)
    {
        skill::provide(profile, &directory);
    }
    let renew = async {
        loop {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            match certificates::ensure(profile) {
                Ok((tls, exp)) => handle.replace_tls(tls, exp),
                Err(_) => log(profile, json!({"route":"certificate-renewal","error":"RENEWAL_FAILED"})),
            }
            if let Some(picker) = &picker_tls {
                match desktop_picker::ensure(profile) {
                    Ok(tls) => picker.replace_tls(tls),
                    Err(_) => log(profile, json!({"route":"desktop-picker-certificate-renewal","error":"RENEWAL_FAILED"})),
                }
            }
        }
    };
    let refresh_rules = async {
        let Some(rules) = &rules else { return std::future::pending().await };
        loop {
            rules.refresh(profile).await;
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    };
    // The pool promotes a new model version on its own; this carries the promotion to Claude
    // Code (generated agents, picker and the live catalog) without a manual configure. Shortly
    // after startup, then hourly after the pool's :15 registry refresh.
    let refresh_models = async {
        tokio::time::sleep(CATALOG_FIRST).await;
        loop {
            refresh_catalog(profile, &handle, picker_handle.as_ref()).await;
            tokio::time::sleep(crate::writer::models::until_minute(CATALOG_MINUTE)).await;
        }
    };
    let keep_updated = async {
        if !update::standalone() {
            return std::future::pending().await;
        }
        update::keep(profile).await
    };
    let result = tokio::select! {
        r = corten::serve_on(vec![listener], app) => r,
        _ = handle.stopped() => Ok(()),
        _ = renew => Ok(()),
        _ = refresh_rules => Ok(()),
        _ = refresh_models => Ok(()),
        _ = keep_updated => Ok(()),
    };
    handle.shutdown();
    if crate::live::read_json(&state_path).is_ok_and(|s| s["instanceId"] == handle.instance_id()) {
        let _ = std::fs::remove_file(state_path);
    }
    result
}

const CATALOG_FIRST: Duration = Duration::from_secs(60);
const CATALOG_MINUTE: u32 = 25;

async fn refresh_catalog(profile: &Path, handle: &claude_split::Handle, picker: Option<&pools_gateway::desktop_picker::Handle>) {
    // Every failure leaves its target as it was (provisioning rolls back); the next hour retries.
    let fail = |route: &str, error: std::io::Error| log(profile, json!({"route":route,"error":error.to_string()}));
    let (managed, codex) = match refresh_targets(profile) {
        Ok(Some(targets)) => targets,
        Ok(None) => return,
        Err(error) => return fail("model-catalog-refresh", error),
    };
    let catalog = match models::fetch(profile).await.and_then(|c| c.validate().map(|()| c).map_err(std::io::Error::other)) {
        Ok(catalog) => catalog,
        Err(error) => return fail("model-catalog-refresh", error),
    };
    if managed {
        match models::apply(profile, catalog.clone()) {
            // Provisioned already, perhaps by `configure` since this process read the catalog.
            Ok(models::Refresh::Unchanged) => {
                let _ = handle.replace_catalog(catalog.clone());
                if let Some(p) = picker {
                    let _ = p.replace_rows(pools_gateway::desktop_picker::Row::openai(&catalog));
                }
            }
            Ok(models::Refresh::Changed { catalog, summary }) => {
                let ids: Vec<&str> = catalog.models.iter().map(|m| m.id.as_str()).collect();
                let live = handle.replace_catalog(catalog.clone()).err();
                let rows = picker.and_then(|p| p.replace_rows(pools_gateway::desktop_picker::Row::openai(&catalog)).err());
                log(profile, json!({"route":"model-catalog-refresh","changed":true,"models":ids,"provisioned":summary,"liveError":live,"pickerError":rows}));
            }
            Err(error) => fail("model-catalog-refresh", error),
        }
    }
    if let Some(path) = codex {
        match crate::codex_catalog::sync_file(&path, &catalog) {
            Ok(changes) if changes.is_empty() => {}
            Ok(changes) => log(profile, json!({"route":"codex-catalog-refresh","changed":true,"changes":changes})),
            Err(error) => fail("codex-catalog-refresh", error),
        }
    }
}

/// What the splitter on `port` says of itself.
async fn health(port: u16, key: &str) -> std::io::Result<Value> {
    let health_client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(|_| std::io::Error::other("Could not initialize local health check"))?;
    let auth = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("probe:{key}")));
    health_client
        .get(format!("http://127.0.0.1:{port}/health"))
        .header("proxy-authorization", auth)
        .send()
        .await
        .map_err(|_| std::io::Error::other("Native splitter health unavailable"))?
        .json()
        .await
        .map_err(|_| std::io::Error::other("Invalid native splitter health"))
}

async fn check(profile: &Path, port: u16, key: &str) -> std::io::Result<()> {
    let health = health(port, key).await?;
    if health["service"] != "agent-pools-claude-split" || health["certificateValid"] != true {
        return Err(std::io::Error::other("Not a healthy native Agent Pools Claude splitter"));
    }
    let ca = reqwest::Certificate::from_pem(&std::fs::read(profile.join("probe-certs/ca.pem"))?).map_err(|_| std::io::Error::other("Invalid profile CA"))?;
    let proxy = reqwest::Proxy::all(format!("http://127.0.0.1:{port}"))
        .map_err(|_| std::io::Error::other("Invalid proxy endpoint"))?
        .basic_auth("probe", key);
    let client = reqwest::Client::builder()
        .proxy(proxy)
        .add_root_certificate(ca)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|_| std::io::Error::other("Could not initialize verified client"))?;
    let r = client
        .get("https://api.anthropic.com/v1/models")
        .send()
        .await
        .map_err(|_| std::io::Error::other("Native splitter TLS/model check failed"))?;
    if !r.status().is_success() {
        return Err(std::io::Error::other(format!(
            "Pool Models returned HTTP {}; check pool connectivity/key",
            r.status().as_u16()
        )));
    }
    let models: Value = r.json().await.map_err(|_| std::io::Error::other("Invalid pool Models response"))?;
    let count = models["data"]
        .as_array()
        .ok_or_else(|| std::io::Error::other("Invalid pool Models response"))?
        .len();
    println!("PASS: native authenticated proxy, verified TLS, pool model discovery ({count} models). No inference or control-login credentials used.");
    Ok(())
}

#[cfg(test)]
mod refresh_target_tests {
    use super::*;

    #[test]
    fn the_pool_is_asked_only_for_a_managed_profile_or_a_named_codex_catalog() {
        let profile = std::env::temp_dir().join(format!("claude-refresh-targets-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&profile).unwrap();
        let write = |extra: Value| {
            let mut c = json!({"schema":"claude-splitter/v1","poolOrigin":"https://pool.example.ts.net:8317","port":8319});
            c.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            std::fs::write(profile.join("splitter.json"), c.to_string()).unwrap();
        };
        write(json!({}));
        assert_eq!(refresh_targets(&profile).unwrap(), None);
        let codex = std::env::temp_dir().join("models.json");
        write(json!({"codexCatalog": codex}));
        assert_eq!(refresh_targets(&profile).unwrap(), Some((false, Some(codex))));
        write(json!({"codexCatalog":"relative/models.json"}));
        assert!(refresh_targets(&profile).is_err());
        write(json!({"codexCatalog":42}));
        assert!(refresh_targets(&profile).is_err());
        std::fs::remove_dir_all(profile).unwrap();
    }
}
