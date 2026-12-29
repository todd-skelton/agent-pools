//! Compaction through the serving boundary: checkpoints opened for each provider, summaries asked
//! of Claude, and native checkpoints described by GPT. Keys and credentials are made up.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use http::{HeaderMap, StatusCode};
use pool_proxy::account_runtime::{
    AccountProfile, AccountRuntime, Credential, Millis, RuntimeConfig,
};
use pool_proxy::compaction::{CallerScope, Checkpoint, HandoffStore, Keyring};
use pool_proxy::service::*;
use pool_proxy::translation::sse_frame;
use pool_proxy::usage::UsageQueue;
use serde_json::{json, Value};

const NOW: Millis = 1_798_416_000_000;
const OPUS: &str = "claude-opus-5-5";
const SOL: &str = "gpt-6-sol";
const NATIVE: &str = "gAAAA-native";

// --- Fakes ---

struct Reply(u16, Vec<u8>);

#[derive(Default)]
struct Script {
    replies: Mutex<VecDeque<Reply>>,
    sent: Mutex<Vec<UpstreamRequest>>,
}

struct FakeTransport(Arc<Script>);
struct FakeBody(Option<Vec<u8>>);

impl Transport for FakeTransport {
    type Body = FakeBody;

    async fn send(
        &self,
        request: UpstreamRequest,
    ) -> Result<UpstreamResponse<FakeBody>, TransportError> {
        self.0.sent.lock().unwrap().push(request);
        let Reply(status, body) = self
            .0
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("an unscripted request");
        let status = StatusCode::from_u16(status).unwrap();
        Ok(UpstreamResponse {
            status,
            headers: HeaderMap::new(),
            body: FakeBody(Some(body)),
        })
    }
}

impl UpstreamBody for FakeBody {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        Ok(self.0.take())
    }
}

struct FakeClock {
    now: AtomicI64,
    /// Sleeps never end.
    stuck: bool,
}

impl Clock for FakeClock {
    fn now(&self) -> Millis {
        self.now.load(SeqCst)
    }

    fn sleep(&self, wait: Millis) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        if self.stuck {
            return Box::pin(std::future::pending());
        }
        self.now.fetch_add(wait, SeqCst);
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
    script: Arc<Script>,
    dir: PathBuf,
}

impl Drop for Pool {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn keyring() -> Value {
    json!({"active": "k", "keys": {"k": "MDEyMzQ1Njc4OTAxMjM0NTY3ODkwMTIzNDU2Nzg5MDE="}})
}

fn pool_with(keys: bool, stuck: bool, accounts: &[(&str, &str)], replies: Vec<Reply>) -> Pool {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let name = format!(
        "pool-proxy-service-compaction-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, SeqCst)
    );
    let dir = std::env::temp_dir().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let key_file = dir.join("keys.json");
    std::fs::write(&key_file, keyring().to_string()).unwrap();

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
    let script = Arc::new(Script {
        replies: Mutex::new(replies.into()),
        sent: Mutex::default(),
    });
    let clock = Arc::new(FakeClock {
        now: AtomicI64::new(NOW),
        stuck,
    });
    // Identity is on, as in the live settings. Most requests here have no base prompt for it.
    let compaction_key_file = keys.then_some(key_file);
    let config = ServiceConfig {
        compaction_key_file,
        inject_runtime_identity: true,
        ..Default::default()
    };
    Pool {
        service: Service::new(FakeTransport(script.clone()), clock, runtime, config),
        script,
        dir,
    }
}

fn pool(accounts: &[(&str, &str)], replies: Vec<Reply>) -> Pool {
    pool_with(true, false, accounts, replies)
}

impl Pool {
    fn ask(&self, request: ClientRequest) -> (u16, HeaderMap, String) {
        run(answer(&self.service, request))
    }

    /// The message of a refusal of the request itself, which reaches and blames nobody.
    fn refusal(&self, request: ClientRequest) -> String {
        let (status, _, body) = self.ask(request);
        let error = serde_json::from_str::<Value>(&body).unwrap()["error"].take();
        assert_eq!(
            (status, &error["type"], &error["code"]),
            (
                400,
                &json!("invalid_request_error"),
                &json!("compaction_failed")
            )
        );
        assert!(self.sent().is_empty() && !self.blocked("a", OPUS) && !self.blocked("a", SOL));
        error["message"].as_str().unwrap().into()
    }

    fn sent(&self) -> Vec<String> {
        let sent = self.script.sent.lock().unwrap();
        sent.iter()
            .map(|request| String::from_utf8(request.body.clone()).unwrap())
            .collect()
    }

    fn blocked(&self, id: &str, model: &str) -> bool {
        self.service
            .runtime()
            .account(id)
            .is_some_and(|account| account.block(model, NOW).is_some())
    }

    /// Run the handoffs that are due, and give their warnings.
    fn write_handoffs(&self) -> Vec<String> {
        let warnings = Mutex::new(Vec::new());
        let writing = self
            .service
            .write_handoffs(|why| warnings.lock().unwrap().push(why.to_string()));
        assert!(poll_once(pin!(writing)).is_pending());
        warnings.into_inner().unwrap()
    }

    fn stored(&self) -> Option<String> {
        HandoffStore::beside(&self.dir.join("keys.json"))
            .get(&ring(), &caller("one"), NATIVE)
            .unwrap()
    }
}

async fn answer(
    service: &Service<FakeTransport>,
    request: ClientRequest,
) -> (u16, HeaderMap, String) {
    let mut response = service.handle(request).await;
    let mut body = Vec::new();
    while let Some(chunk) = response.body.chunk().await {
        body.extend(chunk);
    }
    (
        response.status.as_u16(),
        response.headers,
        String::from_utf8(body).unwrap(),
    )
}

fn ring() -> Keyring {
    Keyring::parse(keyring().to_string().as_bytes()).unwrap()
}

fn caller(key: &str) -> CallerScope {
    CallerScope::new(key, &BTreeMap::new()).unwrap()
}

fn sealed(summary: &str) -> Value {
    let checkpoint = Checkpoint {
        summary: summary.into(),
        model: OPUS.into(),
        truncated: false,
    };
    json!({"type": "compaction", "encrypted_content": checkpoint.seal(&ring(), &caller("one")).unwrap()})
}

fn native() -> Value {
    json!({"type": "compaction", "encrypted_content": NATIVE})
}

fn user(text: &str) -> Value {
    json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]})
}

fn trigger() -> Value {
    json!({"type": "compaction_trigger"})
}

fn request(model: &str, stream: bool, input: Value) -> ClientRequest {
    let tools = json!([{"type": "function", "name": "run", "parameters": {"type": "object"}}]);
    let body = json!({"model": model, "stream": stream, "reasoning": {"effort": "high"}, "tools": tools, "input": input});
    let body = body.to_string().into_bytes();
    ClientRequest {
        protocol: Protocol::Codex,
        headers: HeaderMap::new(),
        body,
        session: None,
        caller: Some(caller("one")),
    }
}

fn sse(events: &[Value]) -> Reply {
    Reply(
        200,
        events
            .iter()
            .map(sse_frame)
            .collect::<String>()
            .into_bytes(),
    )
}

fn refused(status: u16, kind: &str, message: &str) -> Reply {
    Reply(
        status,
        json!({"type": "error", "error": {"type": kind, "message": message}})
            .to_string()
            .into_bytes(),
    )
}

fn claude_says(text: &str, stop: &str) -> Reply {
    sse(&[
        json!({"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": OPUS,
            "content": [], "usage": {"input_tokens": 5, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 2}}),
        json!({"type": "message_stop"}),
    ])
}

fn claude_calls_a_tool() -> Reply {
    sse(&[
        json!({"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": OPUS,
            "content": [], "usage": {"input_tokens": 5, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "t1", "name": "run", "input": {}}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{}"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 2}}),
        json!({"type": "message_stop"}),
    ])
}

fn gpt_says(item: Value) -> Reply {
    sse(&[
        json!({"type": "response.created", "sequence_number": 0, "response": {"id": "resp_1", "model": SOL}}),
        json!({"type": "response.output_item.done", "sequence_number": 1, "output_index": 0, "item": item}),
        json!({"type": "response.completed", "sequence_number": 2, "response": {"id": "resp_1", "model": SOL,
            "status": "completed", "output": [], "usage": {"input_tokens": 4, "output_tokens": 1}}}),
    ])
}

fn gpt_text(text: &str) -> Reply {
    gpt_says(
        json!({"type": "message", "id": "m", "role": "assistant", "content": [{"type": "output_text", "text": text}]}),
    )
}

/// The checkpoint in the answer to a compaction that did not stream.
fn opened(body: &str) -> Checkpoint {
    let response: Value = serde_json::from_str(body).unwrap();
    assert_eq!(response["output"].as_array().unwrap().len(), 1);
    Checkpoint::open(
        response["output"][0]["encrypted_content"].as_str().unwrap(),
        &ring(),
        &caller("one"),
    )
    .unwrap()
}

// --- Checkpoints ---

#[test]
fn a_pool_checkpoint_is_opened_for_either_provider() {
    for (model, reply) in [(OPUS, claude_says("ok", "end_turn")), (SOL, gpt_text("ok"))] {
        let pool = pool(&[("a", model)], vec![reply]);
        let (status, _, _) = pool.ask(request(
            model,
            true,
            json!([sealed("SUMMARY ALPHA"), user("go on")]),
        ));
        let sent = pool.sent().remove(0);
        assert_eq!(status, 200);
        assert!(
            sent.contains("SUMMARY ALPHA")
                && sent.contains("go on")
                && !sent.contains("pool-compact-"),
            "{sent}"
        );
    }
}

#[test]
fn a_checkpoint_that_cannot_be_opened_is_the_requests_fault() {
    let accounts = [("a", OPUS), ("b", OPUS)];
    let ask = || request(OPUS, true, json!([sealed("SUMMARY"), user("go on")]));
    let refusal = |keys, request| pool_with(keys, false, &accounts, vec![]).refusal(request);
    assert!(refusal(
        true,
        ClientRequest {
            caller: Some(caller("two")),
            ..ask()
        }
    )
    .contains("authentication failed"));
    assert!(refusal(
        true,
        ClientRequest {
            caller: None,
            ..ask()
        }
    )
    .contains("authenticated caller"));
    assert!(refusal(false, ask()).contains("decoding is disabled"));
    let newer =
        json!([{"type": "compaction", "encrypted_content": "pool-compact-v9:k:abc"}, user("hi")]);
    assert!(pool(&[("a", SOL)], vec![])
        .refusal(request(SOL, true, newer))
        .contains("version"));

    let gone = pool(&accounts, vec![]);
    std::fs::remove_file(gone.dir.join("keys.json")).unwrap();
    let message = gone.refusal(ask());
    assert!(
        message.contains("keyring is unavailable") && !message.contains("keys.json"),
        "{message}"
    );
}

#[test]
fn gpt_gets_its_own_checkpoint_byte_for_byte() {
    let body = format!(
        r#"{{ "model":"{SOL}", "stream":true,  "instructions":"", "input":[{{"type":"compaction","encrypted_content":"{NATIVE}"}}] }}"#
    );
    // Neither a keyring nor a caller is needed.
    let pool = pool_with(false, false, &[("a", SOL)], vec![gpt_text("ok")]);
    let ask = ClientRequest {
        body: body.clone().into_bytes(),
        caller: None,
        ..request(SOL, true, json!([]))
    };
    assert_eq!(pool.ask(ask).0, 200);
    assert_eq!(pool.sent(), [body]);
}

#[test]
fn claude_goes_on_from_a_native_checkpoint_only_with_its_summary() {
    let ask = || request(OPUS, true, json!([native(), user("go on")]));
    for keys in [true, false] {
        assert!(pool_with(keys, false, &[("a", OPUS)], vec![])
            .refusal(ask())
            .contains("compact the task again"));
    }
    let pool = pool(&[("a", OPUS)], vec![claude_says("ok", "end_turn")]);
    let store = HandoffStore::beside(&pool.dir.join("keys.json"));
    store
        .put(&ring(), &caller("one"), NATIVE, "HANDOFF BETA", SOL, NOW)
        .unwrap();
    assert!(pool
        .refusal(ClientRequest {
            caller: Some(caller("two")),
            ..ask()
        })
        .contains("compact the task again"));
    assert_eq!(pool.ask(ask()).0, 200);
    let sent = pool.sent().remove(0);
    assert!(
        sent.contains("HANDOFF BETA") && !sent.contains(NATIVE),
        "{sent}"
    );
}

// --- Compaction by Claude ---

#[test]
fn runtime_identity_stays_in_the_prompt_of_a_compaction() {
    let pool = pool(&[("a", OPUS)], vec![claude_says("the summary", "end_turn")]);
    let mut ask = request(OPUS, false, json!([user("ALPHA"), trigger()]));
    let mut body: Value = serde_json::from_slice(&ask.body).unwrap();
    body["instructions"] = json!("Base.");
    ask.body = body.to_string().into_bytes();
    let (status, _, body) = pool.ask(ask);
    assert_eq!(
        (status, opened(&body).summary.as_str()),
        (200, "the summary")
    );
    // The same prompt as on the thread's other turns, so that Claude's cache holds it.
    let sent: Value = serde_json::from_str(&pool.sent()[0]).unwrap();
    let identity =
        "routed through the account pool for model `claude-opus-5-5` at reasoning effort `high`";
    assert_eq!(
        sent["system"].to_string().matches(identity).count(),
        1,
        "{sent}"
    );
    assert_eq!(sent.to_string().matches(identity).count(), 1, "{sent}");
}

#[test]
fn claude_compacts_as_the_threads_next_turn() {
    let input = json!([sealed("EARLIER"), user("ALPHA"), trigger()]);
    let pool = pool(
        &[("a", OPUS)],
        vec![
            claude_says("the summary", "end_turn"),
            claude_says("the summary", "end_turn"),
        ],
    );
    let (status, _, body) = pool.ask(request(OPUS, false, input.clone()));
    let expected = Checkpoint {
        summary: "the summary".into(),
        model: OPUS.into(),
        truncated: false,
    };
    assert_eq!((status, opened(&body)), (200, expected.clone()));
    let sent = pool.sent().remove(0);
    for part in ["EARLIER", "ALPHA", "Context compaction", "\"run\""] {
        assert!(sent.contains(part), "{part}: {sent}");
    }
    assert!(
        !sent.contains("compaction_trigger")
            && !sent.contains("pool-compact-")
            && !sent.contains("\"thread\"")
    );

    let (status, headers, body) = pool.ask(request(OPUS, true, input));
    assert_eq!(
        (status, headers["content-type"].to_str().unwrap()),
        (200, "text/event-stream")
    );
    let events: Vec<Value> = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    let kinds: Vec<&str> = events
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "response.created",
            "response.output_item.added",
            "response.output_item.done",
            "response.completed"
        ]
    );
    assert_eq!(opened(&events[3]["response"].to_string()), expected);
    assert!(events[3]["response"]["usage"].is_object());
}

#[test]
fn the_history_is_quoted_when_claude_will_not_go_on_from_it() {
    for first in [
        claude_calls_a_tool(),
        refused(
            400,
            "invalid_request_error",
            "messages: invalid thinking signature",
        ),
    ] {
        let pool = pool(
            &[("a", OPUS)],
            vec![first, claude_says("quoted summary", "end_turn")],
        );
        let (status, _, body) = pool.ask(request(OPUS, false, json!([user("ALPHA"), trigger()])));
        let checkpoint = opened(&body);
        assert_eq!(
            (status, checkpoint.summary.as_str(), checkpoint.truncated),
            (200, "quoted summary", false)
        );
        let quoted = pool.sent().remove(1);
        assert!(
            quoted.contains("Summarize the preceding conversation") && quoted.contains("ALPHA"),
            "{quoted}"
        );
        assert!(
            !quoted.contains("\"tools\"") && !pool.blocked("a", OPUS),
            "{quoted}"
        );
    }
}

#[test]
fn a_history_that_does_not_fit_is_abbreviated_once() {
    let too_long = || {
        refused(
            400,
            "invalid_request_error",
            "prompt is too long: 1200000 tokens",
        )
    };
    let ask = || {
        request(
            OPUS,
            false,
            json!([user(&"long ago ".repeat(2000)), user("ALPHA"), trigger()]),
        )
    };
    let pool = pool(
        &[("a", OPUS), ("b", OPUS)],
        vec![too_long(), claude_says("short", "end_turn")],
    );
    let checkpoint = opened(&pool.ask(ask()).2);
    assert_eq!(
        (checkpoint.summary.as_str(), checkpoint.truncated),
        ("short", true)
    );
    let sent = pool.sent();
    assert!(
        sent[1].len() < sent[0].len()
            && sent[1].contains("omitted to fit")
            && sent[1].contains("ALPHA")
    );

    let pool = self::pool(&[("a", OPUS), ("b", OPUS)], vec![too_long(), too_long()]);
    let (status, _, body) = pool.ask(ask());
    assert!(
        status == 400 && body.contains("prompt is too long"),
        "{body}"
    );
    assert!(pool.sent().len() == 2 && !pool.blocked("a", OPUS));
}

#[test]
fn a_summary_that_is_too_long_is_asked_for_again_once() {
    let ask = || request(OPUS, false, json!([user("ALPHA"), trigger()]));
    let pool = pool(
        &[("a", OPUS)],
        vec![
            claude_says("half", "max_tokens"),
            claude_says("short", "end_turn"),
        ],
    );
    assert_eq!(opened(&pool.ask(ask()).2).summary, "short");
    assert!(
        !pool.sent()[0].contains("Write a shorter summary")
            && pool.sent()[1].contains("Write a shorter summary")
    );

    let accounts = [("a", OPUS), ("b", OPUS)];
    let pool = self::pool(
        &accounts,
        vec![
            claude_says("half", "max_tokens"),
            claude_says("half", "max_tokens"),
        ],
    );
    let (status, _, body) = pool.ask(ask());
    assert!(
        status == 400 && body.contains("exceeded the output limit"),
        "{body}"
    );
    assert_eq!((pool.sent().len(), pool.blocked("a", OPUS)), (2, false));

    // The quoted history gets one more try too.
    let replies = vec![
        claude_calls_a_tool(),
        claude_says("half", "max_tokens"),
        claude_says("short", "end_turn"),
    ];
    let pool = self::pool(&[("a", OPUS)], replies);
    assert_eq!(opened(&pool.ask(ask()).2).summary, "short");
    assert!(
        pool.sent()[2].contains("Summarize the preceding")
            && pool.sent()[2].contains("Write a shorter summary")
    );
}

#[test]
fn a_spent_account_hands_the_compaction_to_the_next() {
    let spent = refused(429, "rate_limit_error", "usage limit reached");
    let pool = pool(
        &[("a", OPUS), ("b", OPUS)],
        vec![spent, claude_says("done", "end_turn")],
    );
    let (status, _, body) = pool.ask(request(OPUS, false, json!([user("ALPHA"), trigger()])));
    assert_eq!(
        (status, opened(&body).summary.as_str(), pool.sent().len()),
        (200, "done", 2)
    );
    assert!(pool.blocked("a", OPUS) && !pool.blocked("b", OPUS));
}

#[test]
fn claude_does_not_compact_without_a_caller_or_keyring() {
    let ask = || request(OPUS, true, json!([user("ALPHA"), trigger()]));
    assert!(pool(&[("a", OPUS)], vec![])
        .refusal(ClientRequest {
            caller: None,
            ..ask()
        })
        .contains("authenticated caller"));
    let pool = pool_with(false, false, &[("a", OPUS)], vec![]);
    let (status, _, body) = pool.ask(ask());
    assert!(
        status == 400 && body.contains("compaction_trigger") && pool.sent().is_empty(),
        "{body}"
    );
}

// --- Native compaction and handoffs ---

#[test]
fn gpt_compacts_natively_and_then_describes_its_checkpoint() {
    let Reply(_, bytes) = gpt_says(native());
    let pool = pool(
        &[("a", SOL), ("c", OPUS)],
        vec![
            gpt_says(native()),
            gpt_text("HANDOFF"),
            claude_says("ok", "end_turn"),
        ],
    );
    // The client leaves with the last event, without reading on to the end.
    let got = run(async {
        let mut response = pool
            .service
            .handle(request(SOL, true, json!([user("ALPHA"), trigger()])))
            .await;
        let mut got = Vec::new();
        while got.len() < bytes.len() {
            got.extend(response.body.chunk().await.unwrap());
        }
        got
    });
    assert_eq!(got, bytes);
    let sent = pool.sent();
    assert!(
        sent.len() == 1 && sent[0].contains("compaction_trigger") && sent[0].contains("\"run\"")
    );
    assert_eq!(pool.stored(), None);

    assert!(pool.write_handoffs().is_empty());
    assert_eq!(pool.stored().as_deref(), Some("HANDOFF"));
    let asked: Value = serde_json::from_str(&pool.sent()[1]).unwrap();
    assert_eq!(
        (&asked["input"][0], &asked["model"], &asked["tools"]),
        (&native(), &json!(SOL), &json!([]))
    );
    assert_eq!(
        (&asked["tool_choice"], &asked["reasoning"], &asked["store"]),
        (&json!("none"), &json!({"effort": "high"}), &json!(false))
    );

    assert_eq!(
        pool.ask(request(OPUS, true, json!([native(), user("go on")])))
            .0,
        200
    );
    assert!(pool.sent()[2].contains("HANDOFF"));
    assert!(pool.write_handoffs().is_empty() && pool.sent().len() == 3);
}

#[test]
fn a_handoff_has_a_usage_record_that_names_the_client_it_is_for() {
    let pool = pool(&[("a", SOL)], vec![gpt_says(native()), gpt_text("HANDOFF")]);
    let queue = Arc::new(UsageQueue::new(3600));
    pool.service.set_usage_queue(queue.clone());
    let mut compact = request(SOL, false, json!([user("ALPHA"), trigger()]));
    compact
        .headers
        .insert("user-agent", http::HeaderValue::from_static("codex-tui/9"));
    assert_eq!(pool.ask(compact).0, 200);
    assert!(pool.write_handoffs().is_empty());
    let records = queue.pop(10, NOW);
    let endpoints: Vec<_> = records
        .iter()
        .map(|record| record["endpoint"].as_str().unwrap())
        .collect();
    assert_eq!(
        endpoints,
        ["POST /v1/responses", "native-compaction-handoff"]
    );
    for record in &records {
        assert_eq!(
            (&record["user_agent"], &record["auth_index"]),
            (&json!("codex-tui/9"), &json!("ix-a"))
        );
        assert_eq!(
            (
                &record["failed"],
                &record["token_breakdown"]["total_tokens"]
            ),
            (&json!(false), &json!(5))
        );
    }
    // The client's name goes into the record only: the request itself is the pool's.
    assert!(!pool.script.sent.lock().unwrap()[1].headers["user-agent"]
        .to_str()
        .unwrap()
        .contains("codex-tui"));
}

#[test]
fn an_ordinary_answer_and_an_unknown_caller_queue_no_handoff() {
    let pool = pool(
        &[("a", SOL)],
        vec![gpt_text("no checkpoint"), gpt_says(native())],
    );
    let ask = || request(SOL, false, json!([user("ALPHA"), trigger()]));
    assert_eq!(pool.ask(ask()).0, 200);
    assert_eq!(
        pool.ask(ClientRequest {
            caller: None,
            ..ask()
        })
        .0,
        200
    );
    assert!(pool.write_handoffs().is_empty() && pool.sent().len() == 2);
}

#[test]
fn claude_waits_for_a_handoff_that_is_being_written() {
    let replies = || {
        vec![
            gpt_says(native()),
            gpt_text("LATE"),
            claude_says("ok", "end_turn"),
        ]
    };
    let compact = || request(SOL, false, json!([user("ALPHA"), trigger()]));
    let go_on = || request(OPUS, true, json!([native(), user("go on")]));
    let accounts = [("a", SOL), ("c", OPUS)];

    let pool = pool_with(true, true, &accounts, replies());
    assert_eq!(pool.ask(compact()).0, 200);
    let mut waiting = Box::pin(answer(&pool.service, go_on()));
    assert!(poll_once(waiting.as_mut()).is_pending());
    assert!(pool.write_handoffs().is_empty());
    let Poll::Ready((status, _, _)) = poll_once(waiting.as_mut()) else {
        panic!("still waiting")
    };
    assert!(status == 200 && pool.sent()[2].contains("LATE"));
    drop(waiting);

    // This clock lets the time run out.
    let pool = pool_with(true, false, &accounts, replies());
    assert_eq!(pool.ask(compact()).0, 200);
    let (status, _, body) = pool.ask(go_on());
    assert!(
        status == 400 && body.contains("still being written") && pool.sent().len() == 1,
        "{body}"
    );
}

#[test]
fn a_handoff_that_fails_is_tried_three_times_and_blames_nobody() {
    let busy = || refused(500, "server_error", "busy secret-a");
    let pool = pool(
        &[("a", SOL)],
        vec![gpt_says(native()), busy(), busy(), busy()],
    );
    assert_eq!(
        pool.ask(request(SOL, false, json!([user("ALPHA"), trigger()])))
            .0,
        200
    );
    let warnings = pool.write_handoffs();
    assert!(
        warnings.len() == 1 && warnings[0].contains("busy") && !warnings[0].contains("secret-a"),
        "{warnings:?}"
    );
    assert_eq!(
        (pool.sent().len(), pool.stored(), pool.blocked("a", SOL)),
        (4, None, false)
    );
}

#[test]
fn a_model_switch_learns_that_the_old_model_is_spent() {
    let spent = || refused(429, "usage_limit_reached", "spent");
    let ask = |reason: &str| {
        let turn = json!({"request_kind": "compaction", "compaction": {"trigger": "auto", "reason": reason,
            "phase": "pre_turn", "implementation": "responses_compaction_v2"}});
        let mut body: Value =
            serde_json::from_slice(&request(SOL, true, json!([user("ALPHA"), trigger()])).body)
                .unwrap();
        body["client_metadata"] = json!({"x-codex-turn-metadata": turn.to_string()});
        ClientRequest {
            body: body.to_string().into_bytes(),
            ..request(SOL, true, json!([]))
        }
    };
    let pool = pool(&[("a", SOL)], vec![spent()]);
    assert_eq!(pool.ask(ask("comp_hash_changed")).0, 429);
    let error = |reason: &str| {
        let (status, _, body) = pool.ask(ask(reason));
        (
            status,
            serde_json::from_str::<Value>(&body).unwrap()["error"].take(),
        )
    };
    let (status, switch) = error("comp_hash_changed");
    assert_eq!(
        (status, &switch["type"], &switch["code"]),
        (429, &json!("usage_limit_reached"), &json!("model_cooldown"))
    );
    assert!(
        switch["resets_in_seconds"].as_i64().unwrap() > 0
            && switch["resets_in_seconds"] == switch["reset_seconds"]
    );
    let (_, limit) = error("context_limit");
    assert_ne!(limit["type"], "usage_limit_reached");
    assert_eq!(pool.sent().len(), 1);
}
