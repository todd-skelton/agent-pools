//! What must not count as demand: a window read again after its reset, and hours in which the
//! prompt cache was broken.

use pool_core::cache::BrokenHours;
use pool_core::forecast::{self, replay_samples, ForecastConfig, HOUR};
use pool_core::js;
use pool_core::value::{quota_increments, Reading};
use serde_json::{json, Map, Value};

/// A Codex account's readings around its reset of 2026-12-28, as the pool recorded them: the week
/// that had just ended (34% used) answered once more, three minutes after the new one had.
const BOUNCE: [(&str, f64, f64); 8] = [
    ("2026-12-28T19:28:15.667Z", 33.0, 1799020931000.0),
    ("2026-12-28T23:06:17.708Z", 34.0, 1799020931000.0),
    ("2026-12-28T23:25:24.409Z", 0.0, 1799105123000.0),
    ("2026-12-28T23:28:15.755Z", 34.0, 1799020931000.0),
    ("2026-12-28T23:34:43.395Z", 0.0, 1799105379000.0),
    ("2026-12-29T02:45:00.000Z", 1.0, 1799105379000.0),
    ("2026-12-29T06:45:00.000Z", 2.0, 1799105379000.0),
    ("2026-12-29T12:42:00.000Z", 3.0, 1799105379000.0),
];

fn sample(at: &str, used: f64, reset: f64) -> Value {
    json!({ "at": at, "provider": "codex", "accountId": "a.json", "window": "codex:primary_window", "common": true,
        "durationSeconds": 604800, "used": used, "resetAt": reset })
}

fn units(samples: &[Value]) -> f64 {
    replay_samples(samples, &Map::new(), &[]).events.iter().map(|e| e.units).sum::<f64>() * 100.0
}

fn close(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-9, "{a} is not {b}");
}

#[test]
fn a_window_read_again_after_its_reset_is_not_used_twice() {
    let weight = units(&[sample(BOUNCE[0].0, 0.0, 1.8e12), sample(BOUNCE[1].0, 1.0, 1.8e12)]);
    let samples: Vec<Value> = BOUNCE.iter().map(|(at, used, reset)| sample(at, *used, *reset)).collect();
    // 33 to 34 before the reset, 0 to 3 after it.
    close(units(&samples), 4.0 * weight);
    // What the old window really gained before it was read again still counts.
    let mut late = samples.clone();
    late[3]["used"] = json!(36.0);
    close(units(&late), 6.0 * weight);
    // A reset seen only after the new window was used counts that use, as before.
    close(units(&[sample("2026-12-28T10:00:00Z", 50.0, 1.80e12), sample("2026-12-28T11:00:00Z", 7.0, 1.8006e12)]), 7.0 * weight);
}

#[test]
fn a_window_read_again_after_its_reset_ends_once() {
    let stream: Vec<Reading> = BOUNCE.iter()
        .map(|(at, used, reset_at)| Reading { at: js::date_parse(at).unwrap(), used: *used, reset_at: *reset_at, seconds: 604800.0 })
        .collect();
    let q = quota_increments(&stream);
    let ends: Vec<f64> = q.window_ends.iter().map(|e| e.last_used).collect();
    assert_eq!(ends, [34.0]);
    close(q.increments.iter().map(|i| i.percent).sum(), 4.0);
    assert!(q.refills.is_empty());
}

#[test]
fn hours_with_a_broken_cache_are_left_out_of_demand() {
    let now = js::date_parse("2026-12-29T18:00:00Z").unwrap();
    let reset = now + 48.0 * HOUR;
    let broken = |h: i32| (10..13).contains(&h);
    // Half a percent an hour, eight times that for three hours.
    let history = |spike: bool| -> Vec<Value> {
        let mut used = 0.0;
        (0..96).rev().map(|h| {
            used += if spike && broken(h) { 4.0 } else { 0.5 };
            let mut s = sample(&js::iso(now - f64::from(h) * HOUR - 60_000.0), used, reset);
            s["provider"] = json!("claude");
            s["window"] = json!("limit:1");
            s
        }).collect()
    };
    let accounts = [json!({ "id": "a.json", "provider": "claude", "status": "available", "creditsKnown": true, "creditCount": 0, "credits": [],
        "quotaWindows": [{ "id": "limit:1", "common": true, "scope": "All models", "used": 60, "durationSeconds": 604800, "resetAt": reset }] })];
    let demand = |samples: &[Value], hours: &[i64]| {
        let config = ForecastConfig { broken_hours: BrokenHours::from([("claude".to_string(), hours.iter().copied().collect())]), ..Default::default() };
        forecast::build_forecast(&accounts, samples, &config, now, None, &[], false)["providers"]["claude"]["demand"].clone()
    };
    let hours: Vec<i64> = (0..96).filter(|h| broken(*h)).map(|h| ((now - f64::from(h) * HOUR - 60_000.0) / HOUR).floor() as i64).collect();
    let usual = demand(&history(false), &[]);
    let spiked = demand(&history(true), &[]);
    let corrected = demand(&history(true), &hours);
    let n = |d: &Value, k: &str| d[k].as_f64().unwrap();
    assert!(n(&spiked, "unitsPerHour") > n(&usual, "unitsPerHour") * 1.5);
    for k in ["unitsPerHour", "last24h", "last72h"] {
        assert!((n(&corrected, k) - n(&usual, k)).abs() < 2e-4, "{k}: {corrected} is not {usual}");
    }
    assert_eq!(corrected["brokenCacheHours"], 3);
    assert_eq!(n(&corrected, "observedHours"), n(&usual, "observedHours") - 3.0);
    assert!(usual.get("brokenCacheHours").is_none());
}
