//! The capacity forecast's publisher (capacity-publisher.mjs): the usage-sample history in
//! memory, a forecast rebuilt on every refresh and published atomically to
//! `state/capacity-forecast.json`, whose last document is the forecast's hysteresis memory and
//! the credit planner's input.

use std::path::PathBuf;
use std::sync::Mutex;

use pool_core::forecast::{self, HOUR};
use pool_core::js;
use pool_core::refresh::ForecastInput;
use serde_json::{Map, Value, json};

pub struct Publisher {
    root: PathBuf,
    inner: Mutex<Inner>,
    /// Where `current()` is answered from.
    memory: std::sync::Arc<super::memory::Memory>,
}

#[derive(Default)]
struct Inner {
    samples: Option<Vec<Value>>,
    previous: Option<Value>,
    last_problem: String,
}

/// model-store.mjs `writeJSONAtomic`: a unique temporary file, then a rename, retried while a
/// reader holds the file open on Windows.
pub fn write_json_atomic(file: &std::path::Path, doc: &Value) -> std::io::Result<()> {
    let tmp = file.with_extension(format!("json.{}.{:08x}.tmp", std::process::id(), rand_u32()));
    std::fs::write(&tmp, js::stringify_pretty(doc, 2) + "\n")?;
    let mut i = 0u64;
    loop {
        match std::fs::rename(&tmp, file) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && i < 20 => {
                i += 1;
                std::thread::sleep(std::time::Duration::from_millis(100 * i));
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        }
    }
}

fn rand_u32() -> u32 {
    uuid::Uuid::new_v4().as_u128() as u32
}

/// An event the publisher logs, for the caller to write.
pub type Logged = Vec<(String, Value)>;

impl Publisher {
    pub fn check_basis(&self, accounts: &[Value]) {
        let basis = pool_core::plan_weight::roster_basis(accounts);
        let mut inner = self.inner.lock().unwrap();
        if inner.previous.as_ref().is_some_and(|p| p.get("planWeightBasis") != basis.as_ref()) {
            inner.previous = None;
        }
    }

    /// Seeded with the last published document, when it is a forecast (as `memory` loaded it).
    pub fn new(root: PathBuf, memory: std::sync::Arc<super::memory::Memory>) -> Publisher {
        let previous = memory.forecast().map(|d| (*d).clone());
        Publisher { root, inner: Mutex::new(Inner { previous, ..Inner::default() }), memory }
    }

    pub fn plan(&self, provider: &str, now: f64, accounts: &[Value], headroom: f64) -> Option<std::collections::HashSet<String>> {
        forecast::live_lapsing_holders(self.inner.lock().unwrap().previous.as_ref(), provider, now, accounts, headroom)
    }

    pub fn refill_demand(&self, provider: &str, now: f64) -> Option<Value> {
        forecast::refill_demand_of(self.inner.lock().unwrap().previous.as_ref(), provider, now)
    }

    /// From the forecast, which knows whether an announced reset has landed early.
    pub fn known_reset(&self, provider: &str, now: f64) -> Option<f64> {
        forecast::known::next(self.inner.lock().unwrap().previous.as_ref(), provider, now)
    }

    pub fn drain_first(&self, provider: &str, now: f64) -> Option<std::collections::HashMap<String, f64>> {
        forecast::drain_first_of(self.inner.lock().unwrap().previous.as_ref(), provider, now)
    }

    fn publish(&self, doc: &Value) -> std::io::Result<()> {
        let file = self.root.join("state/capacity-forecast.json");
        let tmp = self.root.join("state/capacity-forecast.json.tmp");
        // A reader holding the file can make the rename fail on Windows: retry once.
        let mut attempt = 0;
        loop {
            let r = std::fs::write(&tmp, js::stringify_pretty(doc, 2)).and_then(|_| std::fs::rename(&tmp, &file));
            match r {
                Ok(()) => return Ok(()),
                Err(e) if attempt >= 1 => return Err(e),
                Err(_) => {
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
            }
        }
    }

    /// `update(input)`: rebuild, publish and return the forecast, or `None` (the last document
    /// stays published). Blocking: run it off the async threads.
    pub fn update(&self, install: &Value, input: Owned, now: f64) -> (Option<Value>, Logged) {
        let mut logged = Vec::new();
        let (mut config, mut problems) = forecast::forecast_config(install.get("capacityForecast"));
        match crate::known_resets::read(&self.root) {
            Ok(list) => config.known_resets = list,
            Err(e) => problems.push(format!("known resets ignored: {e}")),
        }
        match crate::promotions::read(&self.root) {
            Ok(list) => config.promotions = list,
            Err(e) => problems.push(format!("promotions ignored: {e}")),
        }
        config.broken_hours = pool_core::cache::broken_hours(self.memory.value().as_ref().map(|(d, _)| &**d));
        let keep_from = now - (config.lookback_hours + 48.0) * HOUR;
        let loaded = {
            let inner = self.inner.lock().unwrap();
            inner.samples.is_none()
        };
        let fresh = loaded.then(|| crate::sources::Install::new(&self.root)
            .forecast_samples(keep_from, f64::INFINITY, &input.accounts));
        let (samples, previous) = {
            let mut inner = self.inner.lock().unwrap();
            match (&mut inner.samples, fresh) {
                (s @ None, Some(f)) => *s = Some(f),
                (Some(s), _) => {
                    s.extend(input.new_samples.iter().cloned());
                    if s.first().is_some_and(|f| js::date_parse_value(f.get("at")) < keep_from) {
                        s.retain(|x| js::date_parse_value(x.get("at")) >= keep_from);
                    }
                }
                (None, None) => inner.samples = Some(Vec::new()),
            }
            (inner.samples.clone().unwrap_or_default(), inner.previous.clone())
        };
        let doc = forecast::build_guided_forecast(&input.accounts, &samples, &config, now, previous.as_ref(), &input.policies, input.reset_automation);
        let digest = |d: Option<&Value>| d.and_then(|d| d.get("decisionDigest")).cloned();
        let changed = digest(previous.as_ref()) != digest(Some(&doc));
        self.inner.lock().unwrap().previous = Some(doc.clone());
        // Memory advances even if the file write fails (`previous = forecast`).
        self.memory.set_forecast(std::sync::Arc::new(doc.clone()));
        if changed {
            let mut e = Map::new();
            e.insert("digest".into(), doc.get("decisionDigest").cloned().unwrap_or(Value::Null));
            if let Some(Value::Object(d)) = doc.get("decision") {
                e.extend(d.clone());
            }
            logged.push(("capacity-forecast-decision".into(), Value::Object(e)));
        }
        let mut problem = problems.join("; ");
        if let Err(e) = self.publish(&doc) {
            problem = [problem, format!("write failed: {e}")].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("; ");
        }
        {
            let mut inner = self.inner.lock().unwrap();
            if problem != inner.last_problem {
                inner.last_problem = problem.clone();
                if !problem.is_empty() {
                    logged.push(("capacity-forecast-problem".into(), json!({ "problem": problem })));
                }
            }
        }
        (Some(doc), logged)
    }
}

/// What `update` reads from a cycle, owned so it can move to a blocking thread.
pub struct Owned {
    pub accounts: Vec<Value>,
    pub new_samples: Vec<Value>,
    pub policies: Vec<pool_core::resets::ResetPolicy>,
    pub reset_automation: bool,
}

impl From<ForecastInput<'_>> for Owned {
    fn from(i: ForecastInput<'_>) -> Owned {
        Owned {
            accounts: i.accounts.to_vec(),
            new_samples: i.new_samples.to_vec(),
            policies: i.reset_policies.iter().map(|p| p.reset.clone()).collect(),
            reset_automation: i.reset_automation,
        }
    }
}
