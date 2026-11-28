//! Weekly capacity in units of one Plus (Codex) or Pro (Claude) allowance.
//! The observation, not today's billing record, owns the denominator of a percentage.
use serde_json::{json, Map, Value};

pub const FIELD: &str = "weeklyPlanWeight";

pub fn roster_basis(accounts: &[Value]) -> Option<Value> {
    let catalog: Map<_, _> = accounts
        .iter()
        .filter_map(|a| Some((a["id"].as_str()?.to_owned(), a.get(FIELD)?.clone())))
        .collect();
    (!catalog.is_empty()).then_some(Value::Object(catalog))
}

pub fn units(stamp: &Value) -> Option<f64> {
    stamp["weight"]
        .as_f64()
        .filter(|n| n.is_finite() && *n > 0.0)
}

/// `capacityForecast.planWeights` is keyed by provider and billing plan, never auth ID.
/// Unknown or invalid is not a one-account baseline. Prices do not measure allowance.
pub fn resolve(account: &Value, configured: &Value) -> Value {
    let provider = account["provider"].as_str().unwrap_or("");
    let plan = account["plan"]["plan"].as_str();
    let entry = plan.and_then(|p| configured.get(format!("{provider}:{p}")));
    let (weight, source) = if !configured.is_object() {
        (None, "invalid-plan-config")
    } else if let Some(entry) = entry {
        match entry.as_f64().filter(|n| *n > 0.0 && *n <= 1_000_000.0) {
            Some(n) => (Some(n), "plan-config"),
            None => (None, "invalid-plan-config"),
        }
    } else {
        match (provider, plan.unwrap_or("")) {
            ("codex", "plus") | ("claude", "pro") => (Some(1.0), "baseline"),
            // Estimates from the former 5x/20x tiers and the October 29 allowance change.
            // OpenAI does not publish absolute weekly limits or an exact Pro 500 ratio.
            ("codex", "prolite") => (Some(10.0), "tier-estimate"),
            ("codex", "pro") => (Some(20.0), "tier-estimate"),
            ("claude", "max_5x") => (Some(5.0), "published-weekly"),
            ("claude", "max_20x" | "ultra") => (Some(10.0), "published-weekly"),
            _ => (None, "unknown"),
        }
    };
    json!({"plan":plan, "weight":weight, "source":source})
}
