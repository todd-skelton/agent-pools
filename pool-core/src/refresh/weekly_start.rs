//! Starting an idle Codex account's weekly window. Its clock does not run until first use, so an
//! account nobody uses after a reset renews later than it could. Routing sends the next new session
//! there (`routing::rank_new_sessions`); this sends one short request when none has come.
//!
//! Off unless [`Io::window_start_model`](super::Io::window_start_model) names a model. A window that
//! has not started reads 0% used with a reset that moves along with the clock, so two readings tell
//! it from one that has just started and still rounds to 0%. `state.windowStarts` has the attempts of
//! each account until its window is seen running.

use super::obj::{at, del, num, obj, put, str_at};
use super::{provider_name, Cycle, Failure, Io, Refresh};
use crate::js;
use crate::quota::is_main_window;
use crate::routing::NOT_STARTED_SLACK_MS;
use serde_json::{json, Map, Value};

pub const RESPONSES_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
const STATE: &str = "windowStarts";
/// Readings closer than this do not show whether the reset moves.
const MIN_APART_MS: f64 = 20_000.0;
/// How much further than the clock a floating reset may seem to move between two readings.
const JITTER_MS: f64 = 60_000.0;
const RETRY_MS: f64 = 10.0 * 60_000.0;
const MAX_RETRY_MS: f64 = 6.0 * 3_600_000.0;
/// The attempt that alerts the owner when it does not help either.
const ALERT_AT: u64 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clock {
    Floating,
    Running,
    /// These readings do not tell.
    Unknown,
}

/// Whether the main windows of a freshly read account have started, against its reading before.
pub fn clock(previous: Option<&Value>, a: &Value) -> Clock {
    let read_at = |a: &Value| js::date_parse_value(at(a, "usageUpdatedAt"));
    let now = read_at(a);
    if str_at(a, "provider") != Some("codex") || js::truthy(at(a, "usageStale")) || !now.is_finite() {
        return Clock::Unknown;
    }
    let mut seen = Clock::Unknown;
    for w in js::values(at(a, "quotaWindows")).into_iter().filter(|w| is_main_window(w)) {
        let number = |w: &Value, k: &str| js::finite(at(w, k));
        let (Some(used), Some(reset), Some(length)) = (number(w, "used"), number(w, "resetAt"), number(w, "durationSeconds")) else {
            return Clock::Unknown;
        };
        if used > 0.0 || reset - now < length * 1000.0 - NOT_STARTED_SLACK_MS {
            return Clock::Running;
        }
        let before = previous.and_then(|p| {
            let same = js::values(at(p, "quotaWindows")).into_iter()
                .find(|b| at(b, "id") == at(w, "id") && number(b, "durationSeconds") == Some(length))?;
            Some((now - read_at(p), reset - number(same, "resetAt")?))
        });
        let Some((apart, moved)) = before.filter(|(apart, _)| *apart >= MIN_APART_MS) else { return Clock::Unknown };
        if moved.abs() < apart / 2.0 {
            return Clock::Running;
        }
        // A larger jump is a reset between the readings: the next one tells.
        if moved < 0.0 || moved > apart + JITTER_MS {
            return Clock::Unknown;
        }
        seen = Clock::Floating;
    }
    seen
}

/// How long after attempt `n` the next one waits.
pub fn retry_ms(n: u64) -> f64 {
    (RETRY_MS * 2f64.powi(n.saturating_sub(1).min(30) as i32)).min(MAX_RETRY_MS)
}

fn body(model: &str) -> Value {
    json!({
        "model": model,
        "instructions": "Answer briefly, without tools.",
        "input": [{ "type": "message", "role": "user", "content": [{
            "type": "input_text", "text": "In about 150 words, explain how a weekly timer works.",
        }] }],
        "tools": [],
        "tool_choice": "auto",
        "parallel_tool_calls": false,
        "reasoning": { "effort": "low" },
        "store": false,
        "stream": true,
    })
}

/// Whether the stream says the model answered: a refusal can come with HTTP 200 too.
fn answered(stream: &Value) -> bool {
    let done = |e: Value| matches!(str_at(&e, "type"), Some("response.completed" | "response.incomplete"));
    stream.as_str().is_some_and(|s| {
        s.lines().filter_map(|l| l.strip_prefix("data:")).filter_map(|d| serde_json::from_str(d.trim()).ok()).any(done)
    })
}

async fn send<I: Io>(cycle: &Cycle<'_, I>, file: &Value, model: &str) -> Result<(), Failure> {
    let version = cycle.io.client_version("codex").await.unwrap_or_else(|| "0.0.0".into());
    let extra = Map::from_iter([
        ("Accept".to_string(), json!("text/event-stream")),
        ("OpenAI-Beta".to_string(), json!("responses=experimental")),
        ("Originator".to_string(), json!("codex_cli_rs")),
        ("User-Agent".to_string(), json!(format!("codex_cli_rs/{version}"))),
    ]);
    let stream = cycle.call(file, RESPONSES_URL, Some(&body(model)), extra).await?;
    if answered(&stream) { Ok(()) } else { Err(Failure::new("The model did not complete its answer")) }
}

impl Refresh {
    /// Sends what is due, `previous` being the accounts as the cycle before left them. Whether
    /// anything was sent, so that the next reading comes soon.
    pub(super) async fn start_windows<I: Io>(&self, state: &mut Value, io: &I, files: &[Value], previous: &[Value]) -> Result<bool, Failure> {
        let Some(model) = io.window_start_model() else { return Ok(false) };
        let now = io.now();
        let mut due = Vec::new();
        for a in js::values(at(state, "accounts")).into_iter().cloned().collect::<Vec<_>>() {
            let Some(id) = str_at(&a, "id").map(str::to_string) else { continue };
            let same = |x: &&Value| at(x, "id") == at(&a, "id") && at(x, "provider") == at(&a, "provider");
            let tried = at(state, STATE).and_then(|s| at(s, &id)).cloned();
            match clock(previous.iter().find(same), &a) {
                Clock::Running if tried.is_some() => {
                    if let Some(starts) = obj(state).get_mut(STATE) {
                        del(starts, &id);
                    }
                    let main = js::values(at(&a, "quotaWindows")).into_iter().find(|w| is_main_window(w));
                    let reset = main.and_then(|w| js::finite(at(w, "resetAt"))).map(js::iso);
                    io.event("window-started", json!({ "accountId": id, "resetAt": reset })).await?;
                }
                Clock::Floating if str_at(&a, "status") == Some("available") && str_at(&a, "routingStatus") == Some("ready") => {
                    let n = tried.as_ref().and_then(|t| t["attempts"].as_u64()).unwrap_or(0);
                    let last = js::date_parse_value(tried.as_ref().and_then(|t| at(t, "at")));
                    if n > 0 && now - last < retry_ms(n) {
                        continue;
                    }
                    let Some(file) = files.iter().find(same) else { continue };
                    due.push((id, js::to_string(at(&a, "email")), file, n + 1));
                }
                _ => {}
            }
        }
        if due.is_empty() {
            return Ok(false);
        }
        // Saved first, so that a service that stops here does not send again at once.
        for (id, _, _, n) in &due {
            let starts = obj(state).entry(STATE).or_insert_with(|| json!({}));
            put(starts, id, json!({ "at": js::iso(now), "attempts": num(*n as f64) }));
        }
        io.save(state).await?;
        let cycle = Cycle { io, refresh: self };
        let sent = futures_util::future::join_all(due.iter().map(|(_, _, file, _)| send(&cycle, file, &model))).await;
        for ((id, email, _, n), result) in due.iter().zip(sent) {
            let mut said = json!({ "accountId": id, "model": model, "attempt": n });
            let Err(e) = result else {
                io.event("window-start", said).await?;
                continue;
            };
            put(&mut said, "message", json!(e.message));
            io.event("window-start-error", said).await?;
            if *n == ALERT_AT {
                let name = provider_name("codex");
                Self::toast(io, &format!("Agent Pools: {name} week not started"), &format!("{email} is idle after its reset, and {n} requests to start its week failed: {}. Its next reset comes later until something uses it.", e.message)).await;
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WEEK: f64 = 604_800_000.0;
    const T: f64 = 1_798_000_000_000.0;

    fn reading(t: f64, used: f64, reset: f64) -> Value {
        json!({ "provider": "codex", "usageUpdatedAt": js::iso(t), "usageStale": false, "quotaWindows": [
            { "id": "codex:primary_window", "common": true, "durationSeconds": 604_800, "used": used, "resetAt": reset },
        ] })
    }

    #[test]
    fn only_a_reset_that_moves_with_the_clock_is_a_window_that_has_not_started() {
        let later = T + 120_000.0;
        let before = reading(T, 0.0, T + WEEK);
        let after = |used, reset| clock(Some(&before), &reading(later, used, reset));
        assert_eq!(after(0.0, later + WEEK), Clock::Floating);
        assert_eq!(after(0.0, later + WEEK - 3000.0), Clock::Floating, "read a little late");
        assert_eq!(after(0.0, T + WEEK), Clock::Running, "used, though it still rounds to 0%");
        assert_eq!(after(0.0, T + WEEK + 1000.0), Clock::Running, "a second's rounding");
        assert_eq!(after(1.0, later + WEEK), Clock::Running);
        assert_eq!(after(0.0, T + WEEK / 2.0), Clock::Running);
    }

    #[test]
    fn a_window_that_was_just_reset_or_read_waits_for_another_reading() {
        let fresh = reading(T, 0.0, T + WEEK);
        assert_eq!(clock(None, &fresh), Clock::Unknown);
        assert_eq!(clock(Some(&reading(T - 120_000.0, 40.0, T - 60_000.0)), &fresh), Clock::Unknown);
        assert_eq!(clock(Some(&reading(T - 5_000.0, 0.0, T - 5_000.0 + WEEK)), &fresh), Clock::Unknown);
        let mut stale = fresh.clone();
        stale["usageStale"] = json!(true);
        assert_eq!(clock(Some(&reading(T - 120_000.0, 0.0, T - 120_000.0 + WEEK)), &stale), Clock::Unknown);
    }

    #[test]
    fn an_answer_counts_only_when_the_model_finished_it() {
        assert!(answered(&json!("event: response.completed\ndata: {\"type\":\"response.completed\"}\n\n")));
        assert!(!answered(&json!("data: {\"type\":\"response.failed\"}\n\n")));
        assert!(!answered(&json!("data: {\"type\":\"response.output_text.delta\",\"delta\":\"response.completed\"}\n\n")));
        assert!(!answered(&json!({ "type": "response.completed" })));
    }

    #[test]
    fn retries_slow_down_to_every_six_hours() {
        assert_eq!([1, 2, 3, 6, 7, 90].map(|n| retry_ms(n) / 60_000.0), [10.0, 20.0, 40.0, 320.0, 360.0, 360.0]);
    }
}
