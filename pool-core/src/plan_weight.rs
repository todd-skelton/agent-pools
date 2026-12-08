//! Weekly capacity in units of one Plus (Codex) or Pro (Claude) allowance.
//! The observation, not today's billing record, owns the denominator of a percentage.
use serde_json::{json, Map, Value};
use std::collections::HashMap;

pub const FIELD: &str = "weeklyPlanWeight";
pub const OBSERVATION: &str = "weeklyAllowanceObservation";

/// A new source for the same tier and numeric allowance does not change the
/// denominator. Missing stamps, on the other hand, are the old unit system.
pub fn same_basis(left: Option<&Value>, right: Option<&Value>) -> bool {
    match (left, right) {
        (Some(a), Some(b)) => a["plan"] == b["plan"] && units(a) == units(b),
        (None, None) => true,
        _ => false,
    }
}

/// Only the common seven-day allowance is comparable. Not extra_usage, a model cap,
/// remaining dollars, checkout price or a reset credit's price.
pub fn weekly_allowance(provider: &Value, usage: &Value) -> Option<f64> {
    (provider == "claude")
        .then(|| usage.pointer("/seven_day/limit_dollars")?.as_f64())
        .flatten()
        .filter(|v| v.is_finite() && *v > 0.)
}

pub fn roster_basis(accounts: &[Value]) -> Option<Value> {
    let catalog: Map<_, _> = accounts
        .iter()
        .filter_map(|a| Some((a["id"].as_str()?.to_owned(), a.get(FIELD)?.clone())))
        .collect();
    (!catalog.is_empty()).then_some(Value::Object(catalog))
}

/// The units one window holds. A plan weight is an allowance per week, so a 30-day window
/// holds 30/7 of it and an account's natural supply per hour does not depend on its window.
pub fn window_units(weight: f64, duration_seconds: Option<f64>) -> f64 {
    match duration_seconds {
        Some(d) if d.is_finite() && d > 0.0 => weight * (d / crate::quota::WEEK_SECONDS),
        _ => weight,
    }
}

pub fn units(stamp: &Value) -> Option<f64> {
    stamp["weight"]
        .as_f64()
        .filter(|n| n.is_finite() && *n > 0.0)
}

/// Initial weekly-unit catalog. Historical v1 migration uses these ratios as they
/// stood at cutover; future revisions should replace the live catalog, not edit this one.
pub(crate) fn initial_tier(provider: &str, plan: &str) -> (Option<f64>, &'static str) {
    match (provider, plan) {
        ("codex", "plus") | ("claude", "pro") => (Some(1.0), "baseline"),
        // Estimates from the former 5x/20x tiers and the October 29 allowance change.
        ("codex", "prolite") => (Some(10.0), "tier-estimate"),
        ("codex", "pro") => (Some(20.0), "tier-estimate"),
        ("claude", "max_5x") => (Some(5.0), "published-weekly"),
        ("claude", "max_20x" | "ultra") => (Some(10.0), "published-weekly"),
        _ => (None, "unknown"),
    }
}

/// `capacityForecast.planWeights` is keyed by provider and billing plan, never auth ID.
/// Unknown or invalid is not a one-account baseline. Prices do not measure allowance.
pub fn resolve(account: &Value, configured: &Value) -> Value {
    let provider = account["provider"].as_str().unwrap_or("");
    let plan = account["plan"]["plan"].as_str();
    let is_baseline = matches!(
        (provider, plan),
        ("codex", Some("plus")) | ("claude", Some("pro"))
    );
    let entry = plan.and_then(|p| configured.get(format!("{provider}:{p}")));
    let (weight, source) = if !configured.is_object() {
        (None, "invalid-plan-config")
    } else if let Some(entry) = entry {
        match entry.as_f64().filter(|n| *n > 0.0 && *n <= 1_000_000.0) {
            Some(n) if is_baseline && n != 1. => (None, "invalid-plan-config"),
            Some(n) => (Some(n), "plan-config"),
            None => (None, "invalid-plan-config"),
        }
    } else {
        initial_tier(provider, plan.unwrap_or(""))
    };
    json!({"plan":plan, "weight":weight, "source":source})
}

/// Compare like-for-like amounts from the same provider. Prefer a directly observed
/// baseline; absent that, a published or configured tier can anchor the conversion.
/// A peer supplies evidence for its entire tier, not an account-specific exception.
pub fn assign(accounts: &mut [Value], config: &Value, now: f64, max_age: f64) {
    let mut amounts: HashMap<&str, Option<f64>> = HashMap::new();
    let mut anchors = Vec::new();
    for a in accounts.iter() {
        let o = &a[OBSERVATION];
        let Some(plan) = a["plan"]["plan"].as_str() else {
            continue;
        };
        let age = now - crate::js::date_parse_value(o.get("observedAt"));
        if a["provider"] != "claude"
            || a["disabled"] == true
            || a["planError"].is_string()
            || o["plan"] != plan
            || !(0.0..=max_age).contains(&age)
        {
            continue;
        }
        let Some(usd) = o["usd"].as_f64().filter(|v| v.is_finite() && *v > 0.) else {
            continue;
        };
        let amount = amounts.entry(plan).or_insert(Some(usd));
        if *amount != Some(usd) {
            *amount = None;
        }
    }
    for a in accounts.iter().filter(|a| a["provider"] == "claude") {
        let Some(plan) = a["plan"]["plan"].as_str() else {
            continue;
        };
        let Some(Some(usd)) = amounts.get(plan) else {
            continue;
        };
        let stamp = resolve(a, config);
        if let Some(w) = units(&stamp) {
            anchors.push((plan == "pro", usd / w));
        }
    }
    let has_pro = anchors.iter().any(|(pro, _)| *pro);
    let candidates: Vec<_> = anchors
        .iter()
        .filter(|(pro, _)| *pro == has_pro)
        .map(|(_, n)| *n)
        .collect();
    let baseline = candidates.first().copied().filter(|b| {
        amounts.get("pro") != Some(&None)
            && b.is_finite()
            && *b > 0.
            && candidates.iter().all(|n| (n / b - 1.).abs() < 1e-6)
    });
    let stamps: Vec<_> = accounts
        .iter()
        .map(|a| {
            let stamp = resolve(a, config);
            let Some(plan) = a["plan"]["plan"].as_str() else {
                return stamp;
            };
            if a["provider"] != "claude"
                || matches!(
                    stamp["source"].as_str(),
                    Some("plan-config" | "invalid-plan-config" | "baseline")
                )
            {
                return stamp;
            }
            match (amounts.get(plan), baseline) {
                (Some(None), _) => {
                    json!({"plan":plan,"weight":null,"source":"conflicting-weekly-allowances"})
                }
                (Some(Some(usd)), Some(b))
                    if units(&stamp).is_some_and(|w| (usd / b / w - 1.).abs() < 1e-6) =>
                {
                    stamp
                }
                (Some(Some(usd)), Some(b))
                    if (usd / b).is_finite() && usd / b > 0. && usd / b <= 1_000_000. =>
                {
                    json!({"plan":plan,"weight":usd/b,"source":"provider-weekly"})
                }
                _ => stamp,
            }
        })
        .collect();
    for (a, stamp) in accounts.iter_mut().zip(stamps) {
        a[FIELD] = stamp;
    }
}
