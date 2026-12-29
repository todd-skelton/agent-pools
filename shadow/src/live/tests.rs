//! Live mode's guards: which roots open, what a rehearsal holds, and the gateway's machines.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::{Install, MARKER, rehearsal, services};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pools-live-{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(dir).unwrap()
}

fn put(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A live install with the two documents every root needs.
fn live_install(base: &Path) -> PathBuf {
    let live = base.join("live");
    put(&live.join("state/install.json"), r#"{"capacityForecast":{"enabled":true},"expectedAccounts":3}"#);
    put(&live.join("state/secrets.json"), r#"{"managementKey":"live-key"}"#);
    put(&live.join("state/pool-state.json"), r#"{"accounts":[]}"#);
    live
}

fn refused(r: std::io::Result<Install>) -> String {
    r.expect_err("refused").to_string()
}

#[test]
fn the_live_install_opens_only_with_live_and_live_names_only_it() {
    let base = scratch("open");
    let live = live_install(&base);
    assert!(refused(Install::open(&live, &live, false)).contains("pass --live"));
    // Windows names the same directory in other letters; Linux names another one, which is not there.
    let shouted = PathBuf::from(live.to_string_lossy().to_uppercase());
    if cfg!(windows) {
        assert!(refused(Install::open(&shouted, &live, false)).contains("pass --live"), "the same directory in other letters");
    } else {
        assert!(Install::open(&shouted, &live, true).is_err(), "another directory is not the live install");
    }
    let opened = Install::open(&live, &live, true).unwrap();
    assert!(!opened.rehearsal);
    assert_eq!(opened.args().last().map(String::as_str), Some("--live"));

    let other = base.join("other");
    put(&other.join(MARKER), "{}");
    put(&other.join("state/install.json"), "{}");
    put(&other.join("state/secrets.json"), "{}");
    assert!(refused(Install::open(&other, &live, true)).contains("is not it"));
    let rehearsal = Install::open(&other, &live, false).unwrap();
    assert!(rehearsal.rehearsal);
    assert_eq!(rehearsal.args(), vec![super::plain(other.clone()).to_string_lossy().into_owned()]);
    assert!(!rehearsal.root.to_string_lossy().starts_with(r"\\?\"), "the root is named as a process names it");
}

/// The retired Go proxy's build, which an old record can still name.
const RETIRED: &str = if cfg!(windows) {
    "proxy/7.2.158-pool.64/cli-proxy-api.exe"
} else {
    "proxy/7.2.158-pool.64/cli-proxy-api"
};
const PROXY: &str = if cfg!(windows) {
    "pool-rs/2026.12.28/pool-proxy.exe"
} else {
    "pool-rs/2026.12.28/pool-proxy"
};
const PREVIOUS: &str = if cfg!(windows) {
    "pool-rs/2026.12.27/pool-proxy.exe"
} else {
    "pool-rs/2026.12.27/pool-proxy"
};

/// The live install at `live` with `proxy` selected and a version of the port current.
fn selecting(live: &Path, proxy: &str) -> Install {
    put(
        &live.join("state/install.json"),
        &json!({ "proxyBinary": proxy }).to_string(),
    );
    put(
        &live.join("pool-rs/pool-rs.json"),
        r#"{"current":"2026.12.28"}"#,
    );
    put(&live.join(PROXY), "the canary's build");
    Install::open(live, live, true).unwrap()
}

/// What a first cutover to [`PROXY`] leaves.
fn cut_over(live: &Path) {
    put(&live.join(super::CUTOVER), &json!({ "proxyBinary": PROXY, "canarySha256": pools_gateway::sha256("the canary's build"), "legacyProxyBinary": null }).to_string());
    put(
        &live.join("proxy.yaml"),
        "port: 8317\ntoken-refresh-owner: true\n",
    );
}

#[test]
fn an_installed_proxy_is_not_selected_by_being_there() {
    let live = live_install(&scratch("proxy-selection"));
    let install = selecting(&live, PREVIOUS);
    cut_over(&live);
    assert_eq!(
        install.proxy_binary(),
        install.at_root(PREVIOUS),
        "the proxy that is set is the one that runs"
    );
    put(&live.join("state/install.json"), "{}");
    let default = install.proxy_binary();
    assert!(
        default.ends_with(if cfg!(windows) {
            "pool-proxy.exe"
        } else {
            "pool-proxy"
        }),
        "without a setting it is Agent Pools' default, not {default:?}"
    );
}

#[test]
fn the_live_install_starts_only_the_proxy_a_cutover_names_or_the_one_before() {
    let live = live_install(&scratch("proxy-check"));
    let install = selecting(&live, PROXY);
    let exe = install.proxy_binary();
    let refused = || install.check_proxy(&exe).expect_err("refused");
    assert!(refused().contains("no cutover is recorded"));
    cut_over(&live);
    assert_eq!(install.check_proxy(&exe), Ok(()));

    for yaml in [
        "port: 8317\n",
        "token-refresh-owner: false\n",
        "# token-refresh-owner: true\n",
        "a:\n  token-refresh-owner: true\n",
        "token-refresh-owner: true\ntoken-refresh-owner: false\n",
    ] {
        put(&live.join("proxy.yaml"), yaml);
        assert!(refused().contains("token-refresh-owner"), "{yaml}");
    }
    put(
        &live.join("proxy.yaml"),
        "token-refresh-owner: true # no other proxy uses auth-dir\r\n",
    );
    assert_eq!(install.check_proxy(&exe), Ok(()));

    // A cutover from one build to another keeps a hashed rollback path.
    let legacy = install.at_root(PREVIOUS);
    put(&legacy, "the earlier build");
    put(
        &live.join(super::CUTOVER),
        &json!({
            "proxyBinary": PROXY,
            "canarySha256": pools_gateway::sha256("the canary's build"),
            "legacyProxyBinary": PREVIOUS,
            "legacySha256": pools_gateway::sha256("the earlier build"),
        })
        .to_string(),
    );
    assert_eq!(install.check_proxy(&legacy), Ok(()));

    put(&exe, "another build");
    assert!(refused().contains("passed the canary"));
    put(
        &live.join(super::CUTOVER),
        r#"{"proxyBinary":"pool-rs/older/pool-proxy"}"#,
    );
    assert!(refused().contains("does not name"));

    // The retired Go proxy is no way back, also when an old record names it without its hash.
    let retired = install.at_root(RETIRED);
    assert!(
        install
            .check_proxy(&retired)
            .unwrap_err()
            .contains("is not there")
    );
    put(&retired, "go");
    assert!(install.check_proxy(&retired).unwrap_err().contains("does not name"));
    put(
        &live.join(super::CUTOVER),
        &json!({ "proxyBinary": PROXY, "legacyProxyBinary": RETIRED, "legacySha256": null }).to_string(),
    );
    assert!(install.check_proxy(&retired).unwrap_err().contains("passed the canary"));
}

#[test]
fn a_refused_proxy_is_logged_and_not_started_until_the_cutover_is_complete() {
    let live = live_install(&scratch("proxy-refused"));
    let install = selecting(&live, PROXY);
    let events =
        || std::fs::read_to_string(live.join("logs/pool-events.jsonl")).unwrap_or_default();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let supervisor = super::proxy::Supervisor::new(install, Default::default());
        supervisor.clone().start().await;
        supervisor.after_check(false).await;
        assert_eq!(supervisor.processes(), json!([]));
    });
    let events = events();
    assert_eq!(
        events.lines().count(),
        1,
        "nothing else was tried: {events}"
    );
    assert!(
        events.contains("proxy-selection-refused") && events.contains("no cutover is recorded"),
        "{events}"
    );
}

#[test]
fn a_root_that_is_not_a_rehearsal_or_overlaps_the_live_install_is_refused() {
    let base = scratch("refuse");
    let live = live_install(&base);
    let plain = base.join("plain");
    put(&plain.join("state/install.json"), "{}");
    put(&plain.join("state/secrets.json"), "{}");
    assert!(refused(Install::open(&plain, &live, false)).contains("not a rehearsal"));

    // A marker inside the live install does not make part of it a rehearsal.
    let inside = live.join("state");
    put(&inside.join(MARKER), "{}");
    put(&inside.join("state/install.json"), "{}");
    put(&inside.join("state/secrets.json"), "{}");
    assert!(refused(Install::open(&inside, &live, false)).contains("overlaps"));
    // Nor one holding it.
    put(&base.join(MARKER), "{}");
    put(&base.join("state/install.json"), "{}");
    put(&base.join("state/secrets.json"), "{}");
    assert!(refused(Install::open(&base, &live, false)).contains("overlaps"));

    let broken = base.join("broken");
    put(&broken.join(MARKER), "{}");
    put(&broken.join("state/install.json"), "[]");
    put(&broken.join("state/secrets.json"), "{}");
    assert!(refused(Install::open(&broken, &live, false)).contains("not a JSON object"));
    assert!(Install::open(&base.join("missing"), &live, false).is_err());
}

#[test]
fn a_rehearsal_holds_made_up_secrets_its_own_ports_and_the_stand_in() {
    let base = scratch("make");
    let live = live_install(&base);
    let exe = base.join("pools-shadow.exe");
    put(&exe, "not really a program");
    let dest = base.join("rehearsal");
    rehearsal::make(&crate::sources::Install::new(&live), &dest, &exe).unwrap();

    let install = Install::open(&dest, &live, false).unwrap();
    assert!(install.rehearsal);
    let secrets = install.secrets().unwrap();
    for k in ["managementKey", "clientKey", "remoteDesktopKey", "publicGatewaySessionSecret"] {
        let v = secrets[k].as_str().unwrap();
        assert!(v.starts_with("rehearsal-") && v.len() >= 32, "{k}");
    }
    assert_ne!(secrets["managementKey"], json!("live-key"));
    let settings = install.settings();
    assert_eq!(settings["capacityForecast"], json!({ "enabled": true }), "the copy's settings are kept");
    let [proxy, service, gateway] = rehearsal::PORTS;
    assert_eq!((install.proxy_port(), install.supervisor_port()), (proxy, service));
    assert_eq!(settings["publicGateway"]["port"], json!(gateway));
    for p in rehearsal::PORTS {
        assert!(![8317, 8318, 8327, 8330].contains(&p) && !(8320..=8324).contains(&p), "{p} is the live install's or the copy's");
    }

    // The stand-in is where an owned proxy is, running the rehearsal's config.
    let binary = install.proxy_binary();
    assert_eq!(std::fs::read_to_string(&binary).unwrap(), "not really a program");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&binary).unwrap().permissions().mode() & 0o111, 0o111, "the stand-in can be run");
    }
    let actual = json!({ "ExecutablePath": binary, "CommandLine": format!("\"{}\" -config {}", binary.display(), install.proxy_config().display()) });
    assert!(pool_core::supervise::owned_proxy(Some(&actual), &install.root.to_string_lossy(), &install.proxy_config().to_string_lossy()));
    assert!(std::fs::read_to_string(install.proxy_config()).unwrap().contains(&format!("port: {proxy}")));

    // The machine is made up.
    let keys = super::read_json(&dest.join("stand-in/keys.json")).unwrap();
    let machines = services::clients(Some(&super::read_json(&dest.join("state/remote-clients.json")).unwrap()));
    assert_eq!(machines.len(), 1);
    assert_eq!(machines[0].key_sha256, pools_gateway::sha256(keys["machineKey"].as_str().unwrap()));

    // It is not made over, and nothing of the live install changed.
    assert!(rehearsal::make(&crate::sources::Install::new(&live), &dest, &exe).is_err());
    assert_eq!(std::fs::read_to_string(live.join("state/secrets.json")).unwrap(), r#"{"managementKey":"live-key"}"#);
    assert!(!live.join(MARKER).exists());
}

#[test]
fn a_rehearsal_is_not_made_in_or_around_the_live_install() {
    let base = scratch("where");
    let live = live_install(&base);
    let exe = base.join("x.exe");
    put(&exe, "x");
    let source = crate::sources::Install::new(&live);
    assert!(rehearsal::make(&source, &live.join("rehearsal"), &exe).is_err());
    assert!(!live.join("rehearsal").exists(), "refused before anything was created");
    assert!(rehearsal::make(&source, &live, &exe).is_err());
}

#[test]
fn the_stand_in_runs_only_on_a_rehearsals_config() {
    let base = scratch("stand-in");
    let live = live_install(&base);
    put(&live.join("proxy.yaml"), "port: 8317\n");
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let err = rt.block_on(rehearsal::stand_in(&live.join("proxy.yaml"), &live)).unwrap_err();
    assert!(err.to_string().contains("pass --live"), "{err}");
    let other = base.join("other");
    put(&other.join("proxy.yaml"), "port: 1\n");
    assert!(rt.block_on(rehearsal::stand_in(&other.join("proxy.yaml"), &live)).is_err());
}

/// The lookup the takeover and the record rest on, against this process.
#[cfg(windows)]
#[test]
fn a_running_process_reads_with_its_identity() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let pid = std::process::id();
    let info = rt.block_on(super::machine::process_info(pid)).unwrap().expect("this process is running");
    assert_eq!(info["ProcessId"], json!(pid));
    assert!(pool_core::js::date_parse_value(info.get("CreationDate")).is_finite(), "{info}");
    assert!(info["ExecutablePath"].as_str().is_some_and(|p| p.ends_with(".exe")), "{info}");
    assert!(super::machine::alive(pid));
    // The same record CIM gives, field for field: the proxy's record (pid and creationDate) is
    // compared against it, so a millisecond or an offset apart would retire an adopted proxy.
    let cim = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &format!("Get-CimInstance Win32_Process -Filter \"ProcessId={pid}\" | Select-Object ProcessId, @{{n='CreationDate';e={{$_.CreationDate.ToString('yyyy-MM-ddTHH:mm:ss.fffK')}}}}, ExecutablePath, CommandLine | ConvertTo-Json -Compress")])
        .output()
        .unwrap();
    let cim: Value = serde_json::from_slice(&cim.stdout).unwrap();
    assert_eq!(info, cim);
    // No such process: none; process 4 (System) is another user's: its id, nothing else.
    assert_eq!(rt.block_on(super::machine::process_info(u32::MAX - 3)).unwrap(), None);
    assert_eq!(rt.block_on(super::machine::process_info(4)).unwrap().unwrap()["ProcessId"], json!(4));

    // A listener of this process's is found by its port, with the same details.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let owner = rt.block_on(super::machine::port_owner(port)).unwrap().expect("the port has a listener");
    assert_eq!(owner["ProcessId"], json!(pid));
    drop(listener);
    assert_eq!(rt.block_on(super::machine::port_owner(port)).unwrap(), None);
}

#[test]
fn the_tailnet_view_comes_from_the_ports_own_settings_both_fields_or_none() {
    let base = scratch("tailnet");
    let live = live_install(&base);
    let install = Install::open(&live, &live, true).unwrap();
    assert!(install.tailnet().unwrap().is_none(), "no pool-rs.json");
    put(&live.join(super::PORT_SETTINGS), r#"{"current":"0.1.0-x"}"#);
    assert!(install.tailnet().unwrap().is_none(), "no tailnet in it");
    put(&live.join(super::PORT_SETTINGS), r#"{"current":"0.1.0-x","tailnet":{"origin":"https://box.example.ts.net:8443","owner":"me@example.com"}}"#);
    let t = install.tailnet().unwrap().expect("named");
    assert_eq!((t.origin.as_str(), t.owner.as_str()), ("https://box.example.ts.net:8443", "me@example.com"));
    put(&live.join(super::PORT_SETTINGS), r#"{"tailnet":{"origin":"https://box.example.ts.net:8443"}}"#);
    assert!(install.tailnet().is_err(), "one field without the other");
}

#[test]
fn the_gateway_takes_enabled_named_machines_with_a_full_hash() {
    let hash = "a".repeat(64);
    let doc: Value = json!({ "clients": [
        { "name": "one", "keySha256": hash },
        { "name": "off", "keySha256": hash, "disabled": true },
        { "name": "short", "keySha256": "abc" },
        { "name": "upper", "keySha256": "A".repeat(64) },
        { "keySha256": hash },
    ] });
    let names: Vec<String> = services::clients(Some(&doc)).into_iter().map(|c| c.name).collect();
    assert_eq!(names, vec!["one"]);
    assert!(services::clients(None).is_empty());
}
