//! Read-only migration of pre-weight quota samples. A billing read is evidence for that
//! account and date, not permission to apply its current tier to its entire history.
use super::{HOUR, WEEK_SECONDS};
use crate::{
    js,
    plan_weight::{self, FIELD},
};
use serde_json::{json, Value};
use std::collections::HashMap;

pub const FILE: &str = "state/weekly-plan-history.json";
pub(super) const SEGMENT: &str = "recoveredWeeklySegment";

struct Span<'a> {
    from: f64,
    until: f64,
    window: &'a str,
    stamp: Value,
}

fn stamp(a: &Value) -> Value {
    if let Some(s) = a.get("stamp") {
        return if s["plan"] == a["plan"] {
            s.clone()
        } else {
            Value::Null
        };
    }
    // The first Codex estimates describe the post-October 29 allowance. They
    // are not evidence for an earlier version of a Pro subscription.
    if a["provider"] == "codex"
        && a["plan"] != "plus"
        && js::date_parse_value(a.get("at")) < 1_793_318_400_000.0
    {
        return Value::Null;
    }
    let (weight, source) = plan_weight::initial_tier(
        a["provider"].as_str().unwrap_or(""),
        a["plan"].as_str().unwrap_or(""),
    );
    json!({"plan":a["plan"], "weight":weight, "source":source})
}

/// Annotate in-memory forecast inputs only. Adjacent snapshots must agree on both tier
/// and denominator. An absence, changed tier/window, unknown weight or missed daily
/// backup breaks the span. Today's config never supplies yesterday's denominator.
pub fn recover(samples: &mut [Value], history: &Value) -> usize {
    if history["format"] != "weekly-plan-history/v1" {
        return 0;
    }
    let Some(snapshots) = history["snapshots"].as_array() else {
        return 0;
    };
    let mut snapshots: Vec<_> = snapshots
        .iter()
        .map(|s| (js::date_parse_value(s.get("checkedAt")), s))
        .filter(|(t, _)| t.is_finite())
        .collect();
    snapshots.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut spans: HashMap<(&str, &str), Vec<Span<'_>>> = HashMap::new();
    for pair in snapshots.windows(2) {
        let [(t1, left), (t2, right)] = pair else {
            unreachable!()
        };
        let (Some(left), Some(right)) = (left["accounts"].as_array(), right["accounts"].as_array())
        else {
            continue;
        };
        if t2 <= t1 || t2 - t1 > 36. * HOUR {
            continue;
        }
        for a in left {
            let (Some(p @ ("claude" | "codex")), Some(id), Some(window)) = (
                a["provider"].as_str(),
                a["id"].as_str(),
                a["window"].as_str(),
            ) else {
                continue;
            };
            let Some(b) = right.iter().find(|b| b["provider"] == p && b["id"] == id) else {
                continue;
            };
            let from = js::date_parse_value(a.get("at"));
            let until = js::date_parse_value(b.get("at"));
            if !(0.0..=24. * HOUR).contains(&(t1 - from))
                || !(0.0..=24. * HOUR).contains(&(t2 - until))
                || !(0.0..=36. * HOUR).contains(&(until - from))
                || b["window"] != window
            {
                continue;
            }
            let basis = stamp(a);
            if plan_weight::units(&basis).is_none()
                || !plan_weight::same_basis(Some(&basis), Some(&stamp(b)))
            {
                continue;
            }
            let entries = spans.entry((p, id)).or_default();
            if let Some(last) = entries.last_mut().filter(|v| {
                v.until == from
                    && v.window == window
                    && plan_weight::same_basis(Some(&v.stamp), Some(&basis))
            }) {
                last.until = until;
            } else if until > from {
                entries.push(Span {
                    from,
                    until,
                    window,
                    stamp: basis,
                });
            }
        }
    }
    let mut native = std::collections::HashSet::new();
    let mut recovered = 0;
    for s in samples {
        let (Some(p), Some(id)) = (s["provider"].as_str(), s["accountId"].as_str()) else {
            continue;
        };
        let key = (p.to_owned(), id.to_owned());
        if s.get(FIELD).is_some() {
            native.insert(key);
            continue;
        }
        if native.contains(&key) || s["common"] != true {
            continue;
        }
        let at = js::date_parse_value(s.get("at"));
        let Some(span) = spans.get(&(p, id)).and_then(|v| {
            v.iter()
                .find(|v| at >= v.from && at <= v.until && s["window"] == v.window)
        }) else {
            continue;
        };
        // Old positional IDs can also mean a five-hour bucket. Without an explicit
        // duration, only claim a weekly reading when it cannot be that shorter bucket.
        let weekly = match s.get("durationSeconds") {
            Some(d) => d.as_f64() == Some(WEEK_SECONDS),
            None => s["resetAt"]
                .as_f64()
                .is_some_and(|r| r - at > 5. * HOUR && r - at <= 168. * HOUR),
        };
        if !weekly {
            continue;
        }
        let (basis, segment) = (span.stamp.clone(), span.from);
        s[FIELD] = basis;
        s["durationSeconds"] = json!(WEEK_SECONDS);
        s[SEGMENT] = json!(segment);
        recovered += 1;
    }
    recovered
}
