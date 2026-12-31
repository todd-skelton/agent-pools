//! Usage records as `pool_core::ledger` reads them. Every id here is made up.

use http::HeaderMap;
use pool_proxy::usage::*;
use serde_json::{json, Value};

const NOW: i64 = 1_794_000_000_000;
const SESSION: &str = "01a07e72-c84d-7fd3-8207-d217b41cc649";

fn document(record: &UsageRecord) -> Value {
    let queue = UsageQueue::new(60);
    queue.push(record, NOW);
    queue.pop(1, NOW).remove(0)
}

#[test]
fn a_record_has_what_the_ledger_reads_and_nothing_private() {
    let mut headers = HeaderMap::new();
    for (name, value) in [
        ("anthropic-ratelimit-unified-7d-utilization", "0.25"),
        ("anthropic-ratelimit-unified-7d-reset", "1794000000"),
        ("x-codex-primary-used-percent", "12"),
        ("anthropic-organization-id", "fixture-organization"),
        ("set-cookie", "fixture-cookie"),
    ] {
        headers.append(name, value.parse().unwrap());
    }
    let record = UsageRecord {
        requested_at: NOW,
        latency: 1_500,
        provider: "claude".into(),
        auth_index: "index-a".into(),
        model: "claude-opus-5-5".into(),
        endpoint: "POST /v1/messages".into(),
        user_agent: "claude-cli/2.1.284 (external, cli)".into(),
        request_id: "request-1".into(),
        session: Some(format!("claude:{SESSION}:agent:a1")),
        parent_session: Some(format!("claude:{SESSION}")),
        reasoning_effort: Some("high".into()),
        service_tier: Some(" ".into()),
        response_service_tier: Some("priority".into()),
        failure: None,
        refusal: Some("cyber".into()),
        served_by: Some("claude-opus-4-8".into()),
        tokens: TokenUsage {
            uncached_input: 10,
            cache_read: 100,
            cache_write: 20,
            output: 50,
            reasoning: 30,
            ..Default::default()
        },
        response_headers: headers,
    };
    assert_eq!(
        document(&record),
        json!({
            "timestamp": "2026-11-06T21:20:00Z", "latency_ms": 1500, "provider": "claude", "auth_index": "index-a",
            "model": "claude-opus-5-5", "endpoint": "POST /v1/messages", "user_agent": "claude-cli/2.1.284 (external, cli)",
            "request_id": "request-1", "failed": false, "fail": { "status_code": 200 },
            "accounting_version": 2,
            "token_breakdown": { "schema_version": 2, "quality": "complete", "total_tokens": 180,
                "input": { "total_tokens": 130, "uncached_tokens": 10, "cache_read_tokens": 100, "cache_write_tokens": 20 },
                "output": { "total_tokens": 50, "non_reasoning_tokens": 20, "reasoning_tokens": 30 },
                "unclassified_tokens": 0 },
            "session_id": "110cb002-8887-8534-951f-5b939603ee2c", "parent_session_id": SESSION,
            "reasoning_effort": "high", "response_service_tier": "priority",
            "refusal": "cyber", "served_by": "claude-opus-4-8",
            "response_headers": { "anthropic-ratelimit-unified-7d-utilization": ["0.25"],
                "anthropic-ratelimit-unified-7d-reset": ["1794000000"], "x-codex-primary-used-percent": ["12"] },
        })
    );
}

#[test]
fn a_failure_has_its_status_and_a_session_is_not_its_own_parent() {
    let session = Some(format!("codex:{SESSION}"));
    let record = UsageRecord {
        failure: Some(429),
        session: session.clone(),
        parent_session: session,
        ..Default::default()
    };
    let shown = document(&record);
    assert_eq!(
        (&shown["failed"], &shown["fail"]),
        (&json!(true), &json!({ "status_code": 429 }))
    );
    assert_eq!(
        (&shown["session_id"], shown.get("parent_session_id")),
        (&json!(SESSION), None)
    );
    assert_eq!(shown.get("response_headers"), None);
    let orphan = document(&UsageRecord {
        parent_session: Some(SESSION.into()),
        ..Default::default()
    });
    assert_eq!(
        (orphan.get("session_id"), orphan.get("parent_session_id")),
        (None, None)
    );
}

#[test]
fn tokens_are_counted_as_each_provider_bills_them() {
    let same = TokenUsage {
        uncached_input: 10,
        cache_read: 100,
        cache_write: 20,
        output: 50,
        reasoning: 30,
        ..Default::default()
    };
    // Claude counts what the cache served apart from the input, OpenAI as part of it.
    let claude = json!({ "input_tokens": 10, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 20,
        "output_tokens": 50, "output_tokens_details": { "thinking_tokens": 30 } });
    assert_eq!(TokenUsage::claude(&claude), same);
    let codex = json!({ "input_tokens": 130, "input_tokens_details": { "cached_tokens": 100, "cache_write_tokens": 20 },
        "output_tokens": 50, "output_tokens_details": { "reasoning_tokens": 30 }, "total_tokens": 180 });
    assert_eq!(TokenUsage::codex(&codex), same);
    assert_eq!(
        (
            TokenUsage::claude(&Value::Null),
            TokenUsage::codex(&Value::Null)
        ),
        Default::default()
    );
}

#[test]
fn counts_that_contradict_each_other_are_not_classified() {
    let unclassified = |n| TokenUsage {
        unclassified: n,
        inconsistent: true,
        ..Default::default()
    };
    for (usage, total) in [
        (
            json!({ "input_tokens": 10, "input_tokens_details": { "cached_tokens": 100 }, "output_tokens": 5, "total_tokens": 15 }),
            15,
        ),
        (
            json!({ "input_tokens": 10, "output_tokens": 5, "total_tokens": 99 }),
            99,
        ),
        (
            json!({ "input_tokens": 10, "output_tokens": 5, "output_tokens_details": { "reasoning_tokens": 9 } }),
            15,
        ),
    ] {
        assert_eq!(TokenUsage::codex(&usage), unclassified(total), "{usage}");
    }
    let shown = document(&UsageRecord {
        tokens: unclassified(99),
        ..Default::default()
    })["token_breakdown"]
        .clone();
    assert_eq!(
        (
            &shown["quality"],
            &shown["total_tokens"],
            &shown["unclassified_tokens"]
        ),
        (&json!("inconsistent"), &json!(99), &json!(99))
    );
}

#[test]
fn a_claude_stream_adds_up_to_one_usage() {
    let mut seen = Value::Null;
    for update in [
        json!({ "input_tokens": 10, "cache_read_input_tokens": 100, "output_tokens": 1, "service_tier": "standard" }),
        Value::Null,
        json!({ "input_tokens": 0, "cache_read_input_tokens": null, "output_tokens": 50, "output_tokens_details": { "thinking_tokens": 30 } }),
        json!({ "output_tokens": 60, "output_tokens_details": { "thinking_tokens": 0 } }),
    ] {
        merge_usage(&mut seen, &update);
    }
    assert_eq!(
        seen,
        json!({ "input_tokens": 10, "cache_read_input_tokens": 100, "output_tokens": 60, "service_tier": "standard",
        "output_tokens_details": { "thinking_tokens": 30 } })
    );
}

#[test]
fn session_ids_are_the_ones_the_go_proxy_gave() {
    let upper = SESSION.to_uppercase();
    for (id, uuid) in [
        (format!("codex:{upper}"), Some(SESSION)),
        (format!(" claude:{SESSION} "), Some(SESSION)),
        (
            format!("claude:{SESSION}:agent:a1"),
            Some("110cb002-8887-8534-951f-5b939603ee2c"),
        ),
        (
            "loop-sess-1".into(),
            Some("38d7d7ef-b28e-856b-8762-278b21aee758"),
        ),
        ("claude:".into(), None),
        (" ".into(), None),
    ] {
        assert_eq!(session_uuid(&id).as_deref(), uuid, "{id}");
    }
}
