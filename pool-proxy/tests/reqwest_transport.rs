//! The reqwest transport against a loopback server that shows exactly what is on the wire.

use std::time::Duration;

use http::{HeaderMap, HeaderValue, Method};
use pool_proxy::reqwest_transport::ReqwestTransport;
use pool_proxy::service::{Transport, TransportError, UpstreamBody, UpstreamRequest};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};

const TOKEN: &str = "fixture-token";
const SOON: Duration = Duration::from_secs(10);
const QUIET: Duration = Duration::from_millis(300);

fn transport() -> ReqwestTransport {
    ReqwestTransport::new(ReqwestTransport::client_builder().build().unwrap())
}

async fn listen() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/v1/messages?beta=true",
        listener.local_addr().unwrap()
    );
    (listener, url)
}

fn request(url: &str) -> UpstreamRequest {
    let mut headers = HeaderMap::new();
    headers.insert("x-api-key", HeaderValue::from_static(TOKEN));
    UpstreamRequest {
        method: Method::POST,
        url: url.into(),
        headers,
        body: b"{\"a\":1}".to_vec(),
    }
}

/// Accepts one connection and reads one request with a `content-length`: its head and its body.
async fn accept(listener: &TcpListener) -> (TcpStream, String, Vec<u8>) {
    let (mut stream, _) = timeout(SOON, listener.accept())
        .await
        .expect("no connection")
        .unwrap();
    let mut bytes = Vec::new();
    loop {
        assert_ne!(
            timeout(SOON, stream.read_buf(&mut bytes))
                .await
                .expect("no request")
                .unwrap(),
            0,
            "cut off"
        );
        let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8(bytes[..end].to_vec()).unwrap();
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "));
        let length: usize = length.expect("no content-length").parse().unwrap();
        if bytes.len() >= end + 4 + length {
            return (stream, head, bytes.split_off(end + 4));
        }
    }
}

async fn answer(listener: &TcpListener, bytes: &str) -> TcpStream {
    let (mut stream, ..) = accept(listener).await;
    stream.write_all(bytes.as_bytes()).await.unwrap();
    stream
}

async fn assert_closed(mut stream: TcpStream) {
    let read = timeout(SOON, stream.read(&mut [0; 16]))
        .await
        .expect("the connection is still open");
    assert!(matches!(read, Ok(0) | Err(_)), "more was sent: {read:?}");
}

async fn assert_not_contacted(listener: &TcpListener) {
    assert!(
        timeout(QUIET, listener.accept()).await.is_err(),
        "another connection arrived"
    );
}

fn assert_no_secret(error: &TransportError) {
    assert!(
        !error.0.contains(TOKEN) && !error.0.contains("127.0.0.1"),
        "{error:?}"
    );
}

#[tokio::test]
async fn requests_and_answers_pass_through_unchanged() {
    let (listener, url) = listen().await;
    let mut request = request(&url);
    request
        .headers
        .append("anthropic-beta", HeaderValue::from_static("one"));
    request
        .headers
        .append("anthropic-beta", HeaderValue::from_static("two"));
    request
        .headers
        .insert("accept-encoding", HeaderValue::from_static("gzip"));

    let transport = transport();
    let (response, (mut stream, head, body)) = tokio::join!(transport.send(request), async {
        let (mut stream, head, body) = accept(&listener).await;
        let answer =
            "HTTP/1.1 429 Too Many Requests\r\nretry-after: 7\r\nx-many: a\r\nx-many: b\r\n\
                      transfer-encoding: chunked\r\n\r\n5\r\nfirst\r\n";
        stream.write_all(answer.as_bytes()).await.unwrap();
        (stream, head, body)
    });

    let lines: Vec<&str> = head.lines().collect();
    assert_eq!(lines[0], "POST /v1/messages?beta=true HTTP/1.1");
    for line in [
        "x-api-key: fixture-token",
        "anthropic-beta: one",
        "anthropic-beta: two",
    ] {
        assert!(lines.contains(&line), "{line} is missing from {head}");
    }
    let encodings: Vec<_> = lines
        .iter()
        .filter(|line| line.contains("-encoding"))
        .collect();
    assert_eq!(encodings, [&"accept-encoding: identity"]);
    assert_eq!(body, b"{\"a\":1}");

    let mut response = response.unwrap();
    assert_eq!(response.status, 429);
    assert_eq!(response.headers["retry-after"], "7");
    assert_eq!(
        response
            .headers
            .get_all("x-many")
            .iter()
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    // The first piece is here before the server has written the second.
    assert_eq!(response.body.chunk().await.unwrap().unwrap(), b"first");
    stream.write_all(b"6\r\nsecond\r\n0\r\n\r\n").await.unwrap();
    assert_eq!(response.body.chunk().await.unwrap().unwrap(), b"second");
    assert_eq!(response.body.chunk().await.unwrap(), None);
}

#[tokio::test]
async fn a_redirect_is_an_answer_and_is_not_followed() {
    let (listener, url) = listen().await;
    let (elsewhere, target) = listen().await;
    let redirect = format!(
        "HTTP/1.1 307 Temporary Redirect\r\nlocation: {target}\r\ncontent-length: 0\r\n\r\n"
    );
    let transport = transport();
    let (response, _stream) =
        tokio::join!(transport.send(request(&url)), answer(&listener, &redirect));
    let response = response.unwrap();
    assert_eq!(response.status, 307);
    assert_eq!(response.headers["location"], target.as_str());
    assert_not_contacted(&elsewhere).await;
}

#[tokio::test]
async fn an_answer_from_behind_a_redirect_is_refused() {
    let (listener, url) = listen().await;
    let (elsewhere, target) = listen().await;
    let redirect = format!(
        "HTTP/1.1 307 Temporary Redirect\r\nlocation: {target}\r\ncontent-length: 0\r\n\r\n"
    );
    let following = ReqwestTransport::new(reqwest::Client::builder().no_proxy().build().unwrap());
    let (response, ..) = tokio::join!(
        following.send(request(&url)),
        answer(&listener, &redirect),
        answer(&elsewhere, "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nno"),
    );
    let error = response.err().expect("the answer was relayed");
    assert!(error.0.contains("redirect"), "{error:?}");
    assert_no_secret(&error);
}

#[tokio::test]
async fn a_failed_request_is_not_sent_again() {
    let (listener, url) = listen().await;
    let transport = transport();
    let (response, _) = tokio::join!(transport.send(request(&url)), async {
        drop(accept(&listener).await)
    });
    assert_no_secret(&response.err().expect("an answer from nowhere"));
    assert_not_contacted(&listener).await;
}

#[tokio::test]
async fn connecting_is_tried_again_before_anything_was_sent() {
    let (listener, url) = listen().await;
    let address = listener.local_addr().unwrap();
    drop(listener);
    let transport = transport();
    let (response, _) = tokio::join!(transport.send(request(&url)), async {
        sleep(Duration::from_millis(50)).await;
        let listener = TcpListener::bind(address).await.unwrap();
        answer(&listener, "HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n").await
    });
    assert_eq!(response.expect("no second try").status, 200);
}

#[tokio::test]
async fn an_unreachable_provider_and_a_bad_url_are_errors_without_the_url() {
    let (listener, url) = listen().await;
    drop(listener);
    for url in [
        url.as_str(),
        "ftp://fixture-token@127.0.0.1/",
        "fixture-token",
    ] {
        assert_no_secret(
            &transport()
                .send(request(url))
                .await
                .err()
                .expect("an answer from nowhere"),
        );
    }
}

#[tokio::test]
async fn dropping_the_future_cancels_the_request() {
    let (listener, url) = listen().await;
    let transport = transport();
    let mut sending = Box::pin(transport.send(request(&url)));
    let stream = tokio::select! {
        _ = &mut sending => panic!("nothing was answered"),
        (stream, ..) = accept(&listener) => stream,
    };
    drop(sending);
    assert_closed(stream).await;
}

#[tokio::test]
async fn dropping_the_body_cancels_the_request() {
    let (listener, url) = listen().await;
    let transport = transport();
    let open = "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nfirst\r\n";
    let (response, stream) = tokio::join!(transport.send(request(&url)), answer(&listener, open));
    let mut response = response.unwrap();
    assert_eq!(response.body.chunk().await.unwrap().unwrap(), b"first");
    // Abandoning a wait loses nothing and keeps the request.
    assert!(timeout(QUIET, response.body.chunk()).await.is_err());
    drop(response);
    assert_closed(stream).await;
}

#[tokio::test]
async fn a_client_timeout_does_not_cut_a_quiet_body() {
    let (listener, url) = listen().await;
    let client = ReqwestTransport::client_builder()
        .timeout(QUIET)
        .build()
        .unwrap();
    let transport = ReqwestTransport::new(client);
    let open = "HTTP/1.1 200 OK\r\ncontent-length: 4\r\n\r\n";
    let (response, mut stream) =
        tokio::join!(transport.send(request(&url)), answer(&listener, open));
    let mut response = response.unwrap();
    let (chunk, _) = tokio::join!(response.body.chunk(), async {
        sleep(QUIET * 3).await;
        stream.write_all(b"late").await.unwrap();
    });
    assert_eq!(chunk.unwrap().unwrap(), b"late");
}

#[tokio::test]
async fn a_body_that_ends_early_is_an_error() {
    let (listener, url) = listen().await;
    let transport = transport();
    let short = "HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\nshort";
    let (response, _) = tokio::join!(transport.send(request(&url)), async {
        drop(answer(&listener, short).await)
    });
    let mut body = response.unwrap().body;
    assert_eq!(body.chunk().await.unwrap().unwrap(), b"short");
    assert_no_secret(&body.chunk().await.unwrap_err());
}

#[tokio::test]
async fn an_encoded_body_is_refused_but_its_status_and_headers_count() {
    let (listener, url) = listen().await;
    let transport = transport();
    let encoded = "HTTP/1.1 429 Too Many Requests\r\nretry-after: 7\r\ncontent-encoding: gzip\r\n\
                   content-length: 4\r\n\r\ngzip";
    let (response, _stream) =
        tokio::join!(transport.send(request(&url)), answer(&listener, encoded));
    let mut response = response.unwrap();
    assert_eq!(response.status, 429);
    assert_eq!(response.headers["retry-after"], "7");
    assert!(response
        .body
        .chunk()
        .await
        .unwrap_err()
        .0
        .contains("encoding"));
}
