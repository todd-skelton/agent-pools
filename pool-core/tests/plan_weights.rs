use pool_core::forecast::{replay_samples, supply_for};
use pool_core::{
    forecast, js,
    plan_weight::{assign, resolve, weekly_allowance, FIELD, OBSERVATION},
    refresh::{adapters::claude_plan, notify::usage_samples},
    value,
};
use serde_json::{json, Map, Value};

#[test]
fn learns_and_revises_an_unlisted_tier_from_common_weekly_allowances() {
    let now = 1_800_000_000_000.;
    let obs = |plan, usd| {
        json!({"provider":"claude","plan":{"plan":plan},
        "weeklyAllowanceObservation":{"plan":plan,"usd":usd,"observedAt":js::iso(now)}})
    };
    let peer = json!({"provider":"claude","plan":{"plan":"future"}});
    let mut a = [obs("pro", 15), obs("future", 105), peer];
    let config = json!({});
    assign(&mut a, &config, now, forecast::HOUR);
    assert_eq!(a[1][FIELD], a[2][FIELD]);
    assert_eq!(a[1][FIELD]["weight"], 7.);
    assert_eq!(a[1][FIELD]["source"], "provider-weekly");
    a[1][OBSERVATION]["usd"] = json!(135);
    assign(&mut a, &config, now, forecast::HOUR);
    assert_eq!(a[2][FIELD]["weight"], 9.);
    assign(&mut a, &config, now + 2. * forecast::HOUR, forecast::HOUR);
    assert!(a[2][FIELD]["weight"].is_null());
    a[2][OBSERVATION] = obs("future", 30)[OBSERVATION].clone();
    assign(&mut a, &config, now, forecast::HOUR);
    assert_eq!(a[1][FIELD]["source"], "conflicting-weekly-allowances");
    assert_eq!(a[1][FIELD], a[2][FIELD]);
    assign(&mut a, &json!({"claude:future":8}), now, forecast::HOUR);
    assert_eq!(a[1][FIELD]["weight"], 8.);
    assert_eq!(a[1][FIELD], a[2][FIELD]);
    let usage = json!({"seven_day":{"limit_dollars":null,"used_dollars":12},
        "extra_usage":{"monthly_limit":300},"seven_day_opus":{"limit_dollars":90}});
    assert_eq!(weekly_allowance(&json!("claude"), &usage), None);
    let usage = json!({"seven_day":{"limit_dollars":100}});
    assert_eq!(weekly_allowance(&json!("claude"), &usage), Some(100.));
    assert_eq!(weekly_allowance(&json!("codex"), &usage), None);
}

fn account(id: &str, plan: &str, weight: Value) -> Value {
    json!({"provider":"codex","id":id,"plan":{"plan":plan},
        "weeklyPlanWeight":{"plan":plan,"weight":weight,"source":"plan-config"},
        "quotaWindows":[{"id":"weekly","common":true,"used":20,"durationSeconds":604800}]})
}

#[test]
fn supply_uses_the_same_refreshed_tier_for_different_auth_filenames() {
    let accounts = [
        account("a-prolite.json", "pro", json!(20)),
        account("b-pro.json", "pro", json!(20)),
    ];
    // A legacy account-level override cannot split two members of the same current tier.
    let legacy = json!({"a-prolite.json":0.25});
    let rows = supply_for(
        &accounts,
        "codex",
        "weekly",
        legacy.as_object().unwrap(),
        false,
    );
    assert_eq!(
        rows.iter().map(|r| r.weight).collect::<Vec<_>>(),
        [20., 20.]
    );
}

#[test]
fn an_upgrade_starts_a_new_series_and_does_not_reprice_old_usage() {
    let a = account("a-prolite.json", "pro", json!(20));
    let sample = |hour, used, plan, weight| {
        json!({"at":format!("2026-11-28T{hour:02}:00:00Z"),
        "provider":"codex","accountId":a["id"],"window":"weekly","used":used,
        "weeklyPlanWeight":{"plan":plan,"weight":weight,"source":"plan-config"}})
    };
    let samples = [
        sample(1, 20, "plus", 1),
        sample(2, 30, "plus", 1),
        sample(3, 2, "pro", 20),
        sample(4, 12, "pro", 20),
    ];
    let r = replay_samples(&samples, &Map::new(), &[a]);
    assert_eq!(
        r.events.iter().map(|e| e.units).collect::<Vec<_>>(),
        [0.1, 2.]
    );
}

#[test]
fn catalog_is_scoped_to_reported_tier_not_price_or_account() {
    for (tier, kind, expected) in [
        ("default_claude_ai", "claude_pro", "pro"),
        ("default_claude_ai_max_20x", "claude_max", "max_20x"),
        ("", "claude_ultra", "ultra"),
    ] {
        let profile = json!({"organization":{"rate_limit_tier":tier, "organization_type":kind}});
        assert_eq!(claude_plan(&profile).unwrap()["plan"], expected);
    }
    let config = json!({"claude:pilot_v2":12, "codex:pilot_v2":3, "a-pro.json":90});
    let raw = json!({"organization":{"rate_limit_tier":"default_claude_pilot_v2", "organization_type":"claude_max"}});
    let mut a = json!({"provider":"claude", "id":"a-pro.json", "plan":claude_plan(&raw).unwrap()});
    assert_eq!(resolve(&a, &config)["weight"], 12.0);
    a["provider"] = json!("codex");
    assert_eq!(resolve(&a, &config)["weight"], 3.0);
    a["plan"]["price"] = json!({"usdPerMonth":500});
    assert!(resolve(&a, &json!({}))["weight"].is_null());
    assert!(resolve(&a, &json!({"codex:pilot_v2":0}))["weight"].is_null());
    a["plan"]["plan"] = json!("pro");
    assert_eq!(resolve(&a, &config)["source"], "tier-estimate");
    for (provider, plan, weight) in [
        ("codex", "plus", 1.),
        ("claude", "pro", 1.),
        ("claude", "max_5x", 5.),
        ("claude", "max_20x", 10.),
        ("claude", "ultra", 10.),
    ] {
        a["provider"] = json!(provider);
        a["plan"]["plan"] = json!(plan);
        assert_eq!(resolve(&a, &config)["weight"], weight);
    }
}

#[test]
fn value_and_forecast_agree_on_revised_allowances_even_with_unchanged_quota() {
    let mut roster = vec![account("a-prolite.json", "pilot", json!(2))];
    let mut samples = Vec::new();
    let mut previous = vec![];
    let t = js::date_parse_value(Some(&json!("2026-11-27T00:00:00Z")));
    for (i, (weight, used)) in [(2, 20), (2, 30), (4, 30), (4, 40)].into_iter().enumerate() {
        roster[0][FIELD]["weight"] = json!(weight);
        roster[0]["quotaWindows"][0]["used"] = json!(used);
        let batch = usage_samples(&previous, &roster, t + i as f64 * forecast::HOUR);
        assert_eq!(batch.len(), 1);
        samples.extend(batch);
        previous = roster.clone();
    }
    let empty = Map::new();
    let replay = replay_samples(&samples, &empty, &roster);
    assert_eq!(
        replay.events.iter().map(|e| e.units).collect::<Vec<_>>(),
        [0.2, 0.4]
    );
    let now = t + 4.0 * forecast::HOUR;
    let settings = forecast::ForecastConfig::default();
    let doc = forecast::build_forecast(&roster, &samples, &settings, now, None, &[], false);
    assert_eq!(doc["providers"]["codex"]["supply"]["weightedAccounts"], 4.0);
    let (config, _) = value::value_config(None);
    let report = value::build_usage_reports(
        [],
        &value::ReportInput {
            samples: &samples,
            accounts: &roster,
            prices: &Value::Null,
            config: &config,
            weights: &empty,
            promotions: &[],
            forecast: None,
            registry: None,
            now,
        },
    );
    let row = &report.value_report["accounts"][0];
    assert_eq!(row["weight"], 4.0);
    assert_eq!(row["quotaUnitsUsed"], 0.6);
    assert_eq!(row["weeklyPercentUsed"], 20.0);
}

#[test]
fn a_thirty_day_window_holds_thirty_sevenths_of_a_weekly_plan_weight() {
    let weekly = account("a-pro.json", "pro", json!(20));
    let mut monthly = account("b-pro.json", "pro", json!(20));
    monthly["quotaWindows"][0] = json!({"id":"codex:primary_window","common":true,"used":10,"durationSeconds":2_592_000});
    let t = js::date_parse_value(Some(&json!("2026-12-08T00:00:00Z")));
    let before = [weekly.clone(), monthly.clone()];
    let mut samples = usage_samples(&[], &before, t);
    monthly["quotaWindows"][0]["used"] = json!(13);
    let roster = [weekly, monthly];
    samples.extend(usage_samples(&before, &roster, t + forecast::HOUR));
    let window = 20.0 * 30.0 / 7.0;

    let replay = replay_samples(&samples, &Map::new(), &roster);
    let units: Vec<f64> = replay.events.iter().map(|e| e.units).collect();
    assert_eq!(units.len(), 1, "the 30-day account's use counts as demand: {units:?}");
    assert!((units[0] - window * 0.03).abs() < 1e-9, "{units:?}");

    let rows = supply_for(&roster, "codex", "codex:primary_window", &Map::new(), true);
    assert_eq!(rows.len(), 2, "a 30-day main window is supply, not left out");
    assert!((rows[1].weight - window).abs() < 1e-9);

    let doc = forecast::build_forecast(&roster, &samples, &Default::default(), t + 2.0 * forecast::HOUR, None, &[], false);
    let supply = &doc["providers"]["codex"]["supply"];
    assert_eq!(supply["accounts"], 2);
    assert_eq!(supply["weightedAccounts"], 40.0, "a 20x plan counts 20 whatever its window");
    assert_eq!(supply["naturalUnitsPerHour"], js::round(40.0 / 168.0 * 1e5) / 1e5);
    let remaining = supply["remainingUnits"].as_f64().unwrap();
    assert!((remaining - (16.0 + window * 0.87)).abs() < 1e-3, "{remaining}");
}

#[test]
fn unknown_weight_blocks_only_its_provider_until_configured() {
    let mut a = account("new-pro.json", "unseen", Value::Null);
    let mut b = account("b.json", "pro", json!(1));
    b["provider"] = json!("claude");
    let run = |accounts: &[Value]| {
        forecast::build_guided_forecast(
            accounts,
            &[],
            &Default::default(),
            1_800_000_000_000.,
            None,
            &[],
            true,
        )
    };
    let doc = run(&[a.clone(), b.clone()]);
    let f = &doc["providers"]["codex"];
    assert_eq!(f["reason"], "unknown-plan-weight");
    assert!(f["guidance"].is_null() && f["pace"].is_null() && f["refillDemand"].is_null());
    assert_eq!(
        doc["providers"]["claude"]["supply"]["weightedAccounts"],
        1.0
    );
    a[FIELD] = resolve(&a, &json!({"codex:unseen":7}));
    assert_eq!(
        run(&[a, b])["providers"]["codex"]["supply"]["weightedAccounts"],
        7.0
    );
}

#[test]
fn migration_leaves_unweighted_usage_unknown_instead_of_counting_it_as_zero() {
    let mut a = account("a-prolite.json", "pro", json!(20));
    let t = js::date_parse_value(Some(&json!("2026-11-27T00:00:00Z")));
    let old = |hour, used| {
        json!({"at":js::iso(t+hour*forecast::HOUR), "used":used,
        "provider":"codex","accountId":"a-prolite.json","window":"codex:primary_window"})
    };
    let mut samples = vec![old(0., 10), old(1., 15)];
    let roster = [a.clone()];
    samples.extend(usage_samples(&[], &roster, t + 2. * forecast::HOUR));
    a["quotaWindows"][0]["used"] = json!(30);
    let now = t + 3. * forecast::HOUR;
    let current = [a];
    samples.extend(usage_samples(&roster, &current, now));
    let (config, _) = value::value_config(None);
    let report = value::build_usage_reports(
        [],
        &value::ReportInput {
            samples: &samples,
            accounts: &current,
            prices: &Value::Null,
            config: &config,
            weights: &Map::new(),
            promotions: &[],
            forecast: None,
            registry: None,
            now,
        },
    );
    let row = &report.value_report["accounts"][0];
    assert!(row["quotaUnitsUsed"].is_null());
    assert_eq!(row["knownQuotaUnitsUsed"], 2.0);
    let r = replay_samples(&samples, &Map::new(), &current);
    assert_eq!(r.events.iter().map(|e| e.units).collect::<Vec<_>>(), [2.0]);
}

#[test]
fn archived_plans_recover_only_comparable_weekly_readings() {
    let t = 1_800_000_000_000.;
    let at = |h: u32| js::iso(t + h as f64 * forecast::HOUR);
    let snapshot = |h, plan| {
        json!({"checkedAt":at(h),"accounts":[
        {"provider":"codex","id":"a","at":at(h),"window":"weekly","plan":plan}]})
    };
    let history = json!({"format":"weekly-plan-history/v1","snapshots":[
        snapshot(0,"prolite"),snapshot(12,"prolite"),snapshot(24,"pro"),
        snapshot(36,"pro"),snapshot(96,"pro"),snapshot(108,"pro")]});
    let row = |h, used| {
        json!({"at":at(h),"provider":"codex","accountId":"a","window":"weekly",
        "used":used,"common":true,"resetAt":t+120.*forecast::HOUR})
    };
    let mut rows = vec![
        row(1, 10),
        row(2, 20),
        row(3, 30),
        row(4, 40),
        row(16, 50),
        row(25, 60),
        row(26, 70),
        row(60, 75),
        row(100, 80),
        row(101, 90),
    ];
    rows[2]["resetAt"] = json!(t + 7. * forecast::HOUR); // Could instead be the session bucket.
    rows[3]["common"] = json!(false); // Model cap.
    assert_eq!(forecast::history::recover(&mut rows, &history), 6);
    assert_eq!(rows[0][FIELD]["weight"], 10.);
    assert_eq!(rows[5][FIELD]["weight"], 20.);
    for i in [2, 3, 4, 7] {
        assert!(rows[i].get(FIELD).is_none());
    }
    let current = [account("a", "pro", json!(20))];
    let replay = replay_samples(&rows, &Map::new(), &current);
    assert_eq!(
        replay.events.iter().map(|e| e.units).collect::<Vec<_>>(),
        [1., 2., 2.]
    );
    let doc = forecast::build_forecast(
        &current,
        &rows,
        &Default::default(),
        t + 103. * forecast::HOUR,
        None,
        &[],
        false,
    );
    let f = &doc["providers"]["codex"];
    assert_eq!(f["demand"]["observedHours"], 3.);
    assert!(f["demand"]["unitsPerHour"].is_null());
    assert!(f["projection"]["demandToNaturalSupply"].is_null());
    assert_eq!(f["supply"]["weightedAccounts"], 20.);
    assert_eq!(f["demandEvidence"], "insufficient-weekly-observations");
}

#[test]
fn measured_zero_remains_zero() {
    let t = 1_800_000_000_000.;
    let a = account("a", "pro", json!(20));
    let rows = usage_samples(&[], std::slice::from_ref(&a), t);
    let doc = forecast::build_forecast(
        &[a],
        &rows,
        &Default::default(),
        t + 24. * forecast::HOUR,
        None,
        &[],
        false,
    );
    let f = &doc["providers"]["codex"];
    assert!(f.get("demandEvidence").is_none());
    assert_eq!(f["demand"]["unitsPerHour"], 0.);
    assert_eq!(f["projection"]["demandToNaturalSupply"], 0.);
}

#[test]
fn claude_reused_index_is_not_a_weekly_measurement_and_native_stamps_win() {
    let t = 1_800_000_000_000.;
    let at = |h| js::iso(t + h as f64 * forecast::HOUR);
    let snapshot = |h| {
        json!({"checkedAt":at(h),"accounts":[{"provider":"claude","id":"c",
        "plan":"max_20x","at":at(h),"window":"limit:0"}]})
    };
    let history = json!({"format":"weekly-plan-history/v1","snapshots":[snapshot(0),snapshot(12)]});
    let row = |h, used| {
        json!({"at":at(h),"provider":"claude","accountId":"c",
        "window":"limit:0","common":true,"used":used,"resetAt":t+100.*forecast::HOUR})
    };
    let mut rows = vec![
        row(1, 5),
        row(2, 10),
        row(3, 15),
        row(4, 20),
        row(5, 25),
        row(6, 30),
    ];
    rows[1]["resetAt"] = json!(t + 5. * forecast::HOUR);
    rows[2]["common"] = json!(false);
    rows[4][FIELD] = json!({"plan":"new","weight":17,"source":"provider-weekly"});
    rows[4]["durationSeconds"] = json!(604800);
    assert_eq!(forecast::history::recover(&mut rows, &history), 2);
    assert_eq!(rows[0][FIELD]["weight"], 10.);
    assert_eq!(rows[3][FIELD]["weight"], 10.);
    assert_eq!(rows[4][FIELD]["weight"], 17);
    for i in [1, 2, 5] {
        assert!(rows[i].get(FIELD).is_none());
    }
    assert_eq!(forecast::history::recover(&mut rows, &history), 0);
}
