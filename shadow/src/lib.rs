//! The Agent Pools shadow: the dashboard and `/api/summary` on Corten, built by `pool-core`
//! from the live install's files, beside the live service and never writing to it, with a
//! running parity check against what the live service publishes.
//!
//! Settings (environment):
//!
//! | Variable | Default | |
//! |---|---|---|
//! | `AGENT_POOLS_ROOT` | `D:\Users\ToddS\AgentPools` | the install, read only |
//! | `AGENT_POOLS_URL` | `http://127.0.0.1:8318` | the live service, for `GET /api/summary` |
//! | `SHADOW_STATE` | `shadow-state` next to the workspace | where `parity.jsonl` is appended |
//! | `SHADOW_WATCH_SECS` | 5 | how often the install's files are looked at |
//! | `SHADOW_SUMMARY_SECS` | 60 | how often the live summary is compared |
//! | `SHADOW_TAILNET_ORIGIN`, `SHADOW_TAILNET_OWNER` | none | the tailnet view ([`tailnet`]): the page's `https://` origin and the owner's Tailscale login |
//! | `PORT`, `HOST` | 8320, loopback | Corten's own |

mod app;
pub mod claude_client;
mod client_release;
pub mod codex_catalog;
mod dash;
mod design;
mod known_resets;
mod model_guide;
mod promotions;
mod live;
mod parity;
mod served;
mod shared_instructions;
mod sources;
mod tailnet;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;
pub mod ui;
mod watch;
mod work_log;
mod writer;

use std::path::PathBuf;
use std::time::Duration;

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.into())
}

fn secs(key: &str, default: u64) -> Duration {
    Duration::from_secs(
        std::env::var(key)
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|s| *s > 0)
            .unwrap_or(default),
    )
}

/// The program: `pools-shadow.exe` (a console program, for commands run by hand) and
/// `pools-rs.exe` (the same with no console, for the scheduled tasks) both call this.
pub fn run() -> std::io::Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("update") => {
            claude_client::update::attach_console();
            let args: Vec<String> = std::env::args().skip(2).collect();
            return tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(claude_client::update::command(&args));
        }
        Some("bridge") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            return tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(claude_client::bridge::command(&args));
        }
        Some("pool-data") => {
            claude_client::update::attach_console();
            let args: Vec<String> = std::env::args().skip(2).collect();
            return tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(claude_client::data::command(&args));
        }
        Some("client-release") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            return tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(client_release::command(&args));
        }
        Some("claude-models") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            return tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(claude_client::models::command(&args));
        }
        Some("model-guide") => return model_guide::command(&std::env::args().skip(2).collect::<Vec<_>>()),
        Some("shared-instructions") => return shared_instructions::command(&std::env::args().skip(2).collect::<Vec<_>>()),
        Some("claude-settings") => return claude_client::settings::command(&std::env::args().skip(2).collect::<Vec<_>>()),
        Some("client-service") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            return tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(claude_client::service::command(&args));
        }
        Some("instructions") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            return tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(claude_client::instructions::command(&args));
        }
        Some("codex-remote") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            return tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(claude_client::remote::command(&args));
        }
        Some("maintenance") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            return tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(claude_client::maintenance::command(&args));
        }
        Some("codex-models") => return codex_catalog::command(&std::env::args().skip(2).collect::<Vec<_>>()),
        Some("claude-projects") => return claude_client::projects::command(&std::env::args().skip(2).collect::<Vec<_>>()),
        Some("claude-rc-worker") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            return tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(claude_client::projects::worker(&args));
        }
        Some(command @ ("init-claude-split" | "serve-claude-split" | "check-claude-split")) => {
            let profile = std::env::args_os().nth(2).map(PathBuf::from).ok_or_else(|| std::io::Error::other("Claude client directory required"))?;
            return tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(claude_client::run(command, &profile));
        }
        Some("process-info") => return process_info_once(),
        Some("backup") => return live::ops::backup(&std::env::args().skip(2).collect::<Vec<_>>()),
        Some("restore") => return live::ops::restore(&std::env::args().skip(2).collect::<Vec<_>>()),
        Some("tunnel") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            let code = tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(live::ops::tunnel(&args))?;
            std::process::exit(code);
        }
        Some("check-value") => return check_value_once(),
        Some("check-attempts") => return check_attempts_once(),
        Some("check-registry") => return check_registry_once(),
        Some("make-copy") => return make_copy(),
        Some("make-rehearsal") => return make_rehearsal(),
        Some(command @ ("model-refresh" | "fetch-benchmarks")) => {
            let install = live::open_from_args(command)?;
            let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
            return runtime.block_on(live::models_once(install, command));
        }
        Some(command @ ("guardian" | "serve-service" | "serve-gateway")) => {
            let install = live::open_from_args(command)?;
            let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
            return match command {
                "guardian" => runtime.block_on(live::guardian::run(install)),
                "serve-service" => runtime.block_on(live::services::serve_service(install)),
                _ => runtime.block_on(live::services::serve_gateway(install)),
            };
        }
        // Started as the proxy is (`pool-proxy.exe -config <root>\proxy.yaml`): a rehearsal's
        // stand-in (live::rehearsal), refused on any other config.
        Some("-config" | "--config") => {
            let config = std::env::args().nth(2).ok_or_else(|| {
                std::io::Error::other("usage: pool-proxy.exe -config <rehearsal>\\proxy.yaml")
            })?;
            let live = env_or("AGENT_POOLS_ROOT", LIVE_ROOT);
            return tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?
                .block_on(live::rehearsal::stand_in(std::path::Path::new(&config), std::path::Path::new(&live)));
        }
        Some("run-copy") => {
            return tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?
                .block_on(run_copy());
        }
        Some("check-status") => {
            return tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(check_status_once());
        }
        _ => {}
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve())
}

async fn serve() -> std::io::Result<()> {
    let install = sources::Install::new(env_or("AGENT_POOLS_ROOT", r"D:\Users\ToddS\AgentPools"));
    let state_dir = std::env::var_os("SHADOW_STATE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../shadow-state"));
    let shadow = watch::Shadow::new(
        install,
        env_or("AGENT_POOLS_URL", "http://127.0.0.1:8318"),
        state_dir.join("parity.jsonl"),
    );
    set_tailnet(&shadow)?;
    println!(
        "shadow: reading {} (read only), comparing with {}",
        shadow.install.root().display(),
        shadow.live_url
    );
    // 8320 unless PORT says otherwise; the loopback pair, the drain and graceful shutdown are
    // serve's (corten#115).
    let listeners = corten::listeners(8320).await?;
    println!("shadow: listening on http://localhost:{}", listeners[0].local_addr()?.port());
    corten::serve_on(
        listeners,
        app::app(shadow, secs("SHADOW_WATCH_SECS", 5), secs("SHADOW_SUMMARY_SECS", 60)),
    )
    .await
}

/// The tailnet view from the environment, when it is set.
fn set_tailnet(shadow: &watch::Shared) -> std::io::Result<()> {
    if let Some(t) = tailnet::Tailnet::from_env().map_err(std::io::Error::other)? {
        println!("tailnet: {} answered; writes there only as {}", t.origin, t.owner);
        let _ = shadow.tailnet.set(t);
    }
    Ok(())
}

/// A port from the environment, or `default`.
fn port_env(name: &str, default: u16) -> std::io::Result<u16> {
    match std::env::var(name) {
        Ok(v) => v.parse().map_err(|_| std::io::Error::other(format!("{name} is not a port number: {v}"))),
        Err(_) => Ok(default),
    }
}

const LIVE_ROOT: &str = r"D:\Users\ToddS\AgentPools";

/// `pools-shadow process-info <pid>`: the record the proxy's adoption compares, as JSON.
fn process_info_once() -> std::io::Result<()> {
    let pid: u32 = std::env::args().nth(2).and_then(|p| p.parse().ok()).ok_or_else(|| std::io::Error::other("usage: pools-shadow process-info <pid>"))?;
    let info = tokio::runtime::Builder::new_current_thread().build()?.block_on(live::machine::process_info(pid)).map_err(|e| std::io::Error::other(e.message))?;
    println!("{}", info.unwrap_or(serde_json::Value::Null));
    Ok(())
}

/// `pools-shadow make-copy <dest>`: copies what the write side reads from the live install
/// (state documents, the four install.json settings, the usage samples) into `dest`. Reads the
/// live install only; refuses a `dest` that is or overlaps it.
fn make_copy() -> std::io::Result<()> {
    let dest = std::env::args().nth(2).ok_or_else(|| std::io::Error::other("usage: pools-shadow make-copy <dest>"))?;
    let live = sources::Install::new(env_or("AGENT_POOLS_ROOT", LIVE_ROOT));
    for p in writer::copy::make_copy(&live, std::path::Path::new(&dest))? {
        println!("{}", p.display());
    }
    Ok(())
}

/// `pools-shadow make-rehearsal <dest>`: a copy the live commands may run on (live::rehearsal),
/// its secrets, sign-ins, certificates and proxy made up. Reads the live install as make-copy does.
fn make_rehearsal() -> std::io::Result<()> {
    let dest = std::env::args().nth(2).ok_or_else(|| std::io::Error::other("usage: pools-shadow make-rehearsal <dest>"))?;
    let live = sources::Install::new(env_or("AGENT_POOLS_ROOT", LIVE_ROOT));
    for p in live::rehearsal::make(&live, std::path::Path::new(&dest), &std::env::current_exe()?)? {
        println!("{}", p.display());
    }
    Ok(())
}

/// `pools-shadow run-copy <root>`: the dashboard and the write side on a copy made by
/// `make-copy`, with a stand-in proxy on loopback. Refuses the live install. Settings:
/// `SHADOW_COPY_REFRESH_SECS` (120) and `SHADOW_COPY_DEGRADED_SECS` (30), `PORT` (8321) and
/// `SHADOW_COPY_GATEWAY_PORT` (8324; Agent Pools' 8330).
async fn run_copy() -> std::io::Result<()> {
    let root = std::env::args().nth(2).ok_or_else(|| std::io::Error::other("usage: pools-shadow run-copy <root>"))?;
    let live = env_or("AGENT_POOLS_ROOT", LIVE_ROOT);
    let root = writer::copy::guard(std::path::Path::new(&root), std::path::Path::new(&live)).map_err(|e| std::io::Error::other(e.0))?;
    // A key for this run only, known to the stand-in and the writer; never written down.
    let key = uuid::Uuid::new_v4().to_string();
    // The run's made-up inference keys (writer::edge), written under the copy's stand-in/.
    let keys = writer::edge::Keys::new();
    keys.write(&root)?;
    let proxy = writer::fake_proxy::start(root.clone(), key.clone(), Some(keys.client_key.clone())).await?;
    println!("copy: writing {} only; stand-in proxy at {proxy}", root.display());
    let io = std::sync::Arc::new(writer::io::FileIo::new(root.clone(), proxy.clone(), key));
    let service = format!("http://127.0.0.1:{}", port_env("PORT", 8321)?);
    let gateway = writer::edge::start_gateway(io.clone(), &keys, &proxy, &service, port_env("SHADOW_COPY_GATEWAY_PORT", 8324)?).await?;
    println!("copy: public gateway at http://127.0.0.1:{gateway} for Host {} (keys in stand-in/keys.json)", writer::edge::GATEWAY_HOST);
    let shadow = watch::Shadow::new(sources::Install::new(root.clone()), "(a copy: not compared)".into(), root.join("logs/parity.jsonl"));
    set_tailnet(&shadow)?;
    let delays = writer::Delays { every: secs("SHADOW_COPY_REFRESH_SECS", 120), degraded: secs("SHADOW_COPY_DEGRADED_SECS", 30), budget: 3 };
    // Back off an account's usage reads after a 429 (Agent Pools re-read it every cycle).
    let options = pool_core::refresh::Options { read_plans: true, usage_backoff: Some(Default::default()), ..Default::default() };
    let listeners = corten::listeners(8321).await?;
    println!("copy: listening on http://localhost:{}", listeners[0].local_addr()?.port());
    // model-refresh.mjs on the copy, probing through the stand-in (never codex or claude).
    let models = writer::models::StandIn::new(root.clone(), &proxy, keys.client_key.clone());
    let model_delays = (
        secs("SHADOW_COPY_MODEL_FIRST_SECS", writer::models::FIRST.as_secs()),
        secs("SHADOW_COPY_MODEL_REFRESH_SECS", writer::models::EVERY.as_secs()),
        secs("SHADOW_COPY_MODEL_RECHECK_SECS", writer::models::RECHECK_EVERY.as_secs()),
    );
    let copy = std::sync::Arc::new(writer::Copy::new(io).with_management_key(keys.management_key.clone()).with_models(models, model_delays));
    corten::serve_on(listeners, app::app_copy(shadow, copy, delays, options)).await
}

/// `pools-shadow check-value`: rebuilds the live `state/usage-value.json` once at its
/// `generatedAt`, with the pool state and forecast on disk now (the ones it read are gone, so
/// account rows may differ), and prints the check. Reads only.
fn check_value_once() -> std::io::Result<()> {
    let install = sources::Install::new(env_or("AGENT_POOLS_ROOT", r"D:\Users\ToddS\AgentPools"));
    let live = install
        .json("state/usage-value.json")
        .ok_or_else(|| std::io::Error::other("state/usage-value.json did not read"))?;
    let pool = install.json("state/pool-state.json").unwrap_or_default();
    let forecast = install.json("state/capacity-forecast.json");
    let written = install
        .modified("state/usage-value.json")
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(f64::INFINITY, |d| d.as_millis() as f64);
    let at = pool_core::js::date_parse_value(live.get("generatedAt"));
    // SHADOW_LEDGER_UNTIL (ISO time): another cut-off for ledger rows, to bracket the moment the
    // live report stopped reading the ledger.
    let written = std::env::var("SHADOW_LEDGER_UNTIL")
        .ok()
        .and_then(|s| pool_core::js::date_parse(&s))
        .unwrap_or(written);
    let inp = parity::ValueInputs {
        install: &install,
        pool: &pool,
        forecast: forecast.as_ref(),
        ledger_until: written,
        samples_until: at + 1000.0,
        ledger_rows: None,
    };
    let check = parity::check_value(&live, &inp, watch::now_ms());
    println!(
        "{}",
        serde_json::to_string_pretty(&check).unwrap_or_default()
    );
    Ok(())
}

/// `pools-shadow check-attempts`: rebuilds the live `state/routing-attempts.json` from the live
/// `state/session-usage.json` (written with it), `state/work.jsonl` and install.json's
/// `orchestratorRoot`, and says whether it is the same document. Reads only; work declared or
/// dispatched since is outside the window.
fn check_attempts_once() -> std::io::Result<()> {
    let install = sources::Install::new(env_or("AGENT_POOLS_ROOT", LIVE_ROOT));
    let read = |rel: &str| -> std::io::Result<serde_json::Value> {
        let text = std::fs::read_to_string(install.root().join(rel))?;
        serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text)).map_err(|e| std::io::Error::other(format!("{rel}: {e}")))
    };
    let (live, sessions, config) = (read("state/routing-attempts.json")?, read("state/session-usage.json")?, read("state/install.json")?);
    let root = config.get("orchestratorRoot").and_then(serde_json::Value::as_str);
    let declared = pool_core::work::declarations(&work_log::read(install.root()).map_err(std::io::Error::other)?);
    let port = writer::attempts::build(&sessions, root, &declared).map_err(std::io::Error::other)?;
    let (a, b) = (pool_core::js::stringify(&port), pool_core::js::stringify(&live));
    let count = |v: &serde_json::Value| v.get("attempts").and_then(serde_json::Value::as_array).map_or(0, Vec::len);
    println!("live {} attempts, port {} attempts, same document: {}", count(&live), count(&port), a == b);
    if a != b {
        let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
        let at = a.iter().zip(&b).position(|(x, y)| x != y).unwrap_or(a.len().min(b.len()));
        let around = |s: &[char]| s[at.saturating_sub(120).min(s.len())..(at + 120).min(s.len())].iter().collect::<String>();
        println!("port: {}\nlive: {}", around(&a), around(&b));
    }
    Ok(())
}

/// `pools-shadow check-registry`: rebuilds the live `state/model-registry.json` with
/// `pool_core::registry::build_registry` from the live inputs model-refresh.mjs read for it
/// (`model-families.json`, `state/live-models.json`, `state/model-admission.jsonl` up to its
/// `generatedAt`, `state/model-lineage.json`, its `harnessVersions`, at its `generatedAt`,
/// then `registry.benchmarks` from `state/benchmarks/latest.json`) and says whether it is the
/// same document. Reads only. The pool's `/api/status` at that moment was not kept, so it is
/// taken from what the registry recorded of it: each account's routing, status, disabled flag and
/// list time. The saved lineage is the build's output, which is its input again unless that run
/// promoted a model (then the check says so).
fn check_registry_once() -> std::io::Result<()> {
    use serde_json::{Value, json};
    let install = sources::Install::new(env_or("AGENT_POOLS_ROOT", LIVE_ROOT));
    let read = |rel: &str| -> std::io::Result<Value> {
        let text = std::fs::read_to_string(install.root().join(rel))?;
        serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text)).map_err(|e| std::io::Error::other(format!("{rel}: {e}")))
    };
    let live = read("state/model-registry.json")?;
    let lineage = read("state/model-lineage.json")?;
    let generated = live["generatedAt"].as_str().unwrap_or_default().to_string();
    let now = pool_core::js::date_parse(&generated).ok_or_else(|| std::io::Error::other("model-registry.json has no generatedAt"))?;
    if pool_core::js::values(lineage.get("events")).iter().any(|e| e.get("at").and_then(Value::as_str) == Some(generated.as_str())) {
        println!("the run at {generated} promoted a model: the saved lineage is not its input; not compared");
        return Ok(());
    }
    let probes: Vec<Value> = std::fs::read_to_string(install.root().join("state/model-admission.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.is_empty())
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|p| pool_core::js::date_parse_value(p.get("at")) <= now)
        .collect();
    // The pool's status as the registry recorded it, per account.
    let mut accounts: Vec<(String, Value)> = Vec::new();
    for (id, m) in pool_core::js::entries(live.get("models")) {
        for row in pool_core::js::values(m.get("accounts")) {
            let account = pool_core::js::to_string(row.get("account"));
            let pos = accounts.iter().position(|(a, _)| *a == account).unwrap_or_else(|| {
                let mut a = json!({ "id": account, "disabled": row["disabled"], "status": row["accountStatus"], "routingModels": {} });
                if let Some(at) = row.get("fetchedAt").filter(|v| v.is_string()) {
                    a["modelList"] = json!({ "source": "live", "fetchedAt": at });
                }
                accounts.push((account.clone(), a));
                accounts.len() - 1
            });
            if !row["routing"].is_null() {
                accounts[pos].1["routingModels"][&id] = json!({ "status": row["routing"] });
            }
        }
    }
    let status = json!({ "checkedAt": live["source"]["statusCheckedAt"], "accounts": accounts.into_iter().map(|(_, a)| a).collect::<Vec<_>>() });
    let input = json!({
        "liveModels": read("state/live-models.json")?,
        "status": status,
        "families": read("model-families.json")?,
        "probes": probes,
        "lineage": lineage,
        "harnessVersions": live["harnessVersions"],
        "now": now,
    });
    let built = pool_core::registry::build_registry(&input).map_err(std::io::Error::other)?;
    let mut port = built["registry"].clone();
    port["benchmarks"] = read("state/benchmarks/latest.json").unwrap_or(Value::Null);
    let (a, b) = (pool_core::js::stringify(&port), pool_core::js::stringify(&live));
    let count = |v: &Value| pool_core::js::entries(v.get("models")).len();
    println!(
        "live {} models at {generated} (generation {}, digest {}), port {} models (generation {}, digest {}), same document: {}",
        count(&live), live["generation"], live["authorityDigest"], count(&port), port["generation"], port["authorityDigest"], a == b
    );
    println!("same lineage: {}", pool_core::js::stringify(&built["lineage"]) == pool_core::js::stringify(&input["lineage"]));
    if a != b {
        let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
        let at = a.iter().zip(&b).position(|(x, y)| x != y).unwrap_or(a.len().min(b.len()));
        let around = |s: &[char]| s[at.saturating_sub(160).min(s.len())..(at + 160).min(s.len())].iter().collect::<String>();
        println!("port: {}\nlive: {}", around(&a), around(&b));
    }
    Ok(())
}

/// `pools-shadow check-status`: asks the live service for `/api/status` once and checks it.
async fn check_status_once() -> std::io::Result<()> {
    let install = sources::Install::new(env_or("AGENT_POOLS_ROOT", r"D:\Users\ToddS\AgentPools"));
    let url = format!(
        "{}/api/status",
        env_or("AGENT_POOLS_URL", "http://127.0.0.1:8318")
    );
    let live: serde_json::Value = reqwest::Client::builder()
        .no_proxy()
        .build()
        .map_err(std::io::Error::other)?
        .get(url)
        .send()
        .await
        .map_err(std::io::Error::other)?
        .json()
        .await
        .map_err(std::io::Error::other)?;
    let at = watch::now_ms();
    let check = parity::check_status(&live, &install, at, watch::now_ms());
    println!(
        "{}",
        serde_json::to_string_pretty(&check).unwrap_or_default()
    );
    Ok(())
}
