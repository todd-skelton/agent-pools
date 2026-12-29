//! Checkpoints, handoff summaries and summary requests, against what the Go proxy makes of the same
//! input. `fixtures/compaction.json` was written by the Go files `compaction.rs` was ported from,
//! with made-up keys.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use pool_proxy::compaction::{
    cached_summary, compaction_events, compaction_response, condense_cached, condense_quoted,
    expand, handoff_request, has_pool_checkpoint, is_requested, is_too_long, native_checkpoints,
    quoted_summary, read_summary, reduced_budget, CallerScope, Checkpoint, CompactionError,
    HandoffStore, Keyring, Native, NativeWatch,
};
use serde_json::{json, Value};

const NOW: i64 = 1_798_416_000_123;

fn go() -> Value {
    serde_json::from_str(include_str!("fixtures/compaction.json")).unwrap()
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap()
}

fn ring(go: &Value) -> Keyring {
    Keyring::parse(go["keyring"].to_string().as_bytes()).unwrap()
}

fn scope(key: &str) -> CallerScope {
    CallerScope::new(key, &BTreeMap::new()).unwrap()
}

fn message<T: std::fmt::Debug>(result: Result<T, CompactionError>) -> String {
    result.unwrap_err().to_string()
}

/// A keyring file's directory, removed at the end.
struct State(PathBuf);

impl State {
    fn new() -> State {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "pool-proxy-compaction-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        State(dir)
    }

    fn store(&self) -> HandoffStore {
        HandoffStore::beside(&self.0.join("compaction-keys.json"))
    }

    fn handoffs(&self) -> PathBuf {
        self.0.join("compaction-handoffs")
    }
}

impl Drop for State {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_caller_has_the_go_proxys_scope_unless_it_has_an_alias() {
    let go = go();
    let own = scope(text(&go, "client_key"));
    assert_eq!(own.as_str(), text(&go, "scope"));
    assert_eq!(CallerScope::new("  ", &BTreeMap::new()), None);

    let alias = |to: &str| {
        let aliases = BTreeMap::from([(own.as_str().to_string(), to.to_string())]);
        CallerScope::new(text(&go, "client_key"), &aliases).unwrap()
    };
    assert_eq!(
        alias(&format!(" {} ", "AB".repeat(32))).as_str(),
        "ab".repeat(32)
    );
    assert_eq!(alias("too short"), own);
    assert_eq!(alias(&"zz".repeat(32)), own);
}

#[test]
fn checkpoints_the_go_proxy_sealed_open_and_new_ones_too() {
    let go = go();
    let (ring, caller) = (ring(&go), scope(text(&go, "client_key")));
    let opened = Checkpoint::open(text(&go, "sealed"), &ring, &caller).unwrap();
    let expected = Checkpoint {
        summary: text(&go, "summary").into(),
        model: "claude-opus-5-5".into(),
        truncated: true,
    };
    assert_eq!(opened, expected);
    // Sealed before the active key changed.
    assert_eq!(
        Checkpoint::open(text(&go, "sealed_with_old_key"), &ring, &caller)
            .unwrap()
            .summary,
        "older"
    );

    let sealed = expected.seal(&ring, &caller).unwrap();
    assert!(sealed.starts_with("pool-compact-v1:k2:") && !sealed.contains("Goal"));
    assert_ne!(sealed, expected.seal(&ring, &caller).unwrap());
    assert_eq!(Checkpoint::open(&sealed, &ring, &caller).unwrap(), expected);
}

#[test]
fn a_checkpoint_opens_only_whole_for_its_caller_and_with_its_key() {
    let go = go();
    let (ring, caller) = (ring(&go), scope(text(&go, "client_key")));
    let sealed = text(&go, "sealed");
    let refusal = "portable checkpoint authentication failed; restore the original keyring and pool client API key";
    assert_eq!(
        message(Checkpoint::open(sealed, &ring, &scope("another key"))),
        refusal
    );
    assert_eq!(
        message(Checkpoint::open(
            &sealed.replace(":k2:", ":k1:"),
            &ring,
            &caller
        )),
        refusal
    );
    assert_eq!(
        message(Checkpoint::open(
            &sealed[..sealed.len() - 4],
            &ring,
            &caller
        )),
        refusal
    );
    assert_eq!(
        message(Checkpoint::open("pool-compact-v1:k2:AAAA", &ring, &caller)),
        refusal
    );
    assert!(message(Checkpoint::open(
        &sealed.replace(":k2:", ":k3:"),
        &ring,
        &caller
    ))
    .contains("missing or invalid"));
    assert!(
        message(Checkpoint::open("pool-compact-v2:k2:AAAA", &ring, &caller)).contains("version")
    );
    for bad in ["gAAAA", "pool-compact-v1:k2"] {
        assert_eq!(
            message(Checkpoint::open(bad, &ring, &caller)),
            "invalid portable checkpoint"
        );
    }

    let of = |summary: String| {
        Checkpoint {
            summary,
            model: "m".into(),
            truncated: false,
        }
        .seal(&ring, &caller)
    };
    assert!(of("a".repeat(64 << 10)).is_ok());
    assert!(of("a".repeat((64 << 10) + 1)).is_err());
    assert!(of(" \n".into()).is_err());
    // Escapes make this one larger than its text.
    assert!(message(of("\"".repeat(64 << 10))).contains("replay limit"));
}

#[test]
fn a_keyring_needs_a_usable_active_key_and_never_shows_it() {
    let go = go();
    assert_eq!(format!("{:?}", ring(&go)), "Keyring { .. }");
    let error = |value: Value| message(Keyring::parse(value.to_string().as_bytes()));
    assert!(
        error(json!({"active": "k9", "keys": go["keyring"]["keys"]}))
            .contains("missing or invalid")
    );
    assert!(error(json!({"active": "a", "keys": {"a": "c2hvcnQ="}})).contains("missing or invalid"));
    assert!(error(json!({"active": "a:b", "keys": {}})).contains("key ID"));
    assert!(error(json!([])).contains("invalid portable compaction keyring"));
    assert!(message(Keyring::load(&State::new().0.join("missing.json"))).contains("unavailable"));
}

#[test]
fn a_handoff_the_go_proxy_stored_is_found() {
    let (go, state) = (go(), State::new());
    let (ring, caller, store) = (ring(&go), scope(text(&go, "client_key")), state.store());
    let handoff = &go["handoff"];
    assert_eq!(
        store.get(&ring, &caller, text(handoff, "native")).unwrap(),
        None
    );
    std::fs::create_dir(state.handoffs()).unwrap();
    std::fs::write(
        state.handoffs().join(text(handoff, "file")),
        text(handoff, "content"),
    )
    .unwrap();
    assert_eq!(
        store
            .get(&ring, &caller, text(handoff, "native"))
            .unwrap()
            .as_deref(),
        Some(text(&go, "summary"))
    );
    assert_eq!(
        store
            .get(&ring, &scope("another key"), text(handoff, "native"))
            .unwrap(),
        None
    );
    assert_eq!(store.get(&ring, &caller, " ").unwrap(), None);
}

#[test]
fn a_handoff_is_stored_whole_and_a_damaged_one_is_an_error() {
    let (go, state) = (go(), State::new());
    let (ring, caller, store) = (ring(&go), scope("one"), state.store());
    // Writers of one entry do not trip over each other, on Windows either.
    std::thread::scope(|threads| {
        for _ in 0..8 {
            threads.spawn(|| {
                store
                    .put(&ring, &caller, "native", "the summary", "gpt-6-sol", NOW)
                    .unwrap()
            });
        }
    });
    assert_eq!(
        store.get(&ring, &caller, "native").unwrap().as_deref(),
        Some("the summary")
    );
    let files: Vec<_> = std::fs::read_dir(state.handoffs())
        .unwrap()
        .map(|f| f.unwrap().file_name())
        .collect();
    assert_eq!(
        files,
        [format!("{}.json", HandoffStore::key(&caller, "native")).as_str()]
    );
    let path = state.handoffs().join(&files[0]);
    #[cfg(unix)]
    {
        let mode = |path| {
            std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(path).unwrap().permissions())
                & 0o777
        };
        assert_eq!((mode(path.clone()), mode(state.handoffs())), (0o600, 0o700));
    }

    // An entry is sealed for its own checkpoint.
    let entry = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        state
            .handoffs()
            .join(format!("{}.json", HandoffStore::key(&caller, "other"))),
        &entry,
    )
    .unwrap();
    assert!(message(store.get(&ring, &caller, "other")).contains("failed authentication"));
    std::fs::write(&path, "{}").unwrap();
    assert_eq!(
        message(store.get(&ring, &caller, "native")),
        "native compaction handoff entry is invalid"
    );
    for (native, summary) in [
        ("", "text"),
        ("native", " "),
        ("native", &"a".repeat((64 << 10) + 1)),
    ] {
        assert!(store
            .put(&ring, &caller, native, summary, "m", NOW)
            .is_err());
    }
}

#[test]
fn checkpoints_become_text_as_in_the_go_proxy() {
    let go = go();
    let (ring, caller, body) = (
        ring(&go),
        scope(text(&go, "client_key")),
        &go["checkpoints"],
    );
    let keys = Some((&ring, &caller));
    assert!(has_pool_checkpoint(body) && !is_requested(body));
    assert_eq!(native_checkpoints(body), ["native-checkpoint"]);

    let summaries = HashMap::from([(
        "native-checkpoint".to_string(),
        text(&go, "summary").to_string(),
    )]);
    assert_eq!(
        expand(body, keys, Native::Replace(&summaries))
            .unwrap()
            .as_ref(),
        Some(&go["for_claude"])
    );
    assert_eq!(
        expand(body, keys, Native::Keep).unwrap().as_ref(),
        Some(&go["for_codex"])
    );

    let none = HashMap::new();
    assert_eq!(
        expand(body, keys, Native::Replace(&none)),
        Err(CompactionError::HandoffUnavailable)
    );
    assert!(message(expand(body, None, Native::Keep)).contains("decoding is disabled"));
    // GPT reads its own checkpoints, so nothing changes and no keyring is needed.
    let native = json!({"input": [{"type": "compaction", "encrypted_content": "gAAAA"}]});
    assert_eq!(expand(&native, None, Native::Keep), Ok(None));
    let blank = json!({"input": [{"type": "compaction"}]});
    assert_eq!(
        expand(&blank, None, Native::Replace(&none)),
        Err(CompactionError::HandoffUnavailable)
    );
}

#[test]
fn a_cached_summary_request_is_the_go_proxys() {
    let go = go();
    assert!(is_requested(&go["request"]));
    let mut request = cached_summary(&go["request"]).unwrap();
    assert_eq!(request, go["cached"]);
    // The cached prefix keeps its bytes.
    assert_eq!(
        request["tools"].to_string(),
        go["request"]["tools"].to_string()
    );
    condense_cached(&mut request);
    assert_eq!(
        request["input"].as_array().unwrap().last().unwrap()["content"][0]["text"],
        go["cached_condensed"]
    );

    assert_eq!(
        cached_summary(&json!({"input": [{"type": "compaction_trigger"}]})),
        None
    );
    assert_eq!(cached_summary(&go["checkpoints"]), None);
    let continued =
        json!({"previous_response_id": "r", "input": [{"role": "user", "content": "x"}]});
    assert_eq!(cached_summary(&continued), None);
    assert!(quoted_summary(&continued, None).is_err());
}

#[test]
fn a_quoted_summary_request_is_the_go_proxys() {
    let go = go();
    let mut quoted = quoted_summary(&go["request"], None).unwrap();
    assert_eq!(
        (&quoted.request, quoted.truncated),
        (&go["quoted"], go["quoted_lossy"] == true)
    );
    for bounded in go["bounded"].as_array().unwrap() {
        let budget = bounded["budget"].as_u64().unwrap() as usize;
        let made = quoted_summary(&go["request"], Some(budget)).unwrap();
        assert_eq!(
            (&made.request, made.truncated),
            (&bounded["request"], bounded["lossy"] == true),
            "{budget}"
        );
    }
    assert_eq!(
        reduced_budget(&quoted.request),
        go["quoted"]["input"].to_string().len() / 2
    );
    assert_eq!(reduced_budget(&json!({})), 1024);
    condense_quoted(&mut quoted.request);
    assert_eq!(quoted.request["instructions"], go["quoted_condensed"]);

    assert!(message(quoted_summary(
        &json!({"input": [{"type": "reasoning"}]}),
        None
    ))
    .contains("requires conversation"));
    assert!(
        message(quoted_summary(&go["checkpoints"], None)).contains("unsupported native checkpoint")
    );
    assert!(is_too_long("400: Prompt is too long: 210000 tokens") && !is_too_long("overloaded"));
}

#[test]
fn only_a_finished_text_answer_is_a_summary() {
    let answer = |status: &str, output: Value| json!({"status": status, "output": output});
    let said = |text: &str| json!([{"type": "reasoning"}, {"type": "message", "content": [{"type": "output_text", "text": text}]}]);
    assert_eq!(
        read_summary(&answer("completed", said("done"))).unwrap(),
        "done"
    );
    for (output, why) in [
        (said(" "), "empty"),
        (json!([{"type": "function_call"}]), "tool call"),
        (
            json!([{"type": "message", "content": [{"type": "refusal"}]}]),
            "non-text",
        ),
    ] {
        assert!(
            message(read_summary(&answer("completed", output))).contains(why),
            "{why}"
        );
    }
    let mut cut = answer("incomplete", said("half"));
    assert!(message(read_summary(&cut)).contains("status=incomplete, reason=unspecified"));
    cut["incomplete_details"] = json!({"reason": "max_output_tokens"});
    let long = answer("completed", said(&"a".repeat((64 << 10) + 1)));
    for answer in [cut, long] {
        assert!(matches!(
            read_summary(&answer),
            Err(CompactionError::SummaryTooLong(_))
        ));
    }
}

#[test]
fn the_client_gets_the_checkpoint_and_the_usage() {
    let summary = json!({"id": "r", "object": "response", "status": "completed", "model": "x", "output": [{"type": "message"}],
        "usage": {"output_tokens": 7}});
    let response = compaction_response(&summary, "claude-opus-5-5", "sealed").unwrap();
    assert_eq!(
        (&response["model"], &response["usage"]),
        (&json!("claude-opus-5-5"), &summary["usage"])
    );
    assert_eq!(response["output"].as_array().unwrap().len(), 1);
    let item = &response["output"][0];
    assert_eq!(
        (&item["type"], &item["encrypted_content"]),
        (&json!("compaction"), &json!("sealed"))
    );
    assert!(
        text(item, "id").starts_with("cmp_pool_")
            && text(&response, "id").starts_with("resp_pool_")
    );

    let events = compaction_events(&response);
    let kinds = events.each_ref().map(|event| text(event, "type"));
    let expected = [
        "response.created",
        "response.output_item.added",
        "response.output_item.done",
        "response.completed",
    ];
    assert_eq!(kinds, expected);
    assert_eq!(
        events
            .each_ref()
            .map(|event| event["sequence_number"].as_u64().unwrap()),
        [0, 1, 2, 3]
    );
    assert_eq!(
        (
            &events[0]["response"]["status"],
            &events[0]["response"]["output"]
        ),
        (&json!("in_progress"), &json!([]))
    );
    assert_eq!(
        (&events[2]["item"], &events[3]["response"]),
        (item, &response)
    );
}

#[test]
fn a_native_checkpoint_is_seen_when_the_answer_is_complete() {
    let item = |content: &str| json!({"type": "compaction", "encrypted_content": content});
    let done = |i: u64, item: Value| json!({"type": "response.output_item.done", "output_index": i, "item": item});
    let completed = |output: Value| json!({"type": "response.completed", "response": {"status": "completed", "output": output}});
    let last = |events: &[Value]| {
        let mut watch = NativeWatch::default();
        let (last, before) = events.split_last().unwrap();
        assert!(before.iter().all(|event| watch.observe(event).is_none()));
        watch.observe(last)
    };
    assert_eq!(
        last(&[completed(json!([item("gAAAA")]))]).as_deref(),
        Some("gAAAA")
    );
    assert_eq!(
        last(&[done(0, item("gAAAA")), completed(json!([]))]).as_deref(),
        Some("gAAAA")
    );
    for events in [
        vec![done(1, item("gAAAA")), completed(json!([]))],
        vec![
            done(0, item("gAAAA")),
            done(1, json!({"type": "message"})),
            completed(json!([])),
        ],
        vec![completed(json!([{"type": "message"}]))],
        vec![completed(json!([item("pool-compact-v1:k:x")]))],
        vec![completed(json!([item(" ")]))],
        vec![json!({"type": "error"}), completed(json!([item("gAAAA")]))],
        vec![
            json!({"type": "response.completed", "response": {"status": "incomplete", "output": [item("gAAAA")]}}),
        ],
    ] {
        assert_eq!(last(&events), None, "{events:?}");
    }
}

#[test]
fn gpt_is_asked_to_describe_its_own_checkpoint() {
    let request = handoff_request(
        "gpt-6-sol",
        Some(&json!({"effort": "high"})),
        "gAAAA",
        false,
    );
    assert_eq!(
        request["input"][0],
        json!({"type": "compaction", "encrypted_content": "gAAAA"})
    );
    assert_eq!(
        (
            &request["tools"],
            &request["tool_choice"],
            &request["store"]
        ),
        (&json!([]), &json!("none"), &json!(false))
    );
    assert_eq!(request["reasoning"], json!({"effort": "high"}));
    let shorter = handoff_request("gpt-6-sol", None, "gAAAA", true);
    assert!(shorter.get("reasoning").is_none());
    assert!(text(&shorter, "instructions").starts_with(text(&request, "instructions")));
    assert!(text(&shorter, "instructions").contains("Write a shorter summary"));
}
