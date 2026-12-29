//! The refresh cycle against Agent Pools' own: each scenario in
//! golden/outputs/refresh/traces.json (recorded from the retired JavaScript's cycle) runs through the port with a
//! fake proxy that answers as the JavaScript harness's did, and every cycle's result, proxy
//! calls, events, samples, toasts, saves, hook calls and final state must match.
//!
//! Accounts are read concurrently on both sides, so calls and events are compared as multisets;
//! everything else is compared in order.

use pool_core::js;
use pool_core::refresh::{migrate_state, CyclePolicy, Failure, ForecastInput, Io, Options, Refresh};
use pool_core::resets::{reset_policies, ResetPolicy};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Mutex;

fn traces() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../golden/outputs/refresh/traces.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("golden/outputs/refresh/traces.json")).unwrap()
}

#[derive(Default)]
struct Trace {
    calls: Vec<Value>,
    events: Vec<Value>,
    samples: Vec<Value>,
    toasts: Vec<Value>,
    saves: Vec<Value>,
    hooks: Vec<Value>,
}

struct Fake {
    clock: Mutex<f64>,
    files: Mutex<Value>,
    routes: Mutex<Map<String, Value>>,
    counts: Mutex<HashMap<String, usize>>,
    hooks: Mutex<Map<String, Value>>,
    trace: Mutex<Trace>,
    uuids: Mutex<u64>,
    config: Value,
    versions: Value,
    org: Option<String>,
}

fn at<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    v.as_object().and_then(|m| m.get(k))
}

fn central_offset_minutes(ms: f64) -> f64 {
    // US Central: CDT from the second Sunday in March 2:00 CST to the first Sunday in November 2:00 CDT.
    let day = 86_400_000.0;
    let (year, _, _) = js::civil_from_days((ms / day).floor() as i64);
    let nth_sunday = |month: i64, n: i64| {
        let mut d = 1;
        loop {
            let days = days_from_civil(year, month, d);
            if (days + 4).rem_euclid(7) == 0 {
                return (days + 7 * (n - 1)) as f64 * day;
            }
            d += 1;
        }
    };
    let start = nth_sunday(3, 2) + 8.0 * 3_600_000.0;
    let end = nth_sunday(11, 1) + 7.0 * 3_600_000.0;
    if ms >= start && ms < end { -300.0 } else { -360.0 }
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

enum Reply {
    Value(Value),
    Fail(Failure),
    Hang,
}

impl Fake {
    fn reply(&self, key: &str, r: &Value) -> Value {
        if let Some(Value::Array(seq)) = at(r, "$seq") {
            let mut counts = self.counts.lock().unwrap();
            let i = counts.entry(key.to_string()).or_insert(0);
            *i += 1;
            return seq[(*i).min(seq.len()) - 1].clone();
        }
        r.clone()
    }

    fn answer(&self, endpoint: &str, body: Option<&Value>) -> Reply {
        let routes = self.routes.lock().unwrap().clone();
        let throw = |r: &Value| {
            at(r, "$throw").map(|t| {
                let message = at(t, "message").and_then(Value::as_str).unwrap_or_default().to_string();
                match at(t, "status").and_then(Value::as_u64) {
                    Some(s) => Failure::with_status(message, s as u16),
                    None => Failure::new(message),
                }
            })
        };
        if let Some(special) = routes.get(&format!("mgmt:{endpoint}")) {
            let r = self.reply(&format!("mgmt:{endpoint}"), special);
            return match throw(&r) {
                Some(f) => Reply::Fail(f),
                None => Reply::Value(r),
            };
        }
        match endpoint {
            "auth-files" => return Reply::Value(json!({ "files": self.files.lock().unwrap().clone() })),
            "auth-files/fields" | "recover-quota" => return Reply::Value(json!({ "changed": false, "routing": {} })),
            "api-call" => {}
            other => return Reply::Fail(Failure::new(format!("unexpected endpoint {other}"))),
        }
        let body = body.unwrap();
        let index = js::to_string(at(body, "auth_index"));
        let url = js::to_string(at(body, "url"));
        let indexed = format!("{index} {url}");
        let key = if routes.contains_key(&indexed) { indexed } else { url.clone() };
        let Some(r) = routes.get(&key) else {
            return Reply::Fail(Failure::new(format!("no route for {index} {url}")));
        };
        let r = self.reply(&key, r);
        if at(&r, "$hang").is_some() {
            return Reply::Hang;
        }
        if let Some(f) = throw(&r) {
            return Reply::Fail(f);
        }
        if r.as_object().is_some_and(|m| m.contains_key("status_code")) {
            return Reply::Value(r);
        }
        Reply::Value(json!({ "status_code": 200, "body": js::stringify(&r) }))
    }

    fn hook(&self, name: &str) -> Option<Value> {
        self.hooks.lock().unwrap().get(name).cloned()
    }
}

impl Io for Fake {
    fn plan_weights(&self) -> Option<Value> { self.hook("planWeights") }
    fn window_start_model(&self) -> Option<String> { self.hook("windowStartModel").and_then(|m| m.as_str().map(str::to_string)) }
    fn now(&self) -> f64 {
        *self.clock.lock().unwrap()
    }

    fn management(&self, endpoint: &str, body: Option<&Value>, method: Option<&str>) -> impl Future<Output = Result<Value, Failure>> + Send {
        let mut call = Map::new();
        call.insert("endpoint".into(), json!(endpoint));
        if let Some(b) = body {
            call.insert("body".into(), b.clone());
        }
        if let Some(m) = method {
            call.insert("method".into(), json!(m));
        }
        self.trace.lock().unwrap().calls.push(Value::Object(call));
        let reply = self.answer(endpoint, body);
        async move {
            match reply {
                Reply::Value(v) => Ok(v),
                Reply::Fail(f) => Err(f),
                Reply::Hang => futures_pending().await,
            }
        }
    }

    fn event(&self, kind: &str, details: Value) -> impl Future<Output = Result<(), Failure>> + Send {
        let mut e = Map::new();
        e.insert("type".into(), json!(kind));
        e.extend(details.as_object().cloned().unwrap_or_default());
        self.trace.lock().unwrap().events.push(Value::Object(e));
        async { Ok(()) }
    }

    fn sample(&self, kind: &str, details: Value) -> impl Future<Output = Result<(), Failure>> + Send {
        let mut e = Map::new();
        e.insert("type".into(), json!(kind));
        e.extend(details.as_object().cloned().unwrap_or_default());
        self.trace.lock().unwrap().samples.push(Value::Object(e));
        async { Ok(()) }
    }

    fn save(&self, state: &Value) -> impl Future<Output = Result<(), Failure>> + Send {
        self.trace.lock().unwrap().saves.push(state.clone());
        async { Ok(()) }
    }

    fn toast(&self, title: &str, body: &str) -> impl Future<Output = Result<(), Failure>> + Send {
        self.trace.lock().unwrap().toasts.push(json!({ "title": title, "body": body }));
        async { Ok(()) }
    }

    fn load_policies(&self) -> impl Future<Output = Vec<ResetPolicy>> + Send {
        let p = reset_policies(&self.config);
        async move { p }
    }

    fn auth_file(&self, file: &Value) -> impl Future<Output = Option<Value>> + Send {
        let v = (at(file, "provider").and_then(Value::as_str) == Some("claude"))
            .then(|| self.org.clone().map(|o| json!({ "organization_uuid": o })))
            .flatten();
        async move { v }
    }

    fn client_version(&self, provider: &str) -> impl Future<Output = Option<String>> + Send {
        let v = at(&self.versions, provider).and_then(Value::as_str).map(str::to_string);
        async move { v }
    }

    async fn sleep(&self, _ms: f64) {}

    fn timer(&self, ms: f64) -> impl Future<Output = ()> + Send {
        tokio::time::sleep(std::time::Duration::from_millis(ms as u64))
    }

    fn random_uuid(&self) -> String {
        let mut n = self.uuids.lock().unwrap();
        *n += 1;
        format!("00000000-0000-4000-8000-{:012}", *n)
    }

    fn local_offset_minutes(&self, ms: f64) -> f64 {
        central_offset_minutes(ms)
    }

    fn forecast(&self, input: ForecastInput<'_>) -> impl Future<Output = Option<Result<Option<Value>, Failure>>> + Send {
        let result = self.hook("forecast").map(|h| {
            let policies: Map<String, Value> = input.reset_policies.iter().map(|p| (p.reset.provider.clone(), p.to_value())).collect();
            self.trace.lock().unwrap().hooks.push(json!({
                "hook": "forecast", "accounts": input.accounts, "newSamples": input.new_samples,
                "resetPolicies": policies, "resetAutomation": input.reset_automation,
            }));
            match at(&h, "throw") {
                Some(m) => Err(Failure::new(js::to_string(Some(m)))),
                None => Ok(at(&h, "doc").filter(|d| !d.is_null()).cloned()),
            }
        });
        async move { result }
    }

    fn credit_plan(&self, _accounts: &[Value], policy: &CyclePolicy, now: f64) -> Option<Result<Option<HashSet<String>>, Failure>> {
        let h = self.hook("creditPlan")?;
        self.trace.lock().unwrap().hooks.push(json!({ "hook": "creditPlan", "provider": policy.reset.provider, "now": now }));
        Some(match at(&h, "throw") {
            Some(m) => Err(Failure::new(js::to_string(Some(m)))),
            None => Ok(at(&h, "ids").and_then(Value::as_array).map(|ids| ids.iter().map(|i| js::to_string(Some(i))).collect())),
        })
    }

    fn refill_demand(&self, policy: &ResetPolicy, now: f64) -> Option<Result<Option<Value>, Failure>> {
        let h = self.hook("refillDemand")?;
        self.trace.lock().unwrap().hooks.push(json!({ "hook": "refillDemand", "provider": policy.provider, "now": now }));
        Some(match at(&h, "throw") {
            Some(m) => Err(Failure::new(js::to_string(Some(m)))),
            None => Ok(at(&h, "value").filter(|v| !v.is_null()).cloned()),
        })
    }

    fn drain_first(&self, provider: &str, now: f64) -> Option<Result<Option<HashMap<String, f64>>, Failure>> {
        let h = self.hook("drainFirst")?;
        self.trace.lock().unwrap().hooks.push(json!({ "hook": "drainFirst", "provider": provider, "now": now }));
        Some(match at(&h, "throw") {
            Some(m) => Err(Failure::new(js::to_string(Some(m)))),
            None => Ok(at(&h, "byProvider").and_then(|b| at(b, provider)).and_then(Value::as_object).map(|m| {
                m.iter().map(|(k, v)| (k.clone(), v.as_f64().unwrap_or(f64::NAN))).collect()
            })),
        })
    }
}

async fn futures_pending<T>() -> T {
    std::future::pending().await
}

/// Keys sorted, numbers as JavaScript writes them, so two documents compare by content.
fn canonical(v: &Value) -> Value {
    match v {
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.is_finite() && f.fract() == 0.0 && f.abs() < 9e15 => json!(f as i64),
            Some(f) => json!(f),
            None => v.clone(),
        },
        Value::Array(a) => Value::Array(a.iter().map(canonical).collect()),
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            Value::Object(keys.into_iter().map(|k| (k.clone(), canonical(&m[k]))).collect())
        }
        v => v.clone(),
    }
}

fn texts(vs: &[Value]) -> Vec<String> {
    vs.iter().map(|v| canonical(v).to_string()).collect()
}

#[tokio::test]
async fn refresh_installs_and_withdraws_the_refill_preference_without_redeeming() {
    use pool_core::refresh::adapters::CLAUDE_USAGE_URL;
    let doc = traces();
    let fixture = &doc["traces"].as_array().unwrap().iter().find(|t| t["name"] == "claude-weekly-out-claims-one-reset").unwrap()["scenario"];
    let mut files = fixture["files"].clone();
    for f in files.as_array_mut().unwrap() { f["pool_refill_route"] = Value::Null; }
    let mut routes = fixture["routes"].as_object().unwrap().clone();
    let usage = routes.get_mut(CLAUDE_USAGE_URL).unwrap();
    for w in usage["limits"].as_array_mut().unwrap() { w["percent"] = json!(20); }
    usage["seven_day"]["utilization"] = json!(20);
    usage["five_hour"]["utilization"] = json!(20);
    let grant = &mut usage["cedar_ember"]["grants"][0];
    grant["clears"] = json!(["five_hour","seven_day_overage_included"]);
    grant["percent_used"] = json!({"seven_day":20,"seven_day_overage_included":20});
    let fake = Fake {
        clock: Mutex::new(doc["t0"].as_f64().unwrap()), files: Mutex::new(files),
        routes: Mutex::new(routes), counts: Default::default(), hooks: Default::default(), trace: Default::default(),
        uuids: Default::default(), config: json!({"resetPolicy":{"claude":{"otherModelBudgetPercent":{"fixture-launch-grant":50}}}}),
        versions: json!({}), org: Some("a0b1c2d3-e4f5-4a6b-8c7d-9e0f1a2b3c4d".into()),
    };
    let mut state = json!({"accounts":[], "resetAutomation":false});
    migrate_state(&mut state);
    let mut refresh = Refresh::new(Default::default(), &state);
    refresh.refresh(&mut state, &fake).await;
    let patch = |calls: &[Value]| calls.iter().find(|c| c["endpoint"] == "auth-files/fields" && c["body"].get("pool_refill_route").is_some()).map(|c| c["body"].clone());
    let body = patch(&fake.trace.lock().unwrap().calls).expect("preference PATCH for a ready holder");
    assert_eq!(body["pool_refill_route"]["family"], "fable");
    assert_eq!(body["pool_refill_route"]["allowOther"], true);
    let mut files = fake.files.lock().unwrap();
    let file = files.as_array_mut().unwrap().iter_mut().find(|f| f["name"] == body["name"]).unwrap();
    file["pool_refill_route"] = body["pool_refill_route"].clone();
    drop(files);
    *fake.clock.lock().unwrap() += 60_000.0;
    fake.trace.lock().unwrap().calls.clear();
    refresh.refresh(&mut state, &fake).await;
    assert!(!fake.trace.lock().unwrap().calls.iter().any(|c| c["body"]["name"] == body["name"] && c["body"].get("pool_refill_route").is_some()));
    fake.routes.lock().unwrap()[CLAUDE_USAGE_URL]["cedar_ember"]["grants"] = json!([]);
    fake.trace.lock().unwrap().calls.clear();
    refresh.refresh(&mut state, &fake).await;
    let trace = fake.trace.lock().unwrap();
    assert_eq!(patch(&trace.calls).unwrap()["pool_refill_route"], Value::Null);
    assert!(!trace.calls.iter().any(|c| c["body"]["url"].as_str().is_some_and(|u| u.ends_with("/reset_rate_limits"))));
}

#[tokio::test]
async fn usage_backoff_pauses_a_rate_limited_account_and_honors_retry_after() {
    use pool_core::refresh::{adapters::CLAUDE_USAGE_URL, UsageBackoff};
    let doc = traces();
    let fixture = &doc["traces"].as_array().unwrap().iter().find(|t| t["name"] == "reauth-episode").unwrap()["scenario"];
    let mut files = fixture["files"].clone();
    for f in files.as_array_mut().unwrap() { f.as_object_mut().unwrap().remove("refresh_error"); }
    let limited = format!("claude-idx-3 {CLAUDE_USAGE_URL}");
    let t0 = doc["t0"].as_f64().unwrap();
    let fake = Fake {
        clock: Mutex::new(t0), files: Mutex::new(files),
        routes: Mutex::new(fixture["routes"].as_object().unwrap().clone()), counts: Default::default(), hooks: Default::default(),
        trace: Default::default(), uuids: Default::default(), config: json!({}), versions: json!({}), org: None,
    };
    let mut state = json!({"accounts":[], "resetAutomation":false});
    migrate_state(&mut state);
    let backoff = UsageBackoff::default();
    let mut refresh = Refresh::new(Options { usage_backoff: Some(backoff), ..Default::default() }, &state);
    let minute = 60_000.0;
    // Runs a cycle `advance` ms later: read counts, account 3's error and its pause deadline.
    let mut cycle = async |advance: f64| {
        *fake.clock.lock().unwrap() += advance;
        fake.trace.lock().unwrap().calls.clear();
        refresh.refresh(&mut state, &fake).await;
        let reads = |index: &str| fake.trace.lock().unwrap().calls.iter()
            .filter(|c| c["body"]["url"] == CLAUDE_USAGE_URL && c["body"]["auth_index"] == index).count();
        let account = state["accounts"].as_array().unwrap().iter().find(|a| a["id"] == "claude-3.json").unwrap();
        (reads("claude-idx-1"), reads("claude-idx-3"), account["error"].as_str().map(str::to_string), account["usageReadPausedUntil"].clone())
    };
    let iso = |ms: f64| js::iso(ms);

    let limited_429 = |duration: &str, asked: &str| format!("Account provider returned HTTP 429 ({asked}); usage reads paused for {duration}");
    let retry_after = |seconds: &str| json!({"status_code":429, "header":{"Retry-After":[seconds]}, "body":"{}"});

    // No Retry-After: the backoff's first pause.
    let (other_reads, reads, error, deadline) = cycle(0.0).await;
    assert_eq!((other_reads, reads), (1, 1));
    assert_eq!(error.unwrap(), limited_429("5m", "no Retry-After"));
    assert_eq!(deadline, iso(t0 + 5.0 * minute));

    // Inside the pause: account 3 is not read and fails as paused; the others are read as usual.
    let (other_reads, reads, error, deadline) = cycle(2.0 * minute).await;
    assert_eq!((other_reads, reads), (1, 0));
    assert_eq!(error.unwrap(), "Usage reads paused after HTTP 429 (x1); 3m remaining");
    assert_eq!(deadline, iso(t0 + 5.0 * minute));

    // After it, a second 429 in a row doubles the pause.
    let (other_reads, reads, error, _) = cycle(4.0 * minute).await;
    assert_eq!((other_reads, reads), (1, 1));
    assert_eq!(error.unwrap(), limited_429("10m", "no Retry-After"));

    // A positive Retry-After decides the pause.
    fake.routes.lock().unwrap().insert(limited.clone(), retry_after("3600"));
    let (other_reads, reads, error, _) = cycle(11.0 * minute).await;
    assert_eq!((other_reads, reads), (1, 1));
    assert_eq!(error.unwrap(), limited_429("1h", "Retry-After 3600 s"));
    let (other_reads, reads, _, _) = cycle(30.0 * minute).await;
    assert_eq!((other_reads, reads), (1, 0));

    // A successful read ends the backoff: the account is read every cycle again.
    fake.routes.lock().unwrap().shift_remove(&limited);
    let (other_reads, reads, error, deadline) = cycle(31.0 * minute).await;
    assert_eq!((other_reads, reads, error, deadline), (1, 1, None, Value::Null));

    // A Retry-After shorter than the backoff is honored too.
    fake.routes.lock().unwrap().insert(limited.clone(), retry_after("60"));
    let (other_reads, reads, error, _) = cycle(2.0 * minute).await;
    assert_eq!((other_reads, reads), (1, 1));
    assert_eq!(error.unwrap(), limited_429("1m", "Retry-After 60 s"), "strikes start over");

    // `retry-after: 0` says nothing: the backoff applies, the second strike's 10 minutes.
    fake.routes.lock().unwrap().insert(limited.clone(), retry_after("0"));
    let (other_reads, reads, error, _) = cycle(2.0 * minute).await;
    assert_eq!((other_reads, reads), (1, 1));
    assert_eq!(error.unwrap(), limited_429("10m", "Retry-After 0 s"));
}

#[test]
fn usage_backoff_prefers_retry_after_and_doubles_to_its_cap_without_one() {
    use pool_core::refresh::UsageBackoff;
    let b = UsageBackoff::default();
    let minutes = |ms: f64| ms / 60_000.0;
    assert_eq!([1, 2, 3, 4, 5, 40].map(|s| minutes(b.delay_ms(s, None))), [5.0, 10.0, 20.0, 30.0, 30.0, 30.0]);
    assert_eq!(minutes(b.delay_ms(4, Some(60_000.0))), 1.0, "a positive Retry-After is honored as sent");
    assert_eq!(minutes(b.delay_ms(1, Some(90.0 * 60_000.0))), 90.0);
    assert_eq!(minutes(b.delay_ms(1, Some(1e12))), 360.0, "Retry-After is capped");
    assert_eq!(minutes(b.delay_ms(2, Some(0.0))), 10.0, "retry-after: 0 falls back to the backoff");
    assert_eq!(minutes(b.delay_ms(1, Some(f64::NAN))), 5.0);
}

#[tokio::test]
async fn claude_subscription_denial_flags_the_account_without_retrying_or_claiming_a_payment_failure() {
    use pool_core::refresh::{
        account::{CLAUDE_OAUTH_HINT, CLAUDE_OAUTH_ISSUE},
        adapters::CLAUDE_USAGE_URL,
    };
    let doc = traces();
    let fixture = &doc["traces"].as_array().unwrap().iter().find(|t| t["name"] == "reauth-episode").unwrap()["scenario"];
    let fake = Fake {
        clock: Mutex::new(doc["t0"].as_f64().unwrap()), files: Mutex::new(fixture["files"].clone()),
        routes: Mutex::new(fixture["routes"].as_object().unwrap().clone()), counts: Default::default(),
        hooks: Default::default(), trace: Default::default(), uuids: Default::default(),
        config: json!({}), versions: json!({}), org: None,
    };
    let denied = json!({"error":{"type":"permission_error","message":"OAuth authentication is currently not allowed for this organization.","details":{"error_code":"oauth_not_allowed_for_organization"}},"request_id":"private-test-id"}).to_string();
    let usage = format!("claude-idx-3 {CLAUDE_USAGE_URL}");
    let account = |state: &Value| state["accounts"].as_array().unwrap().iter().find(|a| a["id"] == "claude-3.json").unwrap().clone();
    let mut state = json!({"accounts":[], "resetAutomation":false});
    migrate_state(&mut state);
    let mut refresh = Refresh::new(Default::default(), &state);
    // The denial is non-transient and sanitized when received from the usage endpoint.
    fake.routes.lock().unwrap().insert(usage.clone(), json!({"status_code":403, "body":denied}));
    refresh.refresh(&mut state, &fake).await;
    assert_eq!(account(&state)["error"], CLAUDE_OAUTH_HINT);
    assert_eq!(account(&state)["errorTransient"], false);
    assert_eq!(account(&state)["accountAccessIssue"], CLAUDE_OAUTH_ISSUE);
    assert!(account(&state)["usageReadPausedUntil"].is_null());
    let reads = || fake.trace.lock().unwrap().calls.iter().filter(|c| {
        c["body"]["url"] == CLAUDE_USAGE_URL && c["body"]["auth_index"] == "claude-idx-3"
    }).count();
    assert_eq!(reads(), 1);
    // Successful usage does not suppress an explicit inference denial in the proxy status.
    fake.routes.lock().unwrap().shift_remove(&usage);
    let set_routing_message = |message: &str| {
        let mut files = fake.files.lock().unwrap();
        let file = files.as_array_mut().unwrap().iter_mut().find(|f| f["id"] == "claude-3.json").unwrap();
        file["status_message"] = json!(message);
    };
    set_routing_message(&denied);
    refresh.refresh(&mut state, &fake).await;
    assert!(account(&state)["error"].is_null());
    assert_eq!(account(&state)["accountAccessIssue"], CLAUDE_OAUTH_ISSUE);
    let events = fake.trace.lock().unwrap().events.clone();
    assert_eq!(events.iter().filter(|e| e.to_string().contains("account-access-issue")).count(), 1);
    assert!(!events.iter().any(|e| e.to_string().contains("private-test-id")));

    // Generic 403s and the proxy's generic payment label neither assert billing nor keep the warning.
    set_routing_message("payment_required");
    fake.routes.lock().unwrap().insert(usage, json!({"status_code":403, "body":{"error":{"message":"Forbidden"}}}));
    refresh.refresh(&mut state, &fake).await;
    assert_eq!(account(&state)["error"], "Account provider returned HTTP 403");
    assert!(account(&state)["accountAccessIssue"].is_null());
}

#[tokio::test]
async fn manual_refills_use_only_the_confirmed_offer_and_journal_once() {
    use pool_core::refresh::{adapters::CLAUDE_USAGE_URL, manual::{Refill, Scope}};
    let doc = traces();
    let fixture = &doc["traces"].as_array().unwrap().iter().find(|t| t["name"] == "claude-weekly-out-claims-one-reset").unwrap()["scenario"];
    for scope in [Scope::Full, Scope::Model] {
        let mut routes = fixture["routes"].as_object().unwrap().clone();
        let usage = routes.get_mut(CLAUDE_USAGE_URL).unwrap();
        if scope == Scope::Model {
            usage["cedar_ember"]["grants"][0]["clears"] = json!(["seven_day_overage_included"]);
        }
        let claim_url = routes.keys().find(|k| k.ends_with("/reset_rate_limits")).unwrap().clone();
        let fake = Fake {
            clock: Mutex::new(doc["t0"].as_f64().unwrap()), files: Mutex::new(fixture["files"].clone()),
            routes: Mutex::new(routes), counts: Default::default(), hooks: Default::default(), trace: Default::default(),
            uuids: Default::default(), config: json!({}), versions: json!({"claude":"1.0.0"}),
            org: Some("a0b1c2d3-e4f5-4a6b-8c7d-9e0f1a2b3c4d".into()),
        };
        let mut state = json!({"accounts":[], "resetAutomation":false});
        migrate_state(&mut state);
        let mut refresh = Refresh::new(Default::default(), &state);
        refresh.refresh(&mut state, &fake).await;
        let make_request = |state: &Value| Refill {
            account: "claude-2.json".into(), grant: "fixture-launch-grant".into(), scope,
            observed: state["accounts"][1]["creditsUpdatedAt"].as_str().unwrap().into(), request_id: "manual-test-id".into(),
        };
        let req = make_request(&state);
        assert!(req.confirmed_in(&state, fake.now()));
        let other_scope = Refill { scope: if scope == Scope::Full { Scope::Model } else { Scope::Full }, ..make_request(&state) };
        assert!(!other_scope.confirmed_in(&state, fake.now()));
        assert!(!req.confirmed_in(&state, fake.now() + 300_001.0));

        // Same saved offer, but Anthropic stops offering it before the claim.
        fake.routes.lock().unwrap()[CLAUDE_USAGE_URL]["cedar_ember"]["next_grant_id"] = json!("replacement");
        refresh.refresh_with_refill(&mut state, &fake, Some(&req)).await;
        assert!(req.result(&state).starts_with("Not submitted"));
        fake.routes.lock().unwrap()[CLAUDE_USAGE_URL]["cedar_ember"]["next_grant_id"] = json!("fixture-launch-grant");
        refresh.refresh(&mut state, &fake).await;
        let req = make_request(&state);
        *fake.clock.lock().unwrap() += 1000.0;
        let uncertain = scope == Scope::Model;
        let reply = if uncertain { json!({"reason":"reset_unconfirmed"}) } else { json!({"result":"reset"}) };
        fake.routes.lock().unwrap().insert(claim_url.clone(), reply);
        refresh.refresh_with_refill(&mut state, &fake, Some(&req)).await;
        if uncertain {
            assert!(req.result(&state).starts_with("Outcome not confirmed"));
            assert!(!req.confirmed_in(&state, fake.now()), "an uncertain claim holds the slot");
            fake.routes.lock().unwrap().insert(claim_url.clone(), json!({"result":"reset"}));
            refresh.refresh(&mut state, &fake).await;
        }
        assert_eq!(req.result(&state), "Provider confirmed the refill.");
        assert_eq!(state["resets"]["claude"]["last"]["trigger"], "manual");
        assert_eq!(state["resetAutomation"], false);
        refresh.refresh_with_refill(&mut state, &fake, Some(&req)).await;
        let trace = fake.trace.lock().unwrap();
        let sends: Vec<_> = trace.calls.iter().filter(|c| c["body"]["url"] == claim_url).collect();
        assert_eq!(sends.len(), if uncertain { 2 } else { 1 }, "only the uncertain send is retried");
        for call in sends {
            assert_eq!(call["body"]["auth_index"], "claude-idx-2");
            let body: Value = serde_json::from_str(call["body"]["data"].as_str().unwrap()).unwrap();
            assert_eq!(body, json!({"program":"cedar_ember","grant_id":req.grant,"request_id":req.request_id}));
        }
        assert!(trace.saves.iter().any(|s| s["resets"]["claude"]["pending"]["requestId"] == req.request_id));
    }
}

#[tokio::test]
async fn manual_plan_refresh_bypasses_both_cache_intervals_for_one_account() {
    let doc = traces();
    let fixture = &doc["traces"].as_array().unwrap().iter().find(|t| t["name"] == "plan-reads").unwrap()["scenario"];
    let fake = Fake {
        clock: Mutex::new(doc["t0"].as_f64().unwrap()), files: Mutex::new(fixture["files"].clone()),
        routes: Mutex::new(fixture["routes"].as_object().unwrap().clone()), counts: Default::default(),
        hooks: Default::default(), trace: Default::default(), uuids: Default::default(),
        config: json!({}), versions: fixture["versions"].clone(), org: None,
    };
    fake.hooks.lock().unwrap().insert("planWeights".into(), json!({"codex:pro":18}));
    let mut state = json!({"accounts":[], "resetAutomation":false});
    migrate_state(&mut state);
    let mut refresh = Refresh::new(Options { read_plans: true, ..Default::default() }, &state);
    refresh.refresh(&mut state, &fake).await;
    let original = state["accounts"].as_array().unwrap().clone();
    let id = original[1]["id"].as_str().unwrap();
    let force = HashSet::from([id.to_owned()]);
    assert_eq!(original[1]["plan"]["plan"], "prolite");
    assert_eq!(original[1]["weeklyPlanWeight"]["weight"], 10.0);
    let url = fake.routes.lock().unwrap().iter().find(|(_, v)| v["plan_type"] == "prolite").unwrap().0.clone();
    fake.routes.lock().unwrap().insert(url.clone(), json!({"status_code":403,"body":"{}"}));
    *fake.clock.lock().unwrap() += 1_000.0;
    refresh.refresh_with_requests(&mut state, &fake, None, &force).await;
    let account = &state["accounts"][1];
    assert!(account["planError"].is_string(), "the forced provider read failed");
    assert_eq!(account["plan"], original[1]["plan"], "keep the last successful read");
    assert_eq!(account["weeklyPlanWeight"], original[1]["weeklyPlanWeight"]);
    assert_eq!(account["planCheckedAt"], js::iso(fake.now()));
    fake.routes.lock().unwrap().insert(url, json!({"plan_type":"pro","billing_period":"monthly","billing_currency":"USD"}));
    *fake.clock.lock().unwrap() += 1_000.0;
    refresh.refresh(&mut state, &fake).await;
    assert!(state["accounts"][1]["planError"].is_string(), "ordinary refresh honors retry backoff");
    refresh.refresh_with_requests(&mut state, &fake, None, &force).await;
    let accounts = state["accounts"].as_array().unwrap();
    assert_eq!(accounts[1]["plan"]["label"], "ChatGPT Pro 200");
    assert_eq!(accounts[1]["weeklyPlanWeight"]["weight"], 18.0);
    assert_eq!(accounts[1]["plan"]["price"]["usdPerMonth"], 200);
    assert_eq!(accounts[1]["plan"]["readAt"], js::iso(fake.now()));
    assert!(accounts[1].get("planError").is_none());
    for (new, old) in accounts.iter().zip(&original).filter(|(a, _)| a["id"] != id) {
        assert_eq!(new["planCheckedAt"], old["planCheckedAt"], "other plan reads stay cached");
    }
    assert_eq!(fake.trace.lock().unwrap().saves.last().unwrap()["accounts"][1]["plan"], accounts[1]["plan"]);
    // An ordinary poll also rechecks billing when usage reports a different tier.
    // A coarse hint alone must not become the account's weight.
    let mut routes = fake.routes.lock().unwrap();
    let usage = routes.values_mut().find(|v| v.get("rate_limit").is_some()).unwrap();
    usage["plan_type"] = json!("changed-hint");
    let subscription = routes.iter_mut().find(|(k, _)| k.ends_with("subscriptions?account_id=acct-2")).unwrap().1;
    subscription["plan_type"] = json!("plus");
    drop(routes);
    *fake.clock.lock().unwrap() += 1_000.0;
    refresh.refresh(&mut state, &fake).await;
    assert_eq!(state["accounts"][1]["weeklyPlanWeight"]["plan"], "plus");
    assert_eq!(state["accounts"][1]["weeklyPlanWeight"]["weight"], 1.0);
}

#[tokio::test]
async fn an_idle_codex_week_is_started_once_and_only_when_asked_for() {
    use pool_core::refresh::{adapters::CODEX_USAGE_URL, weekly_start::RESPONSES_URL};
    const WEEK: f64 = 604_800_000.0;
    let doc = traces();
    let fixture = &doc["traces"].as_array().unwrap().iter().find(|t| t["name"] == "plan-reads").unwrap()["scenario"];
    let t0 = doc["t0"].as_f64().unwrap();
    // The first account idles; the others are in use.
    let files = fixture["files"].clone();
    let codex: Vec<String> = files.as_array().unwrap().iter().filter(|f| f["provider"] == "codex")
        .map(|f| f["auth_index"].as_str().unwrap().to_string()).collect();
    let idle = codex[0].clone();
    let fake = Fake {
        clock: Mutex::new(t0), files: Mutex::new(files),
        routes: Mutex::new(fixture["routes"].as_object().unwrap().clone()), counts: Default::default(), hooks: Default::default(),
        trace: Default::default(), uuids: Default::default(), config: json!({}), versions: json!({ "codex": "0.180.0" }), org: None,
    };
    let usage = |used: f64, reset: f64| json!({ "rate_limit": { "allowed": true, "limit_reached": false, "primary_window": {
        "used_percent": used, "limit_window_seconds": 604_800, "reset_at": (reset / 1000.0).floor(),
    } } });
    let route = |key: String, value: Value| { fake.routes.lock().unwrap().insert(key, value); };
    for index in &codex[1..] {
        route(format!("{index} {CODEX_USAGE_URL}"), usage(30.0, t0 + WEEK / 2.0));
    }
    route(RESPONSES_URL.into(), json!({ "status_code": 200, "body": "data: {\"type\":\"response.completed\"}\n\n" }));
    let mut state = json!({ "accounts": [], "resetAutomation": false });
    migrate_state(&mut state);
    let mut refresh = Refresh::new(Options::default(), &state);
    // A cycle `minutes` later, the idle account's week ending at `reset` (`None`: it floats).
    let mut cycle = async |minutes: f64, reset: Option<f64>| {
        *fake.clock.lock().unwrap() += minutes * 60_000.0;
        let now = fake.now();
        route(format!("{idle} {CODEX_USAGE_URL}"), usage(0.0, reset.unwrap_or(now + WEEK)));
        for f in fake.files.lock().unwrap().as_array_mut().unwrap() {
            f["routing"] = json!({ "status": "ready", "checked_at": js::iso(now), "models": {} });
        }
        *fake.trace.lock().unwrap() = Trace::default();
        let outcome = refresh.refresh(&mut state, &fake).await;
        let trace = std::mem::take(&mut *fake.trace.lock().unwrap());
        let sent: Vec<Value> = trace.calls.iter().filter(|c| c["body"]["url"] == RESPONSES_URL).map(|c| c["body"].clone()).collect();
        let events: Vec<Value> = trace.events.into_iter().filter(|e| e["type"].as_str().unwrap().starts_with("window-start")).collect();
        (sent, events, trace.toasts.len(), outcome.follow_up, state["windowStarts"].clone(), trace.saves)
    };

    // Not asked for: it stays idle.
    for _ in 0..3 {
        let (sent, events, ..) = cycle(2.0, None).await;
        assert_eq!((sent.len(), events.len()), (0, 0));
    }

    fake.hooks.lock().unwrap().insert("windowStartModel".into(), json!("gpt-small"));
    let (sent, events, _, follow_up, starts, saves) = cycle(2.0, None).await;
    assert_eq!(sent.len(), 1, "one account, one request");
    assert_eq!(sent[0]["auth_index"], idle);
    assert_eq!(sent[0]["header"]["Authorization"], "Bearer $TOKEN$");
    let asked: Value = serde_json::from_str(sent[0]["data"].as_str().unwrap()).unwrap();
    assert_eq!((&asked["model"], &asked["stream"], &asked["store"]), (&json!("gpt-small"), &json!(true), &json!(false)));
    assert_eq!((events[0]["type"].as_str(), follow_up), (Some("window-start"), true));
    let id = events[0]["accountId"].as_str().unwrap().to_string();
    assert_eq!(starts[&id]["attempts"], 1);
    assert_eq!(saves[0]["windowStarts"], starts, "saved before it was sent");
    let started = fake.now() + 3_000.0;

    // It worked, though the use still rounds to 0%: said once, and nothing more is sent.
    let (sent, events, _, _, starts, _) = cycle(2.0, Some(started + WEEK)).await;
    assert_eq!((sent.len(), events.len(), events[0]["type"].as_str()), (0, 1, Some("window-started")));
    assert_eq!(starts, json!({}));
    for _ in 0..3 {
        let (sent, events, ..) = cycle(2.0, Some(started + WEEK)).await;
        assert_eq!((sent.len(), events.len()), (0, 0));
    }

    // A week later it floats again, but the provider refuses: retries slow down, one alert.
    route(RESPONSES_URL.into(), json!({ "status_code": 403, "body": "{}" }));
    cycle(7.0 * 1440.0, None).await;
    let mut toasts = 0;
    let mut tries = Vec::new();
    for minute in 0..160 {
        let (sent, events, alerts, ..) = cycle(1.0, None).await;
        toasts += alerts;
        if !sent.is_empty() {
            assert_eq!(events[0]["type"], "window-start-error");
            tries.push(minute);
        }
    }
    assert_eq!((tries, toasts), (vec![0, 10, 30, 70, 150], 1));
}

fn sorted(vs: &[Value]) -> Vec<String> {
    let mut t = texts(vs);
    t.sort();
    t
}

/// The first place two lists differ, for the failure message.
fn first_difference(a: &[String], b: &[String]) -> String {
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i), b.get(i));
        if x != y {
            return format!("at {i}:\n  port: {}\n  js:   {}", x.map_or("(none)", |s| s), y.map_or("(none)", |s| s));
        }
    }
    String::new()
}

fn value_difference(port: &Value, js: &Value, path: &str, out: &mut Vec<String>) {
    match (port, js) {
        (Value::Object(a), Value::Object(b)) => {
            for k in a.keys().chain(b.keys().filter(|k| !a.contains_key(*k))) {
                match (a.get(k), b.get(k)) {
                    (Some(x), Some(y)) => value_difference(x, y, &format!("{path}.{k}"), out),
                    (x, y) => out.push(format!("{path}.{k}: port {} js {}", x.map_or("(absent)".into(), |v| v.to_string()), y.map_or("(absent)".into(), |v| v.to_string()))),
                }
            }
        }
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            for (i, (x, y)) in a.iter().zip(b).enumerate() {
                value_difference(x, y, &format!("{path}[{i}]"), out);
            }
        }
        (a, b) if canonical(a) != canonical(b) => out.push(format!("{path}: port {a} js {b}")),
        _ => {}
    }
}

#[tokio::test(flavor = "current_thread")]
async fn each_cycle_matches_agent_pools() {
    let doc = traces();
    let mut failures = Vec::new();
    let mut cycles_checked = 0;
    for t in doc["traces"].as_array().unwrap() {
        let name = t["name"].as_str().unwrap();
        let s = &t["scenario"];
        let config = at(s, "config").cloned().unwrap_or_else(|| {
            json!({ "expectedAccounts": at(s, "expected").cloned().unwrap_or(json!({ "codex": 2, "claude": 3 })) })
        });
        let org = match at(s, "org") {
            Some(Value::Null) => None,
            Some(v) => Some(js::to_string(Some(v))),
            None => Some("a0b1c2d3-e4f5-4a6b-8c7d-9e0f1a2b3c4d".into()),
        };
        let fake = Fake {
            clock: Mutex::new(doc["t0"].as_f64().unwrap()),
            files: Mutex::new(s["files"].clone()),
            routes: Mutex::new(at(s, "routes").and_then(Value::as_object).cloned().unwrap_or_default()),
            counts: Mutex::new(HashMap::new()),
            hooks: Mutex::new(at(s, "hooks").and_then(Value::as_object).cloned().unwrap_or_default()),
            trace: Mutex::new(Trace::default()),
            uuids: Mutex::new(0),
            config,
            versions: at(s, "versions").cloned().unwrap_or(json!({ "claude": "2.1.284" })),
            org,
        };
        let mut state = json!({ "accounts": [], "resetAutomation": true });
        if let Some(Value::Object(saved)) = at(s, "state") {
            for (k, v) in saved {
                state[k] = v.clone();
            }
        }
        migrate_state(&mut state);
        let mut options = Options { read_plans: at(s, "readPlans") == Some(&json!(true)), ..Options::default() };
        if let Some(ms) = at(s, "planTimeoutMs").and_then(Value::as_f64) {
            options.plan_timeout_ms = ms;
        }
        let mut refresh = Refresh::new(options, &state);
        let steps = at(s, "cycles").and_then(Value::as_array).cloned().unwrap_or_else(|| vec![json!({})]);
        for (i, (step, expected)) in steps.iter().zip(t["cycles"].as_array().unwrap()).enumerate() {
            *fake.clock.lock().unwrap() += at(step, "advance").and_then(Value::as_f64).unwrap_or(0.0);
            if let Some(files) = at(step, "files") {
                *fake.files.lock().unwrap() = files.clone();
            }
            if let Some(Value::Object(routes)) = at(step, "routes") {
                let mut r = fake.routes.lock().unwrap();
                for (k, v) in routes {
                    if v.is_null() { r.shift_remove(k); } else { r.insert(k.clone(), v.clone()); }
                    fake.counts.lock().unwrap().remove(k);
                }
            }
            if let Some(Value::Object(hooks)) = at(step, "hooks") {
                fake.hooks.lock().unwrap().extend(hooks.clone());
            }
            *fake.trace.lock().unwrap() = Trace::default();
            let outcome = refresh.refresh(&mut state, &fake).await;
            cycles_checked += 1;
            let trace = std::mem::take(&mut *fake.trace.lock().unwrap());
            let at_cycle = format!("{name} cycle {i}");
            let result = json!({ "degraded": outcome.degraded, "followUp": outcome.follow_up });
            if result != expected["result"] {
                failures.push(format!("{at_cycle} result: port {result} js {}", expected["result"]));
            }
            let field = |k: &str| expected[k].as_array().cloned().unwrap_or_default();
            for (kind, port, js, ordered) in [
                ("calls", &trace.calls, field("calls"), false),
                ("events", &trace.events, field("events"), false),
                ("samples", &trace.samples, field("samples"), true),
                ("toasts", &trace.toasts, field("toasts"), true),
                ("saves", &trace.saves, field("saves"), true),
                ("hooks", &trace.hooks, field("hooks"), true),
            ] {
                let (a, b) = if ordered { (texts(port), texts(&js)) } else { (sorted(port), sorted(&js)) };
                if a != b {
                    failures.push(format!("{at_cycle} {kind} ({} port, {} js) {}", a.len(), b.len(), first_difference(&a, &b)));
                }
            }
            // The saved file itself: key order and number spelling as Agent Pools writes them.
            let text = js::stringify_pretty(&state, 2);
            if let Some(js_text) = expected["stateText"].as_str() {
                if text != js_text {
                    let line = text.lines().zip(js_text.lines()).position(|(a, b)| a != b).unwrap_or(0);
                    failures.push(format!("{at_cycle} saved text differs at line {}:\n  port: {}\n  js:   {}", line + 1,
                        text.lines().nth(line).unwrap_or(""), js_text.lines().nth(line).unwrap_or("")));
                }
            }
            let mut diffs = Vec::new();
            value_difference(&state, &expected["state"], "state", &mut diffs);
            if !diffs.is_empty() {
                failures.push(format!("{at_cycle} state:\n  {}", diffs.into_iter().take(8).collect::<Vec<_>>().join("\n  ")));
            }
        }
    }
    assert!(failures.is_empty(), "{} differences over {cycles_checked} cycles:\n{}", failures.len(), failures.join("\n"));
    assert!(cycles_checked >= 60, "only {cycles_checked} cycles");
}
