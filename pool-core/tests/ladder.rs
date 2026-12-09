//! `buildLadders` against every call the retired JavaScript's routing-ladder tests made, as
//! recorded in `golden/outputs/ladders/cases.json`: the document as published
//! (`JSON.stringify`, digest included) byte for byte, or the same error.

mod common;

use common::{diff, golden};
use pool_core::{js, ladder};

#[test]
fn every_ladder_call_in_agent_pools_tests_matches() {
    let doc = golden("ladders/cases.json");
    let cases = doc["cases"].as_array().expect("cases");
    assert!(cases.len() >= 30, "recorded {} calls", cases.len());
    replay(cases);
}

fn replay(cases: &[serde_json::Value]) {
    let mut failures = Vec::new();
    for (i, case) in cases.iter().enumerate() {
        let at = case["at"].as_str().unwrap_or("?");
        let now = case["now"].as_f64().unwrap_or(f64::NAN);
        let got = ladder::build_ladders(&case["inputs"], now);
        match (case.get("output"), case.get("error"), got) {
            (Some(want), _, Ok(got)) => {
                if js::stringify(want) != js::stringify(&got) {
                    let why = diff("$", want, &got).unwrap_or_else(|| "same values, different text (key order or number form)".into());
                    failures.push(format!("case {i} ({at}): {why}"));
                }
            }
            (_, Some(want), Err(got)) if want.as_str() == Some(got.as_str()) => {}
            (_, want, got) => failures.push(format!("case {i} ({at}): expected error {want:?}, got {:?}", got.map(|_| "a document"))),
        }
    }
    assert!(failures.is_empty(), "{} of {} differ:\n{}", failures.len(), cases.len(), failures.join("\n"));
}
