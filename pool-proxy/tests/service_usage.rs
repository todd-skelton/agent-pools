//! The usage records the serving boundary leaves: one for every attempt that reached an account.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicI64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use http::{HeaderMap, HeaderValue, StatusCode};
use pool_proxy::account_runtime::{
    AccountProfile, AccountRuntime, Credential, Millis, RuntimeConfig, SessionIdentity, SessionKind,
};
use pool_proxy::images::ImageEndpoint;
use pool_proxy::service::*;
use pool_proxy::translation::sse_frame;
use pool_proxy::usage::{session_uuid, UsageQueue};
use serde_json::{json, Value};

const NOW: Millis = 1_794_000_000_000;
const OPUS: &str = "claude-opus-5-5";
const SOL: &str = "gpt-6-sol";
/// How long the provider takes to send its headers.
const WAIT: Millis = 250;

// --- Fakes ---

enum Reply {
    Answer(u16, HeaderMap, Vec<Chunk>),
    Unreachable,
    /// Never answers.
    Silent,
}

enum Chunk {
    Bytes(Vec<u8>),
    Broken,
    /// Nothing more comes, and the stream does not end.
    Quiet,
}

struct FakeTransport(Mutex<VecDeque<Reply>>, Arc<FakeClock>);
struct FakeBody(VecDeque<Chunk>);

impl Transport for FakeTransport {
    type Body = FakeBody;

    async fn send(&self, _: UpstreamRequest) -> Result<UpstreamResponse<FakeBody>, TransportError> {
        let reply = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("an unscripted request");
        self.1 .0.fetch_add(WAIT, SeqCst);
        match reply {
            Reply::Silent => std::future::pending().await,
            Reply::Unreachable => Err(TransportError("no route".into())),
            Reply::Answer(status, headers, chunks) => Ok(UpstreamResponse {
                status: StatusCode::from_u16(status).unwrap(),
                headers,
                body: FakeBody(chunks.into()),
            }),
        }
    }
}

impl UpstreamBody for FakeBody {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        match self.0.pop_front() {
            Some(Chunk::Bytes(bytes)) => Ok(Some(bytes)),
            Some(Chunk::Broken) => Err(TransportError("connection reset".into())),
            Some(Chunk::Quiet) => std::future::pending().await,
            None => Ok(None),
        }
    }
}

struct FakeClock(AtomicI64);

impl Clock for FakeClock {
    fn now(&self) -> Millis {
        self.0.load(SeqCst)
    }

    fn sleep(&self, wait: Millis) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.0.fetch_add(wait, SeqCst);
        Box::pin(std::future::ready(()))
    }
}

fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

fn run<F: Future + Send>(future: F) -> F::Output {
    match poll_once(pin!(future)) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("the future is waiting"),
    }
}

struct Pool {
    service: Service<FakeTransport>,
    queue: Arc<UsageQueue>,
    clock: Arc<FakeClock>,
}

fn pool(accounts: &[(&str, &str)], replies: Vec<Reply>) -> Pool {
    let mut runtime = AccountRuntime::new(RuntimeConfig::default());
    for (id, model) in accounts {
        let credential =
            json!({"access_token": format!("secret-{id}"), "refresh_token": "refresh"});
        let profile = AccountProfile {
            id: id.to_string(),
            auth_index: format!("ix-{id}"),
            provider: if *model == OPUS { "claude" } else { "codex" }.into(),
            models: [model.to_string()].into(),
            credential: Credential::from_metadata(credential.as_object().cloned().unwrap()),
            ..Default::default()
        };
        runtime.upsert(profile, NOW - 1000);
    }
    let clock = Arc::new(FakeClock(AtomicI64::new(NOW)));
    let transport = FakeTransport(Mutex::new(replies.into()), clock.clone());
    let service = Service::new(transport, clock.clone(), runtime, ServiceConfig::default());
    let queue = Arc::new(UsageQueue::new(3600));
    service.set_usage_queue(queue.clone());
    Pool {
        service,
        queue,
        clock,
    }
}

impl Pool {
    fn records(&self) -> Vec<Value> {
        self.queue.pop(100, self.clock.now())
    }

    /// The status of the answer, after all of it was read.
    fn ask(&self, request: ClientRequest) -> u16 {
        run(async {
            let mut response = self.service.handle(request).await;
            while response.body.chunk().await.is_some() {}
            response.status.as_u16()
        })
    }

    /// The only record that one request leaves.
    fn record(&self, request: ClientRequest) -> Value {
        self.ask(request);
        self.only()
    }

    fn only(&self) -> Value {
        let mut records = self.records();
        assert_eq!(records.len(), 1, "{records:?}");
        records.remove(0)
    }

    /// Read what there is of an answer, then leave.
    fn leave(&self, request: ClientRequest) {
        let mut asking = Box::pin(async {
            let mut response = self.service.handle(request).await;
            while response.body.chunk().await.is_some() {}
        });
        assert!(poll_once(asking.as_mut()).is_pending());
        assert!(self.records().is_empty());
    }
}

fn request(protocol: Protocol, body: Value) -> ClientRequest {
    let headers = HeaderMap::from_iter([(
        http::header::USER_AGENT,
        HeaderValue::from_static("client/1"),
    )]);
    ClientRequest {
        protocol,
        headers,
        body: body.to_string().into_bytes(),
        session: None,
        caller: None,
    }
}

fn ask_claude(stream: bool) -> ClientRequest {
    let messages = json!([{"role": "user", "content": "hi"}]);
    request(
        Protocol::Claude,
        json!({"model": OPUS, "stream": stream, "max_tokens": 64, "messages": messages}),
    )
}

fn ask_codex(stream: bool) -> ClientRequest {
    request(
        Protocol::Codex,
        json!({"model": SOL, "stream": stream, "input": [], "reasoning": {"effort": "High"}}),
    )
}

fn events(events: &[Value]) -> Vec<Chunk> {
    events
        .iter()
        .map(|event| Chunk::Bytes(sse_frame(event).into_bytes()))
        .collect()
}

fn answer(chunks: Vec<Chunk>) -> Reply {
    Reply::Answer(200, HeaderMap::new(), chunks)
}

fn whole(status: u16, body: Value) -> Reply {
    Reply::Answer(
        status,
        HeaderMap::new(),
        vec![Chunk::Bytes(body.to_string().into_bytes())],
    )
}

fn claude_events() -> Vec<Value> {
    vec![
        json!({"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": OPUS,
            "content": [], "usage": {"input_tokens": 5, "cache_read_input_tokens": 100, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Hello"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"input_tokens": 0, "output_tokens": 20}}),
        json!({"type": "message_stop"}),
    ]
}

fn codex_events(response: Value) -> Vec<Value> {
    let mut last = json!({"id": "resp_1", "model": SOL, "status": "completed", "output": []});
    last.as_object_mut()
        .unwrap()
        .extend(response.as_object().cloned().unwrap());
    vec![
        json!({"type": "response.created", "sequence_number": 0, "response": {"id": "resp_1", "model": SOL}}),
        json!({"type": "response.output_text.delta", "sequence_number": 1, "output_index": 0, "content_index": 0, "delta": "Hello"}),
        json!({"type": "response.completed", "sequence_number": 2, "response": last}),
    ]
}

fn used() -> Value {
    json!({"usage": {"input_tokens": 40, "input_tokens_details": {"cached_tokens": 30}, "output_tokens": 7, "total_tokens": 47}})
}

/// Uncached input, input from the cache, and output.
fn tokens(record: &Value) -> [i64; 3] {
    let breakdown = &record["token_breakdown"];
    [
        &breakdown["input"]["uncached_tokens"],
        &breakdown["input"]["cache_read_tokens"],
        &breakdown["output"]["total_tokens"],
    ]
    .map(|count| count.as_i64().unwrap())
}

fn outcome(record: &Value) -> (bool, i64) {
    (
        record["failed"].as_bool().unwrap(),
        record["fail"]["status_code"].as_i64().unwrap(),
    )
}

// --- Answers ---

#[test]
fn a_codex_stream_leaves_a_record_of_the_whole_attempt() {
    let mut response = used();
    response["service_tier"] = json!("priority");
    let pool = pool(&[("a", SOL)], vec![answer(events(&codex_events(response)))]);
    let session = SessionIdentity {
        id: "codex:one".into(),
        parent: Some("codex:two".into()),
        kind: SessionKind::Subagent,
    };
    let mut asked = request(
        Protocol::Codex,
        json!({"model": SOL, "stream": true, "service_tier": "fast", "reasoning": {"effort": "low"}, "input": [
            {"type": "configuration_update", "reasoning": {"effort": "XHigh"}},
            {"type": "configuration_update", "reasoning": {"effort": " "}},
        ]}),
    );
    asked.session = Some(session);
    let record = pool.record(asked);
    assert_eq!(
        (outcome(&record), tokens(&record)),
        ((false, 200), [10, 30, 7])
    );
    for (key, expected) in [
        ("provider", "codex"),
        ("auth_index", "ix-a"),
        ("model", SOL),
        ("endpoint", "POST /v1/responses"),
        ("user_agent", "client/1"),
        ("reasoning_effort", "xhigh"),
        ("service_tier", "fast"),
        ("response_service_tier", "priority"),
    ] {
        assert_eq!(record[key], expected, "{key}");
    }
    assert_eq!(record["latency_ms"], WAIT);
    assert_eq!(record["session_id"], json!(session_uuid("codex:one")));
    assert_eq!(
        record["parent_session_id"],
        json!(session_uuid("codex:two"))
    );
    let id = record["request_id"].as_str().unwrap();
    assert!(
        id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "{id}"
    );
}

#[test]
fn claude_counts_are_put_together_from_the_whole_stream() {
    let pool = pool(&[("a", OPUS)], vec![answer(events(&claude_events()))]);
    let record = pool.record(ask_claude(true));
    assert_eq!(
        (outcome(&record), tokens(&record)),
        ((false, 200), [5, 100, 20])
    );
    assert_eq!(
        (&record["endpoint"], &record["service_tier"]),
        (&json!("POST /v1/messages"), &json!("auto"))
    );
    assert!(
        record.get("reasoning_effort").is_none() && record.get("response_service_tier").is_none()
    );
}

#[test]
fn whole_and_translated_answers_are_recorded_too() {
    let message = json!({"id": "msg_1", "type": "message", "content": [], "usage": {"input_tokens": 3, "output_tokens": 4}});
    let direct = pool(&[("a", OPUS)], vec![whole(200, message)]);
    assert_eq!(tokens(&direct.record(ask_claude(false))), [3, 0, 4]);

    let collected = pool(&[("a", SOL)], vec![answer(events(&codex_events(used())))]);
    let record = collected.record(ask_codex(false));
    assert_eq!(
        (tokens(&record), &record["reasoning_effort"]),
        ([10, 30, 7], &json!("high"))
    );

    // The endpoint is the client's, the provider and its way of counting the account's.
    let translated = pool(&[("a", OPUS)], vec![answer(events(&claude_events()))]);
    let input = json!([{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]);
    let record = translated.record(request(
        Protocol::Codex,
        json!({"model": OPUS, "stream": true, "input": input}),
    ));
    assert_eq!(
        (tokens(&record), &record["provider"]),
        ([5, 100, 20], &json!("claude"))
    );
    assert_eq!(record["endpoint"], "POST /v1/responses");
}

#[test]
fn an_answer_without_usage_still_counts_as_a_request() {
    let pool = pool(
        &[("a", SOL)],
        vec![answer(events(&codex_events(json!({}))))],
    );
    let record = pool.record(ask_codex(true));
    assert_eq!(
        (outcome(&record), tokens(&record)),
        ((false, 200), [0, 0, 0])
    );
}

#[test]
fn pictures_drawn_by_a_tool_have_a_record_of_their_own() {
    let mut response = used();
    response["tool_usage"] =
        json!({"image_gen": {"input_tokens": 2, "output_tokens": 9, "total_tokens": 11}});
    let ask = |tool: Value| {
        request(
            Protocol::Codex,
            json!({"model": SOL, "stream": true, "input": [], "tools": [tool]}),
        )
    };
    for (tool, model) in [
        (
            json!({"type": "image_generation", "model": "gpt-image-2.5"}),
            "gpt-image-2.5",
        ),
        (json!({"type": "image_generation"}), "gpt-image-2"),
    ] {
        let pool = pool(
            &[("a", SOL)],
            vec![answer(events(&codex_events(response.clone())))],
        );
        pool.ask(ask(tool));
        let records = pool.records();
        assert_eq!(
            records
                .iter()
                .map(|r| r["model"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [SOL, model]
        );
        assert_eq!(
            records.iter().map(tokens).collect::<Vec<_>>(),
            [[10, 30, 7], [2, 0, 9]]
        );
        assert_eq!(records[0]["request_id"], records[1]["request_id"]);
    }
    response["tool_usage"]["image_gen"] =
        json!({"input_tokens": 0, "output_tokens": 0, "total_tokens": 0});
    let pool = pool(&[("a", SOL)], vec![answer(events(&codex_events(response)))]);
    pool.record(ask(json!({"type": "image_generation"})));
}

#[test]
fn an_image_request_is_recorded_under_its_own_endpoint() {
    let drawn = json!({"data": [{"b64_json": "AAAA"}], "usage": {"input_tokens": 2, "output_tokens": 9, "total_tokens": 11}});
    let pool = pool(&[("a", SOL)], vec![whole(200, drawn)]);
    let mut asked = request(
        Protocol::Codex,
        json!({"model": "gpt-image-2", "prompt": "a cat"}),
    );
    asked
        .headers
        .insert("content-type", HeaderValue::from_static("application/json"));
    let response = run(pool.service.images(ImageEndpoint::Generations, asked));
    assert_eq!(response.status, StatusCode::OK);
    let record = pool.only();
    assert_eq!(
        (&record["endpoint"], &record["model"]),
        (&json!("POST /v1/images/generations"), &json!("gpt-image-2"))
    );
    assert_eq!(tokens(&record), [2, 0, 9]);
}

// --- Failures ---

#[test]
fn every_account_a_request_tried_has_a_record() {
    let limited = HeaderMap::from_iter([
        (
            "anthropic-ratelimit-unified-status".parse().unwrap(),
            HeaderValue::from_static("rejected"),
        ),
        (
            "request-id".parse().unwrap(),
            HeaderValue::from_static("req_1"),
        ),
    ]);
    let refusal =
        json!({"type": "error", "error": {"type": "rate_limit_error", "message": "limit"}})
            .to_string();
    let replies = vec![
        Reply::Answer(429, limited, vec![Chunk::Bytes(refusal.into_bytes())]),
        Reply::Unreachable,
        answer(events(&claude_events())),
    ];
    let pool = pool(&[("a", OPUS), ("b", OPUS), ("c", OPUS)], replies);
    assert_eq!(pool.ask(ask_claude(true)), 200);
    let records = pool.records();
    assert_eq!(
        records.iter().map(outcome).collect::<Vec<_>>(),
        [(true, 429), (true, 500), (false, 200)]
    );
    let mut accounts: Vec<_> = records
        .iter()
        .map(|r| r["auth_index"].as_str().unwrap())
        .collect();
    accounts.sort();
    assert_eq!(accounts, ["ix-a", "ix-b", "ix-c"]);
    assert_eq!(
        records[0]["response_headers"],
        json!({"anthropic-ratelimit-unified-status": ["rejected"]})
    );
    assert!(records
        .iter()
        .all(|r| r["request_id"] == records[0]["request_id"]));
    // Each has its own start, not the request's.
    assert!(records.iter().all(|r| r["latency_ms"] == WAIT));
}

#[test]
fn a_broken_answer_is_a_failure_with_what_claude_had_counted() {
    let mut chunks = events(&claude_events()[..3]);
    chunks.push(Chunk::Broken);
    let record = pool(&[("a", OPUS)], vec![answer(chunks)]).record(ask_claude(true));
    assert_eq!(
        (outcome(&record), tokens(&record)),
        ((true, 500), [5, 100, 1])
    );

    let mut chunks = events(&codex_events(used())[..2]);
    chunks.push(Chunk::Broken);
    let record = pool(&[("a", SOL)], vec![answer(chunks)]).record(ask_codex(true));
    assert_eq!(
        (outcome(&record), tokens(&record)),
        ((true, 500), [0, 0, 0])
    );

    // An error inside a stream that began with a 200 has the status it stands for.
    let mut broken = claude_events()[..3].to_vec();
    broken.push(
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
    );
    let record = pool(&[("a", OPUS)], vec![answer(events(&broken))]).record(ask_claude(true));
    assert_eq!(outcome(&record), (true, 529));
}

#[test]
fn a_client_that_leaves_is_recorded_unless_gpt_was_answering() {
    let quiet = |first: &[Value]| {
        let mut chunks = events(first);
        chunks.push(Chunk::Quiet);
        answer(chunks)
    };
    let claude = pool(&[("a", OPUS)], vec![quiet(&claude_events()[..3])]);
    claude.leave(ask_claude(true));
    let record = claude.only();
    assert_eq!(
        (outcome(&record), tokens(&record)),
        ((true, 499), [5, 100, 1])
    );

    let codex = pool(&[("a", SOL)], vec![quiet(&codex_events(used())[..2])]);
    codex.leave(ask_codex(true));
    assert!(codex.records().is_empty());

    let waiting = pool(&[("a", SOL)], vec![Reply::Silent]);
    waiting.leave(ask_codex(true));
    assert_eq!(outcome(&waiting.only()), (true, 499));
}

#[test]
fn the_record_is_there_before_the_client_sees_the_end() {
    let pool = pool(&[("a", SOL)], vec![answer(events(&codex_events(used())))]);
    run(async {
        let mut response = pool.service.handle(ask_codex(true)).await;
        while let Some(chunk) = response.body.chunk().await {
            let last = String::from_utf8(chunk)
                .unwrap()
                .contains("response.completed");
            assert_eq!(pool.records().len(), usize::from(last));
        }
    });
}

#[test]
fn what_reaches_no_account_and_token_counts_leave_none() {
    let pool = pool(
        &[("a", OPUS)],
        vec![whole(200, json!({"input_tokens": 12}))],
    );
    let mut thread = json!({"model": OPUS, "max_tokens": 64, "messages": []});
    thread["thread"] = json!({"type": "continue", "previous_message_id": "msg_unknown"});
    assert_eq!(pool.ask(request(Protocol::Claude, thread)), 404);
    assert_eq!(
        pool.ask(request(
            Protocol::Claude,
            json!({"model": "claude-unknown", "messages": []})
        )),
        503
    );
    assert_eq!(
        run(pool.service.count_tokens(ask_claude(false))).status,
        StatusCode::OK
    );
    assert!(pool.records().is_empty());
}

// --- Effort ---

#[test]
fn claudes_effort_comes_from_its_thinking_settings() {
    for (settings, expected) in [
        (json!({"thinking": {"type": "disabled"}}), Some("none")),
        (
            json!({"thinking": {"type": "adaptive"}, "output_config": {"effort": "Max"}}),
            Some("max"),
        ),
        (json!({"thinking": {"type": "adaptive"}}), None),
        (
            json!({"thinking": {"type": "enabled", "budget_tokens": 1024}}),
            Some("low"),
        ),
        (
            json!({"thinking": {"type": "enabled", "budget_tokens": 1025}}),
            Some("medium"),
        ),
        (
            json!({"thinking": {"type": "enabled", "budget_tokens": 32000}}),
            Some("xhigh"),
        ),
        (json!({"thinking": {"type": "enabled"}}), Some("auto")),
        (json!({}), None),
    ] {
        let mut body = json!({"model": OPUS, "stream": true, "max_tokens": 64, "messages": []});
        body.as_object_mut()
            .unwrap()
            .extend(settings.as_object().cloned().unwrap());
        let record = pool(&[("a", OPUS)], vec![answer(events(&claude_events()))])
            .record(request(Protocol::Claude, body));
        assert_eq!(
            record.get("reasoning_effort").and_then(Value::as_str),
            expected,
            "{settings}"
        );
    }
}
