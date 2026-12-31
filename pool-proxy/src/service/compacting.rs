//! Compaction in the serving path: what [`crate::compaction`] prepares and reads, sent.
//!
//! - A request with checkpoints gets them opened for the provider it goes to.
//! - Claude is asked for a summary when Codex wants its conversation compacted. GPT compacts
//!   natively, so that request goes to it as it came.
//! - After GPT made a native checkpoint, [`Service::write_handoffs`] asks it for a summary too, so
//!   that the conversation can move to Claude.
//!
//! The keyring and the stored summaries are small files, read and written where the request runs.
//! The keyring is read each time, so a changed one needs no restart.
//!
//! Where it knowingly differs from the Go proxy: a handoff uses its account's credential of the
//! moment and not a copy, and one that finds the queue full is dropped without a word in the log.

use std::collections::HashMap;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use futures_util::future::{select, Either};
use futures_util::StreamExt;
use http::{HeaderMap, StatusCode};
use serde_json::Value;
use tokio::sync::{mpsc, watch};

use super::{
    frames_of, json_response, stream_headers, ApiError, Asker, Call, Clock, Failed, Operation,
    Picked, Protocol, RoundEnd, Service, ServiceBody, ServiceResponse, Shared, Transport,
};
use crate::account_runtime::{Millis, RoundFailure, RouteQuery, SelectError};
use crate::compaction::{
    cached_summary, compaction_events, compaction_response, condense_cached, condense_quoted,
    expand, handoff_request, has_pool_checkpoint, is_requested, is_too_long, native_checkpoints,
    quoted_summary, read_summary, reduced_budget, CallerScope, Checkpoint, CompactionError,
    HandoffStore, Keyring, Native, NativeWatch, QuotedSummary,
};

// The Go proxy's limits.
const HANDOFFS_AT_ONCE: usize = 4;
const HANDOFF_QUEUE: usize = 64;
const HANDOFF_TRIES: usize = 3;
/// From being queued to being stored.
const HANDOFF_LIFE: Millis = 4 * 60 * 1000;
/// How long one Claude request waits for the handoffs it needs.
const HANDOFF_WAIT: Millis = 3 * 60 * 1000;

const HANDOFF_PENDING: &str =
    "the Claude-readable summary of this task's GPT compaction is still being written; retry the request in a moment";

impl From<CompactionError> for Failed {
    /// The request's fault: another account would refuse it too, and none is cooled.
    fn from(error: CompactionError) -> Failed {
        Failed::request(ApiError::new(
            Protocol::Codex,
            400,
            "compaction_failed",
            error.to_string(),
        ))
    }
}

/// The keyring's place, the stored summaries, and those being written.
pub(super) struct Compaction {
    key_file: PathBuf,
    store: HandoffStore,
    /// The handoffs queued or running, by [`HandoffStore::key`]. One is over when its sender is gone.
    jobs: Mutex<HashMap<String, watch::Receiver<()>>>,
    sender: mpsc::Sender<Handoff>,
    queue: tokio::sync::Mutex<mpsc::Receiver<Handoff>>,
}

/// Where a native checkpoint came from, and so who can describe it.
#[derive(Clone)]
struct Origin {
    caller: CallerScope,
    account_id: String,
    model: String,
    reasoning: Option<Value>,
    asker: Arc<Asker>,
}

/// A native checkpoint GPT is to describe.
struct Handoff {
    origin: Origin,
    native: String,
    deadline: Millis,
    /// Dropped with the job, however it ends.
    _done: watch::Sender<()>,
}

impl Compaction {
    pub(super) fn new(key_file: PathBuf) -> Compaction {
        let (sender, queue) = mpsc::channel(HANDOFF_QUEUE);
        let store = HandoffStore::beside(&key_file);
        Compaction {
            key_file,
            store,
            jobs: Mutex::default(),
            sender,
            queue: queue.into(),
        }
    }

    fn ring(&self) -> Result<Keyring, CompactionError> {
        Keyring::load(&self.key_file)
    }

    fn jobs(&self) -> MutexGuard<'_, HashMap<String, watch::Receiver<()>>> {
        self.jobs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queue a handoff. Never waits: with a full queue the checkpoint stays without a summary.
    fn schedule(&self, origin: &Origin, native: String, now: Millis) {
        let key = HandoffStore::key(&origin.caller, &native);
        let mut jobs = self.jobs();
        jobs.retain(|_, running| running.has_changed().is_ok());
        if jobs.contains_key(&key) {
            return;
        }
        let (done, running) = watch::channel(());
        let job = Handoff {
            origin: origin.clone(),
            native,
            deadline: now + HANDOFF_LIFE,
            _done: done,
        };
        if self.sender.try_send(job).is_ok() {
            jobs.insert(key, running);
        }
    }

    /// The summary of a native checkpoint, after waiting for one that is being written.
    async fn summary(
        &self,
        ring: &Keyring,
        caller: &CallerScope,
        native: &str,
        clock: &dyn Clock,
        until: Millis,
    ) -> Result<Option<String>, CompactionError> {
        if let Some(summary) = self.store.get(ring, caller, native)? {
            return Ok(Some(summary));
        }
        let running = self.jobs().get(&HandoffStore::key(caller, native)).cloned();
        if let Some(mut running) = running {
            let done = pin!(async { while running.changed().await.is_ok() {} });
            let limit = pin!(async { clock.sleep((until - clock.now()).max(0)).await });
            if let Either::Right(_) = select(done, limit).await {
                return Err(CompactionError::Refused(HANDOFF_PENDING.into()));
            }
        }
        self.store.get(ring, caller, native)
    }
}

/// Watches GPT's answer to a compaction request.
pub(super) struct Watched {
    watch: NativeWatch,
    origin: Origin,
}

impl Watched {
    /// `None` when the answer cannot be a checkpoint that needs a handoff.
    pub(super) fn new(shared: &Shared, call: &Call, picked: &Picked) -> Option<Watched> {
        let asked = call.asks_for_compaction()
            && picked.provider == Protocol::Codex
            && shared.compaction.is_some();
        let origin = Origin {
            caller: call.caller.clone().filter(|_| asked)?,
            account_id: picked.id.clone(),
            model: call.query.model.clone(),
            reasoning: call
                .body
                .get("reasoning")
                .filter(|reasoning| !reasoning.is_null())
                .cloned(),
            asker: call.asker.for_handoff(),
        };
        Some(Watched {
            watch: NativeWatch::default(),
            origin,
        })
    }

    /// Call it before the client can see the event: it may leave after the last one.
    pub(super) fn observe(&mut self, shared: &Shared, event: &Value) {
        if let (Some(native), Some(compaction)) = (self.watch.observe(event), &shared.compaction) {
            compaction.schedule(&self.origin, native, shared.clock.now());
        }
    }
}

impl Call {
    fn asks_for_compaction(&self) -> bool {
        self.is_responses() && is_requested(&self.body)
    }

    fn is_responses(&self) -> bool {
        self.operation == Operation::Generate && self.client == Protocol::Codex
    }

    /// The same call with another body.
    pub(super) fn with_body(&self, body: Value) -> Call {
        Call {
            operation: self.operation,
            client: self.client,
            headers: self.headers.clone(),
            raw: body.to_string().into_bytes(),
            stream: body["stream"] == true,
            body,
            query: self.query.clone(),
            caller: self.caller.clone(),
            selected: self.selected.clone(),
            announce: self.announce.clone(),
            asker: self.asker.clone(),
        }
    }

    /// Whether this is the compaction Codex asks of a model before it switches to another.
    pub(super) fn leaves_its_model(&self) -> bool {
        self.stream && self.asks_for_compaction() && is_model_switch(&self.body)
    }

    fn known_caller(&self) -> Result<&CallerScope, CompactionError> {
        let unknown = || {
            CompactionError::Refused(
                "portable compaction requires authenticated caller metadata".into(),
            )
        };
        self.caller.as_ref().ok_or_else(unknown)
    }
}

struct Written {
    /// The whole answer, which has the usage.
    answer: Value,
    summary: String,
    truncated: bool,
}

enum Continued {
    Written(Written),
    /// Claude would not go on from the history, or gave no summary.
    Unusable,
    /// The history does not fit the model.
    TooLong,
}

fn does_not_fit(failed: &Failed) -> bool {
    is_too_long(&failed.failure.error.message)
}

impl<T: Transport> Service<T> {
    /// The call with its checkpoints as text the provider can read; `None` when it can go as it is.
    pub(super) async fn opened(&self, call: &Call, to: Protocol) -> Result<Option<Call>, Failed> {
        if !call.is_responses() {
            return Ok(None);
        }
        // GPT reads native checkpoints itself.
        let natives = if to == Protocol::Claude {
            native_checkpoints(&call.body)
        } else {
            Vec::new()
        };
        if natives.is_empty() && !has_pool_checkpoint(&call.body) {
            return Ok(None);
        }
        let mut summaries = HashMap::new();
        let keys = match &self.shared.compaction {
            Some(compaction) => {
                let (ring, caller) = (compaction.ring()?, call.known_caller()?);
                let clock = self.shared.clock.as_ref();
                let until = clock.now() + HANDOFF_WAIT;
                for native in natives {
                    if let Some(summary) = compaction
                        .summary(&ring, caller, native, clock, until)
                        .await?
                    {
                        summaries.insert(native.to_string(), summary);
                    }
                }
                Some((ring, caller))
            }
            None => None,
        };
        let native = if to == Protocol::Claude {
            Native::Replace(&summaries)
        } else {
            Native::Keep
        };
        let body = expand(
            &call.body,
            keys.as_ref().map(|(ring, caller)| (ring, *caller)),
            native,
        )?;
        Ok(body.map(|body| call.with_body(body)))
    }

    /// Have Claude compact the conversation, if that is what the call asks of it.
    pub(super) async fn compacted(
        &self,
        call: &Call,
        picked: &Picked,
    ) -> Result<Option<ServiceResponse<T::Body>>, Failed> {
        let Some(compaction) = &self.shared.compaction else {
            return Ok(None);
        };
        if picked.provider != Protocol::Claude || !call.asks_for_compaction() {
            return Ok(None);
        }
        // First, so that nothing is spent on a summary that cannot be sealed.
        let (ring, caller) = (compaction.ring()?, call.known_caller()?);
        let written = match self.continued_summary(call, picked).await? {
            Continued::Written(written) => written,
            Continued::Unusable => match self.declined_summary(call) {
                Some(declined) => return Err(declined),
                None => self.quoted_summary(call, picked, false).await?,
            },
            Continued::TooLong => self.quoted_summary(call, picked, true).await?,
        };
        let model = call.query.model.clone();
        let checkpoint = Checkpoint {
            summary: written.summary,
            model,
            truncated: written.truncated,
        };
        let response = compaction_response(
            &written.answer,
            &call.query.model,
            &checkpoint.seal(&ring, caller)?,
        )?;
        if !call.stream {
            return Ok(Some(json_response(response.to_string().into_bytes())));
        }
        let events = frames_of(&compaction_events(&response));
        Ok(Some(ServiceResponse {
            status: StatusCode::OK,
            headers: stream_headers(),
            body: ServiceBody::Full(Some(events)),
        }))
    }

    /// Ask for the summary as the thread's next turn, which reads the history from Claude's cache.
    /// What the quoted history would not avoid, such as a spent account, is an error.
    async fn continued_summary(&self, call: &Call, picked: &Picked) -> Result<Continued, Failed> {
        let Some(mut request) = cached_summary(&call.body) else {
            return Ok(Continued::Unusable);
        };
        let mut condensed = false;
        loop {
            let answer = match self
                .whole_answer(&call.with_body(request.clone()), picked)
                .await
            {
                Ok(answer) => answer,
                Err(failed) if does_not_fit(&failed) => return Ok(Continued::TooLong),
                Err(failed)
                    if failed.is_request_fault()
                        && matches!(failed.error.status, 400 | 413 | 422) =>
                {
                    return Ok(Continued::Unusable);
                }
                Err(failed) => return Err(failed),
            };
            match read_summary(&answer) {
                Ok(summary) => {
                    return Ok(Continued::Written(Written {
                        answer,
                        summary,
                        truncated: false,
                    }))
                }
                Err(CompactionError::SummaryTooLong(_)) if !condensed => {
                    condense_cached(&mut request);
                    condensed = true;
                }
                Err(error @ CompactionError::SummaryTooLong(_)) => return Err(error.into()),
                Err(_) => return Ok(Continued::Unusable),
            }
        }
    }

    /// Ask for the summary of the history as quoted text. `overflowed` when it is known not to fit.
    async fn quoted_summary(
        &self,
        call: &Call,
        picked: &Picked,
        overflowed: bool,
    ) -> Result<Written, Failed> {
        let reduced = |quoted: &QuotedSummary| -> Result<QuotedSummary, CompactionError> {
            let shorter = quoted_summary(&call.body, Some(reduced_budget(&quoted.request)))?;
            Ok(QuotedSummary {
                truncated: true,
                ..shorter
            })
        };
        let mut quoted = quoted_summary(&call.body, None)?;
        if overflowed {
            quoted = reduced(&quoted)?;
        }
        let mut answer = match self
            .whole_answer(&call.with_body(quoted.request.clone()), picked)
            .await
        {
            Err(failed) if !overflowed && does_not_fit(&failed) => {
                quoted = reduced(&quoted)?;
                self.whole_answer(&call.with_body(quoted.request.clone()), picked)
                    .await?
            }
            answer => answer?,
        };
        let mut summary = read_summary(&answer);
        if matches!(summary, Err(CompactionError::SummaryTooLong(_))) {
            condense_quoted(&mut quoted.request);
            answer = self
                .whole_answer(&call.with_body(quoted.request), picked)
                .await?;
            summary = read_summary(&answer);
        }
        Ok(Written {
            summary: summary?,
            answer,
            truncated: quoted.truncated,
        })
    }

    /// The answer to a call that does not stream.
    async fn whole_answer(&self, call: &Call, picked: &Picked) -> Result<Value, Failed> {
        let answer = match self.send(call, picked).await?.body {
            ServiceBody::Full(bytes) => serde_json::from_slice(&bytes.unwrap_or_default()).ok(),
            ServiceBody::Events(_) => None,
        };
        answer.ok_or_else(|| Failed::cut_off(call.client, "it holds no complete response"))
    }

    /// Have GPT describe the native checkpoints it makes. Never returns: the host keeps one
    /// running beside the server. `warn` gets why a checkpoint has no summary.
    pub async fn write_handoffs(&self, warn: impl Fn(&str) + Send + Sync) {
        let Some(compaction) = &self.shared.compaction else {
            return std::future::pending().await;
        };
        let mut queue = compaction.queue.lock().await;
        let jobs = futures_util::stream::poll_fn(|cx| queue.poll_recv(cx));
        let warn = &warn;
        jobs.for_each_concurrent(HANDOFFS_AT_ONCE, |job| async move {
            if let Err(why) = self.write_in_time(compaction, &job).await {
                warn(&format!("no handoff summary, so moving this task to Claude needs another GPT compaction: {why}"));
            }
        })
        .await;
    }

    async fn write_in_time(&self, compaction: &Compaction, job: &Handoff) -> Result<(), String> {
        let clock = &self.shared.clock;
        let left = job.deadline - clock.now();
        if left <= 0 {
            return Err("it waited too long for its turn".into());
        }
        let work = pin!(self.write_handoff(compaction, job));
        let limit = pin!(async { clock.sleep(left).await });
        match select(work, limit).await {
            Either::Left((written, _)) => written,
            Either::Right(_) => Err("GPT took too long".into()),
        }
    }

    /// Failures are not held against the account, which only did this for the pool.
    async fn write_handoff(&self, compaction: &Compaction, job: &Handoff) -> Result<(), String> {
        let Handoff {
            origin:
                Origin {
                    caller,
                    account_id,
                    model,
                    reasoning,
                    asker,
                },
            native,
            ..
        } = job;
        let ring = compaction.ring().map_err(|error| error.to_string())?;
        if matches!(compaction.store.get(&ring, caller, native), Ok(Some(_))) {
            return Ok(());
        }
        let providers = vec![Protocol::Codex.provider().into()];
        let call = Call {
            operation: Operation::Generate,
            client: Protocol::Codex,
            headers: HeaderMap::new(),
            raw: Vec::new(),
            body: Value::Null,
            stream: false,
            query: RouteQuery {
                providers,
                model: model.clone(),
                ..Default::default()
            },
            caller: None,
            selected: None,
            announce: None,
            asker: asker.clone(),
        };
        let (mut shorter, mut last) = (false, String::new());
        for _ in 0..HANDOFF_TRIES {
            let picked = self.picked(&self.runtime(), account_id.clone());
            let picked = picked.ok_or("the account that made the checkpoint is gone")?;
            let request = handoff_request(model, reasoning.as_ref(), native, shorter);
            let summary = match self.whole_answer(&call.with_body(request), &picked).await {
                Ok(answer) => read_summary(&answer),
                Err(failed) => {
                    // The next try takes the account's token of the moment.
                    let _ = self.renewed(&picked, &failed).await;
                    last = failed.error.detail.message;
                    continue;
                }
            };
            match summary {
                Ok(summary) => {
                    let now = self.shared.clock.now();
                    let stored = compaction
                        .store
                        .put(&ring, caller, native, &summary, model, now);
                    return stored.map_err(|error| error.to_string());
                }
                Err(error) => {
                    shorter |= matches!(error, CompactionError::SummaryTooLong(_));
                    last = error.to_string();
                }
            }
        }
        Err(last)
    }
}

/// Codex compacts with the model it is leaving before it switches to another. When every account
/// for that one is spent, this shape makes it go on with the new model at once.
pub(super) fn switch_error(call: &Call, end: RoundEnd) -> ApiError {
    let RoundEnd { mut error, failure } = end;
    let spent = matches!(
        failure,
        RoundFailure::NoAccount(SelectError::Cooldown { .. })
    );
    if spent && call.leaves_its_model() {
        error.detail.kind = "usage_limit_reached".into();
        if let Some(seconds) = error.detail.extra.get("reset_seconds").cloned() {
            error
                .detail
                .extra
                .insert("resets_in_seconds".into(), seconds);
        }
    }
    error
}

fn is_model_switch(body: &Value) -> bool {
    let metadata = body
        .pointer("/client_metadata/x-codex-turn-metadata")
        .and_then(Value::as_str);
    let Some(turn) = metadata.and_then(|text| serde_json::from_str::<Value>(text).ok()) else {
        return false;
    };
    let compaction = &turn["compaction"];
    body["generate"] != false
        && turn["request_kind"] == "compaction"
        && compaction["trigger"] == "auto"
        && compaction["reason"] == "comp_hash_changed"
        && compaction["phase"] == "pre_turn"
        && compaction["implementation"] == "responses_compaction_v2"
}
