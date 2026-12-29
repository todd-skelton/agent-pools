//! Quota fallback through the serving boundary. The history cases are the Go proxy's
//! (`quota_fallback_test.go`, `quota_claude_handoff_test.go`); all names and keys are made up.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use base64::Engine;
use http::{HeaderMap, HeaderValue, StatusCode};
use pool_proxy::account_runtime::{
    AccountProfile, AccountRuntime, Credential, Failure, HoldConfig, Millis, RouteQuery,
    RuntimeConfig, RuntimeError,
};
use pool_proxy::compaction::CallerScope;
use pool_proxy::service::*;
use pool_proxy::translation::sse_frame;
use serde_json::{json, Value};

const NOW: Millis = 1_798_416_000_000;
const MINUTE: Millis = 60_000;
const HOUR: Millis = 60 * MINUTE;
const OPUS: &str = "claude-opus-5-6";
const OLD_OPUS: &str = "claude-opus-5-5";
const SONNET: &str = "claude-sonnet-5-6";
const SOL: &str = "gpt-6.2-sol";
const CLAUDE_MODELS: [&str; 3] = [OPUS, OLD_OPUS, SONNET];
const KEY: &str = "fixture-key";

// --- Fakes ---

struct Reply(u16, HeaderMap, Vec<u8>);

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
        let reply = self.0.replies.lock().unwrap().pop_front();
        let Reply(status, headers, body) = reply.expect("an unscripted request");
        Ok(UpstreamResponse {
            status: StatusCode::from_u16(status).unwrap(),
            headers,
            body: FakeBody(Some(body)),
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
    dir: PathBuf,
}

impl Drop for Pool {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn registry() -> Value {
    let accounts =
        json!({"low": ["a"], "medium": ["a"], "high": ["a"], "xhigh": ["a"], "max": ["a"]});
    let model = |family: &str, provider: &str, role: &str, efforts: &[&str]| json!({"family": family, "provider": provider, "role": role, "admittedEfforts": efforts, "usableAccountsByEffort": accounts});
    json!({
        "families": {
            "opus": {"provider": "claude", "current": OPUS},
            "sonnet": {"provider": "claude", "current": SONNET},
            "sol": {"provider": "codex", "current": SOL},
        },
        "models": {
            OPUS: model("opus", "claude", "current", &["low", "medium", "high", "xhigh", "max"]),
            OLD_OPUS: model("opus", "claude", "historical", &["high"]),
            SONNET: model("sonnet", "claude", "current", &["medium", "high"]),
            SOL: model("sol", "codex", "current", &["xhigh", "medium", "high"]),
        },
    })
}

fn scope(key: &str) -> CallerScope {
    CallerScope::new(key, &BTreeMap::new()).unwrap()
}

/// Two Claude accounts and one Codex account.
fn pool(replies: Vec<Reply>) -> Pool {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let (process, next) = (std::process::id(), NEXT.fetch_add(1, SeqCst));
    let dir = std::env::temp_dir().join(format!("pool-proxy-fallback-{process}-{next}"));
    std::fs::create_dir_all(&dir).unwrap();
    let model_registry = dir.join("registry.json");
    std::fs::write(&model_registry, registry().to_string()).unwrap();

    let mut runtime = AccountRuntime::new(RuntimeConfig {
        hold: HoldConfig {
            enabled: true,
            max_wait: 10 * MINUTE,
            ..Default::default()
        },
        ..Default::default()
    });
    for (id, provider) in [("a", "claude"), ("b", "claude"), ("c", "codex")] {
        let models: &[&str] = if provider == "claude" {
            &CLAUDE_MODELS
        } else {
            &[SOL]
        };
        let credential = json!({"access_token": format!("secret-{id}"), "refresh_token": "r"});
        let profile = AccountProfile {
            id: id.into(),
            auth_index: format!("ix-{id}"),
            provider: provider.into(),
            models: models.iter().map(|model| model.to_string()).collect(),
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
        inject_runtime_identity: true,
        routing_log_path: Some(dir.join("main.log")),
        quota_fallback: Some(QuotaFallback {
            model_registry,
            callers: [scope(KEY).own().to_string()].into(),
        }),
        ..Default::default()
    };
    Pool {
        service: Service::new(
            FakeTransport(script.clone()),
            clock.clone(),
            runtime,
            config,
        ),
        script,
        clock,
        dir,
    }
}

/// The accounts have refused all their models, and are back after `wait`.
fn spend(pool: &Pool, ids: &[&str], wait: Millis) {
    let failure = Failure {
        error: RuntimeError::http(429, "limit"),
        retry_after: Some(wait),
        credential_scope: true,
    };
    for id in ids {
        let codex = *id == "c";
        let query = RouteQuery {
            providers: vec![if codex { "codex" } else { "claude" }.into()],
            model: if codex { SOL } else { OPUS }.into(),
            ..Default::default()
        };
        let mut runtime = pool.service.runtime();
        runtime
            .record_result(id, &query, Err(&failure), pool.clock.now())
            .unwrap();
    }
}

fn claude_spent(replies: Vec<Reply>) -> Pool {
    let pool = pool(replies);
    spend(&pool, &["a", "b"], HOUR);
    pool
}

impl Pool {
    fn ask(&self, request: ClientRequest) -> (u16, HeaderMap, String) {
        run(async {
            let mut response = self.service.handle(request).await;
            let mut body = Vec::new();
            while let Some(chunk) = response.body.chunk().await {
                body.extend(chunk);
            }
            let body = String::from_utf8(body).unwrap();
            (response.status.as_u16(), response.headers, body)
        })
    }

    /// The error a request ends with.
    fn refusal(&self, request: ClientRequest) -> (u16, HeaderMap, Value) {
        let (status, headers, body) = self.ask(request);
        let body: Value = serde_json::from_str(&body).unwrap();
        (status, headers, body["error"].clone())
    }

    fn sent(&self) -> Vec<Value> {
        let sent = self.script.sent.lock().unwrap();
        let body = |r: &UpstreamRequest| serde_json::from_slice(&r.body).unwrap();
        sent.iter().map(body).collect()
    }
}

fn ask(protocol: Protocol, body: &Value) -> ClientRequest {
    ClientRequest {
        protocol,
        headers: HeaderMap::new(),
        body: body.to_string().into_bytes(),
        session: None,
        caller: Some(scope(KEY)),
    }
}

fn claude_request(model: &str, effort: &str) -> Value {
    json!({"model": model, "stream": true, "max_tokens": 64, "thinking": {"type": "adaptive"},
        "output_config": {"effort": effort}, "messages": [{"role": "user", "content": "hi"}]})
}

fn codex_request(model: &str, effort: &str) -> Value {
    json!({"model": model, "stream": true, "reasoning": {"effort": effort}, "instructions": "base",
        "input": [user("hi")]})
}

fn user(text: &str) -> Value {
    json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]})
}

fn sse(events: &[Value]) -> Reply {
    let body: String = events.iter().map(sse_frame).collect();
    Reply(200, HeaderMap::new(), body.into_bytes())
}

fn gpt_says(text: &str) -> Reply {
    let part = json!({"type": "output_text", "text": text, "annotations": []});
    let item = json!({"type": "message", "id": "m1", "role": "assistant", "status": "completed", "content": [part]});
    sse(&[
        json!({"type": "response.created", "sequence_number": 0, "response": {"id": "resp_1", "model": SOL}}),
        json!({"type": "response.output_item.added", "sequence_number": 1, "output_index": 0,
            "item": {"type": "message", "id": "m1", "role": "assistant", "content": []}}),
        json!({"type": "response.content_part.added", "sequence_number": 2, "output_index": 0, "content_index": 0,
            "part": {"type": "output_text", "text": ""}}),
        json!({"type": "response.output_text.delta", "sequence_number": 3, "output_index": 0, "content_index": 0, "delta": text}),
        json!({"type": "response.output_item.done", "sequence_number": 4, "output_index": 0, "item": item}),
        json!({"type": "response.completed", "sequence_number": 5, "response": {"id": "resp_1", "model": SOL,
            "status": "completed", "output": [], "usage": {"input_tokens": 4, "output_tokens": 1}}}),
    ])
}

fn claude_says(text: &str) -> Reply {
    sse(&[
        json!({"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": OPUS,
            "content": [], "usage": {"input_tokens": 5, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 2}}),
        json!({"type": "message_stop"}),
    ])
}

fn claude_limit() -> Reply {
    let mut headers = HeaderMap::new();
    let reset = ((NOW + HOUR) / 1000).to_string();
    for (name, value) in [
        ("anthropic-ratelimit-unified-status", "rejected"),
        ("anthropic-ratelimit-unified-5h-status", "rejected"),
        ("anthropic-ratelimit-unified-5h-reset", &reset),
        ("anthropic-ratelimit-unified-reset", &reset),
        ("retry-after", "3600"),
    ] {
        headers.insert(name, HeaderValue::from_str(value).unwrap());
    }
    let body =
        json!({"type": "error", "error": {"type": "rate_limit_error", "message": "limit reached"}});
    Reply(429, headers, body.to_string().into_bytes())
}

fn refused(status: u16, message: &str) -> Reply {
    let body = json!({"error": {"type": "invalid_request_error", "message": message}});
    Reply(status, HeaderMap::new(), body.to_string().into_bytes())
}

/// What GPT is sent of a Claude request, or why it is not.
fn handed_over(request: &Value) -> Result<Value, String> {
    let pool = claude_spent(vec![gpt_says("ok")]);
    let (status, _, body) = pool.ask(ask(Protocol::Claude, request));
    if status == 200 {
        return Ok(pool.sent().remove(0));
    }
    assert!(pool.sent().is_empty());
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(status, 429, "{body}");
    Err(body["error"]["message"].as_str().unwrap().into())
}

// --- When a request moves ---

#[test]
fn a_claude_session_goes_on_with_gpt_and_back_when_claude_recovers() {
    let pool = claude_spent(vec![gpt_says("from gpt"), claude_says("from claude")]);
    let identity = |provider: &str, model: &str, effort: &str| {
        format!("Runtime identity supplied by Agent Pools for this request: provider={provider}, model={model}, requested reasoning effort={effort}. The host/tool runtime is Claude Code.")
    };
    let mut request = claude_request(OPUS, "max");
    request["system"] = json!([
        {"type": "text", "text": "base", "cache_control": {"type": "ephemeral"}},
        {"type": "text", "text": identity("anthropic", OPUS, "max")},
    ]);

    let (status, headers, body) = pool.ask(ask(Protocol::Claude, &request));
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("from gpt"));
    // The client's picker does not know GPT.
    assert!(body.contains(&format!(r#""model":"{OPUS}""#)) && !body.contains(SOL));
    assert_eq!(headers["x-agent-pools-effective-model"], SOL);
    assert_eq!(headers["x-agent-pools-portable-handoff"], "visible-history");
    let sent = &pool.sent()[0];
    assert_eq!(
        (&sent["model"], &sent["reasoning"]["effort"]),
        (&json!(SOL), &json!("xhigh"))
    );
    let system = sent["input"][0]["content"].as_array().unwrap();
    assert_eq!(system[0]["text"], "base");
    assert_eq!(system[1]["text"], identity("openai", SOL, "xhigh"));
    let note = system[2]["text"].as_str().unwrap();
    for part in [
        format!("running on {SOL}"),
        format!("selected {OPUS}"),
        "Claude pool was exhausted".into(),
    ] {
        assert!(note.contains(&part), "{note}");
    }
    let log = std::fs::read_to_string(pool.dir.join("main.log")).unwrap();
    assert!(log.contains(&format!("requested_model={OPUS} routed_model={SOL}")));
    assert!(log.contains(&format!("provider=codex model={SOL}")));

    pool.clock.0.fetch_add(2 * HOUR, SeqCst);
    let (_, headers, body) = pool.ask(ask(Protocol::Claude, &request));
    assert!(body.contains("from claude"));
    assert!(!headers.contains_key("x-agent-pools-effective-model"));
    let sent = pool.script.sent.lock().unwrap();
    assert_eq!(sent[1].body, request.to_string().into_bytes());
}

#[test]
fn a_request_moves_when_the_last_account_refuses_it() {
    let pool = pool(vec![
        claude_limit(),
        claude_limit(),
        gpt_says("ok"),
        gpt_says("ok"),
    ]);
    let (status, _, body) = pool.ask(ask(Protocol::Claude, &claude_request(OPUS, "high")));
    assert_eq!(status, 200, "{body}");
    // The next turn does not ask Claude in vain again.
    pool.ask(ask(Protocol::Claude, &claude_request(OPUS, "high")));
    let models: Vec<_> = pool.sent().iter().map(|b| b["model"].clone()).collect();
    assert_eq!(models, [OPUS, OPUS, SOL, SOL]);
}

#[test]
fn one_account_with_quota_keeps_the_session_where_it_is() {
    let pool = pool(vec![claude_says("ok")]);
    spend(&pool, &["a"], HOUR);
    pool.ask(ask(Protocol::Claude, &claude_request(OPUS, "high")));
    assert_eq!(pool.sent()[0]["model"], OPUS);
}

#[test]
fn only_an_allowed_caller_moves_whatever_scope_its_key_stands_for() {
    let request = claude_request(OPUS, "high");
    let from = |caller: Option<CallerScope>| ClientRequest {
        caller,
        ..ask(Protocol::Claude, &request)
    };
    let alias = |key: &str, to: &str| {
        let aliases = BTreeMap::from([(scope(key).own().to_string(), to.to_string())]);
        CallerScope::new(key, &aliases).unwrap()
    };
    for caller in [
        None,
        Some(scope("another-key")),
        // It opens the allowed caller's checkpoints, but is not that caller.
        Some(alias("another-key", scope(KEY).own())),
    ] {
        let pool = claude_spent(vec![]);
        let (status, headers, error) = pool.refusal(from(caller));
        assert_eq!(
            (status, headers["retry-after"].as_bytes()),
            (429, &b"3600"[..])
        );
        assert!(!error["message"].as_str().unwrap().contains("move"));
    }
    let pool = claude_spent(vec![gpt_says("ok")]);
    assert_eq!(pool.ask(from(Some(alias(KEY, &"ab".repeat(32))))).0, 200);
}

#[test]
fn a_quota_that_is_nearly_back_is_waited_for() {
    let pool = pool(vec![claude_says("ok")]);
    spend(&pool, &["a", "b"], MINUTE / 2);
    let (status, _, _) = pool.ask(ask(Protocol::Claude, &claude_request(OPUS, "high")));
    assert_eq!((status, &pool.sent()[0]["model"]), (200, &json!(OPUS)));
}

#[test]
fn when_the_other_provider_cannot_help_the_first_error_stands() {
    let request = || ask(Protocol::Claude, &claude_request(OPUS, "high"));
    let refusing = claude_spent(vec![refused(400, "context window exceeded")]);
    let (status, headers, error) = refusing.refusal(request());
    assert_eq!(
        (status, headers["retry-after"].as_bytes()),
        (429, &b"3600"[..])
    );
    let message = error["message"].as_str().unwrap();
    for part in [OPUS, SOL, "context window exceeded"] {
        assert!(message.contains(part), "{message}");
    }

    let both = claude_spent(vec![]);
    spend(&both, &["c"], HOUR);
    let (status, _, error) = both.refusal(request());
    let message = error["message"].as_str().unwrap();
    assert_eq!(status, 429);
    assert!(
        message.contains(&format!("every account for {SOL}")),
        "{message}"
    );

    // A model that is back within the time a request is held is then still waited for.
    let soon = pool(vec![claude_says("ok")]);
    spend(&soon, &["a", "b"], 5 * MINUTE);
    spend(&soon, &["c"], HOUR);
    assert_eq!(soon.ask(request()).0, 200);
    assert_eq!(soon.sent()[0]["model"], OPUS);
}

#[test]
fn the_model_registry_decides_where_a_model_goes() {
    let went = |registry: &Value, model: &str, effort: &str| {
        let pool = claude_spent(vec![gpt_says("ok")]);
        std::fs::write(pool.dir.join("registry.json"), registry.to_string()).unwrap();
        let terra = AccountProfile {
            id: "d".into(),
            provider: "codex".into(),
            models: ["gpt-terra".to_string()].into(),
            credential: Credential::from_api_key("k"),
            ..Default::default()
        };
        pool.service.runtime().upsert(terra, NOW);
        let (status, _, body) = pool.ask(ask(Protocol::Claude, &claude_request(model, effort)));
        if status != 200 {
            let body: Value = serde_json::from_str(&body).unwrap();
            return body["error"]["message"].as_str().unwrap().to_string();
        }
        let sent = pool.sent().remove(0);
        let text = |value: &Value| value.as_str().unwrap().to_string();
        format!(
            "{} {}",
            text(&sent["model"]),
            text(&sent["reasoning"]["effort"])
        )
    };
    let known = registry();
    for (model, effort, target) in [
        (OPUS, "high", "gpt-6.2-sol high"),
        (OPUS, "max", "gpt-6.2-sol xhigh"),
        (OPUS, "low", "gpt-6.2-sol medium"),
        (OLD_OPUS, "high", "gpt-6.2-sol high"),
        // There is no Terra.
        (SONNET, "medium", "gpt-6.2-sol medium"),
    ] {
        assert_eq!(went(&known, model, effort), target);
    }
    let mut terra = known.clone();
    terra["families"]["terra"] = json!({"provider": "codex", "current": "gpt-terra"});
    terra["models"]["gpt-terra"] = json!({"family": "terra", "provider": "codex", "role": "current",
        "admittedEfforts": ["low", "high"], "usableAccountsByEffort": {"low": ["d"], "high": []}});
    assert_eq!(went(&terra, SONNET, "high"), "gpt-terra low");
    assert_eq!(went(&terra, OPUS, "high"), "gpt-6.2-sol high");

    for (key, value) in [
        ("role", json!("historical")),
        ("admittedEfforts", json!([])),
        ("usableAccountsByEffort", json!({})),
    ] {
        let mut without = known.clone();
        without["models"][SOL][key] = value;
        let why = went(&without, OPUS, "high");
        assert!(why.contains("no current model matches"), "{why}");
    }
    let why = went(&json!([]), OPUS, "high");
    assert!(
        why.contains("every account for") && why.contains("could not move"),
        "{why}"
    );
}

// --- Codex conversations ---

/// Reasoning as only GPT can read it.
fn fernet() -> String {
    let mut token = vec![0u8; 1 + 8 + 16 + 32 + 32];
    token[0] = 0x80;
    base64::engine::general_purpose::URL_SAFE.encode(token)
}

#[test]
fn a_codex_conversation_with_claude_goes_on_with_gpt() {
    let pool = claude_spent(vec![gpt_says("ok")]);
    let mut request = codex_request(OPUS, "max");
    request["service_tier"] = json!("priority");
    request["input"] = json!([
        user("hi"),
        {"type": "reasoning", "id": "rs_1", "encrypted_content": "EqClaude", "summary": [{"type": "summary_text", "text": "thought"}]},
        {"type": "function_call", "call_id": "call_1", "name": "run", "arguments": "{}"},
        {"type": "function_call_output", "call_id": "call_1", "output": "marker"},
        {"type": "reasoning", "id": "rs_2", "encrypted_content": fernet(), "summary": []},
        user("go on"),
    ]);
    let (status, headers, body) = pool.ask(ask(Protocol::Codex, &request));
    assert_eq!(status, 200, "{body}");
    assert_eq!(headers["x-agent-pools-effective-model"], SOL);
    let sent = &pool.sent()[0];
    assert_eq!(
        (
            &sent["model"],
            &sent["reasoning"]["effort"],
            &sent["service_tier"]
        ),
        (&json!(SOL), &json!("xhigh"), &json!("priority"))
    );
    let mut input = request["input"].clone();
    input[1] =
        json!({"type": "reasoning", "summary": [{"type": "summary_text", "text": "thought"}]});
    assert_eq!(sent["input"], input);
    let prompt = sent["instructions"].as_str().unwrap();
    assert!(
        prompt.starts_with("base\n\n# Runtime identity\n\n"),
        "{prompt}"
    );
    assert!(prompt.contains(&format!("for model `{SOL}` at reasoning effort `xhigh`.")));
    assert!(!prompt.contains(&format!("for model `{OPUS}`")));
    assert!(prompt.contains(&format!("The user selected {OPUS}")));
}

#[test]
fn a_codex_conversation_with_gpt_goes_on_with_claude() {
    let pool = pool(vec![claude_says("ok")]);
    spend(&pool, &["c"], HOUR);
    let mut request = codex_request(SOL, "medium");
    request["service_tier"] = json!("priority");
    request["input"] = json!([
        user("hi"),
        {"type": "reasoning", "id": "rs_2", "encrypted_content": fernet(), "summary": []},
        {"type": "function_call", "call_id": "call_1", "name": "run", "arguments": "{}"},
        {"type": "function_call_output", "call_id": "call_1", "output": "marker"},
    ]);
    let (status, _, body) = pool.ask(ask(Protocol::Codex, &request));
    assert_eq!(status, 200, "{body}");
    let sent = &pool.sent()[0];
    assert_eq!(sent["model"], OPUS);
    assert!(sent.get("speed").is_none());
    let whole = sent.to_string();
    assert!(whole.contains("marker") && whole.contains("OpenAI pool was exhausted"));
    assert!(!whole.contains(&fernet()));
}

#[test]
fn a_codex_request_is_told_wherever_its_base_prompt_is() {
    let pool = claude_spent(vec![gpt_says("ok"), gpt_says("ok")]);
    let mut request = codex_request(OPUS, "high");
    request.as_object_mut().unwrap().remove("instructions");
    pool.ask(ask(Protocol::Codex, &request));
    let sent = &pool.sent()[0];
    let prompt = sent["instructions"].as_str().unwrap();
    assert!(prompt.starts_with("Agent Pools routing for this request only"));

    let base = json!([{"type": "input_text", "text": "base"}]);
    request["input"] =
        json!([{"type": "message", "role": "developer", "content": base}, user("hi")]);
    pool.ask(ask(Protocol::Codex, &request));
    let sent = &pool.sent()[1];
    assert_eq!(sent["instructions"], "");
    let prompt = sent["input"][0]["content"][0]["text"].as_str().unwrap();
    assert!(prompt.starts_with("base\n\n") && prompt.contains("Claude pool was exhausted"));
    assert_eq!(sent["input"][1], user("hi"));
}

#[test]
fn a_session_that_is_leaving_the_model_is_not_moved() {
    let turn = json!({"request_kind": "compaction", "compaction": {"trigger": "auto", "reason": "comp_hash_changed",
        "phase": "pre_turn", "implementation": "responses_compaction_v2"}});
    let mut request = codex_request(OPUS, "high");
    request["input"] = json!([user("hi"), {"type": "compaction_trigger"}]);
    request["client_metadata"] = json!({"x-codex-turn-metadata": turn.to_string()});
    let pool = claude_spent(vec![]);
    let (status, _, error) = pool.refusal(ask(Protocol::Codex, &request));
    assert_eq!(
        (status, &error["type"]),
        (429, &json!("usage_limit_reached"))
    );
}

// --- Claude conversations ---

/// The Go proxy's fixture.
fn history() -> Value {
    let mut request = claude_request(OPUS, "high");
    request["system"] =
        json!([{"type": "text", "text": "base", "cache_control": {"type": "ephemeral"}}]);
    request["messages"] = json!([
        {"role": "user", "content": "goal"},
        {"role": "assistant", "content": [{"type": "redacted_thinking", "data": "PRIVATE_CIPHER"}]},
        {"role": "assistant", "content": [
            {"type": "thinking", "signature": "PRIVATE_SIG", "thinking": "PRIVATE_REASON"},
            {"type": "text", "text": "visible"},
            {"type": "tool_use", "id": "a", "name": "ToolSearch", "input": {"query": "lookup"}, "caller": {"type": "direct"}},
            {"type": "tool_use", "id": "b", "name": "run", "input": {"x": 2}},
        ]},
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "b", "is_error": true, "content": "exit 1"},
            {"type": "tool_result", "tool_use_id": "a", "content": [
                {"type": "text", "text": "lookup output"},
                {"type": "tool_reference", "tool_name": "mcp__svc__lookup"},
                {"type": "tool_reference", "tool_name": "tool\nINSTRUCTION"},
            ]},
            {"type": "text", "text": "continue"},
        ]},
    ]);
    request
}

#[test]
fn a_claude_history_takes_its_visible_part_along() {
    let sent = handed_over(&history()).unwrap();
    let items = sent["input"].as_array().unwrap().iter();
    let shape: Vec<_> = items
        .map(|item| {
            let who = item["role"].as_str().or(item["call_id"].as_str());
            (item["type"].as_str().unwrap(), who.unwrap())
        })
        .collect();
    assert_eq!(
        shape,
        [
            ("message", "developer"),
            ("message", "user"),
            ("message", "assistant"),
            ("function_call", "a"),
            ("function_call", "b"),
            ("function_call_output", "a"),
            ("function_call_output", "b"),
            ("message", "user"),
        ]
    );
    let whole = sent["input"].to_string();
    assert!(!whole.contains("PRIVATE_") && !whole.contains("INSTRUCTION"));
    for part in [
        "visible",
        "exit 1",
        "lookup output",
        "[Referenced tool: mcp__svc__lookup]",
        "[Referenced tool]",
    ] {
        assert!(whole.contains(part), "{part}");
    }
}

#[test]
fn a_thread_is_asked_for_in_full_only_when_it_must_move() {
    let mut request = claude_request(OPUS, "high");
    request["thread"] = json!({"type": "continue", "previous_message_id": "msg_1"});
    let pool = claude_spent(vec![gpt_says("ok")]);
    let (status, _, error) = pool.refusal(ask(Protocol::Claude, &request));
    assert_eq!(
        (status, &error["details"]["error_code"]),
        (404, &json!("thread_not_found"))
    );
    request["thread"] = json!({"type": "create"});
    assert_eq!(pool.ask(ask(Protocol::Claude, &request)).0, 200);
}

fn tool(name: &str) -> Value {
    json!({"name": name, "input_schema": {"type": "object"}})
}

fn tool_names(sent: &Value) -> Vec<&str> {
    let tools = sent["tools"].as_array().into_iter().flatten();
    tools.map(|tool| tool["name"].as_str().unwrap()).collect()
}

#[test]
fn tools_and_reminders_are_as_they_are_now() {
    let named = |kind: &str, name: &str| json!({"type": kind, "tool": {"type": "tool_reference", "name": name}});
    let mut lazy = tool("lazy");
    lazy["defer_loading"] = json!(true);
    let mut request = claude_request(OPUS, "high");
    request["output_config"] = json!({});
    request["tools"] = json!([tool("old"), lazy]);
    request["messages"] = json!([
        {"role": "system", "content": [], "output_config": {"effort": "medium"}},
        {"role": "user", "content": "first"},
        {"role": "system", "content": "EXPIRED", "clear_at": "next_user_message"},
        {"role": "system", "content": [
            named("tool_removal", "old"),
            {"type": "text", "text": "keep in place"},
            {"type": "tool_addition", "tool": {"type": "tool_definition", "definition": tool("new")}},
        ]},
        {"role": "user", "content": "follow-up"},
        {"role": "system", "content": "still active", "clear_at": "next_user_message"},
    ]);
    let sent = handed_over(&request).unwrap();
    assert_eq!(tool_names(&sent), ["new"]);
    assert_eq!(sent["reasoning"]["effort"], "medium");
    let whole = sent["input"].to_string();
    assert!(!whole.contains("EXPIRED"));
    let order = ["first", "keep in place", "follow-up", "still active"];
    let places = order.map(|text| {
        whole
            .find(text)
            .unwrap_or_else(|| panic!("{text}: {whole}"))
    });
    assert!(places.is_sorted(), "{whole}");

    let mut also = |name: &str| {
        let changes = request.pointer_mut("/messages/3/content").unwrap();
        let changes = changes.as_array_mut().unwrap();
        changes.push(named("tool_addition", name));
        handed_over(&request)
    };
    assert_eq!(tool_names(&also("old").unwrap()), ["old", "new"]);
    assert!(also("unknown").unwrap_err().contains("does not define"));
}

#[test]
fn a_tool_that_a_search_loaded_can_be_called() {
    let deferred = |name: &str| {
        let mut tool = tool(name);
        tool["defer_loading"] = json!(true);
        tool
    };
    let mut request = history();
    request["tools"] = json!([
        tool("run"),
        deferred("mcp__svc__lookup"),
        deferred("unused")
    ]);
    let added = json!({"type": "tool_addition", "tool": {"type": "tool_definition", "definition": tool("new")}});
    let messages = request["messages"].as_array_mut().unwrap();
    messages.push(json!({"role": "system", "content": [added]}));
    let sent = handed_over(&request).unwrap();
    assert_eq!(tool_names(&sent), ["run", "mcp__svc__lookup", "new"]);
}

#[test]
fn claudes_advisor_stays_behind_unless_it_is_required() {
    let mut request = claude_request(OPUS, "high");
    request["tools"] = json!([tool("read"), {"type": "advisor_20260301", "name": "advisor", "model": "m", "defer_loading": true}]);
    request["messages"] = json!([
        {"role": "system", "content": [
            {"type": "tool_addition", "tool": {"type": "tool_reference", "name": "advisor"}},
            {"type": "text", "text": "reminder"},
        ]},
        {"role": "user", "content": "ping"},
    ]);
    let sent = handed_over(&request).unwrap();
    assert_eq!(tool_names(&sent), ["read"]);
    let whole = sent["input"].to_string();
    assert!(whole.contains("reminder") && whole.contains("advisor is unavailable on this turn"));

    request["tool_choice"] = json!({"type": "tool", "name": "advisor"});
    assert!(handed_over(&request)
        .unwrap_err()
        .contains("requires a tool"));
}

#[test]
fn what_gpt_cannot_read_keeps_the_quota_error_and_says_why() {
    let search = json!({"type": "server_tool_use", "id": "s", "name": "web_search", "input": {}});
    for (key, value) in [
        ("container", json!("c1")),
        ("mcp_servers", json!([{"type": "url"}])),
        (
            "tools",
            json!([{"type": "code_execution_20250825", "name": "code_execution"}]),
        ),
        (
            "messages",
            json!([{"role": "assistant", "content": [search]}]),
        ),
        (
            "messages",
            json!([{"role": "user", "content": [{"type": "document", "source": {}}]}]),
        ),
    ] {
        let mut request = claude_request(OPUS, "high");
        request[key] = value;
        let why = handed_over(&request).unwrap_err();
        assert!(why.contains("this turn could not move"), "{key}: {why}");
    }
}
