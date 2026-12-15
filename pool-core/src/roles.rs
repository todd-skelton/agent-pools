//! Spend by role (`roles` in `work-advice/v1`): how much of the usage window went to orchestrating
//! sessions and how much to the implementation, review and research their subagents did, from
//! records the pool already keeps. No agent reports a role.
//!
//! A Claude subagent is a session of its own that names its parent (`psid`) on whichever provider
//! serves it, so following `psid` across providers gives each session its ancestors. (The session
//! report's `rootSid` stops at a provider boundary because units compare only within one.)
//!
//! - A session with subagents and no parent is an `orchestrator`. Its own spend, including any
//!   work it did itself rather than hand out, is orchestrator spend.
//! - A session a declaration names as its own `rootSid` takes that declaration's kind; several
//!   kinds of different roles make it `mixed`. A Codex session's subagents share its session id,
//!   so a Codex thread that ran several kinds of work cannot be split further.
//! - Any other subagent takes the kind of the declaration its orchestrator wrote for it: of the
//!   declarations naming one of its ancestors as `rootSid`, the one written (declared or updated)
//!   nearest its first request, from [`MATCH_BEFORE_MS`] before to [`MATCH_AFTER_MS`] after. A
//!   declared model of another family counts [`MODEL_MISMATCH_MS`] further away, since a pooled
//!   agent may be served by another model than it declared. None in range: `unmatched`.
//! - Any other session is `undeclared`.
//!
//! A kind's role comes from words in it ([`role_of_kind`]); `byKind` lists the declared kinds
//! themselves so the grouping can be checked.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{Map, Value, json};

use crate::js;
use crate::work::Declaration;

/// How long before a subagent's first request its declaration may have been written.
pub const MATCH_BEFORE_MS: f64 = 10.0 * 60_000.0;
/// How long after a subagent's first request its declaration may have been written.
pub const MATCH_AFTER_MS: f64 = 30_000.0;
/// The distance a declared model of another family adds to a candidate declaration.
pub const MODEL_MISMATCH_MS: f64 = 60_000.0;
/// Orchestrators listed, costliest first.
const ORCHESTRATORS_LISTED: usize = 10;

pub const ROLES: [&str; 8] = ["orchestrator", "implementation", "review", "research", "other", "mixed", "unmatched", "undeclared"];
const PROVIDERS: [&str; 2] = ["claude", "codex"];

/// The role a declared kind names, by the first rule with a word in it: review, orchestration,
/// research, implementation, else `other`.
pub fn role_of_kind(kind: &str) -> &'static str {
    let k = kind.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| k.contains(w));
    if has(&["review", "audit", "verif", "security"]) {
        "review"
    } else if has(&["coordinat", "orchestrat"]) {
        "orchestrator"
    } else if has(&["bench", "measur", "experiment", "research", "explor", "investigat", "diagnos", "triage", "evidence", "survey", "campaign"]) {
        "research"
    } else if has(&["implement", "fix", "repair", "port", "lane", "backlog", "issue", "prototype", "debug", "maintenance", "migrat", "author", "deploy", "optimi", "refactor", "build"]) {
        "implementation"
    } else {
        "other"
    }
}

/// A model's family name: its first alphabetic part that is not the vendor
/// (`claude-opus-5-5` is `opus`, `gpt-6.2-sol` is `sol`).
fn family(model: &str) -> Option<String> {
    model
        .split('-')
        .map(str::to_ascii_lowercase)
        .find(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphabetic()) && p != "claude" && p != "gpt")
}

struct Session<'a> {
    sid: &'a str,
    psid: Option<&'a str>,
    provider: &'a str,
    client: Option<&'a str>,
    first_at: f64,
    last_at: f64,
    usd: f64,
    /// Quota units per provider; `None` where that provider's are unknown.
    units: Vec<(&'a str, Option<f64>)>,
    families: HashSet<String>,
}

fn session(v: &Value) -> Option<Session<'_>> {
    let sid = v.get("sid").and_then(Value::as_str)?;
    let provider = v.get("provider").and_then(Value::as_str).unwrap_or("");
    let units = match v.get("quotaUnitsByProvider").and_then(Value::as_object) {
        Some(by) => by.iter().map(|(p, u)| (p.as_str(), js::finite(Some(u)))).collect(),
        None => vec![(provider, js::finite(v.get("quotaUnits")))],
    };
    let families = v.get("usdByModel").and_then(Value::as_object).map_or_else(HashSet::new, |m| m.keys().filter_map(|k| family(k)).collect());
    Some(Session {
        sid,
        psid: v.get("psid").and_then(Value::as_str).filter(|p| *p != sid),
        provider,
        client: v.get("client").and_then(Value::as_str),
        first_at: js::date_parse_value(v.get("firstAt")),
        last_at: js::date_parse_value(v.get("lastAt")),
        usd: js::finite(v.get("apiEquivalentUsd")).unwrap_or(0.0),
        units,
        families,
    })
}

#[derive(Default)]
struct Spend {
    sessions: usize,
    usd: f64,
    units: BTreeMap<String, f64>,
    unmeasured: usize,
}

impl Spend {
    fn add(&mut self, s: &Session) {
        self.sessions += 1;
        self.usd += s.usd;
        for (p, u) in &s.units {
            match u {
                Some(u) if PROVIDERS.contains(p) => *self.units.entry((*p).to_string()).or_insert(0.0) += u,
                Some(_) => {}
                None => self.unmeasured += 1,
            }
        }
    }

    fn total(&self) -> f64 {
        self.usd
    }

    fn to_value(&self) -> Value {
        let units: Map<String, Value> = PROVIDERS.iter().map(|p| ((*p).to_string(), number(self.units.get(*p).copied().unwrap_or(0.0)))).collect();
        json!({ "sessions": self.sessions, "apiEquivalentUsd": number(self.usd), "units": units, "unmeasuredSessions": self.unmeasured })
    }
}

fn number(v: f64) -> Value {
    if v.is_finite() { js::number_value((v * 1e6).round() / 1e6) } else { Value::Null }
}

/// What a session is attributed to: a role, and the declaration whose kind gave it, if one did.
struct Attribution<'d> {
    role: &'static str,
    declaration: Option<&'d Declaration>,
}

/// The `roles` section: spend by role over the session report's window, by declared kind, and
/// for the costliest orchestrators. `sessions` is `session-usage/v1`.
pub fn build(sessions: Option<&Value>, declared: &[Declaration]) -> Value {
    let rows: Vec<Session> = js::values(js::get(sessions, "sessions")).into_iter().filter_map(session).collect();
    let by_sid: HashMap<&str, &Session> = rows.iter().map(|s| (s.sid, s)).collect();
    let mut children: HashMap<&str, usize> = HashMap::new();
    for s in &rows {
        if let Some(p) = s.psid {
            if by_sid.contains_key(p) {
                *children.entry(p).or_insert(0) += 1;
            }
        }
    }
    let mut naming: HashMap<&str, Vec<&Declaration>> = HashMap::new();
    for d in declared {
        if let Some(r) = &d.root_sid {
            naming.entry(r.as_str()).or_default().push(d);
        }
    }
    // A session's ancestors, nearest first: every parent it names, including one outside the
    // window, stopping at a cycle.
    let ancestors = |s: &Session<'_>| -> Vec<String> {
        let mut out = Vec::new();
        let mut seen: HashSet<&str> = HashSet::from([s.sid]);
        let mut next = s.psid;
        while let Some(p) = next {
            if !seen.insert(p) {
                break;
            }
            out.push(p.to_string());
            next = by_sid.get(p).and_then(|parent| parent.psid);
        }
        out
    };
    let attribute = |s: &Session<'_>| -> Attribution<'_> {
        if s.psid.is_none() && children.contains_key(s.sid) {
            return Attribution { role: "orchestrator", declaration: None };
        }
        if let Some(own) = naming.get(s.sid) {
            let roles: HashSet<&str> = own.iter().map(|d| role_of_kind(&d.kind)).collect();
            let kinds: HashSet<(&str, &str)> = own.iter().map(|d| (d.project.as_str(), d.kind.as_str())).collect();
            return Attribution {
                role: if roles.len() == 1 { role_of_kind(&own[0].kind) } else { "mixed" },
                // Listed under its kind only when it ran one kind of one project.
                declaration: (kinds.len() == 1).then(|| own[0]),
            };
        }
        if s.psid.is_none() {
            return Attribution { role: "undeclared", declaration: None };
        }
        let mut best: Option<(f64, &Declaration)> = None;
        if s.first_at.is_finite() {
            for a in ancestors(s) {
                for d in naming.get(a.as_str()).into_iter().flatten() {
                    let matches_model = match d.model.as_deref().and_then(family) {
                        Some(f) => s.families.is_empty() || s.families.contains(&f),
                        None => true,
                    };
                    for w in &d.written_at {
                        let dt = s.first_at - w;
                        if dt < -MATCH_AFTER_MS || dt > MATCH_BEFORE_MS {
                            continue;
                        }
                        let score = dt.abs() + if matches_model { 0.0 } else { MODEL_MISMATCH_MS };
                        if best.is_none_or(|(b, _)| score < b) {
                            best = Some((score, d));
                        }
                    }
                }
            }
        }
        match best {
            Some((_, d)) => Attribution { role: role_of_kind(&d.kind), declaration: Some(d) },
            None => Attribution { role: "unmatched", declaration: None },
        }
    };

    let mut by_role: BTreeMap<&str, Spend> = BTreeMap::new();
    let mut by_kind: BTreeMap<(String, String), Spend> = BTreeMap::new();
    let mut trees: HashMap<String, BTreeMap<&str, Spend>> = HashMap::new();
    for s in &rows {
        let a = attribute(s);
        by_role.entry(a.role).or_default().add(s);
        if let Some(d) = a.declaration {
            by_kind.entry((d.project.clone(), d.kind.clone())).or_default().add(s);
        }
        // The orchestrator this session's spend belongs to: its farthest ancestor in the window.
        let top = ancestors(s).into_iter().rev().find(|a| by_sid.contains_key(a.as_str())).unwrap_or_else(|| s.sid.to_string());
        if by_sid.get(top.as_str()).is_some_and(|t| t.psid.is_none() && children.contains_key(t.sid)) {
            trees.entry(top).or_default().entry(a.role).or_default().add(s);
        }
    }

    let role_map = |m: &BTreeMap<&str, Spend>, all: bool| -> Map<String, Value> {
        ROLES.iter().filter(|r| all || m.contains_key(*r)).map(|r| ((*r).to_string(), m.get(r).map_or_else(|| Spend::default().to_value(), Spend::to_value))).collect()
    };
    let mut kinds: Vec<((String, String), Spend)> = by_kind.into_iter().collect();
    kinds.sort_by(|a, b| js::order(b.1.total() - a.1.total()).then_with(|| a.0.cmp(&b.0)));
    let kinds: Vec<Value> = kinds
        .iter()
        .map(|((project, kind), spend)| {
            let mut v = spend.to_value();
            v["project"] = json!(project);
            v["kind"] = json!(kind);
            v["role"] = json!(role_of_kind(kind));
            v
        })
        .collect();
    let mut tops: Vec<(String, f64)> = trees.iter().map(|(sid, m)| (sid.clone(), m.values().map(Spend::total).sum())).collect();
    tops.sort_by(|a, b| js::order(b.1 - a.1).then_with(|| a.0.cmp(&b.0)));
    let orchestrators: Vec<Value> = tops
        .iter()
        .take(ORCHESTRATORS_LISTED)
        .map(|(sid, total)| {
            let s = by_sid[sid.as_str()];
            let m = &trees[sid];
            let subagents: usize = m.values().map(|x| x.sessions).sum::<usize>() - 1;
            json!({
                "sid": sid, "provider": s.provider, "client": s.client,
                "firstAt": iso_or_null(s.first_at), "lastAt": iso_or_null(s.last_at),
                "subagents": subagents, "apiEquivalentUsd": number(*total),
                "byRole": role_map(m, false),
            })
        })
        .collect();
    json!({
        "from": js::get(sessions, "from").cloned().unwrap_or(Value::Null),
        "until": js::get(sessions, "generatedAt").cloned().unwrap_or(Value::Null),
        "byRole": role_map(&by_role, true),
        "byKind": kinds,
        "orchestrators": orchestrators,
    })
}

fn iso_or_null(t: f64) -> Value {
    if t.is_finite() { json!(js::iso(t)) } else { Value::Null }
}
