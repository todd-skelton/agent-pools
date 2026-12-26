//! Main windows that are not a week long: a 30-day Codex plan's window is named, redeemed
//! against and checked like a weekly one.

use pool_core::refresh::lifecycle::external_redemptions;
use pool_core::value::{self, ReportInput};
use pool_core::quota;
use serde_json::{json, Map, Value};

const NOW: f64 = 1_800_000_000_000.0;

#[test]
fn a_thirty_day_window_is_named_in_days() {
    let data = json!({ "rate_limit": { "primary_window": { "used_percent": 5, "limit_window_seconds": 2_592_000 } } });
    let windows = quota::quota_windows("codex", &data);
    assert_eq!(windows[0].label, json!("30-day"));
    assert!(windows[0].common);
    let weekly = json!({ "rate_limit": { "primary_window": { "used_percent": 5, "limit_window_seconds": 604_800 } } });
    assert_eq!(quota::quota_windows("codex", &weekly)[0].label, json!("Weekly"));
}

fn read(credits: u32, used: f64, seconds: f64) -> Value {
    json!({
        "id": "codex-a", "provider": "codex", "status": "available",
        "creditsKnown": true, "creditCount": credits,
        "windows": [{ "common": true, "durationSeconds": seconds, "used": used, "resetAt": NOW + 86_400_000.0 }],
    })
}

#[test]
fn a_redemption_outside_the_pool_is_seen_on_a_thirty_day_window_but_a_plan_change_is_not() {
    let month = 2_592_000.0;
    let found = external_redemptions(&[read(2, 60.0, month)], &[read(1, 0.0, month)], None, f64::NAN, NOW);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0]["weeklyUsedBefore"], 60.0);
    let switched = external_redemptions(&[read(2, 60.0, 604_800.0)], &[read(1, 0.0, month)], None, f64::NAN, NOW);
    assert!(switched.is_empty(), "a window that changed length is a plan change: {switched:?}");
}

#[test]
fn only_an_account_on_a_window_that_is_not_weekly_carries_a_window_check() {
    let account = |id: &str, seconds: f64| json!({
        "id": id, "provider": "codex",
        "weeklyPlanWeight": { "plan": "pro", "weight": 20, "source": "tier-estimate" },
        "quotaWindows": [{ "id": "codex:primary_window", "common": true, "used": 0, "durationSeconds": seconds }],
    });
    let accounts = [account("codex-week", 604_800.0), account("codex-month", 2_592_000.0)];
    // The account used its weekly window, then moved to a 30-day one and used 5% of that.
    let hour = 3_600_000.0;
    let sample = |hours_ago: f64, used: i32, seconds: f64| json!({
        "at": pool_core::js::iso(NOW - hours_ago * hour), "provider": "codex", "accountId": "codex-month",
        "window": "codex:primary_window", "used": used, "common": true, "durationSeconds": seconds,
        "resetAt": NOW + 3.0 * 86_400_000.0 + if seconds > 604_800.0 { 27.0 * 86_400_000.0 } else { 0.0 },
        "weeklyPlanWeight": { "plan": "pro", "weight": 20, "source": "tier-estimate" },
    });
    // Use and spend count from the first whole fit bucket (at most 48 hours) after the switch.
    let samples = [
        sample(72.0, 30, 604_800.0),
        sample(71.0, 40, 604_800.0),
        sample(60.0, 0, 2_592_000.0),
        sample(3.0, 5, 2_592_000.0),
    ];
    let (config, _) = value::value_config(None);
    let report = value::build_usage_reports(
        [],
        &ReportInput {
            samples: &samples,
            accounts: &accounts,
            prices: &Value::Null,
            config: &config,
            weights: &Map::new(),
            promotions: &[],
            forecast: None,
            registry: None,
            now: NOW,
        },
    )
    .value_report;
    let row = |id: &str| report["accounts"].as_array().unwrap().iter().find(|a| a["id"] == id).unwrap().clone();
    assert!(row("codex-week").get("windowCheck").is_none());
    let check = row("codex-month")["windowCheck"].clone();
    assert_eq!(check["durationSeconds"], 2_592_000.0, "{check}");
    assert_eq!(check["since"], pool_core::js::iso(NOW - 60.0 * hour), "{check}");
    // Only the 30-day window's 5% (of 20 x 30/7 units) counts, not the weekly 10% before it.
    assert_eq!(check["measuredUnits"], 4.2857, "{check}");
    assert!(check["ratio"].is_null(), "no spend to compare yet: {check}");
}
