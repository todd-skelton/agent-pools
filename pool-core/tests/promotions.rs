//! Usage promotions in the forecast, its advice and the value report.

use pool_core::forecast::promo::{self, Promotion};
use pool_core::forecast::{self, simulate, supply_for, guidance::{simulate_policy, Policy}, ForecastConfig, SimOptions, Supply, HOUR};
use pool_core::value::{self, LedgerRow, ReportInput};
use pool_core::{js, work};
use serde_json::{json, Map, Value};

const IDS: [&str; 4] = ["a.json", "b.json", "c.json", "d.json"];

fn now() -> f64 { js::date_parse("2026-12-26T18:00:00Z").unwrap() }

fn promotion(from: f64, until: f64) -> Promotion {
    Promotion { id: format!("claude@{}", js::iso(from)), provider: "claude".into(), from, until, factor: 2.0, added_at: from, note: None }
}

fn config(promotions: Vec<Promotion>) -> ForecastConfig {
    ForecastConfig { mode: "active".into(), promotions, ..Default::default() }
}

fn window(used: f64, reset: f64) -> Value {
    json!({ "id": "limit:1", "common": true, "scope": "All models", "used": used, "durationSeconds": 604800, "resetAt": reset })
}

/// Four Claude accounts whose weeks end a day apart.
fn accounts(used: f64) -> Vec<Value> {
    IDS.iter().enumerate().map(|(i, id)| json!({
        "id": id, "provider": "claude", "status": "available", "creditsKnown": true, "creditCount": 0, "credits": [],
        "quotaWindows": [window(used, now() + (24.0 * i as f64 + 30.0) * HOUR)]
    })).collect()
}

/// A week of the same work every hour: `percent` an hour, half that from `from` to `until`.
fn history(percent: f64, from: f64, until: f64) -> Vec<Value> {
    let mut used = 0.0;
    (0..=167).map(|i| {
        let at = now() - f64::from(167 - i) * HOUR - 60000.0;
        used += if from <= at && at < until { percent / 2.0 } else { percent };
        json!({ "provider": "claude", "accountId": IDS[0], "window": "limit:1", "common": true, "durationSeconds": 604800, "at": js::iso(at), "used": used, "resetAt": now() + 30.0 * HOUR })
    }).collect()
}

fn build(accounts: &[Value], samples: &[Value], promotions: Vec<Promotion>) -> Value {
    forecast::build_guided_forecast(accounts, samples, &config(promotions), now(), None, &[], true)
}

fn n(v: &Value) -> f64 { v.as_f64().unwrap_or_else(|| panic!("{v}")) }

#[test]
fn the_same_work_reads_as_the_same_demand_with_and_without_a_promotion() {
    let (from, until) = (now() - 48.0 * HOUR, now() + 200.0 * HOUR);
    let usual = build(&accounts(50.0), &history(0.4, 0.0, 0.0), vec![]);
    let doc = build(&accounts(50.0), &history(0.4, from, until), vec![promotion(from, until)]);
    let unaware = build(&accounts(50.0), &history(0.4, from, until), vec![]);
    let demand = |d: &Value, k: &str| n(&d["providers"]["claude"]["demand"][k]);
    for k in ["unitsPerHour", "last24h", "last168h"] {
        assert!((demand(&doc, k) - demand(&usual, k)).abs() < 1e-4, "{k}");
        assert!(demand(&unaware, k) < demand(&usual, k) * 0.9, "{k}: without the record it reads low");
    }
    // What is left is worth twice as much until the promotion ends.
    let supply = |d: &Value, k: &str| n(&d["providers"]["claude"]["supply"][k]);
    assert_eq!(supply(&usual, "remainingUnits") * 2.0, supply(&doc, "remainingUnits"));
    assert_eq!(supply(&usual, "weightedAccounts") * 2.0, supply(&doc, "weightedAccounts"));
    let listed = &doc["providers"]["claude"]["promotions"];
    assert_eq!((&listed[0]["status"], &listed[0]["factor"], &listed[0]["until"]), (&json!("running"), &json!(2.0), &json!(js::iso(until))));
    assert!(usual["providers"]["claude"].get("promotions").is_none());
}

#[test]
fn an_ended_promotion_only_corrects_what_was_measured_under_it() {
    let (from, until) = (now() - 100.0 * HOUR, now() - 24.0 * HOUR);
    let usual = build(&accounts(50.0), &history(0.4, 0.0, 0.0), vec![]);
    let doc = build(&accounts(50.0), &history(0.4, from, until), vec![promotion(from, until)]);
    let (a, b) = (&usual["providers"]["claude"], &doc["providers"]["claude"]);
    assert_eq!(a["supply"], b["supply"]);
    assert!((n(&a["demand"]["last168h"]) - n(&b["demand"]["last168h"])).abs() < 1e-4);
    assert!(b.get("promotions").is_none());
}

/// The recommended rate is higher until the end, then the ordinary recurring pace.
#[test]
fn the_extra_quota_is_used_before_the_promotion_ends() {
    let (from, until) = (now() - 48.0 * HOUR, now() + 100.0 * HOUR + 20.0 * 60000.0);
    let samples = history(0.4, from, until);
    let usual = build(&accounts(10.0), &history(0.4, 0.0, 0.0), vec![]);
    let doc = build(&accounts(10.0), &samples, vec![promotion(from, until)]);
    let (g0, g) = (&usual["providers"]["claude"]["guidance"], &doc["providers"]["claude"]["guidance"]);
    assert!((n(&g["sustainableUnitsPerHour"]) - n(&g0["sustainableUnitsPerHour"])).abs() < 1e-12, "what lasts is the usual rate");
    assert!(n(&g["recommended"]["deliveredUnits"]) > n(&g0["recommended"]["deliveredUnits"]) + 1.0, "{} {}", g["recommended"], g0["recommended"]);
    let segments = g["recommended"]["segments"].as_array().unwrap();
    assert!(segments.iter().any(|s| s["until"] == js::iso(until)), "ends to the minute: {segments:?}");
    assert!(n(&segments[0]["unitsPerHour"]) > n(&segments.last().unwrap()["unitsPerHour"]), "{segments:?}");
    let advice = |d: &Value| work::build_advice(Some(d), None, &[], now())["providers"]["claude"]["advice"].clone();
    let (a0, a) = (advice(&usual), advice(&doc));
    assert!(a["mode"] == "burn" || n(&a["targetUnitsPerHour"]) > n(&a0["targetUnitsPerHour"]), "{a} {a0}");
}

/// The target uses the extra quota at a rate the provider can keep up until the end.
#[test]
fn the_target_does_not_empty_the_provider_while_the_promotion_runs() {
    let (from, until) = (now() - 48.0 * HOUR, now() + 198.0 * HOUR);
    let doc = build(&accounts(50.0), &history(0.4, from, until), vec![promotion(from, until)]);
    let g = &doc["providers"]["claude"]["guidance"];
    let segments = g["recommended"]["segments"].as_array().unwrap();
    let (rate, lasting) = (n(&segments[0]["unitsPerHour"]), n(&g["sustainableUnitsPerHour"]));
    assert!(rate >= lasting * 2.0 && rate < lasting * 4.0, "{segments:?}");
    let short = &g["recommended"]["firstShortAt"];
    assert!(short.is_null() || js::date_parse(short.as_str().unwrap()).unwrap() >= until, "{}", g["recommended"]);
    // One that has yet to start is not a reason to wait for it.
    let ahead = build(&accounts(50.0), &history(0.4, 0.0, 0.0), vec![promotion(now() + 48.0 * HOUR, until)]);
    let segments = ahead["providers"]["claude"]["guidance"]["recommended"]["segments"].clone();
    assert!((n(&segments[0]["unitsPerHour"]) - lasting).abs() < 1e-9 && n(&segments[1]["unitsPerHour"]) >= lasting * 2.0, "{segments}");
}

/// A stale reading leaves the forecast without guidance for some minutes.
#[test]
fn without_guidance_the_target_is_what_renews_now() {
    let (from, until) = (now() - 48.0 * HOUR, now() + 198.0 * HOUR);
    let mut accounts = accounts(50.0);
    accounts[3]["usageStale"] = json!(true);
    let advice = |d: &Value| work::build_advice(Some(d), None, &[], now())["providers"]["claude"]["advice"].clone();
    let doc = build(&accounts, &history(0.4, from, until), vec![promotion(from, until)]);
    let f = &doc["providers"]["claude"];
    assert!(f["guidance"].is_null());
    let a = advice(&doc);
    assert_eq!((&a["mode"], &a["source"]), (&json!("pace"), &json!("natural")), "{a}");
    assert!((n(&a["targetUnitsPerHour"]) - 8.0 / 168.0).abs() < 1e-4, "{a}");
    assert_eq!(a["promotion"], json!({ "until": js::iso(until), "factor": 2.0 }), "{a}");
    assert!(n(&f["pace"]["fullUse"]["unitsPerHour"]) > n(&a["targetUnitsPerHour"]), "{}", f["pace"]["fullUse"]);
    let usual = build(&accounts, &history(0.4, 0.0, 0.0), vec![]);
    assert_eq!(advice(&usual)["source"], "pace", "as before without one");
    assert!(advice(&usual)["promotion"].is_null());
}

/// Demand that only the promotion can cover: saving starts when it ends, not before.
#[test]
fn a_shortage_after_the_end_does_not_call_for_saving_before_it() {
    let (from, until) = (now() - 160.0 * HOUR, now() + 120.0 * HOUR);
    // 4 accounts renew 4 units a week, 8 under the promotion; this uses about 7.
    let samples = |from, until| (0..4).flat_map(|k| history(2.0, from, until).into_iter().map(move |mut s| {
        let used = n(&s["used"]) / 2.0;
        s["accountId"] = json!(IDS[k]);
        s["used"] = json!(used);
        s
    })).collect::<Vec<_>>();
    let running = build(&accounts(50.0), &samples(from, until), vec![promotion(from, until)]);
    let f = &running["providers"]["claude"];
    assert!(js::date_parse(f["projection"]["firstOutageAt"].as_str().unwrap()).unwrap() >= until, "{}", f["projection"]);
    assert_ne!(f["state"], "conserve", "{}", f["demand"]);
    let over = build(&accounts(50.0), &samples(from, now() - HOUR), vec![promotion(from, now() - HOUR)]);
    assert_eq!(over["providers"]["claude"]["state"], "conserve", "{}", over["providers"]["claude"]["projection"]);
}

fn supplies(changes: Vec<(f64, f64)>) -> Vec<Supply> {
    let mut supply = supply_for(&accounts(25.0), "claude", "limit:1", &Map::new(), true);
    for a in &mut supply { a.weight_changes.clone_from(&changes); }
    supply
}

#[test]
fn both_simulators_agree_and_every_unit_is_accounted_for() {
    for changes in [vec![(now() + 50.5 * HOUR, 0.5)], vec![(now() + 10.0 * HOUR, 2.0), (now() + 90.0 * HOUR, 0.5)]] {
        let supply = supplies(changes);
        let opts = SimOptions::new(now(), 200.0, true, 50.0);
        for rate in [0.0, 0.01, 0.05, 3.0] {
            let one = simulate(&supply, &|_| rate, &opts);
            let run = simulate_policy(&supply, &|_| rate, &opts, &Policy::legacy());
            for (a, b) in [(one.expiring_units, run.result.expiring_units), (one.remaining_units, run.result.remaining_units), (one.unmet_units, run.result.unmet_units)] {
                assert!((a - b).abs() < 1e-9, "{rate}: {a} {b}");
            }
            let off = run.starting + run.renewed + run.redeemed - run.delivered() - run.terminal_nominal - run.window_waste;
            assert!(off.abs() < 1e-8, "{rate}: {off}");
        }
    }
    // Idle accounts at 25% used lose half of what is left at the end, nothing more.
    let opts = SimOptions::new(now(), 20.0, true, 50.0);
    let run = simulate(&supplies(vec![(now() + 10.0 * HOUR, 0.5)]), &|_| 0.0, &opts);
    assert_eq!((run.expiring_units, run.remaining_units), (1.5, 1.5));
}

#[test]
fn factors_change_at_the_recorded_times_for_that_provider_only() {
    let list = promo::add(vec![promotion(10.0, 20.0)], promotion(20.0, 30.0)).unwrap();
    assert_eq!([9.0, 10.0, 19.0, 20.0, 30.0].map(|t| promo::factor(&list, "claude", t)), [1.0, 2.0, 2.0, 2.0, 1.0]);
    assert_eq!(promo::factor(&list, "codex", 15.0), 1.0);
    assert!(promo::add(list, promotion(25.0, 40.0)).is_err());
}

/// The same dollars of work an hour, at half the quota under the promotion.
#[test]
fn an_account_week_stays_worth_the_same_work_under_a_promotion() {
    let (from, until) = (now() - 72.0 * HOUR, now() + 72.0 * HOUR);
    let rows: Vec<Value> = (0..167).map(|i| json!({ "at": js::iso(now() - f64::from(167 - i) * HOUR - 120000.0), "acct": IDS[0], "model": "claude-test", "in": 100_000, "rid": format!("r{i}") })).collect();
    let report = |samples: &[Value], promotions: &[Promotion]| {
        let (config, _) = value::value_config(None);
        value::build_usage_reports(rows.iter().map(LedgerRow::from_value), &ReportInput {
            samples, accounts: &accounts(60.0), prices: &json!({ "models": { "claude-test": { "input": 10, "output": 10 } } }),
            config: &config, weights: &Map::new(), promotions, forecast: None, registry: None, now: now(),
        }).value_report["accounts"].as_array().unwrap().iter().find(|a| a["id"] == IDS[0]).unwrap().clone()
    };
    let usual = report(&history(0.4, 0.0, 0.0), &[]);
    let samples = history(0.4, from, until);
    let (unaware, aware) = (report(&samples, &[]), report(&samples, &[promotion(from, until)]));
    assert!((n(&aware["quotaUnitsUsed"]) - n(&usual["quotaUnitsUsed"])).abs() < 0.002, "{aware} {usual}");
    assert!(n(&unaware["quotaUnitsUsed"]) < n(&usual["quotaUnitsUsed"]) * 0.85);
    assert_eq!(aware["usdPerAccountWeek"], usual["usdPerAccountWeek"]);
    assert_eq!(aware["weeklyPercentUsed"], unaware["weeklyPercentUsed"], "the percent stays what the provider showed");
}
