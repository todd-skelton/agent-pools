//! Routing order (routing.mjs `rankAccounts`) and the banked-credit choice
//! (`chooseReset`, with `accountOut`, `refillNeedMs` and `refillRunwayOk`).
//!
//! These decide when a banked credit is spent, so they follow the JavaScript expression by
//! expression, including its floating-point order of operations.

use crate::js;
use crate::quota::WEEK_SECONDS;
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

const HOUR_MS: f64 = 3_600_000.0;
const DAY_MS: f64 = 24.0 * HOUR_MS;

/// Codex resets only: an account whose own refill is under a day away keeps its credit.
pub const EARLY_MIN_REFILL_MS: f64 = DAY_MS;

/// How far short of a full window a Codex reset may read and still be the floating reset of a
/// window that has not started. Usage is read every two minutes, so this covers read latency
/// and clock skew, and releases a started window whose use still rounds to 0% within minutes.
pub const NOT_STARTED_SLACK_MS: f64 = 10.0 * 60_000.0;

/// Only a listed, dated general reset can drive dispatch. Do not use a credit
/// count, a model grant, or the forecast's extrapolated inventory here.
pub(crate) fn live_reset_expiry(a: &Value) -> Option<f64> {
    if a["provider"] != "codex" || a["creditsKnown"] != true || a["disabled"] == true || a["usageStale"] == true {
        return None;
    }
    let first = a["credits"].as_array()?.first()?;
    let expiry = js::expiry_ms(js::coalesce([first.get("expires_at"), first.get("expiresAt")]));
    expiry.is_finite().then_some(expiry)
}

pub(crate) fn reset_dispatch_ready(a: &Value) -> bool {
    a["status"] == "available" && a["routingStatus"] == "ready" && a["remaining"].as_f64().is_some_and(|r| r > 0.0)
}

/// One account as routing reads it, from a pool-state account (`/api/status` shape).
#[derive(Clone, Debug)]
pub struct Account {
    pub id: String,
    pub provider: Option<String>,
    pub disabled: bool,
    pub status: Option<String>,
    pub credits_known: bool,
    /// `creditCount`, as a number (`NaN` when missing, as JavaScript's subtraction sees it).
    pub credit_count: f64,
    /// `remaining` when a number.
    pub remaining: Option<f64>,
    /// `rankReset` when a finite number.
    pub rank_reset: Option<f64>,
    /// `rankRemaining` as stored (`?? Infinity` and `Number.isFinite` read it differently).
    pub rank_remaining: Option<Value>,
    pub windows: Vec<Window>,
    pub credits: Vec<Value>,
    /// Model caps (`quotaWindows` rows that are not `common`, a day or longer).
    pub model_windows: Vec<Window>,
    /// `modelCredits`: grants that reset a model's cap without refilling the whole weekly quota.
    pub model_credits: Vec<Value>,
}

#[derive(Clone, Debug)]
pub struct Window {
    pub common: bool,
    pub duration_seconds: Option<f64>,
    pub used: Option<f64>,
    /// `resetAt` in milliseconds, when a finite number.
    pub reset_at: Option<f64>,
}

fn rows(ws: Option<&Value>) -> Vec<Window> {
    match ws {
        Some(Value::Array(ws)) => ws
            .iter()
            .map(|w| Window {
                common: js::truthy(js::get(Some(w), "common")),
                duration_seconds: js::number(js::get(Some(w), "durationSeconds")),
                used: js::number(js::get(Some(w), "used")),
                reset_at: js::finite(js::get(Some(w), "resetAt")),
            })
            .collect(),
        _ => Vec::new(),
    }
}

impl Account {
    pub fn from_value(a: &Value) -> Account {
        let a = Some(a);
        let s = |k| js::get(a, k).and_then(Value::as_str).map(str::to_string);
        Account {
            id: js::to_string(js::get(a, "id")),
            provider: s("provider"),
            disabled: js::truthy(js::get(a, "disabled")),
            status: s("status"),
            credits_known: js::truthy(js::get(a, "creditsKnown")),
            credit_count: js::to_number(js::get(a, "creditCount")),
            remaining: js::number(js::get(a, "remaining")),
            rank_reset: js::finite(js::get(a, "rankReset")),
            rank_remaining: js::get(a, "rankRemaining").cloned(),
            windows: rows(js::get(a, "windows")),
            credits: match js::get(a, "credits") {
                Some(Value::Array(cs)) => cs.clone(),
                _ => Vec::new(),
            },
            model_windows: rows(js::get(a, "quotaWindows"))
                .into_iter()
                .filter(|w| !w.common && w.duration_seconds.is_some_and(|d| d >= 86_400.0))
                .collect(),
            model_credits: match js::get(a, "modelCredits") {
                Some(Value::Array(cs)) => cs.clone(),
                _ => Vec::new(),
            },
        }
    }

    fn status_is(&self, any: &[&str]) -> bool {
        self.status.as_deref().is_some_and(|s| any.contains(&s))
    }

    /// `Number.isFinite(a.rankRemaining)`.
    fn rank_remaining_finite(&self) -> Option<f64> {
        js::finite(self.rank_remaining.as_ref())
    }

    /// The main windows: all-models and a week or longer (weekly, or 30-day on such a plan).
    fn main(&self) -> impl Iterator<Item = &Window> {
        self.windows
            .iter()
            .filter(|w| w.common && w.duration_seconds.is_some_and(|d| d >= WEEK_SECONDS))
    }

    /// The most used main window, when every one reads.
    fn all_model_used(&self) -> Option<f64> {
        let main: Vec<f64> = self.main().map(|w| w.used.filter(|u| u.is_finite())).collect::<Option<_>>()?;
        main.into_iter().reduce(f64::max)
    }

    /// A Codex window starts its clock on first use; until then it reads 0% used and its reset
    /// floats a full window ahead of each reading. Every main window must read that way.
    fn window_not_started(&self, now: f64) -> bool {
        let mut main = self.main().peekable();
        self.provider.as_deref() == Some("codex")
            && main.peek().is_some()
            && main.all(|w| {
                let (Some(d), Some(reset)) = (w.duration_seconds, w.reset_at) else { return false };
                w.used == Some(0.0) && reset - now >= d * 1000.0 - NOT_STARTED_SLACK_MS
            })
    }

    /// Out of some model's cap (and so unable to serve that model) though perhaps not out of
    /// all-model quota.
    fn model_out(&self, headroom_percent: f64) -> bool {
        self.model_windows
            .iter()
            .any(|w| w.used.is_some_and(|u| u.is_finite() && u >= 100.0 - headroom_percent))
    }
}

/// The session window's key in a grant's `clears`; any other key besides the all-model weekly
/// is a model's cap.
const CLAUDE_SESSION: &str = "five_hour";
const CLAUDE_FABLE_WEEKLY: &str = "seven_day_overage_included";
// Anthropic's Fable launch offer refunds the weekly usage spent on Fable, whose cap is half
// the shared weekly quota: https://support.claude.com/en/articles/17506494
pub(crate) const CLAUDE_FABLE_WEEKLY_SHARE: f64 = 0.5;

/// Added usable capacity in weekly percentage points, and the refill share for the runway check.
/// Wait for the cap the credit clears unless the credit is within a day of expiry.
fn model_credit_gain(a: &Account, c: &Value, headroom_percent: f64, now: f64) -> Option<(f64, f64)> {
    if !a.status_is(&["available", "exhausted"]) {
        return None;
    }
    let all_used = a.all_model_used()?;
    let clears = js::values(js::get(Some(c), "clears"));
    let percent = js::get(Some(c), "percent_used");
    let urgent = credit_expiry(c) <= now + DAY_MS;
    if a.provider.as_deref() == Some("claude")
        && clears.iter().any(|k| k.as_str() == Some(CLAUDE_FABLE_WEEKLY))
    {
        let used = js::finite(js::get(percent, CLAUDE_FABLE_WEEKLY))?;
        let refund = (used.clamp(0.0, 100.0) * CLAUDE_FABLE_WEEKLY_SHARE).min(all_used);
        return (refund > 0.0 && (urgent || used >= 100.0 - headroom_percent))
            .then_some((refund, refund / 100.0));
    }
    // With no known refund into the shared weekly window, a scoped credit can only unlock
    // quota the account still has.
    let headroom = 100.0 - all_used;
    if headroom <= headroom_percent.max(0.0) {
        return None;
    }
    let cap_used = clears
        .iter()
        .filter_map(|k| k.as_str())
        .filter(|k| *k != CLAUDE_SESSION && *k != crate::banks::CLAUDE_ALL_MODEL_WEEKLY)
        .map(|k| js::finite(js::get(percent, k)).unwrap_or(0.0))
        .reduce(f64::max)?;
    if urgent {
        let gain = cap_used.min(headroom);
        return (gain > 0.0).then_some((gain, 1.0));
    }
    (cap_used >= 100.0 - headroom_percent).then_some((headroom, 1.0))
}

/// A refill provider's demand for `refillNeedMs`: weighted account-units per hour.
#[derive(Clone, Debug, Default)]
pub struct RefillDemand {
    pub units_per_hour: Option<f64>,
    pub weights: HashMap<String, Value>,
}

/// A provider's reset policy (resets.mjs `resetPolicy`), plus what refresh adds to it.
#[derive(Clone, Debug)]
pub struct Policy {
    pub provider: String,
    /// `"reset"` (Codex) or `"refill"` (Claude).
    pub redemption: String,
    pub trigger: String,
    pub headroom_percent: f64,
    pub max_runway_percent: Option<f64>,
    pub expected_count: f64,
    pub refill_demand: Option<RefillDemand>,
    pub drain_first: Option<HashMap<String, f64>>,
}

impl Policy {
    pub fn from_value(p: &Value) -> Policy {
        let p = Some(p);
        let s = |k| {
            js::get(p, k)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        Policy {
            provider: s("provider"),
            redemption: s("redemption"),
            trigger: s("trigger"),
            headroom_percent: js::to_number(js::get(p, "headroomPercent")),
            max_runway_percent: js::number(js::get(p, "maxRunwayPercent")),
            expected_count: js::to_number(js::get(p, "expectedCount")),
            refill_demand: js::get(p, "refillDemand")
                .filter(|d| !d.is_null())
                .map(|d| RefillDemand {
                    units_per_hour: js::number(js::get(Some(d), "unitsPerHour")),
                    weights: match js::get(Some(d), "weights") {
                        Some(Value::Object(m)) => {
                            m.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
                        }
                        _ => HashMap::new(),
                    },
                }),
            drain_first: None,
        }
    }
}

/// `accountOut(a, { trigger, headroomPercent })`. The `"weekly"` trigger reads the account's
/// main window, whatever its length.
pub fn account_out(a: &Account, trigger: &str, headroom_percent: f64) -> bool {
    if trigger == "weekly" {
        if !a.status_is(&["available", "exhausted"]) {
            return false;
        }
        let main: Vec<&Window> = a.main().collect();
        return !main.is_empty()
            && main.iter().all(|w| w.used.is_some_and(f64::is_finite))
            && main
                .iter()
                .any(|w| w.used.is_some_and(|u| u >= 100.0 - headroom_percent));
    }
    a.status_is(&["exhausted"])
        || (a.status_is(&["available"])
            && a.remaining
                .is_some_and(|r| r.is_finite() && r <= headroom_percent))
}

/// `drainKey(a, drainFirst)`.
pub fn drain_key(a: &Account, drain_first: Option<&HashMap<String, f64>>) -> f64 {
    let reset = a.rank_reset.unwrap_or(f64::INFINITY);
    match drain_first.and_then(|m| m.get(&a.id)) {
        Some(until) if until.is_finite() && *until < reset => *until,
        _ => reset,
    }
}

/// `rankAccounts(accounts, drainFirst)`: the order new sessions are routed in.
pub fn rank_accounts<'a>(
    accounts: &'a [Account],
    drain_first: Option<&HashMap<String, f64>>,
) -> Vec<&'a Account> {
    let rank = |a: &Account| match a.status.as_deref() {
        Some("available") => 0.0,
        Some("unknown") => 1.0,
        Some("exhausted") => 2.0,
        Some("disabled") => 3.0,
        _ => f64::NAN,
    };
    let remaining = |a: &Account| match &a.rank_remaining {
        None | Some(Value::Null) => f64::INFINITY,
        v => js::to_number(v.as_ref()),
    };
    let mut out: Vec<&Account> = accounts.iter().collect();
    js::sort_by(&mut out, |a, b| {
        js::or_else(rank(a) - rank(b), || {
            js::or_else(
                drain_key(a, drain_first) - drain_key(b, drain_first),
                || {
                    js::or_else(remaining(a) - remaining(b), || {
                        js::locale_compare(&a.id, &b.id) as i8 as f64
                    })
                },
            )
        })
    });
    out
}

/// The order new sessions are routed in. An available Codex account whose window has not
/// started goes first: its clock only runs once used, so the first session starts it and the
/// account drops back to its drain order on the next reading. Then reset dispatch, which is
/// only a preference for new work, never for redeeming.
pub fn rank_new_sessions<'a>(accounts: &'a [Account], plan: Option<&HashMap<String, f64>>, now: f64) -> Vec<&'a Account> {
    let mut order = rank_accounts(accounts, plan);
    order.sort_by_key(|a| {
        let ready = a.provider.as_deref() == Some("codex") && a.status_is(&["available"]);
        let dispatch = ready && plan.is_some_and(|p| p.contains_key(&a.id));
        (!(ready && a.window_not_started(now)), !dispatch)
    });
    order
}

/// `refillNeedMs(a, pool, demand, now, drainFirst)`: how long account `a` needs to use up a
/// refill after the accounts that reset sooner. `None` when demand is unknown.
fn refill_need_ms(
    a: &Account,
    a_rank_reset: f64,
    pool: &[Account],
    demand: Option<&RefillDemand>,
    now: f64,
    drain_first: Option<&HashMap<String, f64>>,
    refill_share: f64,
) -> Option<f64> {
    let demand = demand?;
    let rate = demand
        .units_per_hour
        .filter(|r| r.is_finite() && *r > 0.0)?;
    let weight = |id: &str| {
        js::finite(demand.weights.get(id))
            .filter(|w| *w > 0.0)
            .unwrap_or(1.0)
    };
    let mut units = weight(&a.id) * refill_share;
    for b in pool {
        if b.id == a.id || b.disabled || b.provider != a.provider {
            continue;
        }
        let Some(b_reset) = b.rank_reset else {
            continue;
        };
        if b_reset <= now || drain_key(b, drain_first) >= a_rank_reset {
            continue;
        }
        let left = match b.rank_remaining_finite() {
            Some(r) if b.status_is(&["available", "exhausted"]) => r / 100.0,
            _ => 1.0,
        };
        units += (weight(&b.id) * left).min((rate * (b_reset - now)) / HOUR_MS);
    }
    Some((units / rate) * HOUR_MS)
}

fn credit_expiry(c: &Value) -> f64 {
    js::expiry_ms(js::coalesce([
        js::get(Some(c), "expires_at"),
        js::get(Some(c), "expiresAt"),
    ]))
}

/// `refillRunwayOk(a, credit, policy, now, pool)`.
fn refill_runway_ok(
    a: &Account,
    credit: Option<&Value>,
    policy: &Policy,
    now: f64,
    pool: &[Account],
    refill_share: f64,
) -> bool {
    if policy.redemption != "refill" {
        return true;
    }
    let (Some(credit), Some(reset)) = (credit.filter(|c| js::truthy(Some(c))), a.rank_reset) else {
        return false;
    };
    if reset <= now {
        return false;
    }
    if credit_expiry(credit) <= reset {
        return true;
    }
    let period_ms = a
        .main()
        .next()
        .and_then(|w| w.duration_seconds)
        .unwrap_or(WEEK_SECONDS)
        * 1000.0;
    let cap = policy
        .max_runway_percent
        .filter(|p| p.is_finite())
        .map_or(0.5, |p| p / 100.0)
        * period_ms * refill_share;
    let need = refill_need_ms(
        a,
        reset,
        pool,
        policy.refill_demand.as_ref(),
        now,
        policy.drain_first.as_ref(),
        refill_share,
    );
    reset - now >= need.map_or(cap, |n| n.min(cap))
}

/// The credit to spend, from `chooseReset`.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResetChoice {
    pub account_id: String,
    pub credit_id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<&'static str>,
}

/// `creditKey(accountId, creditId)`.
pub fn credit_key(account_id: &str, credit_id: Option<&Value>) -> String {
    format!("{account_id}|{}", js::to_string(credit_id))
}

/// `chooseReset(accounts, policy, now, skip, beforeLapse)`: the banked credit to spend now,
/// if any. A reset fires once every enrolled account of the provider is out and every bank is
/// known; `before_lapse` lets a listed account that is itself out spend its own next credit
/// early. `skip` holds `credit_key`s recently refused. When no full credit is chosen, a
/// model-scoped one may be ([`choose_model_reset`]).
pub fn choose_reset(
    accounts: &[Account],
    policy: &Policy,
    now: f64,
    skip: &HashSet<String>,
    before_lapse: Option<&HashSet<String>>,
) -> Option<ResetChoice> {
    let pool: Vec<Account> = accounts
        .iter()
        .filter(|a| a.provider.as_deref() == Some(policy.provider.as_str()) && !a.disabled)
        .cloned()
        .collect();
    if (pool.len() as f64) < policy.expected_count || pool.iter().any(|a| !a.credits_known) {
        return None;
    }
    choose_full_reset(&pool, policy, now, skip, before_lapse)
        .or_else(|| choose_model_reset(&pool, policy, now, skip))
}

/// A model-scoped credit is spent once no enrolled account can serve the model, on the account
/// where it restores the most usable capacity. A credit close to expiry can be used earlier.
/// For Fable, the refill runway is sized to the partial weekly refund, not a full refill.
fn choose_model_reset(pool: &[Account], policy: &Policy, now: f64, skip: &HashSet<String>) -> Option<ResetChoice> {
    let natural_reset = |a: &Account| a.rank_reset.unwrap_or(f64::NEG_INFINITY);
    let blocked = pool.iter().all(|a| {
        account_out(a, "weekly", policy.headroom_percent) || a.model_out(policy.headroom_percent)
    });
    let mut offered: Vec<(&Account, &Value, f64, bool)> = pool
        .iter()
        .flat_map(|a| a.model_credits.iter().map(move |c| (a, c)))
        .filter(|(a, c)| js::truthy(Some(c)) && !skip.contains(&credit_key(&a.id, js::get(Some(c), "id"))))
        .filter_map(|(a, c)| {
            let (gain, share) = model_credit_gain(a, c, policy.headroom_percent, now)?;
            let urgent = credit_expiry(c) <= now + DAY_MS;
            ((urgent || blocked) && refill_runway_ok(a, Some(c), policy, now, pool, share)).then_some((a, c, gain, urgent))
        })
        .collect();
    js::sort_by(&mut offered, |(a, ac, ag, au), (b, bc, bg, bu)| {
        if au != bu {
            return if *au { -1.0 } else { 1.0 };
        }
        js::or_else(if *au { credit_expiry(ac) - credit_expiry(bc) } else { 0.0 }, || {
            js::or_else(bg - ag, || {
                js::or_else(natural_reset(b) - natural_reset(a), || {
                    js::or_else(credit_expiry(ac) - credit_expiry(bc), || js::locale_compare(&a.id, &b.id) as i8 as f64)
                })
            })
        })
    });
    offered.first().map(|(a, c, _, _)| ResetChoice {
        account_id: a.id.clone(),
        credit_id: js::get(Some(c), "id").cloned().unwrap_or(Value::Null),
        trigger: Some("model-cap"),
    })
}

/// The full-refill choice (`chooseReset` as it was before model-scoped credits).
fn choose_full_reset(
    pool: &[Account],
    policy: &Policy,
    now: f64,
    skip: &HashSet<String>,
    before_lapse: Option<&HashSet<String>>,
) -> Option<ResetChoice> {
    let natural_reset = |a: &Account| a.rank_reset.unwrap_or(f64::NEG_INFINITY);
    if pool
        .iter()
        .any(|a| !account_out(a, &policy.trigger, policy.headroom_percent))
    {
        let before_lapse = before_lapse.filter(|s| !s.is_empty())?;
        let mut early: Vec<(&Account, &Value)> = pool
            .iter()
            .filter(|a| {
                before_lapse.contains(&a.id) && account_out(a, "weekly", policy.headroom_percent)
            })
            .filter_map(|a| {
                a.credits
                    .first()
                    .filter(|c| js::truthy(Some(c)))
                    .map(|c| (a, c))
            })
            .filter(|(a, c)| !skip.contains(&credit_key(&a.id, js::get(Some(c), "id"))))
            .filter(|(a, c)| {
                let Some(reset) = a.rank_reset else {
                    return false;
                };
                if policy.redemption == "refill" {
                    refill_runway_ok(a, Some(c), policy, now, pool, 1.0)
                } else {
                    reset - now >= EARLY_MIN_REFILL_MS || credit_expiry(c) < reset
                }
            })
            .collect();
        js::sort_by(&mut early, |(xa, xc), (ya, yc)| {
            let (ex, ey) = (credit_expiry(xc), credit_expiry(yc));
            let (ux, uy) = (ex <= now + DAY_MS, ey <= now + DAY_MS);
            if ux != uy {
                return if ux { -1.0 } else { 1.0 };
            }
            js::or_else(if ux { ex - ey } else { 0.0 }, || {
                js::or_else(natural_reset(ya) - natural_reset(xa), || {
                    js::or_else(ex - ey, || js::locale_compare(&xa.id, &ya.id) as i8 as f64)
                })
            })
        });
        return early.first().map(|(a, c)| ResetChoice {
            account_id: a.id.clone(),
            credit_id: js::get(Some(c), "id").cloned().unwrap_or(Value::Null),
            trigger: Some("before-lapse"),
        });
    }
    // Each account offers its soonest credit that was not refused (and, for a refill, that it
    // has the runway to use up).
    let offered: Vec<(&Account, &Value)> = pool
        .iter()
        .filter_map(|a| {
            a.credits
                .iter()
                .find(|c| {
                    !skip.contains(&credit_key(&a.id, js::get(Some(c), "id")))
                        && refill_runway_ok(a, Some(c), policy, now, pool, 1.0)
                })
                .filter(|c| js::truthy(Some(c)))
                .map(|c| (a, c))
        })
        .collect();
    let mut urgent: Vec<(&Account, &Value)> = offered
        .iter()
        .copied()
        .filter(|(_, c)| credit_expiry(c) <= now + DAY_MS)
        .collect();
    let chosen = if !urgent.is_empty() {
        js::sort_by(&mut urgent, |(a, ac), (b, bc)| {
            js::or_else(credit_expiry(ac) - credit_expiry(bc), || {
                js::or_else(natural_reset(b) - natural_reset(a), || {
                    js::locale_compare(&a.id, &b.id) as i8 as f64
                })
            })
        });
        urgent.first().copied()
    } else {
        let mut choices = offered.clone();
        js::sort_by(&mut choices, |(a, ac), (b, bc)| {
            js::or_else(natural_reset(b) - natural_reset(a), || {
                js::or_else(b.credit_count - a.credit_count, || {
                    js::or_else(credit_expiry(ac) - credit_expiry(bc), || {
                        js::locale_compare(&a.id, &b.id) as i8 as f64
                    })
                })
            })
        });
        choices.first().copied()
    };
    chosen.map(|(a, c)| ResetChoice {
        account_id: a.id.clone(),
        credit_id: js::get(Some(c), "id").cloned().unwrap_or(Value::Null),
        trigger: None,
    })
}

#[cfg(test)]
mod model_credit_tests {
    use super::*;
    use serde_json::json;

    const NOW: f64 = 1_794_000_000_000.0;
    const FAR: &str = "2027-03-09T07:59:00+00:00";

    /// A Claude account with an all-model weekly at `all`% and a Fable cap at `fable`%, holding
    /// the Fable launch grant when `grant` is set.
    fn account(id: &str, all: f64, fable: f64, grant: Option<&str>) -> Account {
        let weekly = json!({ "common": true, "durationSeconds": 604800, "used": all });
        let mut a = json!({
            "id": id, "provider": "claude", "disabled": false,
            "status": if all >= 100.0 { "exhausted" } else { "available" },
            "creditsKnown": true, "creditCount": 0, "credits": [],
            "rankReset": NOW + 5.0 * DAY_MS,
            "windows": [weekly],
            "quotaWindows": [weekly, { "common": false, "durationSeconds": 604800, "used": fable }],
        });
        if let Some(expires) = grant {
            a["modelCredits"] = json!([{
                "id": "launch-2610-fable", "expires_at": expires, "label": "Fable reset",
                "clears": ["seven_day_overage_included"],
                "percent_used": { "seven_day_overage_included": fable, "seven_day": all },
            }]);
            a["modelCreditCount"] = json!(1);
        }
        Account::from_value(&a)
    }

    fn policy(expected: usize) -> Policy {
        Policy::from_value(&json!({
            "provider": "claude", "redemption": "refill", "trigger": "weekly",
            "headroomPercent": 0, "maxRunwayPercent": 50, "expectedCount": expected,
        }))
    }

    fn choose(accounts: &[Account]) -> Option<ResetChoice> {
        choose_reset(accounts, &policy(accounts.len()), NOW, &HashSet::new(), None)
    }

    #[test]
    fn waits_for_the_fable_cap_when_the_credit_is_not_expiring() {
        let pool = [account("a", 100.0, 13.0, Some(FAR)), account("b", 100.0, 2.0, Some(FAR)), account("c", 100.0, 0.0, None)];
        assert_eq!(choose(&pool), None);
    }

    #[test]
    fn fable_reset_can_restore_weekly_quota_on_an_exhausted_account() {
        let pool = [account("a", 100.0, 100.0, Some(FAR)), account("b", 100.0, 12.0, None)];
        let chosen = choose(&pool).expect("a Fable reset refunds its share of the all-model weekly quota");
        assert_eq!((chosen.account_id.as_str(), chosen.trigger), ("a", Some("model-cap")));
    }

    #[test]
    fn waits_while_another_account_can_still_serve_the_model() {
        let pool = [account("a", 12.0, 100.0, Some(FAR)), account("b", 0.0, 0.0, None), account("c", 100.0, 13.0, Some(FAR))];
        assert_eq!(choose(&pool), None);
    }

    #[test]
    fn an_equal_fable_refund_prefers_the_later_weekly_reset() {
        let mut pool = [
            account("a", 60.0, 100.0, Some(FAR)),
            account("b", 100.0, 100.0, Some(FAR)),
            account("c", 100.0, 13.0, Some(FAR)),
            account("d", 100.0, 0.0, None),
        ];
        pool[0].rank_reset = Some(NOW + 3.0 * DAY_MS);
        let chosen = choose(&pool).unwrap();
        assert_eq!((chosen.account_id.as_str(), chosen.trigger), ("b", Some("model-cap")));
        assert_eq!(chosen.credit_id, json!("launch-2610-fable"));
    }

    #[test]
    fn fable_runway_is_sized_to_the_refund() {
        let mut pool = [account("a", 100.0, 100.0, Some(FAR)), account("b", 100.0, 100.0, None)];
        assert_eq!(model_credit_gain(&pool[0], &pool[0].model_credits[0], 0.0, NOW), Some((50.0, 0.5)));
        pool[0].rank_reset = Some(NOW + 2.0 * DAY_MS);
        assert_eq!(choose(&pool).map(|c| c.account_id), Some("a".into()));
        pool[0].rank_reset = Some(NOW + DAY_MS);
        assert_eq!(choose(&pool), None);

        let mut measured = policy(pool.len());
        measured.refill_demand = Some(RefillDemand { units_per_hour: Some(0.02), weights: HashMap::new() });
        assert!(choose_reset(&pool, &measured, NOW, &HashSet::new(), None).is_none());
        pool[0].rank_reset = Some(NOW + 26.0 * HOUR_MS);
        assert_eq!(choose_reset(&pool, &measured, NOW, &HashSet::new(), None).map(|c| c.account_id), Some("a".into()));
    }

    #[test]
    fn not_before_the_cap_it_clears_is_reached() {
        let pool = [account("a", 12.0, 99.0, Some(FAR)), account("b", 100.0, 0.0, None)];
        assert_eq!(choose(&pool), None);
    }

    #[test]
    fn within_a_day_of_expiry_any_real_gain_counts() {
        let soon = js::iso(NOW + 6.0 * HOUR_MS);
        let pool = [account("a", 100.0, 13.0, Some(&soon)), account("b", 30.0, 16.0, Some(&soon)), account("c", 0.0, 0.0, None)];
        assert_eq!(choose(&pool).map(|c| c.account_id), Some("b".into()));
        let spent = [account("a", 100.0, 13.0, Some(&soon)), account("c", 0.0, 0.0, None)];
        assert_eq!(model_credit_gain(&spent[0], &spent[0].model_credits[0], 0.0, NOW), Some((6.5, 0.065)));
        assert_eq!(choose(&spent).map(|c| c.account_id), Some("a".into()));
        let unused = [account("a", 100.0, 0.0, Some(&soon)), account("c", 0.0, 0.0, None)];
        assert_eq!(choose(&unused), None, "no Fable usage to refund");
    }

    #[test]
    fn a_full_refill_is_not_spent_by_the_model_rule_and_still_fires_as_before() {
        let mut out = [account("a", 100.0, 13.0, Some(FAR)), account("b", 100.0, 100.0, None)];
        out[1].credits = vec![json!({ "id": "opus-launch", "expires_at": FAR })];
        out[1].credit_count = 1.0;
        let chosen = choose(&out).unwrap();
        assert_eq!((chosen.account_id.as_str(), chosen.trigger), ("b", None));
    }

    #[test]
    fn a_refused_model_credit_is_passed_over() {
        let pool = [account("a", 12.0, 100.0, Some(FAR)), account("b", 100.0, 0.0, None)];
        let skip: HashSet<String> = [credit_key("a", Some(&json!("launch-2610-fable")))].into();
        assert_eq!(choose_reset(&pool, &policy(2), NOW, &skip, None), None);
    }

    #[test]
    fn a_codex_window_that_has_not_started_takes_new_sessions_first() {
        const WEEK: f64 = 604_800.0;
        const MONTH: f64 = 2_592_000.0;
        let row = |id: &str, provider: &str, status: &str, seconds: f64, used: f64, reset_in_ms: f64| {
            Account::from_value(&json!({
                "id": id, "provider": provider, "status": status,
                "rankReset": NOW + reset_in_ms, "rankRemaining": 100.0 - used,
                "windows": [{ "common": true, "durationSeconds": seconds, "used": used, "resetAt": NOW + reset_in_ms }],
            }))
        };
        let ids = |order: Vec<&Account>| order.into_iter().map(|a| a.id.clone()).collect::<Vec<_>>();
        // The live pool: two windows in use, a weekly and a 30-day window not started.
        let pool = [
            row("draining", "codex", "available", WEEK, 90.0, 34.7 * HOUR_MS),
            row("in-use", "codex", "available", WEEK, 37.0, 90.2 * HOUR_MS),
            row("week-idle", "codex", "available", WEEK, 0.0, WEEK * 1000.0),
            row("month-idle", "codex", "available", MONTH, 0.0, MONTH * 1000.0 - 30_000.0),
        ];
        assert_eq!(ids(rank_accounts(&pool, None)), ["draining", "in-use", "week-idle", "month-idle"]);
        assert_eq!(ids(rank_new_sessions(&pool, None, NOW)), ["week-idle", "month-idle", "draining", "in-use"]);
        // Ahead of reset dispatch too: one session starts the clock, then the holder drains.
        let plan: HashMap<String, f64> = [("in-use".to_string(), NOW + DAY_MS)].into();
        assert_eq!(ids(rank_new_sessions(&pool, Some(&plan), NOW)), ["week-idle", "month-idle", "in-use", "draining"]);

        // Once used, the reset stops floating; a reading that still rounds to 0% lets go
        // within the slack, and any use at all lets go at once.
        let started = |reset_in_ms: f64, used: f64| [row("draining", "codex", "available", WEEK, 90.0, 34.7 * HOUR_MS),
            row("week-idle", "codex", "available", WEEK, used, reset_in_ms)];
        assert_eq!(rank_new_sessions(&started(WEEK * 1000.0 - 5.0 * 60_000.0, 0.0), None, NOW)[0].id, "week-idle");
        assert_eq!(rank_new_sessions(&started(WEEK * 1000.0 - 15.0 * 60_000.0, 0.0), None, NOW)[0].id, "draining");
        assert_eq!(rank_new_sessions(&started(WEEK * 1000.0, 1.0), None, NOW)[0].id, "draining");

        // Only an available Codex account, and only a main window: a five-hour gate is not one.
        for (provider, status, seconds) in [("claude", "available", WEEK), ("codex", "unknown", WEEK), ("codex", "available", 18_000.0)] {
            let pool = [row("draining", "codex", "available", WEEK, 90.0, 34.7 * HOUR_MS),
                row("idle", provider, status, seconds, 0.0, seconds * 1000.0)];
            assert_eq!(ids(rank_new_sessions(&pool, None, NOW)), ids(rank_accounts(&pool, None)), "{provider} {status} {seconds}");
        }
        assert!(!row("gate", "codex", "available", 18_000.0, 0.0, 18_000_000.0).window_not_started(NOW));
        // A missing reset is not evidence of a window waiting to start.
        let unread = Account::from_value(&json!({ "id": "unread", "provider": "codex", "status": "available",
            "windows": [{ "common": true, "durationSeconds": WEEK, "used": 0 }] }));
        assert!(!unread.window_not_started(NOW));
    }

    #[test]
    fn a_thirty_day_main_window_is_read_like_a_weekly_one() {
        let codex = |used: f64| Account::from_value(&json!({
            "id": "month", "provider": "codex", "status": "available",
            "windows": [{ "common": true, "durationSeconds": 2_592_000, "used": used }],
        }));
        assert!(account_out(&codex(100.0), "weekly", 0.0), "a full 30-day window is out");
        assert!(!account_out(&codex(40.0), "weekly", 0.0));
        assert_eq!(codex(40.0).all_model_used(), Some(40.0));
        // A five-hour window is a gate on the main window, not one itself.
        let session = Account::from_value(&json!({ "id": "s", "provider": "claude", "status": "available",
            "windows": [{ "common": true, "durationSeconds": 18_000, "used": 100 }] }));
        assert!(!account_out(&session, "weekly", 0.0));
    }
}
