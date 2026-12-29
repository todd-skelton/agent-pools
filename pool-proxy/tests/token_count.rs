//! A count request as Anthropic's endpoint takes it, after the Go proxy's captured client requests.

use http::{HeaderMap, HeaderValue};
use pool_proxy::token_count::{names_model, set_betas, upstream_body};
use serde_json::{json, Value};

const CLIENT: &str = "claude-code-20250219,interleaved-thinking-2025-05-14,context-management-2025-06-27,token-counting-2024-11-01";

fn betas(given: &[&str], body: Value) -> String {
    let mut headers = HeaderMap::new();
    for value in given {
        headers.append("anthropic-beta", HeaderValue::from_str(value).unwrap());
    }
    set_betas(&mut headers, &body);
    assert_eq!(headers.get_all("anthropic-beta").iter().count(), 1);
    headers["anthropic-beta"].to_str().unwrap().into()
}

#[test]
fn claude_codes_own_request_keeps_its_bytes() {
    let raw =
        br#"{ "model":"claude-opus-5", "messages":[{"role":"user","content":"x"}],  "tools":[] }"#;
    assert_eq!(
        upstream_body(raw, &serde_json::from_slice(raw).unwrap()),
        raw
    );
}

#[test]
fn fields_the_endpoint_refuses_are_removed_and_the_rest_keeps_its_order() {
    let billing = json!({"type": "text", "text": "x-anthropic-billing-header: cc_version=2"});
    let body = json!({"metadata": {"user_id": "u"}, "model": "m", "betas": ["b"], "system": [billing, {"type": "text", "text": "keep"}],
        "context_management": {}, "messages": [], "diagnostics": {}, "tools": []});
    let sent = String::from_utf8(upstream_body(body.to_string().as_bytes(), &body)).unwrap();
    assert_eq!(
        sent,
        r#"{"model":"m","system":[{"type":"text","text":"keep"}],"messages":[],"tools":[]}"#
    );

    for system in [json!([billing]), billing["text"].clone()] {
        let body = json!({"model": "m", "system": system, "messages": []});
        assert_eq!(upstream_body(b"", &body), br#"{"model":"m","messages":[]}"#);
    }
}

#[test]
fn the_beta_header_is_the_one_claude_code_sends_when_signed_in() {
    let want = CLIENT.replacen(',', ",oauth-2025-04-20,", 1);
    // The service puts the sign-in's beta last.
    assert_eq!(betas(&[CLIENT, "oauth-2025-04-20"], json!({})), want);
    assert_eq!(betas(&[&want], json!({})), want);
    // An API key has none.
    assert_eq!(betas(&[CLIENT], json!({})), CLIENT);
    assert_eq!(
        betas(&["one, two", "one"], json!({"betas": ["three", "two"]})),
        "one,two,three,token-counting-2024-11-01"
    );
    assert_eq!(betas(&[], json!({})), "token-counting-2024-11-01");
}

#[test]
fn only_a_404_about_the_model_names_it() {
    assert!(names_model(
        "not_found_error",
        None,
        "model: Claude-Opus-5-5",
        "claude-opus-5-5"
    ));
    assert!(names_model(
        "x",
        Some("model_not_found"),
        "gone",
        "claude-opus-5-5"
    ));
    assert!(!names_model(
        "not_found_error",
        None,
        "Not Found",
        "claude-opus-5-5"
    ));
}
