mod common;

use common::{input, golden};
use pool_core::forecast::{self, guidance::{Policy, simulate_policy}, Cap, Supply, SimOptions, SimResult, HOUR};
use pool_core::{js, resets};
use serde_json::{json, Value};

fn account(id: &str, refill: bool, used: f64, reset: f64, credits: Vec<f64>) -> Supply {
    Supply { id: id.into(), weight: 1.0, used, reset_at: Some(reset * HOUR), period_ms: 168.0 * HOUR, first_use: !refill, floating: false, refill, caps: Vec::new(), credits: credits.into_iter().map(|t| t * HOUR).collect(), unmodeled_credits: 0.0, stale: false, scope: json!("All models"), label: json!("Weekly"), known_resets: Vec::new(), weight_changes: Vec::new() }
}

fn fields(r: &SimResult) -> Value {
    json!([r.unmet_units, r.remaining_units, r.credit_units_left, r.outage_hours, r.first_outage_at, r.expiring_units, r.credits_used, r.credits_expired, r.credit_units_expired, r.wasted_units, r.credits_granted,
        r.redemptions.iter().map(|x| json!([x.id, x.at])).collect::<Vec<_>>(), r.lapses.iter().map(|x| json!([x.id, x.at])).collect::<Vec<_>>()])
}

fn ledger(run: &forecast::guidance::Run) {
    let source = run.starting + run.renewed + run.redeemed;
    let destination = run.delivered() + run.terminal_nominal + run.window_waste;
    assert!((source - destination).abs() < 1e-6, "ledger: {source} != {destination}");
}

#[test]
fn legacy_policy_matches_every_simulation_field_on_seeded_supplies() {
    let mut seed = 73829u64;
    let mut next = || { seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1); (seed >> 32) as f64 / u32::MAX as f64 };
    for n in 0..100 {
        let mut supply = Vec::new();
        for i in 0..(n % 4 + 1) {
            let mut a = account(&format!("a{i}"), n % 2 == 0, (next() * 100.0).floor(), next() * 168.0, vec![next() * 300.0, 400.0]);
            a.weight = if i % 2 == 0 { 0.5 } else { 1.0 };
            a.floating = n % 5 == 0;
            if n % 3 == 0 { a.caps.push(Cap { used: next() * 100.0, reset_at: Some(5.0 * HOUR), period_ms: 5.0 * HOUR, floating: false, scope: json!("All models"), label: json!("5-hour") }); }
            supply.push(a);
        }
        let rate = next() * 0.4;
        let grants = [50.0 * HOUR, 200.0 * HOUR];
        let early = supply.iter().map(|a| a.id.clone()).collect();
        let drain = forecast::DrainFirst(supply.iter().map(|a| (a.id.clone(), a.credits[0])).collect());
        let mut opts = SimOptions::new(0.0, 450.0, n % 7 != 0, 50.0);
        opts.grants = &grants;
        if n % 4 == 0 { opts.early_refill = Some(&early); opts.drain_first = Some(&drain); }
        let old = forecast::simulate(&supply, &|_| rate, &opts);
        let new = simulate_policy(&supply, &|_| rate, &opts, &Policy::legacy());
        assert_eq!(fields(&old), fields(&new.result), "seeded case {n}");
        ledger(&new);
    }
}

#[test]
fn legacy_policy_matches_golden_supply_variants() {
    for case in golden("forecast/variants.json")["cases"].as_array().unwrap() {
        let raw = &case["input"];
        let now = raw["now"].as_f64().unwrap();
        let (config, _) = forecast::forecast_config(raw.get("capacityForecast"));
        for provider in ["codex", "claude"] {
            let window = if provider == "codex" { "codex:primary_window" } else { "limit:1" };
            let supply = forecast::supply_for(raw["accounts"].as_array().unwrap(), provider, window, &config.weights, true);
            let opts = SimOptions::new(now, 336.0, true, 50.0);
            for rate in [0.0, 0.01, 0.1] {
                let old = forecast::simulate(&supply, &|_| rate, &opts);
                let new = simulate_policy(&supply, &|_| rate, &opts, &Policy::legacy());
                assert_eq!(fields(&old), fields(&new.result), "{} {provider}", case["name"]);
                ledger(&new);
            }
        }
    }
}

#[test]
fn ledger_counts_weekly_stock_overwritten_when_a_cap_blocks_redemption() {
    let mut a = account("a", true, 25.0, 100.0, vec![300.0]);
    a.caps.push(Cap { used: 100.0, reset_at: Some(100.0 * HOUR), period_ms: 168.0 * HOUR, floating: false, scope: json!("Fable"), label: json!("Weekly") });
    let run = simulate_policy(&[a], &|_| 0.1, &SimOptions::new(0.0, 2.0, true, 50.0), &Policy::legacy());
    assert_eq!(run.overwritten, 0.75);
    ledger(&run);
}

fn inputs() -> (Vec<Value>, forecast::ForecastConfig, f64) {
    let pool = input("pool-state.json");
    let install = input("install.json");
    let now = js::date_parse_value(input("manifest.json").get("now"));
    (pool["accounts"].as_array().unwrap().clone(), forecast::forecast_config(install.get("capacityForecast")).0, now)
}

#[test]
fn guided_forecast_is_deterministic_and_preserves_the_underlying_shortage_forecast() {
    let (accounts, mut config, now) = inputs();
    config.min_observed_hours = 0.0;
    let old = forecast::build_forecast(&accounts, &[], &config, now, None, &[], true);
    let mut new = forecast::build_guided_forecast(&accounts, &[], &config, now, None, &[], true);
    let again = forecast::build_guided_forecast(&accounts, &[], &config, now, None, &[], true);
    assert_eq!(new, again);
    // Only the effective dispatch balance can differ. Reconstruct its expected
    // decision from the ordinary forecast and the published holder, including the digest.
    if new["balance"]["reason"] == "expiring-codex-reset" {
        let dispatch = &new["providers"]["codex"]["resetDispatch"];
        let mut decision = old["decision"].clone();
        decision["balance"]["toward"] = json!("codex");
        decision["balance"]["steps"] = new["balance"]["steps"].clone();
        decision["resetDispatch"] = json!({"accountId":dispatch["accountId"], "creditExpiresAt":dispatch["creditExpiresAt"]});
        assert_eq!(new["decision"], decision);
        assert_eq!(new["decisionDigest"], js::digest(&decision));
        assert_eq!(new["balance"]["withoutResetDispatch"], old["balance"]);
        for key in ["balance","decision","decisionDigest"] { new[key] = old[key].clone(); }
    }
    let mut count = 0;
    for f in new["providers"].as_object_mut().unwrap().values_mut() {
        let g = f.as_object_mut().unwrap().remove("guidance").unwrap();
        f.as_object_mut().unwrap().remove("resetDispatch");
        assert_eq!(g["optimal"], false);
        assert_eq!(g["feasibility"], "unverified");
        assert!(g["recommended"]["requiredPeakUnitsPerHour"].as_f64().unwrap() <= g["bestFound"]["requiredPeakUnitsPerHour"].as_f64().unwrap());
        assert!(g["recommended"]["requiredPeakUnitsPerHour"].as_f64().unwrap() <= g["rateCapUnitsPerHour"].as_f64().unwrap());
        assert!(g["evaluations"].as_u64().unwrap() <= g["evaluationBudget"].as_u64().unwrap());
        let best = g["benchmark"]["bestFoundUnits"].as_f64().unwrap();
        for key in ["atDemand", "fullUse", "noGap"] {
            if let Some(x) = f["pace"][key]["usedUnits"].as_f64() { assert!(best + 0.02 >= x, "{key}: {best} < {x}"); }
        }
        for row in f["pace"]["curve"].as_array().unwrap() { assert!(best + 0.02 >= row["usedUnits"].as_f64().unwrap()); }
        for row in g["bestFound"]["segments"].as_array().unwrap() {
            let rate = row["unitsPerHour"].as_f64().unwrap();
            assert!(rate.is_finite() && rate <= g["rateCapUnitsPerHour"].as_f64().unwrap());
        }
        assert_eq!(g["observedDemandDeliveredGainUnits"], 0.0);
        count += 1;
    }
    assert_eq!(count, 2);
    assert_eq!(old, new, "ordinary forecast, shortage, pace and credit plan are preserved");
}

#[test]
fn disabled_automation_never_spends_banked_supply_in_guidance() {
    let (accounts, mut config, now) = inputs();
    config.min_observed_hours = 0.0;
    let policies = resets::reset_policies(&json!({}));
    let doc = forecast::build_guided_forecast(&accounts, &[], &config, now, None, &policies, false);
    for f in doc["providers"].as_object().unwrap().values() {
        assert_eq!(f["guidance"]["bestFound"]["creditsUsed"], 0.0);
        assert_eq!(f["guidance"]["knownCreditsMarginalUnits"], 0.0);
        assert_eq!(f["guidance"]["creditsModeled"], false);
        for a in f["guidance"]["accounts"].as_array().unwrap() { assert_eq!(a["action"], "automation-off"); }
    }
}

#[test]
fn reset_just_before_natural_renewal_has_no_marginal_capacity() {
    let a = account("a", false, 100.0, 1.0, vec![72.0]);
    let opts = SimOptions::new(0.0, 10.0, true, 50.0);
    let with = simulate_policy(std::slice::from_ref(&a), &|_| 0.1, &opts, &Policy::legacy());
    let mut without = a;
    without.credits.clear();
    let without = simulate_policy(&[without], &|_| 0.1, &opts, &Policy::legacy());
    assert!((with.value() - without.value()).abs() < 1e-9);
    assert_eq!(with.result.credits_used, 1.0);
    ledger(&with);
    ledger(&without);
}

#[test]
fn sanitized_live_openai_snapshot_beats_the_burst_reference() {
    let now = js::date_parse_value(Some(&json!("2026-11-12T18:12:03.552Z")));
    let expiries = ["2026-11-30T19:48:06.617Z", "2026-12-01T22:23:18.072Z"];
    let accounts: Vec<Value> = [
        ("snapshot-a-pro.json", 63.0, "2026-11-15T14:02:00Z"),
        ("snapshot-b-pro.json", 0.0, "2026-11-18T06:37:23Z"),
        ("snapshot-c-pro.json", 0.0, "2026-11-16T23:36:52Z"),
        ("snapshot-d-prolite.json", 14.0, "2026-11-16T22:29:57Z"),
    ].into_iter().map(|(id, used, reset)| json!({
        "id": id, "provider": "codex", "status": "available", "creditsKnown": true,
        "creditCount": 2, "credits": expiries.iter().map(|e| json!({"expiresAt":e})).collect::<Vec<_>>(),
        "quotaWindows": [{"id":"codex:primary_window", "common":true, "used":used,
            "durationSeconds":604800, "resetAt":js::date_parse_value(Some(&json!(reset)))}]
    })).collect();
    let config = forecast::ForecastConfig { min_observed_hours: 0.0, ..Default::default() };
    let doc = forecast::build_guided_forecast(&accounts, &[], &config, now, None, &[], true);
    let g = &doc["providers"]["codex"]["guidance"];
    let best = g["benchmark"]["bestFoundUnits"].as_f64().unwrap();
    let burst = g["benchmark"]["legacyBurstUnits"].as_f64().unwrap();
    assert!(best >= 21.29, "{g}");
    assert!(best > burst + 0.5, "best={best}, burst={burst}");
    assert_eq!(g["benchmark"]["legacyBurstIsOptimum"], false);
}

#[test]
fn openai_resets_are_used_uncapped_then_the_recurring_pace_resumes() {
    let now = js::date_parse_value(Some(&json!("2026-11-20T22:00:00Z")));
    let at = |h: f64| now + h * HOUR;
    let credits: Vec<Value> = [237.0, 264.0, 528.0].iter().map(|h| json!({"expiresAt": js::iso(at(*h))})).collect();
    let accounts: Vec<Value> = [
        ("snapshot-a-pro.json", 88.0, 39.0),
        ("snapshot-b-pro.json", 7.0, 104.0),
        ("snapshot-c-pro.json", 47.0, 73.0),
        ("snapshot-d-prolite.json", 8.0, 96.0),
    ].into_iter().map(|(id, used, reset)| json!({
        "id": id, "provider": "codex", "status": "available", "creditsKnown": true,
        "creditCount": 3, "credits": credits,
        "quotaWindows": [{"id":"codex:primary_window", "common":true, "used":used,
            "durationSeconds":604800, "resetAt":at(reset)}]
    })).collect();
    let config = forecast::ForecastConfig { min_observed_hours: 0.0, ..Default::default() };
    let doc = forecast::build_guided_forecast(&accounts, &[], &config, now, None, &[], true);
    let g = &doc["providers"]["codex"]["guidance"];
    let rec = &g["recommended"];
    let segments = rec["segments"].as_array().unwrap();
    assert_eq!(segments.len(), 3, "{rec}");
    assert_eq!(segments[0]["uncapped"], true);
    let used_by = js::date_parse_value(rec.get("creditsUsedBy"));
    assert_eq!(js::date_parse_value(segments[0].get("until")), used_by + HOUR, "uncapped only until the last reset is redeemed");
    assert!(used_by < at(237.0));
    assert_eq!(segments[1]["unitsPerHour"], 0.0);
    assert_eq!(segments[1]["uncapped"], false);
    assert!(js::date_parse_value(segments[1].get("until")) > used_by + HOUR);
    assert_eq!(segments[2]["unitsPerHour"].as_f64().unwrap(), g["sustainableUnitsPerHour"].as_f64().unwrap());
    assert_eq!(rec["creditsLapsing"], 0.0);
    assert_eq!(rec["shortHours"], 0.0);
    assert!(rec["usableUnits"].as_f64().unwrap() + 1e-9 >= g["benchmark"]["legacyBurstUnits"].as_f64().unwrap(), "{g}");
    assert_eq!(rec["usableUnits"], g["bestFound"]["usableUnits"]);
    assert!(g["assumptions"].as_array().unwrap().iter().any(|a| a.as_str().unwrap().contains("first-use window")));
}

#[test]
fn unknown_and_stale_account_evidence_suppresses_guidance() {
    let (mut accounts, mut config, now) = inputs();
    config.min_observed_hours = 0.0;
    for a in &mut accounts { a["usageStale"] = json!(true); }
    let doc = forecast::build_guided_forecast(&accounts, &[], &config, now, None, &[], true);
    for f in doc["providers"].as_object().unwrap().values() { assert!(f.get("guidance").is_none()); }
}

#[test]
fn expiring_resets_and_a_later_shortage_drive_different_decisions() {
    let now = 500000.0 * HOUR;
    let at = |hours: f64| now + hours * HOUR;
    let mut accounts: Vec<Value> = [
        ("a-pro.json", 1, 156, vec![78,342,662]),
        ("b-pro.json", 7, 87, vec![52,79,342,662]),
        ("c-pro.json", 48, 160, vec![343,662]),
        ("d-prolite.json", 40, 42, vec![79,343,662]),
    ].into_iter().map(|(id,used,renew,expiries)| json!({
        "id":id,"provider":"codex","status":"available","routingStatus":"ready","creditsKnown":true,
        "remaining":100-used,"credits":expiries.iter().map(|h| json!({"expiresAt":js::iso(at(*h as f64))})).collect::<Vec<_>>(),
        "quotaWindows":[{"id":"codex:primary_window","common":true,"used":used,"durationSeconds":604800,"resetAt":at(renew as f64)}]
    })).collect();
    accounts.push(json!({"id":"other","provider":"claude","status":"available","quotaWindows":[
        {"id":"limit:1","common":true,"scope":"All models","durationSeconds":604800,"used":10,"resetAt":at(55.0)}]}));
    let samples: Vec<_> = (0..=110).map(|i| json!({"provider":"codex","accountId":"a-pro.json",
        "window":"codex:primary_window","at":js::iso(at(i as f64-111.0)),"used":5*(1+i%19)})).collect();
    let config = forecast::ForecastConfig { mode:"active".into(), min_observed_hours:0.0, ..Default::default() };
    let doc = forecast::build_guided_forecast(&accounts, &samples, &config, now, None, &[], true);
    let f = &doc["providers"]["codex"];
    assert_eq!(f["state"], "conserve");
    assert!(js::date_parse_value(f["projection"].get("firstOutageAt")) > now);
    assert_eq!(f["resetDispatch"]["accountId"], "b-pro.json", "{}", f["guidance"]["accounts"]);
    assert_eq!(doc["balance"]["toward"], "codex");
    let summary = pool_core::summary::build_summary(&json!({"accounts":accounts}), &[("codex","Codex")], Some(&doc), None, now);
    assert_eq!(summary["providers"]["codex"]["forecast"]["resetDispatch"], f["resetDispatch"]);
    let stale = pool_core::summary::build_summary(&json!({"accounts":accounts}), &[("codex","Codex")], Some(&doc), None, js::date_parse_value(doc.get("staleAfter")));
    assert!(stale["providers"]["codex"]["forecast"].get("resetDispatch").is_none());

    let next = forecast::build_guided_forecast(&accounts, &samples, &config, now + 1000.0, Some(&doc), &[], false);
    let mut ordinary = doc.clone();
    ordinary["balance"] = doc["balance"]["withoutResetDispatch"].clone();
    let baseline = forecast::build_forecast(&accounts, &samples, &config, now + 1000.0, Some(&ordinary), &[], false);
    assert!(next["providers"]["codex"].get("resetDispatch").is_none());
    assert_eq!(next["balance"], baseline["balance"], "a prior override is not ordinary ramp history");
}

/// Claude's forecast for four equal accounts, `stale` of them last read `hours` ago.
fn with_stale(stale: usize, hours: Option<f64>) -> (Value, usize) {
    let (accounts, mut config, now) = inputs();
    config.min_observed_hours = 0.0;
    let one = accounts.iter().find(|a| a["provider"] == "claude").unwrap();
    let roster: Vec<Value> = (0..4).map(|i| {
        let mut a = one.clone();
        a["id"] = json!(format!("equal-{i}-max.json"));
        a["usageStale"] = json!(i < stale);
        a["usageUpdatedAt"] = hours.filter(|_| i < stale).map_or(Value::Null, |h| json!(js::iso(now - h * HOUR)));
        a
    }).collect();
    let doc = forecast::build_guided_forecast(&roster, &[], &config, now, None, &[], true);
    assert_ne!(doc["providers"]["claude"]["state"], "unknown");
    (doc["providers"]["claude"].clone(), roster.len())
}

#[test]
fn a_few_stale_accounts_count_as_last_read() {
    let (f, all) = with_stale(1, Some(23.0));
    let g = &f["guidance"];
    assert!(g["assumptions"].as_array().unwrap().iter().any(|a| a.as_str().unwrap().starts_with(&format!("1 of {all} accounts could not be read"))), "{g}");
    let (fresh, _) = with_stale(0, None);
    assert_eq!(g["recommended"]["usableUnits"], fresh["guidance"]["recommended"]["usableUnits"], "the last reading is the same here");
    assert!(!fresh["guidance"]["assumptions"].to_string().contains("could not be read"));
}

#[test]
fn old_unknown_or_too_many_stale_readings_suppress_guidance() {
    for (stale, hours, why) in [(1, Some(25.0), "too old"), (1, None, "never read"), (2, Some(1.0), "half of the quota"), (3, Some(1.0), "most of it")] {
        assert!(with_stale(stale, hours).0.get("guidance").is_none(), "{why}");
    }
}

#[test]
fn unchanged_guidance_is_reused_and_material_state_changes_invalidate_it() {
    let (mut accounts, mut config, now) = inputs();
    let now = (now / HOUR).floor() * HOUR + 5.0 * 60000.0;
    config.min_observed_hours = 0.0;
    let first = forecast::build_guided_forecast(&accounts, &[], &config, now, None, &[], true);
    let reused = forecast::build_guided_forecast(&accounts, &[], &config, now + 60000.0, Some(&first), &[], true);
    for p in ["codex", "claude"] {
        assert_eq!(first["providers"][p]["guidance"], reused["providers"][p]["guidance"]);
    }
    let a = accounts.iter_mut().find(|a| a["creditCount"].as_f64().unwrap_or(0.0) > 0.0).unwrap();
    let provider = a["provider"].as_str().unwrap().to_owned();
    a["creditCount"] = json!(0);
    a["credits"] = json!([]);
    let changed = forecast::build_guided_forecast(&accounts, &[], &config, now + 60000.0, Some(&first), &[], true);
    assert_ne!(first["providers"][&provider]["guidance"]["key"], changed["providers"][&provider]["guidance"]["key"]);
}

#[test]
fn release_runtime_is_reported_at_the_maximum_horizon() {
    let (accounts, mut config, now) = inputs();
    config.min_observed_hours = 0.0;
    config.horizon_days = 35.0;
    config.max_horizon_days = 35.0;
    for p in ["codex", "claude"] {
        let mut roster: Vec<Value> = accounts.iter().filter(|a| a["provider"] == p).cloned().collect();
        if p == "claude" {
            let mut extra = roster.clone();
            for (i, a) in extra.iter_mut().enumerate() { a["id"] = json!(format!("extra-{i}-max.json")); }
            roster.extend(extra);
        }
        for (i, a) in roster.iter_mut().enumerate() {
            let count = if p == "codex" { 2 } else if i < 4 { 1 } else { 0 };
            a["creditsKnown"] = json!(true);
            a["creditCount"] = json!(count);
            a["credits"] = json!((0..count).map(|j| json!({"expiresAt":js::iso(now + (18.0 + j as f64) * 24.0 * HOUR)})).collect::<Vec<_>>());
        }
        let started = std::time::Instant::now();
        let doc = forecast::build_guided_forecast(&roster, &[], &config, now, None, &[], true);
        let elapsed = started.elapsed();
        let g = &doc["providers"][p]["guidance"];
        eprintln!("guidance {p}: {} accounts, {}h, {} simulations, {:.3}s", roster.len(), g["horizonHours"], g["evaluations"], elapsed.as_secs_f64());
        assert!(g.is_object());
        assert!(g["evaluations"].as_u64().unwrap() <= 1536);
    }
}

#[test]
fn account_gate_waits_for_imminent_natural_reset_before_spending_credit() {
    let now = js::date_parse_value(Some(&json!("2026-11-12T00:00:00Z")));
    let accounts = vec![json!({
        "id":"single-pro.json", "provider":"codex", "status":"available", "creditCount":1,
        "credits":[{"expiresAt":js::iso(now + 72.0 * HOUR)}],
        "quotaWindows":[{"id":"codex:primary_window", "common":true, "used":100,
            "durationSeconds":604800, "resetAt":now + HOUR}]
    })];
    let config = forecast::ForecastConfig { min_observed_hours:0.0, horizon_days:1.0, max_horizon_days:1.0, ..Default::default() };
    let doc = forecast::build_guided_forecast(&accounts, &[], &config, now, None, &[], true);
    let g = &doc["providers"]["codex"]["guidance"];
    assert_eq!(g["benchmark"]["legacyBurstUnits"], 2.0);
    assert_eq!(g["benchmark"]["bestFoundUnits"], 3.0, "{g}");
    assert_eq!(g["accounts"][0]["action"], "hold-until-reset");
}
