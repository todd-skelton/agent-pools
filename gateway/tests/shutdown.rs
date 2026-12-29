//! Shutdown is the whole process's (`corten::shutdown`), so this file has one test and Cargo runs
//! it in a process of its own.
use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant};

use corten::http::{Body, Request, Response};
use futures_util::StreamExt;
use pools_gateway::{Client, Config, claude_split, sha256};
use tokio::net::TcpListener;
use tokio_rustls::{
    TlsAcceptor,
    rustls::{self, pki_types::PrivatePkcs8KeyDer},
};

const HOST: &str = "pool.example.test";
const MACHINE_KEY: &str = "ap-machine-fixture-key";
const LOCAL_KEY: &str = "fixture-local-proxy-key-32-characters";
/// Corten closes the streams of an app with no deadline this long into shutdown, unless told.
const CORTENS_OWN: Duration = Duration::from_secs(5);
const ENDS: Duration = Duration::from_millis(6500);
const GRACE: Duration = Duration::from_secs(8);

/// `/v1/messages` streams one event at once and `message_stop` after [`ENDS`]; asked for
/// `endless`, it is quiet after the first.
async fn upstream() -> String {
    let service = tower::service_fn(|req: Request| async move {
        let endless = req.headers().contains_key("x-endless");
        let pieces = futures_util::stream::unfold(0, move |n| async move {
            match n {
                0 => {}
                1 if endless => std::future::pending().await,
                1 => tokio::time::sleep(ENDS).await,
                _ => return None,
            }
            let event = if n == 0 {
                "event: ping\ndata: {}\n\n"
            } else {
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
            };
            Some((Ok::<_, Infallible>(event), n + 1))
        });
        Ok::<_, Infallible>(
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(pieces).ends_with_client())
                .unwrap(),
        )
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    // Its own stop: the process's shutdown leaves it running.
    tokio::spawn(corten::Server::default().serve_on(
        vec![listener],
        service,
        std::future::pending(),
    ));
    url
}

fn tls() -> (TlsAcceptor, reqwest::Certificate) {
    let pair = rcgen::generate_simple_self_signed(vec!["api.anthropic.com".into()]).unwrap();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![pair.cert.der().clone()],
        PrivatePkcs8KeyDer::from(pair.key_pair.serialize_der()).into(),
    )
    .unwrap();
    (
        TlsAcceptor::from(Arc::new(config)),
        reqwest::Certificate::from_der(pair.cert.der()).unwrap(),
    )
}

/// Reads to the end: what came, whether it ended whole, and when.
async fn read(
    mut stream: impl futures_util::Stream<Item = reqwest::Result<impl AsRef<[u8]>>> + Unpin,
) -> (String, bool, Instant) {
    let mut text = Vec::new();
    while let Some(piece) = stream.next().await {
        match piece {
            Ok(piece) => text.extend_from_slice(piece.as_ref()),
            Err(_) => return (String::from_utf8(text).unwrap(), false, Instant::now()),
        }
    }
    (String::from_utf8(text).unwrap(), true, Instant::now())
}

#[tokio::test(flavor = "multi_thread")]
async fn streams_in_progress_have_the_configured_grace_and_no_more() {
    let upstream = upstream().await;

    let mut config = Config::new(HOST, &upstream, &upstream);
    config.clients = Arc::new(|| {
        vec![Client {
            name: "work-pc".into(),
            key_sha256: sha256(MACHINE_KEY),
        }]
    });
    config.pool_key = Arc::new(|| Some("pool-fixture-key".into()));
    config.shutdown_grace = GRACE;
    let gateway = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_url = format!("http://{}/v1/messages", gateway.local_addr().unwrap());
    let gateway = tokio::spawn(corten::serve_on(
        vec![gateway],
        pools_gateway::app(config).unwrap(),
    ));

    let (acceptor, ca) = tls();
    let mut config =
        claude_split::Config::new(&upstream, "fixture-pool-key", LOCAL_KEY, acceptor, i64::MAX);
    config.shutdown_grace = GRACE;
    let splitter = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = reqwest::Proxy::all(format!("http://{}", splitter.local_addr().unwrap()))
        .unwrap()
        .basic_auth("probe", LOCAL_KEY);
    let splitter = tokio::spawn(corten::serve_on(
        vec![splitter],
        claude_split::app(config).unwrap().0,
    ));

    let direct = reqwest::Client::builder().no_proxy().build().unwrap();
    let through = reqwest::Client::builder()
        .proxy(proxy)
        .add_root_certificate(ca)
        .build()
        .unwrap();
    let mut streams = Vec::new();
    for (name, http, url) in [
        ("gateway", &direct, gateway_url.as_str()),
        (
            "splitter",
            &through,
            "https://api.anthropic.com/v1/messages",
        ),
    ] {
        for endless in [false, true] {
            let mut request = http.post(url).header("x-api-key", MACHINE_KEY).body("{}");
            if name == "gateway" {
                request = request.header("host", HOST);
            }
            if endless {
                request = request.header("x-endless", "1");
            }
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), 200, "{name}");
            let mut stream = response.bytes_stream();
            stream.next().await.unwrap().unwrap();
            streams.push((name, endless, tokio::spawn(read(stream))));
        }
    }

    let began = Instant::now();
    corten::shutdown();
    for (name, endless, stream) in streams {
        let (text, whole, ended) = tokio::time::timeout(GRACE * 2, stream)
            .await
            .expect("a stream outlived the grace")
            .unwrap();
        let after = ended - began;
        if endless {
            assert!(!whole && text.is_empty(), "{name}: {text}");
            assert!(
                after > GRACE - Duration::from_millis(500)
                    && after < GRACE + Duration::from_secs(3),
                "{name}: cut after {after:?}"
            );
        } else {
            assert!(
                whole && text.contains("message_stop"),
                "{name}: ended after {after:?} with {text:?}"
            );
            assert!(
                after > CORTENS_OWN,
                "{name}: too short to show the grace: {after:?}"
            );
        }
    }
    for (name, server) in [("gateway", gateway), ("splitter", splitter)] {
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap_or_else(|_| panic!("{name} did not return"))
            .unwrap()
            .unwrap();
    }
}
