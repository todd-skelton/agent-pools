//! The live dashboard's rendering logic (dashboard.html, the pure functions of `S` (/api/status),
//! `V` (/api/value) and `NOW`), as data for the views: what each card, row and item says.
//! Function names follow the JavaScript's so the two can be read side by side.

use pool_core::js;
use pool_core::refresh::account::{CLAUDE_OAUTH_HINT, CLAUDE_OAUTH_ISSUE, usage_pause_duration};
use serde_json::Value;

use super::fmt::{self, D, H, Zone, ago, day, dt, duration_hours, in_t, n, num, num_v, ok_time, plural, text, ts, usd, usd_v};

pub use crate::design::Tone;

/// A page of the dashboard an action goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Overview,
    Usage,
    Policy,
}

/// An action button. What changes the pool works on a copy (`run-copy`); the read-only shadow
/// only names it.
#[derive(Clone, Debug)]
pub enum Act {
    /// The account's row, open, on the accounts page.
    Account { text: String, id: String },
    /// The accounts page filtered to banked credits, the soonest-expiring holder open.
    Credits { text: String, open: Option<String> },
    /// Another page, at an anchor.
    Go { text: String, view: View, anchor: Option<&'static str> },
    /// Sign-in, refresh: a form or the sign-in page where the app may write, else a disabled
    /// button (done on the live dashboard).
    Live { text: String, primary: bool, does: Does, writable: bool },
}

/// What a `Live` action does.
#[derive(Clone, Debug, PartialEq)]
pub enum Does {
    /// A refresh cycle (`refreshNow`), then back to the account's row when there is one.
    Refresh { open: Option<String>, plan: bool },
    /// The sign-in steps (`openSignin(p, id)`).
    Signin { provider: Option<String>, account: Option<String> },
}

fn get<'a>(v: Option<&'a Value>, k: &str) -> Option<&'a Value> {
    js::get(v, k)
}

fn truthy(v: Option<&Value>) -> bool {
    js::truthy(v)
}

fn s_eq(v: Option<&Value>, s: &str) -> bool {
    v.and_then(Value::as_str) == Some(s)
}

fn subscription_access_denied(a: &Value) -> bool {
    s_eq(a.get("accountAccessIssue"), CLAUDE_OAUTH_ISSUE)
}

fn arr(v: Option<&Value>) -> &[Value] {
    match v {
        Some(Value::Array(a)) => a,
        _ => &[],
    }
}

/// `x ?? d` for a number.
fn or(v: Option<&Value>, d: f64) -> f64 {
    if js::nullish(v) { d } else { n(v) }
}

/// JavaScript `String(x)` in concatenation (`undefined` included).
fn cat(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(v) => js::to_string(Some(v)),
    }
}

/// Banked resets that clear only a model's cap (`modelCreditCount`, `modelCredits`): how many,
/// and the grant's label (or what such a reset is), when the account holds any.
fn model_only(a: &Value) -> Option<(Value, String)> {
    let count = js::finite(a.get("modelCreditCount")).filter(|c| *c > 0.0)?;
    let label = arr(a.get("modelCredits"))
        .iter()
        .find_map(|c| c.get("label").and_then(Value::as_str).filter(|l| !l.is_empty()).map(str::to_string))
        .unwrap_or_else(|| "resets only a model's cap, not all-model quota".into());
    Some((js::number_value(count), label))
}

/// What every view reads: the status, the value report, the time and the zone times are shown in.
pub struct Ctx<'a> {
    pub s: &'a Value,
    pub v: Option<&'a Value>,
    pub now: f64,
    pub z: Zone,
    /// Whether the app may change the pool (a copy): its actions work.
    pub writable: bool,
}

pub struct Price {
    pub usd: f64,
    pub source: String,
    pub detail: String,
}

pub struct PlanCost {
    pub usd: f64,
    pub count: usize,
    pub missing: usize,
    pub sources: Vec<String>,
}

pub fn source_text(source: &str) -> String {
    match source {
        "provider" => "billed price reported by the provider".into(),
        "list" => "list price for the plan tier the provider reports".into(),
        "config" => "price set in install.json".into(),
        other => other.into(),
    }
}

/// `STATE[f.state] ?? STATE.unknown`
pub fn state_of(state: Option<&Value>) -> (Tone, &'static str) {
    match state.and_then(Value::as_str) {
        Some("conserve") => (Tone::Bad, "Conserve"),
        Some("spend") => (Tone::Warn, "Spend"),
        Some("normal") => (Tone::Ok, "Normal"),
        _ => (Tone::Neutral, "Unknown"),
    }
}

/// `level(u)`
pub fn level(u: f64) -> Option<Tone> {
    if u >= 100.0 {
        Some(Tone::Bad)
    } else if u >= 85.0 {
        Some(Tone::Warn)
    } else {
        None
    }
}

impl<'a> Ctx<'a> {
    fn sv(&self) -> Option<&'a Value> {
        Some(self.s)
    }

    pub fn day(&self, v: Option<&Value>) -> String {
        day(self.z, v)
    }
    pub fn dt(&self, v: Option<&Value>) -> String {
        dt(self.z, v)
    }
    pub fn clock(&self, v: Option<&Value>) -> String {
        fmt::clock(self.z, v)
    }
    pub fn in_t(&self, v: Option<&Value>) -> String {
        in_t(ts(v), self.now)
    }

    fn reset_when(&self, v: Option<&Value>) -> String {
        match self.in_t(v).as_str() {
            "" => "reset time unknown".into(),
            "due" => "reset due".into(),
            left => format!("resets in {left}"),
        }
    }

    /// `act(text, "refresh")`
    pub fn refresh(&self, text: impl Into<String>, open: Option<String>) -> Act {
        Act::Live { text: text.into(), primary: false, does: Does::Refresh { open, plan: false }, writable: self.writable }
    }

    /// `act(text, "signin", { p, id })`
    pub fn signin(&self, text: impl Into<String>, primary: bool, p: Option<&str>, id: Option<&str>) -> Act {
        let does = Does::Signin { provider: p.map(str::to_string), account: id.map(str::to_string) };
        Act::Live { text: text.into(), primary, does, writable: self.writable }
    }

    pub fn pname(&self, p: &str) -> String {
        get(get(get(self.sv(), "providers"), p), "name").filter(|v| !v.is_null()).map_or_else(|| p.to_string(), |v| text(Some(v)))
    }

    pub fn term(&self, p: &str) -> &'static str {
        let pol = get(get(self.sv(), "resetPolicy"), p);
        if s_eq(get(pol, "redemption"), "refill") || (!truthy(pol) && p == "claude") { "refill" } else { "reset" }
    }

    pub fn all_accounts(&self) -> &'a [Value] {
        arr(get(self.sv(), "accounts"))
    }

    pub fn accounts(&self, p: &str) -> Vec<&'a Value> {
        self.all_accounts().iter().filter(|a| s_eq(a.get("provider"), p)).collect()
    }

    pub fn find_account(&self, id: Option<&Value>) -> Option<&'a Value> {
        self.all_accounts().iter().find(|a| a.get("id").is_some() && a.get("id") == id)
    }

    pub fn value_row(&self, a: &Value) -> Option<&'a Value> {
        arr(get(self.v, "accounts")).iter().find(|x| x.get("id") == a.get("id"))
    }

    pub fn weight(&self, a: &Value) -> f64 {
        if let Some(stamp) = a.get(pool_core::plan_weight::FIELD) {
            return pool_core::plan_weight::units(stamp).unwrap_or(f64::NAN);
        }
        or(get(self.value_row(a), "weight"), 1.0)
    }

    /// The units an account's main window holds: its plan weight per week, times 30/7 on a
    /// 30-day window.
    pub fn window_weight(&self, a: &Value) -> f64 {
        pool_core::plan_weight::window_units(self.weight(a), weekly(a).and_then(|w| js::finite(w.get("durationSeconds"))))
    }

    pub fn cap(&self) -> Option<&'a Value> {
        get(get(self.sv(), "capacity"), "providers")
    }

    pub fn f(&self, p: &str) -> Option<&'a Value> {
        get(self.cap(), p)
    }

    pub fn sc(&self, p: &str) -> Option<&'a Value> {
        get(self.f(p), "scenarios").filter(|v| !v.is_null())
    }

    /// `providerIds()`: Claude, Codex, then any other provider named or seen.
    pub fn provider_ids(&self) -> Vec<String> {
        let known: Vec<String> = js::entries(get(self.sv(), "providers")).into_iter().map(|(k, _)| k).collect();
        let mut seen: Vec<String> = Vec::new();
        for a in self.all_accounts() {
            let p = text(a.get("provider"));
            if !seen.contains(&p) {
                seen.push(p);
            }
        }
        let mut out: Vec<String> = Vec::new();
        for p in ["claude".to_string(), "codex".to_string()].into_iter().chain(known.iter().cloned()).chain(seen.iter().cloned()) {
            if !out.contains(&p) && (known.contains(&p) || seen.contains(&p)) {
                out.push(p);
            }
        }
        out
    }

    /// `modelLimit(p, w)`: the limit's name and what it means.
    pub fn model_limit(&self, p: &str, w: &Value) -> (String, &'static str) {
        let m = arr(get(self.v, "modelLimits")).iter().find(|m| {
            s_eq(m.get("provider"), p) && m.get("window") == w.get("id") && m.get("scope") == w.get("scope")
        });
        let kind = get(m, "kind").and_then(Value::as_str).filter(|k| matches!(*k, "cap" | "reserve")).unwrap_or("model limit");
        let share = get(m, "shareOfCommon").and_then(Value::as_f64).filter(|s| kind != "model limit" && s.is_finite() && *s > 0.0);
        let share = share.map_or_else(String::new, |s| format!(" ({}% of all-models)", num(s * 100.0, 1)));
        let detail = match kind {
            "cap" => "The cap sits inside the all-models quota.",
            "reserve" => "The reserve adds capacity outside the all-models quota.",
            _ => "Whether this limit is a cap or a reserve is unknown.",
        };
        let scope = get(Some(w), "scope").filter(|v| !v.is_null()).map_or_else(|| "Model".to_string(), |v| text(Some(v)));
        (format!("{scope} {kind}{share}"), detail)
    }

    /// `priceOf(a)`
    pub fn price_of(&self, a: &Value) -> Option<Price> {
        let p = get(get(Some(a), "plan"), "price");
        if truthy(p)
            && let Some(u) = get(p, "usdPerMonth").and_then(Value::as_f64).filter(|u| u.is_finite())
        {
            return Some(Price { usd: u, source: text(get(p, "source")), detail: text(get(p, "detail")) });
        }
        let v = self.value_row(a)?;
        let u = v.get("planUsdPerMonth").and_then(Value::as_f64).filter(|u| u.is_finite())?;
        let source = get(Some(v), "planPriceSource").filter(|v| !v.is_null()).map_or_else(|| "config".to_string(), |s| text(Some(s)));
        Some(Price { usd: u, source, detail: "usageLedger.planPrices".into() })
    }

    /// `planCost(p)`
    pub fn plan_cost(&self, p: &str) -> PlanCost {
        let list = self.accounts(p);
        let priced: Vec<Price> = list.iter().filter_map(|a| self.price_of(a)).collect();
        let mut sources: Vec<String> = Vec::new();
        for x in &priced {
            if !sources.contains(&x.source) {
                sources.push(x.source.clone());
            }
        }
        PlanCost { usd: priced.iter().map(|x| x.usd).sum(), count: priced.len(), missing: list.len() - priced.len(), sources }
    }

    /// `nextUp(p)`: the router's own order (priority, highest first), then the soonest reset of
    /// the main window (weekly, or 30-day on such a plan).
    pub fn next_up(&self, p: &str) -> Option<&'a Value> {
        let mut list: Vec<&Value> = self
            .accounts(p)
            .into_iter()
            .filter(|a| !truthy(a.get("disabled")) && s_eq(a.get("status"), "available") && s_eq(a.get("routingStatus"), "ready"))
            .collect();
        js::sort_by(&mut list, |x, y| {
            let pr = or(y.get("priority"), f64::NEG_INFINITY) - or(x.get("priority"), f64::NEG_INFINITY);
            if pr != 0.0 && !pr.is_nan() {
                return pr;
            }
            or(get(weekly(x), "resetAt"), f64::INFINITY) - or(get(weekly(y), "resetAt"), f64::INFINITY)
        });
        list.first().copied()
    }

    /// `lapseReason(p, l, shortAt)`
    pub fn lapse_reason(&self, p: &str, l: &Value, short_at: Option<&Value>) -> String {
        let a = self.find_account(l.get("id"));
        let w = a.and_then(weekly);
        let t = self.term(p);
        let who = a.map_or_else(|| format!("One {t}"), |a| format!("{}'s {t}", label(a)));
        let at = ts(l.get("at"));
        let before = if ok_time(short_at) && at <= ts(short_at) { ", before the shortfall starts" } else { "" };
        if let Some(w) = w {
            let reset = ts(w.get("resetAt"));
            if reset < at {
                let duration = n(w.get("durationSeconds"));
                let tail = if duration > 0.0 && reset + duration * 1000.0 < at {
                    format!("its own {} resets (next {}) keep refilling it", period_word(w), self.day(w.get("resetAt")))
                } else {
                    format!("its own {} reset on {} refills it first", period_word(w), self.day(w.get("resetAt")))
                };
                return format!("{who} expires {}{before}, and at this pace that account will not be empty while it is valid: {tail}", self.day(l.get("at")));
            }
        }
        format!("{who} expires {}{before}, before that account runs out at this pace", self.day(l.get("at")))
    }

    fn who_used(&self, b: Option<&Value>) -> Vec<String> {
        arr(get(b, "redemptions"))
            .iter()
            .map(|r| {
                let who = self.find_account(r.get("id")).map_or_else(|| "one account".to_string(), label);
                format!("{who} on {}", self.day(r.get("at")))
            })
            .collect()
    }

    /// When the first projected gap begins, not the cumulative hours short.
    fn shortfall_when(&self, at: Option<&Value>) -> String {
        fmt::shortfall_when(at, self.now)
    }

    /// "6 of 7 accounts are at their limit; the next resets in 20h (kloctm@gmail). ", or nothing
    /// when none is.
    fn at_limit_sentence(&self, p: &str) -> String {
        let live: Vec<&Value> = self.accounts(p).into_iter().filter(|a| !truthy(a.get("disabled"))).collect();
        let mut full: Vec<&Value> = live.iter().copied().filter(|a| or(get(weekly(a), "used"), 0.0) >= 100.0).collect();
        if full.is_empty() {
            return String::new();
        }
        js::sort_by(&mut full, |x, y| or(get(weekly(x), "resetAt"), f64::INFINITY) - or(get(weekly(y), "resetAt"), f64::INFINITY));
        let all = if full.len() == live.len() { "All ".to_string() } else { format!("{} of ", full.len()) };
        let next = weekly(full[0])
            .filter(|w| ok_time(w.get("resetAt")) && ts(w.get("resetAt")) > self.now)
            .map_or_else(String::new, |w| format!("; {} {}", label(full[0]), self.reset_when(w.get("resetAt"))));
        format!("{all}{} {} at the limit{next}. ", plural(live.len() as f64, "account"), if full.len() == 1 { "is" } else { "are" })
    }

    fn short_text(&self, r: Option<&Value>) -> String {
        if !truthy(r) {
            "?".into()
        } else if truthy(get(r, "firstOutageAt")) {
            format!("shortfall {} (~{} total short)", self.shortfall_when(get(r, "firstOutageAt")), duration_hours(get(r, "outageHours")))
        } else {
            "no shortfall".into()
        }
    }

    /// The forecast's credit plan, when it is the counterfactual planner's and was planned.
    fn plan(&self, f: Option<&'a Value>) -> Option<&'a Value> {
        let cp = get(f, "creditPlan");
        (s_eq(get(cp, "method"), "counterfactual") && truthy(get(cp, "planned")) && get(cp, "credits").is_some_and(Value::is_array)).then_some(cp?)
    }
}

/// `label(a)`: the email (or id) without its top-level domain.
pub fn label(a: &Value) -> String {
    let s = js::coalesce([a.get("email"), a.get("id")]).filter(|v| truthy(Some(v))).map_or_else(String::new, |v| text(Some(v)));
    for tld in [".com", ".net", ".org", ".io"] {
        if let Some(stem) = s.strip_suffix(tld) {
            return stem.to_string();
        }
    }
    s
}

pub fn windows(a: &Value) -> &[Value] {
    arr(a.get("quotaWindows"))
}

/// `weekly(a)`: the all-models weekly window.
pub fn weekly(a: &Value) -> Option<&Value> {
    let ws = windows(a);
    ws.iter()
        .find(|w| truthy(w.get("common")) && s_eq(w.get("label"), "Weekly"))
        .or_else(|| ws.iter().find(|w| truthy(w.get("common")) && n(w.get("durationSeconds")) >= 6.0 * 86400.0))
}

pub fn model_wins(a: &Value) -> Vec<&Value> {
    windows(a).iter().filter(|w| !truthy(w.get("common"))).collect()
}

pub fn reauth_needed(a: &Value) -> bool {
    s_eq(get(a.get("refreshError"), "code"), "reauth_required")
}

/// `planName(a)`
pub fn plan_name(a: &Value) -> String {
    let label = get(a.get("plan"), "label");
    if truthy(label) {
        let l = text(label);
        return l.strip_prefix("ChatGPT ").or_else(|| l.strip_prefix("Claude ")).unwrap_or(&l).to_string();
    }
    let id = text(a.get("id"));
    for (suffix, name) in [("-prolite.json", "Pro Lite"), ("-pro.json", "Pro"), ("-plus.json", "Plus"), ("-max.json", "Max")] {
        if id.ends_with(suffix) {
            return name.into();
        }
    }
    String::new()
}

// ---------------------------------------------------------------- Attention

/// One thing that needs attention: `detail` is the line to read at a glance; `more` (the
/// forecast's working) and `why` sit behind a disclosure.
pub struct Item {
    pub tone: Tone,
    pub provider: Option<String>,
    pub title: String,
    pub detail: String,
    pub more: Option<String>,
    pub why: Option<String>,
    pub acts: Vec<Act>,
}

impl Item {
    fn new(tone: Tone, provider: Option<&str>, title: String, detail: String, acts: Vec<Act>) -> Item {
        Item { tone, provider: provider.map(str::to_string), title, detail, more: None, why: None, acts }
    }
    fn why(mut self, why: String) -> Item {
        self.why = Some(why);
        self
    }
    fn more(mut self, more: String) -> Item {
        let more = more.trim().to_string();
        self.more = (!more.is_empty()).then_some(more);
        self
    }
}

impl<'a> Ctx<'a> {
    /// `planItems(p, plan, f)`
    fn plan_items(&self, p: &str, plan: &Value, f: Option<&Value>) -> Vec<Item> {
        let mut out = Vec::new();
        let t = self.term(p);
        let pace = |x: f64| format!("{} acct-weeks/week", num(x * 168.0, 1));
        for c in arr(plan.get("credits")) {
            let c = Some(c);
            let who = self.find_account(get(c, "accountId")).map_or_else(|| "One account".to_string(), label);
            let need = if !js::nullish(get(c, "needUnitsPerHour")) {
                format!(
                    "It needs about {} until then; the current pace is {}. ",
                    pace(n(get(c, "needUnitsPerHour"))),
                    pace(or(get(get(f, "demand"), "unitsPerHour"), 0.0))
                )
            } else {
                "No steady pace saves it. ".into()
            };
            let action = text(get(c, "action"));
            let how = match action.as_str() {
                "redeem-now" => format!("Automation redeems it now: {who} is out, and using it now beats waiting for every account to run out. "),
                "drain-first" => format!(
                    "New sessions go to {who} first so it is empty (a refill only applies at the limit) before {}. ",
                    self.dt(get(c, "drainBy"))
                ),
                _ => "Automation waits: redeeming early would not add usage. ".into(),
            };
            let acts = vec![Act::Credits { text: "Review credits".into(), open: self.credit_holder(p) }];
            if s_eq(get(c, "outcome"), "lapses") {
                out.push(
                    Item::new(
                        Tone::Warn,
                        Some(p),
                        format!("{who}'s {t} projected to expire unused"),
                        format!("Expires {}. {how}{need}", self.dt(get(c, "expiresAt"))),
                        acts,
                    )
                    .why(format!(
                        "A refill clears its own account's usage and keeps that account's reset date, so it only applies once that account is at its limit and must be used before that date. More {} work is the only thing that saves it.",
                        self.pname(p)
                    )),
                );
            } else if action != "wait" {
                let title = format!(
                    "{who}'s {t}: {}",
                    if action == "redeem-now" { "redeeming before it lapses" } else { "drained first so it gets used" }
                );
                let used = if s_eq(get(c, "outcome"), "used") { "At the current pace it gets used. " } else { "" };
                let tail = if action == "drain-first" { need.as_str() } else { "" };
                out.push(Item::new(Tone::Info, Some(p), title, format!("Expires {}. {how}{used}{tail}", self.dt(get(c, "expiresAt"))), acts));
            }
        }
        out
    }

    /// The account the "Review credits" action opens: the soonest-expiring holder.
    pub fn credit_holder(&self, p: &str) -> Option<String> {
        let mut list: Vec<&Value> = self
            .accounts(p)
            .into_iter()
            .filter(|a| n(a.get("creditCount")) > 0.0 && truthy(a.get("nextCreditExpiry")))
            .collect();
        js::sort_by(&mut list, |x, y| ts(x.get("nextCreditExpiry")) - ts(y.get("nextCreditExpiry")));
        list.first().map(|a| text(a.get("id")))
    }

    /// `attentionItems()`
    pub fn attention_items(&self) -> Vec<Item> {
        let mut items: Vec<Item> = Vec::new();
        for a in self.all_accounts() {
            if truthy(a.get("disabled")) {
                continue;
            }
            let p = text(a.get("provider"));
            let e = a.get("refreshError");
            if subscription_access_denied(a) {
                items.push(Item::new(
                    Tone::Bad,
                    Some(&p),
                    format!("Subscription access denied: {}", label(a)),
                    CLAUDE_OAUTH_HINT.into(),
                    vec![Act::Account { text: "View account".into(), id: text(a.get("id")) }],
                ));
            }
            if reauth_needed(a) {
                let since = if truthy(get(e, "since")) { format!(" (since {})", self.dt(get(e, "since"))) } else { String::new() };
                items.push(Item::new(
                    Tone::Bad,
                    Some(&p),
                    format!("Sign-in expired: {}", label(a)),
                    format!("The provider rejected the saved login{since}. The account stops serving requests when its current token lapses."),
                    vec![self.signin("Sign in again", true, Some(&p), a.get("id").and_then(Value::as_str))],
                ));
            } else if truthy(e) {
                let attempts = if n(get(e, "attempts")) > 1.0 { format!(" ({} attempts)", cat(get(e, "attempts"))) } else { String::new() };
                items.push(Item::new(
                    Tone::Warn,
                    Some(&p),
                    format!("Token refresh failing: {}", label(a)),
                    format!("The proxy keeps retrying{attempts}."),
                    vec![Act::Account { text: "View account".into(), id: text(a.get("id")) }],
                ));
            }
            let ml = a.get("modelList");
            if truthy(ml) && !s_eq(get(ml, "source"), "live") {
                let err = if truthy(get(ml, "error")) { format!(" (last read failed: {})", cat(get(ml, "error"))) } else { String::new() };
                items.push(Item::new(
                    Tone::Warn,
                    Some(&p),
                    format!("Not routed yet: {}", label(a)),
                    format!("Its live model list has not been read{err}; nothing is routed to it until it is."),
                    vec![self.refresh("Retry now", None)],
                ));
            }
            if truthy(a.get("usageStale")) || s_eq(a.get("status"), "unknown") {
                let err = self.usage_error(a).map_or_else(String::new, |err| format!("{}. ", err.trim_end_matches('.')));
                let last = if truthy(a.get("usageUpdatedAt")) {
                    format!("Showing last known usage from {}.", self.dt(a.get("usageUpdatedAt")))
                } else {
                    "No usage read yet.".into()
                };
                items.push(Item::new(Tone::Warn, Some(&p), format!("Usage not verified: {}", label(a)), format!("{err}{last}"), vec![self.refresh("Refresh", None)]));
            }
        }
        for (p, since) in js::entries(get(self.sv(), "exhausted")) {
            let t = self.term(&p);
            items.push(Item::new(
                Tone::Bad,
                Some(&p),
                format!("Every {} account is at its limit", self.pname(&p)),
                format!(
                    "Since {}, and no banked {t} is about to be used. New {} turns fail until a window resets.",
                    self.dt(Some(since)),
                    self.pname(&p)
                ),
                vec![self.signin("Connect another account", true, Some(&p), None)],
            ));
        }
        for (p, f) in js::entries(self.cap()) {
            let Some(r) = self.known_reset(&p) else { continue };
            let left = n(get(f.get("supply"), "remainingUnits"));
            if left < 0.05 || left.is_nan() { continue; }
            items.push(Item::new(
                Tone::Info,
                Some(&p),
                format!("{} usage is reset {}", self.pname(&p), self.dt(r.get("at"))),
                format!("{} left now would be lost then. Start the useful {} work that is ready.", aw(left), self.pname(&p)),
                vec![Act::Go { text: "See the schedule".into(), view: View::Overview, anchor: None }],
            ));
        }
        for (p, f) in js::entries(self.cap()) {
            let f = Some(f);
            let t = self.term(&p);
            let pr = get(f, "projection");
            let s = self.sc(&p);
            let g = get(s, "weeklyGrant").filter(|v| truthy(Some(v)));
            let plan = self.plan(f);
            let saved_by = |l: &Value| arr(get(plan, "credits")).iter().any(|c| c.get("accountId") == l.get("id") && s_eq(c.get("outcome"), "used"));
            let b0 = get(s, "bankedCredits").filter(|v| truthy(Some(v)));
            let lapses: Vec<&Value> = match (b0, plan) {
                (Some(b0), Some(_)) => arr(b0.get("lapses")).iter().filter(|l| !saved_by(l)).collect(),
                (Some(b0), None) => arr(b0.get("lapses")).iter().collect(),
                _ => Vec::new(),
            };
            let conserve_short = s_eq(get(f, "state"), "conserve") && truthy(get(pr, "firstOutageAt"));
            // Only a live dispatch preference asks anything of anyone; "at risk" without one is
            // the same lapse the shortfall and credit items already explain.
            if let Some((title, detail, true)) = self.reset_dispatch(&p) {
                items.push(Item::new(Tone::Warn, Some(&p), title.into(), detail, vec![]));
            }
            if conserve_short {
                let bal = get(get(self.sv(), "capacity"), "balance");
                let mut detail = self.at_limit_sentence(&p);
                detail += &format!("Demand is {}x weekly supply. ", num_v(get(pr, "demandToNaturalSupply"), 2));
                let mut more = String::new();
                let n0 = get(s, "naturalOnly");
                let alone = self.short_text(n0);
                if truthy(get(n0, "firstOutageAt")) && alone != self.short_text(pr) {
                    more += &format!("With window resets alone: {alone}. ");
                }
                if let Some(b) = b0 {
                    let used = n(b.get("creditsUsed"));
                    let lapsing = n(b.get("creditsLapsing"));
                    match plan {
                        None => {
                            if used + lapsing != 0.0 && !(used + lapsing).is_nan() {
                                detail += &format!(
                                    "{} of {} banked {t}s get{} used. ",
                                    js::number_to_string(used),
                                    js::number_to_string(used + lapsing),
                                    if used == 1.0 { "s" } else { "" }
                                );
                                if used != 0.0 {
                                    more += &format!("Projected use: {}. ", self.who_used(Some(b)).join(", "));
                                }
                            }
                        }
                        Some(plan) => {
                            let credits = arr(plan.get("credits"));
                            if !credits.is_empty() {
                                let got = credits.iter().filter(|c| s_eq(c.get("outcome"), "used")).count();
                                detail += &format!("{got} of {} banked {t}s get used under the credit plan. ", credits.len());
                            }
                        }
                    }
                    if !lapses.is_empty() {
                        let reasons: Vec<String> = lapses.iter().map(|l| self.lapse_reason(&p, l, get(pr, "firstOutageAt"))).collect();
                        more += &format!(
                            "{}{} cover the gap. ",
                            reasons.join(". "),
                            if lapses.len() > 1 { ", so they do not" } else { ", so it does not" }
                        );
                    }
                }
                more += &self.pace_sentence(&p);
                if g.is_some() {
                    more += &format!("If one new {t} arrives each week: {}. ", self.short_text(g));
                }
                let toward = get(bal, "toward");
                if truthy(toward) && !s_eq(toward, &p) {
                    more += &format!(
                        "Published signal: toward {}, step {} of {}.",
                        self.pname(&text(toward)),
                        cat(get(bal, "steps")),
                        cat(get(bal, "maxSteps"))
                    );
                }
                let banked_used = n(get(b0, "creditsUsed"));
                let title = format!(
                    "{} shortfall {} (~{} total short){}",
                    self.pname(&p),
                    self.shortfall_when(get(pr, "firstOutageAt")),
                    duration_hours(get(pr, "outageHours")),
                    if truthy(get(pr, "creditsModeled")) && banked_used > 0.0 { format!(", after banked {t}s") } else { String::new() }
                );
                let why = format!(
                    "The pool never moves requests between providers, so only more {0} accounts or less {0} work closes the gap. Running short loses no quota; new {0} turns wait for the next reset.",
                    self.pname(&p)
                );
                items.push(
                    Item::new(
                        Tone::Bad,
                        Some(&p),
                        title,
                        detail.trim_end().to_string(),
                        vec![
                            Act::Go { text: "Timeline".into(), view: View::Overview, anchor: Some("tl-anchor") },
                            self.signin(format!("Connect {} account", self.pname(&p)), false, Some(&p), None),
                        ],
                    )
                    .more(more)
                    .why(why),
                );
            }
            let lapsing = get(get(f, "creditOutlook"), "creditsLapsing");
            let lapsing_n = n(lapsing);
            let explained = conserve_short
                && !lapses.is_empty()
                && lapses.iter().all(|l| ts(l.get("at")) <= ts(get(pr, "firstOutageAt")))
                && lapsing_n <= lapses.len() as f64;
            let review = || vec![Act::Credits { text: "Review credits".into(), open: self.credit_holder(&p) }];
            let redeem_before = if truthy(get(get(get(self.sv(), "resetPolicy"), &p), "redeemBeforeLapse")) { "on" } else { "off" };
            if let Some(plan) = plan {
                items.extend(self.plan_items(&p, plan, f));
            } else if truthy(lapsing) && !lapses.is_empty() && !explained {
                let reasons: Vec<String> = lapses.iter().map(|l| self.lapse_reason(&p, l, get(pr, "firstOutageAt"))).collect();
                let why = if t == "refill" {
                    format!("A refill clears its own account's usage and keeps that account's reset date, so it only helps once that account is empty. Redeem-before-lapse is {redeem_before}: automation uses it early whenever the account is out before it expires.")
                } else {
                    "A reset restarts its own account's quota window, and automation uses it once every account is near its limit, or earlier when it would otherwise lapse.".into()
                };
                items.push(
                    Item::new(
                        Tone::Warn,
                        Some(&p),
                        format!("{} projected to expire unused", plural(lapses.len() as f64, &format!("{} {t}", self.pname(&p)))),
                        format!("{}.", reasons.join(". ")),
                        review(),
                    )
                    .more(self.pace_sentence(&p))
                    .why(why),
                );
            } else if truthy(lapsing) && !explained {
                let mut holders: Vec<&Value> = self
                    .accounts(&p)
                    .into_iter()
                    .filter(|a| n(a.get("creditCount")) > 0.0 && truthy(a.get("nextCreditExpiry")))
                    .collect();
                js::sort_by(&mut holders, |x, y| ts(x.get("nextCreditExpiry")) - ts(y.get("nextCreditExpiry")));
                let expiries = arr(get(get(f, "supply"), "creditExpiries"));
                let banked_on = if holders.is_empty() {
                    String::new()
                } else {
                    format!(" Banked on: {}.", holders.iter().map(|a| format!("{} ({})", label(a), cat(a.get("creditCount")))).collect::<Vec<_>>().join(", "))
                };
                let why = if t == "refill" {
                    format!("A refill clears usage but keeps the reset date, so automation only uses one where there is time to burn it before that date. Redeem-before-lapse is {redeem_before}.")
                } else {
                    "A reset restarts the quota window from now. Automation fires once every account is near its limit, or earlier when a credit would lapse.".into()
                };
                items.push(
                    Item::new(
                        Tone::Info,
                        Some(&p),
                        format!("{} likely to expire unused", plural(lapsing_n, &format!("{} {t}", self.pname(&p)))),
                        format!("Projected by {} at current demand.{banked_on}", self.day(expiries.last())),
                        review(),
                    )
                    .more(self.pace_sentence(&p))
                    .why(why),
                );
            }
        }
        for a in self.all_accounts() {
            if truthy(a.get("disabled")) {
                continue;
            }
            let p = text(a.get("provider"));
            // An account filling its main window is routing working as designed (the soonest
            // reset drains first), so only a model cap that is actually hit is listed.
            for m in model_wins(a) {
                let used = n(m.get("used"));
                if used >= 100.0 {
                    let (name, detail) = self.model_limit(&p, m);
                    let scope = m.get("scope").filter(|v| !v.is_null()).map_or_else(|| "Those".to_string(), |v| text(Some(v)));
                    items.push(Item::new(
                        Tone::Warn,
                        Some(&p),
                        format!("{} hit its {name} ({}%)", label(a), js::round(used)),
                        format!("{scope} requests on this account spill to the next account until {}. {detail}", self.dt(m.get("resetAt"))),
                        vec![Act::Account { text: "View".into(), id: text(a.get("id")) }],
                    ));
                }
            }
        }
        for (p, r) in js::entries(get(self.sv(), "resets")) {
            let r = Some(r);
            let t = self.term(&p);
            if s_eq(get(get(r, "pending"), "phase"), "attention") {
                items.push(Item::new(
                    Tone::Bad,
                    Some(&p),
                    format!("A {} {t} needs attention", self.pname(&p)),
                    "Reconnect its account so the outcome can be reconciled.".into(),
                    vec![self.signin("Reconnect", true, Some(&p), None)],
                ));
            }
            let e = get(r, "error");
            if truthy(e) {
                items.push(Item::new(
                    Tone::Warn,
                    Some(&p),
                    format!("{} {t} automation hit an error", self.pname(&p)),
                    format!("{} ({}). It retries on the next refresh.", cat(get(e, "message")), self.dt(get(e, "at"))),
                    vec![],
                ));
            }
        }
        for (p, c) in js::entries(get(self.sv(), "resetPolicy")) {
            let problems = arr(c.get("problems"));
            if !problems.is_empty() {
                let list: Vec<String> = problems.iter().map(|x| text(Some(x))).collect();
                items.push(Item::new(
                    Tone::Warn,
                    Some(&p),
                    format!("{} {} policy has a configuration problem", self.pname(&p), self.term(&p)),
                    format!("Defaults used: {}.", list.join("; ")),
                    vec![Act::Go { text: "Automation".into(), view: View::Policy, anchor: None }],
                ));
            }
        }
        items.extend(self.cache_items());
        let le = get(get(self.sv(), "usageLedger"), "lastError");
        if truthy(le) {
            items.push(Item::new(Tone::Warn, None, "Usage ledger is not writing".into(), text(le), vec![]));
        }
        let unpriced: Vec<&Value> = self.all_accounts().iter().filter(|a| self.price_of(a).is_none()).collect();
        if !unpriced.is_empty() {
            let names: Vec<String> = unpriced.iter().map(|a| label(a)).collect();
            let failed = if unpriced.iter().any(|a| truthy(a.get("planError"))) { " (last read failed)" } else { "" };
            items.push(Item::new(
                Tone::Info,
                None,
                format!("Plan price unknown for {}", plural(unpriced.len() as f64, "account")),
                format!("Read from each provider twice a day; {} not read yet{failed}.", names.join(", ")),
                vec![Act::Go { text: "Configuration".into(), view: View::Policy, anchor: Some("config") }],
            ));
        }
        let order = |t: Tone| match t {
            Tone::Bad => 0,
            Tone::Warn => 1,
            _ => 2,
        };
        items.sort_by_key(|i| order(i.tone));
        items
    }

    /// `healthy()`
    pub fn healthy(&self) -> Vec<String> {
        let live: Vec<&Value> = self.all_accounts().iter().filter(|a| !truthy(a.get("disabled"))).collect();
        let mut out = Vec::new();
        if !live.is_empty() && live.iter().all(|a| !truthy(a.get("refreshError"))) {
            out.push(format!("{} accounts signed in", live.len()));
        }
        if !live.is_empty() && live.iter().all(|a| s_eq(a.get("routingStatus"), "ready")) {
            out.push("all routing ready".into());
        }
        if !live.is_empty() && live.iter().all(|a| s_eq(get(a.get("modelList"), "source"), "live")) {
            out.push("live model lists on all".into());
        }
        if truthy(get(self.sv(), "resetAutomation")) {
            out.push("credit automation on".into());
        }
        let l = get(self.sv(), "usageLedger");
        if truthy(get(l, "enabled")) && !truthy(get(l, "lastError")) {
            out.push(format!("ledger recording ({} rows)", fmt::locale(or(get(l, "rows"), 0.0), 0, 3)));
        }
        out
    }
}

// ---------------------------------------------------------------- Pace and scenarios

/// One row of a ladder: label, value, note, and whether it is the main row or an assumption.
pub struct LRow {
    pub label: String,
    pub value: String,
    pub value_tone: Option<Tone>,
    pub note: String,
    pub main: bool,
    pub assume: bool,
    pub title: Option<String>,
}

pub struct Ladder {
    pub heading: String,
    pub title: Option<String>,
    pub rows: Vec<LRow>,
    pub note: Option<String>,
}

fn forecast_horizon(hours: Option<&Value>) -> String {
    if js::nullish(hours) { "14d".into() } else { duration_hours(hours) }
}

fn wk(u: f64) -> String {
    format!("{} acct-weeks/week", num(u * 168.0, 1))
}

fn aw(x: f64) -> String {
    let s = num(x, 1);
    if s == "1" { format!("{s} acct-week") } else { format!("{s} acct-weeks") }
}

impl<'a> Ctx<'a> {
    /// `ladderHtml(p)`: the next days at current demand, per scenario.
    pub fn ladder(&self, p: &str) -> Option<Ladder> {
        let s = self.sc(p);
        let b = get(s, "bankedCredits").filter(|v| truthy(Some(v)))?;
        let t = self.term(p);
        let g = get(s, "weeklyGrant");
        let tone = |r: Option<&Value>| if truthy(get(r, "firstOutageAt")) { Tone::Bad } else { Tone::Ok };
        let used = n(b.get("creditsUsed"));
        let lapsing = n(b.get("creditsLapsing"));
        let b_note = format!(
            "{} used{}",
            js::number_to_string(used),
            if lapsing != 0.0 && !lapsing.is_nan() { format!(", {} lapse", js::number_to_string(lapsing)) } else { String::new() }
        );
        let off = if get(s, "creditsInStateRun") == Some(&Value::Bool(false)) { " (automation off)" } else { "" };
        let assumption = get(g, "assumption").filter(|a| truthy(Some(a)));
        let rows = vec![
            LRow { label: "Window resets only".into(), value: self.short_text(get(s, "naturalOnly")), value_tone: Some(tone(get(s, "naturalOnly"))), note: String::new(), main: false, assume: false, title: None },
            LRow { label: format!("+ banked {t}s{off}"), value: self.short_text(Some(b)), value_tone: Some(tone(Some(b))), note: b_note, main: true, assume: false, title: None },
            LRow {
                label: format!("+ 1 new {t} per week"),
                value: self.short_text(g),
                value_tone: Some(tone(g)),
                note: "assumption".into(),
                main: false,
                assume: true,
                title: assumption.map(|a| format!("Assumption: {}. Providers do not promise new credits.", text(Some(a)))),
            },
        ];
        let lapses = arr(b.get("lapses"));
        let note = (!lapses.is_empty()).then(|| {
            let r: Vec<String> = lapses.iter().map(|l| self.lapse_reason(p, l, b.get("firstOutageAt"))).collect();
            format!("Lapses: {}.", r.join("; "))
        });
        Some(Ladder { heading: format!("Next {} at current demand", forecast_horizon(get(s, "horizonHours"))), title: None, rows, note })
    }

    fn pace_parts(&self, p: &str) -> Option<(&'a Value, f64, String)> {
        let f = self.f(p);
        let pc = get(f, "pace").filter(|v| truthy(Some(v)))?;
        if !get(Some(pc), "maxUnits").and_then(Value::as_f64).is_some_and(f64::is_finite) || s_eq(get(f, "state"), "unknown") {
            return None;
        }
        let lost = or(get(get(Some(pc), "atDemand"), "lostUnits"), 0.0);
        Some((pc, lost, duration_hours(pc.get("horizonHours"))))
    }

    /// `paceSentence(p)`
    pub fn pace_sentence(&self, p: &str) -> String {
        if let Some(g) = self.benefit_guidance(p) {
            if n(g.get("capacityGainUnits")) < 0.05 { return String::new(); }
            return format!(
                "Recommended capacity gain: {} account-weeks by {}. This schedule models {} additional account-weeks of useful work, not a minimum workload claim. Throughput feasibility is unverified. ",
                num(n(g.get("recommendedGainUnits")), 1), self.dt(g.get("until")), num(n(g.get("extraWorkNeededUnits")), 1)
            );
        }
        let Some((pc, lost, span)) = self.pace_parts(p) else { return String::new() };
        if lost < 0.05 {
            return String::new();
        }
        let t = self.term(p);
        let pc = Some(pc);
        let full = get(pc, "fullUse").filter(|v| truthy(Some(v)));
        let then = get(pc, "then").filter(|v| truthy(Some(v)));
        let how = match full {
            Some(full) => format!(
                "at least {}{}",
                wk(n(full.get("unitsPerHour"))),
                then.map_or_else(String::new, |th| format!(" until {}, then at least {}", self.dt(th.get("from")), wk(n(th.get("unitsPerHour")))))
            ),
            None => "drain each account as fast as possible and reset it".into(),
        };
        let credits = n(get(pc, "credits"));
        let max_lapsing = n(get(pc, "maxCreditsLapsing"));
        let uses = if credits != 0.0 && !credits.is_nan() {
            let what = if max_lapsing != 0.0 && !max_lapsing.is_nan() {
                format!("{} of {}", js::number_to_string(credits - max_lapsing), plural(credits, t))
            } else if credits == 1.0 {
                format!("the {t}")
            } else if credits == 2.0 {
                format!("both {t}s")
            } else {
                format!("all {} {t}s", js::number_to_string(credits))
            };
            format!(" (uses {what})")
        } else {
            String::new()
        };
        let lapsing = n(get(get(pc, "atDemand"), "creditsLapsing"));
        let lapse_note = if lapsing != 0.0 && !lapsing.is_nan() { format!(", {} lapsing", plural(lapsing, t)) } else { String::new() };
        format!(
            "To get the most out of {}: {how}{uses}. The current pace leaves {} unused over {span}{lapse_note}. ",
            self.pname(p),
            aw(lost)
        )
    }

    /// `paceHtml(p)`
    pub fn pace(&self, p: &str) -> Option<Ladder> {
        if let Some(g) = self.benefit_guidance(p) { return Some(self.guidance_ladder(p, g)); }
        let (pc, lost, span) = self.pace_parts(p)?;
        let t = self.term(p);
        let pc = Some(pc);
        let credits = n(get(pc, "credits"));
        let has_credits = credits != 0.0 && !credits.is_nan();
        let cr = |v: Option<&Value>| -> String {
            if !has_credits {
                return String::new();
            }
            let l = n(get(v, "creditsLapsing"));
            if l != 0.0 && !l.is_nan() {
                format!("{}{}", plural(l, t), if l == 1.0 { " lapses" } else { " lapse" })
            } else {
                format!("every {t} used")
            }
        };
        let gap = |v: Option<&Value>| {
            let h = n(get(v, "shortHours"));
            if h != 0.0 && !h.is_nan() { format!("short ~{}", duration_hours(get(v, "shortHours"))) } else { "never short".into() }
        };
        let join = |a: String, b: String| [a, b].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(", ");
        let row = |label: String, value: String, note: String, main: bool| LRow { label, value, value_tone: None, note, main, assume: false, title: None };
        let at = get(pc, "atDemand");
        let curve = arr(get(pc, "curve"));
        let full = get(pc, "fullUse").filter(|v| truthy(Some(v)));
        let then = get(pc, "then").filter(|v| truthy(Some(v)));
        let no_gap = get(pc, "noGap");
        let mut rows = vec![
            row("Most usable".into(), aw(n(get(pc, "maxUnits"))), "draining as fast as possible".into(), true),
            row(
                format!("At current pace {}", num(n(get(pc, "demandUnitsPerHour")) * 168.0, 1)),
                format!("{}{}", num_v(get(at, "usedUnits"), 1), if lost >= 0.05 { format!(" ({} unused)", num(lost, 1)) } else { String::new() }),
                join(cr(at), gap(at)),
                false,
            ),
        ];
        rows.push(match full {
            Some(full) => row(
                "Use it all".into(),
                format!(
                    "at least {}{}",
                    wk(n(full.get("unitsPerHour"))),
                    then.map_or_else(String::new, |th| format!(", then {} from {}", num(n(th.get("unitsPerHour")) * 168.0, 1), self.day(th.get("from"))))
                ),
                join(cr(Some(full)), gap(Some(full))),
                false,
            ),
            None => row(
                "Use it all".into(),
                "as fast as possible".into(),
                format!("no steady pace up to {}/week gets there", num(n(get(curve.last(), "unitsPerHour")) * 168.0, 1)),
                false,
            ),
        });
        let ng_lost = n(get(no_gap, "lostUnits"));
        rows.push(row(
            "Never run out".into(),
            format!("at most {}", wk(n(get(no_gap, "unitsPerHour")))),
            format!("{} used{}", num_v(get(no_gap, "usedUnits"), 1), if ng_lost >= 0.05 { format!(", {} unused", num(ng_lost, 1)) } else { String::new() }),
            false,
        ));
        let mut notes: Vec<String> = Vec::new();
        if !curve.is_empty() {
            let pts: Vec<String> = curve.iter().map(|v| format!("{}: {}", num(n(v.get("unitsPerHour")) * 168.0, 1), num_v(v.get("usedUnits"), 1))).collect();
            notes.push(format!("Usage by steady pace (acct-weeks/week: used): {}", pts.join(", ")));
        }
        let steps: Vec<&Value> = arr(get(pc, "steps")).iter().filter(|s| truthy(s.get("reachable"))).collect();
        if !steps.is_empty() && credits > 1.0 {
            let pts: Vec<String> = steps.iter().map(|s| format!("{}: {}", cat(s.get("credits")), num(n(s.get("unitsPerHour")) * 168.0, 1))).collect();
            notes.push(format!("Pace that uses {}", pts.join(", ")));
        }
        notes.push(format!(
            "Running short loses nothing, it only means waiting; quota is lost when a window resets unused or a {t} lapses{}",
            if p == "codex" {
                ". A reset re-dates the window, so it is worth most right after a window opens"
            } else {
                ". A refill lasts only until that account's own reset date"
            }
        ));
        Some(Ladder {
            heading: format!("Getting the most out of it (next {span})"),
            title: Some(format!("Next {span}, from the same simulation as the scenarios above. A signal for dispatchers; the pool does not enforce it.")),
            rows,
            note: Some(format!("{}.", notes.join(". "))),
        })
    }

    fn benefit_guidance(&self, p: &str) -> Option<&'a Value> {
        let f = self.f(p)?;
        let g = f.get("guidance")?;
        let at = js::date_parse_value(g.get("computedAt"));
        let expires = js::date_parse_value(get(get(self.sv(), "capacity"), "staleAfter"));
        (g["format"] == "benefit-guidance/v1" && f["state"] != "unknown" && f["stale"] != true
            && at <= self.now && self.now - at < 15.0 * 60000.0 && expires > self.now).then_some(g)
    }

    /// The provider's next announced reset the forecast still counts on.
    fn known_reset(&self, p: &str) -> Option<&'a Value> {
        arr(self.f(p)?.get("knownResets")).iter().find(|r| r["status"] == "ahead" && js::date_parse_value(r.get("at")) > self.now)
    }

    /// The provider's promotion that runs now, as the forecast lists it.
    fn promotion(&self, p: &str) -> Option<&'a Value> {
        let time = |r: &Value, k| js::date_parse_value(r.get(k));
        arr(self.f(p)?.get("promotions")).iter().find(|r| time(r, "from") <= self.now && time(r, "until") > self.now)
    }

    /// Where a recorded reset stands, by the forecast's reading of the accounts.
    pub fn known_reset_status(&self, r: &pool_core::forecast::known::KnownReset, now: f64) -> &'static str {
        if r.at <= now { return "past"; }
        let seen = self.f(&r.provider).and_then(|f| arr(f.get("knownResets")).iter().find(|k| k["id"] == r.id.as_str()));
        match seen.and_then(|k| k["status"].as_str()) {
            Some("landed") => "landed early",
            Some(_) => "ahead, counted in the forecast",
            None => "ahead, in the forecast after the next refresh",
        }
    }

    /// The reset dispatch signal: its title, its detail, and whether it asks for routing now.
    fn reset_dispatch(&self, p: &str) -> Option<(&'static str, String, bool)> {
        let d = self.f(p)?.get("resetDispatch")?;
        self.benefit_guidance(p)?;
        if d["action"] == "route-eligible-work" && js::date_parse_value(d.get("until")) > self.now {
            let who = self.find_account(d.get("accountId")).map_or_else(|| text(d.get("accountId")), label);
            Some((if d["mode"] == "shadow" { "Preview: route eligible Codex work" } else { "Route eligible Codex work" },
                  format!("Favor {who} through {}. Its reset expires {}. Use queued work only; redemption still waits for the normal checks.", self.dt(d.get("until")), self.dt(d.get("creditExpiresAt"))), true))
        } else {
            Some(("Codex resets at risk", format!("{} projected to lapse at the current pace. No current reset dispatch preference; do not create work to consume them.", cat(d.get("baselineLapses"))), false))
        }
    }

    fn guidance_ladder(&self, p: &str, g: &Value) -> Ladder {
        let row = |label: &str, value: String, note: String, main: bool| LRow {
            label: label.into(), value, value_tone: None, note, main, assume: false, title: None,
        };
        let current = g.get("currentPolicy");
        let best = g.get("recommended");
        let mut rows = vec![
            row("Best-found capacity", aw(n(get(g.get("bestFound"), "usableUnits"))), "work plus terminal window quota; not a proven optimum".into(), true),
            row("Capacity gain", aw(n(g.get("capacityGainUnits"))), "benchmark improvement over current policy, including terminal quota".into(), false),
            row("Recurring supply", wk(n(g.get("sustainableUnitsPerHour"))), "sustainable natural renewals only".into(), false),
            row("Including banked benefits", wk(n(g.get("finiteHorizonUnitsPerHour"))), format!("finite-horizon average through {}; {} marginal account-weeks", self.day(g.get("until")), num(n(g.get("knownCreditsMarginalUnits")), 1)), false),
            row("Legacy baseline at current demand", format!("{} work + {} quota left", num(n(get(current, "deliveredUnits")), 1), num(n(get(current, "terminalWindowUnits")), 1)), if g["creditsModeled"] == false { "automation off; banked benefits excluded".into() } else { format!("{} {}s lapse; {} short; not a replay of automation", cat(get(current, "creditsLapsing")), self.term(p), duration_hours(get(current, "shortHours"))) }, false),
            row("Better allocation, same demand", format!("{} additional work", num(n(g.get("observedDemandDeliveredGainUnits")), 1)), "not assumed extra demand".into(), false),
            row("Additional work in schedule", aw(n(g.get("extraWorkNeededUnits"))), format!("by {}; not a minimum workload claim", self.dt(g.get("until"))), false),
        ];
        let steady = get(g.get("bestFound"), "steadyUnitsPerHour").and_then(Value::as_f64);
        if let Some(r) = self.known_reset(p) {
            let note = r["note"].as_str().map_or_else(String::new, |s| format!(" ({s})"));
            rows.insert(0, row("Known reset", self.dt(r.get("at")), format!("everyone's usage is reset by then; what is left is lost{note}"), true));
        }
        if let Some(r) = self.promotion(p) {
            rows.insert(0, row("Promotion", format!("{}x until {}", num(n(r.get("factor")), 1), self.dt(r.get("until"))), "quota left counts that many times over until then; what is left at the end is worth its usual amount again".into(), false));
        }
        if let Some((title, detail, now)) = self.reset_dispatch(p) {
            rows.insert(0, row(if now { "Dispatch now" } else { "Reset dispatch" }, title.into(), detail, now));
        }
        rows.push(row("Tested steady alternative", steady.map_or_else(|| "Front-load work now".into(), wk), "lowest tested steady pace near the best-found result; may need different account priorities; feasibility unverified".into(), false));
        for segment in arr(get(best, "segments")) {
            let span = format!("{} to {}", self.dt(segment.get("from")), self.dt(segment.get("until")));
            let (value, note) = if segment["uncapped"] == true && self.known_reset(p).is_some_and(|r| r["at"] == segment["until"]) {
                ("Uncapped".into(), format!("as fast as useful work allows, until the known reset; {span}"))
            } else if segment["uncapped"] == true {
                ("Uncapped".into(), format!("as fast as possible until the banked {}s are used; modeled {span} at the search ceiling", self.term(p)))
            } else if n(segment.get("unitsPerHour")) == 0.0 {
                ("Pause".into(), format!("{span}; no window renews in this span"))
            } else {
                (wk(n(segment.get("unitsPerHour"))), span)
            };
            rows.push(row("Schedule", value, note, false));
        }
        rows.push(row("Recommended accounting", format!("{} work + {} quota left", num(n(get(best, "deliveredUnits")), 1), num(n(get(best, "terminalWindowUnits")), 1)), format!("{} window waste; {} cap-stranded; {} credits lapse; {} below benchmark", num(n(get(best, "windowWasteUnits")), 1), num(n(get(best, "capStrandedUnits")), 1), cat(get(best, "creditsLapsing")), num(n(get(best, "objectiveGapUnits")), 2)), false));
        for a in arr(g.get("accounts")) {
            if arr(a.get("credits")).is_empty() { continue; }
            let who = self.find_account(a.get("accountId")).map_or_else(|| text(a.get("accountId")), label);
            let deadline = if truthy(a.get("deadline")) { format!("; redemption {}", self.dt(a.get("deadline"))) } else { String::new() };
            let plan = if truthy(a.get("creditPlanAction")) { format!("published creditPlan: {}{}", text(a.get("creditPlanAction")), if truthy(a.get("creditPlanDrainBy")) { format!(" by {}", self.dt(a.get("creditPlanDrainBy"))) } else { String::new() }) } else { text(a.get("creditPlanReason")) };
            rows.push(row(&who, format!("{}{deadline}", text(a.get("action")).replace('-', " ")), format!("extra-work schedule; at current demand: {}{}. {}; {plan}; advisory only", text(a.get("currentDemandAction")).replace('-', " "), if truthy(a.get("currentDemandDeadline")) { format!(" {}", self.dt(a.get("currentDemandDeadline"))) } else { String::new() }, if a["differsFromLegacyBaseline"] == true { "same-demand policy differs from legacy baseline" } else { "no material same-demand difference from legacy baseline" }), false));
        }
        let mut note = format!(
            "Bounded search, {} evaluations. Known general credits only; no future grants. Rates are finite and modeled, not measured throughput. Delivered work, terminal quota and credits are separate; redeeming is not usage. Legacy burst reference: {} account-weeks, not an optimum. Baseline is bare simulate, not a replay of creditPlan, real-time redemption gates or future replanning. Only a current reset dispatch action changes routing; redemption checks are unchanged.",
            cat(g.get("evaluations")), num(n(get(g.get("benchmark"), "legacyBurstUnits")), 1)
        );
        if g["budgetExhausted"] == true { note += " Search budget reached; a better schedule may exist."; }
        Ladder { heading: "Reset and refill guidance".into(), title: Some(format!("Advisory forecast through {}", self.dt(g.get("until")))), rows, note: Some(note) }
    }
}

// ---------------------------------------------------------------- Provider cards

pub struct Stat {
    pub tone: Option<Tone>,
    pub label: String,
    pub value: String,
    pub sub: String,
}

pub struct SupplySlice {
    pub weight: f64,
    pub left: f64,
    pub title: String,
}

pub struct AcctLine {
    pub name: String,
    pub email: String,
    pub next: bool,
    pub used: Option<f64>,
    pub reset_title: String,
    pub resets: String,
    pub credits: Option<(String, String)>,
}

pub struct ProviderCard {
    pub id: String,
    pub name: String,
    pub accounts: String,
    pub cost: Option<(String, String)>,
    pub state: (Tone, &'static str),
    pub state_title: String,
    pub remaining: String,
    pub total: String,
    pub supply: Vec<SupplySlice>,
    pub stats: Vec<Stat>,
    pub ladder: Option<Ladder>,
    pub pace: Option<Ladder>,
    pub lines: Vec<AcctLine>,
    pub empty: bool,
}

impl<'a> Ctx<'a> {
    /// `providerHtml(p)`
    pub fn provider_card(&self, p: &str) -> ProviderCard {
        let f = self.f(p);
        let su = get(f, "supply");
        let pr = get(f, "projection");
        let s = self.sc(p);
        let list = self.accounts(p);
        let live: Vec<&Value> = list.iter().copied().filter(|a| !truthy(a.get("disabled"))).collect();
        let total = if js::nullish(get(su, "weightedAccounts")) { live.iter().map(|a| self.weight(a)).sum() } else { n(get(su, "weightedAccounts")) };
        let remaining = if js::nullish(get(su, "remainingUnits")) {
            live.iter().map(|a| self.window_weight(a) * (100.0 - or(get(weekly(a), "used"), 100.0)) / 100.0).sum()
        } else {
            n(get(su, "remainingUnits"))
        };
        let up = self.next_up(p);
        let cost = self.plan_cost(p);
        let credits: f64 = live.iter().map(|a| if truthy(a.get("creditsKnown")) { or(a.get("creditCount"), 0.0) } else { 0.0 }).sum();
        let planned = self.plan(f).map(|cp| arr(cp.get("credits")));
        let lapsing = match planned {
            Some(c) => c.iter().filter(|c| s_eq(c.get("outcome"), "lapses")).count() as f64,
            None => or(get(get(f, "creditOutlook"), "creditsLapsing"), 0.0),
        };
        let saving = planned.map_or(0, |c| c.iter().filter(|c| !s_eq(c.get("action"), "wait") && s_eq(c.get("outcome"), "used")).count());
        let b = get(s, "bankedCredits").filter(|v| truthy(Some(v)));
        let g = get(s, "weeklyGrant").filter(|v| truthy(Some(v)));
        let n0 = get(s, "naturalOnly");
        let t = self.term(p);
        let ratio = get(pr, "demandToNaturalSupply");
        let demand_rate = get(get(f, "demand"), "unitsPerHour");
        let state = get(f, "state");
        let thin = s_eq(get(f, "demandEvidence"), "insufficient-weekly-observations");
        let missing_weight = live.iter().any(|a| !self.weight(a).is_finite());
        let demand_note = if missing_weight {
            "weekly plan weight unknown".into()
        } else if thin {
            "not enough observed hours".into()
        } else if js::nullish(demand_rate) {
            "demand unavailable".into()
        } else {
            let mut note = format!("{} acct-weeks per week", num(n(demand_rate) * 168.0, 1));
            let recovered = or(get(get(f, "demand"), "reconstructedHours"), 0.0);
            if recovered > 0.0 {
                note.push_str(&format!("; {} of observations from history", duration_hours(get(get(f, "demand"), "reconstructedHours"))));
            }
            let broken = or(get(get(f, "demand"), "brokenCacheHours"), 0.0);
            if broken > 0.0 {
                note.push_str(&format!("; {} with a broken prompt cache left out", duration_hours(get(get(f, "demand"), "brokenCacheHours"))));
            }
            note
        };
        let runway = if missing_weight {
            Stat { tone: Some(Tone::Warn), label: "Runway".into(), value: "?".into(), sub: "weekly plan weight unknown".into() }
        } else if s_eq(state, "unknown") && live.iter().any(|a| a.get(pool_core::plan_weight::FIELD).is_some()) {
            Stat { tone: None, label: "Runway".into(), value: "?".into(), sub: if thin { "insufficient weekly quota observations" } else { "weekly forecast unavailable" }.into() }
        } else if !truthy(state) {
            Stat { tone: None, label: "Runway".into(), value: "?".into(), sub: "no forecast yet".into() }
        } else if truthy(get(pr, "firstOutageAt")) {
            let after = if truthy(get(pr, "creditsModeled")) {
                let k = if js::nullish(get(b, "creditsUsed")) { or(get(pr, "creditsUsed"), 0.0) } else { n(get(b, "creditsUsed")) };
                if k > 0.0 { format!(", after {}", plural(k, t)) } else { String::new() }
            } else {
                String::new()
            };
            let grant = if g.is_some() && !truthy(get(g, "firstOutageAt")) { format!("; none with 1 new {t}/week") } else { String::new() };
            Stat { tone: Some(Tone::Bad), label: "Time to shortfall".into(), value: self.shortfall_when(get(pr, "firstOutageAt")), sub: format!("~{} total short{after}{grant}", duration_hours(get(pr, "outageHours"))) }
        } else {
            let used = n(get(b, "creditsUsed"));
            let sub = if truthy(get(n0, "firstOutageAt")) && used != 0.0 && !used.is_nan() {
                format!("covered by {}", plural(used, &format!("banked {t}")))
            } else {
                format!("next {}", forecast_horizon(get(pr, "horizonHours")))
            };
            Stat { tone: Some(Tone::Ok), label: "Runway".into(), value: "No shortfall".into(), sub }
        };
        let ratio_n = n(ratio);
        let stats = vec![
            Stat {
                tone: (ratio_n > 1.2).then_some(Tone::Warn),
                label: "Demand".into(),
                value: if js::nullish(ratio) { "?".into() } else { format!("{}x {}", num(ratio_n, 2), if self.benefit_guidance(p).is_some() { "recurring" } else { "supply" }) },
                sub: demand_note,
            },
            runway,
            Stat {
                tone: (lapsing != 0.0 && !lapsing.is_nan()).then_some(Tone::Warn),
                label: format!("Banked {t}s"),
                value: js::number_to_string(credits),
                sub: if lapsing != 0.0 && !lapsing.is_nan() {
                    format!("{} may lapse unused", js::number_to_string(lapsing))
                } else if saving > 0 {
                    format!("{saving} planned for use")
                } else {
                    "none at risk".into()
                },
            },
        ];
        let supply = live
            .iter()
            .filter(|_| !missing_weight)
            .map(|a| {
                let left = weekly(a).map_or(0.0, |w| (100.0 - n(w.get("used"))).max(0.0));
                SupplySlice { weight: self.window_weight(a), left, title: format!("{}: {}% left", label(a), js::round(left)) }
            })
            .collect();
        let mut sorted = live.clone();
        js::sort_by(&mut sorted, |x, y| or(get(weekly(x), "resetAt"), 0.0) - or(get(weekly(y), "resetAt"), 0.0));
        let lines = sorted
            .iter()
            .map(|a| {
                let w = weekly(a);
                let count = n(a.get("creditCount"));
                AcctLine {
                    name: label(a),
                    email: text(a.get("email")),
                    next: up.is_some_and(|u| u.get("id") == a.get("id")),
                    used: w.and_then(|w| fmt::number(w.get("used"))),
                    reset_title: w.map_or_else(String::new, |w| format!("{} reset {}", period(w), self.dt(w.get("resetAt")))),
                    resets: w.map_or_else(String::new, |w| self.reset_when(w.get("resetAt"))),
                    credits: (count != 0.0 && !count.is_nan()).then(|| (cat(a.get("creditCount")), format!("{t}{}", if count == 1.0 { "" } else { "s" }))),
                }
            })
            .collect();
        let cost_line = (cost.count > 0).then(|| {
            let mut tip: Vec<String> = cost.sources.iter().map(|x| source_text(x)).collect::<Vec<_>>();
            let mut tip_text = tip.join("; ");
            if cost.missing > 0 {
                tip_text += &format!("; {} account(s) unpriced", cost.missing);
            }
            tip.clear();
            (format!("{}/mo{}", usd(cost.usd, 0), if cost.missing > 0 { "+" } else { "" }), tip_text)
        });
        ProviderCard {
            id: p.to_string(),
            name: self.pname(p),
            accounts: plural(list.len() as f64, "account"),
            cost: cost_line,
            state: state_of(state),
            state_title: format!("Capacity forecast state{}", if truthy(get(f, "since")) { format!(" since {}", self.dt(get(f, "since"))) } else { String::new() }),
            remaining: if missing_weight { "?".into() } else { num(remaining, 1) },
            total: if missing_weight { "?".into() } else { num(total, 1) },
            supply,
            stats,
            ladder: self.ladder(p),
            pace: self.pace(p),
            lines,
            empty: list.is_empty(),
        }
    }
}

// ---------------------------------------------------------------- Timeline

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    Reset,
    ResetNext,
    Used,
    Lapse,
    Credit,
}

pub struct TlRow {
    pub provider: Option<String>,
    pub label: String,
    pub title: String,
    /// The shortfall band: start and width in percent of the span, with its text.
    pub band: Option<(f64, f64, String, String)>,
    pub marks: Vec<(Mark, f64, String)>,
}

pub struct Timeline {
    pub ticks: Vec<(f64, String, bool)>,
    pub rows: Vec<TlRow>,
}

impl<'a> Ctx<'a> {
    /// `timelineHtml()`: the next 14 days.
    pub fn timeline(&self) -> Timeline {
        let start = self.now;
        let span = 14.0 * D;
        let end = start + span;
        let x = |t: f64| (t - start) / span * 100.0;
        let inside = |v: Option<&Value>| ok_time(v) && ts(v) >= start && ts(v) <= end;
        let mut ticks = Vec::new();
        // As the browser steps: local midnight today, then 24 hours at a time.
        let mut d = self.z.day_start(start) + D;
        while d < end {
            let (text, weekend) = fmt::tick(self.z, d);
            ticks.push((x(d), text, weekend));
            d += D;
        }
        let mut rows = Vec::new();
        for p in self.provider_ids() {
            let pr = get(self.f(&p), "projection");
            let b = get(self.sc(&p), "bankedCredits");
            let t = self.term(&p);
            let band = (truthy(get(pr, "firstOutageAt")) && inside(get(pr, "firstOutageAt"))).then(|| {
                let l = x(ts(get(pr, "firstOutageAt")));
                let w = (100.0 - l).min(n(get(pr, "outageHours")) * H / span * 100.0);
                let title = format!(
                    "Projected shortfall{}: about {} with every account at its limit, starting {}",
                    if truthy(get(pr, "creditsModeled")) { " after banked credits" } else { "" },
                    duration_hours(get(pr, "outageHours")),
                    self.dt(get(pr, "firstOutageAt"))
                );
                (l, w, format!("~{} short", duration_hours(get(pr, "outageHours"))), title)
            });
            rows.push(TlRow { provider: Some(p.clone()), label: self.pname(&p), title: String::new(), band, marks: Vec::new() });
            for a in self.accounts(&p).into_iter().filter(|a| !truthy(a.get("disabled"))) {
                let mut marks = Vec::new();
                if let Some(w) = weekly(a).filter(|w| ok_time(w.get("resetAt"))) {
                    // Each later reset one window length on: a week, or 30 days for a 720-hour window.
                    let every = Some(n(w.get("durationSeconds")) * 1000.0).filter(|d| *d >= H).unwrap_or(7.0 * D);
                    let mut r = ts(w.get("resetAt"));
                    let mut k = 0;
                    while r <= end && k < 4 {
                        if r >= start {
                            let title = if k > 0 { format!("Following {} reset ", period_word(w)) } else { format!("{} reset ", period(w)) };
                            marks.push((if k > 0 { Mark::ResetNext } else { Mark::Reset }, x(r), title + &fmt::dt_ms(self.z, r)));
                        }
                        r += every;
                        k += 1;
                    }
                }
                for r in arr(get(b, "redemptions")) {
                    if r.get("id") == a.get("id") && inside(r.get("at")) {
                        marks.push((Mark::Used, x(ts(r.get("at"))), format!("Projected: {t} used {}", self.dt(r.get("at")))));
                    }
                }
                let lapses = arr(get(b, "lapses"));
                for l in lapses {
                    if l.get("id") == a.get("id") && inside(l.get("at")) {
                        marks.push((Mark::Lapse, x(ts(l.get("at"))), format!("Projected: {t} lapses unused {}", self.dt(l.get("at")))));
                    }
                }
                let mut spent: Vec<f64> = arr(get(b, "redemptions")).iter().filter(|r| r.get("id") == a.get("id")).map(|r| ts(r.get("at"))).collect();
                spent.sort_by(f64::total_cmp);
                let mut expiries: Vec<Value> = match a.get("creditExpiries") {
                    Some(Value::Array(e)) => e.clone(),
                    _ if truthy(a.get("nextCreditExpiry")) => vec![a.get("nextCreditExpiry").cloned().unwrap_or(Value::Null)],
                    _ => Vec::new(),
                };
                js::sort_by(&mut expiries, |p1, p2| ts(Some(p1)) - ts(Some(p2)));
                for e in &expiries {
                    let et = ts(Some(e));
                    if let Some(k) = spent.iter().position(|r| *r <= et) {
                        spent.remove(k);
                        continue;
                    }
                    let near_lapse = lapses.iter().any(|l| l.get("id") == a.get("id") && (ts(l.get("at")) - et).abs() < 2.0 * H);
                    if inside(Some(e)) && !near_lapse {
                        marks.push((Mark::Credit, x(et), format!("{t} credit expires {}", self.dt(Some(e)))));
                    }
                }
                rows.push(TlRow { provider: None, label: label(a), title: text(a.get("email")), band: None, marks });
            }
        }
        Timeline { ticks, rows }
    }
}

// ---------------------------------------------------------------- Accounts

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    All,
    Credits,
    Attention,
}

impl Filter {
    pub const ALL: [(Filter, &'static str, &'static str); 3] =
        [(Filter::All, "all", "All"), (Filter::Credits, "credits", "Has credits"), (Filter::Attention, "attention", "Needs attention")];

    pub fn parse(s: Option<&str>) -> Filter {
        match s {
            Some("credits") => Filter::Credits,
            Some("attention") => Filter::Attention,
            _ => Filter::All,
        }
    }

    pub fn key(self) -> &'static str {
        Filter::ALL.iter().find(|(f, _, _)| *f == self).map_or("all", |(_, k, _)| k)
    }
}

pub struct Col {
    pub head: String,
    /// Width in percent of the table (its `<col>`).
    pub w: u8,
    pub tip: Option<String>,
    /// Hidden on narrow screens.
    pub sm: bool,
}

pub enum Cell {
    Who { tone: Tone, status: &'static str, name: String, email: String, next: bool, notes: Vec<(Tone, String)>, reauth: Option<Act> },
    Plan { name: String, weight: Option<String>, sub: Option<String>, tip: String },
    /// A quiet word in place of a value: "read failed".
    Dim(&'static str),
    /// Every quota window the account reports, one labelled meter each with its reset, then the
    /// banked resets that clear that usage; `empty` when no window is reported.
    Usage { lines: Vec<UsageLine>, empty: Option<&'static str>, banked: Vec<Banked> },
}

/// One quota window in an account's usage cell: "Weekly", "30-day", "5-hour", "Fable cap", and
/// when it resets: `reset` ("4d 16h", "due", "not started") and `when` ("Sun, Dec 13 1:59 AM", or a
/// time of day within a day).
pub struct UsageLine {
    pub label: String,
    pub title: String,
    pub used: f64,
    pub tick: Option<f64>,
    pub reset: String,
    pub when: Option<String>,
}

/// Banked resets an account holds: `pips` diamonds (none for model-only), what they are, and
/// when the next one expires (soon when under 8 days).
pub struct Banked {
    pub pips: usize,
    pub text: String,
    pub title: String,
    pub expiry: Option<(String, String, bool)>,
}

pub struct KV {
    pub key: String,
    pub value: String,
    pub note: Option<String>,
}

pub struct Detail {
    pub review_refill: bool,
    pub windows: Vec<KV>,
    pub models_ready: String,
    pub models: Vec<(String, bool)>,
    pub list_read: String,
    pub plan: Vec<KV>,
    pub notes: Vec<String>,
    pub id: String,
    /// Usage and plan refreshes, and sign-in.
    pub acts: Vec<Act>,
}

pub struct Row {
    pub id: String,
    pub cells: Vec<Cell>,
    pub open: bool,
    pub detail: Option<Detail>,
}

pub struct AcctTable {
    pub provider: String,
    /// "Connect {name}"
    pub connect: Act,
    pub name: String,
    pub summary: String,
    pub state: (Tone, &'static str),
    pub cols: Vec<Col>,
    pub rows: Vec<Row>,
}

pub struct AccountsView {
    pub filter: Filter,
    pub shown: String,
    pub tables: Vec<AcctTable>,
}

fn elapsed_pct(w: &Value, now: f64) -> Option<f64> {
    let d = n(w.get("durationSeconds"));
    (d != 0.0 && !d.is_nan() && ok_time(w.get("resetAt"))).then(|| (100.0 - (ts(w.get("resetAt")) - now) / (d * 1000.0) * 100.0).clamp(0.0, 100.0))
}

/// A window's length as people say it: "Weekly", "5-hour", and "30-day" for a 720-hour window.
fn period(w: &Value) -> String {
    let label = text(w.get("label"));
    let secs = n(w.get("durationSeconds"));
    if label != "Weekly" && secs >= 2.0 * 86400.0 && secs % 86400.0 == 0.0 {
        format!("{}-day", js::number_to_string(secs / 86400.0))
    } else {
        label
    }
}

/// `period(w)` in a sentence: "weekly", "30-day".
fn period_word(w: &Value) -> String {
    period(w).to_lowercase()
}

impl<'a> Ctx<'a> {
    fn usage_error(&self, a: &Value) -> Option<String> {
        let until = ts(a.get("usageReadPausedUntil"));
        if until.is_finite() {
            let local = fmt::dt_ms(self.z, until);
            return Some(if until > self.now {
                format!("Usage reads paused after HTTP 429; {} remaining (retry at {local})", usage_pause_duration(until - self.now))
            } else {
                format!("Usage read pause ended at {local}; the next refresh can retry")
            });
        }
        a.get("error").and_then(Value::as_str).filter(|e| !e.is_empty() && *e != CLAUDE_OAUTH_HINT).map(str::to_owned)
    }

    fn needs_attention(&self, a: &Value) -> bool {
        !truthy(a.get("disabled"))
            && (subscription_access_denied(a)
                || truthy(a.get("refreshError"))
                || truthy(a.get("usageStale"))
                || s_eq(a.get("status"), "unknown")
                || !s_eq(a.get("routingStatus"), "ready")
                || !s_eq(get(a.get("modelList"), "source"), "live")
                || or(get(weekly(a), "used"), 0.0) >= 80.0
                || model_wins(a).iter().any(|w| n(w.get("used")) >= 85.0))
    }

    /// Read as routing reads it: a window whose use still rounds to 0% has started once its
    /// reset stops floating a full window ahead.
    fn not_started(&self, a: &Value, w: &Value) -> bool {
        s_eq(a.get("provider"), "codex")
            && n(w.get("used")) == 0.0
            && ts(w.get("resetAt")) - self.now >= n(w.get("durationSeconds")) * 1000.0 - pool_core::routing::NOT_STARTED_SLACK_MS
    }

    /// `statusOf(a)`
    pub fn status_of(&self, a: &Value) -> (Tone, &'static str) {
        if truthy(a.get("disabled")) {
            (Tone::Neutral, "Disabled")
        } else if subscription_access_denied(a) {
            (Tone::Bad, "Subscription access denied")
        } else if reauth_needed(a) {
            (Tone::Bad, "Sign-in expired")
        } else if s_eq(a.get("status"), "exhausted") && !truthy(a.get("usageStale")) {
            (Tone::Bad, "At limit")
        } else if truthy(a.get("usageStale")) {
            (Tone::Warn, "Last known")
        } else if s_eq(a.get("status"), "unknown") {
            (Tone::Warn, "Not verified")
        } else if s_eq(a.get("routingStatus"), "blocked") {
            (Tone::Warn, "Routing paused")
        } else if !s_eq(a.get("routingStatus"), "ready") {
            (Tone::Warn, "Not routed")
        } else {
            (Tone::Ok, "Ready")
        }
    }

    /// `accountNotes(a)`: what is wrong, cause first.
    pub fn account_notes(&self, a: &Value) -> Vec<(Tone, String)> {
        let mut out = Vec::new();
        let e = a.get("refreshError").filter(|e| truthy(Some(e)));
        let since = |e: Option<&Value>| if truthy(get(e, "since")) { format!(" since {}", self.dt(get(e, "since"))) } else { String::new() };
        if s_eq(get(e, "code"), "reauth_required") {
            let msg = if truthy(get(e, "message")) { format!(" ({})", cat(get(e, "message"))) } else { String::new() };
            let who = js::coalesce([a.get("email"), a.get("id")]).filter(|v| truthy(Some(v))).map_or_else(String::new, |v| text(Some(v)));
            out.push((Tone::Bad, format!("Sign-in expired{}: the provider rejected this account's saved login. Sign in again as {who}.{msg}", since(e))));
        } else if e.is_some() {
            let attempts = if n(get(e, "attempts")) > 1.0 { format!(" ({} attempts)", cat(get(e, "attempts"))) } else { String::new() };
            out.push((Tone::Warn, format!("Token refresh failing{}{attempts}; the proxy keeps retrying.", since(e))));
        }
        if subscription_access_denied(a) {
            out.push((Tone::Bad, CLAUDE_OAUTH_HINT.into()));
        }
        if let Some(err) = self.usage_error(a) {
            out.push((Tone::Bad, err));
        }
        if truthy(a.get("usageStale")) {
            let from = if truthy(a.get("usageUpdatedAt")) { format!(" from {}", self.dt(a.get("usageUpdatedAt"))) } else { String::new() };
            out.push((Tone::Warn, format!("Showing last known usage{from}. Refresh retries automatically.")));
        }
        let rs = a.get("routingStatus");
        if !subscription_access_denied(a) && !truthy(a.get("disabled")) && s_eq(a.get("status"), "available") && !truthy(a.get("usageStale")) && truthy(rs) && !s_eq(rs, "ready") {
            let what = match rs.and_then(Value::as_str) {
                Some("ready") => "ready",
                Some("blocked") => "temporarily unavailable",
                Some("disabled") => "disabled",
                _ => "not verified",
            };
            out.push((Tone::Warn, format!("Quota available; routing: {what}.")));
        }
        if truthy(a.get("routingError")) {
            out.push((Tone::Bad, cat(a.get("routingError"))));
        }
        let ml = a.get("modelList");
        if truthy(ml) && !s_eq(get(ml, "source"), "live") {
            let err = if truthy(get(ml, "error")) { format!(" (last read failed: {})", cat(get(ml, "error"))) } else { String::new() };
            out.push((Tone::Warn, format!("Live model list not read yet{err}; no requests are routed to this account until it is.")));
        } else if truthy(get(ml, "error")) {
            out.push((Tone::Warn, format!("Live model list: last read failed ({}); routing keeps the last good list.", cat(get(ml, "error")))));
        }
        out
    }

    /// The banked resets an account holds, all-model ones first; none when unknown (the open
    /// row's details say so) or when it holds none.
    fn banked(&self, a: &Value) -> Vec<Banked> {
        if !truthy(a.get("creditsKnown")) {
            return Vec::new();
        }
        let t = self.term(&text(a.get("provider")));
        let mut out = Vec::new();
        let count = n(a.get("creditCount"));
        if count > 0.0 {
            let days = if truthy(a.get("nextCreditExpiry")) { (ts(a.get("nextCreditExpiry")) - self.now) / D } else { f64::INFINITY };
            let all: Vec<String> = arr(a.get("creditExpiries")).iter().map(|e| self.dt(Some(e))).collect();
            let expiry = truthy(a.get("nextCreditExpiry")).then(|| {
                let when = match self.in_t(a.get("nextCreditExpiry")).as_str() {
                    "" => "expiry time unknown".into(),
                    "due" => "expiry due".into(),
                    left => format!("{} in {left}", if count > 1.0 { "next expires" } else { "expires" }),
                };
                (when, self.dt(a.get("nextCreditExpiry")), days < 8.0)
            });
            out.push(Banked {
                pips: count.clamp(0.0, 6.0) as usize,
                text: plural(count, &format!("banked {t}")),
                title: format!("{}{}", plural(count, &format!("banked {t}")), if all.is_empty() { String::new() } else { format!(": expires {}", all.join(", ")) }),
                expiry,
            });
        }
        if let Some((m, label)) = model_only(a) {
            out.push(Banked { pips: 0, text: format!("{} model-only {t}", cat(Some(&m))), title: label, expiry: None });
        }
        out
    }

    /// How the main window's use compares with the time elapsed in it.
    fn window_pace(&self, a: &Value, w: &Value) -> Option<(String, bool)> {
        if self.not_started(a, w) {
            return Some(("not started".into(), false));
        }
        let used = n(w.get("used"));
        if used >= 100.0 {
            return None;
        }
        let diff = js::round(used - elapsed_pct(w, self.now)?);
        let text = if diff.abs() < 5.0 {
            "on pace".to_string()
        } else if diff > 0.0 {
            format!("{} pts ahead", js::number_to_string(diff))
        } else {
            format!("{} pts under", js::number_to_string(-diff))
        };
        Some((text, diff >= 15.0))
    }

    /// Every window the account reports: the main one first (with its pace), then shorter
    /// all-model windows, then model caps, each with when it resets unless that is the main
    /// window's reset.
    fn usage_cell(&self, p: &str, a: &Value) -> Cell {
        let main = weekly(a);
        let is_main = |w: &Value| main.is_some_and(|m| std::ptr::eq(m, w));
        let mut list: Vec<&Value> = windows(a).iter().filter(|w| !js::nullish(w.get("used"))).collect();
        let rank = |w: &Value| if is_main(w) { 0 } else if truthy(w.get("common")) { 1 } else { 2 };
        list.sort_by(|x, y| rank(x).cmp(&rank(y)).then(n(y.get("durationSeconds")).total_cmp(&n(x.get("durationSeconds")))));
        let lines = list
            .into_iter()
            .map(|w| {
                let used = n(w.get("used"));
                let at = w.get("resetAt");
                let resets = if ok_time(at) { format!(", resets {}", self.dt(at)) } else { String::new() };
                let pct = format!("{}% used{resets}", js::round(used));
                let not_started = if is_main(w) { self.not_started(a, w) } else { !ok_time(at) && used == 0.0 };
                let (reset, when) = if not_started {
                    ("not started".to_string(), None)
                } else if !ok_time(at) {
                    ("time unknown".to_string(), None)
                } else if ts(at) <= self.now {
                    ("due".to_string(), Some("latest usage applies".to_string()))
                } else {
                    (self.in_t(at), Some(if ts(at) - self.now < D { self.clock(at) } else { format!("{} {}", self.day(at), self.clock(at)) }))
                };
                let (label, title, tick) = if is_main(w) {
                    let elapsed = elapsed_pct(w, self.now);
                    let pace = self.window_pace(a, w).filter(|_| !not_started).map_or_else(String::new, |p| format!(" ({})", p.0));
                    let label = period(w);
                    let title = format!(
                        "{} · {label}: {pct}{}. Tick: share of the window elapsed.",
                        text(w.get("scope")),
                        elapsed.map_or_else(String::new, |e| format!("; {}% of the window elapsed{pace}", js::round(e)))
                    );
                    (label, title, elapsed)
                } else if truthy(w.get("common")) {
                    let label = period(w);
                    let title = format!("{} · {label} rolling window: {pct}", text(w.get("scope")));
                    (label, title, None)
                } else {
                    let (name, detail) = self.model_limit(p, w);
                    let title = format!("{name}: {pct}. {detail} At the limit those requests spill to the next account.");
                    (name.split(" (").next().unwrap_or(&name).to_string(), title, None)
                };
                UsageLine { label, title, used, tick, reset, when }
            })
            .collect::<Vec<_>>();
        let empty = lines.is_empty().then_some(if truthy(a.get("usageUpdatedAt")) { "No windows reported" } else { "Usage not read yet" });
        Cell::Usage { lines, empty, banked: self.banked(a) }
    }

    /// `planCell(a)`
    fn plan_cell(&self, a: &Value) -> Cell {
        let pr = self.price_of(a);
        let name = plan_name(a);
        if name.is_empty() && pr.is_none() {
            return Cell::Dim(if truthy(a.get("planError")) { "read failed" } else { "not read yet" });
        }
        let plan = a.get("plan");
        let mut subs = Vec::new();
        if let Some(pr) = &pr {
            subs.push(format!("{}/mo{}", usd(pr.usd, 0), if pr.source == "list" { " list" } else { "" }));
        }
        if truthy(get(plan, "renewsAt")) {
            subs.push(format!("{} {}", if s_eq(get(plan, "status"), "ends") { "ends" } else { "renews" }, self.day(get(plan, "renewsAt"))));
        }
        let tip: Vec<String> = [
            pr.as_ref().map_or_else(String::new, |p| source_text(&p.source)),
            pr.as_ref().map_or_else(String::new, |p| p.detail.clone()),
            if truthy(get(plan, "readAt")) { format!("read {}", ago(get(plan, "readAt"), self.now)) } else { String::new() },
            if truthy(a.get("planError")) { format!("last read failed: {}", cat(a.get("planError"))) } else { String::new() },
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
        let w = self.weight(a);
        Cell::Plan {
            name: if name.is_empty() { "?".into() } else { name },
            weight: if !w.is_finite() { Some("weight unknown".into()) } else if a[pool_core::plan_weight::FIELD]["source"] == "tier-estimate" {
                Some(format!("~{}x", js::number_to_string(w)))
            } else { (w != 1.0).then(|| format!("{}x", js::number_to_string(w))) },
            sub: (!subs.is_empty()).then(|| subs.join(" · ")),
            tip: tip.join("; "),
        }
    }

    /// When the main window renews, which window that is, and the banked resets held.
    /// `detailHtml(a)`
    fn detail(&self, a: &Value) -> Detail {
        let models: Vec<(String, bool)> =
            js::entries(a.get("routingModels")).into_iter().map(|(m, r)| (m, s_eq(r.get("status"), "ready"))).collect();
        let down = models.iter().filter(|(_, ok)| !ok).count();
        let v = self.value_row(a);
        let waste = arr(get(get(self.v, "waste"), "measured")).iter().find(|x| x.get("id") == a.get("id"));
        let pr = self.price_of(a);
        let plan = a.get("plan");
        let t = self.term(&text(a.get("provider")));
        let windows = windows(a)
            .iter()
            .map(|w| KV {
                key: format!("{} · {}", text(w.get("scope")), text(w.get("label"))),
                value: format!(
                    "{}, resets {}",
                    if js::nullish(w.get("used")) { "not reported".to_string() } else { format!("{}% used", js::round(n(w.get("used")))) },
                    self.dt(w.get("resetAt"))
                ),
                note: None,
            })
            .collect();
        let kv = |key: &str, value: String| KV { key: key.into(), value, note: None };
        let mut rows = vec![KV {
            key: "Plan".into(),
            value: format!(
                "{}{}",
                get(plan, "label").filter(|v| !v.is_null()).map_or_else(
                    || {
                        let n = plan_name(a);
                        if n.is_empty() { "not read yet".to_string() } else { n }
                    },
                    |l| text(Some(l))
                ),
                if truthy(get(plan, "status")) && !s_eq(get(plan, "status"), "active") { format!(" ({})", cat(get(plan, "status"))) } else { String::new() }
            ),
            note: None,
        }];
        rows.push(match &pr {
            Some(pr) => KV { key: "Price".into(), value: format!("{}/mo", usd(pr.usd, 0)), note: Some(format!("({})", source_text(&pr.source))) },
            None => kv("Price", "unknown".into()),
        });
        if self.writable && truthy(get(plan, "readAt")) {
            rows.push(kv("Plan last read", self.dt(get(plan, "readAt"))));
        }
        if truthy(get(plan, "renewsAt")) {
            rows.push(kv(if s_eq(get(plan, "status"), "ends") { "Ends" } else { "Renews" }, self.dt(get(plan, "renewsAt"))));
        }
        rows.push(kv(&format!("Banked {t}s"), if truthy(a.get("creditsKnown")) { cat(a.get("creditCount")) } else { "unknown".into() }));
        if let Some((m, label)) = model_only(a).filter(|_| truthy(a.get("creditsKnown"))) {
            rows.push(KV { key: "Model-only resets".into(), value: cat(Some(&m)), note: Some(format!("({label})")) });
        }
        let expiries = arr(a.get("creditExpiries"));
        rows.push(kv(
            "Expiries",
            if !expiries.is_empty() {
                expiries.iter().map(|e| self.dt(Some(e))).collect::<Vec<_>>().join(", ")
            } else if truthy(a.get("nextCreditExpiry")) {
                self.dt(a.get("nextCreditExpiry"))
            } else {
                "none".into()
            },
        ));
        if let Some(v) = v {
            let failed = n(v.get("failedRequests"));
            rows.push(KV {
                key: "Requests".into(),
                value: fmt::locale(or(v.get("requests"), 0.0), 0, 3),
                note: (failed != 0.0 && !failed.is_nan()).then(|| format!("({} failed)", cat(v.get("failedRequests")))),
            });
            let covered = v.get("unpricedRequests").is_some();
            rows.push(kv("API-equivalent", cost_label(js::finite(v.get("apiEquivalentUsd")), 2)));
            if let Some(api) = rows.last_mut() {
                api.note = if covered {
                    js::finite(v.get("apiEquivalentUsdPerRequest")).map(|p| format!("({}/priced request)", usd(p, 4)))
                } else {
                    truthy(v.get("requests")).then(|| format!("({}/request)", usd(n(v.get("apiEquivalentUsd")) / n(v.get("requests")), 4)))
                };
            }
            if !js::nullish(v.get("actualUsd")) {
                rows.push(KV {
                    key: "Actual cost".into(),
                    value: usd_v(v.get("actualUsd"), 2),
                    note: Some(if js::nullish(v.get("actualUsdPerRequest")) { "(idle)".into() } else { format!("({}/request)", usd_v(v.get("actualUsdPerRequest"), 4)) }),
                });
            }
            if a.get(pool_core::plan_weight::FIELD).is_none() {
                rows.push(kv("Plan weight", format!("{} account-week", cat(v.get("weight")))));
            }
        }
        if let Some(stamp) = a.get(pool_core::plan_weight::FIELD) {
            let baseline = if a["provider"] == "codex" { "Plus" } else { "Pro" };
            rows.push(kv("Plan weight", match pool_core::plan_weight::units(stamp) {
                Some(w) => format!("{}x {baseline} weekly allowance ({})", js::number_to_string(w), match stamp["source"].as_str() {
                    Some("tier-estimate") => "estimated", Some("plan-config") => "configured", Some("baseline") => "baseline",
                    Some("provider-weekly") => "provider allowance", _ => "published"
                }),
                None => match (a["provider"].as_str(), stamp["plan"].as_str()) {
                    (Some(p), Some(t)) => format!("Unknown weekly allowance; check capacityForecast.planWeights[{p}:{t}]"),
                    _ => "Unknown weekly allowance; refresh the account plan".into(),
                },
            }));
        }
        if let Some(w) = waste.filter(|w| truthy(w.get("windowsEnded"))) {
            let ended = plural(n(w.get("windowsEnded")), "window");
            let skipped = or(w.get("unmeasuredWindows"), 0.0);
            rows.push(kv("Unused at window end", match w.get("unusedUnits").and_then(Value::as_f64) {
                None => format!("not measured over {ended}"),
                Some(u) if skipped > 0.0 => format!("{} acct-weeks over {ended} ({} not measured)", num(u, 2), js::number_to_string(skipped)),
                Some(u) => format!("{} acct-weeks over {ended}", num(u, 2)),
            }));
        }
        let notes = [
            text(a.get("creditNote")),
            if truthy(a.get("planError")) { format!("Plan read failed: {}", cat(a.get("planError"))) } else { String::new() },
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
        let ml = a.get("modelList");
        let id = a.get("id").and_then(Value::as_str);
        let mut acts = vec![self.refresh("Refresh usage", id.map(str::to_string))];
        if self.writable && let Some(id) = id.filter(|id| !id.is_empty() && !truthy(a.get("disabled"))) {
            acts.push(Act::Live {
                text: "Refresh plan".into(),
                primary: false,
                does: Does::Refresh { open: Some(id.into()), plan: true },
                writable: true,
            });
        }
        acts.push(self.signin(
            if reauth_needed(a) { "Sign in again" } else { "Reconnect" },
            reauth_needed(a),
            a.get("provider").and_then(Value::as_str),
            id,
        ));
        Detail {
            review_refill: self.writable && a["provider"] == "claude" && a["disabled"] != true
                && a["creditsKnown"] == true && (n(a.get("creditCount")) > 0.0 || n(a.get("modelCreditCount")) > 0.0),
            windows,
            models_ready: format!("Models ({} of {} ready)", models.len() - down, models.len()),
            models,
            list_read: format!("Live list read {}", if truthy(get(ml, "fetchedAt")) { ago(get(ml, "fetchedAt"), self.now) } else { "never".into() }),
            plan: rows,
            notes,
            id: text(a.get("id")),
            acts,
        }
    }

    /// `accountsHtml(filter, openRow)`
    pub fn accounts_view(&self, filter: Filter, open: Option<&str>) -> AccountsView {
        let keep = |a: &Value| match filter {
            Filter::All => true,
            Filter::Credits => n(a.get("creditCount")) > 0.0 || model_only(a).is_some(),
            Filter::Attention => self.needs_attention(a),
        };
        let shown = self.all_accounts().iter().filter(|a| keep(a)).count();
        let tables = self
            .provider_ids()
            .into_iter()
            .map(|p| {
                let all = self.accounts(&p);
                let mut list: Vec<&Value> = all.iter().copied().filter(|a| keep(a)).collect();
                js::sort_by(&mut list, |x, y| or(get(weekly(x), "resetAt"), 0.0) - or(get(weekly(y), "resetAt"), 0.0));
                let (cols, cells) = self.columns(&p, &all);
                let up = self.next_up(&p);
                let rows = list
                    .iter()
                    .map(|a| {
                        let id = text(a.get("id"));
                        let is_open = open == Some(id.as_str());
                        Row { cells: cells.iter().map(|c| c(a, up)).collect(), open: is_open, detail: is_open.then(|| self.detail(a)), id }
                    })
                    .collect();
                let f = self.f(&p);
                let cost = self.plan_cost(&p);
                let su = get(f, "supply");
                let mut summary = plural(all.len() as f64, "account");
                if cost.count > 0 {
                    summary += &format!(" · {}/mo", usd(cost.usd, 0));
                }
                if truthy(su) {
                    summary += &format!(" · {} of {} account-weeks left", num_v(get(su, "remainingUnits"), 1), num_v(get(su, "weightedAccounts"), 1));
                }
                AcctTable { name: self.pname(&p), connect: self.signin(format!("Connect {}", self.pname(&p)), false, Some(&p), None), provider: p, summary, state: state_of(get(f, "state")), cols, rows }
            })
            .collect();
        AccountsView { filter, shown: format!("{shown} of {} accounts", self.all_accounts().len()), tables }
    }

    /// `columnsFor(p, list)`: columns from what the provider reports, and how each fills a cell.
    #[allow(clippy::type_complexity)]
    fn columns(&self, p: &str, list: &[&Value]) -> (Vec<Col>, Vec<Box<dyn Fn(&Value, Option<&Value>) -> Cell + '_>>) {
        let mut cols = vec![Col { head: "Account".into(), w: 27, tip: None, sm: false }];
        let mut cells: Vec<Box<dyn Fn(&Value, Option<&Value>) -> Cell + '_>> = vec![Box::new(move |a: &Value, up: Option<&Value>| {
            let (tone, status) = self.status_of(a);
            let who = js::coalesce([a.get("email"), a.get("id")]).filter(|v| truthy(Some(v))).map_or_else(String::new, |v| text(Some(v)));
            Cell::Who {
                tone,
                status,
                name: label(a),
                email: text(a.get("email")),
                next: up.is_some_and(|u| u.get("id") == a.get("id")),
                notes: self.account_notes(a),
                reauth: (reauth_needed(a) && !truthy(a.get("disabled"))).then(|| {
                    self.signin(format!("Sign in again as {who}"), true, a.get("provider").and_then(Value::as_str), a.get("id").and_then(Value::as_str))
                }),
            }
        })];
        if list.iter().any(|a| !plan_name(a).is_empty() || self.price_of(a).is_some()) {
            cols.push(Col { head: "Plan".into(), w: 16, tip: None, sm: false });
            cells.push(Box::new(move |a: &Value, _| self.plan_cell(a)));
        }
        let tip = format!(
            "Each quota window the account reports and when it resets, then the banked {}s it holds. Bar: share used. Tick: share of the main window elapsed.",
            self.term(p)
        );
        let p = p.to_string();
        cols.push(Col { head: "Usage & resets".into(), w: 57, tip: Some(tip), sm: false });
        cells.push(Box::new(move |a: &Value, _| self.usage_cell(&p, a)));
        (cols, cells)
    }
}

// ---------------------------------------------------------------- Usage & value

pub struct Kpi {
    pub label: &'static str,
    pub value: String,
    pub sub: String,
}

pub struct Bar {
    pub provider: String,
    pub label: String,
    pub title: String,
    /// Percent of the longest bar.
    pub width: f64,
    pub right: String,
    /// Under `right` (a session's actual cost).
    pub sub: String,
}

/// A row of "By model": API-equivalent against actual cost.
pub struct ModelCost {
    pub provider: String,
    pub model: String,
    pub requests: String,
    pub api: String,
    pub actual: String,
    pub coverage: Option<String>,
    pub api_per: String,
    pub actual_per: String,
    pub share: String,
}

/// A provider's total row under "By model" (the value report's `actualCost`).
pub struct ProviderCost {
    pub provider: String,
    pub name: String,
    pub requests: String,
    pub api: String,
    pub actual: String,
    pub actual_title: String,
    pub idle: Option<String>,
    pub unallocated: Option<String>,
    pub api_per: String,
    pub actual_per: String,
}

pub struct AccountValue {
    pub provider: String,
    pub name: String,
    pub email: String,
    pub requests: String,
    pub usd: String,
    pub actual: String,
    pub idle: bool,
    pub api_per: String,
    pub actual_per: String,
    pub per_week: String,
    pub plan: String,
    pub plan_title: String,
    pub multiple: String,
    /// For a main window that is not weekly: how its quota use compares with its spend.
    pub window_note: Option<(String, String)>,
}

pub struct Ends {
    pub provider: String,
    pub name: String,
    pub title: String,
    /// Used percent at each window's end, and whether it is low.
    pub bars: Vec<(f64, bool)>,
    pub wasted: String,
}

pub struct UsageView {
    pub kpis: Vec<Kpi>,
    /// The prompt cache card; `None` for a report from before the value report had one.
    pub cache: Option<Box<CacheView>>,
    pub fits: Vec<(String, String)>,
    pub models: Vec<ModelCost>,
    pub totals: Vec<ProviderCost>,
    pub sessions: Vec<Bar>,
    pub since: String,
    pub accounts: Vec<AccountValue>,
    pub ends: Vec<Ends>,
    /// The measured total across the ended windows, for the card's header.
    pub unused: String,
    pub projected: String,
    pub footnote: String,
}

const DASH: &str = "\u{2014}";

/// usageHtml's `perReq(x)`: four places under ten cents, else three; a dash when unknown.
fn per_req(x: Option<f64>) -> String {
    match x.filter(|x| x.is_finite()) {
        None => DASH.into(),
        Some(x) => usd(x, if x.abs() < 0.1 { 4 } else { 3 }),
    }
}

/// `perReq(v)` for a document's value.
fn per_req_v(v: Option<&Value>) -> String {
    per_req((!js::nullish(v)).then(|| n(v)))
}

fn cost_label(amount: Option<f64>, digits: usize) -> String {
    amount.map_or_else(|| "Unknown".into(), |n| usd(n, digits))
}

fn cost_per(v: Option<&Value>) -> String {
    js::finite(v).map_or_else(|| "Unknown".into(), |n| per_req(Some(n)))
}

/// `BASIS[b] ?? b`
fn basis_text(b: &str) -> String {
    match b {
        "quota" => "spread by fitted quota use".into(),
        "api" => "spread by API-equivalent dollars (no quota fit yet)".into(),
        "requests" => "spread by request count (zero API-equivalent dollars)".into(),
        other => other.into(),
    }
}

impl<'a> Ctx<'a> {
    fn ledger_text(&self) -> String {
        let l = get(self.sv(), "usageLedger");
        if !truthy(l) {
            return String::new();
        }
        let pending = n(get(l, "pending"));
        format!(
            "Ledger: {}, {} rows written since the service started{}{}.",
            if get(l, "enabled") == Some(&Value::Bool(false)) { "disabled" } else { "recording" },
            fmt::locale(or(get(l, "rows"), 0.0), 0, 3),
            if pending != 0.0 && !pending.is_nan() { format!(", {} waiting to be written", cat(get(l, "pending"))) } else { String::new() },
            if truthy(get(l, "lastError")) { format!("; problem: {}", cat(get(l, "lastError"))) } else { String::new() }
        )
    }

    /// `usageHtml()`: `None` before the first value report.
    pub fn usage(&self) -> Result<UsageView, String> {
        let Some(v) = self.v.filter(|v| truthy(Some(v))) else {
            return Err(self.ledger_text());
        };
        let v = Some(v);
        let acc = arr(get(v, "accounts"));
        let models = arr(get(v, "models"));
        let sess = arr(get(v, "sessions"));
        let reqs: f64 = acc.iter().map(|a| or(a.get("requests"), 0.0)).sum();
        let failed: f64 = acc.iter().map(|a| or(a.get("failedRequests"), 0.0)).sum();
        let days = or(get(v, "valueWindowDays"), 0.0);
        let ids = self.provider_ids();
        let costs: Vec<(String, PlanCost)> = ids.iter().map(|p| (p.clone(), self.plan_cost(p))).collect();
        let monthly: f64 = costs.iter().map(|(_, c)| c.usd).sum();
        let plan_share = monthly * 12.0 / 365.0 * days;
        let max_s = sess.iter().map(|x| or(x.get("apiEquivalentUsd"), 0.0)).fold(1.0, f64::max);
        let value_days = or(get(get(v, "config"), "valueDays"), 7.0);
        let since = if days >= value_days - 0.01 {
            format!("last {} days", js::number_to_string(value_days))
        } else {
            format!("since {}", self.dt(js::coalesce([get(v, "valueFrom"), get(get(v, "coverage"), "ledgerSince")])))
        };
        // Actual cost: plan cost over the window, spread over the requests each account served.
        let ac = get(v, "actualCost");
        let acs: Vec<(String, &Value)> = js::entries(ac);
        let has_coverage = acs.iter().any(|(_, c)| c.get("unpricedRequests").is_some());
        let api_requests: f64 = acs.iter().map(|(_, c)| or(c.get("requests"), 0.0)).sum();
        let unpriced: f64 = acs.iter().map(|(_, c)| or(c.get("unpricedRequests"), 0.0)).sum();
        let spend = if has_coverage {
            (api_requests == 0.0 || unpriced < api_requests).then(|| acs.iter().map(|(_, c)| or(c.get("apiEquivalentUsd"), 0.0)).sum::<f64>())
        } else {
            Some(acc.iter().map(|a| or(a.get("apiEquivalentUsd"), 0.0)).sum::<f64>())
        };
        let multiple = spend.filter(|_| days >= 1.0 && plan_share > 0.0).map(|s| s / plan_share);
        let actual = acs.iter().any(|(_, c)| !js::nullish(c.get("actualUsd"))).then(|| acs.iter().fold(0.0, |s, (_, c)| s + or(c.get("actualUsd"), 0.0)));
        let idle = acs.iter().fold(0.0, |s, (_, c)| s + or(c.get("idleUsd"), 0.0));
        let costed = acs.iter().fold(0.0, |s, (_, c)| {
            s + if js::nullish(c.get("actualUsd")) { 0.0 } else { or(c.get("requests"), 0.0) - or(c.get("uncostedRequests"), 0.0) }
        });
        let kpis = vec![
            Kpi {
                label: "Requests",
                value: fmt::locale(reqs, 0, 3),
                sub: format!("{}{since}", if failed != 0.0 { format!("{} failed · ", js::number_to_string(failed)) } else { String::new() }),
            },
            Kpi {
                label: "API-equivalent",
                value: cost_label(spend, 0),
                sub: if unpriced > 0.0 {
                    format!("{} of {} requests excluded (no API price)", fmt::locale(unpriced, 0, 3), fmt::locale(api_requests, 0, 3))
                } else {
                    format!("list-price value{}", if reqs != 0.0 { format!(", {}/request", per_req(spend.map(|s| s / reqs))) } else { String::new() })
                },
            },
            Kpi {
                label: "Actual cost",
                value: cost_label(actual, 0),
                sub: match actual {
                    None if truthy(ac) => "needs plan prices".into(),
                    None => "report predates actual cost".into(),
                    Some(a) => format!(
                        "plan cost, {}/request{}",
                        per_req((costed != 0.0).then(|| a / costed)),
                        if idle >= 0.5 { format!(" · {} idle", usd(idle, 0)) } else { String::new() }
                    ),
                },
            },
            Kpi {
                label: "Plans",
                value: if monthly != 0.0 { format!("{}/mo", usd(monthly, 0)) } else { "?".into() },
                sub: costs.iter().filter(|(_, c)| c.count > 0).map(|(p, c)| format!("{} {}", self.pname(p), usd(c.usd, 0))).collect::<Vec<_>>().join(" · "),
            },
            Kpi {
                label: "Value vs plans",
                value: multiple.map_or_else(|| if spend.is_none() { "Unavailable" } else { "pending" }.into(), |m| format!("{}x", num(m, 1))),
                sub: match multiple {
                    None if spend.is_none() => "no priced requests in this window".into(),
                    None if monthly != 0.0 => "needs a full day of ledger data".into(),
                    None => "needs plan prices".into(),
                    Some(_) => format!("{} vs {} of plan cost", usd(spend.unwrap(), 0), usd(plan_share, 0)),
                },
            },
        ];
        let fits = js::entries(get(v, "fits"))
            .into_iter()
            .map(|(p, f)| {
                let f = Some(f);
                let body = if s_eq(get(f, "status"), "ok") {
                    let pooled = get(f, "pooled");
                    let per: Vec<String> = js::entries(get(get(f, "perModel"), "models"))
                        .into_iter()
                        .map(|(m, r)| format!("{m} {}", usd_v(r.get("usdPerAccountWeek"), 0)))
                        .collect();
                    format!(
                        "one account-week of quota used about {} of API-equivalent usage (fit R² {} over {} account-buckets). By model: {}.",
                        usd_v(get(pooled, "usdPerAccountWeek"), 0),
                        num_v(get(pooled, "r2"), 2),
                        cat(get(f, "observations")),
                        per.join(", ")
                    )
                } else {
                    get(f, "note").filter(|v| !v.is_null()).map_or_else(|| "not enough data yet".to_string(), |v| text(Some(v)))
                };
                (self.pname(&p), body)
            })
            .collect();
        let models = models
            .iter()
            .map(|m| ModelCost {
                provider: text(m.get("provider")),
                model: text(m.get("model")),
                requests: fmt::locale(or(m.get("requests"), 0.0), 0, 3),
                api: cost_label(js::finite(m.get("apiEquivalentUsd")), 2),
                actual: cost_label(js::finite(m.get("actualUsd")), 2),
                coverage: (truthy(m.get("uncostedRequests")) && !js::nullish(m.get("actualUsd")))
                    .then(|| format!("{} of {} requests", fmt::locale(n(m.get("requests")) - n(m.get("uncostedRequests")), 0, 3), fmt::locale(n(m.get("requests")), 0, 3))),
                api_per: if has_coverage { cost_per(m.get("usdPerRequest")) } else { per_req(truthy(m.get("requests")).then(|| n(m.get("apiEquivalentUsd")) / n(m.get("requests")))) },
                actual_per: cost_per(m.get("actualUsdPerRequest")),
                share: if js::nullish(m.get("shareOfProviderQuota")) { "Unknown".into() } else { format!("{}%", num(n(m.get("shareOfProviderQuota")) * 100.0, 1)) },
            })
            .collect();
        let totals = acs
            .iter()
            .filter(|(_, c)| truthy(c.get("requests")))
            .map(|(p, c)| ProviderCost {
                provider: p.clone(),
                name: format!("{} total", self.pname(p)),
                requests: fmt::locale(n(c.get("requests")), 0, 3),
                api: cost_label(js::finite(c.get("apiEquivalentUsd")), 2),
                actual: cost_label(js::finite(c.get("actualUsd")), 2),
                actual_title: std::iter::once("Known plan cost of accounts that served requests".into()).chain(arr(c.get("basis")).iter().map(|b| basis_text(&text(Some(b))))).collect::<Vec<_>>().join("; "),
                idle: truthy(c.get("idleUsd")).then(|| format!("+ {} idle", usd_v(c.get("idleUsd"), 2))),
                unallocated: truthy(c.get("unallocatedUsd")).then(|| format!("{} not split by model", usd_v(c.get("unallocatedUsd"), 2))),
                api_per: cost_per(c.get("apiEquivalentUsdPerRequest")),
                actual_per: cost_per(c.get("actualUsdPerRequest")),
            })
            .collect();
        let sessions = sess
            .iter()
            .take(6)
            .map(|x| {
                let sid = text(x.get("sid"));
                let models: Vec<String> = arr(x.get("models")).iter().map(|m| text(Some(m))).collect();
                Bar {
                    provider: text(x.get("provider")),
                    label: format!("{} {}", text(x.get("client")), sid.chars().take(6).collect::<String>()),
                    title: format!("{sid} · {}", models.join(", ")),
                    width: or(x.get("apiEquivalentUsd"), 0.0) / max_s * 100.0,
                    right: cost_label(js::finite(x.get("apiEquivalentUsd")), 0),
                    sub: format!("{} est. plan cost", cost_label(js::finite(x.get("actualUsd")), 2)),
                }
            })
            .collect();
        let mut sorted: Vec<&Value> = acc.iter().collect();
        js::sort_by(&mut sorted, |a, b| or(b.get("apiEquivalentUsd"), 0.0) - or(a.get("apiEquivalentUsd"), 0.0));
        let accounts = sorted
            .iter()
            .map(|a| {
                let live = self.find_account(a.get("id"));
                let pr = match live {
                    Some(l) => self.price_of(l),
                    None => (!js::nullish(a.get("planUsdPerMonth"))).then(|| Price {
                        usd: n(a.get("planUsdPerMonth")),
                        source: get(Some(a), "planPriceSource").filter(|v| !v.is_null()).map_or_else(|| "config".to_string(), |s| text(Some(s))),
                        detail: String::new(),
                    }),
                };
                AccountValue {
                    provider: text(a.get("provider")),
                    name: label(a),
                    email: text(a.get("email")),
                    requests: fmt::locale(or(a.get("requests"), 0.0), 0, 3),
                    usd: cost_label(js::finite(a.get("apiEquivalentUsd")), 2),
                    actual: cost_label(js::finite(a.get("actualUsd")), 2),
                    idle: !js::nullish(a.get("actualUsd")) && !truthy(a.get("requests")),
                    api_per: if has_coverage { cost_per(a.get("apiEquivalentUsdPerRequest")) } else { per_req(truthy(a.get("requests")).then(|| n(a.get("apiEquivalentUsd")) / n(a.get("requests")))) },
                    actual_per: per_req_v(a.get("actualUsdPerRequest")),
                    per_week: if js::nullish(a.get("usdPerAccountWeek")) { "pending".into() } else { usd_v(a.get("usdPerAccountWeek"), 0) },
                    plan_title: pr.as_ref().map_or_else(String::new, |p| source_text(&p.source)),
                    plan: pr.as_ref().map_or_else(|| "unknown".to_string(), |p| usd(p.usd, 0)),
                    multiple: if js::nullish(a.get("valueMultiple")) { "—".into() } else { format!("{}x", num_v(a.get("valueMultiple"), 1)) },
                    window_note: a.get("windowCheck").filter(|c| c.is_object()).map(|c| {
                        let days = n(c.get("durationSeconds")) / 86_400.0;
                        let length = format!("{}-day window", js::number_to_string(js::round(days)));
                        let note = match js::finite(c.get("ratio")) {
                            Some(r) => format!("{length}: {}x the quota its spend predicts", num(r, 2)),
                            None => format!("{length}: size not yet checked"),
                        };
                        let since = if truthy(c.get("since")) { format!(" Counted since {}.", self.day(c.get("since"))) } else { String::new() };
                        (note, format!("Sized as {} weekly allowances, as its plan weight is per week. Quota used against what its spend predicts tests that: near 1x bears it out; far from 1x means the window holds a different amount.{since}", num(days / 7.0, 2)))
                    }),
                }
            })
            .collect();
        let measured: Vec<&Value> = arr(get(get(v, "waste"), "measured")).iter().filter(|w| truthy(w.get("windowsEnded"))).collect();
        // A null amount is unmeasured (the plan's weight at that time is unknown), not zero.
        let known: Vec<f64> = measured.iter().filter_map(|w| w.get("unusedUnits").and_then(Value::as_f64)).collect();
        let unused_total: f64 = known.iter().sum();
        let unmeasured = measured.len() - known.len();
        // Windows that ended with quota left before the plan's weight was recorded.
        let windows_unmeasured: f64 = measured.iter().map(|w| or(w.get("unmeasuredWindows"), 0.0)).sum();
        let ends = measured
            .iter()
            .map(|w| {
                let a = self.find_account(w.get("id"));
                let list = arr(w.get("ends"));
                let unused = n(w.get("unusedUnits"));
                let skipped = or(w.get("unmeasuredWindows"), 0.0);
                // A main window longer than a week (a 30-day plan) says so; weekly ones carry no length.
                let length = |e: &Value| match js::finite(e.get("durationSeconds")) {
                    Some(s) if s % 86_400.0 == 0.0 => format!(" ({}-day)", js::number_to_string(s / 86_400.0)),
                    Some(s) => format!(" ({}-hour)", js::number_to_string(s / 3_600.0)),
                    None => String::new(),
                };
                let mut title = list.iter().map(|e| format!("{}: {}%{}", self.day(e.get("at")), cat(e.get("lastUsedPercent")), length(e))).collect::<Vec<_>>().join(", ");
                if skipped > 0.0 {
                    title += &format!(". {} not measured: ended before the plan's weight was recorded", plural(skipped, "window"));
                }
                Ends {
                    provider: text(w.get("provider")),
                    name: a.map_or_else(|| text(w.get("id")), label),
                    title,
                    bars: list.iter().map(|e| (n(e.get("lastUsedPercent")), n(e.get("lastUsedPercent")) < 90.0)).collect(),
                    // A full window wastes nothing; only a loss is worth a word.
                    wasted: if unused != 0.0 && !unused.is_nan() { format!("{} wasted", num(unused, 2)) } else { String::new() },
                }
            })
            .collect();
        let unused = if measured.is_empty() {
            String::new()
        } else if known.is_empty() {
            "amount not measured".into()
        } else {
            let mut total = if unused_total > 0.0 { format!("{} acct-weeks expired unused", num(unused_total, 2)) } else { "none expired unused".into() };
            if windows_unmeasured > 0.0 {
                total += &format!("; {} not measured", plural(windows_unmeasured, "window"));
            }
            if unmeasured > 0 { format!("{total}; {} not measured", plural(unmeasured as f64, "account")) } else { total }
        };
        let projected: Vec<String> = js::entries(get(get(v, "waste"), "projected"))
            .into_iter()
            .map(|(p, x)| format!("{} {} acct-weeks", self.pname(&p), num_v(x.get("wastedUnits"), 1)))
            .collect();
        let unpriced: Vec<String> = js::entries(get(get(v, "coverage"), "unpricedModels")).into_iter().map(|(k, _)| k).collect();
        let footnote = format!(
            "Measured from {} requests since {}. API cost is a list-price estimate, not money saved. API averages and estimated quota shares use priced requests only. Actual cost is prorated plan spend. Model and session estimates split each account's spend among priced requests by fitted quota use or API cost. Unpriced requests get no allocation and can inflate the other models' estimates. Plans still cost money when idle. Value vs plan compares priced API usage with the full plan cost for the same window and needs a full day of data. \"$ / acct-week\" needs complete price coverage.{} {} Report updated {}.",
            fmt::locale(or(get(get(v, "coverage"), "ledgerRows"), 0.0), 0, 3),
            self.dt(get(get(v, "coverage"), "ledgerSince")),
            if unpriced.is_empty() { String::new() } else { format!(" Unpriced models: {}.", unpriced.join(", ")) },
            self.ledger_text(),
            ago(get(v, "generatedAt"), self.now)
        );
        Ok(UsageView {
            kpis,
            cache: self.cache_view().map(Box::new),
            fits,
            models,
            totals,
            sessions,
            since,
            accounts,
            ends,
            unused,
            projected: format!("Projected to expire unused in the next 14 days: {}.", if projected.is_empty() { "unknown".to_string() } else { projected.join(", ") }),
            footnote,
        })
    }
}

// ---------------------------------------------------------------- Prompt cache

/// One provider's line over the cache table.
pub struct CacheTotal {
    pub provider: String,
    pub text: String,
}

/// A client and model's row in the cache table (the value report's `cache.pairs`).
pub struct CachePair {
    pub provider: String,
    pub client: String,
    pub model: String,
    pub requests: String,
    pub hit: String,
    pub recent_hit: String,
    pub recent_title: String,
    pub cold: String,
    pub uncached: String,
    pub flagged: bool,
}

pub struct CacheView {
    pub totals: Vec<CacheTotal>,
    pub pairs: Vec<CachePair>,
    /// How many pairs were too small to list, as words; empty when none.
    pub hidden: String,
    pub recent: String,
    pub note: String,
}

/// Pairs listed in the cache table, largest uncached input first.
const CACHE_ROWS: usize = 12;

fn share_pct(v: Option<&Value>) -> String {
    if js::nullish(v) { DASH.into() } else { format!("{}%", num(n(v) * 100.0, 1)) }
}

fn pct(part: f64, whole: f64) -> String {
    if whole > 0.0 { format!("{}%", num(part / whole * 100.0, 1)) } else { DASH.into() }
}

/// A window's share of input read from cache, from its token counts (its `hitRate` is
/// rounded, and rounding that again can move the last digit).
fn hit_pct(w: Option<&Value>) -> String {
    let read = n(get(w, "cacheReadTokens"));
    pct(read, read + n(get(w, "uncachedTokens")))
}

fn cold_pct(w: Option<&Value>) -> String {
    pct(n(get(w, "coldRequests")), n(get(w, "requests")))
}

/// `plural`, with the count grouped (`3,081 requests`).
fn count(x: f64, w: &str) -> String {
    format!("{} {w}{}", fmt::locale(x, 0, 0), if x == 1.0 { "" } else { "s" })
}

/// A token total, in millions from a million up (`199.6M`).
fn tokens_total(v: Option<&Value>) -> String {
    let x = n(v);
    if x >= 1e6 { format!("{}M", num(x / 1e6, 1)) } else { fmt::locale(js::round(x), 0, 0) }
}

fn tokens_text(v: Option<&Value>) -> String {
    if js::nullish(v) { DASH.into() } else { fmt::locale(js::round(n(v)), 0, 0) }
}

impl<'a> Ctx<'a> {
    fn cache(&self) -> Option<&'a Value> {
        self.v.and_then(|v| v.get("cache")).filter(|c| c.is_object())
    }

    /// The Usage tab's prompt cache card.
    pub fn cache_view(&self) -> Option<CacheView> {
        let c = Some(self.cache()?);
        let hours = num_v(get(c, "recentHours"), 1);
        let totals = arr(get(c, "providers"))
            .iter()
            .filter(|p| n(get(p.get("window"), "requests")) > 0.0)
            .map(|p| {
                let w = p.get("window");
                let r = p.get("recent");
                let recent = if n(get(r, "requests")) > 0.0 { format!("; last {hours} h {}", hit_pct(r)) } else { String::new() };
                CacheTotal {
                    provider: text(p.get("provider")),
                    text: format!(
                        "{}: {} of input read from cache{recent}. {} uncached tokens per request, {} cold.",
                        self.pname(&text(p.get("provider"))),
                        hit_pct(w),
                        tokens_text(get(w, "uncachedPerRequest")),
                        cold_pct(w),
                    ),
                }
            })
            .collect();
        let all = arr(get(c, "pairs"));
        let listed: Vec<&Value> = all
            .iter()
            .filter(|p| truthy(p.get("flagged")) || n(get(p.get("window"), "requests")) >= 20.0)
            .take(CACHE_ROWS)
            .collect();
        let pairs = listed
            .iter()
            .map(|p| {
                let r = p.get("recent");
                let b = p.get("baseline");
                let recent_requests = n(get(r, "requests"));
                CachePair {
                    provider: text(p.get("provider")),
                    client: text(p.get("client")),
                    model: text(p.get("model")),
                    requests: fmt::locale(n(get(p.get("window"), "requests")), 0, 3),
                    hit: hit_pct(p.get("window")),
                    recent_hit: if recent_requests > 0.0 { hit_pct(r) } else { DASH.into() },
                    recent_title: format!(
                        "Last {hours} h: {} over {}, {} uncached tokens per request. Before: {} over {}, {} per request.",
                        hit_pct(r),
                        count(recent_requests, "request"),
                        tokens_text(get(r, "uncachedPerRequest")),
                        hit_pct(b),
                        count(n(get(b, "requests")), "request"),
                        tokens_text(get(b, "uncachedPerRequest")),
                    ),
                    cold: cold_pct(p.get("window")),
                    uncached: tokens_text(get(p.get("window"), "uncachedPerRequest")),
                    flagged: truthy(p.get("flagged")),
                }
            })
            .collect();
        let t = get(c, "thresholds");
        Some(CacheView {
            totals,
            pairs,
            hidden: match all.len() - listed.len() {
                0 => String::new(),
                1 => "1 smaller client and model pair".into(),
                k => format!("{k} smaller client and model pairs"),
            },
            recent: format!("last {hours} h"),
            note: format!(
                "Hit rate is the share of input tokens read from the provider's prompt cache; the rest was written to it or sent uncached. A cold request had at least {} input tokens and read none. A client and model are flagged when, over the last {hours} hours with at least {} requests and {} of the provider's uncached input, under {} of input was read from cache, over {} of requests were cold, or the hit rate fell {} points below its earlier level while uncached tokens per request grew {}x. On Claude, cache writes count toward quota and cache reads barely do, so a flagged pair is spending quota.",
                tokens_text(get(t, "coldMinTokens")),
                cat(get(t, "minRequests")),
                share_pct(get(t, "minShareOfUncached")),
                share_pct(get(t, "minHitRate")),
                share_pct(get(t, "maxColdShare")),
                num(n(get(t, "regressionHitDrop")) * 100.0, 1),
                num_v(get(t, "regressionUncachedRatio"), 1),
            ),
        })
    }

    /// An attention item for each client and model whose prompt cache regressed.
    fn cache_items(&self) -> Vec<Item> {
        let Some(c) = self.cache() else { return Vec::new() };
        let hours = num_v(c.get("recentHours"), 1);
        arr(c.get("alerts"))
            .iter()
            .map(|a| {
                let p = text(a.get("provider"));
                let r = a.get("recent");
                let b = a.get("baseline");
                let before = if n(get(b, "requests")) > 0.0 {
                    format!(" (before: {}, {} per request)", hit_pct(b), tokens_text(get(b, "uncachedPerRequest")))
                } else {
                    String::new()
                };
                let sessions: Vec<String> = arr(a.get("sessions"))
                    .iter()
                    .map(|s| {
                        format!(
                            "{} ({} cold of {}, {} uncached tokens)",
                            text(s.get("sid")).chars().take(8).collect::<String>(),
                            fmt::locale(n(s.get("coldRequests")), 0, 0),
                            count(n(s.get("requests")), "request"),
                            tokens_total(s.get("uncachedTokens")),
                        )
                    })
                    .collect();
                let regressed = arr(a.get("reasons")).iter().any(|x| x.as_str() == Some("regressed"));
                let reasons: Vec<&str> = arr(a.get("reasons"))
                    .iter()
                    .filter_map(|x| match x.as_str() {
                        Some("lowHitRate") => Some("low hit rate"),
                        Some("coldRequests") => Some("many cold requests"),
                        Some("regressed") => Some("below its earlier level"),
                        _ => None,
                    })
                    .collect();
                Item::new(
                    Tone::Warn,
                    Some(&p),
                    format!(
                        "{}: {} from {}",
                        if regressed { "Prompt cache regressed" } else { "Prompt cache hit rate low" },
                        text(a.get("model")),
                        text(a.get("client"))
                    ),
                    format!(
                        "Last {hours} h: {} of input read from cache, {} uncached tokens per request{before}, over {}.",
                        hit_pct(r),
                        tokens_text(get(r, "uncachedPerRequest")),
                        count(n(get(r, "requests")), "request"),
                    ),
                    vec![Act::Go { text: "Prompt cache".into(), view: View::Usage, anchor: Some("cache") }],
                )
                .why(format!("Flagged for {}. Requests that should share a cached prompt prefix are sending or writing it again, and on Claude each cache write counts toward quota.", reasons.join(", ")))
                .more(if sessions.is_empty() { String::new() } else { format!("Largest sessions: {}.", sessions.join("; ")) })
            })
            .collect()
    }
}

// ---------------------------------------------------------------- Automation

pub struct Setting {
    pub key: String,
    pub value: String,
    pub bad: bool,
    /// A chip after the value (the last redemption's outcome).
    pub chip: Option<String>,
}

pub struct PolicyCard {
    pub provider: String,
    pub title: String,
    pub on: bool,
    pub settings: Vec<Setting>,
}

pub struct PolicyView {
    pub balance: String,
    pub cards: Vec<PolicyCard>,
    pub automation: &'static str,
    pub cadence: String,
}

impl<'a> Ctx<'a> {
    /// `policyHtml()`
    pub fn policy(&self) -> PolicyView {
        let pol = get(self.sv(), "resetPolicy");
        let automation = truthy(get(self.sv(), "resetAutomation"));
        let cards = ["claude", "codex"]
            .into_iter()
            .filter_map(|p| {
                let c = get(pol, p).filter(|c| truthy(Some(c)))?;
                let c = Some(c);
                let t = self.term(p);
                let on = automation && truthy(get(c, "enabled"));
                let reset = get(get(self.sv(), "resets"), p);
                let last = get(reset, "last").filter(|l| truthy(Some(l)));
                let headroom = n(get(c, "headroomPercent"));
                let lvl = if headroom > 0.0 { format!("{}% used or more", js::number_to_string(100.0 - headroom)) } else { "fully used".into() };
                let set = |key: &str, value: String| Setting { key: key.into(), value, bad: false, chip: None };
                let mut settings = Vec::new();
                if !on {
                    let why = if get(self.sv(), "resetAutomation") == Some(&Value::Bool(false)) {
                        "resetAutomation is false in state/pool-state.json".to_string()
                    } else {
                        format!("resetPolicy.{p}.enabled is false")
                    };
                    settings.push(set("Status", format!("Automatic {} banked {t}s: disabled ({why}).", self.pname(p))));
                }
                settings.push(set(
                    "What it does",
                    if t == "refill" { "Clears usage but keeps the account's reset date." } else { "Restarts the account's quota window from now." }.into(),
                ));
                settings.push(set(
                    "Fires when",
                    format!(
                        "Every {} account is {lvl} on {}",
                        self.pname(p),
                        if s_eq(get(c, "trigger"), "weekly") { "the all-models weekly limit" } else { "any limit" }
                    ),
                ));
                settings.push(set(
                    "Before a credit lapses",
                    if truthy(get(c, "redeemBeforeLapse")) {
                        "Redeem early on an account at the threshold when the forecast says the credit would expire unused".into()
                    } else {
                        "Off".into()
                    },
                ));
                if t == "refill" {
                    let r = get(c, "maxRunwayPercent").filter(|v| !v.is_null()).map_or_else(|| "50".to_string(), |v| cat(Some(v)));
                    settings.push(set(
                        "Runway rule",
                        format!("Used only on an account with time to use the refill up before its reset date at the lowest recent demand (never more than {r}% of the week; {r}% while demand is unknown), unless the credit expires before that date anyway"),
                    ));
                }
                let e = get(reset, "error");
                if truthy(e) {
                    settings.push(Setting { key: "Last attempt".into(), value: format!("Failed {}: {}", self.dt(get(e, "at")), cat(get(e, "message"))), bad: true, chip: None });
                }
                settings.push(match last {
                    None => set("Last used", "never".into()),
                    Some(l) => {
                        let who = self.find_account(l.get("accountId")).map_or_else(|| text(l.get("accountId")), label);
                        let trigger = if truthy(l.get("trigger")) { format!(" ({})", cat(l.get("trigger"))) } else { String::new() };
                        Setting {
                            key: "Last used".into(),
                            value: format!("{} on {who}{trigger}", self.dt(l.get("at"))),
                            bad: false,
                            chip: Some(text(l.get("outcome"))),
                        }
                    }
                });
                let problems = arr(get(c, "problems"));
                if !problems.is_empty() {
                    settings.push(Setting {
                        key: "Config problems".into(),
                        value: problems.iter().map(|x| text(Some(x))).collect::<Vec<_>>().join("; "),
                        bad: true,
                        chip: None,
                    });
                }
                Some(PolicyCard { provider: p.into(), title: format!("{} banked {t}s", self.pname(p)), on, settings })
            })
            .collect();
        let bal = get(get(self.sv(), "capacity"), "balance");
        let balance = if truthy(get(bal, "toward")) {
            format!("toward {}, step {} of {}", self.pname(&text(get(bal, "toward"))), cat(get(bal, "steps")), cat(get(bal, "maxSteps")))
        } else {
            "none".into()
        };
        PolicyView {
            balance,
            cards,
            automation: if automation { "on" } else { "off" },
            cadence: format!(
                "Usage every 2 minutes; plans twice a day; value report hourly{}.",
                if truthy(get(self.v, "generatedAt")) { format!(" (last {})", ago(get(self.v, "generatedAt"), self.now)) } else { String::new() }
            ),
        }
    }

    /// The header's freshness line (`renderAll`): text, and whether it is bad.
    pub fn freshness(&self) -> (String, bool) {
        let s = self.sv();
        let checked = get(s, "checkedAt");
        let age = if truthy(checked) { self.now - ts(checked) } else { f64::INFINITY };
        let error = get(s, "error").filter(|e| truthy(Some(e)));
        let bad = error.is_some() || age > 6.0 * 60_000.0;
        (error.map_or_else(|| format!("Checked {}", self.clock(checked)), |e| text(Some(e))), bad)
    }

    /// The overview tab's count: items that are not FYI.
    pub fn attention_count(&self, items: &[Item]) -> usize {
        items.iter().filter(|i| i.tone != Tone::Info).count()
    }
}
