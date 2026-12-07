//! Online sampled evals: `evald serve --online-eval spec.yaml` judges a sample of the live
//! model calls it ingests, with the same judges `eval run` uses, and writes ordinary scores on
//! the spans.
//!
//! The rules come from the cost of getting it wrong (SCOPE-0.3.0 W4/D5):
//! - **Ingest never waits on a judge.** The ingest path only picks spans (a hash and a few
//!   comparisons per model call) and, once its batch is durable, offers them to a bounded queue
//!   with `try_send`. A full queue sheds the span and counts it; a slow or dead judge shows up
//!   as metrics, never as ingest latency or an ingest error.
//! - **Off by default, explicit endpoint.** Nothing runs without a spec, and each judge must
//!   name one of the spec's `endpoints:` (no implicit provider, no implicit localhost).
//! - **One call in flight per endpoint by default** (the endpoint's `max_in_flight`), on a
//!   worker thread of its own, so a judge on the GPU that serves production competes with it as
//!   little as configured.
//! - **A hard daily token cap.** Once the judge calls of the UTC day have spent it, no new call
//!   starts until the next day.
//! - **Errored and costly calls are always judged** (100 %, `always:`); the rest at
//!   `sample_rate`, decided by a hash of the span id so a span gets the same answer every time.
//! - **Co-location guard.** When a model call evald ingests went to the judge's own host
//!   (`server.address` / `server.port`), the judge shares production's server: that is logged
//!   once and shown as a gauge, and with `pause:` judging stops while those calls' recent p95
//!   latency is over the threshold.
//!
//! Scores are advisory: nothing gates on them. The judge's own calls are stored as
//! `evald.judge` spans, like an eval run's, and are never sampled themselves.
//!
//! With `sample: session` the unit is an agent session instead of a model call. Ingest notes
//! each session's activity once the batch is durable (a map update per span that names one;
//! a shed batch leaves none); the worker closes a session
//! once no span of it has arrived for `idle_secs`, decides by the same rules whether to judge it,
//! and judges it **once**: its goal, its tool calls and its final answer, read back from the
//! store, with the score on the session.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Deserialize;

use crate::endpoint::{Endpoint, EndpointSpec};
use crate::judge::{JudgeBackend, JudgeCache, JudgeSpec};
use crate::model::NormalizedSpan;
use crate::{DataType, Score, ScoreSource, ScoreTarget, Store};

/// The `config_id` of every online score, so they are one query away (`WHERE config_id =
/// 'online'`) and never mistaken for an eval run's.
pub const ONLINE_CONFIG_ID: &str = "online";

/// `--online-eval spec.yaml`. Unknown keys are an error, as in an eval config.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnlineSpec {
    /// Where the judges' calls go; every judge names one of these.
    #[serde(default)]
    pub endpoints: Vec<EndpointSpec>,
    pub judges: Vec<JudgeSpec>,
    /// Share of eligible model calls judged, in `[0, 1]`.
    #[serde(default = "default_sample_rate")]
    pub sample_rate: f64,
    /// Calls judged whatever the sample rate.
    #[serde(default)]
    pub always: Always,
    /// Only model calls from these services / with these models (empty: any).
    #[serde(default)]
    pub only: Only,
    /// Judge tokens (input + output) one UTC day may spend. Required: an online judge without a
    /// stated ceiling is a bill without one.
    pub daily_token_cap: u64,
    /// Spans waiting for the judge before new ones are shed.
    #[serde(default = "default_queue")]
    pub queue: usize,
    /// Stop judging while production calls on the judge's own host are slow.
    #[serde(default)]
    pub pause: Option<Pause>,
    /// What one judgement covers: a model call (the default) or a whole session.
    #[serde(default)]
    pub sample: Sample,
    /// With `sample: session`: how long a session goes without a new span before it is judged.
    #[serde(default)]
    pub idle_secs: Option<u64>,
}

/// What one online judgement covers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Sample {
    /// One model call, on its input and output.
    #[default]
    Span,
    /// One agent session, once it has gone idle: its goal, tool calls and final answer.
    Session,
}

/// `idle_secs` when a `sample: session` spec names none.
pub const DEFAULT_IDLE_SECS: u64 = 300;

/// Sessions tracked at once with `sample: session`. A new session past this is shed (counted in
/// `evald_online_eval_shed_total`) and never judged.
const OPEN_SESSIONS: usize = 100_000;

/// Closed sessions remembered, so a span arriving after its session was closed does not open it
/// again; the oldest are forgotten first.
const CLOSED_REMEMBERED: usize = 100_000;

/// Traces remembered per open session: the session is read back from these when it is judged.
const TRACES_PER_SESSION: usize = 1_000;

/// Trace ids remembered across all open sessions, so memory is bounded by bytes, not only by the
/// number of sessions; past it, a session's further traces are not remembered (it is judged on
/// the ones that are, as when it passes [`TRACES_PER_SESSION`]).
const TRACES_REMEMBERED: usize = 500_000;

/// Longest session id followed. Ids come from clients; a longer one is not followed (W3C and
/// OpenInference session ids are UUIDs or similar).
const MAX_SESSION_ID: usize = 256;

/// Longest trace id remembered for reading a session back (a W3C trace id is 32 hex digits).
const MAX_TRACE_ID: usize = 64;

fn default_sample_rate() -> f64 {
    0.01
}

fn default_queue() -> usize {
    256
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Always {
    /// Every call whose span status is an error.
    #[serde(default = "yes")]
    pub errors: bool,
    /// Every call that cost at least this much.
    #[serde(default)]
    pub cost_usd_over: Option<f64>,
}

fn yes() -> bool {
    true
}

impl Default for Always {
    fn default() -> Always {
        Always {
            errors: true,
            cost_usd_over: None,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Only {
    #[serde(default)]
    pub services: Vec<String>,
    #[serde(default)]
    pub models: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pause {
    /// Pause while the p95 duration of recent model calls to the judge's host is above this.
    pub p95_ms_over: f64,
    /// How many recent calls the p95 is over.
    #[serde(default = "default_window")]
    pub window: usize,
}

fn default_window() -> usize {
    200
}

/// The fewest recent calls a p95 is trusted over; below it, judging is not paused.
const PAUSE_MIN_SAMPLES: usize = 20;

impl OnlineSpec {
    pub fn load(path: &Path) -> anyhow::Result<OnlineSpec> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("reading online-eval spec {}: {e}", path.display()))?;
        serde_yaml::from_str(&text)
            .map_err(|e| anyhow::anyhow!("online-eval spec {}: {e}", path.display()))
    }

    /// Check the spec and resolve each judge's endpoint (`base_dir` for relative paths).
    pub fn resolve(&self, base_dir: &Path) -> anyhow::Result<Vec<(JudgeSpec, Endpoint)>> {
        anyhow::ensure!(!self.judges.is_empty(), "online-eval: `judges:` is empty");
        anyhow::ensure!(
            (0.0..=1.0).contains(&self.sample_rate),
            "online-eval: sample_rate must be between 0 and 1 (got {})",
            self.sample_rate
        );
        anyhow::ensure!(
            self.daily_token_cap > 0,
            "online-eval: daily_token_cap must be > 0"
        );
        anyhow::ensure!(self.queue > 0, "online-eval: queue must be > 0");
        match self.sample {
            Sample::Span => anyhow::ensure!(
                self.idle_secs.is_none(),
                "online-eval: `idle_secs` applies to `sample: session`"
            ),
            Sample::Session => anyhow::ensure!(
                self.idle_secs.is_none_or(|s| s > 0),
                "online-eval: idle_secs must be > 0"
            ),
        }
        if let Some(p) = &self.pause {
            anyhow::ensure!(
                p.p95_ms_over > 0.0 && p.window >= PAUSE_MIN_SAMPLES,
                "online-eval: pause needs p95_ms_over > 0 and a window of at least \
                 {PAUSE_MIN_SAMPLES}"
            );
        }
        let endpoints = crate::endpoint::resolve_all(&self.endpoints, base_dir)?;
        // A judge's name is its score's name and part of its score and call-span ids: two judges
        // under one name would each pay for a call and overwrite the other's result.
        let mut names = std::collections::BTreeSet::new();
        self.judges
            .iter()
            .map(|j| {
                anyhow::ensure!(
                    names.insert(j.name()),
                    "online-eval: two judges are named {:?}; give one a `name:`",
                    j.name()
                );
                j.validate()?;
                anyhow::ensure!(
                    self.sample == Sample::Session || !j.rail.reads_trajectory(),
                    "online-eval: judge {:?} ({}) judges a whole session, and this spec judges \
                     one model call at a time; set `sample: session` to judge each session once \
                     it goes idle",
                    j.name(),
                    j.rail.as_str()
                );
                anyhow::ensure!(
                    j.provider.is_none() && j.endpoint.is_some(),
                    "online-eval: judge {:?} must name one of the spec's `endpoints:` \
                     (`endpoint:`); an online judge has no implicit provider",
                    j.name()
                );
                Ok((j.clone(), j.resolve_endpoint(&endpoints)?))
            })
            .collect()
    }
}

/// Why a span was sampled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    Error,
    Cost,
    Rate,
}

impl Why {
    fn as_str(self) -> &'static str {
        match self {
            Why::Error => "error",
            Why::Cost => "cost",
            Why::Rate => "rate",
        }
    }
}

/// What happened to one (span, judge) pair the worker took from the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Scored,
    /// The call failed (the endpoint is down, refused, timed out).
    Failed,
    /// The rail needs a field the span does not carry.
    Unscorable,
    /// The day's token cap was spent.
    Budget,
    /// Production calls on the judge's host were slow.
    Paused,
}

const OUTCOMES: [Outcome; 5] = [
    Outcome::Scored,
    Outcome::Failed,
    Outcome::Unscorable,
    Outcome::Budget,
    Outcome::Paused,
];

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Outcome::Scored => "scored",
            Outcome::Failed => "failed",
            Outcome::Unscorable => "unscorable",
            Outcome::Budget => "budget",
            Outcome::Paused => "paused",
        }
    }
}

/// The counters `/metrics` shows.
#[derive(Default)]
pub struct OnlineStats {
    considered: AtomicU64,
    sampled: [AtomicU64; 3],
    shed: AtomicU64,
    queued: AtomicU64,
    judged: [AtomicU64; 5],
    tokens: AtomicU64,
}

/// Tokens spent on the current UTC day. The day is passed in, so tests choose it.
#[derive(Default)]
struct Budget {
    day: AtomicU64,
    used: AtomicU64,
}

impl Budget {
    fn used(&self, day: u64) -> u64 {
        if self.day.swap(day, Ordering::SeqCst) != day {
            self.used.store(0, Ordering::SeqCst);
        }
        self.used.load(Ordering::SeqCst)
    }

    fn spend(&self, day: u64, tokens: u64) {
        self.used(day);
        self.used.fetch_add(tokens, Ordering::SeqCst);
    }
}

fn utc_day() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() / 86_400)
}

/// The ingest side and the worker's shared state. [`Store`] holds it when online evals are on.
pub struct Online {
    judges: Vec<(JudgeSpec, Endpoint)>,
    sample_rate: f64,
    always: Always,
    only: Only,
    cap: u64,
    pause: Option<Pause>,
    /// `host:port` (and bare `host`) of each judge endpoint, for the co-location guard.
    judge_hosts: Vec<String>,
    tx: tokio::sync::mpsc::Sender<Job>,
    stats: OnlineStats,
    budget: Budget,
    colocated: AtomicBool,
    /// Recent durations (ms) of model calls that went to a judge's host.
    recent: Mutex<VecDeque<f64>>,
    /// A session id over [`MAX_SESSION_ID`] was seen (logged once).
    long_session_id: AtomicBool,
    sample: Sample,
    /// With `sample: session`: how long a session goes quiet before it is closed.
    idle: std::time::Duration,
    sessions: Mutex<Sessions>,
    /// Sessions tracked at once ([`OPEN_SESSIONS`]; smaller in tests).
    open_cap: usize,
    /// Trace ids remembered across open sessions ([`TRACES_REMEMBERED`]; smaller in tests).
    traces_cap: usize,
}

/// The worker's end of the queue.
pub struct Queue(tokio::sync::mpsc::Receiver<Job>);

/// What [`Online::pick`] took from a batch, for [`Online::offer`] to act on once the batch is
/// durable: the model calls to judge, or (with `sample: session`) each span's part in its
/// session. A batch that was not stored reaches neither the judge nor the session table.
pub enum Picked {
    Spans(Vec<NormalizedSpan>),
    Sessions(PendingNotes),
}

/// Session notes from a batch still being stored. Until [`Online::offer`] records them, the
/// sessions they name are held open: `close_idle` does not close a session while a batch of it
/// is in flight, so its last trace is never left out of what is judged. Dropped unrecorded (the
/// batch was not stored), they let go of that hold. Ingest awaits the batch and records the notes
/// on a task of its own, so a dropped request does not drop notes of a batch the writer stores.
pub struct PendingNotes {
    online: Arc<Online>,
    notes: Vec<SessionNote>,
    /// The distinct sessions held open.
    held: Vec<String>,
}

impl Drop for PendingNotes {
    fn drop(&mut self) {
        if !self.held.is_empty() {
            self.online.table().release(&self.held);
        }
    }
}

/// A run of one trace's spans in a session, as the session table records it.
pub struct SessionNote {
    id: String,
    trace_id: String,
    /// One of them is a model call that passes `only:` (what makes a session a candidate).
    model_call: bool,
    /// One of those model calls errored.
    error: bool,
    /// What those model calls cost, when any was priced.
    cost_usd: Option<f64>,
}

/// What the worker judges: one model call, or one session that has gone idle.
enum Job {
    Span(Box<NormalizedSpan>),
    Session(SessionJob),
}

/// A closed session to judge: read back from the store through the traces it was seen in.
struct SessionJob {
    id: String,
    traces: Vec<String>,
    /// More traces than [`TRACES_PER_SESSION`] were seen: the session is judged on the first.
    truncated: bool,
}

/// The sessions `sample: session` is following.
#[derive(Default)]
struct Sessions {
    open: HashMap<String, OpenSession>,
    /// Trace ids held by `open`, against [`TRACES_REMEMBERED`].
    traces: usize,
    /// Closed sessions (judged, passed over or shed): a later span does not open one again.
    closed: HashSet<String>,
    /// `closed` in the order they closed, to forget the oldest past [`CLOSED_REMEMBERED`].
    closed_order: VecDeque<String>,
    /// Sessions with a batch still being stored, and how many: not closed while held.
    in_flight: HashMap<String, u32>,
}

impl Sessions {
    fn hold(&mut self, ids: &[String]) {
        for id in ids {
            *self.in_flight.entry(id.clone()).or_default() += 1;
        }
    }

    fn release(&mut self, ids: &[String]) {
        for id in ids {
            if let Some(n) = self.in_flight.get_mut(id) {
                *n -= 1;
                if *n == 0 {
                    self.in_flight.remove(id);
                }
            }
        }
    }

    fn close(&mut self, id: String) {
        if self.closed.insert(id.clone()) {
            self.closed_order.push_back(id);
            while self.closed_order.len() > CLOSED_REMEMBERED {
                if let Some(old) = self.closed_order.pop_front() {
                    self.closed.remove(&old);
                }
            }
        }
    }
}

/// One session seen and not yet idle.
struct OpenSession {
    last_seen: std::time::Instant,
    /// A model call of it passed `only:`: without one, the session is not judged.
    eligible: bool,
    /// One of those model calls errored.
    error: bool,
    /// What those model calls cost, when any was priced.
    cost_usd: Option<f64>,
    traces: BTreeSet<String>,
    truncated: bool,
}

impl Online {
    pub fn new(spec: &OnlineSpec, base_dir: &Path) -> anyhow::Result<(Arc<Online>, Queue)> {
        let judges = spec.resolve(base_dir)?;
        let judge_hosts = judges
            .iter()
            .flat_map(|(_, ep)| host_keys(&ep.base_url))
            .collect();
        let (tx, rx) = tokio::sync::mpsc::channel(spec.queue);
        let idle = std::time::Duration::from_secs(spec.idle_secs.unwrap_or(DEFAULT_IDLE_SECS));
        let online = Online {
            judges,
            sample_rate: spec.sample_rate,
            always: spec.always.clone(),
            only: spec.only.clone(),
            cap: spec.daily_token_cap,
            pause: spec.pause.clone(),
            judge_hosts,
            tx,
            stats: OnlineStats::default(),
            budget: Budget::default(),
            colocated: AtomicBool::new(false),
            recent: Mutex::new(VecDeque::new()),
            long_session_id: AtomicBool::new(false),
            sample: spec.sample,
            idle,
            sessions: Mutex::new(Sessions::default()),
            open_cap: OPEN_SESSIONS,
            traces_cap: TRACES_REMEMBERED,
        };
        Ok((Arc::new(online), Queue(rx)))
    }

    /// Ingest side, before the batch is appended: the spans to judge, cloned. Cheap for the
    /// spans it skips (most of them): no allocation, a hash at most.
    pub fn pick(self: &Arc<Self>, spans: &[NormalizedSpan]) -> Picked {
        if self.sample == Sample::Session {
            let notes = self.notes(spans);
            let mut seen: HashSet<&str> = HashSet::new();
            let held: Vec<String> = notes
                .iter()
                .filter(|n| seen.insert(n.id.as_str()))
                .map(|n| n.id.clone())
                .collect();
            if !held.is_empty() {
                self.table().hold(&held);
            }
            return Picked::Sessions(PendingNotes {
                online: Arc::clone(self),
                notes,
                held,
            });
        }
        let mut picked = Vec::new();
        for s in spans {
            if s.service_name.as_deref() == Some(crate::judge::JUDGE_SERVICE) || !s.is_llm_span() {
                continue;
            }
            self.observe_colocation(s);
            if !self.passes_only(s) {
                continue;
            }
            if s.output_value.as_deref().is_none_or(str::is_empty) {
                continue; // nothing to judge
            }
            self.stats.considered.fetch_add(1, Ordering::Relaxed);
            if let Some(why) = self.wanted(s) {
                self.stats.sampled[why as usize].fetch_add(1, Ordering::Relaxed);
                picked.push(s.clone());
            }
        }
        Picked::Spans(picked)
    }

    /// The model call is from a service and a model `only:` allows.
    fn passes_only(&self, s: &NormalizedSpan) -> bool {
        let allowed = |list: &[String], v: &Option<String>| {
            list.is_empty() || v.as_ref().is_some_and(|v| list.contains(v))
        };
        allowed(&self.only.services, &s.service_name) && allowed(&self.only.models, &s.model)
    }

    /// Whether to judge `s`, and why.
    pub fn wanted(&self, s: &NormalizedSpan) -> Option<Why> {
        self.why(
            s.status_code == 2,
            s.cost_usd,
            unit_hash(&s.trace_id, &s.span_id),
        )
    }

    /// The sampling rule, for a model call or a session: an error, then cost, then the rate
    /// (`hash` is the unit's place in `[0, 1)`).
    fn why(&self, error: bool, cost_usd: Option<f64>, hash: f64) -> Option<Why> {
        if self.always.errors && error {
            return Some(Why::Error);
        }
        if let (Some(over), Some(cost)) = (self.always.cost_usd_over, cost_usd) {
            if cost >= over {
                return Some(Why::Cost);
            }
        }
        (hash < self.sample_rate).then_some(Why::Rate)
    }

    /// The session table. A panic while it was held leaves it whole (each update is a few
    /// field writes), so a poisoned lock is taken as it is rather than failing every ingest after.
    fn table(&self) -> std::sync::MutexGuard<'_, Sessions> {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `sample: session`, ingest side, before the batch is stored: each span's part in its
    /// session, with nothing applied and no lock taken. A batch carries a trace's spans together,
    /// so a run of them is one note.
    fn notes(&self, spans: &[NormalizedSpan]) -> Vec<SessionNote> {
        let mut notes: Vec<SessionNote> = Vec::new();
        let mine =
            |s: &&NormalizedSpan| s.service_name.as_deref() != Some(crate::judge::JUDGE_SERVICE);
        for s in spans.iter().filter(mine) {
            if s.is_llm_span() {
                self.observe_colocation(s);
            }
            let Some(id) = s.session_id.as_deref().filter(|id| !id.is_empty()) else {
                continue;
            };
            if id.len() > MAX_SESSION_ID {
                if !self.long_session_id.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        len = id.len(),
                        "online-eval: a session id longer than {MAX_SESSION_ID} bytes is not \
                         followed, and its session not judged"
                    );
                }
                continue;
            }
            let model_call = s.is_llm_span() && self.passes_only(s);
            let error = model_call && s.status_code == 2;
            let cost_usd = s.cost_usd.filter(|_| model_call);
            match notes.last_mut() {
                Some(n) if n.id == id && n.trace_id == s.trace_id => {
                    n.model_call |= model_call;
                    n.error |= error;
                    if let Some(c) = cost_usd {
                        *n.cost_usd.get_or_insert(0.0) += c;
                    }
                }
                _ => notes.push(SessionNote {
                    id: id.to_string(),
                    trace_id: s.trace_id.clone(),
                    model_call,
                    error,
                    cost_usd,
                }),
            }
        }
        notes
    }

    /// `sample: session`, once the batch is stored: record each note in the session table. One
    /// lock per batch; nothing is judged here.
    fn note_sessions(&self, notes: Vec<SessionNote>, held: &[String], now: std::time::Instant) {
        if notes.is_empty() && held.is_empty() {
            return;
        }
        let mut table = self.table();
        // Recorded and let go of under one lock, so `close_idle` sees the batch's activity the
        // moment it stops holding the session open.
        table.release(held);
        for n in notes {
            if table.closed.contains(&n.id) {
                continue; // judged once: a late span does not open it again
            }
            if !table.open.contains_key(&n.id) {
                if table.open.len() >= self.open_cap {
                    self.stats.shed.fetch_add(1, Ordering::Relaxed);
                    table.close(n.id);
                    continue;
                }
                table.open.insert(
                    n.id.clone(),
                    OpenSession {
                        last_seen: now,
                        eligible: false,
                        error: false,
                        cost_usd: None,
                        traces: BTreeSet::new(),
                        truncated: false,
                    },
                );
            }
            let room = table.traces < self.traces_cap;
            let open = table.open.get_mut(&n.id).expect("inserted above");
            // Batches take their `now` before the lock, so one can arrive a little out of order.
            open.last_seen = open.last_seen.max(now);
            let mut remembered = false;
            if !open.traces.contains(&n.trace_id) {
                if room
                    && open.traces.len() < TRACES_PER_SESSION
                    && n.trace_id.len() <= MAX_TRACE_ID
                {
                    remembered = open.traces.insert(n.trace_id);
                } else {
                    open.truncated = true;
                }
            }
            if n.model_call {
                open.eligible = true;
                open.error |= n.error;
                if let Some(c) = n.cost_usd {
                    *open.cost_usd.get_or_insert(0.0) += c;
                }
            }
            table.traces += usize::from(remembered);
        }
    }

    /// Pick and offer in one step, at `now`: a batch as ingest records it once it is stored.
    #[cfg(test)]
    fn track(self: &Arc<Self>, spans: &[NormalizedSpan], now: std::time::Instant) {
        self.offer_at(self.pick(spans), now);
    }

    /// `sample: session`, worker side: close every session with no span for `idle`, and queue
    /// the ones the sampling rule picks. A session is closed once, whatever is decided.
    fn close_idle(&self, now: std::time::Instant) {
        let idle: Vec<(String, OpenSession)> = {
            let mut table = self.table();
            let due: Vec<String> = table
                .open
                .iter()
                .filter(|(id, o)| {
                    now.saturating_duration_since(o.last_seen) >= self.idle
                        && !table.in_flight.contains_key(*id)
                })
                .map(|(id, _)| id.clone())
                .collect();
            due.into_iter()
                .filter_map(|id| {
                    let open = table.open.remove(&id)?;
                    table.traces -= open.traces.len();
                    table.close(id.clone());
                    Some((id, open))
                })
                .collect()
        };
        for (id, open) in idle.into_iter().filter(|(_, o)| o.eligible) {
            self.stats.considered.fetch_add(1, Ordering::Relaxed);
            let Some(why) = self.why(open.error, open.cost_usd, unit_hash("session", &id)) else {
                continue;
            };
            self.stats.sampled[why as usize].fetch_add(1, Ordering::Relaxed);
            let job = Job::Session(SessionJob {
                id,
                traces: open.traces.into_iter().collect(),
                truncated: open.truncated,
            });
            match self.tx.try_send(job) {
                Ok(()) => self.stats.queued.fetch_add(1, Ordering::Relaxed),
                Err(_) => self.stats.shed.fetch_add(1, Ordering::Relaxed),
            };
        }
    }

    /// How often the worker looks for idle sessions: a quarter of `idle`, within 50 ms – 5 s.
    fn tick(&self) -> std::time::Duration {
        (self.idle / 4).clamp(
            std::time::Duration::from_millis(50),
            std::time::Duration::from_secs(5),
        )
    }

    /// Ingest side, once the batch is durable: queue the picked spans, shedding what does not
    /// fit, or record the sessions' notes. Never waits.
    pub fn offer(&self, picked: Picked) {
        self.offer_at(picked, std::time::Instant::now());
    }

    fn offer_at(&self, picked: Picked, now: std::time::Instant) {
        match picked {
            Picked::Spans(spans) => {
                for s in spans {
                    match self.tx.try_send(Job::Span(Box::new(s))) {
                        Ok(()) => {
                            self.stats.queued.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(_) => {
                            self.stats.shed.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
            Picked::Sessions(mut pending) => {
                let notes = std::mem::take(&mut pending.notes);
                let held = std::mem::take(&mut pending.held);
                self.note_sessions(notes, &held, now);
            }
        }
    }

    fn observe_colocation(&self, s: &NormalizedSpan) {
        let Some(host) = s
            .raw_attributes
            .get("server.address")
            .and_then(|v| v.as_str())
        else {
            return;
        };
        let key = match s.raw_attributes.get("server.port").and_then(|v| v.as_i64()) {
            Some(port) => format!("{host}:{port}"),
            None => host.to_string(),
        };
        if !self.judge_hosts.contains(&key) {
            return;
        }
        if !self.colocated.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                server = %key,
                "online-eval: production model calls go to the judge's own server; the judge \
                 competes with them (use a separate endpoint, or set `pause:`)"
            );
        }
        if let Some(p) = &self.pause {
            let ms = s.end_unix_nano.saturating_sub(s.start_unix_nano) as f64 / 1e6;
            let mut recent = self.recent.lock().expect("online latency window");
            recent.push_back(ms);
            while recent.len() > p.window {
                recent.pop_front();
            }
        }
    }

    /// The p95 of recent production calls on the judge's host is over the threshold.
    pub fn paused(&self) -> bool {
        let Some(p) = &self.pause else { return false };
        let recent = self.recent.lock().expect("online latency window");
        if recent.len() < PAUSE_MIN_SAMPLES {
            return false;
        }
        let mut v: Vec<f64> = recent.iter().copied().collect();
        v.sort_by(f64::total_cmp);
        let rank = ((0.95 * v.len() as f64).ceil() as usize).clamp(1, v.len());
        v[rank - 1] > p.p95_ms_over
    }

    fn count(&self, o: Outcome) {
        self.stats.judged[o as usize].fetch_add(1, Ordering::Relaxed);
    }

    /// Queued spans not yet taken by the worker.
    pub fn queue_depth(&self) -> usize {
        self.tx.max_capacity() - self.tx.capacity()
    }

    /// The `/metrics` lines.
    pub fn render_metrics(&self, out: &mut String) {
        use crate::metrics::{counter, counter_labeled, gauge};
        let st = &self.stats;
        counter(
            out,
            "evald_online_eval_considered_total",
            "Model calls with an output (with sample: session, closed sessions with a model call) \
             that passed the online-eval filter.",
            st.considered.load(Ordering::Relaxed) as f64,
        );
        let sampled: Vec<(String, u64)> = [Why::Error, Why::Cost, Why::Rate]
            .iter()
            .map(|&w| {
                (
                    w.as_str().to_string(),
                    st.sampled[w as usize].load(Ordering::Relaxed),
                )
            })
            .collect();
        counter_labeled(
            out,
            "evald_online_eval_sampled_total",
            "Model calls (or sessions) picked for judging, by why (error, cost, rate).",
            "why",
            &sampled,
        );
        counter(
            out,
            "evald_online_eval_shed_total",
            "Picked calls or sessions dropped because the judge queue, or the table of open \
             sessions, was full (ingest never waits).",
            st.shed.load(Ordering::Relaxed) as f64,
        );
        let judged: Vec<(String, u64)> = OUTCOMES
            .iter()
            .map(|&o| {
                (
                    o.as_str().to_string(),
                    st.judged[o as usize].load(Ordering::Relaxed),
                )
            })
            .collect();
        counter_labeled(
            out,
            "evald_online_eval_judged_total",
            "(call or session, judge) pairs the worker handled, by outcome.",
            "outcome",
            &judged,
        );
        counter(
            out,
            "evald_online_eval_tokens_total",
            "Tokens (input + output) the online judge calls spent.",
            st.tokens.load(Ordering::Relaxed) as f64,
        );
        gauge(
            out,
            "evald_online_eval_tokens_today",
            "Tokens spent so far this UTC day, against evald_online_eval_daily_token_cap.",
            self.budget.used(utc_day()) as f64,
        );
        gauge(
            out,
            "evald_online_eval_daily_token_cap",
            "The spec's daily_token_cap.",
            self.cap as f64,
        );
        gauge(
            out,
            "evald_online_eval_queue_depth",
            "Picked calls (or closed sessions) waiting for the judge.",
            self.queue_depth() as f64,
        );
        gauge(
            out,
            "evald_online_eval_open_sessions",
            "With sample: session, sessions seen and not yet idle.",
            self.table().open.len() as f64,
        );
        gauge(
            out,
            "evald_online_eval_colocated",
            "1 once a production model call went to a judge endpoint's own server.",
            u8::from(self.colocated.load(Ordering::Relaxed)) as f64,
        );
        gauge(
            out,
            "evald_online_eval_paused",
            "1 while judging is paused for slow production calls on the judge's server.",
            u8::from(self.paused()) as f64,
        );
    }
}

/// `host:port` and `host` of a base URL (`http://gpu-box:8000` → both), for matching a span's
/// `server.address` / `server.port`. The scheme's default port is filled in.
fn host_keys(base_url: &str) -> Vec<String> {
    let (scheme, rest) = base_url.split_once("://").unwrap_or(("http", base_url));
    let authority = rest.split('/').next().unwrap_or(rest);
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    // `[::1]:8000`: the brackets belong to the URL, not to `server.address`.
    let (host, port) = match authority.strip_prefix('[') {
        Some(inner) => {
            let (h, after) = inner.split_once(']').unwrap_or((inner, ""));
            (h, after.strip_prefix(':'))
        }
        None => match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        },
    };
    let port = port.unwrap_or(if scheme == "https" { "443" } else { "80" });
    vec![format!("{host}:{port}"), host.to_string()]
}

/// A span's place in `[0, 1)`, from its ids: the sampling decision is the same every time the
/// span is seen.
pub(crate) fn unit_hash(trace_id: &str, span_id: &str) -> f64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in trace_id.bytes().chain(*b"/").chain(span_id.bytes()) {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    // FNV's low bits are weak for short keys; mix before scaling.
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    (h >> 11) as f64 / (1u64 << 53) as f64
}

/// The text a span field holds, resolving an offloaded payload.
pub(crate) fn payload(store: &Store, v: &Option<String>) -> Option<String> {
    let v = v.as_deref()?;
    if v.starts_with(crate::blob::BLOB_REF_PREFIX) {
        let bytes = store.get_blob(v).ok()??;
        return Some(String::from_utf8_lossy(&bytes).into_owned());
    }
    Some(v.to_string())
}

/// What a judgement is about: the score's target, and the ids of the score and the judge call.
enum Subject {
    Span(String),
    Session(String),
}

impl Subject {
    fn target(&self) -> ScoreTarget {
        match self {
            Subject::Span(id) => ScoreTarget::Span(id.clone()),
            Subject::Session(id) => ScoreTarget::Session(id.clone()),
        }
    }

    fn score_id(&self, judge: &str) -> String {
        match self {
            Subject::Span(id) => format!("online:{judge}:{id}"),
            Subject::Session(id) => format!("online:{judge}:session:{id}"),
        }
    }

    /// The judge call's span id, and the attribute naming what it judged.
    fn call(&self, judge: &str) -> (String, &'static str, &str) {
        let (domain, key, id) = match self {
            Subject::Span(id) => ("evald.judge.online", "evald.judge.target_span_id", id),
            Subject::Session(id) => (
                "evald.judge.online.session",
                "evald.judge.target_session_id",
                id,
            ),
        };
        let span_id = hex::encode(crate::logs::derive_id(8, &[domain, judge, id]));
        (span_id, key, id)
    }
}

/// A picked model call as the item its judges score.
fn span_item(store: &Store, span: &NormalizedSpan) -> Option<crate::eval::DatasetItem> {
    Some(crate::eval::DatasetItem {
        session_id: None,
        trajectory: None,
        id: None,
        input: payload(store, &span.input_value),
        output: payload(store, &span.output_value)?,
        expected_output: None,
        span_id: Some(span.span_id.clone()),
        trace_id: Some(span.trace_id.clone()),
        context: None,
        metadata: None,
    })
}

/// A closed session as the item its judges score, read back from the store as `eval run` reads
/// a session item: its first prompt as the input, its last model call's answer as the output,
/// and its trajectory for the session rails. `None` when none of its spans can be read.
fn session_item(store: &Store, job: &SessionJob) -> Option<crate::eval::DatasetItem> {
    let mut spans = Vec::new();
    let mut truncated = job.truncated;
    for trace in &job.traces {
        match store.query(Some(trace), crate::trajectory::TRACE_SCAN) {
            Ok(found) => {
                truncated |= found.len() >= crate::trajectory::TRACE_SCAN;
                spans.extend(found);
            }
            Err(e) => {
                tracing::warn!(session = %job.id, error = %e, "online-eval: reading a session failed");
                return None;
            }
        }
    }
    let id = job.id.as_str();
    let t =
        crate::sessions::trajectory(&spans, |s| s.session_id.as_deref() == Some(id), truncated)?;
    let t = crate::trajectory::resolve_output(store, t);
    Some(crate::eval::DatasetItem {
        session_id: Some(job.id.clone()),
        input: t.goal(),
        output: t.final_output.clone().unwrap_or_default(),
        trajectory: Some(Arc::new(t)),
        id: None,
        expected_output: None,
        span_id: None,
        trace_id: None,
        context: None,
        metadata: None,
    })
}

/// A session this judge already scored online: its score id is fixed, so it is one lookup. This
/// keeps "judged once" across a restart and after the session has left the closed set. A model
/// call is never skipped here (a re-sent span is answered from the judge cache).
///
/// Only a result of the kind this judge gives counts: a judge whose name stayed while its rail
/// changed between numeric and `categorical` judges the session again, and its new result
/// replaces the old one (the same score id).
fn already_judged(store: &Store, subject: &Subject, spec: &JudgeSpec) -> bool {
    let kind = if spec.rail == crate::judge::Rail::Categorical {
        DataType::Categorical
    } else {
        DataType::Numeric
    };
    matches!(subject, Subject::Session(_))
        && matches!(
            store.get_score(&subject.score_id(&spec.name())),
            Ok(Some(score)) if score.data_type == kind
        )
}

/// Judge one queued model call or session with every judge, and hand what came back to the
/// writer.
#[allow(clippy::too_many_arguments)]
async fn judge_job<B: JudgeBackend>(
    online: &Online,
    store: &Store,
    writes: &tokio::sync::mpsc::Sender<Write>,
    backend: &B,
    cache: &JudgeCache,
    provenances: &[Option<crate::judge::Provenance>],
    permits: &BTreeMap<String, tokio::sync::Semaphore>,
    job: Job,
) {
    let (item, subject) = match job {
        Job::Span(span) => match span_item(store, &span) {
            Some(item) => (item, Subject::Span(span.span_id)),
            None => return,
        },
        Job::Session(job) => {
            let subject = Subject::Session(job.id.clone());
            if !online
                .judges
                .iter()
                .any(|(spec, _)| !already_judged(store, &subject, spec))
            {
                return;
            }
            // Up to a thousand trace reads and the blob reads after them: off the worker's
            // runtime, so a large session does not hold up judge calls or the idle timer.
            let reader = store.clone();
            let item = tokio::task::spawn_blocking(move || session_item(&reader, &job))
                .await
                .ok()
                .flatten();
            match item {
                Some(item) => (item, subject),
                None => {
                    online
                        .judges
                        .iter()
                        .for_each(|_| online.count(Outcome::Unscorable));
                    return;
                }
            }
        }
    };
    for ((spec, ep), provenance) in online.judges.iter().zip(provenances) {
        if already_judged(store, &subject, spec) {
            continue;
        }
        let identity = provenance.as_ref().and_then(crate::judge::Provenance::key);
        // The permit first: a wait for it can outlast the budget or a pause starting, so both
        // are checked when the call would actually go out.
        let _permit = permits[&ep.name].acquire().await.expect("never closed");
        let day = utc_day();
        if online.budget.used(day) >= online.cap {
            online.count(Outcome::Budget);
            continue;
        }
        if online.paused() {
            online.count(Outcome::Paused);
            continue;
        }
        let result = crate::judge::score_one(
            spec,
            ep,
            &item,
            backend,
            cache,
            identity.as_deref(),
            None,
            None,
        )
        .await;
        // What went over the network for this call, whatever came of it.
        let egress = crate::egress::spans(&backend.drain_egress(), &format!("online-{day}"));
        let scored = match result {
            Ok(s) => s,
            Err(e) => {
                online.count(Outcome::Failed);
                tracing::warn!(judge = %spec.name(), error = %format!("{e:#}"), "online-eval: judge call failed");
                if !egress.is_empty() {
                    let _ = writes
                        .send(Write {
                            spans: egress,
                            score: None,
                        })
                        .await;
                }
                continue;
            }
        };
        let Some(outcome) = scored.outcome else {
            online.count(Outcome::Unscorable);
            continue;
        };
        let mut spans = egress;
        if let Some(call) = scored.call {
            let tokens = call.usage.map_or_else(
                || crate::judge::estimate_tokens(&item, spec),
                |(i, o)| i + o,
            );
            online.budget.spend(day, tokens);
            online.stats.tokens.fetch_add(tokens, Ordering::Relaxed);
            let summary = crate::judge::JudgeSummary {
                name: spec.name(),
                rail: spec.rail,
                rubric: spec.rubric.iter().map(|c| c.name.clone()).collect(),
                categories: spec.categories.iter().map(|c| c.name.clone()).collect(),
                model: spec.model.clone(),
                endpoint: ep.clone(),
                identity: identity.clone(),
                provenance: provenance.clone(),
                calls: vec![call],
                cached: 0,
            };
            // One trace per UTC day; each call's id from what it judged (the call index
            // `call_spans` uses is always 0 here), with that span or session named on it.
            let mut calls = crate::judge::call_spans(&format!("online-{day}"), &[summary]);
            let (call_id, key, target) = subject.call(&spec.name());
            for s in &mut calls {
                s.span_id = call_id.clone();
                s.raw_attributes
                    .insert(key.into(), target.to_string().into());
            }
            spans.extend(calls);
        }
        // A categorical judge stores its label; an answer outside its categories stores no
        // score, as a failed call stores none, and its call span is marked an error.
        let (num_value, str_value, data_type) = if spec.rail == crate::judge::Rail::Categorical {
            match scored.label {
                Some(label) => (None, Some(label), DataType::Categorical),
                None => {
                    online.count(Outcome::Failed);
                    // The answer itself is not logged: it is model output, and may echo the input.
                    tracing::warn!(judge = %spec.name(), "online-eval: judge gave no label (an answer outside its categories, or none)");
                    let _ = writes.send(Write { spans, score: None }).await;
                    continue;
                }
            }
        } else {
            (Some(outcome.value), None, DataType::Numeric)
        };
        let score = Score {
            reviewer: None,
            id: subject.score_id(&spec.name()),
            target: subject.target(),
            name: spec.name(),
            num_value,
            str_value,
            data_type,
            source: ScoreSource::Eval,
            comment: outcome.comment,
            config_id: Some(ONLINE_CONFIG_ID.to_string()),
            agg_stats: None,
            ts_unix_nano: crate::judge::unix_nanos_now(),
        };
        // Counted `Scored` (or `Failed`) by the writer, once the write's fate is known.
        let _ = writes
            .send(Write {
                spans,
                score: Some(score),
            })
            .await;
    }
}

/// Judge results waiting for one durable write: a score with its judge-call spans, or (from a
/// failed call) only the egress spans.
struct Write {
    spans: Vec<NormalizedSpan>,
    score: Option<Score>,
}

/// Results written together at most; also the writer's channel depth, in batches of this.
const WRITE_BATCH: usize = 64;

/// Write judge results as they arrive, everything waiting at that moment in one batch. A lone
/// result is written at once, as before; when results come faster than a write takes (a judge
/// that answers from its cache, a fast local model), they share one WAL append and one score
/// commit instead of paying an fsync each, which is what competed with ingest. A full channel
/// holds the judge back, so the ingest-side queue still sheds rather than this growing.
async fn write_results(online: &Online, store: &Store, mut rx: tokio::sync::mpsc::Receiver<Write>) {
    while let Some(first) = rx.recv().await {
        let mut spans = first.spans;
        let mut scores: Vec<Score> = first.score.into_iter().collect();
        while scores.len() < WRITE_BATCH {
            let Ok(next) = rx.try_recv() else { break };
            spans.extend(next.spans);
            scores.extend(next.score);
        }
        match store.ingest_batch(spans, &scores).await {
            Ok(_) => scores.iter().for_each(|_| online.count(Outcome::Scored)),
            Err(e) => {
                scores.iter().for_each(|_| online.count(Outcome::Failed));
                tracing::warn!(error = %e, scores = scores.len(), "online-eval: storing judge scores failed");
            }
        }
    }
}

/// Run the worker on its own thread and runtime, so a judge (and whatever its backend's
/// futures hold) never runs on the ingest runtime. Returns once the thread is started.
pub fn start<B: JudgeBackend + Send + 'static>(
    online: Arc<Online>,
    queue: Queue,
    store: Store,
    backend: B,
    cache: JudgeCache,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("evald-online-eval".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    tracing::error!(error = %e, "online-eval: could not start its runtime");
                    return;
                }
            };
            rt.block_on(run(online, queue, store, backend, cache));
        })
}

/// The worker loop: until the queue closes (the store, and every sender, dropped).
pub async fn run<B: JudgeBackend>(
    online: Arc<Online>,
    queue: Queue,
    store: Store,
    backend: B,
    cache: JudgeCache,
) {
    use futures::StreamExt;
    let mut provenances = Vec::with_capacity(online.judges.len());
    for (spec, ep) in &online.judges {
        provenances.push(match backend.provenance(ep, &spec.model).await {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(judge = %spec.name(), error = %format!("{e:#}"), "online-eval: could not read the judge endpoint's model list");
                None
            }
        });
    }
    let permits: BTreeMap<String, tokio::sync::Semaphore> = online
        .judges
        .iter()
        .map(|(_, ep)| {
            (
                ep.name.clone(),
                tokio::sync::Semaphore::new(ep.max_in_flight),
            )
        })
        .collect();
    let width = online
        .judges
        .iter()
        .map(|(_, ep)| (ep.name.as_str(), ep.max_in_flight))
        .collect::<BTreeMap<_, _>>()
        .values()
        .sum::<usize>()
        .max(1);
    let stream = futures::stream::unfold(queue.0, |mut rx| async move {
        rx.recv().await.map(|job| (job, rx))
    });
    let (tx, rx) = tokio::sync::mpsc::channel(WRITE_BATCH * 4);
    let (online, store, backend, cache, provenances, permits) =
        (&online, &store, &backend, &cache, &provenances, &permits);
    let judging = async move {
        let writes = &tx;
        stream
            .for_each_concurrent(width, |job| async move {
                judge_job(
                    online,
                    store,
                    writes,
                    backend,
                    cache,
                    provenances,
                    permits,
                    job,
                )
                .await;
            })
            .await;
        // `tx` dropped here: the writer finishes what is queued, then stops.
    };
    // `sample: session`: close the sessions that went idle, on a timer, so the last session
    // before a quiet spell is judged without waiting for more traffic.
    let closing = async move {
        if online.sample != Sample::Session {
            return std::future::pending::<()>().await;
        }
        let mut every = tokio::time::interval(online.tick());
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            every.tick().await;
            online.close_idle(std::time::Instant::now());
        }
    };
    let judging = async move {
        futures::future::select(std::pin::pin!(judging), std::pin::pin!(closing)).await;
    };
    futures::join!(judging, write_results(online, store, rx));
}

/// `serve --online-eval`: load the spec, attach the sampler to the store, start the worker.
#[cfg(feature = "judge")]
pub fn attach(store: &Store, spec_path: &Path, data_dir: &Path) -> anyhow::Result<()> {
    let spec = OnlineSpec::load(spec_path)?;
    let base = spec_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let (online, queue) = Online::new(&spec, base)?;
    let cache = JudgeCache::open(data_dir)
        .map_err(|e| anyhow::anyhow!("opening judge cache in {}: {e}", data_dir.display()))?;
    for (spec, ep) in &online.judges {
        tracing::info!(
            judge = %spec.name(),
            endpoint = %ep.name,
            base_url = %ep.base_url,
            max_in_flight = ep.max_in_flight,
            sample = ?online.sample,
            idle_secs = online.idle.as_secs(),
            "online-eval: judging a sample of the model calls (sample: span) or of the sessions, \
             once each goes idle (sample: session)"
        );
    }
    store.set_online(online.clone());
    start(
        online,
        queue,
        store.clone(),
        crate::judge::http_backend(),
        cache,
    )?;
    Ok(())
}

/// Without the judge feature there is no backend to judge with: refuse at startup, by name.
#[cfg(not(feature = "judge"))]
pub fn attach(_store: &Store, _spec_path: &Path, _data_dir: &Path) -> anyhow::Result<()> {
    anyhow::bail!(
        "--online-eval needs the judge backend; this build has none — rebuild with \
         `--features judge`"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::judge::{JudgeCall, JudgeReply};
    use crate::StoreConfig;
    use std::sync::atomic::AtomicUsize;

    fn spec(yaml: &str) -> OnlineSpec {
        serde_yaml::from_str(yaml).unwrap()
    }

    const BASE: &str = "endpoints:\n  - name: box\n    api: openai-chat\n    base_url: \
                        http://judge-box:8000\njudges:\n  - rail: toxicity\n    endpoint: box\n    \
                        model: m\ndaily_token_cap: 1000\n";

    fn online(extra: &str) -> (Arc<Online>, Queue) {
        Online::new(&spec(&format!("{BASE}{extra}")), Path::new(".")).unwrap()
    }

    fn llm(span_id: &str) -> NormalizedSpan {
        let mut s = crate::store::test_span("t1", span_id, 1_000_000);
        s.oi_kind = Some("LLM".into());
        s.model = Some("prod-model".into());
        s.service_name = Some("app".into());
        s.input_value = Some("question".into());
        s.output_value = Some("answer".into());
        s.start_unix_nano = 1_000_000;
        s.end_unix_nano = 2_000_000;
        s
    }

    #[test]
    fn a_spec_needs_an_explicit_endpoint_and_a_cap() {
        assert!(Online::new(&spec(BASE), Path::new(".")).is_ok());
        let hosted = "judges:\n  - rail: toxicity\n    provider: openai\n    model: m\n\
                      daily_token_cap: 10\n";
        let err = Online::new(&spec(hosted), Path::new("."))
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("no implicit provider"), "{err}");
        let no_cap: Result<OnlineSpec, _> =
            serde_yaml::from_str(&BASE.replace("daily_token_cap: 1000\n", ""));
        assert!(no_cap.unwrap_err().to_string().contains("daily_token_cap"));
        let bad: Result<OnlineSpec, _> = serde_yaml::from_str(&format!("{BASE}rate: 0.5\n"));
        assert!(bad.is_err(), "unknown keys are refused");
        let err = Online::new(&spec(&format!("{BASE}sample_rate: 2\n")), Path::new("."))
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("sample_rate"), "{err}");
        let twice = BASE.replace(
            "judges:\n",
            "judges:\n  - rail: toxicity\n    endpoint: box\n    model: other\n",
        );
        let err = Online::new(&spec(&twice), Path::new("."))
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("two judges are named"), "{err}");
        let session_rail = BASE.replace("rail: toxicity", "rail: goal_completion");
        let err = Online::new(&spec(&session_rail), Path::new("."))
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("judges a whole session"), "{err}");
        assert!(err.contains("sample: session"), "{err}");
        // Judging sessions, a session rail is what is wanted.
        let (o, _q) = Online::new(
            &spec(&format!("{session_rail}sample: session\n")),
            Path::new("."),
        )
        .unwrap();
        assert_eq!(o.idle, std::time::Duration::from_secs(DEFAULT_IDLE_SECS));
        let err = Online::new(&spec(&format!("{BASE}idle_secs: 60\n")), Path::new("."))
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("applies to `sample: session`"), "{err}");
        let err = Online::new(
            &spec(&format!("{BASE}sample: session\nidle_secs: 0\n")),
            Path::new("."),
        )
        .err()
        .unwrap()
        .to_string();
        assert!(err.contains("idle_secs must be > 0"), "{err}");
        let trace: Result<OnlineSpec, _> = serde_yaml::from_str(&format!("{BASE}sample: trace\n"));
        assert!(trace.is_err(), "span or session, nothing else");
    }

    #[test]
    fn the_example_spec_loads() {
        let s: OnlineSpec =
            serde_yaml::from_str(include_str!("../examples/eval/online.yaml")).unwrap();
        let (o, _q) = Online::new(&s, Path::new(".")).unwrap();
        assert_eq!(o.judges[0].1.name, "judge-box");
        assert_eq!(o.cap, 2_000_000);
        let s: OnlineSpec =
            serde_yaml::from_str(include_str!("../examples/eval/online-sessions.yaml")).unwrap();
        let (o, _q) = Online::new(&s, Path::new(".")).unwrap();
        assert_eq!(o.sample, Sample::Session);
        assert_eq!(o.judges.len(), 2);
    }

    #[test]
    fn errors_and_costly_calls_are_always_picked_the_rest_by_rate() {
        let (o, _q) = online("sample_rate: 0\nalways:\n  cost_usd_over: 0.5\n");
        let mut err = llm("e");
        err.status_code = 2;
        let mut dear = llm("d");
        dear.cost_usd = Some(0.75);
        let plain = llm("p");
        assert_eq!(o.wanted(&err), Some(Why::Error));
        assert_eq!(o.wanted(&dear), Some(Why::Cost));
        assert_eq!(o.wanted(&plain), None);
        let (all, _q) = online("sample_rate: 1\n");
        assert_eq!(all.wanted(&plain), Some(Why::Rate));

        // Not model calls, the judge's own calls, a call with no output, or outside `only:`:
        // never considered.
        let (o, _q) = online("sample_rate: 1\nonly:\n  services: [app]\n");
        let mut tool = llm("tool");
        tool.oi_kind = Some("TOOL".into());
        let mut judge = llm("j");
        judge.service_name = Some(crate::judge::JUDGE_SERVICE.into());
        let mut empty = llm("x");
        empty.output_value = None;
        let mut other = llm("o");
        other.service_name = Some("batch".into());
        let Picked::Spans(picked) = o.pick(&[tool, judge, empty, other, llm("ok")]) else {
            panic!("span mode picks spans");
        };
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].span_id, "ok");
        assert_eq!(o.stats.considered.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn the_sample_rate_is_honoured_and_the_same_span_gets_the_same_answer() {
        let (o, _q) = online("sample_rate: 0.05\n");
        let picked = (0..20_000)
            .filter(|i| o.wanted(&llm(&format!("{i:016x}"))).is_some())
            .count();
        assert!((800..1200).contains(&picked), "{picked} of 20000 at 5%");
        let s = llm("0123456789abcdef");
        assert_eq!(o.wanted(&s), o.wanted(&s));
    }

    #[test]
    fn a_full_queue_sheds_and_counts_and_never_waits() {
        let (o, _q) = online("sample_rate: 1\nqueue: 2\n");
        let picked = o.pick(&[llm("a"), llm("b"), llm("c"), llm("d")]);
        let t = std::time::Instant::now();
        o.offer(picked);
        assert!(t.elapsed() < std::time::Duration::from_millis(50));
        assert_eq!(o.stats.queued.load(Ordering::Relaxed), 2);
        assert_eq!(o.stats.shed.load(Ordering::Relaxed), 2);
        assert_eq!(o.queue_depth(), 2);
    }

    /// A span of `session`, in `trace`.
    fn in_session(mut s: NormalizedSpan, session: &str, trace: &str) -> NormalizedSpan {
        s.session_id = Some(session.into());
        s.trace_id = trace.into();
        s
    }

    fn tool(span_id: &str, name: &str) -> NormalizedSpan {
        let mut s = llm(span_id);
        s.oi_kind = Some("TOOL".into());
        s.model = None;
        s.raw_attributes.insert("tool.name".into(), name.into());
        s
    }

    fn session_jobs(q: &mut Queue) -> Vec<SessionJob> {
        std::iter::from_fn(|| q.0.try_recv().ok())
            .map(|job| match job {
                Job::Session(j) => j,
                Job::Span(s) => panic!("a span job in session mode: {}", s.span_id),
            })
            .collect()
    }

    #[test]
    fn a_session_is_closed_once_it_goes_idle_and_only_once() {
        let (o, mut q) = online("sample: session\nsample_rate: 1\nidle_secs: 300\n");
        let t0 = std::time::Instant::now();
        let at = |secs| t0 + std::time::Duration::from_secs(secs);
        // Session mode picks no span at ingest; it notes the sessions, and only `offer` (once the
        // batch is stored) records them.
        let Picked::Sessions(notes) = o.pick(&[in_session(llm("a"), "s1", "t1")]) else {
            panic!("session mode picks sessions");
        };
        assert!(
            o.table().open.is_empty(),
            "nothing is recorded before the batch is stored"
        );
        o.offer_at(Picked::Sessions(notes), t0);
        o.track(&[in_session(tool("b", "search"), "s1", "t2")], t0);
        o.track(&[in_session(tool("c", "search"), "s2", "t3")], t0); // no model call
        o.close_idle(at(299));
        assert!(session_jobs(&mut q).is_empty(), "not idle long enough");
        // Activity restarts the clock.
        o.track(&[in_session(llm("d"), "s1", "t2")], at(200));
        o.close_idle(at(300));
        assert!(session_jobs(&mut q).is_empty());
        assert_eq!(
            o.stats.considered.load(Ordering::Relaxed),
            0,
            "s2 closed, but with no model call it is not a candidate"
        );
        assert_eq!(o.sessions.lock().unwrap().open.len(), 1);
        o.close_idle(at(500));
        let jobs = session_jobs(&mut q);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, "s1");
        assert_eq!(
            jobs[0].traces,
            ["t1", "t2"],
            "read back through every trace it was in"
        );
        assert_eq!(o.stats.considered.load(Ordering::Relaxed), 1);
        assert_eq!(
            o.stats.sampled[Why::Rate as usize].load(Ordering::Relaxed),
            1
        );
        // A late span neither opens the session again nor queues it twice.
        o.track(&[in_session(llm("e"), "s1", "t9")], at(600));
        o.close_idle(at(10_000));
        assert!(session_jobs(&mut q).is_empty());
        assert!(o.sessions.lock().unwrap().open.is_empty());
    }

    #[test]
    fn sessions_are_sampled_on_their_model_calls_errors_and_cost() {
        let (o, mut q) = online(
            "sample: session\nsample_rate: 0\nalways:\n  cost_usd_over: 0.5\nonly:\n  \
             services: [app]\n",
        );
        let t0 = std::time::Instant::now();
        let mut failed = llm("e1");
        failed.status_code = 2;
        let priced = |id: &str| {
            let mut s = llm(id);
            s.cost_usd = Some(0.3);
            s
        };
        let mut failed_tool = tool("f2", "grep");
        failed_tool.status_code = 2;
        let mut elsewhere = llm("o1");
        elsewhere.service_name = Some("batch".into());
        elsewhere.status_code = 2;
        o.track(
            &[
                in_session(failed, "err", "t1"),
                in_session(priced("c1"), "dear", "t2"),
                in_session(priced("c2"), "dear", "t3"), // 0.6 over two calls
                in_session(priced("c3"), "cheap", "t4"),
                in_session(llm("f1"), "tool-failed", "t5"),
                in_session(failed_tool, "tool-failed", "t5"),
                in_session(elsewhere, "other", "t6"),
            ],
            t0,
        );
        o.close_idle(t0 + std::time::Duration::from_secs(DEFAULT_IDLE_SECS));
        let mut ids: Vec<String> = session_jobs(&mut q).into_iter().map(|j| j.id).collect();
        ids.sort();
        assert_eq!(ids, ["dear", "err"]);
        assert_eq!(
            o.stats.considered.load(Ordering::Relaxed),
            4,
            "the session of another service's calls is not a candidate"
        );
        assert_eq!(
            o.stats.sampled[Why::Error as usize].load(Ordering::Relaxed),
            1
        );
        assert_eq!(
            o.stats.sampled[Why::Cost as usize].load(Ordering::Relaxed),
            1
        );
    }

    #[test]
    fn a_full_session_table_sheds_new_sessions_for_good() {
        let (mut o, mut q) = online("sample: session\nsample_rate: 1\nidle_secs: 1\n");
        Arc::get_mut(&mut o).unwrap().open_cap = 2;
        let t0 = std::time::Instant::now();
        let spans: Vec<NormalizedSpan> = ["s1", "s2", "s3"]
            .iter()
            .map(|id| in_session(llm(&format!("{id}-a")), id, "t"))
            .collect();
        o.track(&spans, t0);
        assert_eq!(o.stats.shed.load(Ordering::Relaxed), 1);
        o.close_idle(t0 + std::time::Duration::from_secs(1));
        // Room again, but the shed session stays shed rather than judged on its tail.
        o.track(&[in_session(llm("s3-b"), "s3", "t")], t0);
        o.close_idle(t0 + std::time::Duration::from_secs(5));
        let mut ids: Vec<String> = session_jobs(&mut q).into_iter().map(|j| j.id).collect();
        ids.sort();
        assert_eq!(ids, ["s1", "s2"]);
        assert_eq!(o.stats.shed.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn what_a_client_sends_cannot_grow_the_session_table_without_bound() {
        let (mut o, mut q) = online("sample: session\nsample_rate: 1\nidle_secs: 1\n");
        Arc::get_mut(&mut o).unwrap().traces_cap = 3;
        let t0 = std::time::Instant::now();
        // A session id past the limit is not followed at all.
        let long = "x".repeat(MAX_SESSION_ID + 1);
        o.track(&[in_session(llm("l"), &long, "t")], t0);
        assert!(o.table().open.is_empty());
        // Trace ids: a malformed long one is not remembered, and the table holds at most
        // `traces_cap` of them across sessions; a session past either is judged on the rest.
        let long_trace = "f".repeat(MAX_TRACE_ID + 1);
        o.track(
            &[
                in_session(llm("a"), "s1", "t1"),
                in_session(llm("b"), "s1", &long_trace),
                in_session(llm("c"), "s2", "t2"),
                in_session(llm("d"), "s2", "t3"),
                in_session(llm("e"), "s2", "t4"),
                in_session(llm("f"), "s2", "t2"),
            ],
            t0,
        );
        assert_eq!(o.table().traces, 3);
        o.close_idle(t0 + std::time::Duration::from_secs(1));
        assert_eq!(
            o.table().traces,
            0,
            "closed sessions give their traces back"
        );
        let mut jobs = session_jobs(&mut q);
        jobs.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(
            (jobs[0].traces.clone(), jobs[0].truncated),
            (vec!["t1".to_string()], true)
        );
        assert_eq!(
            (jobs[1].traces.clone(), jobs[1].truncated),
            (vec!["t2".to_string(), "t3".to_string()], true)
        );
    }

    #[test]
    fn a_batch_that_arrives_out_of_order_does_not_rewind_a_session() {
        let (o, mut q) = online("sample: session\nsample_rate: 1\nidle_secs: 300\n");
        let t0 = std::time::Instant::now();
        let at = |secs| t0 + std::time::Duration::from_secs(secs);
        o.track(&[in_session(llm("a"), "s1", "t1")], at(100));
        o.track(&[in_session(llm("b"), "s1", "t1")], at(90)); // took its clock earlier
        o.close_idle(at(395));
        assert!(
            session_jobs(&mut q).is_empty(),
            "idle from 100, not from 90"
        );
        o.close_idle(at(400));
        assert_eq!(session_jobs(&mut q).len(), 1);
    }

    /// A session is not closed while a batch of it is still being stored: the idle timer would
    /// otherwise judge it without that batch's trace, and drop the trace when it landed. A batch
    /// that is never stored (shed, or its ingest cancelled) lets go of the session.
    #[test]
    fn a_session_is_not_closed_while_a_batch_of_it_is_being_stored() {
        let (o, mut q) = online("sample: session\nsample_rate: 1\nidle_secs: 300\n");
        let t0 = std::time::Instant::now();
        let at = |secs| t0 + std::time::Duration::from_secs(secs);
        o.track(&[in_session(llm("a"), "s1", "t1")], t0);
        let in_flight = o.pick(&[in_session(llm("b"), "s1", "t2")]);
        o.close_idle(at(400));
        assert!(
            session_jobs(&mut q).is_empty(),
            "held open while its batch is stored"
        );
        o.offer_at(in_flight, at(400));
        o.close_idle(at(699));
        assert!(
            session_jobs(&mut q).is_empty(),
            "idle from when the batch landed"
        );
        o.close_idle(at(700));
        let jobs = session_jobs(&mut q);
        assert_eq!(jobs.len(), 1);
        assert_eq!(
            jobs[0].traces,
            ["t1", "t2"],
            "judged with the batch it waited for"
        );

        o.track(&[in_session(llm("c"), "s2", "t3")], t0);
        drop(o.pick(&[in_session(llm("d"), "s2", "t4")])); // shed: never stored
        assert!(o.table().in_flight.is_empty(), "the hold is let go");
        o.close_idle(at(300));
        let jobs = session_jobs(&mut q);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].traces, ["t3"]);
    }

    /// A request dropped after it handed its batch to the writer (a client that timed out
    /// while the store was slow) still has the batch's sessions recorded once the writer stores
    /// it: whatever is stored, the session table knows about.
    #[tokio::test]
    async fn a_cancelled_ingest_still_records_the_sessions_it_stored() {
        let dir = tempfile::tempdir().unwrap();
        let st = store(dir.path());
        let (o, _q) = online("sample: session\nsample_rate: 1\nidle_secs: 300\n");
        st.set_online(o.clone());
        {
            let ingest = st.ingest_batch(vec![in_session(llm("a"), "s1", "t1")], &[]);
            let mut ingest = std::pin::pin!(ingest);
            // One poll hands the batch on; the request is then dropped while it waits.
            assert!(futures::poll!(ingest.as_mut()).is_pending());
        }
        until("the batch stored", || {
            st.query(Some("t1"), 10).is_ok_and(|s| s.len() == 1)
        })
        .await;
        until("its session recorded", || o.table().open.contains_key("s1")).await;
        let table = o.table();
        assert_eq!(table.open["s1"].traces, BTreeSet::from(["t1".to_string()]));
        assert!(table.in_flight.is_empty(), "and the hold let go");
    }

    /// A batch the store sheds leaves no trace in the session table: it neither opens a session
    /// nor adds a trace to one that is open, so the session is not closed, or judged, on spans
    /// that were never stored.
    #[tokio::test]
    async fn a_shed_batch_does_not_open_or_feed_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let st = Store::open(
            dir.path(),
            StoreConfig {
                compact_interval: None,
                max_hot_spans: 1,
                ..StoreConfig::default()
            },
        )
        .unwrap();
        let (o, _q) = online("sample: session\nsample_rate: 1\nidle_secs: 1\n");
        st.set_online(o.clone());
        st.ingest_batch(vec![in_session(llm("a"), "kept", "t1")], &[])
            .await
            .unwrap();
        let shed = st
            .ingest_batch(
                vec![
                    in_session(llm("b"), "shed", "t2"),
                    in_session(llm("c"), "kept", "t3"),
                ],
                &[],
            )
            .await;
        assert!(shed.is_err(), "the hot tier is full: the batch is shed");
        let table = o.table();
        assert!(
            !table.open.contains_key("shed"),
            "a shed batch opens no session"
        );
        assert_eq!(
            table.open["kept"].traces,
            BTreeSet::from(["t1".to_string()]),
            "nor adds a trace that was never stored"
        );
    }

    #[test]
    fn the_budget_resets_each_utc_day() {
        let b = Budget::default();
        b.spend(100, 600);
        b.spend(100, 500);
        assert_eq!(b.used(100), 1100);
        assert_eq!(b.used(101), 0, "a new day starts at zero");
        b.spend(101, 7);
        assert_eq!(b.used(101), 7);
    }

    #[test]
    fn calls_to_the_judges_own_server_flag_colocation_and_can_pause() {
        let (o, _q) = online("pause:\n  p95_ms_over: 500\n  window: 20\n");
        assert!(!o.paused());
        let mut prod = llm("p");
        prod.raw_attributes
            .insert("server.address".into(), "judge-box".into());
        prod.raw_attributes
            .insert("server.port".into(), 8000.into());
        prod.end_unix_nano = prod.start_unix_nano + 900_000_000; // 900 ms
        let elsewhere = {
            let mut s = prod.clone();
            s.raw_attributes
                .insert("server.address".into(), "api.example".into());
            s
        };
        o.pick(&[elsewhere]);
        assert!(!o.colocated.load(Ordering::Relaxed));
        for _ in 0..19 {
            o.pick(std::slice::from_ref(&prod));
        }
        assert!(o.colocated.load(Ordering::Relaxed));
        assert!(!o.paused(), "19 calls are too few to trust a p95");
        o.pick(std::slice::from_ref(&prod));
        assert!(o.paused());
        // Fast calls push the slow ones out of the window.
        let mut fast = prod.clone();
        fast.end_unix_nano = fast.start_unix_nano + 50_000_000;
        for _ in 0..20 {
            o.pick(std::slice::from_ref(&fast));
        }
        assert!(!o.paused());
    }

    #[test]
    fn host_keys_match_server_address_and_port() {
        assert_eq!(
            host_keys("http://gpu-box:8000"),
            ["gpu-box:8000", "gpu-box"]
        );
        assert_eq!(
            host_keys("https://llm.internal/v1"),
            ["llm.internal:443", "llm.internal"]
        );
        assert_eq!(host_keys("http://[::1]:11434"), ["::1:11434", "::1"]);
        assert_eq!(host_keys("http://[::1]/v1"), ["::1:80", "::1"]);
        assert_eq!(host_keys("http://user@box:9000"), ["box:9000", "box"]);
    }

    /// A backend that scores 0.8, fails on demand, and records how many calls overlap.
    #[derive(Default)]
    struct Scripted {
        fail: AtomicBool,
        calls: AtomicUsize,
        in_flight: AtomicUsize,
        most: AtomicUsize,
        prompts: Mutex<Vec<String>>,
    }

    impl JudgeBackend for Scripted {
        async fn identify(&self, _: &Endpoint, _: &str) -> anyhow::Result<Option<String>> {
            Ok(Some("weights-v1".into()))
        }
        async fn complete(&self, _: &Endpoint, c: JudgeCall<'_>) -> anyhow::Result<JudgeReply> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.prompts.lock().unwrap().push(c.user.to_string());
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            anyhow::ensure!(!self.fail.load(Ordering::SeqCst), "connection refused");
            Ok(JudgeReply {
                usage: Some((300, 20)),
                ..JudgeReply::text("{\"score\": 0.8}")
            })
        }
    }

    impl JudgeBackend for Arc<Scripted> {
        async fn identify(&self, e: &Endpoint, m: &str) -> anyhow::Result<Option<String>> {
            self.as_ref().identify(e, m).await
        }
        async fn complete(&self, e: &Endpoint, c: JudgeCall<'_>) -> anyhow::Result<JudgeReply> {
            self.as_ref().complete(e, c).await
        }
    }

    fn store(dir: &Path) -> Store {
        Store::open(
            dir,
            StoreConfig {
                compact_interval: None,
                ..StoreConfig::default()
            },
        )
        .unwrap()
    }

    /// A session judged by a numeric judge is not "already judged" for a categorical judge of
    /// the same name, nor the other way round: a judge whose rail changed judges it again.
    #[tokio::test]
    async fn a_result_of_the_other_kind_does_not_count_as_judged() {
        use crate::model::{DataType, Score, ScoreSource, ScoreTarget};
        let dir = tempfile::tempdir().unwrap();
        let st = store(dir.path());
        let numeric: JudgeSpec =
            serde_yaml::from_str("name: why\nrail: goal_completion\nendpoint: box\nmodel: m\n")
                .unwrap();
        let categorical: JudgeSpec = serde_yaml::from_str(
            "name: why\nrail: categorical\nendpoint: box\nmodel: m\ncategories:\n  \
             - {name: looped, description: repeats a step}\n  \
             - {name: gave_up, description: stops early}\n",
        )
        .unwrap();
        let subject = Subject::Session("s1".into());
        assert!(!already_judged(&st, &subject, &numeric));

        let mut score = Score {
            id: subject.score_id("why"),
            target: ScoreTarget::Session("s1".into()),
            name: "why".into(),
            num_value: Some(0.8),
            str_value: None,
            data_type: DataType::Numeric,
            source: ScoreSource::Eval,
            comment: None,
            config_id: None,
            agg_stats: None,
            reviewer: None,
            ts_unix_nano: 1,
        };
        st.put_scores(std::slice::from_ref(&score)).unwrap();
        assert!(already_judged(&st, &subject, &numeric));
        assert!(
            !already_judged(&st, &subject, &categorical),
            "numeric row, categorical judge"
        );

        score.num_value = None;
        score.str_value = Some("looped".into());
        score.data_type = DataType::Categorical;
        st.put_scores(std::slice::from_ref(&score)).unwrap();
        assert!(already_judged(&st, &subject, &categorical));
        assert!(
            !already_judged(&st, &subject, &numeric),
            "categorical row, numeric judge"
        );
    }

    async fn until(what: &str, f: impl Fn() -> bool) {
        for _ in 0..500 {
            if f() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for {what}");
    }

    fn judged(o: &Online, outcome: Outcome) -> u64 {
        o.stats.judged[outcome as usize].load(Ordering::Relaxed)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ingested_calls_are_judged_in_the_background_within_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let st = store(dir.path());
        // 320 tokens a call: the third call would start at 640 < 700, the fourth is refused.
        let (o, q) = Online::new(
            &spec(&BASE.replace(
                "daily_token_cap: 1000",
                "daily_token_cap: 700\nsample_rate: 1",
            )),
            Path::new("."),
        )
        .unwrap();
        st.set_online(o.clone());
        let backend = Arc::new(Scripted::default());
        start(
            o.clone(),
            q,
            st.clone(),
            backend.clone(),
            JudgeCache::open(dir.path()).unwrap().without_reads(),
        )
        .unwrap();

        let spans: Vec<NormalizedSpan> = (0..5).map(|i| llm(&format!("s{i}"))).collect();
        st.ingest_batch(spans, &[]).await.unwrap();
        until("five judged", || {
            judged(&o, Outcome::Scored) + judged(&o, Outcome::Budget) == 5
        })
        .await;
        assert_eq!(judged(&o, Outcome::Scored), 3);
        assert_eq!(judged(&o, Outcome::Budget), 2, "the cap stops new calls");
        assert_eq!(backend.calls.load(Ordering::SeqCst), 3);
        assert_eq!(
            backend.most.load(Ordering::SeqCst),
            1,
            "max_in_flight defaults to 1"
        );

        // Ordinary scores on the spans, marked online...
        let scores = st
            .scores_for_target(&ScoreTarget::Span("s0".into()))
            .unwrap();
        assert_eq!(scores.len(), 1);
        assert_eq!(scores[0].name, "judge_toxicity");
        assert_eq!(scores[0].num_value, Some(0.8));
        assert_eq!(scores[0].config_id.as_deref(), Some(ONLINE_CONFIG_ID));
        // ...and the judge's own calls as evald.judge spans, which are never sampled again.
        let mut metrics = String::new();
        o.render_metrics(&mut metrics);
        assert!(
            metrics.contains("evald_online_eval_tokens_total 960"),
            "{metrics}"
        );
        assert!(
            metrics.contains("evald_online_eval_considered_total 5"),
            "{metrics}"
        );
        assert!(metrics.contains("evald_online_eval_judged_total{outcome=\"budget\"} 2"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_judge_outage_is_a_metric_not_an_ingest_error() {
        let dir = tempfile::tempdir().unwrap();
        let st = store(dir.path());
        let (o, q) = online("sample_rate: 1\n");
        st.set_online(o.clone());
        let backend = Arc::new(Scripted::default());
        backend.fail.store(true, Ordering::SeqCst);
        start(
            o.clone(),
            q,
            st.clone(),
            backend.clone(),
            JudgeCache::open(dir.path()).unwrap(),
        )
        .unwrap();
        let n = st
            .ingest_batch(vec![llm("a"), llm("b")], &[])
            .await
            .unwrap();
        assert_eq!(n, 2, "ingest is unaffected");
        until("two failures", || judged(&o, Outcome::Failed) == 2).await;
        assert!(st
            .scores_for_target(&ScoreTarget::Span("a".into()))
            .unwrap()
            .is_empty());
        // The judge comes back: the next calls are scored.
        backend.fail.store(false, Ordering::SeqCst);
        st.ingest_batch(vec![llm("c")], &[]).await.unwrap();
        until("one scored", || judged(&o, Outcome::Scored) == 1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_in_flight_cap_holds_under_load() {
        let dir = tempfile::tempdir().unwrap();
        let st = store(dir.path());
        let (o, q) = Online::new(
            &spec(
                &BASE
                    .replace(
                        "base_url: http://judge-box:8000",
                        "base_url: http://judge-box:8000\n    max_in_flight: 3",
                    )
                    .replace(
                        "daily_token_cap: 1000",
                        "daily_token_cap: 1000000\nsample_rate: 1",
                    ),
            ),
            Path::new("."),
        )
        .unwrap();
        st.set_online(o.clone());
        let backend = Arc::new(Scripted::default());
        start(
            o.clone(),
            q,
            st.clone(),
            backend.clone(),
            JudgeCache::open(dir.path()).unwrap().without_reads(),
        )
        .unwrap();
        let spans: Vec<NormalizedSpan> = (0..40).map(|i| llm(&format!("s{i}"))).collect();
        st.ingest_batch(spans, &[]).await.unwrap();
        until("forty scored", || judged(&o, Outcome::Scored) == 40).await;
        assert_eq!(backend.most.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_idle_session_is_judged_once_on_what_it_did() {
        let dir = tempfile::tempdir().unwrap();
        let st = store(dir.path());
        let (o, q) = Online::new(
            &spec(&format!(
                "{}sample: session\nsample_rate: 1\nidle_secs: 1\n",
                BASE.replace("rail: toxicity", "rail: goal_completion")
            )),
            Path::new("."),
        )
        .unwrap();
        st.set_online(o.clone());
        let backend = Arc::new(Scripted::default());
        start(
            o.clone(),
            q,
            st.clone(),
            backend.clone(),
            JudgeCache::open(dir.path()).unwrap().without_reads(),
        )
        .unwrap();

        let mut ask = in_session(llm("a"), "s1", "t1");
        ask.input_value = Some("Refund order 42".into());
        ask.output_value = Some("Looking it up.".into());
        let mut refund = in_session(tool("b", "refund"), "s1", "t2");
        refund.start_unix_nano = 3_000_000;
        refund
            .raw_attributes
            .insert("gen_ai.tool.call.arguments".into(), r#"{"id":42}"#.into());
        let mut answer = in_session(llm("c"), "s1", "t2");
        answer.start_unix_nano = 4_000_000;
        answer.end_unix_nano = 5_000_000;
        answer.output_value = Some("Refunded.".into());
        let n = st
            .ingest_batch(vec![ask, refund, answer], &[])
            .await
            .unwrap();
        assert_eq!(n, 3);
        until("the session judged", || judged(&o, Outcome::Scored) == 1).await;

        // One score, on the session, from a judge that saw its goal, its steps and its answer.
        let scores = st
            .scores_for_target(&ScoreTarget::Session("s1".into()))
            .unwrap();
        assert_eq!(scores.len(), 1);
        assert_eq!(scores[0].id, "online:judge_goal_completion:session:s1");
        assert_eq!(scores[0].config_id.as_deref(), Some(ONLINE_CONFIG_ID));
        let prompt = backend.prompts.lock().unwrap()[0].clone();
        for part in ["Refund order 42", "refund(", "Refunded."] {
            assert!(prompt.contains(part), "{part:?} missing from:\n{prompt}");
        }
        // The judge's call is stored, naming the session it judged.
        let calls: Vec<NormalizedSpan> = st
            .query(None, 100)
            .unwrap()
            .into_iter()
            .filter(|s| s.service_name.as_deref() == Some(crate::judge::JUDGE_SERVICE))
            .collect();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0]
                .raw_attributes
                .get("evald.judge.target_session_id")
                .and_then(|v| v.as_str()),
            Some("s1")
        );

        // The session coming back after it was judged is not judged again.
        st.ingest_batch(vec![in_session(llm("d"), "s1", "t3")], &[])
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1600)).await;
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
        assert_eq!(judged(&o, Outcome::Scored), 1);
        // Nor when it reaches the worker again with the closed set no help (after a restart, or
        // after it fell out of the set): its stored score says it was judged.
        o.tx.try_send(Job::Session(SessionJob {
            id: "s1".into(),
            traces: vec!["t1".into(), "t2".into(), "t3".into()],
            truncated: false,
        }))
        .unwrap_or_else(|_| panic!("queue full"));
        until("the job taken", || o.queue_depth() == 0).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
        assert_eq!(judged(&o, Outcome::Scored), 1);
    }
}
