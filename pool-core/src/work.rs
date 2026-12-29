//! Declared work and capacity advice (`work-advice/v1`): what each provider's forecast
//! recommends now, how far current use is from it, and what declared bodies of work cost.
//!
//! Informational only. A declaration is a record a dispatcher keeps here so its work's usage
//! can be measured. It is never refused for capacity, and nothing here admits, blocks or
//! reserves work: every dispatcher reads the advice and decides for itself.
//!
//! A body of work is a root session and everything under it. A Codex session's subagents use
//! its session id, and a Claude subagent's session names its parent, so `rootSid` in
//! `session-usage/v1` already covers any fan-out; a body of work that runs ten streams simply
//! measures as a costlier kind. Units are the forecast's: one baseline weekly allowance within
//! a provider (a 20x account holds 20).
//!
//! The advice follows the forecast's recommended schedule. An `uncapped` segment is `burn`:
//! a Codex reset restarts its window's clock, so using the quota as fast as possible before a
//! redemption is the modeled best, and there is no rate to divide by. A segment with a rate is
//! `pace`, and a zero segment is `idle` until it ends. Without a schedule (no modeled credits)
//! the target is the forecast's `pace.fullUse` when fresh, else the natural renewal rate.

use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, Value, json};

use crate::js;

pub const ADVICE_FORMAT: &str = "work-advice/v1";
const HOUR: f64 = 3_600_000.0;
/// A declaration with no end, update or usage for this long is no longer counted as running.
pub const ACTIVE_FOR_MS: f64 = 2.0 * HOUR;
/// Usage under a root session several declarations name may be any of theirs, so it keeps one of
/// them running only this long after it was last written.
pub const SHARED_ACTIVE_FOR_MS: f64 = 24.0 * HOUR;
/// The shortest declared run used as a cost sample.
const MIN_SAMPLE_HOURS: f64 = 0.05;
/// How far a root may start before a declaration for routing-attempt calibration, which uses
/// session hours rather than declared hours.
pub const ROOT_SLACK_MS: f64 = 15.0 * 60_000.0;
/// A forecast `pace` older than this is not used as a target.
const PACE_FRESH_MS: f64 = 15.0 * 60_000.0;
const PROVIDERS: [&str; 2] = ["claude", "codex"];

/// One declared body of work, as its events leave it.
#[derive(Clone, Debug, PartialEq)]
pub struct Declaration {
    pub id: String,
    pub project: String,
    pub kind: String,
    pub provider: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub root_sid: Option<String>,
    /// The kind of task, as the dispatcher numbers them; kept with the work's measured cost.
    pub row: Option<String>,
    /// A short name for the work in routing attempts; the id when absent.
    pub label: Option<String>,
    pub started_at: f64,
    pub updated_at: f64,
    pub ended_at: Option<f64>,
    /// When each event other than its end was written, in log order: an orchestrator declares
    /// (or updates) work just before it starts the subagent that does it.
    pub written_at: Vec<f64>,
}

fn text<'a>(v: &'a Value, k: &str, max: usize) -> Result<&'a str, String> {
    match v.as_str() {
        Some(s) if !s.is_empty() && s.chars().count() <= max && !s.chars().any(char::is_control) => Ok(s),
        _ => Err(format!("{k} must be a non-empty string of at most {max} characters")),
    }
}

fn identifier<'a>(v: &'a Value, k: &str) -> Result<&'a str, String> {
    let s = text(v, k, 128)?;
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "._:-@/".contains(c)) {
        Ok(s)
    } else {
        Err(format!("{k} may hold only ASCII letters, digits and ._:-@/"))
    }
}

/// Checks one declaration write and returns the event to append: `at`, then the fields given.
/// `id` is required; `project`, `kind` and `provider` are also required the first time an id is
/// written ([`preview`] checks that). An unknown field is refused so a typo is not lost.
pub fn event(input: &Value, now: f64) -> Result<Value, String> {
    let Value::Object(o) = input else { return Err("a JSON object is required".into()) };
    let mut out = Map::new();
    out.insert("at".into(), json!(js::iso(now)));
    for (k, v) in o {
        let value = match k.as_str() {
            "id" | "rootSid" => identifier(v, k)?,
            "project" | "kind" | "model" | "effort" | "label" => text(v, k, 100)?,
            "row" => text(v, k, 16)?,
            "provider" => {
                let p = text(v, k, 16)?;
                if !PROVIDERS.contains(&p) {
                    return Err(format!("provider must be one of {}", PROVIDERS.join(", ")));
                }
                p
            }
            "ended" => {
                if v != &Value::Bool(true) {
                    return Err("ended may only be true".into());
                }
                out.insert(k.clone(), Value::Bool(true));
                continue;
            }
            _ => return Err(format!("unknown field {k}")),
        };
        out.insert(k.clone(), json!(value));
    }
    if !out.contains_key("id") {
        return Err("id is required".into());
    }
    Ok(Value::Object(out))
}

fn apply(list: &mut Vec<Declaration>, index: &mut HashMap<String, usize>, e: &Value) -> Result<usize, String> {
    let at = js::date_parse_value(e.get("at"));
    if !at.is_finite() {
        return Err("event has no time".into());
    }
    let s = |k: &str| e.get(k).and_then(Value::as_str).map(str::to_string);
    let id = s("id").ok_or("id is required")?;
    let i = match index.get(&id) {
        Some(&i) => i,
        None => {
            let (Some(project), Some(kind), Some(provider)) = (s("project"), s("kind"), s("provider")) else {
                return Err(format!("{id} is not declared: project, kind and provider are required"));
            };
            list.push(Declaration {
                id: id.clone(),
                project,
                kind,
                provider,
                model: None,
                effort: None,
                root_sid: None,
                row: None,
                label: None,
                started_at: at,
                updated_at: at,
                ended_at: None,
                written_at: Vec::new(),
            });
            index.insert(id, list.len() - 1);
            list.len() - 1
        }
    };
    let d = &mut list[i];
    if let Some(v) = s("project") { d.project = v; }
    if let Some(v) = s("kind") { d.kind = v; }
    if let Some(v) = s("provider") { d.provider = v; }
    if let Some(v) = s("model") { d.model = Some(v); }
    if let Some(v) = s("effort") { d.effort = Some(v); }
    if let Some(v) = s("rootSid") { d.root_sid = Some(v); }
    if let Some(v) = s("row") { d.row = Some(v); }
    if let Some(v) = s("label") { d.label = Some(v); }
    if e.get("ended") == Some(&Value::Bool(true)) {
        if d.ended_at.is_none() {
            d.ended_at = Some(at);
        }
    } else {
        d.written_at.push(at);
    }
    d.updated_at = d.updated_at.max(at);
    Ok(i)
}

/// The declarations an event log holds, in the order first declared. An event for an id not
/// yet declared without `project`, `kind` and `provider`, or without a time, is skipped.
pub fn declarations<'a>(events: impl IntoIterator<Item = &'a Value>) -> Vec<Declaration> {
    let (mut list, mut index) = (Vec::new(), HashMap::new());
    for e in events {
        let _ = apply(&mut list, &mut index, e);
    }
    list
}

/// The declaration `event` would leave after the log's events, or why it would be skipped. A
/// writer appends the event only when this succeeds.
pub fn preview(events: &[Value], event: &Value) -> Result<Declaration, String> {
    let (mut list, mut index) = (Vec::new(), HashMap::new());
    for e in events {
        let _ = apply(&mut list, &mut index, e);
    }
    let i = apply(&mut list, &mut index, event)?;
    Ok(list.swap_remove(i))
}

fn opt_text(v: &Option<String>) -> Value {
    v.as_ref().map_or(Value::Null, |s| json!(s))
}

fn number(v: f64) -> Value {
    if v.is_finite() { js::number_value((v * 1e6).round() / 1e6) } else { Value::Null }
}

/// A declaration as `/api/work` shows it.
pub fn view(d: &Declaration) -> Value {
    json!({
        "id": d.id, "project": d.project, "kind": d.kind, "provider": d.provider,
        "model": opt_text(&d.model), "effort": opt_text(&d.effort), "rootSid": opt_text(&d.root_sid),
        "row": opt_text(&d.row), "label": opt_text(&d.label),
        "startedAt": js::iso(d.started_at), "updatedAt": js::iso(d.updated_at),
        "endedAt": d.ended_at.map_or(Value::Null, |t| json!(js::iso(t))),
    })
}

/// Usage under one root session: quota units (unknown when any session's are), and the span.
#[derive(Clone, Copy)]
struct Root {
    units: Option<f64>,
    first_at: f64,
    last_at: f64,
    complete_span: bool,
}

fn roots(sessions: Option<&Value>, provider: &str) -> HashMap<String, Root> {
    let mut out: HashMap<String, Root> = HashMap::new();
    for s in js::values(js::get(sessions, "sessions")) {
        // A session handed between providers has each one's units in quotaUnitsByProvider.
        let units = match s.get("quotaUnitsByProvider").and_then(Value::as_object) {
            Some(by) => match by.get(provider) {
                Some(u) => js::finite(Some(u)),
                None => continue,
            },
            None if s.get("provider").and_then(Value::as_str) == Some(provider) => js::finite(s.get("quotaUnits")),
            None => continue,
        };
        let Some(root) = s.get("rootSid").or(s.get("sid")).and_then(Value::as_str) else { continue };
        let (first, last) = (js::date_parse_value(s.get("firstAt")), js::date_parse_value(s.get("lastAt")));
        let r = out.entry(root.to_string()).or_insert(Root {
            units: Some(0.0), first_at: f64::INFINITY, last_at: f64::NEG_INFINITY, complete_span: true,
        });
        r.units = r.units.zip(units).map(|(a, b)| a + b);
        r.complete_span &= first.is_finite() && last.is_finite() && first <= last;
        if first.is_finite() { r.first_at = r.first_at.min(first); }
        if last.is_finite() { r.last_at = r.last_at.max(last); }
    }
    out
}

type Key = (String, String, String, String);

fn key(d: &Declaration) -> Key {
    (d.project.clone(), d.kind.clone(), d.model.clone().unwrap_or_default(), d.effort.clone().unwrap_or_default())
}

struct Cost {
    rates: Vec<f64>,
    units: f64,
    hours: f64,
}

/// The advice for one provider: mode, target and the time it holds until.
struct Advice {
    mode: &'static str,
    source: Option<&'static str>,
    reason: Option<&'static str>,
    target: Option<f64>,
    ceiling: Option<f64>,
    observed: Option<f64>,
    from: Option<f64>,
    until: Option<f64>,
    next: Value,
    state: Value,
    /// The provider's next announced reset: quota left then is lost.
    known_reset: Option<f64>,
    /// The usage promotion that runs now: `{ until, factor }`.
    promotion: Value,
}

impl Advice {
    fn unknown(reason: &'static str) -> Advice {
        Advice { mode: "unknown", source: None, reason: Some(reason), target: None, ceiling: None, observed: None, from: None, until: None, next: Value::Null, state: Value::Null, known_reset: None, promotion: Value::Null }
    }
}

fn segment_mode(s: &Value) -> (&'static str, f64) {
    let rate = js::finite(s.get("unitsPerHour")).unwrap_or(0.0);
    if s.get("uncapped") == Some(&Value::Bool(true)) {
        ("burn", rate)
    } else if rate > 0.0 {
        ("pace", rate)
    } else {
        ("idle", 0.0)
    }
}

fn advise(forecast: Option<&Value>, provider: &str, now: f64) -> Advice {
    let Some(doc) = forecast else { return Advice::unknown("NO_FORECAST") };
    let stale_after = js::date_parse_value(doc.get("staleAfter"));
    if !stale_after.is_finite() || now > stale_after {
        return Advice::unknown("FORECAST_STALE");
    }
    let Some(f) = doc.get("providers").and_then(|p| p.get(provider)).filter(|f| f.is_object()) else {
        return Advice::unknown("NO_PROVIDER_FORECAST");
    };
    if f.get("stale") == Some(&Value::Bool(true)) || f.get("state").and_then(Value::as_str) == Some("unknown") {
        return Advice::unknown("PROVIDER_FORECAST_UNKNOWN");
    }
    let Some(observed) = js::finite(js::get(f.get("demand"), "unitsPerHour")).filter(|d| *d >= 0.0) else {
        return Advice::unknown("DEMAND_UNKNOWN");
    };
    let mut a = Advice { observed: Some(observed), state: f.get("state").cloned().unwrap_or(Value::Null), ..Advice::unknown("NO_TARGET") };
    a.reason = None;
    a.known_reset = crate::forecast::known::next(forecast, provider, now);
    a.promotion = crate::forecast::promo::current(f, now).map_or(Value::Null, |p| json!({ "until": p["until"], "factor": p["factor"] }));
    let segments = js::values(js::get(js::get(f.get("guidance"), "recommended"), "segments"));
    let current = segments.iter().position(|s| {
        js::date_parse_value(s.get("from")) <= now && now < js::date_parse_value(s.get("until"))
    });
    if let Some(i) = current {
        let s = segments[i];
        let (mode, rate) = segment_mode(s);
        a.mode = mode;
        a.source = Some("guidance");
        a.from = Some(js::date_parse_value(s.get("from")));
        a.until = Some(js::date_parse_value(s.get("until")));
        if mode == "burn" { a.ceiling = Some(rate) } else { a.target = Some(rate) }
        if let Some(n) = segments.get(i + 1) {
            let (mode, rate) = segment_mode(n);
            a.next = json!({ "mode": mode, "from": n.get("from").cloned().unwrap_or(Value::Null),
                "until": n.get("until").cloned().unwrap_or(Value::Null),
                "targetUnitsPerHour": if mode == "burn" { Value::Null } else { number(rate) } });
        }
        return a;
    }
    let pace = f.get("pace");
    let computed = js::date_parse_value(js::get(pace, "computedAt"));
    // The steady pace that gets the most out of quota which loses worth when a promotion ends is
    // far above what the provider can keep up; without guidance, what renews now is the target.
    let promoted = !a.promotion.is_null();
    if !promoted && computed.is_finite() && computed <= now && now - computed <= PACE_FRESH_MS {
        let then = js::get(pace, "then");
        let rate = if then.is_some_and(|t| js::date_parse_value(t.get("from")) <= now) {
            js::finite(js::get(then, "unitsPerHour"))
        } else {
            js::finite(js::get(js::get(pace, "fullUse"), "unitsPerHour"))
        };
        if let Some(r) = rate.filter(|r| *r >= 0.0) {
            a.mode = "pace";
            a.source = Some("pace");
            a.target = Some(r);
            return a;
        }
    }
    if let Some(r) = js::finite(js::get(f.get("supply"), "naturalUnitsPerHour")).filter(|r| *r >= 0.0) {
        a.mode = "pace";
        a.source = Some("natural");
        a.target = Some(r);
        return a;
    }
    a.mode = "unknown";
    a.reason = Some("NO_TARGET");
    a
}

/// `work-advice/v1`: per provider, the advice, the running declared work, the measured cost of
/// each kind of declared work, and how the usage window divides between declared projects and
/// everything else. `forecast` is `capacity-forecast/v1`, `sessions` `session-usage/v1`.
pub fn build_advice(forecast: Option<&Value>, sessions: Option<&Value>, declared: &[Declaration], now: f64) -> Value {
    build_advice_with(forecast, sessions, None, declared, now)
}

/// [`build_advice`] with the model registry (`state/model-registry.json`). Quota is spent by the
/// provider that serves a request, whichever client sent it, so running work is charged to the
/// provider the registry gives its declared `model`; the declared `provider` is used only when
/// the model is not given or not in the registry. Measured usage never depends on either: it is
/// read from the pool's own session records under whichever provider served it.
pub fn build_advice_with(forecast: Option<&Value>, sessions: Option<&Value>, registry: Option<&Value>, declared: &[Declaration], now: f64) -> Value {
    let charged_to = |d: &Declaration| -> String {
        d.model
            .as_deref()
            .and_then(|m| js::get(js::get(js::get(registry, "models"), m), "provider"))
            .and_then(Value::as_str)
            .filter(|p| PROVIDERS.contains(p))
            .unwrap_or(&d.provider)
            .to_string()
    };
    let usage_at = js::date_parse_value(js::get(sessions, "generatedAt"));
    let usage_from = js::date_parse_value(js::get(sessions, "from"));
    let iso_or_null = |t: f64| if t.is_finite() { json!(js::iso(t)) } else { Value::Null };
    let mut providers = Map::new();
    for provider in PROVIDERS {
        let other = PROVIDERS.iter().find(|p| **p != provider).copied().unwrap_or(provider);
        let other_roots = roots(sessions, other);
        let roots = roots(sessions, provider);
        let mine: Vec<&Declaration> = declared.iter().filter(|d| charged_to(d) == provider).collect();
        // A lane may be started from either provider's client and run on either, so its root
        // session can be under the other provider than the one it declares. Usage is measured
        // where its root's sessions are: a cost sample belongs to the provider holding the root
        // (quota units compare only within one provider), and running work is seen once its root
        // has sessions under either.
        let root_of = |d: &Declaration| d.root_sid.as_ref().and_then(|r| roots.get(r)).copied();
        // How many declarations, of either provider, name each root: a root several share (a
        // thread reused for one task after another) holds all of their usage, which no one of
        // them can be charged.
        let mut sharing: HashMap<&str, usize> = HashMap::new();
        for d in declared {
            if let Some(r) = &d.root_sid { *sharing.entry(r.as_str()).or_insert(0) += 1; }
        }

        // Cost samples: ended work whose whole run is inside the usage window, under a root of
        // this provider's that no other declaration names.
        let mut costs: BTreeMap<Key, Cost> = BTreeMap::new();
        let (mut shared_excluded, mut outside_excluded) = (0, 0);
        for d in declared {
            let (Some(end), Some(root)) = (d.ended_at, root_of(d)) else { continue };
            let Some(units) = root.units else { continue };
            if d.root_sid.as_deref().and_then(|r| sharing.get(r)).is_some_and(|n| *n > 1) {
                shared_excluded += 1;
                continue;
            }
            let hours = (end - d.started_at) / HOUR;
            // Comparisons with an unknown (NaN) time are false, so unknown inputs give no sample.
            let whole_run_seen = usage_at >= end && d.started_at >= usage_from && hours >= MIN_SAMPLE_HOURS;
            if !whole_run_seen {
                continue;
            }
            // Each session row contains aggregate usage; its units cannot be sliced at the
            // declaration boundary or safely attributed when either timestamp is unknown.
            if !root.complete_span || root.first_at < d.started_at || root.last_at > end {
                outside_excluded += 1;
                continue;
            }
            let c = costs.entry(key(d)).or_insert(Cost { rates: Vec::new(), units: 0.0, hours: 0.0 });
            c.rates.push(units / hours);
            c.units += units;
            c.hours += hours;
        }
        let median_of = |k: &Key| costs.get(k).and_then(|c| crate::value::median(&c.rates));
        // Conservative stand-ins for work with no measured cost of its own: the costliest
        // measured kind with the same model and effort, else the costliest measured kind here.
        let (mut model_effort_max, mut provider_max): (HashMap<(String, String), f64>, Option<f64>) = (HashMap::new(), None);
        for (k, c) in &costs {
            let Some(m) = crate::value::median(&c.rates).filter(|m| m.is_finite()) else { continue };
            let e = model_effort_max.entry((k.2.clone(), k.3.clone())).or_insert(m);
            *e = e.max(m);
            provider_max = Some(provider_max.map_or(m, |p: f64| p.max(m)));
        }
        let estimate_of = |d: &Declaration| -> Option<(f64, &'static str)> {
            if let Some(m) = median_of(&key(d)) {
                return Some((m, "measured"));
            }
            let me = (d.model.clone().unwrap_or_default(), d.effort.clone().unwrap_or_default());
            if !me.0.is_empty() && !me.1.is_empty() {
                if let Some(m) = model_effort_max.get(&me) {
                    return Some((*m, "model-effort-max"));
                }
            }
            provider_max.map(|m| (m, "provider-max"))
        };

        // Running work, and what the usage report has not seen of it yet.
        let (mut running, mut pending, mut pending_unknown) = (Vec::new(), 0.0, 0);
        let (mut pending_estimated, mut pending_unestimated) = (0.0, 0);
        for d in &mine {
            let here = root_of(d);
            let there = d.root_sid.as_ref().and_then(|r| other_roots.get(r)).copied();
            let (root, root_provider) = match (here, there) {
                (Some(r), _) => (Some(r), Some(provider)),
                (None, Some(r)) => (Some(r), Some(other)),
                (None, None) => (None, None),
            };
            let written = d.started_at.max(d.updated_at);
            let shared = d.root_sid.as_deref().and_then(|r| sharing.get(r)).is_some_and(|n| *n > 1);
            let used = root.map_or(f64::NEG_INFINITY, |r| r.last_at);
            let last = written.max(used);
            if d.ended_at.is_some() || now - last > ACTIVE_FOR_MS || (shared && now - written > SHARED_ACTIVE_FOR_MS) {
                continue;
            }
            let seen = root.is_some() && usage_at >= d.started_at;
            let unseen = !seen;
            let expected = median_of(&key(d));
            let estimate = estimate_of(d);
            if unseen {
                match expected {
                    Some(r) => pending += r,
                    None => {
                        pending_unknown += 1;
                        match estimate {
                            Some((r, _)) => pending_estimated += r,
                            None => pending_unestimated += 1,
                        }
                    }
                }
            }
            let mut v = view(d);
            v["usageSeen"] = json!(!unseen);
            // In the units of the provider whose sessions hold the root.
            v["unitsSoFar"] = root.and_then(|r| r.units).map_or(Value::Null, number);
            v["rootProvider"] = root_provider.map_or(Value::Null, |p| json!(p));
            v["expectedUnitsPerHour"] = expected.map_or(Value::Null, number);
            v["estimatedUnitsPerHour"] = estimate.map_or(Value::Null, |(r, _)| number(r));
            v["estimateBasis"] = estimate.map_or(Value::Null, |(_, b)| json!(b));
            running.push(v);
        }

        let a = advise(forecast, provider, now);
        let spare = match (a.mode, a.target, a.observed) {
            ("pace" | "idle", Some(t), Some(o)) => Some(t - o - pending),
            _ => None,
        };
        let conservative = spare.filter(|_| pending_unestimated == 0).map(|s| s - pending_estimated);
        let fits_in = |s: Option<f64>, median: f64| match (a.mode, s) {
            ("burn", _) => Value::Null,
            (_, Some(s)) if median > 0.0 => json!((s.max(0.0) / median).floor() as i64),
            _ => Value::Null,
        };
        let cost_rows: Vec<Value> = costs.iter().map(|((project, kind, model, effort), c)| {
            let median = crate::value::median(&c.rates).unwrap_or(f64::NAN);
            let blank = |s: &String| if s.is_empty() { Value::Null } else { json!(s) };
            json!({ "project": project, "kind": kind, "model": blank(model), "effort": blank(effort),
                "samples": c.rates.len(), "unitsPerHour": number(median),
                "meanUnitsPerHour": number(c.units / c.hours), "totalUnits": number(c.units),
                "totalHours": number(c.hours), "fitsInSpare": fits_in(spare, median),
                "fitsInConservativeSpare": fits_in(conservative, median) })
        }).collect();

        // Attribution over the usage window: declared projects and everything else.
        let mut by_root: HashMap<&str, &str> = HashMap::new();
        for d in declared {
            if let Some(r) = &d.root_sid { by_root.insert(r.as_str(), d.project.as_str()); }
        }
        let (mut by_project, mut undeclared, mut unmeasured): (BTreeMap<&str, f64>, f64, usize) = (BTreeMap::new(), 0.0, 0);
        for (root, r) in &roots {
            let Some(units) = r.units else { unmeasured += 1; continue };
            match by_root.get(root.as_str()) {
                Some(p) => *by_project.entry(p).or_insert(0.0) += units,
                None => undeclared += units,
            }
        }
        let by_project: Map<String, Value> = by_project.into_iter().map(|(p, u)| (p.to_string(), number(u))).collect();

        providers.insert(provider.into(), json!({
            "advice": {
                "mode": a.mode, "source": a.source, "reason": a.reason, "forecastState": a.state,
                "from": a.from.map_or(Value::Null, iso_or_null), "until": a.until.map_or(Value::Null, iso_or_null),
                "targetUnitsPerHour": a.target.map_or(Value::Null, number),
                "ceilingUnitsPerHour": a.ceiling.map_or(Value::Null, number),
                "observedUnitsPerHour": a.observed.map_or(Value::Null, number),
                "pendingUnitsPerHour": number(pending), "pendingUnknown": pending_unknown,
                "spareUnitsPerHour": spare.map_or(Value::Null, number),
                "pendingEstimatedUnitsPerHour": number(pending_estimated), "pendingUnestimated": pending_unestimated,
                "conservativeSpareUnitsPerHour": conservative.map_or(Value::Null, number),
                "next": a.next, "knownResetAt": a.known_reset.map_or(Value::Null, iso_or_null),
                "promotion": a.promotion,
            },
            "running": running,
            "costs": cost_rows,
            "sharedRootSamplesExcluded": shared_excluded,
            "rootOutsideRunSamplesExcluded": outside_excluded,
            "attribution": { "from": iso_or_null(usage_from), "until": iso_or_null(usage_at),
                "byProject": by_project, "undeclaredUnits": number(undeclared), "unmeasuredRoots": unmeasured },
        }));
    }
    json!({
        "format": ADVICE_FORMAT,
        "generatedAt": js::iso(now),
        "advisoryOnly": true,
        "inputs": {
            "forecastAt": forecast.and_then(|f| f.get("generatedAt")).cloned().unwrap_or(Value::Null),
            "forecastStaleAfter": forecast.and_then(|f| f.get("staleAfter")).cloned().unwrap_or(Value::Null),
            "sessionUsageAt": iso_or_null(usage_at),
        },
        "providers": providers,
        "roles": crate::roles::build(sessions, declared),
        "notes": [
            "Advisory only: Agent Pools never refuses, delays or reserves work. Each dispatcher decides.",
            "mode burn: the forecast recommends using quota as fast as useful work allows until `until` (a Codex reset restarts its window, so draining before a redemption is the modeled best); ceilingUnitsPerHour is the model's ceiling, not a target.",
            "mode pace: spareUnitsPerHour = targetUnitsPerHour - observedUnitsPerHour (all traffic, every project) - pendingUnitsPerHour (running declared work the usage report has not seen yet, at its kind's measured cost). It can be negative.",
            "conservativeSpareUnitsPerHour = spareUnitsPerHour - pendingEstimatedUnitsPerHour: the unseen running work with no measured cost of its own (pendingUnknown) counted at the costliest measured kind with its model and effort, else the costliest measured kind on the provider (each running entry's estimateBasis). Null when spare is, or when nothing is measured to estimate from (pendingUnestimated).",
            "mode idle: the schedule expects no quota until `until`. unknown: see reason; missing or stale data is not spare capacity.",
            "costs: per declared project, kind, model and effort, from ended work: root-session quota units over declared hours, including every subagent under that root. A root several declarations name gives no sample (sharedRootSamplesExcluded), nor does one with any session missing valid timestamps or active outside the declared run (rootOutsideRunSamplesExcluded). fitsInSpare and fitsInConservativeSpare are those spares divided by the median, for convenience.",
            "A lane may run under either provider's client whatever it declares: its usage is measured where its rootSid's sessions are (running[].rootProvider, in whose units unitsSoFar is), and a cost sample is listed under that provider.",
            "Units are baseline weekly allowances within a provider, the forecast's units.",
            "roles: the usage window's spend by role, from the pool's own records; agents report nothing. A session with subagents (sessions naming it as psid, on either provider) and no parent is an orchestrator, and all of its own spend counts as orchestrator spend, including work it did itself. A subagent takes the kind of the declaration under one of its ancestors written nearest its first request (10 minutes before to 30 seconds after; a declared model of another family counts a minute further), else it is unmatched. A session a declaration names as its rootSid takes that kind, or is mixed when its kinds have different roles (a Codex thread's subagents share its session, so it cannot be split). Other sessions are undeclared. A kind's role comes from words in it; byKind lists the kinds. apiEquivalentUsd compares across providers; units are each provider's own."
        ],
    })
}
