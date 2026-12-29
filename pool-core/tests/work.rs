//! `pool_core::work`: declarations are records, never gates; advice follows the forecast's
//! recommended schedule; cost covers a body of work's whole fan-out.

use pool_core::js;
use pool_core::work::{self, Declaration};
use serde_json::{Value, json};

const HOUR: f64 = 3_600_000.0;

fn t(s: &str) -> f64 {
    js::date_parse_value(Some(&json!(s)))
}

fn now() -> f64 {
    t("2026-12-04T14:10:00Z")
}

/// A forecast shaped as `capacity-forecast/v1` publishes one on 2026-12-04: Codex in an
/// uncapped segment, then idle, then the natural pace; Claude with no schedule and a pace.
fn forecast() -> Value {
    json!({
        "format": "capacity-forecast/v1",
        "generatedAt": "2026-12-04T14:07:07.237Z",
        "staleAfter": "2026-12-04T14:22:07.237Z",
        "providers": {
            "codex": {
                "state": "spend",
                "demand": { "unitsPerHour": 0.57908 },
                "supply": { "naturalUnitsPerHour": 0.47619 },
                "pace": { "computedAt": "2026-12-04T14:07:07.237Z", "fullUse": null, "then": null },
                "guidance": { "recommended": { "segments": [
                    { "from": "2026-12-04T14:07:07.237Z", "until": "2026-12-04T19:07:07.237Z", "unitsPerHour": 47.61904761904761, "uncapped": true },
                    { "from": "2026-12-04T19:07:07.237Z", "until": "2026-12-11T15:07:07.237Z", "unitsPerHour": 0, "uncapped": false },
                    { "from": "2026-12-11T15:07:07.237Z", "until": "2027-01-02T08:07:07.237Z", "unitsPerHour": 0.47619047619047616, "uncapped": false }
                ] } }
            },
            "claude": {
                "state": "conserve",
                "demand": { "unitsPerHour": 0.2 },
                "supply": { "naturalUnitsPerHour": 0.41667 },
                "pace": { "computedAt": "2026-12-04T14:05:05Z", "fullUse": { "unitsPerHour": 0.30924 }, "then": null },
                "guidance": null
            }
        }
    })
}

fn declare(events: &mut Vec<Value>, input: Value, at: f64) -> Result<Declaration, String> {
    let e = work::event(&input, at)?;
    let d = work::preview(events, &e)?;
    events.push(e);
    Ok(d)
}

#[test]
fn writes_are_checked_but_never_refused_for_capacity() {
    assert!(work::event(&json!({ "id": "a", "colour": "red" }), now()).unwrap_err().contains("unknown field"));
    assert!(work::event(&json!({ "id": "a b" }), now()).is_err());
    assert!(work::event(&json!({ "id": "a", "provider": "gemini" }), now()).is_err());
    assert!(work::event(&json!({ "id": "a", "ended": false }), now()).is_err());
    assert!(work::event(&json!({ "project": "p" }), now()).unwrap_err().contains("id is required"));

    let mut log = Vec::new();
    // An undeclared id needs project, kind and provider.
    assert!(declare(&mut log, json!({ "id": "lane-1", "rootSid": "s1" }), now()).is_err());
    assert!(log.is_empty());
    // A declaration is accepted whatever the capacity: none is consulted.
    let d = declare(&mut log, json!({ "id": "lane-1", "project": "chase-sets", "kind": "implementation", "provider": "codex", "model": "gpt-6.2-sol", "effort": "high" }), now()).unwrap();
    assert_eq!(d.started_at, now());
    assert_eq!(d.root_sid, None);
    // Later writes upsert; ended is set once.
    let d = declare(&mut log, json!({ "id": "lane-1", "rootSid": "s1" }), now() + 60_000.0).unwrap();
    assert_eq!(d.root_sid.as_deref(), Some("s1"));
    assert_eq!(d.started_at, now());
    declare(&mut log, json!({ "id": "lane-1", "ended": true }), now() + HOUR).unwrap();
    let d = declare(&mut log, json!({ "id": "lane-1", "ended": true }), now() + 2.0 * HOUR).unwrap();
    assert_eq!(d.ended_at, Some(now() + HOUR));
    assert_eq!(work::declarations(&log).len(), 1);
}

/// A declaration may name the routing-table row it was routed by and a label for its routing
/// attempt; both are kept and shown.
#[test]
fn a_declaration_carries_its_routing_row_and_label() {
    assert!(work::event(&json!({ "id": "a", "row": "" }), now()).is_err());
    assert!(work::event(&json!({ "id": "a", "row": "x".repeat(17) }), now()).is_err());
    let mut log = Vec::new();
    let d = declare(&mut log, json!({ "id": "lane-2", "project": "corten", "kind": "review", "provider": "codex", "row": "11", "label": "review-pr-9" }), now()).unwrap();
    assert_eq!((d.row.as_deref(), d.label.as_deref()), (Some("11"), Some("review-pr-9")));
    let d = declare(&mut log, json!({ "id": "lane-2", "row": "12" }), now() + 60_000.0).unwrap();
    assert_eq!((d.row.as_deref(), d.label.as_deref()), (Some("12"), Some("review-pr-9")));
    let v = work::view(&d);
    assert_eq!((&v["row"], &v["label"]), (&json!("12"), &json!("review-pr-9")));
}

#[test]
fn an_uncapped_segment_advises_burn_without_a_rate() {
    let doc = work::build_advice(Some(&forecast()), None, &[], now());
    assert_eq!(doc["format"], "work-advice/v1");
    assert_eq!(doc["advisoryOnly"], true);
    let a = &doc["providers"]["codex"]["advice"];
    assert_eq!(a["mode"], "burn");
    assert_eq!(a["source"], "guidance");
    assert_eq!(a["targetUnitsPerHour"], Value::Null);
    assert_eq!(a["spareUnitsPerHour"], Value::Null);
    assert_eq!(a["ceilingUnitsPerHour"].as_f64(), Some(47.619048));
    assert_eq!(a["until"], "2026-12-04T19:07:07.237Z");
    assert_eq!(a["next"]["mode"], "idle");
    assert_eq!(a["next"]["until"], "2026-12-11T15:07:07.237Z");
    assert_eq!(a["observedUnitsPerHour"].as_f64(), Some(0.57908));
}

#[test]
fn idle_and_paced_segments_report_signed_spare() {
    let f = forecast();
    let idle = work::build_advice(Some(&with_stale_after(&f, "2026-12-05T00:00:00Z")), None, &[], t("2026-12-04T20:00:00Z"));
    let a = &idle["providers"]["codex"]["advice"];
    assert_eq!(a["mode"], "idle");
    assert_eq!(a["targetUnitsPerHour"].as_f64(), Some(0.0));
    assert_eq!(a["spareUnitsPerHour"].as_f64(), Some(-0.57908));

    let paced = work::build_advice(Some(&with_stale_after(&f, "2026-12-12T00:00:00Z")), None, &[], t("2026-12-11T16:00:00Z"));
    let a = &paced["providers"]["codex"]["advice"];
    assert_eq!(a["mode"], "pace");
    assert_eq!(a["targetUnitsPerHour"].as_f64(), Some(0.47619));
    assert_eq!(a["next"], Value::Null);
}

fn with_stale_after(f: &Value, at: &str) -> Value {
    let mut f = f.clone();
    f["staleAfter"] = json!(at);
    f
}

#[test]
fn without_a_schedule_the_fresh_pace_is_the_target_then_the_natural_rate() {
    let doc = work::build_advice(Some(&forecast()), None, &[], now());
    let a = &doc["providers"]["claude"]["advice"];
    assert_eq!(a["mode"], "pace");
    assert_eq!(a["source"], "pace");
    assert_eq!(a["targetUnitsPerHour"].as_f64(), Some(0.30924));
    assert_eq!(a["spareUnitsPerHour"].as_f64(), Some(0.10924));

    let mut f = forecast();
    f["providers"]["claude"]["pace"]["computedAt"] = json!("2026-12-04T13:00:00Z");
    let doc = work::build_advice(Some(&f), None, &[], now());
    let a = &doc["providers"]["claude"]["advice"];
    assert_eq!(a["source"], "natural");
    assert_eq!(a["targetUnitsPerHour"].as_f64(), Some(0.41667));
}

#[test]
fn missing_or_stale_data_is_unknown_not_spare() {
    let doc = work::build_advice(None, None, &[], now());
    assert_eq!(doc["providers"]["codex"]["advice"]["mode"], "unknown");
    assert_eq!(doc["providers"]["codex"]["advice"]["reason"], "NO_FORECAST");
    let doc = work::build_advice(Some(&forecast()), None, &[], t("2026-12-04T15:00:00Z"));
    assert_eq!(doc["providers"]["codex"]["advice"]["reason"], "FORECAST_STALE");
    assert_eq!(doc["providers"]["codex"]["advice"]["spareUnitsPerHour"], Value::Null);
    let mut f = forecast();
    f["providers"]["claude"]["stale"] = json!(true);
    let doc = work::build_advice(Some(&f), None, &[], now());
    assert_eq!(doc["providers"]["claude"]["advice"]["mode"], "unknown");
}

fn session(sid: &str, root: &str, provider: &str, units: Value, first: &str, last: &str) -> Value {
    json!({ "sid": sid, "psid": if sid == root { Value::Null } else { json!(root) }, "rootSid": root, "provider": provider,
        "firstAt": first, "lastAt": last, "quotaUnits": units })
}

/// A benchmark that fans out under one Claude root and one Codex root, beside undeclared work.
fn usage() -> Value {
    json!({
        "format": "session-usage/v1",
        "generatedAt": "2026-12-04T14:00:00Z",
        "from": "2026-11-20T14:00:00Z",
        "sessions": [
            // Codex: subagents share the root's session id; one session carries all of it.
            session("bench", "bench", "codex", json!(6.0), "2026-12-04T08:00:00Z", "2026-12-04T10:00:00Z"),
            session("lane-a", "lane-a", "codex", json!(0.5), "2026-12-04T09:00:00Z", "2026-12-04T10:00:00Z"),
            session("lane-b", "lane-b", "codex", json!(1.5), "2026-12-04T10:00:00Z", "2026-12-04T11:00:00Z"),
            session("someone", "someone", "codex", json!(4.0), "2026-12-04T09:00:00Z", "2026-12-04T13:00:00Z"),
            session("unmeasured", "unmeasured", "codex", Value::Null, "2026-12-04T09:00:00Z", "2026-12-04T13:00:00Z"),
            // Claude: subagents are sessions of their own that name the root.
            session("c-root", "c-root", "claude", json!(1.0), "2026-12-04T08:00:00Z", "2026-12-04T09:00:00Z"),
            session("c-sub-1", "c-root", "claude", json!(2.0), "2026-12-04T08:10:00Z", "2026-12-04T08:50:00Z"),
            session("c-sub-2", "c-root", "claude", json!(3.0), "2026-12-04T08:20:00Z", "2026-12-04T08:55:00Z")
        ]
    })
}

fn declared() -> Vec<Declaration> {
    let mut log = Vec::new();
    let at = t;
    for (id, project, kind, provider, root, start, end) in [
        ("bench-1", "corten", "benchmark", "codex", "bench", "2026-12-04T08:00:00Z", "2026-12-04T10:00:00Z"),
        ("lane-a", "chase-sets", "implementation", "codex", "lane-a", "2026-12-04T09:00:00Z", "2026-12-04T10:00:00Z"),
        ("lane-b", "chase-sets", "implementation", "codex", "lane-b", "2026-12-04T10:00:00Z", "2026-12-04T11:00:00Z"),
        ("c-1", "corten", "benchmark", "claude", "c-root", "2026-12-04T08:00:00Z", "2026-12-04T09:00:00Z"),
    ] {
        declare(&mut log, json!({ "id": id, "project": project, "kind": kind, "provider": provider, "rootSid": root }), at(start)).unwrap();
        declare(&mut log, json!({ "id": id, "ended": true }), at(end)).unwrap();
    }
    // Running: one the report has seen nothing of yet, one of an unmeasured kind.
    declare(&mut log, json!({ "id": "lane-c", "project": "chase-sets", "kind": "implementation", "provider": "codex", "rootSid": "lane-c" }), at("2026-12-04T14:05:00Z")).unwrap();
    declare(&mut log, json!({ "id": "plan-1", "project": "chase-sets", "kind": "planning", "provider": "codex" }), at("2026-12-04T14:06:00Z")).unwrap();
    // Abandoned without an end: not running after two quiet hours.
    declare(&mut log, json!({ "id": "lost", "project": "chase-sets", "kind": "planning", "provider": "codex" }), at("2026-12-04T09:00:00Z")).unwrap();
    work::declarations(&log)
}

#[test]
fn cost_covers_the_whole_fan_out_and_other_projects_count_as_observed_use() {
    let doc = work::build_advice(Some(&forecast()), Some(&usage()), &declared(), now());
    let codex = &doc["providers"]["codex"];
    let costs = codex["costs"].as_array().unwrap();
    let find = |p: &str, k: &str| costs.iter().find(|c| c["project"] == p && c["kind"] == k).unwrap();
    // The benchmark's fan-out is one body of work: 6 units over 2 hours.
    let bench = find("corten", "benchmark");
    assert_eq!(bench["samples"], 1);
    assert_eq!(bench["unitsPerHour"].as_f64(), Some(3.0));
    // Two lanes: 0.5/h and 1.5/h; median 1.0.
    let lane = find("chase-sets", "implementation");
    assert_eq!(lane["samples"], 2);
    assert_eq!(lane["unitsPerHour"].as_f64(), Some(1.0));
    assert_eq!(lane["fitsInSpare"], Value::Null, "burn has no rate to divide");
    // Claude subagents roll up to their root: 1 + 2 + 3 units in one hour.
    let c = &doc["providers"]["claude"]["costs"][0];
    assert_eq!(c["unitsPerHour"].as_f64(), Some(6.0));

    let attribution = &codex["attribution"];
    assert_eq!(attribution["byProject"]["corten"].as_f64(), Some(6.0));
    assert_eq!(attribution["byProject"]["chase-sets"].as_f64(), Some(2.0));
    assert_eq!(attribution["undeclaredUnits"].as_f64(), Some(4.0));
    assert_eq!(attribution["unmeasuredRoots"], 1);

    let running: Vec<&str> = codex["running"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(running, ["lane-c", "plan-1"]);
    assert_eq!(codex["advice"]["pendingUnitsPerHour"].as_f64(), Some(1.0));
    assert_eq!(codex["advice"]["pendingUnknown"], 1);
}

#[test]
fn spare_subtracts_pending_work_and_fits_by_measured_cost() {
    // The same work, ten days later in the natural pace segment, with fresh inputs.
    let mut f = with_stale_after(&forecast(), "2026-12-12T00:00:00Z");
    f["providers"]["codex"]["demand"]["unitsPerHour"] = json!(0.1);
    let later = t("2026-12-11T16:00:00Z");
    let mut log = Vec::new();
    declare(&mut log, json!({ "id": "x", "project": "chase-sets", "kind": "implementation", "provider": "codex", "rootSid": "lane-a" }), t("2026-12-04T09:00:00Z")).unwrap();
    declare(&mut log, json!({ "id": "x", "ended": true }), t("2026-12-04T10:00:00Z")).unwrap();
    declare(&mut log, json!({ "id": "y", "project": "chase-sets", "kind": "review", "provider": "codex" }), later - 60_000.0).unwrap();
    let doc = work::build_advice(Some(&f), Some(&usage()), &work::declarations(&log), later);
    let a = &doc["providers"]["codex"]["advice"];
    assert_eq!(a["mode"], "pace");
    // 0.47619 target - 0.1 observed - 0 known pending (review has no samples yet).
    assert_eq!(a["spareUnitsPerHour"].as_f64(), Some(0.37619));
    assert_eq!(a["pendingUnknown"], 1);
    let lane = &doc["providers"]["codex"]["costs"][0];
    assert_eq!(lane["unitsPerHour"].as_f64(), Some(0.5));
    assert_eq!(lane["fitsInSpare"], 0);
}

fn assert_work_cost_excludes_unproven_span(case: &str, first: Value, last: Value) {
    let start = "2026-12-04T08:00:00Z";
    let end = "2026-12-04T09:00:00Z";
    let mut log = Vec::new();
    for (id, root) in [("done", "parent"), ("pending", "unseen")] {
        let at = if id == "done" { t(start) } else { now() - 60_000.0 };
        declare(&mut log, json!({ "id": id, "rootSid": root, "project": "example-project",
            "kind": "render", "provider": "claude" }), at).unwrap();
    }
    declare(&mut log, json!({ "id": "done", "ended": true }), t(end)).unwrap();
    let mut child = session("child", "parent", "claude", json!(4.0), start, end);
    child["firstAt"] = first;
    child["lastAt"] = last;
    let mut u = usage();
    u["sessions"] = json!([session("parent", "parent", "claude", json!(0.5), start, end), child]);
    let doc = work::build_advice(Some(&forecast()), Some(&u), &work::declarations(&log), now());
    let claude = &doc["providers"]["claude"];
    assert_eq!(claude["costs"], json!([]), "{case}");
    assert_eq!(claude["rootOutsideRunSamplesExcluded"], 1);
    assert_eq!(claude["advice"]["pendingUnestimated"], 1);
    assert_eq!(claude["advice"]["conservativeSpareUnitsPerHour"], Value::Null);
    assert_eq!(claude["advice"]["observedUnitsPerHour"], 0.2);
    assert_eq!(claude["attribution"]["byProject"]["example-project"], 4.5);
}

#[test]
fn work_cost_rejects_usage_outside_the_declaration_even_within_fifteen_minutes() {
    assert_work_cost_excludes_unproven_span("before start", json!("2026-12-04T07:59:59Z"), json!("2026-12-04T08:30:00Z"));
    assert_work_cost_excludes_unproven_span("after end", json!("2026-12-04T08:30:00Z"), json!("2026-12-04T09:00:01Z"));
}

#[test]
fn work_cost_rejects_invalid_child_bounds_even_with_a_valid_parent() {
    assert_work_cost_excludes_unproven_span("missing start", Value::Null, json!("2026-12-04T08:30:00Z"));
    assert_work_cost_excludes_unproven_span("invalid end", json!("2026-12-04T08:30:00Z"), json!("invalid"));
    assert_work_cost_excludes_unproven_span("reversed bounds", json!("2026-12-04T08:30:01Z"), json!("2026-12-04T08:30:00Z"));
}

/// Unseen running work with no measured cost of its own is counted in the conservative spare
/// at the costliest measured kind with its model and effort, else the costliest on the provider.
/// A root several declarations share gives no cost sample, and a root that is the other
/// provider's is flagged.
#[test]
fn conservative_spare_counts_unpriced_work_and_shared_roots_give_no_sample() {
    let mut f = with_stale_after(&forecast(), "2026-12-12T00:00:00Z");
    f["providers"]["codex"]["demand"]["unitsPerHour"] = json!(0.1);
    let later = t("2026-12-11T16:00:00Z");
    let mut log = Vec::new();
    let ended = |log: &mut Vec<Value>, id: &str, kind: &str, root: &str, start: &str, end: &str| {
        declare(log, json!({ "id": id, "project": "chase-sets", "kind": kind, "provider": "codex", "model": "gpt-6.2-sol", "effort": "high", "rootSid": root }), t(start)).unwrap();
        declare(log, json!({ "id": id, "ended": true }), t(end)).unwrap();
    };
    ended(&mut log, "x", "implementation", "lane-a", "2026-12-04T09:00:00Z", "2026-12-04T10:00:00Z");
    ended(&mut log, "z", "review", "lane-b", "2026-12-04T10:00:00Z", "2026-12-04T11:00:00Z");
    // One thread reused for two tasks: its 6 units cannot be charged to either.
    ended(&mut log, "s1", "benchmark", "bench", "2026-12-04T08:00:00Z", "2026-12-04T08:30:00Z");
    ended(&mut log, "s2", "benchmark", "bench", "2026-12-04T09:00:00Z", "2026-12-04T10:00:00Z");
    // Running and unseen, with no samples of their own kind.
    declare(&mut log, json!({ "id": "y", "project": "corten", "kind": "optimization", "provider": "codex", "model": "gpt-6.2-sol", "effort": "high" }), later - 60_000.0).unwrap();
    declare(&mut log, json!({ "id": "w", "project": "corten", "kind": "planning", "provider": "codex", "model": "gpt-6.2-astra", "effort": "low", "rootSid": "c-root" }), later - 60_000.0).unwrap();
    let doc = work::build_advice(Some(&f), Some(&usage()), &work::declarations(&log), later);
    let codex = &doc["providers"]["codex"];
    let a = &codex["advice"];
    assert_eq!(codex["sharedRootSamplesExcluded"], 2);
    let kinds: Vec<&str> = codex["costs"].as_array().unwrap().iter().map(|c| c["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["implementation", "review"]);
    // Spare as before: nothing unseen has a measured cost of its own.
    assert_eq!(a["spareUnitsPerHour"].as_f64(), Some(0.37619));
    assert_eq!(a["pendingUnknown"], 2);
    // y: the costliest sol/high kind (review, 1.5/h); w: no astra/low samples, so the costliest
    // kind on the provider (1.5/h).
    assert_eq!(a["pendingEstimatedUnitsPerHour"].as_f64(), Some(3.0));
    assert_eq!(a["pendingUnestimated"], 0);
    assert_eq!(a["conservativeSpareUnitsPerHour"].as_f64(), Some(-2.62381));
    let running = codex["running"].as_array().unwrap();
    let by_id = |id: &str| running.iter().find(|r| r["id"] == id).unwrap();
    assert_eq!(by_id("y")["estimateBasis"], "model-effort-max");
    assert_eq!(by_id("y")["rootProvider"], Value::Null);
    assert_eq!(by_id("w")["estimateBasis"], "provider-max");
    assert_eq!(by_id("w")["estimatedUnitsPerHour"].as_f64(), Some(1.5));
    // Its root is a Claude session's; the report predates the lane, so it is still unseen.
    assert_eq!(by_id("w")["rootProvider"], "claude");
    assert_eq!(by_id("w")["usageSeen"], false);
    assert_eq!(codex["costs"][0]["fitsInSpare"], 0);
    assert_eq!(codex["costs"][0]["fitsInConservativeSpare"], 0);

    // With nothing measured on the provider, unpriced work leaves the conservative spare unknown.
    let mut log = Vec::new();
    declare(&mut log, json!({ "id": "y", "project": "corten", "kind": "optimization", "provider": "codex" }), later - 60_000.0).unwrap();
    let doc = work::build_advice(Some(&f), Some(&usage()), &work::declarations(&log), later);
    let a = &doc["providers"]["codex"]["advice"];
    assert_eq!(a["pendingUnestimated"], 1);
    assert_eq!(a["spareUnitsPerHour"].as_f64(), Some(0.37619));
    assert_eq!(a["conservativeSpareUnitsPerHour"], Value::Null);
}

/// Running work is charged to the provider serving its model, as the registry says, whatever
/// provider it declares; an unknown model stays with the declared provider.
#[test]
fn running_work_is_charged_to_its_models_provider() {
    let mut log = Vec::new();
    declare(&mut log, json!({ "id": "codex-on-opus", "project": "corten", "kind": "review", "provider": "codex", "model": "claude-opus-5-5", "effort": "high" }), now() - 60_000.0).unwrap();
    declare(&mut log, json!({ "id": "unknown-model", "project": "corten", "kind": "review", "provider": "codex", "model": "someone-else-1" }), now() - 60_000.0).unwrap();
    let registry = json!({ "models": { "claude-opus-5-5": { "provider": "claude" }, "gpt-6.2-sol": { "provider": "codex" } } });
    let doc = work::build_advice_with(Some(&forecast()), Some(&usage()), Some(&registry), &work::declarations(&log), now());
    let ids = |p: &str| doc["providers"][p]["running"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(ids("claude"), ["codex-on-opus"]);
    assert_eq!(ids("codex"), ["unknown-model"]);
    assert_eq!(doc["providers"]["claude"]["advice"]["pendingUnknown"], 1);
    // Without the registry, the declared provider is all there is to go on.
    let doc = work::build_advice(Some(&forecast()), Some(&usage()), &work::declarations(&log), now());
    assert_eq!(doc["providers"]["codex"]["running"].as_array().unwrap().len(), 2);
}

/// Lanes start from either provider's client: a Codex lane whose root is a Claude session is
/// measured under Claude, and is seen once the report has run since it started.
#[test]
fn a_root_under_the_other_provider_is_measured_there() {
    let mut log = Vec::new();
    declare(&mut log, json!({ "id": "cross", "project": "corten", "kind": "optimization", "provider": "codex", "model": "gpt-6.2-astra", "effort": "high", "rootSid": "c-root" }), t("2026-12-04T08:00:00Z")).unwrap();
    declare(&mut log, json!({ "id": "cross", "ended": true }), t("2026-12-04T09:00:00Z")).unwrap();
    declare(&mut log, json!({ "id": "live", "project": "corten", "kind": "review", "provider": "codex", "rootSid": "c-root-2" }), t("2026-12-04T13:00:00Z")).unwrap();
    // Declared from a session active for hours either side of it: that session's usage is not
    // this run's, so it gives no sample.
    declare(&mut log, json!({ "id": "from-coordinator", "project": "corten", "kind": "audit", "provider": "codex", "rootSid": "someone" }), t("2026-12-04T11:00:00Z")).unwrap();
    declare(&mut log, json!({ "id": "from-coordinator", "ended": true }), t("2026-12-04T12:00:00Z")).unwrap();
    let mut u = usage();
    u["sessions"].as_array_mut().unwrap().push(session("c-root-2", "c-root-2", "claude", json!(0.25), "2026-12-04T13:00:00Z", "2026-12-04T13:30:00Z"));
    let doc = work::build_advice(Some(&forecast()), Some(&u), &work::declarations(&log), now());
    // The sample is Claude's: 6 Claude units over the hour, none under Codex.
    let claude_costs = doc["providers"]["claude"]["costs"].as_array().unwrap();
    assert_eq!(claude_costs.len(), 1);
    assert_eq!(claude_costs[0]["kind"], "optimization");
    assert_eq!(claude_costs[0]["unitsPerHour"].as_f64(), Some(6.0));
    assert!(doc["providers"]["codex"]["costs"].as_array().unwrap().is_empty());
    assert_eq!(doc["providers"]["codex"]["rootOutsideRunSamplesExcluded"], 1);
    assert_eq!(doc["providers"]["claude"]["attribution"]["byProject"]["corten"].as_f64(), Some(6.25));
    // The running lane is listed under the provider it declared, seen through its Claude root.
    let live = &doc["providers"]["codex"]["running"][0];
    assert_eq!((live["id"].as_str(), &live["usageSeen"], &live["rootProvider"]), (Some("live"), &json!(true), &json!("claude")));
    assert_eq!(live["unitsSoFar"].as_f64(), Some(0.25));
    assert_eq!(doc["providers"]["codex"]["advice"]["pendingUnknown"], 0);
}

fn priced(sid: &str, psid: Option<&str>, provider: &str, model: &str, usd: f64, units: f64, first: &str) -> Value {
    json!({ "sid": sid, "psid": psid, "rootSid": sid, "provider": provider, "client": "claude-cli",
        "firstAt": first, "lastAt": "2026-12-04T13:00:00Z", "apiEquivalentUsd": usd,
        "usdByModel": { model: usd }, "quotaUnits": units })
}

/// Roles come from the pool's own records: the orchestrator is the session with subagents, and
/// each subagent takes the kind its orchestrator declared just before starting it, on either
/// provider, preferring a declaration of the model that served it.
#[test]
fn roles_split_orchestration_from_the_work_its_subagents_did() {
    let u = json!({
        "format": "session-usage/v1", "generatedAt": "2026-12-04T14:00:00Z", "from": "2026-11-20T14:00:00Z",
        "sessions": [
            priced("orch", None, "claude", "claude-opus-5-5", 10.0, 1.0, "2026-12-04T08:00:00Z"),
            priced("impl", Some("orch"), "claude", "claude-fable-5-2", 20.0, 2.0, "2026-12-04T08:10:03Z"),
            // Served by Codex, so the session report's rootSid is its own; psid still names orch.
            priced("rev", Some("orch"), "codex", "gpt-6.2-sol", 5.0, 0.5, "2026-12-04T08:20:05Z"),
            // Declared 20 seconds after it started.
            priced("measure", Some("orch"), "claude", "claude-opus-5-5", 3.0, 0.3, "2026-12-04T09:00:00Z"),
            // A subagent of a subagent, declared under the orchestrator.
            priced("nested", Some("impl"), "claude", "claude-fable-5-2", 1.0, 0.1, "2026-12-04T08:30:00Z"),
            priced("stray", Some("orch"), "claude", "claude-fable-5-2", 2.0, 0.2, "2026-12-04T12:00:00Z"),
            // Codex threads: subagents share the session, so several kinds cannot be split.
            priced("lane", None, "codex", "gpt-6.2-sol", 7.0, 0.7, "2026-12-04T09:00:00Z"),
            priced("lane-2", None, "codex", "gpt-6.2-sol", 4.0, 0.4, "2026-12-04T09:00:00Z"),
            priced("solo", None, "claude", "claude-opus-5-5", 6.0, 0.6, "2026-12-04T09:00:00Z"),
        ]
    });
    let mut log = Vec::new();
    let mut put = |input: Value, at: &str| { declare(&mut log, input, t(at)).unwrap(); };
    put(json!({ "id": "coord", "project": "corten", "kind": "coordination", "provider": "claude", "rootSid": "orch" }), "2026-12-04T08:00:00Z");
    put(json!({ "id": "i1", "project": "corten", "kind": "implementation", "provider": "claude", "model": "claude-fable-5-2", "rootSid": "orch" }), "2026-12-04T08:10:00Z");
    put(json!({ "id": "r1", "project": "corten", "kind": "independent-review", "provider": "codex", "model": "gpt-6.2-sol", "rootSid": "orch" }), "2026-12-04T08:20:00Z");
    // Nearer in time, but declared for another model: the review still wins.
    put(json!({ "id": "b1", "project": "corten", "kind": "benchmark", "provider": "claude", "model": "claude-opus-5-5", "rootSid": "orch" }), "2026-12-04T08:20:04Z");
    put(json!({ "id": "f1", "project": "corten", "kind": "fix-lane", "provider": "claude", "rootSid": "orch" }), "2026-12-04T08:29:58Z");
    put(json!({ "id": "m1", "project": "corten", "kind": "measurement", "provider": "claude", "rootSid": "orch" }), "2026-12-04T09:00:20Z");
    put(json!({ "id": "l1", "project": "chase-sets", "kind": "product-lane", "provider": "codex", "rootSid": "lane" }), "2026-12-04T09:00:00Z");
    put(json!({ "id": "l2", "project": "chase-sets", "kind": "review", "provider": "codex", "rootSid": "lane" }), "2026-12-04T10:00:00Z");
    put(json!({ "id": "l3", "project": "chase-sets", "kind": "product-lane", "provider": "codex", "rootSid": "lane-2" }), "2026-12-04T09:00:00Z");
    let doc = work::build_advice(Some(&forecast()), Some(&u), &work::declarations(&log), now());
    let roles = &doc["roles"];
    let usd = |r: &str| roles["byRole"][r]["apiEquivalentUsd"].as_f64().unwrap();
    assert_eq!(usd("orchestrator"), 10.0);
    assert_eq!(usd("implementation"), 20.0 + 1.0 + 4.0);
    assert_eq!(usd("review"), 5.0);
    assert_eq!(usd("research"), 3.0);
    assert_eq!(usd("unmatched"), 2.0);
    assert_eq!(usd("mixed"), 7.0);
    assert_eq!(usd("undeclared"), 6.0);
    assert_eq!(usd("other"), 0.0);
    assert_eq!(roles["byRole"]["review"]["units"]["codex"].as_f64(), Some(0.5));
    assert_eq!(roles["byRole"]["implementation"]["units"]["claude"].as_f64(), Some(2.1));

    let kinds = roles["byKind"].as_array().unwrap();
    let kind = |k: &str| kinds.iter().find(|x| x["kind"] == k).map(|x| (x["role"].as_str().unwrap(), x["apiEquivalentUsd"].as_f64().unwrap()));
    assert_eq!(kind("independent-review"), Some(("review", 5.0)));
    assert_eq!(kind("fix-lane"), Some(("implementation", 1.0)));
    assert_eq!(kind("product-lane"), Some(("implementation", 4.0)), "a mixed thread is not listed under one kind");
    assert_eq!(kind("benchmark"), None);
    assert_eq!(kinds[0]["kind"], "implementation", "costliest first");

    let o = roles["orchestrators"].as_array().unwrap();
    assert_eq!(o.len(), 1);
    assert_eq!((o[0]["sid"].as_str(), o[0]["subagents"].as_u64(), o[0]["apiEquivalentUsd"].as_f64()), (Some("orch"), Some(5), Some(41.0)));
    assert_eq!(o[0]["byRole"]["review"]["apiEquivalentUsd"].as_f64(), Some(5.0));
    assert!(o[0]["byRole"].get("undeclared").is_none());
}

#[test]
fn a_kinds_role_comes_from_its_words() {
    use pool_core::roles::role_of_kind;
    for (kind, role) in [
        ("review", "review"), ("security-review", "review"), ("benchmark-repair-review", "review"), ("verification", "review"),
        ("coordination", "orchestrator"),
        ("benchmark", "research"), ("measurement", "research"), ("experiment", "research"), ("triage", "research"),
        ("implementation", "implementation"), ("fix-lane", "implementation"), ("controller-lane", "implementation"),
        ("product-lane", "implementation"), ("prototype", "implementation"), ("debug", "implementation"),
        ("docs", "other"), ("writeup", "other"), ("design", "other"),
    ] {
        assert_eq!(role_of_kind(kind), role, "{kind}");
    }
}

/// Usage under a thread that several declarations name cannot say which of them still runs.
#[test]
fn an_old_declaration_on_a_shared_thread_stops_counting_as_running() {
    let at = t("2026-12-06T10:00:00Z");
    let mut log = Vec::new();
    for (id, root, start) in [
        ("old", "thread", "2026-12-04T09:00:00Z"),
        ("today", "thread", "2026-12-06T01:00:00Z"),
        ("own-thread", "lane", "2026-12-04T09:00:00Z"),
    ] {
        declare(&mut log, json!({ "id": id, "project": "chase-sets", "kind": "lane", "provider": "codex", "rootSid": root }), t(start)).unwrap();
    }
    let usage = json!({ "format": "session-usage/v1", "generatedAt": "2026-12-06T09:55:00Z", "from": "2026-11-22T09:55:00Z", "sessions": [
        session("thread", "thread", "codex", json!(6.0), "2026-12-04T08:00:00Z", "2026-12-06T09:54:00Z"),
        session("lane", "lane", "codex", json!(1.0), "2026-12-04T09:00:00Z", "2026-12-06T09:54:00Z"),
    ] });
    let doc = work::build_advice(None, Some(&usage), &work::declarations(&log), at);
    let running: Vec<&str> = doc["providers"]["codex"]["running"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(running, ["today", "own-thread"]);
}
