//! Routing attempts: each body of work joined to the pool's own record of its root session, with
//! that root's totals: quota units, list-price dollars and hours.
//!
//! Work declared through `POST /api/work` ([`pool_core::work`]) with a `rootSid` is an attempt
//! of any project; its `row` and `label` say what kind it was. Without a declaration
//! source outside the install, nothing here depends on how a project dispatches.
//!
//! usage-value.mjs's `buildRoutingAttempts(sessionUsage, orchestratorRoot)` is kept while an
//! install names an `orchestratorRoot`: each dispatch that orchestrator logged
//! (`dispatch-log.jsonl`, outside the install) joined to the session its transcript started. A
//! root session it covers is not counted again from a declaration. Reads only;
//! `state/routing-attempts.json` is written by [`super::report`].

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Component, Path, PathBuf};

use pool_core::js;
use pool_core::work::Declaration;
use serde_json::{Map, Value, json};

const HOUR: f64 = 3_600_000.0;

/// The report, or why a dispatch-log file could not be read (anything but a missing one, which
/// reads as empty, as `jsonLines` and `transcriptSession` treat it). With no declarations it is
/// `buildRoutingAttempts`'s.
pub fn build(session_usage: &Value, orchestrator_root: Option<&str>, declared: &[Declaration]) -> Result<Value, String> {
    let generated = session_usage.get("generatedAt").cloned();
    let root = orchestrator_root.filter(|r| !r.is_empty());
    let mut report = Map::new();
    report.insert("format".into(), json!("routing-attempts/v1"));
    if let Some(g) = generated.clone() {
        report.insert("generatedAt".into(), g);
    }
    report.insert("orchestratorRoot".into(), root.map_or(Value::Null, |r| json!(r)));
    report.insert("attempts".into(), json!([]));
    if root.is_none() {
        report.insert("note".into(), json!("state/install.json has no orchestratorRoot; dispatch join is disabled."));
    }
    let list = js::values(session_usage.get("sessions"));
    // new Map(sessions.map(s => [s.sid, s])): a later session with the same id wins.
    let mut sessions: HashMap<String, &Value> = HashMap::new();
    for s in &list {
        if let Some(Value::String(sid)) = s.get("sid") {
            sessions.insert(sid.clone(), s);
        }
    }
    let key = |s: &Value| format!("{}|{}", js::to_string(s.get("provider")), js::to_string(s.get("rootSid")));
    // Per provider and root session: the earliest start, the latest end, and the sums (quota
    // units unknown when any session's are).
    let mut roots: HashMap<String, (f64, f64, Option<f64>, f64)> = HashMap::new();
    for s in &list {
        let g = roots.entry(key(s)).or_insert((f64::INFINITY, f64::NEG_INFINITY, Some(0.0), 0.0));
        g.0 = js_min(g.0, js::date_parse_value(s.get("firstAt")));
        g.1 = js_max(g.1, js::date_parse_value(s.get("lastAt")));
        g.3 += js::to_number(s.get("apiEquivalentUsd"));
        g.2 = match (g.2, s.get("quotaUnits")) {
            (None, _) | (_, Some(Value::Null)) => None,
            (Some(sum), q) => Some(sum + js::to_number(q)),
        };
    }
    let from = js::date_parse_value(session_usage.get("from"));
    let until = js::date_parse_value(generated.as_ref());
    let mut attempts = Vec::new();
    if let Some(root) = root {
        dispatched(&mut attempts, root, &sessions, &roots, key, from, until)?;
    }
    // What ran under each root, whichever provider served it: dollars by model, and efforts.
    let mut ran: HashMap<String, Ran> = HashMap::new();
    for s in &list {
        let r = ran.entry(js::to_string(s.get("rootSid"))).or_default();
        if let Some(by) = s.get("usdByModel").and_then(Value::as_object) {
            for (m, v) in by {
                *r.usd_by_model.entry(m.clone()).or_insert(0.0) += js::to_number(Some(v));
            }
        }
        for e in js::values(s.get("efforts")) {
            if let Some(e) = e.as_str() {
                r.efforts.insert(e.to_string());
            }
        }
    }
    declared_attempts(&mut attempts, declared, &roots, &ran, from, until);
    report.insert("attempts".into(), Value::Array(attempts));
    Ok(Value::Object(report))
}

type Roots = HashMap<String, (f64, f64, Option<f64>, f64)>;

#[derive(Default)]
struct Ran {
    usd_by_model: HashMap<String, f64>,
    efforts: HashSet<String>,
}

/// The share of a root's spend below which its declared model does not name what ran (a thread
/// switched models, or the pool handed it to another provider). Claude Code's own small calls to
/// a lighter model stay under it.
const MODEL_SHARE: f64 = 0.9;

/// One attempt per root session that declared work names, in the order first declared. Several
/// declarations under one root (a thread reused for follow-up work) are one attempt: its row,
/// model, effort, project and kind are those they agree on, else null, so a shared
/// root's cost is never taken for one configuration. A root with no recorded usage yet, or declared
/// outside the report's window, is left out.
///
/// Threads change provider, model and effort as they run. To keep configurations
/// apart, an attempt names its declared model only when that model is at least [`MODEL_SHARE`] of the
/// root's spend, and its effort only when that is the one effort the root ran at (spend is not
/// recorded per effort); otherwise the field is null.
fn declared_attempts(attempts: &mut Vec<Value>, declared: &[Declaration], roots: &Roots, ran: &HashMap<String, Ran>, from: f64, until: f64) {
    let covered: HashSet<String> = attempts.iter().filter_map(|a| a.get("rootSid").and_then(Value::as_str).map(str::to_string)).collect();
    // A lane may run under either provider's client whatever it declares, so its root is looked
    // up under the provider it declares, then the other.
    let mut order: Vec<&str> = Vec::new();
    let mut groups: HashMap<&str, Vec<&Declaration>> = HashMap::new();
    for d in declared {
        let Some(root) = d.root_sid.as_deref() else { continue };
        if covered.contains(root) {
            continue;
        }
        groups
            .entry(root)
            .or_insert_with(|| {
                order.push(root);
                Vec::new()
            })
            .push(d);
    }
    fn agreed<'a>(g: &[&'a Declaration], f: impl Fn(&'a Declaration) -> Option<&'a str>) -> Value {
        let mut values = g.iter().filter_map(|d| f(d));
        match values.next() {
            Some(first) if values.all(|v| v == first) => json!(first),
            _ => Value::Null,
        }
    }
    for root in order {
        let g = &groups[root];
        let declared_provider = g[0].provider.as_str();
        let found = std::iter::once(declared_provider)
            .chain(["claude", "codex"].into_iter().filter(|p| *p != declared_provider))
            .find_map(|p| roots.get(&format!("{p}|{root}")).map(|r| (p, *r)));
        let Some((root_provider, (first, last, quota, usd))) = found else { continue };
        let at = g.iter().map(|d| d.started_at).fold(f64::INFINITY, f64::min);
        if !at.is_finite() || at < from || at > until {
            continue;
        }
        // A root that was active before the work was declared (the coordinating session a lane
        // was started from) is not that work's own.
        if first.is_nan() || first < at - pool_core::work::ROOT_SLACK_MS {
            continue;
        }
        let what = ran.get(root);
        let mut model = agreed(g, |d| d.model.as_deref());
        let mut share = Value::Null;
        if let (Some(m), Some(w)) = (model.as_str(), what) {
            let total: f64 = w.usd_by_model.values().sum();
            if total > 0.0 {
                let s = w.usd_by_model.get(m).copied().unwrap_or(0.0) / total;
                share = js::number_value((s * 1e4).round() / 1e4);
                if s < MODEL_SHARE {
                    model = Value::Null;
                }
            }
        }
        let mut effort = agreed(g, |d| d.effort.as_deref());
        let mut efforts: Vec<&str> = what.map_or_else(Vec::new, |w| w.efforts.iter().map(String::as_str).collect());
        efforts.sort_unstable();
        if effort.as_str().is_some_and(|e| !efforts.is_empty() && efforts != [e]) {
            effort = Value::Null;
        }
        let mut a = Map::new();
        a.insert("label".into(), json!(g[0].label.as_deref().unwrap_or(&g[0].id)));
        a.insert("row".into(), agreed(g, |d| d.row.as_deref()));
        a.insert("model".into(), model);
        a.insert("effort".into(), effort);
        a.insert("rootSid".into(), json!(root));
        a.insert("at".into(), json!(js::iso(at)));
        a.insert("quotaUnits".into(), quota.map_or(Value::Null, js::number_value));
        a.insert("apiEquivalentUsd".into(), js::number_value(usd));
        a.insert("hours".into(), js::number_value((last - first) / HOUR));
        a.insert("project".into(), agreed(g, |d| Some(d.project.as_str())));
        a.insert("kind".into(), agreed(g, |d| Some(d.kind.as_str())));
        a.insert("source".into(), json!("declared"));
        // Whose quota units these are.
        a.insert("rootProvider".into(), json!(root_provider));
        a.insert("declarations".into(), json!(g.len()));
        // What the root ran: the declared model's share of its spend, and its efforts.
        a.insert("declaredModelShare".into(), share);
        a.insert("efforts".into(), json!(efforts));
        attempts.push(Value::Object(a));
    }
}

/// `buildRoutingAttempts`'s join: each dispatch in the orchestrator's log whose transcript names
/// a session the report has.
fn dispatched(
    attempts: &mut Vec<Value>,
    root: &str,
    sessions: &HashMap<String, &Value>,
    roots: &Roots,
    key: impl Fn(&Value) -> String,
    from: f64,
    until: f64,
) -> Result<(), String> {
    let base = absolute(Path::new(root));
    let mut transcripts: HashMap<PathBuf, Option<Value>> = HashMap::new();
    for row in json_lines(&base.join("dispatch-log.jsonl"))? {
        let when = row.get("ts").filter(|v| !v.is_null()).or(row.get("at"));
        let at = js::date_parse_value(when);
        let transcript = match row.get("transcript") {
            Some(Value::String(t)) if !t.is_empty() => t,
            _ => continue,
        };
        if row.get("kind").and_then(Value::as_str) != Some("dispatch") || !at.is_finite() || at < from || at > until {
            continue;
        }
        let file = normalize(&base.join(transcript));
        if !transcripts.contains_key(&file) {
            let id = transcript_session(&file)?;
            transcripts.insert(file.clone(), id);
        }
        let Some(Some(Value::String(id))) = transcripts.get(&file) else { continue };
        let Some(session) = sessions.get(id) else { continue };
        let (first, last, quota, usd) = roots[&key(session)];
        let or_null = |k: &str| row.get(k).filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null);
        let mut a = Map::new();
        for k in ["label", "row", "model", "effort"] {
            a.insert(k.into(), or_null(k));
        }
        if let Some(r) = session.get("rootSid") {
            a.insert("rootSid".into(), r.clone());
        }
        a.insert("at".into(), json!(js::iso(at)));
        a.insert("quotaUnits".into(), quota.map_or(Value::Null, js::number_value));
        a.insert("apiEquivalentUsd".into(), js::number_value(usd));
        a.insert("hours".into(), js::number_value((last - first) / HOUR));
        attempts.push(Value::Object(a));
    }
    Ok(())
}

/// `Math.min`: NaN when either is.
fn js_min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() { f64::NAN } else { a.min(b) }
}

fn js_max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() { f64::NAN } else { a.max(b) }
}

/// `path.resolve(p)`'s base: a relative root is taken from the working directory.
fn absolute(p: &Path) -> PathBuf {
    if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().map(|d| d.join(p)).unwrap_or_else(|_| p.to_path_buf()) }
}

/// `path.resolve`'s normalizing: `.` dropped, `..` taking the part before it, without touching
/// the disk.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// readline's lines: split on `\n`, `\r\n` and a lone `\r`.
fn lines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find(['\r', '\n']) {
        out.push(&rest[..i]);
        let skip = if rest[i..].starts_with("\r\n") { 2 } else { 1 };
        rest = &rest[i + skip..];
    }
    if !rest.is_empty() {
        out.push(rest);
    }
    out
}

/// `jsonLines(file)`: each non-empty line that parses as an object or array; a missing file is
/// empty.
fn json_lines(file: &Path) -> Result<Vec<Value>, String> {
    let bytes = match std::fs::read(file) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", file.display())),
    };
    let text = String::from_utf8_lossy(&bytes);
    Ok(lines(&text)
        .into_iter()
        .filter(|l| !l.is_empty())
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v.is_object() || v.is_array())
        .collect())
}

/// `transcriptSession(file)`: the session a transcript's first line names (Codex:
/// `thread.started`'s `thread_id`; Claude: `session_id`), or `None` when it is missing, empty
/// or not JSON. The value is as written (only a string can name a session).
fn transcript_session(file: &Path) -> Result<Option<Value>, String> {
    let f = match std::fs::File::open(file) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", file.display())),
    };
    let mut first = Vec::new();
    BufReader::new(f).read_until(b'\n', &mut first).map_err(|e| format!("{}: {e}", file.display()))?;
    if first.is_empty() {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&first);
    let line = lines(&text).into_iter().next().unwrap_or("");
    let Ok(event) = serde_json::from_str::<Value>(line.strip_prefix('\u{feff}').unwrap_or(line)) else { return Ok(None) };
    let id = if event.get("type").and_then(Value::as_str) == Some("thread.started") { event.get("thread_id") } else { event.get("session_id") };
    Ok(id.cloned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn declared(events: &[Value]) -> Vec<Declaration> {
        pool_core::work::declarations(events)
    }

    fn session(sid: &str, provider: &str, root: &str, first: &str, last: &str, units: Value, usd: f64) -> Value {
        json!({ "sid": sid, "provider": provider, "rootSid": root, "firstAt": first, "lastAt": last, "quotaUnits": units, "apiEquivalentUsd": usd })
    }

    /// Declared work is an attempt of any project with no orchestrator: one per root session,
    /// with the root's totals across its sessions, its row and label from the declaration.
    #[test]
    fn declared_work_is_an_attempt_without_an_orchestrator() {
        let usage = json!({
            "generatedAt": "2026-12-06T12:00:00.000Z", "from": "2026-11-22T12:00:00.000Z",
            "sessions": [
                session("r1", "codex", "r1", "2026-12-06T09:00:00.000Z", "2026-12-06T10:00:00.000Z", json!(0.5), 4.0),
                session("r1-sub", "codex", "r1", "2026-12-06T09:30:00.000Z", "2026-12-06T10:30:00.000Z", json!(0.25), 1.0),
                session("c1", "claude", "c1", "2026-12-06T08:00:00.000Z", "2026-12-06T08:30:00.000Z", json!(1), 2.0),
            ],
        });
        let events = [
            json!({ "at": "2026-12-06T09:00:00.000Z", "id": "corten-review-1", "project": "corten", "kind": "review", "provider": "codex",
                    "model": "gpt-6.2-sol", "effort": "high", "rootSid": "r1", "row": "11", "label": "review-1" }),
            json!({ "at": "2026-12-06T10:30:00.000Z", "id": "corten-review-1", "ended": true }),
            json!({ "at": "2026-12-06T08:00:00.000Z", "id": "bench-7", "project": "agent-pools", "kind": "benchmark", "provider": "claude",
                    "model": "claude-opus-5-5", "effort": "medium", "rootSid": "c1" }),
            // Declared, but its root has no usage yet.
            json!({ "at": "2026-12-06T11:00:00.000Z", "id": "late", "project": "corten", "kind": "review", "provider": "codex", "rootSid": "r9" }),
            // Declared without a root session.
            json!({ "at": "2026-12-06T11:00:00.000Z", "id": "rootless", "project": "corten", "kind": "review", "provider": "codex" }),
            // Declared from a session that was already running an hour before: not its own.
            json!({ "at": "2026-12-06T09:00:00.000Z", "id": "from-coordinator", "project": "corten", "kind": "audit", "provider": "claude", "rootSid": "c0" }),
            // A Codex lane started from a Claude session: measured under that Claude root.
            json!({ "at": "2026-12-06T10:00:00.000Z", "id": "cross", "project": "corten", "kind": "optimization", "provider": "codex", "rootSid": "c2" }),
        ];
        let mut usage = usage;
        usage["sessions"].as_array_mut().unwrap().push(session("c2", "claude", "c2", "2026-12-06T10:00:00.000Z", "2026-12-06T11:00:00.000Z", json!(2), 1.0));
        usage["sessions"].as_array_mut().unwrap().push(session("c0", "claude", "c0", "2026-12-06T08:00:00.000Z", "2026-12-06T11:00:00.000Z", json!(9), 1.0));
        let out = build(&usage, None, &declared(&events)).unwrap();
        let a = out["attempts"].as_array().unwrap();
        assert_eq!(a.len(), 3, "{a:?}");
        assert_eq!((&a[2]["label"], &a[2]["rootProvider"]), (&json!("cross"), &json!("claude")));
        assert_eq!(a[2]["quotaUnits"].as_f64(), Some(2.0));
        assert_eq!(a[0]["label"], "review-1");
        assert_eq!(a[0]["row"], "11");
        assert_eq!(a[0]["model"], "gpt-6.2-sol");
        assert_eq!(a[0]["effort"], "high");
        assert_eq!(a[0]["rootSid"], "r1");
        assert_eq!(a[0]["at"], "2026-12-06T09:00:00.000Z");
        assert_eq!(a[0]["quotaUnits"].as_f64(), Some(0.75));
        assert_eq!(a[0]["apiEquivalentUsd"].as_f64(), Some(5.0));
        assert_eq!(a[0]["hours"].as_f64(), Some(1.5));
        assert_eq!(a[0]["project"], "corten");
        assert_eq!(a[0]["kind"], "review");
        assert_eq!(a[0]["source"], "declared");
        assert_eq!(a[0]["rootProvider"], "codex");
        // No label: the id names it; no row: it is measured but on no ladder.
        assert_eq!(a[1]["label"], "bench-7");
        assert_eq!(a[1]["rootProvider"], "claude");
        assert_eq!(a[1]["row"], Value::Null);
        assert_eq!(a[1]["hours"].as_f64(), Some(0.5));
        assert_eq!(out["note"], "state/install.json has no orchestratorRoot; dispatch join is disabled.");
    }

    /// Several declarations under one reused root are one attempt, carrying only what they agree
    /// on; work declared before the report's window is left out.
    #[test]
    fn a_shared_root_is_one_attempt_with_what_its_declarations_agree_on() {
        let usage = json!({
            "generatedAt": "2026-12-06T12:00:00.000Z", "from": "2026-11-22T12:00:00.000Z",
            "sessions": [
                session("t", "codex", "t", "2026-12-06T09:00:00.000Z", "2026-12-06T11:00:00.000Z", json!(2), 10.0),
                session("old", "codex", "old", "2026-12-06T09:00:00.000Z", "2026-12-06T11:00:00.000Z", json!(1), 1.0),
                session("u", "codex", "u", "2026-12-06T09:00:00.000Z", "2026-12-06T10:00:00.000Z", Value::Null, 3.0),
            ],
        });
        let base = |id: &str, at: &str, root: &str, row: &str| json!({ "at": at, "id": id, "project": "chase-sets", "kind": "product-lane",
            "provider": "codex", "model": "gpt-6.2-sol", "effort": "high", "rootSid": root, "row": row });
        let events = [
            base("market-read", "2026-12-06T09:30:00.000Z", "t", "7"),
            base("final-price", "2026-12-06T09:00:00.000Z", "t", "9"),
            base("before", "2026-11-01T00:00:00.000Z", "old", "7"),
            base("unknown-units", "2026-12-06T09:00:00.000Z", "u", "7"),
        ];
        let out = build(&usage, None, &declared(&events)).unwrap();
        let a = out["attempts"].as_array().unwrap();
        assert_eq!(a.len(), 2, "{a:?}");
        assert_eq!(a[0]["label"], "market-read");
        assert_eq!(a[0]["row"], Value::Null);
        assert_eq!(a[0]["model"], "gpt-6.2-sol");
        assert_eq!(a[0]["at"], "2026-12-06T09:00:00.000Z");
        assert_eq!(a[0]["declarations"], json!(2));
        assert_eq!(a[0]["quotaUnits"].as_f64(), Some(2.0));
        assert_eq!(a[1]["label"], "unknown-units");
        assert_eq!(a[1]["quotaUnits"], Value::Null);
    }

    /// A thread that switched models or efforts does not name one configuration: the ladder is
    /// given no model when the declared one is under 90% of the spend, and no effort when the
    /// root ran at more than one; a light model's side calls leave the model named.
    #[test]
    fn a_switched_model_or_effort_is_not_put_on_a_ladder() {
        let s = |sid: &str, by: Value, efforts: Value| {
            let mut v = session(sid, "claude", sid, "2026-12-06T09:00:00.000Z", "2026-12-06T10:00:00.000Z", json!(1), 10.0);
            v["usdByModel"] = by;
            v["efforts"] = efforts;
            v
        };
        let usage = json!({
            "generatedAt": "2026-12-06T12:00:00.000Z", "from": "2026-11-22T12:00:00.000Z",
            "sessions": [
                s("side-calls", json!({ "claude-opus-5-5": 9.6, "claude-haiku-5-5": 0.4 }), json!(["high"])),
                s("handed-off", json!({ "claude-opus-5-5": 5.0, "gpt-6.2-sol": 5.0 }), json!(["high"])),
                s("re-effort", json!({ "claude-opus-5-5": 10.0 }), json!(["high", "low"])),
            ],
        });
        let lane = |id: &str| json!({ "at": "2026-12-06T09:00:00.000Z", "id": id, "project": "p", "kind": "k", "provider": "claude",
            "model": "claude-opus-5-5", "effort": "high", "rootSid": id, "row": "3" });
        let out = build(&usage, None, &declared(&[lane("side-calls"), lane("handed-off"), lane("re-effort")])).unwrap();
        let a = out["attempts"].as_array().unwrap();
        assert_eq!((&a[0]["model"], &a[0]["effort"]), (&json!("claude-opus-5-5"), &json!("high")));
        assert_eq!(a[0]["declaredModelShare"].as_f64(), Some(0.96));
        assert_eq!((&a[1]["model"], &a[1]["effort"]), (&Value::Null, &json!("high")));
        assert_eq!(a[1]["declaredModelShare"].as_f64(), Some(0.5));
        assert_eq!((&a[2]["model"], &a[2]["effort"]), (&json!("claude-opus-5-5"), &Value::Null));
        assert_eq!(a[2]["efforts"], json!(["high", "low"]));
    }

    /// While an orchestrator's log is read, a root session one of its dispatches covers is not
    /// counted again from a declaration.
    #[test]
    fn a_root_the_dispatch_log_covers_is_not_counted_twice() {
        let dir = std::env::temp_dir().join(format!("attempts-dedupe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("t.jsonl"), "{\"type\":\"thread.started\",\"thread_id\":\"r1\"}\n").unwrap();
        std::fs::write(dir.join("dispatch-log.jsonl"), "{\"kind\":\"dispatch\",\"ts\":\"2026-12-06T09:00:00.000Z\",\"transcript\":\"t.jsonl\",\"label\":\"lane\",\"row\":\"11\",\"model\":\"gpt-6.2-sol\",\"effort\":\"high\"}\n").unwrap();
        let usage = json!({
            "generatedAt": "2026-12-06T12:00:00.000Z", "from": "2026-11-22T12:00:00.000Z",
            "sessions": [
                session("r1", "codex", "r1", "2026-12-06T09:00:00.000Z", "2026-12-06T10:00:00.000Z", json!(0.5), 4.0),
                session("r2", "codex", "r2", "2026-12-06T09:00:00.000Z", "2026-12-06T10:00:00.000Z", json!(0.5), 4.0),
            ],
        });
        let lane = |id: &str, root: &str| json!({ "at": "2026-12-06T09:00:00.000Z", "id": id, "project": "chase-sets", "kind": "product-lane",
            "provider": "codex", "model": "gpt-6.2-sol", "effort": "high", "rootSid": root });
        let out = build(&usage, Some(dir.to_str().unwrap()), &declared(&[lane("a", "r1"), lane("b", "r2")])).unwrap();
        let a = out["attempts"].as_array().unwrap();
        let labels: Vec<&str> = a.iter().map(|x| x["label"].as_str().unwrap()).collect();
        assert_eq!(labels, ["lane", "b"]);
        assert!(out.get("note").is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Every case Agent Pools' own `buildRoutingAttempts` answered (recorded from the retired JavaScript):
    /// no root, an empty one, a fixture orchestrator with dispatches in and out of the window,
    /// unreadable and unnamed transcripts, and a directory with no dispatch log.
    #[test]
    fn each_case_is_agent_pools_report() {
        fn copy(from: &Path, to: &Path) {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let (from, to) = (entry.path(), to.join(entry.file_name()));
                if from.is_dir() {
                    copy(&from, &to);
                } else {
                    std::fs::write(to, std::fs::read(from).unwrap()).unwrap();
                }
            }
        }
        let golden = crate::testing::golden();
        let dir = std::env::temp_dir().join(format!("attempts-golden-{}", std::process::id()));
        copy(&golden.join("inputs/routing-attempts"), &dir);
        let session_usage: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("session-usage.json")).unwrap()).unwrap();
        let cases: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(golden.join("outputs/attempts/cases.json")).unwrap()).unwrap();
        assert_eq!(cases.len(), 4);
        // The golden report names paths as Windows does; elsewhere the fixture's own paths are
        // compared with their slashes turned.
        let sep = std::path::MAIN_SEPARATOR;
        let shown = if cfg!(windows) { dir.to_string_lossy().replace('/', "\\") } else { dir.to_string_lossy().into_owned() };
        let escaped = js::stringify(&json!(shown)).trim_matches('"').to_string();
        // The fixture's "absolute" dispatch names its transcript by the full path it has here.
        let log = dir.join("orchestrator/dispatch-log.jsonl");
        let dispatches = std::fs::read_to_string(&log).unwrap();
        assert_eq!(dispatches.matches("<dir>").count(), 1);
        std::fs::write(&log, dispatches.replace("<dir>", &escaped)).unwrap();
        fn windows_paths(v: &mut Value) {
            match v {
                Value::String(s) if s.starts_with("<dir>") => *s = s.replace('/', "\\"),
                Value::Array(a) => a.iter_mut().for_each(windows_paths),
                Value::Object(o) => o.values_mut().for_each(windows_paths),
                _ => {}
            }
        }
        for c in &cases {
            let root = c["root"].as_str().map(|r| if r.is_empty() { String::new() } else { format!("{shown}{sep}{r}") });
            let out = build(&session_usage, root.as_deref(), &[]).unwrap();
            let mut out: Value = serde_json::from_str(&js::stringify(&out).replace(&escaped, "<dir>")).unwrap();
            windows_paths(&mut out);
            assert_eq!(js::stringify(&out), js::stringify(&c["output"]), "{}", c["name"]);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
