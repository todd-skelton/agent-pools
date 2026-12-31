//! What Codex gets after a model declines, through the serving boundary. All names are made up.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use http::{HeaderMap, HeaderValue, StatusCode};
use pool_proxy::account_runtime::{
    AccountProfile, AccountRuntime, Credential, Millis, RuntimeConfig, SessionIdentity, SessionKind,
};
use pool_proxy::compaction::CallerScope;
use pool_proxy::service::*;
use pool_proxy::translation::sse_frame;
use pool_proxy::usage::UsageQueue;
use serde_json::{json, Value};

const NOW: Millis = 1_798_416_000_000;
const HOUR: Millis = 3_600_000;
const OPUS: &str = "claude-opus-5-6";
const ASTRA: &str = "gpt-6.3-astra";
const KEY: &str = "fixture-key";

struct Script {
    replies: Mutex<VecDeque<Vec<Value>>>,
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
        let events = self.0.replies.lock().unwrap().pop_front();
        let events = events.expect("an unscripted request");
        let body: String = events.iter().map(sse_frame).collect();
        Ok(UpstreamResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: FakeBody(Some(body.into_bytes())),
        })
    }
}

impl UpstreamBody for FakeBody {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        Ok(self.0.take())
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

fn run<F: Future + Send>(future: F) -> F::Output {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("the future is waiting"),
    }
}

struct Pool {
    service: Service<FakeTransport>,
    script: Arc<Script>,
    clock: Arc<FakeClock>,
    usage: Arc<UsageQueue>,
    dir: PathBuf,
}

impl Drop for Pool {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn scope(key: &str) -> CallerScope {
    CallerScope::new(key, &BTreeMap::new()).unwrap()
}

fn pool(replies: Vec<Vec<Value>>) -> Pool {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let (process, next) = (std::process::id(), NEXT.fetch_add(1, SeqCst));
    let dir = std::env::temp_dir().join(format!("pool-proxy-refusal-{process}-{next}"));
    std::fs::create_dir_all(&dir).unwrap();
    let model_registry = dir.join("registry.json");
    let model = |family: &str, provider: &str| {
        json!({"family": family, "provider": provider, "role": "current",
        "admittedEfforts": ["medium", "high"], "usableAccountsByEffort": {"medium": ["a"], "high": ["a"]}})
    };
    let registry = json!({
        "families": {"opus": {"current": OPUS}, "astra": {"current": ASTRA}},
        "models": {OPUS: model("opus", "claude"), ASTRA: model("astra", "codex")},
    });
    std::fs::write(&model_registry, registry.to_string()).unwrap();
    let mut runtime = AccountRuntime::new(RuntimeConfig::default());
    for (id, provider, model) in [("a", "claude", OPUS), ("c", "codex", ASTRA)] {
        let credential = json!({"access_token": format!("secret-{id}"), "refresh_token": "r"});
        let profile = AccountProfile {
            id: id.into(),
            auth_index: format!("ix-{id}"),
            provider: provider.into(),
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
    let clock = Arc::new(FakeClock(AtomicI64::new(NOW)));
    let config = ServiceConfig {
        quota_fallback: Some(QuotaFallback {
            model_registry,
            callers: [scope(KEY).own().to_string()].into(),
        }),
        ..Default::default()
    };
    let service = Service::new(
        FakeTransport(script.clone()),
        clock.clone(),
        runtime,
        config,
    );
    let usage = Arc::new(UsageQueue::new(3600));
    service.set_usage_queue(usage.clone());
    Pool {
        service,
        script,
        clock,
        usage,
        dir,
    }
}

impl Pool {
    fn send(&self, request: ClientRequest) -> (HeaderMap, String) {
        run(async {
            let mut response = self.service.handle(request).await;
            let mut body = Vec::new();
            while let Some(chunk) = response.body.chunk().await {
                body.extend(chunk);
            }
            (response.headers, String::from_utf8(body).unwrap())
        })
    }

    /// The events a Codex session gets.
    fn ask(&self, model: &str) -> Vec<Value> {
        events(&self.send(request(model)).1)
    }

    fn sent(&self) -> Vec<Value> {
        let sent = self.script.sent.lock().unwrap();
        let body = |r: &UpstreamRequest| serde_json::from_slice(&r.body).unwrap();
        sent.iter().map(body).collect()
    }

    fn models(&self) -> Vec<String> {
        let sent = self.sent();
        let models = sent.iter().map(|body| body["model"].as_str().unwrap());
        models.map(String::from).collect()
    }
}

fn events(body: &str) -> Vec<Value> {
    let data = body.lines().filter_map(|line| line.strip_prefix("data: "));
    data.map(|data| serde_json::from_str(data).unwrap())
        .collect()
}

fn request(model: &str) -> ClientRequest {
    let mut headers = HeaderMap::new();
    headers.insert("user-agent", HeaderValue::from_static("codex_cli_rs/1"));
    let body = json!({"model": model, "stream": true, "reasoning": {"effort": "high"}, "instructions": "base",
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]});
    ClientRequest {
        protocol: Protocol::Codex,
        headers,
        body: body.to_string().into_bytes(),
        session: Some(SessionIdentity {
            id: "codex:0199a213-81c0-7800-8aa1-bbab2a035a53".into(),
            parent: None,
            kind: SessionKind::Main,
        }),
        caller: Some(scope(KEY)),
    }
}

fn claude(blocks: &[Value], stop: Value) -> Vec<Value> {
    let start = json!({"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant",
        "model": OPUS, "content": [], "usage": {"input_tokens": 5, "output_tokens": 1}}});
    let mut out = vec![start];
    out.extend(blocks.iter().cloned());
    out.push(json!({"type": "message_delta", "delta": stop, "usage": {"output_tokens": 2}}));
    out.push(json!({"type": "message_stop"}));
    out
}

fn text(index: u64, text: &str) -> Vec<Value> {
    vec![
        json!({"type": "content_block_start", "index": index, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_stop", "index": index}),
    ]
}

fn refusal(category: Value) -> Value {
    json!({"stop_reason": "refusal", "stop_details": {"type": "refusal", "category": category}})
}

fn answers() -> Vec<Value> {
    claude(&text(0, "ok"), json!({"stop_reason": "end_turn"}))
}

fn gpt(last: Value) -> Vec<Value> {
    vec![
        json!({"type": "response.created", "sequence_number": 0, "response": {"id": "resp_1", "model": ASTRA}}),
        last,
    ]
}

fn gpt_answers() -> Vec<Value> {
    gpt(
        json!({"type": "response.completed", "sequence_number": 1, "response": {"id": "resp_1", "model": ASTRA,
        "status": "completed", "output": [], "usage": {"input_tokens": 4, "output_tokens": 1}}}),
    )
}

fn gpt_declines(code: &str) -> Vec<Value> {
    gpt(
        json!({"type": "response.failed", "sequence_number": 1, "response": {"id": "resp_1", "status": "failed",
        "error": {"code": code, "message": "flagged"}}}),
    )
}

fn notes(events: &[Value]) -> Vec<String> {
    let done = events
        .iter()
        .filter(|event| event["type"] == "response.output_item.done");
    let texts = done.filter_map(|event| event["item"]["content"][0]["text"].as_str());
    texts
        .filter(|text| text.starts_with("[Agent Pools]"))
        .map(String::from)
        .collect()
}

fn last(events: &[Value]) -> &Value {
    events.last().unwrap()
}

#[test]
fn claude_is_asked_to_fall_back_by_itself_and_the_user_is_told() {
    let mut blocks = text(0, "first ");
    blocks.push(json!({"type": "content_block_start", "index": 1, "content_block": {"type": "fallback",
        "from": {"model": OPUS}, "to": {"model": "claude-opus-4-8"}, "trigger": {"type": "refusal", "category": "cyber"}}}));
    blocks.push(json!({"type": "content_block_stop", "index": 1}));
    blocks.extend(text(2, "second"));
    let pool = pool(vec![claude(&blocks, json!({"stop_reason": "end_turn"}))]);
    let events = pool.ask(OPUS);
    assert_eq!(pool.sent()[0]["fallbacks"], "default");
    let betas = pool.script.sent.lock().unwrap()[0].headers["anthropic-beta"].clone();
    assert!(betas
        .to_str()
        .unwrap()
        .contains("server-side-fallback-2026-07-01"));
    assert_eq!(
        notes(&events),
        ["[Agent Pools] claude-opus-5-6 declined this (cyber). claude-opus-4-8 goes on."]
    );
    assert_eq!(last(&events)["type"], "response.completed");
    assert!(last(&events)["response"].get("end_turn").is_none());
    let record = &pool.usage.pop(9, NOW)[0];
    assert_eq!(
        (&record["refusal"], &record["served_by"], &record["failed"]),
        (&json!("cyber"), &json!("claude-opus-4-8"), &json!(false))
    );
}

#[test]
fn what_claude_still_declines_goes_on_with_gpt_in_the_same_turn() {
    let cut_call = [
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "t1", "name": "run", "input": {}}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"cm"}}),
        json!({"type": "content_block_stop", "index": 0}),
    ];
    for blocks in [&[][..], &text(0, "part")[..], &cut_call[..2]] {
        let pool = pool(vec![
            claude(blocks, refusal(json!("cryptanalysis"))),
            gpt_answers(),
            gpt_answers(),
            answers(),
        ]);
        let events = pool.ask(OPUS);
        let end = last(&events);
        assert_eq!(end["type"], "response.completed");
        assert_eq!(end["response"]["end_turn"], false);
        assert_eq!(
            notes(&events),
            ["[Agent Pools] Claude declined this (cryptanalysis). GPT goes on."]
        );
        let calls = events
            .iter()
            .filter(|e| e["type"] == "response.output_item.done");
        assert_eq!(
            calls
                .filter(|e| e["item"]["type"] == "function_call")
                .count(),
            0
        );
        // Codex asks again, and the session stays there for six hours.
        let (headers, _) = pool.send(request(OPUS));
        assert_eq!(headers["x-agent-pools-effective-model"], ASTRA);
        pool.clock.0.fetch_add(5 * HOUR, SeqCst);
        pool.ask(OPUS);
        pool.clock.0.fetch_add(2 * HOUR, SeqCst);
        assert_eq!(last(&pool.ask(OPUS))["type"], "response.completed");
        assert_eq!(pool.models(), [OPUS, ASTRA, ASTRA, OPUS]);
    }
}

#[test]
fn a_refusal_that_another_model_should_not_answer_stops_the_turn() {
    for category in ["reasoning_extraction", "general_harms", "something_new"] {
        let pool = pool(vec![claude(&[], refusal(json!(category))), answers()]);
        let events = pool.ask(OPUS);
        assert_eq!(last(&events)["type"], "response.failed");
        let error = &last(&events)["response"]["error"];
        assert_eq!(error["code"], "invalid_prompt");
        assert!(error["message"].as_str().unwrap().contains(category));
        pool.ask(OPUS);
        assert_eq!(pool.models(), [OPUS, OPUS]);
    }
    let pool = pool(vec![gpt_declines("misalignment_policy_violation")]);
    let (_, body) = pool.send(request(ASTRA));
    assert!(body.contains("misalignment_policy_violation"), "{body}");
    assert_eq!(pool.models(), [ASTRA]);
}

#[test]
fn gpt_that_declines_is_not_asked_again() {
    let pool = pool(vec![gpt_declines("cyber_policy"), answers(), answers()]);
    let events = pool.ask(ASTRA);
    assert_eq!(
        notes(&events),
        ["[Agent Pools] GPT declined this (cyber_policy). Claude goes on."]
    );
    assert_eq!(last(&events)["type"], "response.completed");
    assert_eq!(notes(&pool.ask(ASTRA)), [""; 0]);
    assert_eq!(pool.models(), [ASTRA, OPUS, OPUS]);
    assert_eq!(pool.usage.pop(1, NOW)[0]["refusal"], "cyber_policy");
}

#[test]
fn gpt_that_declines_half_way_hands_over_in_the_same_turn() {
    let mut reply = gpt_declines("cyber_policy");
    reply.insert(1, json!({"type": "response.output_text.delta", "sequence_number": 1, "item_id": "m", "output_index": 0, "content_index": 0, "delta": "a"}));
    let pool = pool(vec![reply, answers()]);
    let events = pool.ask(ASTRA);
    assert_eq!(last(&events)["type"], "response.completed");
    assert_eq!(last(&events)["response"]["end_turn"], false);
    assert_eq!(notes(&events).len(), 1);
    pool.ask(ASTRA);
    assert_eq!(pool.models(), [ASTRA, OPUS]);
}

#[test]
fn a_second_refusal_is_final() {
    let first = pool(vec![
        claude(&[], refusal(Value::Null)),
        gpt_declines("cyber_policy"),
    ]);
    assert_eq!(last(&first.ask(OPUS))["response"]["end_turn"], false);
    assert!(first.send(request(OPUS)).1.contains("cyber_policy"));
    assert_eq!(first.models(), [OPUS, ASTRA]);

    let second = pool(vec![
        gpt_declines("cyber_policy"),
        claude(&[], refusal(json!("cyber"))),
    ]);
    assert_eq!(last(&second.ask(ASTRA))["type"], "response.failed");
    assert_eq!(second.models(), [ASTRA, OPUS]);
}

#[test]
fn only_a_known_codex_session_moves() {
    let without = |change: fn(&mut ClientRequest)| {
        let pool = pool(vec![claude(&[], refusal(json!("cyber")))]);
        let mut request = request(OPUS);
        change(&mut request);
        let (_, body) = pool.send(request);
        assert_eq!(last(&events(&body))["type"], "response.failed");
    };
    without(|request| request.session = None);
    without(|request| request.caller = Some(scope("another-key")));
    without(|request| request.headers.clear());
}

#[test]
fn a_note_goes_back_to_claude_without_the_thinking_before_it() {
    let pool = pool(vec![answers()]);
    let mut asked = request(OPUS);
    let mut body: Value = serde_json::from_slice(&asked.body).unwrap();
    let say = |text: &str| json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]});
    let input = body["input"].as_array_mut().unwrap();
    input.push(say("part"));
    input.push(say(
        "[Agent Pools] Claude declined this (cyber). GPT goes on.",
    ));
    input.push(say("rest"));
    input.push(json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "more"}]}));
    asked.body = body.to_string().into_bytes();
    pool.send(asked);
    let sent = pool.sent()[0]["messages"].to_string();
    assert!(!sent.contains("Agent Pools"), "{sent}");
    assert!(sent.contains("part") && sent.contains("rest"));
}
