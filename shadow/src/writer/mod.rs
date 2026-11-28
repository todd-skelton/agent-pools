//! The pool's write side on Corten, run only against a copy of the install: the refresh loop
//! (refresh-loop.mjs) driving `pool_core::refresh` with file and proxy I/O ([`io`]), the
//! capacity publisher ([`publisher`]), the desktop relay ([`desktop`]), and a stand-in proxy
//! ([`fake_proxy`]) so no request reaches a provider. [`copy::guard`] refuses the live install.

pub mod attempts;
pub mod benchmarks;
pub mod copy;
pub mod desktop;
pub mod edge;
pub mod fake_proxy;
pub mod health;
pub mod io;
pub mod ledger;
pub mod memory;
pub mod models;
pub mod publisher;
pub mod report;

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use pool_core::js;
use pool_core::refresh::{Options, Outcome, Refresh, account::invalidate, migrate_state};
use pool_core::refresh::manual::Refill;
use serde_json::{Value, json};
use tokio::sync::Notify;

/// The write side of a copy, as its routes and tasks reach it.
pub struct Copy {
    pub io: Arc<io::FileIo>,
    pub health: Arc<health::Health>,
    pub trigger: Arc<Trigger>,
    pub ledger: Arc<ledger::Ledger>,
    /// pool-service.mjs `closing`: set once the copy begins to stop; writes get 503 from then on.
    /// Shared with the proxy supervisor, which stops acting once it is set.
    pub closing: Arc<AtomicBool>,
    /// What `POST /api/shutdown` must present as a Bearer (pool-service.mjs `keys.managementKey`):
    /// made up for the run.
    pub management_key: String,
    /// Begins the app's graceful shutdown: `corten::shutdown`, or a test's stand-in for it (the
    /// real one stops every server in the process).
    begin_shutdown: Box<dyn Fn() + Send + Sync>,
    /// The model refresh's prober, with the scheduled tasks' delays (first refresh, refresh,
    /// recheck); none: the copy does not refresh its model registry.
    pub models: Option<(Arc<models::StandIn>, (Duration, Duration, Duration))>,
    /// The proxy child, when this process supervises it (`serve-service`); a copy's stand-in
    /// lives in this process and has none.
    pub supervisor: Option<Arc<crate::live::proxy::Supervisor>>,
}

impl Copy {
    /// The write side over `io`'s copy, starting from its saved state.
    pub fn new(io: Arc<io::FileIo>) -> Copy {
        let state = io.memory.pool();
        let ledger = Arc::new(ledger::Ledger::new(io.root.clone()));
        ledger.set_accounts(&state);
        Copy {
            health: Arc::new(health::Health::new(&state)),
            trigger: Default::default(),
            ledger,
            io,
            closing: Arc::new(AtomicBool::new(false)),
            management_key: format!("management-{}", uuid::Uuid::new_v4().simple()),
            begin_shutdown: Box::new(corten::shutdown),
            models: None,
            supervisor: None,
        }
    }

    /// The same, supervising the proxy with `supervisor` (its restarts follow the proxy watch).
    pub fn with_supervisor(mut self, supervisor: Arc<crate::live::proxy::Supervisor>) -> Copy {
        self.supervisor = Some(supervisor);
        self
    }

    /// The same, with `key` as the management key.
    pub fn with_management_key(mut self, key: String) -> Copy {
        self.management_key = key;
        self
    }

    /// The same, refreshing its model registry with `prober` on the schedule `delays` (first
    /// refresh, then refresh and recheck intervals).
    pub fn with_models(mut self, prober: models::StandIn, delays: (Duration, Duration, Duration)) -> Copy {
        self.models = Some((Arc::new(prober), delays));
        self
    }

    /// The same, with `begin` in place of `corten::shutdown`.
    #[cfg(test)]
    pub fn with_shutdown(mut self, begin: impl Fn() + Send + Sync + 'static) -> Copy {
        self.begin_shutdown = Box::new(begin);
        self
    }

    /// Whether the copy is stopping.
    pub fn closing(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }

    /// pool-service.mjs `stop(reason)`: once only, `closing` set, `supervisor-stopping` logged,
    /// then the app's graceful shutdown: the tasks are told (the refresh loop finishes a cycle in
    /// progress, the ledger drains a last time), the listeners close (the dashboard, the desktop
    /// relay, the inference relay and the gateway), and requests in progress finish.
    pub fn stop(&self, reason: &str) {
        if self.closing.swap(true, Ordering::SeqCst) {
            return;
        }
        self.io.log_event("supervisor-stopping", json!({ "pid": std::process::id(), "reason": reason }));
        (self.begin_shutdown)();
    }
}

/// A manual refresh request (`POST /refresh`). While a cycle runs, a request joins it, as
/// refresh-loop.mjs returns the running check.
#[derive(Default)]
pub struct Trigger {
    requested: AtomicBool,
    running: AtomicBool,
    notify: Notify,
    refills: Mutex<Refills>,
    plans: Mutex<HashSet<String>>,
}

#[derive(Default)]
struct Refills {
    queued: Option<(Refill, tokio::sync::oneshot::Sender<String>)>,
    active_account: Option<String>,
    results: std::collections::HashMap<String, String>,
}

impl Trigger {
    /// A confirmed refill must start its own cycle, not join one already past its bank read.
    pub fn refill(&self, request: Refill) -> Option<tokio::sync::oneshot::Receiver<String>> {
        let mut refills = self.refills.lock().unwrap();
        if refills.active_account.is_some() { return None; }
        let (tx, rx) = tokio::sync::oneshot::channel();
        refills.active_account = Some(request.account.clone());
        refills.queued = Some((request, tx));
        self.wake();
        Some(rx)
    }

    pub fn last_refill(&self, account: &str) -> Option<String> {
        let refills = self.refills.lock().unwrap();
        if refills.active_account.as_deref() == Some(account) {
            return Some("In progress; awaiting the provider check.".into());
        }
        refills.results.get(account).cloned()
    }

    /// Queue the account even if a cycle is already running and may have read its plan.
    pub fn refresh_plan(&self, account: &str) {
        if self.plans.lock().unwrap().insert(account.to_owned()) {
            self.wake();
        }
    }

    fn wake(&self) {
        self.requested.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    /// Asks for a cycle now. False when one is already running (the request joins it).
    pub fn request(&self) -> bool {
        if self.running.load(Ordering::SeqCst) {
            return false;
        }
        self.wake();
        true
    }
}

/// refresh-loop.mjs's timing: the interval, the short one after a degraded or follow-up cycle,
/// and how many short ones may run in a row.
#[derive(Clone, Copy, Debug)]
pub struct Delays {
    pub every: Duration,
    pub degraded: Duration,
    pub budget: u32,
}

impl Default for Delays {
    fn default() -> Delays {
        Delays { every: Duration::from_secs(120), degraded: Duration::from_secs(30), budget: 3 }
    }
}

/// The pool state as pool-service.mjs starts with it: the saved file over the defaults, the
/// retired `burn` dropped, every account unverified until it is read again, and migrated.
pub fn load_state(root: &Path) -> Value {
    let mut state = json!({ "accounts": [], "checkedAt": null, "error": null, "resetAutomation": true, "resets": {} });
    let saved = std::fs::read_to_string(root.join("state/pool-state.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(t.trim_start_matches('\u{feff}')).ok());
    if let Some(Value::Object(saved)) = saved {
        for (k, v) in saved {
            state[k] = v;
        }
        if let Value::Object(m) = &mut state {
            m.shift_remove("burn");
        }
        if let Some(Value::Array(accounts)) = state.get_mut("accounts") {
            accounts.iter_mut().for_each(invalidate);
        }
    }
    migrate_state(&mut state);
    state
}

/// One refresh: what [`run_loop`] calls each time.
pub trait Check {
    fn check(&mut self) -> impl Future<Output = Outcome> + Send;
}

/// `pool_core::refresh` over the copy's files and the stand-in proxy.
struct Cycle<F> {
    trigger: Arc<Trigger>,
    io: Arc<io::FileIo>,
    health: Arc<health::Health>,
    ledger: Arc<ledger::Ledger>,
    state: Value,
    refresh: Refresh,
    changed: F,
}

impl<F: Fn() + Send> Check for Cycle<F> {
    async fn check(&mut self) -> Outcome {
        // The proxy watch's holdSince, as the one state object pool-service.mjs shares holds it.
        self.health.apply(&mut self.state);
        let manual = self.trigger.refills.lock().unwrap().queued.take();
        let plans = std::mem::take(&mut *self.trigger.plans.lock().unwrap());
        let outcome = self.refresh.refresh_with_requests(&mut self.state, &*self.io, manual.as_ref().map(|m| &m.0), &plans).await;
        if let Some((request, tx)) = manual {
            let result = request.result(&self.state);
            let mut refills = self.trigger.refills.lock().unwrap();
            refills.results.insert(request.account, format!("{}: {result}", js::iso(io::now_ms())));
            refills.active_account = None;
            let _ = tx.send(result);
        }
        // The ledger attributes rows by the accounts the cycle left (`accounts: () => state.accounts`).
        self.ledger.set_accounts(&self.state);
        // What the routes answer from: the state as the cycle left it (saved or not).
        self.io.memory.set_pool(&self.state);
        (self.changed)();
        println!(
            "writer: cycle at {} degraded={} followUp={}",
            js::iso(io::now_ms()),
            outcome.degraded,
            outcome.follow_up
        );
        outcome
    }
}

/// The write side's refresh: the saved state, a first cycle as soon as the proxy answers
/// (pool-service.mjs's `bootstrapped`: saved status is unverified after a start), then
/// [`run_loop`]. `changed` is called after each cycle.
pub async fn run(copy: Arc<Copy>, delays: Delays, options: Options, changed: impl Fn() + Send, signal: corten::Signal) {
    // The state the service started with (pool-service.mjs's one `state`).
    let state = (*copy.io.memory.pool()).clone();
    let refresh = Refresh::new(options, &state);
    // checkProxy: healthy when `auth-files` answers with a `files` list.
    let healthy = copy.io.call("auth-files", None, None).await.is_ok_and(|v| v.get("files").is_some_and(Value::is_array));
    // The proxy watch starts the first cycle instead when the proxy is not up yet.
    let bootstrap = healthy && !copy.health.bootstrapped.swap(true, Ordering::SeqCst);
    let trigger = copy.trigger.clone();
    let mut cycle = Cycle { trigger: trigger.clone(), io: copy.io.clone(), health: copy.health.clone(), ledger: copy.ledger.clone(), state, refresh, changed };
    run_loop(&trigger, delays, bootstrap, &mut cycle, &signal).await;
}

/// refresh-loop.mjs: the next cycle `delays.every` after the last one ends (at once when
/// `bootstrap`), sooner after a degraded or follow-up cycle within the budget, and at once on a
/// request. A request while a cycle runs joins it, and the delay starts when it ends. A cycle in
/// progress finishes before the loop stops, so a journaled claim is saved first.
pub async fn run_loop<C: Check>(trigger: &Trigger, delays: Delays, bootstrap: bool, check: &mut C, signal: &corten::Signal) {
    let mut wait = if bootstrap { Duration::ZERO } else { delays.every };
    let mut fast = 0;
    loop {
        let notified = trigger.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !trigger.requested.load(Ordering::SeqCst) {
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = &mut notified => {}
                _ = signal.aborted() => return,
            }
        }
        // Running before the request is cleared: one that arrives from here on joins this cycle.
        trigger.running.store(true, Ordering::SeqCst);
        trigger.requested.store(false, Ordering::SeqCst);
        let outcome = check.check().await;
        trigger.running.store(false, Ordering::SeqCst);
        let soon = outcome.degraded || outcome.follow_up;
        if soon && fast < delays.budget {
            fast += 1;
            wait = delays.degraded.min(delays.every);
        } else {
            if !soon {
                fast = 0;
            }
            wait = delays.every;
        }
    }
}

#[cfg(test)]
mod tests;
