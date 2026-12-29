//! Prompt-cache health: how much of each request's input the provider served from its prompt
//! cache, per provider and per client and model, over the value window and its last hours, and
//! which pairs have regressed. Built from the usage ledger's token counts (`in` uncached input,
//! `cr` cache reads, `cw` cache writes) in the value report's single pass over the rows.
//!
//! A regression is what this exists to catch: a change that moves or rewrites a prompt's
//! prefix leaves the provider writing the whole prompt again on every request, which costs
//! quota (on Claude, cache writes and output are what the quota tracks) without any error.
//!
//! Two more readings come from the same counts. Hours in which a provider's cache was broken
//! ([`BrokenHours`]) are left out of the demand the forecast measures, since the same work used
//! several times its usual quota then. [`Watch`] judges the last minutes as requests arrive, so a
//! change that breaks caching is told while it can still be undone.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use serde_json::{json, Value};

use crate::js;

const HOUR: f64 = 3_600_000.0;

/// The recent window that alerts read, ending at the report's time.
pub const RECENT_HOURS: f64 = 6.0;
/// Fewer requests than this in a window are too few to judge.
pub const MIN_REQUESTS: f64 = 200.0;
/// A pair holding less than this share of its provider's uncached input in the recent window
/// is not flagged: its cost is small whatever its rate. Claude Code's Haiku helper calls, which
/// are cold by design, stay under it.
pub const MIN_SHARE_OF_UNCACHED: f64 = 0.1;
/// Below this share of input read from cache, a pair is flagged.
pub const MIN_HIT_RATE: f64 = 0.9;
/// Above this share of cold requests, a pair is flagged.
pub const MAX_COLD_SHARE: f64 = 0.1;
/// A request with at least this much input that read nothing from cache is cold.
pub const COLD_MIN_TOKENS: f64 = 4096.0;
/// Against the pair's own earlier baseline: a hit rate this much lower ...
pub const REGRESSION_HIT_DROP: f64 = 0.03;
/// ... together with this many times the uncached tokens per request.
pub const REGRESSION_UNCACHED_RATIO: f64 = 2.0;
/// Sessions named in an alert.
const ALERT_SESSIONS: usize = 3;
/// Below this share of input read from cache, an hour or the watch's window is broken, not only
/// low, when the rest of the time reads at least [`MIN_HIT_RATE`].
pub const BROKEN_HIT_RATE: f64 = 0.7;
/// Fewer requests than this are too few to call an hour, or the watch's window, broken or sound.
pub const BROKEN_MIN_REQUESTS: f64 = 50.0;
/// How far back [`Watch`] looks.
pub const WATCH_MS: f64 = 20.0 * 60_000.0;

/// Hours since the epoch, by provider.
pub type BrokenHours = HashMap<String, HashSet<i64>>;

/// The value report's `cache.brokenHours`, for the forecast.
pub fn broken_hours(report: Option<&Value>) -> BrokenHours {
    let mut out = BrokenHours::new();
    for h in js::values(report.and_then(|r| r.pointer("/cache/brokenHours"))) {
        let at = js::date_parse_value(h.get("hour"));
        if let (Some(p), true) = (h["provider"].as_str(), at.is_finite()) {
            out.entry(p.to_string()).or_default().insert((at / HOUR).floor() as i64);
        }
    }
    out
}

#[derive(Clone, Copy, Debug, Default)]
struct Stats {
    requests: f64,
    input: f64,
    read: f64,
    write: f64,
    cold: f64,
}

impl Stats {
    fn add(&mut self, input: f64, read: f64, write: f64, cold: bool) {
        self.requests += 1.0;
        self.input += input;
        self.read += read;
        self.write += write;
        if cold {
            self.cold += 1.0;
        }
    }

    fn minus(&self, o: &Stats) -> Stats {
        Stats {
            requests: self.requests - o.requests,
            input: self.input - o.input,
            read: self.read - o.read,
            write: self.write - o.write,
            cold: self.cold - o.cold,
        }
    }

    fn uncached(&self) -> f64 {
        self.input + self.write
    }

    fn hit_rate(&self) -> Option<f64> {
        let total = self.uncached() + self.read;
        (total > 0.0).then(|| self.read / total)
    }

    fn cold_share(&self) -> Option<f64> {
        (self.requests > 0.0).then(|| self.cold / self.requests)
    }

    fn uncached_per_request(&self) -> Option<f64> {
        (self.requests > 0.0).then(|| self.uncached() / self.requests)
    }

    fn to_value(self) -> Value {
        let r = |v: Option<f64>, d: i32| v.map_or(Value::Null, |v| js::number_value(round(v, d)));
        json!({
            "requests": js::number_value(self.requests),
            "uncachedTokens": js::number_value(self.uncached()),
            "cacheReadTokens": js::number_value(self.read),
            "cacheWriteTokens": js::number_value(self.write),
            "hitRate": r(self.hit_rate(), 4),
            "coldRequests": js::number_value(self.cold),
            "coldShare": r(self.cold_share(), 4),
            "uncachedPerRequest": r(self.uncached_per_request(), 0),
        })
    }
}

fn round(v: f64, d: i32) -> f64 {
    let m = 10f64.powi(d);
    (v * m).round() / m
}

#[derive(Debug)]
struct Pair {
    provider: String,
    client: String,
    model: String,
    window: Stats,
    recent: Stats,
}

#[derive(Debug, Default)]
struct SessionStats {
    psid: Option<String>,
    stats: Stats,
}

/// The cache section's accumulator, fed one ledger row at a time.
#[derive(Debug)]
pub struct CacheTracker {
    now: f64,
    from: f64,
    recent_from: f64,
    pairs: Vec<Pair>,
    index: HashMap<(String, String, String), usize>,
    /// Recent requests by pair index and session.
    sessions: HashMap<usize, HashMap<String, SessionStats>>,
    /// The value window's requests by provider and hour since the epoch.
    hours: BTreeMap<(String, i64), Stats>,
}

/// One request's part in the cache section.
pub struct CacheRow<'a> {
    pub at: f64,
    pub provider: &'a str,
    pub client: Option<&'a Value>,
    pub model: &'a str,
    /// `in`, `cr`, `cw`, as the ledger gives them.
    pub tokens: [f64; 3],
    pub failed: bool,
    pub sid: Option<&'a str>,
    pub psid: Option<&'a str>,
}

impl CacheTracker {
    /// Over `[from, now]`, with the recent window its last [`RECENT_HOURS`].
    pub fn new(from: f64, now: f64) -> CacheTracker {
        CacheTracker {
            now,
            from,
            recent_from: js::max([from, now - RECENT_HOURS * HOUR]),
            pairs: Vec::new(),
            index: HashMap::new(),
            sessions: HashMap::new(),
            hours: BTreeMap::new(),
        }
    }

    pub fn add(&mut self, row: &CacheRow) {
        let [input, read, write] = row.tokens;
        if row.failed || row.at < self.from || row.at > self.now || input + read + write <= 0.0 {
            return;
        }
        let client = match row.client {
            Some(Value::String(c)) if !c.is_empty() => c.clone(),
            Some(c) if !c.is_null() => js::to_string(Some(c)),
            _ => "unknown".into(),
        };
        let key = (row.provider.to_string(), client, row.model.to_string());
        let i = *self.index.entry(key.clone()).or_insert_with(|| {
            self.pairs.push(Pair {
                provider: key.0,
                client: key.1,
                model: key.2,
                window: Stats::default(),
                recent: Stats::default(),
            });
            self.pairs.len() - 1
        });
        let cold = read <= 0.0 && input + write >= COLD_MIN_TOKENS;
        self.hours.entry((row.provider.to_string(), (row.at / HOUR).floor() as i64)).or_default().add(input, read, write, cold);
        let pair = &mut self.pairs[i];
        pair.window.add(input, read, write, cold);
        if row.at >= self.recent_from {
            pair.recent.add(input, read, write, cold);
            if let Some(sid) = row.sid {
                let s = self.sessions.entry(i).or_default().entry(sid.to_string()).or_default();
                if s.psid.is_none() {
                    s.psid = row.psid.map(str::to_string);
                }
                s.stats.add(input, read, write, cold);
            }
        }
    }

    /// Hours in which a provider that otherwise reads its prompts from cache did not. An hour
    /// counts only once a later one was sound: while a break goes on, its use is what the work
    /// really takes, and leaving it out would advise more work on top.
    fn broken(&self) -> Vec<Value> {
        let mut out = Vec::new();
        let providers: BTreeSet<&str> = self.hours.keys().map(|(p, _)| p.as_str()).collect();
        for provider in providers {
            let judged: Vec<(i64, &Stats, f64)> = self.hours.iter()
                .filter(|((p, _), s)| p == provider && s.requests >= BROKEN_MIN_REQUESTS)
                .filter_map(|((_, h), s)| Some((*h, s, s.hit_rate()?)))
                .collect();
            let mut rest = Stats::default();
            for (_, s, _) in judged.iter().filter(|(.., hit)| *hit >= BROKEN_HIT_RATE) {
                add_stats(&mut rest, s);
            }
            if rest.requests < MIN_REQUESTS || rest.hit_rate().is_none_or(|h| h < MIN_HIT_RATE) {
                continue;
            }
            let last_sound = judged.iter().filter(|(.., hit)| *hit >= BROKEN_HIT_RATE).map(|(h, ..)| *h).max();
            for (h, s, hit) in judged {
                if hit < BROKEN_HIT_RATE && last_sound.is_some_and(|l| l > h) {
                    out.push(json!({ "provider": provider, "hour": js::iso(h as f64 * HOUR),
                        "requests": js::number_value(s.requests), "hitRate": js::number_value(round(hit, 4)) }));
                }
            }
        }
        out
    }

    /// The value report's `cache` section.
    pub fn report(&self) -> Value {
        let mut providers: Vec<(String, Stats, Stats)> = Vec::new();
        for p in &self.pairs {
            let at = match providers.iter().position(|(name, ..)| *name == p.provider) {
                Some(at) => at,
                None => {
                    providers.push((p.provider.clone(), Stats::default(), Stats::default()));
                    providers.len() - 1
                }
            };
            let (_, window, recent) = &mut providers[at];
            add_stats(window, &p.window);
            add_stats(recent, &p.recent);
        }
        providers.sort_by(|a, b| a.0.cmp(&b.0));
        let recent_uncached = |provider: &str| {
            providers.iter().find(|(p, ..)| p == provider).map_or(0.0, |(_, _, r)| r.uncached())
        };

        let mut order: Vec<usize> = (0..self.pairs.len()).collect();
        order.sort_by(|&a, &b| {
            let (a, b) = (&self.pairs[a], &self.pairs[b]);
            b.window
                .uncached()
                .total_cmp(&a.window.uncached())
                .then_with(|| (&a.provider, &a.client, &a.model).cmp(&(&b.provider, &b.client, &b.model)))
        });
        let mut pairs = Vec::new();
        let mut alerts = Vec::new();
        for i in order {
            let p = &self.pairs[i];
            let baseline = p.window.minus(&p.recent);
            let total = recent_uncached(&p.provider);
            let share = (total > 0.0).then(|| p.recent.uncached() / total);
            let reasons = reasons(&p.recent, &baseline, share);
            pairs.push(json!({
                "provider": p.provider, "client": p.client, "model": p.model,
                "window": p.window.to_value(),
                "recent": p.recent.to_value(),
                "baseline": baseline.to_value(),
                "shareOfRecentUncached": share.map_or(Value::Null, |s| js::number_value(round(s, 4))),
                "flagged": !reasons.is_empty(),
            }));
            if reasons.is_empty() {
                continue;
            }
            let mut sessions: Vec<(&String, &SessionStats)> =
                self.sessions.get(&i).map(|m| m.iter().collect()).unwrap_or_default();
            sessions.sort_by(|a, b| b.1.stats.uncached().total_cmp(&a.1.stats.uncached()).then_with(|| a.0.cmp(b.0)));
            alerts.push(json!({
                "provider": p.provider, "client": p.client, "model": p.model,
                "reasons": reasons,
                "recent": p.recent.to_value(),
                "baseline": baseline.to_value(),
                "shareOfRecentUncached": share.map_or(Value::Null, |s| js::number_value(round(s, 4))),
                "sessions": sessions.into_iter().take(ALERT_SESSIONS).map(|(sid, s)| json!({
                    "sid": sid, "psid": s.psid,
                    "requests": js::number_value(s.stats.requests),
                    "coldRequests": js::number_value(s.stats.cold),
                    "uncachedTokens": js::number_value(s.stats.uncached()),
                    "hitRate": s.stats.hit_rate().map_or(Value::Null, |h| js::number_value(round(h, 4))),
                })).collect::<Vec<_>>(),
            }));
        }
        let mut report = json!({
            "from": js::iso(self.from),
            "recentFrom": js::iso(self.recent_from),
            "recentHours": RECENT_HOURS,
            "thresholds": {
                "minRequests": MIN_REQUESTS,
                "minShareOfUncached": MIN_SHARE_OF_UNCACHED,
                "minHitRate": MIN_HIT_RATE,
                "maxColdShare": MAX_COLD_SHARE,
                "coldMinTokens": COLD_MIN_TOKENS,
                "regressionHitDrop": REGRESSION_HIT_DROP,
                "regressionUncachedRatio": REGRESSION_UNCACHED_RATIO,
            },
            "providers": providers.iter().map(|(p, w, r)| json!({
                "provider": p,
                "window": w.to_value(),
                "recent": r.to_value(),
            })).collect::<Vec<_>>(),
            "pairs": pairs,
            "alerts": alerts,
        });
        let broken = self.broken();
        if !broken.is_empty() {
            report["brokenHours"] = json!(broken);
        }
        report
    }
}

/// The report's alerts that the report before did not have, to be told once.
pub fn new_alerts<'a>(before: Option<&Value>, report: &'a Value) -> Vec<&'a Value> {
    let key = |a: &Value| [a["provider"].clone(), a["client"].clone(), a["model"].clone()];
    let had: Vec<_> = js::values(before.and_then(|r| r.pointer("/cache/alerts"))).into_iter().map(key).collect();
    js::values(report.pointer("/cache/alerts")).into_iter().filter(|a| !had.contains(&key(a))).collect()
}

/// A client and model whose prompts stopped being read from cache.
#[derive(Clone, Debug, PartialEq)]
pub struct Break {
    pub provider: String,
    pub client: String,
    pub model: String,
    pub requests: f64,
    pub hit_rate: f64,
    /// Its hit rate over the last value report's window.
    pub usual: f64,
}

type PairKey = (String, String, String);

/// The last [`WATCH_MS`] of requests, judged against the last value report.
#[derive(Debug, Default)]
pub struct Watch {
    rows: VecDeque<(f64, PairKey, [f64; 3])>,
    /// Pairs already told, until they are sound again.
    told: HashSet<PairKey>,
}

impl Watch {
    /// Takes one usage ledger row.
    pub fn add(&mut self, row: &Value) {
        let at = js::date_parse_value(row.get("at"));
        let count = |k: &str| js::finite(row.get(k)).unwrap_or(0.0);
        let tokens = [count("in"), count("cr"), count("cw")];
        let (Some(provider), Some(model)) = (row["prov"].as_str(), row["model"].as_str()) else { return };
        if !at.is_finite() || row["ok"] == json!(false) || tokens.iter().sum::<f64>() <= 0.0 {
            return;
        }
        let client = row["client"].as_str().filter(|c| !c.is_empty()).unwrap_or("unknown");
        self.rows.push_back((at, (provider.into(), client.into(), model.into()), tokens));
    }

    /// The pairs that broke since the last look, each once until it recovers. A pair the report
    /// does not know, or that never read much from cache, is not judged.
    pub fn check(&mut self, report: Option<&Value>, now: f64) -> Vec<Break> {
        self.rows.retain(|(at, ..)| *at > now - WATCH_MS);
        let mut pairs: BTreeMap<&PairKey, Stats> = BTreeMap::new();
        let mut uncached: HashMap<&str, f64> = HashMap::new();
        for (_, key, [input, read, write]) in &self.rows {
            pairs.entry(key).or_default().add(*input, *read, *write, false);
            *uncached.entry(key.0.as_str()).or_insert(0.0) += input + write;
        }
        let known = js::values(report.and_then(|r| r.pointer("/cache/pairs")));
        let mut out = Vec::new();
        for (key, s) in pairs {
            let Some(hit) = s.hit_rate().filter(|_| s.requests >= BROKEN_MIN_REQUESTS) else { continue };
            if hit >= MIN_HIT_RATE {
                self.told.remove(key);
            }
            let usual = known.iter()
                .find(|p| p["provider"] == key.0.as_str() && p["client"] == key.1.as_str() && p["model"] == key.2.as_str())
                .filter(|p| js::finite(p.pointer("/window/requests")).is_some_and(|n| n >= MIN_REQUESTS))
                .and_then(|p| js::finite(p.pointer("/window/hitRate")));
            let Some(usual) = usual.filter(|u| *u >= MIN_HIT_RATE) else { continue };
            let material = s.uncached() >= MIN_SHARE_OF_UNCACHED * uncached[key.0.as_str()];
            if hit < BROKEN_HIT_RATE && material && self.told.insert(key.clone()) {
                let (provider, client, model) = key.clone();
                out.push(Break { provider, client, model, requests: s.requests, hit_rate: hit, usual });
            }
        }
        out
    }
}

fn add_stats(to: &mut Stats, s: &Stats) {
    to.requests += s.requests;
    to.input += s.input;
    to.read += s.read;
    to.write += s.write;
    to.cold += s.cold;
}

/// Why a pair's recent window is flagged; empty when it is not. Only a pair with enough
/// requests and a material share of its provider's uncached input is judged.
fn reasons(recent: &Stats, baseline: &Stats, share: Option<f64>) -> Vec<&'static str> {
    let mut out = Vec::new();
    if recent.requests < MIN_REQUESTS || share.is_none_or(|s| s < MIN_SHARE_OF_UNCACHED) {
        return out;
    }
    let Some(hit) = recent.hit_rate() else { return out };
    if hit < MIN_HIT_RATE {
        out.push("lowHitRate");
    }
    if recent.cold_share().is_some_and(|c| c > MAX_COLD_SHARE) {
        out.push("coldRequests");
    }
    if baseline.requests >= MIN_REQUESTS {
        if let (Some(was), Some(per), Some(was_per)) =
            (baseline.hit_rate(), recent.uncached_per_request(), baseline.uncached_per_request())
        {
            if was - hit >= REGRESSION_HIT_DROP && per >= REGRESSION_UNCACHED_RATIO * was_per {
                out.push("regressed");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_800_000_000_000.0;

    fn row<'a>(at: f64, model: &'a str, client: &'a Value, tokens: [f64; 3], sid: &'a str) -> CacheRow<'a> {
        CacheRow { at, provider: "claude", client: Some(client), model, tokens, failed: false, sid: Some(sid), psid: None }
    }

    /// A pair that read most of its prompt from cache for days, then wrote it all again on
    /// most requests for the last hours.
    fn regressed_tracker() -> CacheTracker {
        let cli = json!("claude-cli");
        let mut t = CacheTracker::new(NOW - 7.0 * 24.0 * HOUR, NOW);
        for i in 0..1000 {
            let at = NOW - 3.0 * 24.0 * HOUR + f64::from(i) * 60_000.0;
            t.add(&row(at, "opus", &cli, [2.0, 150_000.0, 2_000.0], "main"));
        }
        for i in 0..300 {
            let at = NOW - 5.0 * HOUR + f64::from(i) * 30_000.0;
            let side = i % 2 == 0;
            let tokens = if side { [2.0, 0.0, 100_000.0] } else { [2.0, 200_000.0, 1_500.0] };
            t.add(&row(at, "opus", &cli, tokens, if side { "side" } else { "main" }));
            // Haiku helpers: cold by design and small.
            t.add(&row(at, "haiku", &cli, [0.0, 0.0, 4_500.0], "main"));
        }
        t
    }

    #[test]
    fn a_pair_that_starts_rewriting_its_prompt_is_flagged_with_its_sessions() {
        let r = regressed_tracker().report();
        let alerts = r["alerts"].as_array().unwrap();
        assert_eq!(alerts.len(), 1, "{r:#}");
        let a = &alerts[0];
        assert_eq!(a["model"], "opus");
        assert_eq!(a["reasons"], json!(["lowHitRate", "coldRequests", "regressed"]));
        assert_eq!(a["sessions"][0]["sid"], "side");
        assert_eq!(a["sessions"][0]["coldRequests"], 150.0);
        assert_eq!(a["baseline"]["requests"], 1000.0);
        // The Haiku helpers are cold but immaterial, so they are listed and not flagged.
        let haiku = r["pairs"].as_array().unwrap().iter().find(|p| p["model"] == "haiku").unwrap();
        assert_eq!(haiku["recent"]["coldShare"], 1.0);
        assert_eq!(haiku["flagged"], false);
        assert_eq!(r["providers"][0]["recent"]["requests"], 600.0);
    }

    #[test]
    fn a_healthy_pair_and_a_quiet_one_are_not_flagged() {
        let cli = json!("codex_cli_rs");
        let mut t = CacheTracker::new(NOW - 7.0 * 24.0 * HOUR, NOW);
        for i in 0..400 {
            let at = NOW - 5.0 * HOUR + f64::from(i) * 30_000.0;
            // A new session now and then writes its whole prompt; the rest read it.
            let tokens = if i % 50 == 0 { [3_000.0, 0.0, 30_000.0] } else { [3_000.0, 120_000.0, 0.0] };
            t.add(&row(at, "sol", &cli, tokens, "s"));
        }
        // Too few requests to judge, however cold.
        for i in 0..50 {
            t.add(&row(NOW - HOUR + f64::from(i), "luna", &cli, [20_000.0, 0.0, 0.0], "s"));
        }
        let r = t.report();
        assert_eq!(r["alerts"], json!([]), "{r:#}");
        let sol = &r["pairs"][0];
        assert_eq!(sol["model"], "sol");
        assert_eq!(sol["recent"]["coldShare"], 0.02);
        assert_eq!(sol["recent"]["hitRate"], 0.9703);
    }

    #[test]
    fn failed_requests_rows_outside_the_window_and_empty_rows_are_left_out() {
        let cli = json!("claude-cli");
        let mut t = CacheTracker::new(NOW - 24.0 * HOUR, NOW);
        t.add(&row(NOW - 25.0 * HOUR, "opus", &cli, [1.0, 1.0, 1.0], "s"));
        t.add(&row(NOW + 1.0, "opus", &cli, [1.0, 1.0, 1.0], "s"));
        t.add(&row(NOW - HOUR, "opus", &cli, [0.0, 0.0, 0.0], "s"));
        let mut failed = row(NOW - HOUR, "opus", &cli, [1.0, 1.0, 1.0], "s");
        failed.failed = true;
        t.add(&failed);
        t.add(&CacheRow { client: None, ..row(NOW - HOUR, "opus", &cli, [10.0, 30.0, 0.0], "s") });
        let r = t.report();
        assert_eq!(r["pairs"].as_array().unwrap().len(), 1);
        assert_eq!(r["pairs"][0]["client"], "unknown");
        assert_eq!(r["pairs"][0]["window"]["hitRate"], 0.75);
        assert_eq!(r["pairs"][0]["baseline"]["requests"], 0.0);
        assert!(r["pairs"][0]["baseline"]["hitRate"].is_null());
    }

    /// A sound week, then hours in which nothing was read from cache, then `after` sound hours.
    fn broken_tracker(after: i32) -> CacheTracker {
        let app = json!("Codex Desktop");
        let mut t = CacheTracker::new(NOW - 7.0 * 24.0 * HOUR, NOW);
        for h in 0..24 {
            let broken = (24 - after - 3..24 - after).contains(&h);
            for i in 0..60 {
                let at = NOW - f64::from(24 - h) * HOUR + f64::from(i) * 30_000.0;
                let tokens = if broken { [240_000.0, 10_000.0, 0.0] } else { [2.0, 240_000.0, 8_000.0] };
                t.add(&row(at, "opus", &app, tokens, "s"));
            }
        }
        t
    }

    #[test]
    fn hours_without_a_working_cache_are_listed_once_they_are_over() {
        let r = broken_tracker(5).report();
        let hours = r["brokenHours"].as_array().unwrap();
        assert_eq!(hours.len(), 3, "{hours:#?}");
        assert_eq!((&hours[0]["provider"], &hours[0]["hitRate"]), (&json!("claude"), &json!(0.04)));
        let doc = json!({ "cache": r });
        let read = broken_hours(Some(&doc));
        let first = ((NOW - 8.0 * HOUR) / HOUR).floor() as i64;
        assert_eq!(read["claude"], HashSet::from([first, first + 1, first + 2]));
        // Still broken: its use is what the work takes now.
        assert!(broken_tracker(0).report().get("brokenHours").is_none());
        assert!(broken_hours(None).is_empty());
    }

    #[test]
    fn a_provider_that_never_reads_much_from_cache_has_no_broken_hours() {
        let app = json!("app");
        let mut t = CacheTracker::new(NOW - 7.0 * 24.0 * HOUR, NOW);
        for i in 0..2000 {
            let at = NOW - 20.0 * HOUR + f64::from(i) * 36_000.0;
            let read = if (i / 100) % 2 == 0 { 80_000.0 } else { 40_000.0 };
            t.add(&row(at, "opus", &app, [2.0, read, 20_000.0], "s"));
        }
        assert!(t.report().get("brokenHours").is_none());
    }

    #[test]
    fn the_watch_tells_a_break_once_until_the_pair_is_sound_again() {
        let report = json!({ "cache": { "pairs": [
            { "provider": "claude", "client": "Codex Desktop", "model": "opus", "window": { "requests": 5000, "hitRate": 0.966 } },
            { "provider": "claude", "client": "helper", "model": "haiku", "window": { "requests": 5000, "hitRate": 0.05 } }
        ] } });
        let mut w = Watch::default();
        let send = |w: &mut Watch, from: f64, n: i32, model: &str, client: &str, input: f64, read: f64| {
            for i in 0..n {
                w.add(&json!({ "at": js::iso(from + f64::from(i) * 1000.0), "prov": "claude", "client": client, "model": model,
                    "ok": true, "in": input, "cr": read, "cw": 0 }));
            }
        };
        send(&mut w, NOW, 200, "opus", "Codex Desktop", 8_000.0, 240_000.0);
        assert!(w.check(Some(&report), NOW + 200_000.0).is_empty());
        // Half an hour on, a new proxy sends every prompt whole. Cold helpers are never told.
        let t = NOW + 30.0 * 60_000.0;
        send(&mut w, t, 49, "opus", "Codex Desktop", 240_000.0, 8_000.0);
        send(&mut w, t, 60, "haiku", "helper", 90_000.0, 0.0);
        assert!(w.check(Some(&report), t + 60_000.0).is_empty(), "too few to judge");
        send(&mut w, t + 50_000.0, 1, "opus", "Codex Desktop", 240_000.0, 8_000.0);
        assert!(w.check(None, t + 60_000.0).is_empty(), "nothing to compare with");
        let told = w.check(Some(&report), t + 60_000.0);
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!((told[0].model.as_str(), told[0].requests, told[0].usual), ("opus", 50.0, 0.966));
        assert!(told[0].hit_rate < 0.1);
        assert!(w.check(Some(&report), t + 65_000.0).is_empty(), "told once");
        // Sound for a while, then broken again: told again.
        let t = t + 30.0 * 60_000.0;
        send(&mut w, t, 60, "opus", "Codex Desktop", 8_000.0, 240_000.0);
        assert!(w.check(Some(&report), t + 60_000.0).is_empty());
        let t = t + 30.0 * 60_000.0;
        send(&mut w, t, 60, "opus", "Codex Desktop", 240_000.0, 8_000.0);
        assert_eq!(w.check(Some(&report), t + 60_000.0).len(), 1);
    }

    #[test]
    fn an_alert_is_new_only_when_the_report_before_did_not_have_it() {
        let alert = |model: &str| json!({ "provider": "claude", "client": "c", "model": model, "recent": { "hitRate": 0.5 } });
        let before = json!({ "cache": { "alerts": [alert("opus")] } });
        let report = json!({ "cache": { "alerts": [alert("opus"), alert("fable")] } });
        assert_eq!(new_alerts(Some(&before), &report), [&alert("fable")]);
        assert_eq!(new_alerts(None, &report).len(), 2);
    }
}
