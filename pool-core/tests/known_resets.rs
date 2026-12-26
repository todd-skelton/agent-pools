//! Announced provider-wide resets in the forecast, its advice and the banked-reset automation.

use pool_core::forecast::{self, known::KnownReset, ForecastConfig, HOUR};
use pool_core::refresh::{lifecycle::reset_expected, CyclePolicy};
use pool_core::{js, resets, work};
use serde_json::{json, Value};

const IDS: [&str; 4] = ["a-pro.json", "b-pro.json", "c-pro.json", "d-pro.json"];

fn now() -> f64 { js::date_parse("2026-12-26T01:20:00Z").unwrap() }

fn known(at: f64) -> KnownReset {
    KnownReset { id: "codex@x".into(), provider: "codex".into(), at, added_at: now() - HOUR, note: None }
}

fn config(resets: Vec<KnownReset>) -> ForecastConfig {
    ForecastConfig { mode: "active".into(), known_resets: resets, ..Default::default() }
}

/// Four Codex accounts, all with a running week, and one Claude account.
fn accounts(used: f64, credits: &[f64]) -> Vec<Value> {
    let mut out: Vec<Value> = IDS.iter().map(|id| json!({
        "id": id, "provider": "codex", "status": if used < 100.0 { "available" } else { "exhausted" }, "routingStatus": "ready", "creditsKnown": true,
        "remaining": 100.0 - used, "creditCount": credits.len(), "credits": credits.iter().map(|t| json!({ "id": format!("{id}-{t}"), "expiresAt": js::iso(*t) })).collect::<Vec<_>>(),
        "quotaWindows": [{ "id": "codex:primary_window", "common": true, "used": used, "durationSeconds": 604800, "resetAt": now() + 164.0 * HOUR }]
    })).collect();
    out.push(json!({ "id": "claude.json", "provider": "claude", "status": "available", "quotaWindows": [
        { "id": "limit:1", "common": true, "scope": "All models", "durationSeconds": 604800, "used": 40, "resetAt": now() + 55.0 * HOUR }] }));
    out
}

fn sample(id: &str, at: f64, used: f64, reset: f64) -> Value {
    json!({ "provider": "codex", "accountId": id, "window": "codex:primary_window", "common": true, "durationSeconds": 604800, "at": js::iso(at), "used": used, "resetAt": reset })
}

/// A week of steady use, `percent` an hour on the first account, for both providers.
fn history(percent: f64) -> Vec<Value> {
    (0..160).flat_map(|i| {
        let at = now() - f64::from(160 - i) * HOUR;
        let used = (f64::from(i) * percent) % 100.0;
        let week = (f64::from(i) * percent / 100.0).floor();
        [sample(IDS[0], at, used, now() + (week - 400.0) * HOUR * 2.0),
         json!({ "provider": "claude", "accountId": "claude.json", "window": "limit:1", "common": true, "durationSeconds": 604800, "at": js::iso(at), "used": f64::from(i) * 0.2, "resetAt": now() + 55.0 * HOUR })]
    }).collect()
}

fn build(accounts: &[Value], samples: &[Value], resets: Vec<KnownReset>) -> Value {
    forecast::build_guided_forecast(accounts, samples, &config(resets), now(), None, &[], true)
}

fn advice(doc: &Value) -> Value {
    work::build_advice(Some(doc), None, &[], now())["providers"]["codex"]["advice"].clone()
}

#[test]
fn quota_is_burned_until_a_near_reset_and_paced_without_one() {
    let (accounts, samples, at) = (accounts(0.0, &[]), history(0.8), now() + 22.0 * HOUR + 40.0 * 60000.0);
    let without = build(&accounts, &samples, vec![]);
    let a = advice(&without);
    assert_eq!((&a["mode"], &a["knownResetAt"]), (&json!("pace"), &Value::Null), "{a}");
    assert_ne!(without["balance"]["reason"], "known-codex-reset");
    assert!(without["providers"]["codex"].get("knownResets").is_none());

    let doc = build(&accounts, &samples, vec![known(at)]);
    let f = &doc["providers"]["codex"];
    let a = advice(&doc);
    assert_eq!(a["mode"], "burn", "{a}");
    assert_eq!(a["until"], js::iso(at), "to the minute, not the simulation's hour");
    assert_eq!(a["knownResetAt"], js::iso(at));
    assert_eq!(a["next"]["mode"], "pace", "the fresh quota is paced again");
    assert_eq!(f["state"], "spend", "{}", f["projection"]);
    assert_eq!(f["knownResets"][0]["status"], "ahead");
    assert_eq!((&doc["balance"]["toward"], &doc["balance"]["steps"], &doc["balance"]["reason"]), (&json!("codex"), &json!(4), &json!("known-codex-reset")));
    assert_eq!(doc["decisionDigest"], js::digest(&doc["decision"]));
    // All four accounts' quota before the reset and all four after it.
    let (before, after) = (&without["providers"]["codex"]["guidance"]["recommended"], &f["guidance"]["recommended"]);
    assert!(after["deliveredUnits"].as_f64().unwrap() > before["deliveredUnits"].as_f64().unwrap() + 3.0, "{after}");

    // The next build ramps from the ordinary balance, not from the override.
    let next = forecast::build_guided_forecast(&accounts, &samples, &config(vec![]), now() + 60000.0, Some(&doc), &[], true);
    assert!(next["balance"]["steps"].as_f64().unwrap() <= 2.0, "{}", next["balance"]);
}

#[test]
fn a_distant_reset_that_ordinary_use_reaches_is_not_burned_for() {
    let doc = build(&accounts(90.0, &[]), &history(2.0), vec![known(now() + 100.0 * HOUR)]);
    assert_ne!(advice(&doc)["mode"], "burn", "{}", advice(&doc));
    // The same distance with everything left is more than ordinary use takes.
    let doc = build(&accounts(0.0, &[]), &history(2.0), vec![known(now() + 100.0 * HOUR)]);
    assert_eq!(advice(&doc)["mode"], "burn");
}

#[test]
fn running_out_just_before_the_reset_does_not_call_for_saving() {
    let (accounts, samples) = (accounts(95.0, &[]), history(2.0));
    assert_eq!(build(&accounts, &samples, vec![])["providers"]["codex"]["state"], "conserve");
    let doc = build(&accounts, &samples, vec![known(now() + 20.0 * HOUR)]);
    assert!(doc["providers"]["codex"]["projection"]["outageHours"].as_f64().unwrap() > 0.0);
    assert_ne!(doc["providers"]["codex"]["state"], "conserve");
}

#[test]
fn nothing_left_is_not_burned() {
    let doc = build(&accounts(100.0, &[]), &history(0.8), vec![known(now() + 20.0 * HOUR)]);
    assert_ne!(advice(&doc)["mode"], "burn");
    assert_eq!(doc["providers"]["codex"]["state"], "conserve");
    assert_ne!(doc["balance"]["reason"], "known-codex-reset");
}

/// As OpenAI's reset of 2026-12-25 read: every week starts again in one reading.
#[test]
fn a_reset_that_lands_early_ends_the_burn() {
    let at = now() + 3.0 * HOUR;
    let old = now() + 50.0 * HOUR;
    let reading = |t: f64, restarted: usize| IDS.iter().enumerate().map(|(i, id)| {
        if i < restarted { sample(id, t, 0.0, t + 168.0 * HOUR) } else { sample(id, t, 48.0, old) }
    }).collect::<Vec<_>>();
    let status = |restarted: usize| {
        let mut samples = history(0.8);
        samples.extend(reading(now() - 0.9 * HOUR, 0));
        samples.extend(reading(now() - 0.1 * HOUR, restarted));
        let doc = build(&accounts(0.0, &[]), &samples, vec![known(at)]);
        (doc["providers"]["codex"]["knownResets"][0].clone(), advice(&doc))
    };
    let (row, a) = status(4);
    assert_eq!(row["status"], "landed", "{row}");
    assert_eq!(row["landedAt"], js::iso(now() - 0.1 * HOUR));
    assert_ne!(a["mode"], "burn");
    assert_eq!(a["knownResetAt"], Value::Null);
    // One account starting again is its own banked reset.
    let (row, a) = status(1);
    assert_eq!(row["status"], "ahead", "{row}");
    assert_eq!(a["mode"], "burn");
}

#[test]
fn a_banked_reset_that_outlives_the_free_one_is_not_spent_just_before_it() {
    let policy = |known_reset| CyclePolicy {
        reset: resets::reset_policies(&json!({})).into_iter().find(|p| p.provider == "codex").map(|mut p| { p.expected_count = 4.0; p }).unwrap(),
        refill_demand: None, drain_first: None, known_reset,
    };
    let state = json!({ "resetAutomation": true, "resets": {} });
    let spends = |credits: &[f64], known| reset_expected(&state, Some(&policy(known)), &accounts(100.0, credits)[..4], now());
    let (free, after, before) = (now() + 20.0 * HOUR, now() + 200.0 * HOUR, now() + 10.0 * HOUR);
    assert!(spends(&[after], None), "every account is out");
    assert!(!spends(&[after], Some(free)));
    assert!(spends(&[before, after], Some(free)), "one that lapses first is spent");
    assert!(spends(&[after], Some(now() + 100.0 * HOUR)), "a distant one is not waited for");
}
