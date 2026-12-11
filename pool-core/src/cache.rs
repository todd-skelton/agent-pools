//! Prompt-cache health: how much of each request's input the provider served from its prompt
//! cache, per provider and per client and model, over the value window and its last hours, and
//! which pairs have regressed. Built from the usage ledger's token counts (`in` uncached input,
//! `cr` cache reads, `cw` cache writes) in the value report's single pass over the rows.
//!
//! A regression is what this exists to catch: a change that moves or rewrites a prompt's
//! prefix leaves the provider writing the whole prompt again on every request, which costs
//! quota (on Claude, cache writes and output are what the quota tracks) without any error.
use std::collections::HashMap;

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
        json!({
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
        })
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
}
