//! The usage value report against `golden/outputs/value` (recorded from the retired JavaScript): the
//! deployed settings, their session usage document, and short windows with 6-hour buckets.

mod common;

use common::{diff, golden, input, input_exists, input_lines};
use pool_core::js;
use pool_core::value::{self, LedgerRow, ReportInput};
use serde_json::{json, Map, Value};

struct Inputs {
    now: f64,
    pool: Value,
    install: Value,
    prices: Value,
    registry: Option<Value>,
    samples: Vec<Value>,
    ledger: Vec<LedgerRow>,
}

fn inputs() -> Inputs {
    let manifest = input("manifest.json");
    let mut samples: Vec<(f64, Value)> = input_lines("usage-samples.jsonl.gz")
        .into_iter()
        .map(|s| (js::date_parse_value(s.get("at")), s))
        .collect();
    samples.sort_by(|a, b| a.0.total_cmp(&b.0));
    Inputs {
        now: js::date_parse_value(manifest.get("now")),
        pool: input("pool-state.json"),
        install: input("install.json"),
        prices: input("model-prices.json"),
        registry: input_exists("model-registry.json").then(|| input("model-registry.json")),
        samples: samples.into_iter().map(|(_, s)| s).collect(),
        ledger: input_lines("usage-ledger.jsonl.gz")
            .iter()
            .map(LedgerRow::from_value)
            .collect(),
    }
}

/// The accounts as the report is given them (usage-value.mjs writeValueReport).
fn report_accounts(pool: &Value) -> Vec<Value> {
    pool["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            let or = |k: &str, d: Value| a.get(k).filter(|v| !v.is_null()).cloned().unwrap_or(d);
            let mut m = Map::new();
            for k in ["id", "provider", "email", "auth_index"] {
                if let Some(v) = a.get(k) {
                    m.insert(k.into(), v.clone());
                }
            }
            m.insert("plan".into(), or("plan", Value::Null));
            m.insert("quotaWindows".into(), or("quotaWindows", json!([])));
            Value::Object(m)
        })
        .collect()
}

fn run(inp: &Inputs, usage_ledger: Option<&Value>) -> (Value, Value) {
    let (config, problems) = value::value_config(usage_ledger);
    let forecast = golden("forecast/now.json");
    let weights = match inp.install.pointer("/capacityForecast/weights") {
        Some(Value::Object(w)) => w.clone(),
        _ => Map::new(),
    };
    let accounts = report_accounts(&inp.pool);
    let started = std::time::Instant::now();
    let reports = value::build_usage_reports(
        inp.ledger.iter().cloned(),
        &ReportInput {
            samples: &inp.samples,
            accounts: &accounts,
            prices: &inp.prices,
            config: &config,
            weights: &weights,
            promotions: &[],
            forecast: Some(&forecast),
            registry: inp.registry.as_ref(),
            now: inp.now,
        },
    );
    eprintln!("value report built in {:?}", started.elapsed());
    let mut report = reports.value_report;
    report["problems"] = json!(problems);
    (report, reports.session_usage)
}

fn check(name: &str, expected: &Value, actual: &Value) {
    if let Some(d) = diff("report", expected, actual) {
        panic!("{name} differs: {d}");
    }
}

#[test]
fn value_report_deployed() {
    let inp = inputs();
    let (report, sessions) = run(&inp, inp.install.get("usageLedger"));
    let fable = report["modelLimits"].as_array().unwrap().iter().find(|l| l["scope"] == "Fable").unwrap();
    assert_eq!((&fable["kind"], &fable["shareOfCommon"], &fable["source"]), (&json!("cap"), &json!(0.5), &json!("policy")));
    // The snapshot's last hours caught Claude Code's Opus requests rewriting their prompts.
    let alerts = report["cache"]["alerts"].as_array().unwrap();
    assert_eq!(alerts.len(), 1);
    assert_eq!((&alerts[0]["client"], &alerts[0]["model"]), (&json!("claude-cli"), &json!("claude-opus-5-5")));
    assert_eq!(alerts[0]["reasons"], json!(["lowHitRate", "regressed"]));
    check(
        "value/deployed.json",
        &golden("value/deployed.json"),
        &report,
    );
    check(
        "value/deployed-session-usage.json",
        &golden("value/deployed-session-usage.json"),
        &sessions,
    );
}

#[test]
fn value_report_short_windows() {
    let inp = inputs();
    let mut ledger = match inp.install.get("usageLedger") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    for (k, v) in [
        ("analysisDays", 3),
        ("valueDays", 2),
        ("wasteDays", 5),
        ("bucketHours", 6),
    ] {
        ledger.insert(k.into(), json!(v));
    }
    let (report, _) = run(&inp, Some(&Value::Object(ledger)));
    check(
        "value/short-windows.json",
        &golden("value/short-windows.json"),
        &report,
    );
}
/// A number as the case files write it: finite, or tagged.
fn num(f: f64) -> Value {
    if f.is_finite() {
        json!(f)
    } else {
        json!({ "$number": js::number_to_string(f) })
    }
}

/// A case-file number back to f64.
fn untag(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap(),
        Value::Object(m) => match m["$number"].as_str().unwrap() {
            "Infinity" => f64::INFINITY,
            "-Infinity" => f64::NEG_INFINITY,
            _ => f64::NAN,
        },
        _ => panic!("not a number: {v}"),
    }
}

fn check_cases(file: &str, run: impl Fn(&Value) -> Value) {
    let doc = golden(file);
    let cases = doc["cases"].as_array().unwrap();
    let failures: Vec<String> = cases
        .iter()
        .filter_map(|c| {
            let got = run(&c["input"]);
            (common::diff_tagged("result", &c["result"], &got))
                .map(|d| format!("{}: {d}", c["name"].as_str().unwrap()))
        })
        .collect();
    assert!(
        failures.is_empty(),
        "{file}: {} of {} differ:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
    eprintln!("{file}: {} cases match", cases.len());
}

#[test]
fn quota_increments() {
    check_cases("value/quota-increments.json", |input| {
        let stream: Vec<value::Reading> = input
            .as_array()
            .unwrap()
            .iter()
            .map(|o| value::Reading {
                at: untag(&o["at"]),
                used: untag(&o["used"]),
                reset_at: untag(&o["resetAt"]),
                seconds: f64::NAN,
            })
            .collect();
        let q = value::quota_increments(&stream);
        json!({
            "increments": q.increments.iter().map(|i| json!({ "at": num(i.at), "percent": num(i.percent) })).collect::<Vec<_>>(),
            "windowEnds": q.window_ends.iter().map(|e| json!({ "at": num(e.at), "lastUsed": num(e.last_used), "endedAt": num(e.ended_at), "early": e.early })).collect::<Vec<_>>(),
            "refills": q.refills.iter().map(|r| json!({ "at": num(r.at), "from": num(r.from), "to": num(r.to) })).collect::<Vec<_>>(),
        })
    });
}

#[test]
fn cost_of() {
    let deployed = input("model-prices.json");
    check_cases("value/cost.json", |input| {
        let prices = if input["prices"] == json!("deployed") {
            &deployed
        } else {
            &input["prices"]
        };
        match value::cost_of(&LedgerRow::from_value(&input["row"]), prices) {
            None => Value::Null,
            Some(c) => json!({
                "model": c.model,
                "usd": num(c.usd),
                "byType": { "in": num(c.by_type[0]), "cr": num(c.by_type[1]), "cw": num(c.by_type[2]), "out": num(c.by_type[3]) },
            }),
        }
    });
}

#[test]
fn verified_prices_fill_gaps_without_overriding_the_install() {
    let base = json!({
        "models": { "gpt-6.2-sol": { "input": 3, "output": 15 } }
    });
    assert_eq!(value::supplement_prices(base.clone(), 0.0), base);
    let prices = value::supplement_prices(
        base,
        js::date_parse("2026-11-25T18:00:00Z").unwrap(),
    );
    let lookup = |model| value::price_entry(&prices, Some(&json!(model)));
    assert_eq!(lookup("gpt-6.2-sol").unwrap().1["input"], 3);
    let astra = lookup("gpt-6.2-astra").unwrap().1;
    assert_eq!(astra["cacheRead"], 0.40);
    assert_eq!(astra["longContext"]["output"], 60);
    assert!(lookup("gpt-6.3-astra").is_none());
    assert_eq!(prices["verifiedSupplement"]["verifiedOn"], "2026-11-25");
    assert_eq!(lookup("claude-fable-5-2").unwrap().1["cacheRead"], 0.20);
    assert_eq!(lookup("claude-sonnet-5").unwrap().1["cacheRead"], 0.20);
    let (id, haiku) = lookup("claude-haiku-4-5-20251001").unwrap();
    assert_eq!(id, "claude-haiku-4-5");
    assert_eq!(haiku["output"], 5);
    assert!(lookup("codex-auto-review").is_none());
    assert!(prices["verifiedSupplement"]["sources"]["gpt-6.2-sol"].is_null());
    assert!(prices["verifiedSupplement"]["sources"]["claude-fable-5-2"].is_string());
}

#[test]
fn astra_63_prices_standard_and_long_priority_requests() {
    let prices = value::supplement_prices(
        input("model-prices.json"),
        js::date_parse("2026-12-14T00:00:00Z").unwrap(),
    );
    let cost = |row| value::cost_of(&LedgerRow::from_value(&row), &prices).unwrap();
    let standard = cost(json!({
        "model": "gpt-6.3-astra", "in": 100_000, "cr": 100_000, "cw": 72_000, "out": 10_000
    }));
    assert_eq!(standard.by_type, [0.8, 0.04, 0.72, 0.4]);
    let long = cost(json!({
        "model": "openai/gpt-6.3-astra-high", "tier": "priority",
        "in": 100_000, "cr": 100_000, "cw": 72_001, "out": 10_000
    }));
    assert_eq!(long.by_type, [3.2, 0.16, 2.88004, 1.2]);
    assert_eq!(prices["verifiedSupplement"]["verifiedOn"], "2026-12-14");
    assert!(prices["verifiedSupplement"]["sources"]["gpt-6.3-astra"].is_string());
}

#[test]
fn claude_56_prices_apply_from_their_verification_date() {
    let at = |date| value::supplement_prices(input("model-prices.json"), js::date_parse(date).unwrap());
    let before = at("2026-12-22T00:00:00Z");
    let prices = at("2026-12-23T00:00:00Z");
    let row = |model: &str, tier: &str| {
        LedgerRow::from_value(&json!({
            "model": model, "tier": tier,
            "in": 100_000, "cr": 1_000_000, "cw": 200_000, "out": 10_000
        }))
    };
    let cost = |model, tier| value::cost_of(&row(model, tier), &prices).unwrap().by_type;
    assert_eq!(cost("claude-opus-5-6", "standard"), [0.4, 0.2, 1.0, 0.2]);
    assert_eq!(cost("claude-opus-5-6", "priority"), [0.8, 0.4, 2.0, 0.4]);
    assert_eq!(cost("claude-sonnet-5-6", "standard"), [0.2, 0.1, 0.5, 0.1]);
    for model in ["claude-opus-5-6", "claude-sonnet-5-6"] {
        assert!(value::cost_of(&row(model, "standard"), &before).is_none());
        assert!(prices["verifiedSupplement"]["sources"][model].is_string());
    }
    assert_eq!(prices["verifiedSupplement"]["verifiedOn"], "2026-12-23");
}

const HOUR_MS: f64 = 3_600_000.0;

fn coverage_report(rows: &[Value], samples: &[Value], accounts: &[Value], now: f64, config: Value) -> Value {
    let (config, problems) = value::value_config(Some(&config));
    assert!(problems.is_empty());
    value::build_usage_reports(
        rows.iter().map(LedgerRow::from_value),
        &ReportInput {
            samples,
            accounts,
            prices: &json!({ "models": { "priced": { "input": 5, "output": 1 },
                "free": { "input": 0, "output": 0 } } }),
            config: &config,
            weights: &Map::new(),
            promotions: &[],
            forecast: None,
            registry: None,
            now,
        },
    )
    .value_report
}

#[test]
fn missing_prices_leave_costs_unknown_and_partial_totals_keep_known_spend() {
    let now = js::date_parse("2026-11-25T18:00:00Z").unwrap();
    let from = js::iso(now - 7.0 * 24.0 * HOUR_MS);
    let rows = [
        json!({ "at": from, "acct": "codex-mixed", "model": "priced", "in": 400_000, "sid": "mixed" }),
        json!({ "at": from, "acct": "codex-mixed", "model": "missing", "in": 600_000, "sid": "mixed" }),
        json!({ "at": from, "acct": "codex-known", "model": "priced", "in": 1_000_000 }),
        json!({ "at": from, "acct": "codex-known", "model": "free", "in": 10_000 }),
        json!({ "at": from, "acct": "claude-unknown", "model": "missing", "in": 100_000 }),
    ];
    let accounts = [
        json!({ "id": "codex-mixed", "provider": "codex" }),
        json!({ "id": "codex-known", "provider": "codex" }),
        json!({ "id": "codex-idle", "provider": "codex" }),
        json!({ "id": "claude-unknown", "provider": "claude" }),
    ];
    let r = coverage_report(&rows, &[], &accounts, now, json!({
        "planPrices": { "codex": 365, "claude": 365 }
    }));
    let codex = &r["actualCost"]["codex"];
    assert_eq!(codex["unpricedRequests"], 1.0);
    assert_eq!(codex["apiEquivalentUsd"], 7.0);
    assert_eq!(codex["apiEquivalentUsdPerRequest"], 2.3333);
    assert_eq!(codex["actualUsd"], 168.0);
    assert_eq!(codex["unallocatedUsd"], 0.0);
    assert_eq!(codex["idleUsd"], 84.0);
    assert_eq!(codex["actualUsdPerRequest"], 42.0);
    let claude = &r["actualCost"]["claude"];
    assert!(claude["apiEquivalentUsd"].is_null());
    assert_eq!(claude["actualUsd"], 84.0);
    assert_eq!(claude["unallocatedUsd"], 84.0);
    let model = |id| r["models"].as_array().unwrap().iter()
        .find(|m| m["provider"] == "codex" && m["model"] == id).unwrap();
    assert!(model("missing")["apiEquivalentUsd"].is_null());
    assert!(model("missing")["actualUsd"].is_null());
    assert_eq!(model("free")["apiEquivalentUsd"], 0.0);
    assert_eq!(model("free")["actualUsd"], 0.0);
    assert_eq!(model("priced")["actualUsd"], 168.0);
    assert_eq!(model("priced")["actualUsdPerRequest"], 84.0);
    assert_eq!(model("priced")["uncostedRequests"], 0.0);
    assert_eq!(model("missing")["uncostedRequests"], 1.0);
    assert_eq!(r["accounts"][0]["actualUsdByModel"], json!({"priced": 84.0}));
    assert_eq!(r["accounts"][0]["actualCostBasis"], "api");
    assert_eq!(r["accounts"][0]["valueMultiple"], 0.02); // $2 priced usage / $84 plan cost
    assert_eq!(r["accounts"][2]["valueMultiple"], 0.0); // idle, not unknown
    assert!(r["accounts"][3]["valueMultiple"].is_null()); // only unpriced requests
    assert_eq!(r["sessions"][0]["unpricedRequests"], 1.0);
    assert_eq!(r["sessions"][0]["apiEquivalentUsd"], 2.0);
    assert_eq!(r["sessions"][0]["actualUsd"], 84.0);
    assert_eq!(r["sessions"][0]["uncostedRequests"], 1.0);
}

#[test]
fn mixed_plans_split_by_priced_usage_without_treating_unknown_models_as_free() {
    let now = js::date_parse("2026-12-14T00:00:00Z").unwrap();
    let at = js::iso(now - 7.0 * 24.0 * HOUR_MS);
    let rows = [
        json!({"at": at, "acct": "codex-a", "model": "priced", "in": 200_000, "sid": "small"}),
        json!({"at": at, "acct": "codex-a", "model": "priced", "in": 600_000, "sid": "large"}),
        json!({"at": at, "acct": "codex-a", "model": "unknown", "sid": "other"}),
        json!({"at": at, "acct": "codex-b", "model": "unknown"}),
        json!({"at": at, "acct": "codex-b", "model": "free"}),
    ];
    let accounts = [
        json!({"id": "codex-a", "provider": "codex"}),
        json!({"id": "codex-b", "provider": "codex"}),
    ];
    let r = coverage_report(&rows, &[], &accounts, now, json!({"planPrices": {"codex": 365}}));
    let session = |id| r["sessions"].as_array().unwrap().iter().find(|s| s["sid"] == id).unwrap();
    assert_eq!(session("small")["actualUsd"], 21.0);
    assert_eq!(session("large")["actualUsd"], 63.0);
    assert!(session("other")["actualUsd"].is_null());
    assert_eq!(session("other")["uncostedRequests"], 1.0);
    assert_eq!(r["accounts"][1]["actualUsdByModel"], json!({}));
    assert_eq!(r["actualCost"]["codex"]["unallocatedUsd"], 84.0);
    assert_eq!(r["actualCost"]["codex"]["actualUsd"], 168.0);
}

#[test]
fn estimated_quota_share_uses_unrounded_units() {
    let now = js::date_parse("2026-11-25T18:00:00Z").unwrap();
    let history = now - 5.0 * 24.0 * HOUR_MS;
    let at = |i: i32| js::iso(history + f64::from(i) * 6.0 * HOUR_MS);
    let mut samples = Vec::new();
    let mut rows = Vec::new();
    for i in 0..8 {
        samples.push(json!({
            "at": at(i), "provider": "codex", "accountId": "codex-test",
            "window": "codex:primary_window", "used": i,
        }));
        if i > 0 {
            rows.push(json!({ "at": at(i), "acct": "codex-test", "model": "priced", "in": 200_000 }));
        }
    }
    // That historical bucket's quota delta cannot be attributed to the priced model alone.
    rows.push(json!({ "at": at(3), "acct": "codex-test", "model": "missing" }));
    let recent = js::iso(now - HOUR_MS);
    rows.push(json!({ "at": recent, "acct": "codex-test", "model": "priced", "in": 1_600 }));
    rows.push(json!({ "at": recent, "acct": "codex-test", "model": "missing" }));
    let accounts = [json!({ "id": "codex-test", "provider": "codex" })];
    let r = coverage_report(&rows, &samples, &accounts, now, json!({
        "valueDays": 2, "bucketHours": 6, "planPrices": {"codex": 365}
    }));
    assert_eq!(r["accounts"][0]["actualCostBasis"], "quota");
    assert_eq!(r["models"][0]["actualUsd"], 24.0);
    assert!(r["models"][1]["actualUsd"].is_null());
    assert_eq!(r["fits"]["codex"]["status"], "ok");
    assert_eq!(r["fits"]["codex"]["observations"], 6);
    assert_eq!(r["models"][0]["estimatedQuotaUnits"], 0.0001);
    assert_eq!(r["models"][0]["shareOfProviderQuota"], 1.0);
    assert!(r["models"][1]["shareOfProviderQuota"].is_null());
}

#[test]
fn value_config() {
    check_cases("value/config.json", |input| {
        let arg = (input != &json!("undefined")).then_some(input);
        let (config, problems) = value::value_config(arg);
        json!({ "config": config.to_value(), "problems": problems })
    });
}

#[test]
fn waste_counts_windows_measured_before_plan_weights_were_recorded_apart() {
    let now = js::date_parse("2026-12-08T00:00:00Z").unwrap();
    let day = 24.0 * HOUR_MS;
    let d0 = now - 25.0 * day;
    let (r1, r2) = (d0 + 2.0 * day, d0 + 9.0 * day);
    let (r3, r4) = (r2 + 7.0 * day, r2 + 14.0 * day);
    // Before plan weights were recorded: the old sample shape, without a weight.
    let old = |id: &str, at: f64, reset: f64, used: i32| json!({
        "at": js::iso(at), "provider": "claude", "accountId": id, "window": "limit:1",
        "used": used, "resetAt": reset,
    });
    let weighed = |id: &str, at: f64, reset: f64, used: i32| json!({
        "at": js::iso(at), "provider": "claude", "accountId": id, "window": "limit:1",
        "used": used, "resetAt": reset, "common": true, "durationSeconds": 604_800,
        "weeklyPlanWeight": { "plan": "max_20x", "weight": 2, "source": "published-weekly" },
    });
    let samples = [
        old("claude-a", d0, r1, 40),
        old("claude-full", d0, r1, 100),
        old("claude-a", r1 + HOUR_MS, r2, 0), // ends at 40% used, weight unknown
        old("claude-full", r1 + HOUR_MS, r2, 0), // ends full: nothing lost whatever the weight
        weighed("claude-a", r1 + 2.0 * HOUR_MS, r2, 100),
        weighed("claude-a", r2 + HOUR_MS, r3, 0), // ends full
        weighed("claude-a", r2 + 2.0 * HOUR_MS, r3, 50),
        weighed("claude-a", r3 + HOUR_MS, r4, 0), // ends half used: 2 units x 50%
    ];
    let accounts = [json!({ "id": "claude-a", "provider": "claude" }), json!({ "id": "claude-full", "provider": "claude" })];
    let r = coverage_report(&[], &samples, &accounts, now, json!({}));
    let waste = |id: &str| r["waste"]["measured"].as_array().unwrap().iter().find(|w| w["id"] == id).unwrap().clone();
    let a = waste("claude-a");
    assert_eq!(a["windowsEnded"], 3, "{a}");
    assert_eq!(a["unusedUnits"], 1.0, "{a}");
    assert_eq!(a["unmeasuredWindows"], 1, "{a}");
    let full = waste("claude-full");
    assert_eq!(full["windowsEnded"], 1, "{full}");
    assert_eq!(full["unusedUnits"], 0.0, "{full}");
    assert!(full.get("unmeasuredWindows").is_none(), "{full}");
}

#[test]
fn waste_counts_a_thirty_day_window_like_a_weekly_one() {
    let now = js::date_parse("2026-12-08T00:00:00Z").unwrap();
    let day = 24.0 * HOUR_MS;
    let month = 30.0 * day;
    let sample = |at: f64, reset: f64, used: i32, seconds: f64| json!({
        "at": js::iso(at), "provider": "codex", "accountId": "codex-month", "window": "codex:primary_window",
        "used": used, "resetAt": reset, "common": true, "durationSeconds": seconds,
        "weeklyPlanWeight": { "plan": "pro", "weight": 20, "source": "tier-estimate" },
    });
    let start = now - 29.0 * day;
    let samples = [
        // Not started: a Codex window's reset floats with each reading until first use.
        sample(start, start + month, 0, 2_592_000.0),
        sample(start + HOUR_MS, start + HOUR_MS + month, 0, 2_592_000.0),
        // First use fixes the reset; the window ends 60% used.
        sample(start + 2.0 * HOUR_MS, start + 2.0 * HOUR_MS + month, 10, 2_592_000.0),
        sample(start + 10.0 * day, start + 2.0 * HOUR_MS + month, 60, 2_592_000.0),
        sample(start + 2.0 * HOUR_MS + month + HOUR_MS, start + 2.0 * HOUR_MS + 2.0 * month, 0, 2_592_000.0),
    ];
    // Ends after `now` are not in yet: measure from a little after the end instead.
    let at = start + 2.0 * HOUR_MS + month + 2.0 * HOUR_MS;
    let accounts = [json!({ "id": "codex-month", "provider": "codex" })];
    let r = coverage_report(&[], &samples, &accounts, at, json!({}));
    let w = r["waste"]["measured"].as_array().unwrap().iter().find(|w| w["id"] == "codex-month").unwrap().clone();
    assert_eq!(w["windowsEnded"], 1, "{w}");
    // A plan weight is per week: the 30-day window held 20 x 30/7 units, 40% of them left.
    assert_eq!(w["unusedUnits"], 34.2857, "{w}");
    assert_eq!(w["ends"][0]["lastUsedPercent"], 60.0, "{w}");
    assert_eq!(w["ends"][0]["durationSeconds"], 2_592_000.0, "{w}");
}

#[test]
fn a_switch_to_a_thirty_day_window_ends_the_weekly_one_early_and_sizes_use_by_window() {
    let now = js::date_parse("2026-12-08T12:00:00Z").unwrap();
    let sample = |hours_ago: f64, used: i32, seconds: f64, reset_in_days: f64| json!({
        "at": js::iso(now - hours_ago * HOUR_MS), "provider": "codex", "accountId": "codex-switch",
        "window": "codex:primary_window", "used": used, "common": true, "durationSeconds": seconds,
        "resetAt": now + reset_in_days * 24.0 * HOUR_MS,
        "weeklyPlanWeight": { "plan": "pro", "weight": 20, "source": "tier-estimate" },
    });
    let samples = [
        sample(5.0, 30, 604_800.0, 3.0),
        sample(4.0, 40, 604_800.0, 3.0),
        // The plan moves to a 30-day window three days before the weekly one would have reset.
        sample(3.0, 0, 2_592_000.0, 30.0),
        sample(2.0, 5, 2_592_000.0, 30.0),
    ];
    let accounts = [json!({ "id": "codex-switch", "provider": "codex",
        "weeklyPlanWeight": { "plan": "pro", "weight": 20, "source": "tier-estimate" } })];
    let r = coverage_report(&[], &samples, &accounts, now, json!({}));
    let w = r["waste"]["measured"].as_array().unwrap().iter().find(|w| w["id"] == "codex-switch").unwrap().clone();
    assert_eq!(w["windowsEnded"], 0, "a window cut short by a plan change expired nothing: {w}");
    let row = r["accounts"].as_array().unwrap().iter().find(|a| a["id"] == "codex-switch").unwrap().clone();
    // 10% of a 20-unit week, then 5% of a 20 x 30/7-unit month.
    assert_eq!(row["knownQuotaUnitsUsed"], 6.2857, "{row}");
}

#[test]
fn ledger_rows_keep_a_thirty_day_header_reading_with_its_length() {
    let headers = json!({ "X-Codex-Primary-Used-Percent": ["12"], "X-Codex-Primary-Window-Minutes": ["43200"],
        "X-Codex-Primary-Reset-At": ["1799348249"] });
    let q = pool_core::ledger::quota_from_headers("codex", Some(&headers)).unwrap();
    assert!(q.get("weekly").is_none(), "{q}");
    assert_eq!(q["main"]["seconds"], 2_592_000.0, "{q}");
    let row = LedgerRow::from_value(&json!({ "at": "2026-12-08T00:00:00Z", "acct": "a", "quota": q }));
    assert_eq!(row.main.map(|m| (m.0, m.2)), Some((12.0, 2_592_000.0)));
}
