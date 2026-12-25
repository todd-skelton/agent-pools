//! Requests between the agents on two registered machines, passed through the gateway. A machine
//! that takes part keeps a request open on its inbox and names the machines it accepts; another
//! machine's request goes to it there, and its answer comes back on the call that asked.
//!
//! The gateway holds a request only while its caller waits, in memory: nothing is written, and a
//! machine that is not listening is an error for the caller at once, not a queue. It says who is
//! asking (the name the caller's key is registered under), so a machine cannot pass for another.
//! What a request means is between the two machines (`pools-rs bridge`).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use corten::axum::http::StatusCode;
use serde_json::Value;
use tokio::sync::{Notify, oneshot};

/// The longest an inbox call stays open without a request.
pub const MAX_WAIT: Duration = Duration::from_secs(25);
/// The largest request or answer.
pub const MAX_BODY: usize = 256 * 1024;
/// How long a machine counts as online between two inbox calls.
const GAP: Duration = Duration::from_secs(10);
/// Requests one machine may have unanswered.
const MAX_PENDING: usize = 16;

/// Accepts every registered machine. No machine can have it as its name.
pub const ANY: &str = "*";

/// Whether a machine that takes requests from `accepted` takes them from `name`.
pub fn accepts(accepted: &[String], name: &str) -> bool {
    accepted.iter().any(|a| a == ANY || a.eq_ignore_ascii_case(name))
}

/// A request as the machine it is for receives it.
#[derive(Clone, Debug)]
pub struct Received {
    pub id: String,
    /// The asking machine's registered name.
    pub from: String,
    pub request: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Not listening, or not accepting the asking machine; the two are not told apart.
    Unavailable,
    Busy,
    TimedOut,
}

impl Refusal {
    pub fn status(self) -> StatusCode {
        match self {
            Refusal::Unavailable => StatusCode::NOT_FOUND,
            Refusal::Busy => StatusCode::TOO_MANY_REQUESTS,
            Refusal::TimedOut => StatusCode::GATEWAY_TIMEOUT,
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Refusal::Unavailable => "That machine is not online, or does not accept messages from this one",
            Refusal::Busy => "That machine has too many unanswered requests",
            Refusal::TimedOut => "That machine did not answer in time; a message may still have been delivered",
        }
    }
}

#[derive(Default)]
struct Inbox {
    accepts: Vec<String>,
    open: usize,
    left: Option<Instant>,
    queue: VecDeque<Received>,
    waiting: HashMap<String, oneshot::Sender<Value>>,
    wake: Arc<Notify>,
}

impl Inbox {
    fn takes_from(&self, name: &str) -> bool {
        (self.open > 0 || self.left.is_some_and(|t| t.elapsed() < GAP)) && accepts(&self.accepts, name)
    }
}

/// Registered names are told apart without case, as the hosts they usually are.
fn key(name: &str) -> String {
    name.to_ascii_lowercase()
}

pub struct Bridge {
    timeout: Duration,
    /// By `key(name)`: the name as registered, and its inbox.
    inboxes: Mutex<HashMap<String, (String, Inbox)>>,
}

impl Bridge {
    pub fn new(timeout: Duration) -> Bridge {
        Bridge { timeout, inboxes: Mutex::default() }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, (String, Inbox)>> {
        self.inboxes.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The other machines that would take a request from `name` now.
    pub fn online_for(&self, name: &str) -> Vec<String> {
        let own = key(name);
        let mut names: Vec<String> =
            self.lock().iter().filter(|(k, (_, i))| **k != own && i.takes_from(name)).map(|(_, (n, _))| n.clone()).collect();
        names.sort();
        names
    }

    /// Sends `request` to `to` and waits for its answer. A caller that leaves, or waits too long,
    /// takes back a request that was not picked up yet.
    pub async fn ask(&self, from: &str, to: &str, request: Value) -> Result<Value, Refusal> {
        let to = key(to);
        let id = uuid::Uuid::new_v4().simple().to_string();
        let answer = {
            let mut inboxes = self.lock();
            let (_, inbox) = inboxes.get_mut(&to).filter(|(_, i)| i.takes_from(from)).ok_or(Refusal::Unavailable)?;
            if inbox.waiting.len() >= MAX_PENDING {
                return Err(Refusal::Busy);
            }
            let (tx, rx) = oneshot::channel();
            inbox.waiting.insert(id.clone(), tx);
            inbox.queue.push_back(Received { id: id.clone(), from: from.to_string(), request });
            inbox.wake.notify_one();
            rx
        };
        let _pending = OnDrop(|| {
            if let Some((_, inbox)) = self.lock().get_mut(&to) {
                inbox.waiting.remove(&id);
                inbox.queue.retain(|r| r.id != id);
            }
        });
        match tokio::time::timeout(self.timeout, answer).await {
            Ok(Ok(answer)) => Ok(answer),
            _ => Err(Refusal::TimedOut),
        }
    }

    /// The next request for `name`, which takes requests from `accepts`; `None` after `wait`.
    pub async fn next(&self, name: &str, accepts: Vec<String>, wait: Duration) -> Option<Received> {
        let own = key(name);
        let wake = {
            let mut inboxes = self.lock();
            let (registered, inbox) = inboxes.entry(own.clone()).or_default();
            *registered = name.to_string();
            inbox.accepts = accepts;
            inbox.open += 1;
            inbox.wake.clone()
        };
        let _open = OnDrop(|| {
            if let Some((_, inbox)) = self.lock().get_mut(&own) {
                inbox.open -= 1;
                inbox.left = Some(Instant::now());
            }
        });
        let take = async {
            loop {
                let (next, more) = {
                    let mut inboxes = self.lock();
                    let queue = inboxes.get_mut(&own).map(|(_, i)| &mut i.queue);
                    queue.map_or((None, false), |q| (q.pop_front(), !q.is_empty()))
                };
                if let Some(next) = next {
                    // One stored wake-up stands for any number of requests.
                    if more {
                        wake.notify_one();
                    }
                    return next;
                }
                wake.notified().await;
            }
        };
        tokio::time::timeout(wait, take).await.ok()
    }

    /// Answers request `id`, which must have been sent to `name`. False when nobody waits for it.
    pub fn answer(&self, name: &str, id: &str, answer: Value) -> bool {
        let waiting = self.lock().get_mut(&key(name)).and_then(|(_, i)| i.waiting.remove(id));
        waiting.is_some_and(|w| w.send(answer).is_ok())
    }
}

struct OnDrop<F: FnMut()>(F);

impl<F: FnMut()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}
