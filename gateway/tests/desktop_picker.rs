//! The desktop picker listener through a real CONNECT + TLS hop to a fixture claude.ai.
use corten::extract::bytes_up_to;
use corten::http::{Body, Request, Response};
use pools_gateway::desktop_picker::{self, Config, Row};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio_rustls::{
    TlsAcceptor,
    rustls::{self, pki_types::PrivatePkcs8KeyDer},
};

type Seen = Arc<Mutex<Vec<(String, String, Option<String>)>>>;

fn pair() -> (TlsAcceptor, Vec<u8>) {
    let pair = rcgen::generate_simple_self_signed(vec!["claude.ai".into()]).unwrap();
    let der = pair.cert.der().to_vec();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![pair.cert.der().clone()], PrivatePkcs8KeyDer::from(pair.key_pair.serialize_der()).into())
        .unwrap();
    (TlsAcceptor::from(Arc::new(config)), der)
}

fn bootstrap() -> Value {
    json!({"account":{"uuid":"fixture"},"model_selector_config":[
        {"id":"code","models":[{"model":"claude-new-2","name":"New 2","description":"newest"}]},
        {"id":"chat","models":[{"model":"claude-new-2","name":"New 2","description":"newest"}]}
    ]})
}

async fn upstream() -> (u16, Seen) {
    let seen: Seen = Arc::default();
    let log = seen.clone();
    let service = tower::service_fn(move |req: Request| {
        let log = log.clone();
        async move {
            let (p, b) = req.into_parts();
            let body = String::from_utf8(bytes_up_to(b, 1 << 20).await.unwrap().unwrap().to_vec())
                .unwrap();
            let cookie = p
                .headers
                .get("cookie")
                .map(|v| v.to_str().unwrap().to_string());
            log.lock()
                .unwrap()
                .push((format!("{} {}", p.method, p.uri), body.clone(), cookie));
            let json = |status: u16, v: Value| {
                Response::builder().status(status).header("content-type", "application/json").header("etag", "\"fixture\"").body(Body::from(v.to_string())).unwrap()
            };
            Ok::<_, Infallible>(match (p.method.as_str(), p.uri.path()) {
                ("GET", "/api/bootstrap") => json(200, bootstrap()),
                ("GET", "/api/plain") => json(200, json!({"model_selector":"not the marker"})),
                ("PUT", path) if path.contains("/model_selector_state/") && body.contains("\"gpt-x\"") => {
                    json(400, json!({"error":{"message":"Unknown model"}}))
                }
                _ => json(200, json!({"ok":true})),
            })
        }
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(corten::Server::default().serve_on(
        vec![listener],
        service,
        std::future::pending(),
    ));
    (port, seen)
}

#[tokio::test]
async fn adds_rows_relays_everything_else_and_reports_the_selection_answer() {
    let (upstream_port, seen) = upstream().await;
    let (tls, cert) = pair();
    let events: Arc<Mutex<Vec<Value>>> = Arc::default();
    let e = events.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let rows = vec![Row {
        model: "gpt-x".into(),
        name: "GPT-X".into(),
        description: "pooled".into(),
        efforts: vec!["high".into()],
        default_effort: "high".into(),
    }];
    let mut config = Config::new(tls, rows, port);
    config.upstream_origin = format!("http://127.0.0.1:{upstream_port}");
    config.observe = Arc::new(move |v| e.lock().unwrap().push(v));
    let (app, _handle) = desktop_picker::app(config).unwrap();
    tokio::spawn(desktop_picker::serve(listener, app));

    let pac = reqwest::get(format!("http://127.0.0.1:{port}/proxy.pac")).await.unwrap().text().await.unwrap();
    assert!(pac.contains(&format!("PROXY 127.0.0.1:{port}")));

    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{port}")).unwrap())
        .add_root_certificate(reqwest::Certificate::from_der(&cert).unwrap())
        .build()
        .unwrap();

    // The bootstrap gains the row on the code surface only; ETag is dropped with the change.
    let r = client.get("https://claude.ai/api/bootstrap").header("cookie", "session=fixture").send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.headers().get("etag").is_none());
    let doc: Value = serde_json::from_str(&r.text().await.unwrap()).unwrap();
    let code = doc["model_selector_config"][0]["models"].as_array().unwrap();
    assert_eq!(code.len(), 2);
    assert_eq!(code[1], json!({"model":"gpt-x","name":"GPT-X","description":"pooled"}));
    assert_eq!(doc["model_selector_config"][1]["models"].as_array().unwrap().len(), 1);

    // Anything without the marker is byte-for-byte, with its own headers.
    let r = client.get("https://claude.ai/api/plain").send().await.unwrap();
    assert_eq!(r.headers()["etag"], "\"fixture\"");
    assert_eq!(r.text().await.unwrap(), json!({"model_selector":"not the marker"}).to_string());

    // Writes pass through with their body and cookie; a refused pool selection is reported.
    let r = client
        .put("https://claude.ai/api/organizations/cdc2561e-7baa-4645-bfe0-56b64d00aff8/model_selector_state/code")
        .header("cookie", "session=fixture")
        .header("content-type", "application/json")
        .body(json!({"model":"gpt-x"}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r = client.post("https://claude.ai/api/other").body("payload").send().await.unwrap();
    assert_eq!(r.status(), 200);

    // Only claude.ai is accepted.
    let other = reqwest::Client::builder().proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{port}")).unwrap()).build().unwrap();
    assert!(other.get("https://example.com/").send().await.is_err());

    let seen = seen.lock().unwrap().clone();
    assert!(seen.iter().any(|(r, _, c)| r == "GET /api/bootstrap" && c.as_deref() == Some("session=fixture")));
    assert!(seen.iter().any(|(r, b, c)| r.starts_with("PUT ") && b.contains("gpt-x") && c.is_some()));
    assert!(seen.iter().any(|(r, b, _)| r == "POST /api/other" && b == "payload"));

    let events = events.lock().unwrap().clone();
    let config = events.iter().find(|e| e["route"] == "desktop-picker-config").unwrap();
    assert_eq!(config["path"], "/api/bootstrap");
    assert_eq!(config["surfaces"][0]["added"], 1);
    let state = events.iter().find(|e| e["route"] == "desktop-picker-selection").unwrap();
    assert_eq!(state["path"], "/api/organizations/{id}/model_selector_state/code");
    assert_eq!(state["status"], 400);
    assert_eq!(state["pooled"], true);
    assert!(state["error"].as_str().unwrap().contains("Unknown model"));
    assert!(!events.iter().any(|e| e.to_string().contains("session=fixture")), "a cookie reached an event");
}

#[tokio::test]
async fn replaced_rows_reach_the_next_bootstrap_and_empty_rows_are_refused() {
    let (upstream_port, _seen) = upstream().await;
    let (tls, cert) = pair();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let row = |model: &str| Row {
        model: model.into(),
        name: model.to_uppercase(),
        description: "pooled".into(),
        efforts: vec!["high".into()],
        default_effort: "high".into(),
    };
    let mut config = Config::new(tls, vec![row("gpt-x")], port);
    config.upstream_origin = format!("http://127.0.0.1:{upstream_port}");
    let (app, handle) = desktop_picker::app(config).unwrap();
    tokio::spawn(desktop_picker::serve(listener, app));
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{port}")).unwrap())
        .add_root_certificate(reqwest::Certificate::from_der(&cert).unwrap())
        .build()
        .unwrap();
    let added = || async {
        let text = client.get("https://claude.ai/api/bootstrap").send().await.unwrap().text().await.unwrap();
        let doc: Value = serde_json::from_str(&text).unwrap();
        doc["model_selector_config"][0]["models"][1]["model"].as_str().unwrap().to_string()
    };
    assert_eq!(added().await, "gpt-x");
    assert!(handle.replace_rows(vec![]).is_err());
    assert_eq!(added().await, "gpt-x");
    handle.replace_rows(vec![row("gpt-y")]).unwrap();
    assert_eq!(added().await, "gpt-y");
}
