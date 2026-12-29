//! What an image request must look like, and what is changed before it is sent on.

use http::Method;
use pool_proxy::images::{prepare, ImageEndpoint, ImageRequest, Refusal};
use serde_json::{json, Value};

const JSON: Option<&str> = Some("application/json; charset=utf-8");

fn generate(body: &str) -> Result<ImageRequest, Refusal> {
    prepare(ImageEndpoint::Generations, JSON, body.into())
}

fn code(result: Result<ImageRequest, Refusal>) -> &'static str {
    result.err().expect("a refusal").code
}

#[test]
fn only_the_two_endpoints_are_image_routes() {
    let route = |path| ImageEndpoint::from_route(&Method::POST, path);
    assert_eq!(
        route("/v1/images/generations"),
        Some(ImageEndpoint::Generations)
    );
    assert_eq!(route("/v1/images/edits"), Some(ImageEndpoint::Edits));
    assert_eq!(route("/v1/images/variations"), None);
    assert_eq!(
        ImageEndpoint::from_route(&Method::GET, "/v1/images/edits"),
        None
    );
}

#[test]
fn a_complete_request_keeps_its_bytes() {
    let body = r#"{ "prompt":"a red dot",  "model":"gpt-image-3", "output_format":"gif", "frame_count":4 }"#;
    let ready = generate(body).unwrap();
    assert_eq!(
        (ready.model.as_str(), ready.body.as_slice()),
        ("gpt-image-3", body.as_bytes())
    );
}

#[test]
fn the_model_is_named_as_the_provider_knows_it() {
    for (given, sent) in [
        (json!(null), "gpt-image-2"),
        (json!(" "), "gpt-image-2"),
        (json!("codex/GPT-Image-2"), "gpt-image-2"),
        (json!("gpt-image-2(high)"), "gpt-image-2"),
    ] {
        let ready =
            generate(&json!({"prompt": "p", "stream": false, "model": given, "n": 1}).to_string())
                .unwrap();
        assert_eq!(ready.model, sent);
        assert_eq!(
            serde_json::from_slice::<Value>(&ready.body).unwrap(),
            json!({"prompt": "p", "model": sent, "n": 1})
        );
    }
    assert_eq!(generate(r#"{"prompt":"p"}"#).unwrap().model, "gpt-image-2");
}

/// Codex's own edit: JSON without `stream`, its pictures inline or as uploaded files.
#[test]
fn an_edit_as_codex_sends_it_keeps_its_bytes() {
    let body = json!({
        "images": [{"image_url": "data:image/png;base64,Zm9v"}, {"file_id": "file-image"}],
        "prompt": "add a red hat", "output_format": "gif", "frame_count": 4, "model": "gpt-image-2",
    });
    let body = body.to_string().into_bytes();
    let ready = prepare(ImageEndpoint::Edits, Some("application/json"), body.clone()).unwrap();
    assert_eq!((ready.model.as_str(), ready.body), ("gpt-image-2", body));
}

#[test]
fn a_multipart_edit_is_refused_without_quoting_it() {
    let body =
        "--x\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nprivate words\r\n--x--\r\n";
    let sent = prepare(
        ImageEndpoint::Edits,
        Some("Multipart/Form-Data; boundary=x"),
        body.into(),
    );
    let refusal = sent.err().expect("a refusal");
    assert_eq!(refusal.code, "unsupported_content_type");
    assert!(refusal
        .message
        .contains("send JSON with images[].image_url"));
    assert!(!refusal.message.contains("private words"));
}

#[test]
fn what_is_not_supported_is_refused_by_name() {
    assert_eq!(code(generate("nope")), "invalid_json");
    assert_eq!(code(generate("[]")), "invalid_json");
    assert_eq!(code(generate(r#"{"prompt":" "}"#)), "missing_prompt");
    assert_eq!(
        code(generate(r#"{"prompt":"p","model":3}"#)),
        "invalid_model"
    );
    assert_eq!(
        code(generate(r#"{"prompt":"p","stream":true}"#)),
        "unsupported_stream"
    );
    let edit = |content_type| {
        prepare(
            ImageEndpoint::Edits,
            content_type,
            br#"{"prompt":"p"}"#.to_vec(),
        )
    };
    assert!(edit(JSON).is_ok());
    for content_type in [
        None,
        Some("text/plain"),
        Some("multipart/form-data; boundary=x"),
    ] {
        assert_eq!(
            code(edit(content_type)),
            "unsupported_content_type",
            "{content_type:?}"
        );
    }
}
