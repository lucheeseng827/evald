//! The LLM-serving metrics store (`ROADMAP-0.7-0.8.md` §4.1, decided as D9–D11 in
//! `METRICS_STORE_DECISION.md`): OTLP metrics from vLLM, TGI, llama.cpp, NVIDIA's GPU
//! exporter and GenAI SDKs, kept as one-minute rollups beside the spans.
//!
//! - **Bounded, not a TSDB.** A metric is taken only when its name is on the allowlist
//!   ([`allow`]), and each source (an OTLP resource) may open at most
//!   [`MetricsConfig::max_streams_per_source`] streams a UTC day, and at most
//!   [`MetricsConfig::max_sources`] sources may send in one. What is refused is counted on
//!   `/metrics` by reason, never silently dropped.
//! - **One-minute rollups** ([`fold`]): a gauge's last, min and max; a counter's increase; a
//!   histogram's count, sum and bucket counts; a summary's count and sum.
//! - **Durability, stated.** A point is acknowledged once it is in its minute's buffer. A
//!   minute closes [`MetricsConfig::close_delay`] after it ends: the checkpoint of every
//!   counter's state at the end of that minute is written, then the minute's block
//!   ([`block`]). A crash loses the open minute and, during the close delay, the previous one:
//!   about 75 seconds of samples. A cumulative counter's next point after the restart is
//!   measured from the checkpoint, so it carries their increase into its own minute (a delta
//!   point's is lost); a gauge's next sample gives a current value again. A span could not be
//!   repaired that way: spans keep their WAL.
//!   This trade is provisional until measured end to end in this build (decision §6.5).
//! - **Merged, and kept for a window** ([`merge`]): once an hour can gain no more minutes its
//!   blocks merge into one, and once a day can gain no more everything in it does, so a store
//!   holds about a block per past day. Blocks older than [`MetricsConfig::retention`] are
//!   removed.

pub mod allow;
pub mod block;
pub mod fold;
pub mod merge;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{any_value, AnyValue, KeyValue};
use opentelemetry_proto::tonic::metrics::v1::{metric, number_data_point};

pub use allow::Allowlist;
use block::{Checkpoint, CheckpointStream, Row, StreamMeta};
use fold::{Agg, Cumulative, Minute, Step};

/// The store's directory, inside the data-dir. On-disk format 2 introduced it.
pub const METRICS_SUBDIR: &str = "metrics";

/// OTLP's `AggregationTemporality`.
const TEMPORALITY_DELTA: i32 = 1;
const TEMPORALITY_CUMULATIVE: i32 = 2;
/// OTLP's `DataPointFlags::NoRecordedValueMask`: a Prometheus staleness marker.
const FLAG_NO_RECORDED_VALUE: u32 = 1;

/// A cumulative stream nobody has sent for this long is forgotten.
const FORGET_AFTER_NS: u64 = 24 * 60 * fold::NANOS_PER_MINUTE;

/// How the store is bounded and when a minute closes.
#[derive(Debug, Clone)]
pub struct MetricsConfig {
    pub allow: Allowlist,
    /// Distinct streams one source may open in a UTC day (`--metrics-max-streams`).
    pub max_streams_per_source: usize,
    /// Distinct sources that may send in a UTC day (`--metrics-max-sources`).
    pub max_sources: usize,
    /// How long after a minute ends it closes: covers a 15-second scrape and the Collector's
    /// batching. A point for a minute already closed is late.
    pub close_delay: Duration,
    /// A point older than this is late even if its minute never opened.
    pub max_age: Duration,
    /// A point stamped further ahead of this clock than this is refused.
    pub max_ahead: Duration,
    /// Blocks whose last minute is older than this are removed (`--metrics-retention`).
    /// `None` keeps them.
    pub retention: Option<Duration>,
    /// How long a block a merge replaced stays on disk, so a query that listed it moments
    /// before the merge still reads it (`--cold-merge-grace-secs`, as for span merges).
    pub merge_grace: Duration,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        MetricsConfig {
            allow: Allowlist::default(),
            max_streams_per_source: 1_000,
            max_sources: 256,
            close_delay: Duration::from_secs(15),
            max_age: Duration::from_secs(10 * 60),
            max_ahead: Duration::from_secs(2 * 60),
            retention: Some(Duration::from_secs(30 * 24 * 3600)),
            merge_grace: Duration::from_secs(60),
        }
    }
}

/// What became of a data point. Every value is published on `/metrics`, zeros included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Folded into its minute (a resend of a point already seen counts here too: it changes
    /// nothing, and the exporter did nothing wrong).
    Accepted,
    /// The name is not on the allowlist. Acknowledged: dropping it is the policy.
    NotAllowed,
    /// A Prometheus staleness marker, or a point with no value. Acknowledged.
    NoValue,
    /// The source has opened its day's streams.
    StreamCap,
    /// The day's maximum of sources has sent already.
    SourceCap,
    /// Its minute has closed, or it is older than the store keeps open.
    Late,
    /// Stamped further ahead of this clock than the store accepts.
    Future,
    /// An exponential histogram, a temporality evald does not fold, or a histogram that
    /// leaves out its sum.
    Unsupported,
    /// No timestamp, or a histogram whose buckets do not match its bounds or whose bounds are
    /// not finite numbers.
    Malformed,
}

impl Outcome {
    pub const ALL: [Outcome; 9] = [
        Outcome::Accepted,
        Outcome::NotAllowed,
        Outcome::NoValue,
        Outcome::StreamCap,
        Outcome::SourceCap,
        Outcome::Late,
        Outcome::Future,
        Outcome::Unsupported,
        Outcome::Malformed,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Outcome::Accepted => "accepted",
            Outcome::NotAllowed => "not_allowed",
            Outcome::NoValue => "no_value",
            Outcome::StreamCap => "stream_cap",
            Outcome::SourceCap => "source_cap",
            Outcome::Late => "late",
            Outcome::Future => "future",
            Outcome::Unsupported => "unsupported",
            Outcome::Malformed => "malformed",
        }
    }

    /// Whether the exporter is told the point was rejected (OTLP `partial_success`). Policy
    /// drops are not: a Collector would log a warning for every scrape of every server.
    pub fn is_rejection(self) -> bool {
        !matches!(
            self,
            Outcome::Accepted | Outcome::NotAllowed | Outcome::NoValue
        )
    }

    fn index(self) -> usize {
        Outcome::ALL.iter().position(|o| *o == self).unwrap_or(0)
    }
}

/// What one export request came to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngestReport {
    /// Points per outcome, in [`Outcome::ALL`] order.
    pub counts: [u64; 9],
}

impl IngestReport {
    pub fn count(&self, o: Outcome) -> u64 {
        self.counts[o.index()]
    }
    /// Points the exporter is told were rejected.
    pub fn rejected(&self) -> u64 {
        Outcome::ALL
            .iter()
            .filter(|o| o.is_rejection())
            .map(|o| self.count(*o))
            .sum()
    }
    /// One sentence on what was rejected, for `partial_success.error_message`.
    pub fn rejection_message(&self) -> String {
        let parts: Vec<String> = Outcome::ALL
            .iter()
            .filter(|o| o.is_rejection() && self.count(**o) > 0)
            .map(|o| format!("{} {}", self.count(*o), o.label()))
            .collect();
        format!(
            "evald metrics store refused {} data point(s): {}",
            self.rejected(),
            parts.join(", ")
        )
    }
    fn add(&mut self, o: Outcome) {
        self.counts[o.index()] += 1;
    }
}

/// What a close pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CloseReport {
    pub minutes_closed: usize,
    pub blocks_written: usize,
    pub rows_written: usize,
    pub bytes_written: u64,
    pub blocks: Vec<PathBuf>,
}

/// What a maintenance pass did: retention, then merging, then removing what merges replaced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MaintainReport {
    /// The first minute that could still gain a block: periods ending at or before it merged.
    pub frozen_before: fold::Minute,
    pub retention: merge::Removed,
    pub merged: merge::MergeReport,
    pub replaced: merge::Removed,
}

/// A stream's identity: which source, which instrumentation scope, which metric, which labels.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct StreamKey {
    source: Arc<str>,
    scope: Arc<str>,
    name: Arc<str>,
    labels: Arc<str>,
}

/// One open minute.
#[derive(Default)]
struct OpenMinute {
    streams: HashMap<StreamKey, (Arc<StreamMeta>, Option<Agg>)>,
    /// Each cumulative stream's state after its newest point in this minute: what the
    /// checkpoint holds for it once the minute closes.
    ends: HashMap<StreamKey, Cumulative>,
    /// The delta points folded into this minute, by stream, start and end time: a point sent
    /// again (an exporter's retry) adds nothing the second time.
    seen_delta: HashSet<(StreamKey, u64, u64)>,
}

/// Each source's streams opened today, for the cap.
#[derive(Default)]
struct DayCount {
    day: i64,
    streams: HashMap<Arc<str>, HashSet<StreamKey>>,
}

struct State {
    open: BTreeMap<Minute, OpenMinute>,
    /// Each cumulative stream's newest point: what the next one is measured against.
    cumulative: HashMap<StreamKey, Cumulative>,
    /// Each cumulative stream's state at the end of the newest closed minute it appeared in:
    /// what the checkpoint holds. It never runs ahead of the closed minutes, so after a crash
    /// a cumulative counter's next point carries the increase of the minutes still open.
    durable: HashMap<StreamKey, Cumulative>,
    last_closed: Option<Minute>,
    day: DayCount,
}

/// The cumulative counters `/metrics` shows.
#[derive(Default)]
struct Counters {
    points: [AtomicU64; 9],
    minutes_closed: AtomicU64,
    blocks_written: AtomicU64,
    rows_written: AtomicU64,
    bytes_written: AtomicU64,
    write_failures: AtomicU64,
    minutes_lost: AtomicU64,
    merges: AtomicU64,
    merge_inputs: AtomicU64,
    removed_merged_blocks: AtomicU64,
    removed_merged_bytes: AtomicU64,
    removed_retention_blocks: AtomicU64,
    removed_retention_bytes: AtomicU64,
    maintenance_failures: AtomicU64,
    /// Blocks a query reads, as of the last maintenance pass; `u64::MAX` before the first.
    live_blocks: AtomicU64,
}

/// A cloneable handle to the metrics store.
#[derive(Clone)]
pub struct MetricsStore {
    dir: Arc<PathBuf>,
    config: Arc<MetricsConfig>,
    state: Arc<Mutex<State>>,
    counters: Arc<Counters>,
    /// Serializes close passes, so the checkpoint and blocks are written in minute order.
    closing: Arc<Mutex<()>>,
    /// One maintenance pass at a time.
    maintaining: Arc<Mutex<()>>,
}

impl MetricsStore {
    /// Open the store under `data_dir/metrics`, restoring each counter's last point from the
    /// checkpoint. Writes nothing until a minute closes.
    pub fn open(data_dir: &Path, config: MetricsConfig) -> io::Result<MetricsStore> {
        let dir = data_dir.join(METRICS_SUBDIR);
        std::fs::create_dir_all(&dir)?;
        // metrics/ must survive a crash along with what is written in it. Synced on every open,
        // not only the one that made it: an open that died between the two leaves an entry
        // that is there but was never made durable. One fsync per start.
        block::fsync_dir(data_dir)?;
        let swept = block::sweep_tmp(&dir)?;
        let checkpoint = block::read_checkpoint(&dir)?.unwrap_or_default();
        // Every checkpointed counter comes back; one idle for a day is forgotten at the next
        // close, against the clock that close is given.
        let mut cumulative = HashMap::new();
        for s in checkpoint.streams {
            let key = StreamKey {
                source: s.source.into(),
                scope: s.scope.into(),
                name: s.name.into(),
                labels: s.labels.into(),
            };
            cumulative.insert(key, s.state);
        }
        let durable = cumulative.clone();
        tracing::info!(
            path = %dir.display(),
            counters = cumulative.len(),
            last_closed_minute = ?checkpoint.last_closed_minute,
            swept_tmp = swept,
            "metrics store opened"
        );
        Ok(MetricsStore {
            dir: Arc::new(dir),
            config: Arc::new(config),
            state: Arc::new(Mutex::new(State {
                open: BTreeMap::new(),
                cumulative,
                durable,
                last_closed: checkpoint.last_closed_minute,
                day: DayCount::default(),
            })),
            counters: Arc::new(Counters {
                live_blocks: AtomicU64::new(u64::MAX),
                ..Counters::default()
            }),
            closing: Arc::new(Mutex::new(())),
            maintaining: Arc::new(Mutex::new(())),
        })
    }

    /// The store's directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn config(&self) -> &MetricsConfig {
        &self.config
    }

    /// Fold an export request into its minutes, at wall-clock time `now_ns`.
    pub fn ingest(&self, request: &ExportMetricsServiceRequest, now_ns: u64) -> IngestReport {
        let mut report = IngestReport::default();
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let today = (now_ns / (24 * 60 * fold::NANOS_PER_MINUTE)) as i64;
        if state.day.day != today {
            state.day = DayCount {
                day: today,
                streams: HashMap::new(),
            };
        }
        let close_delay_ns = self.config.close_delay.as_nanos() as u64;
        let oldest_ns = now_ns.saturating_sub(self.config.max_age.as_nanos() as u64);
        let newest_ns = now_ns.saturating_add(self.config.max_ahead.as_nanos() as u64);

        for rm in &request.resource_metrics {
            let resource_attrs = rm
                .resource
                .as_ref()
                .map(|r| r.attributes.as_slice())
                .unwrap_or(&[]);
            let resource = Resource::of(resource_attrs);
            for sm in &rm.scope_metrics {
                let scope = sm.scope.as_ref().map(|s| s.name.as_str()).unwrap_or("");
                for m in &sm.metrics {
                    let points = point_count(m);
                    if !self.config.allow.allows(&m.name) {
                        for _ in 0..points {
                            report.add(Outcome::NotAllowed);
                        }
                        continue;
                    }
                    let Some(data) = &m.data else { continue };
                    let mut ctx = FoldCtx {
                        state: &mut state,
                        config: &self.config,
                        resource: &resource,
                        scope,
                        name: &m.name,
                        unit: &m.unit,
                        now_ns,
                        close_delay_ns,
                        oldest_ns,
                        newest_ns,
                    };
                    match data {
                        metric::Data::Gauge(g) => {
                            for p in &g.data_points {
                                report.add(ctx.number(p, Kind::Gauge));
                            }
                        }
                        metric::Data::Sum(s) => {
                            let kind = match (s.aggregation_temporality, s.is_monotonic) {
                                (TEMPORALITY_DELTA, _) => Some(Kind::DeltaSum),
                                (TEMPORALITY_CUMULATIVE, true) => Some(Kind::CumulativeSum),
                                // A cumulative up-down counter is a level, not a flow.
                                (TEMPORALITY_CUMULATIVE, false) => Some(Kind::Gauge),
                                _ => None,
                            };
                            for p in &s.data_points {
                                report.add(match kind {
                                    Some(k) => ctx.number(p, k),
                                    None => unsupported(p.flags),
                                });
                            }
                        }
                        metric::Data::Histogram(h) => {
                            let delta = match h.aggregation_temporality {
                                TEMPORALITY_DELTA => Some(true),
                                TEMPORALITY_CUMULATIVE => Some(false),
                                _ => None,
                            };
                            for p in &h.data_points {
                                report.add(match delta {
                                    Some(d) => ctx.histogram(p, d),
                                    None => unsupported(p.flags),
                                });
                            }
                        }
                        metric::Data::Summary(s) => {
                            for p in &s.data_points {
                                report.add(ctx.summary(p));
                            }
                        }
                        metric::Data::ExponentialHistogram(h) => {
                            for p in &h.data_points {
                                report.add(unsupported(p.flags));
                            }
                        }
                    }
                }
            }
        }
        drop(state);
        for o in Outcome::ALL {
            let n = report.count(o);
            if n > 0 {
                self.counters.points[o.index()].fetch_add(n, Ordering::Relaxed);
            }
        }
        report
    }

    /// Close every minute whose close time has passed at `now_ns`, oldest first: checkpoint,
    /// then block, each durable.
    pub fn close_due(&self, now_ns: u64) -> io::Result<CloseReport> {
        let delay = self.config.close_delay.as_nanos() as u64;
        self.close_while(now_ns, |minute| close_time_ns(minute, delay) <= now_ns)
    }

    /// Close every open minute now, whatever the time: the graceful-shutdown path, so a clean
    /// stop loses nothing. A point that later arrives for one of these minutes is late. Every
    /// minute is tried even if one fails, and the first failure is returned.
    pub fn close_all(&self) -> io::Result<CloseReport> {
        self.close_while(now_unix_nano(), |_| true)
    }

    fn close_while(&self, now_ns: u64, due: impl Fn(Minute) -> bool) -> io::Result<CloseReport> {
        let _serial = self.closing.lock().unwrap_or_else(|p| p.into_inner());
        let mut report = CloseReport::default();
        let mut failed: Option<io::Error> = None;
        loop {
            // Take the oldest due minute and snapshot every counter's state at its end, under
            // one lock: the checkpoint then stands exactly where the minute's block ends.
            let (minute, open, checkpoint) = {
                let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                let Some((&minute, _)) = state.open.iter().next() else {
                    break;
                };
                if !due(minute) {
                    break;
                }
                let mut open = state.open.remove(&minute).unwrap_or_default();
                state.last_closed = Some(state.last_closed.map_or(minute, |m| m.max(minute)));
                state.durable.extend(open.ends.drain());
                let fresh = |c: &Cumulative| now_ns.saturating_sub(c.last_ns) <= FORGET_AFTER_NS;
                state.cumulative.retain(|_, c| fresh(c));
                state.durable.retain(|_, c| fresh(c));
                let checkpoint = Checkpoint {
                    version: 1,
                    last_closed_minute: state.last_closed,
                    streams: state
                        .durable
                        .iter()
                        .map(|(k, c)| CheckpointStream {
                            source: k.source.to_string(),
                            scope: k.scope.to_string(),
                            name: k.name.to_string(),
                            labels: k.labels.to_string(),
                            state: c.clone(),
                        })
                        .collect(),
                };
                (minute, open, checkpoint)
            };
            report.minutes_closed += 1;
            self.counters.minutes_closed.fetch_add(1, Ordering::Relaxed);
            let mut rows: Vec<Row> = open
                .streams
                .into_values()
                .filter_map(|(meta, agg)| agg.map(|agg| Row { minute, meta, agg }))
                .collect();
            if let Err(e) = block::write_checkpoint(&self.dir, &checkpoint) {
                self.counters.write_failures.fetch_add(1, Ordering::Relaxed);
                self.counters.minutes_lost.fetch_add(1, Ordering::Relaxed);
                tracing::error!(minute, error = %e, "metrics checkpoint write failed; the minute is dropped");
                failed.get_or_insert(e);
                continue;
            }
            if rows.is_empty() {
                continue;
            }
            match block::write_block(&self.dir, minute, &mut rows) {
                Ok((path, bytes)) => {
                    report.blocks_written += 1;
                    report.rows_written += rows.len();
                    report.bytes_written += bytes;
                    report.blocks.push(path);
                    self.counters.blocks_written.fetch_add(1, Ordering::Relaxed);
                    self.counters
                        .rows_written
                        .fetch_add(rows.len() as u64, Ordering::Relaxed);
                    self.counters
                        .bytes_written
                        .fetch_add(bytes, Ordering::Relaxed);
                }
                Err(e) => {
                    self.counters.write_failures.fetch_add(1, Ordering::Relaxed);
                    self.counters.minutes_lost.fetch_add(1, Ordering::Relaxed);
                    // Not retried: its rename may have landed before the directory sync failed.
                    tracing::error!(minute, error = %e, "metrics block write failed; the minute is dropped");
                    failed.get_or_insert(e);
                }
            }
        }
        match failed {
            Some(e) => Err(e),
            None => Ok(report),
        }
    }

    /// The first minute that could still gain a block at `now_ns`: the oldest open minute, or
    /// the first whose close time has not passed, whichever is older. A point for an earlier
    /// minute is late, and no close pass is mid-write (this waits for one), so a period ending
    /// at or before it is frozen.
    pub fn frozen_before(&self, now_ns: u64) -> fold::Minute {
        let _serial = self.closing.lock().unwrap_or_else(|p| p.into_inner());
        let delay = self.config.close_delay.as_nanos() as u64;
        let by_clock = (now_ns.saturating_sub(delay) / fold::NANOS_PER_MINUTE) as fold::Minute;
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        match state.open.keys().next() {
            Some(&oldest) => by_clock.min(oldest),
            None => by_clock,
        }
    }

    /// One maintenance pass at wall-clock time `now_ns`: remove blocks past the retention
    /// window, merge each frozen hour and day, then remove the blocks merges replaced once their
    /// grace has run. Each step is tried even if one before it failed; the first failure is
    /// returned, and the next pass tries again.
    pub fn maintain(&self, now_ns: u64) -> io::Result<MaintainReport> {
        let _one = self.maintaining.lock().unwrap_or_else(|p| p.into_inner());
        let frozen_before = self.frozen_before(now_ns);
        let mut report = MaintainReport {
            frozen_before,
            ..MaintainReport::default()
        };
        let c = &self.counters;
        let mut failed: Option<io::Error> = None;
        let fail = |failed: &mut Option<io::Error>, step: &str, e: io::Error| {
            c.maintenance_failures.fetch_add(1, Ordering::Relaxed);
            tracing::error!(step, error = %e, "metrics maintenance failed; the next pass tries again");
            failed.get_or_insert(e);
        };
        if let Some(window) = self.config.retention {
            // In u128: a window longer than u64 nanoseconds (584 years) must not wrap to a
            // cutoff near now.
            let cutoff = fold::minute_of(
                u64::try_from(u128::from(now_ns).saturating_sub(window.as_nanos())).unwrap_or(0),
            );
            match merge::remove_before(&self.dir, cutoff, frozen_before) {
                Ok(r) => {
                    c.removed_retention_blocks
                        .fetch_add(r.blocks as u64, Ordering::Relaxed);
                    c.removed_retention_bytes
                        .fetch_add(r.bytes, Ordering::Relaxed);
                    if r.failed > 0 {
                        c.maintenance_failures
                            .fetch_add(r.failed as u64, Ordering::Relaxed);
                        failed.get_or_insert_with(|| {
                            io::Error::other(format!("{} retention removal(s) failed", r.failed))
                        });
                    }
                    if r.blocks > 0 {
                        tracing::info!(
                            blocks = r.blocks,
                            bytes = r.bytes,
                            cutoff_minute = cutoff,
                            "metrics retention removed blocks"
                        );
                    }
                    report.retention = r;
                }
                Err(e) => fail(&mut failed, "retention", e),
            }
        }
        match merge::merge_frozen(&self.dir, frozen_before) {
            Ok(m) => {
                c.merges.fetch_add(m.merges as u64, Ordering::Relaxed);
                c.merge_inputs
                    .fetch_add(m.blocks_in as u64, Ordering::Relaxed);
                c.maintenance_failures
                    .fetch_add(m.failed as u64, Ordering::Relaxed);
                if m.failed > 0 {
                    failed.get_or_insert_with(|| {
                        io::Error::other(format!("{} metrics merge(s) failed", m.failed))
                    });
                }
                report.merged = m;
            }
            Err(e) => fail(&mut failed, "merge", e),
        }
        let now = UNIX_EPOCH + Duration::from_nanos(now_ns);
        match merge::remove_replaced(&self.dir, self.config.merge_grace, now, frozen_before) {
            Ok(r) => {
                c.removed_merged_blocks
                    .fetch_add(r.blocks as u64, Ordering::Relaxed);
                c.removed_merged_bytes.fetch_add(r.bytes, Ordering::Relaxed);
                c.live_blocks.store(r.live as u64, Ordering::Relaxed);
                if r.failed > 0 {
                    c.maintenance_failures
                        .fetch_add(r.failed as u64, Ordering::Relaxed);
                    failed.get_or_insert_with(|| {
                        io::Error::other(format!("{} removal(s) of merged blocks failed", r.failed))
                    });
                }
                report.replaced = r;
            }
            Err(e) => fail(&mut failed, "removing merged blocks", e),
        }
        match failed {
            Some(e) => Err(e),
            None => Ok(report),
        }
    }

    /// Spawn the maintainer: every minute, one [`MetricsStore::maintain`] pass. Must run inside
    /// a Tokio runtime.
    pub fn spawn_maintainer(&self) {
        let store = self.clone();
        tokio::spawn(async move {
            let every = Duration::from_secs(60);
            let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let s = store.clone();
                match tokio::task::spawn_blocking(move || s.maintain(now_unix_nano())).await {
                    Ok(Ok(_)) | Ok(Err(_)) => {} // a failure is logged and counted where it happens
                    Err(e) => tracing::error!(error = %e, "metrics maintainer panicked"),
                }
            }
        });
    }

    /// Minutes open, and streams opened today across sources.
    pub fn open_minutes(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .open
            .len()
    }

    /// Spawn the closer: every second, close what is due. Must run inside a Tokio runtime.
    pub fn spawn_closer(&self) {
        let store = self.clone();
        tokio::spawn(async move {
            let every = Duration::from_secs(1);
            let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                if store.open_minutes() == 0 {
                    continue;
                }
                let s = store.clone();
                match tokio::task::spawn_blocking(move || s.close_due(now_unix_nano())).await {
                    Ok(Ok(_)) | Ok(Err(_)) => {} // a failure is logged and counted where it happens
                    Err(e) => tracing::error!(error = %e, "metrics closer panicked"),
                }
            }
        });
    }

    /// The store's series for `/metrics`.
    pub fn render(&self, out: &mut String) {
        let points: Vec<(String, u64)> = Outcome::ALL
            .iter()
            .map(|o| {
                (
                    o.label().to_string(),
                    self.counters.points[o.index()].load(Ordering::Relaxed),
                )
            })
            .collect();
        crate::metrics::counter_labeled(
            out,
            "evald_metric_points_total",
            "OTLP metric data points received, by what became of them: accepted into a minute, or refused and why.",
            "outcome",
            &points,
        );
        let (streams, sources) = {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (
                state.day.streams.values().map(HashSet::len).sum::<usize>(),
                state.day.streams.len(),
            )
        };
        crate::metrics::gauge(
            out,
            "evald_metric_streams_today",
            "Distinct metric streams opened today (UTC), across sources.",
            streams as f64,
        );
        crate::metrics::gauge(
            out,
            "evald_metric_sources_today",
            "Distinct sources (OTLP resources) that opened a stream today (UTC).",
            sources as f64,
        );
        let c = &self.counters;
        crate::metrics::counter(
            out,
            "evald_metric_minutes_closed_total",
            "Minutes closed: checkpointed, and written when they held rows.",
            c.minutes_closed.load(Ordering::Relaxed) as f64,
        );
        crate::metrics::counter(
            out,
            "evald_metric_blocks_written_total",
            "Metric blocks written durably under metrics/.",
            c.blocks_written.load(Ordering::Relaxed) as f64,
        );
        crate::metrics::counter(
            out,
            "evald_metric_rows_written_total",
            "Rollup rows written: one per stream per minute.",
            c.rows_written.load(Ordering::Relaxed) as f64,
        );
        crate::metrics::counter(
            out,
            "evald_metric_bytes_written_total",
            "Bytes of metric blocks written.",
            c.bytes_written.load(Ordering::Relaxed) as f64,
        );
        crate::metrics::counter(
            out,
            "evald_metric_write_failures_total",
            "Checkpoint or block writes that failed; each loses its minute.",
            c.write_failures.load(Ordering::Relaxed) as f64,
        );
        crate::metrics::counter(
            out,
            "evald_metric_merges_total",
            "Hour and day blocks written by merging the blocks of a period that can gain no more.",
            c.merges.load(Ordering::Relaxed) as f64,
        );
        crate::metrics::counter(
            out,
            "evald_metric_merged_blocks_total",
            "Blocks merged into hour and day blocks.",
            c.merge_inputs.load(Ordering::Relaxed) as f64,
        );
        crate::metrics::counter_labeled(
            out,
            "evald_metric_blocks_removed_total",
            "Metric blocks removed: replaced by a merge (after the grace), or past the retention window.",
            "reason",
            &[
                (
                    "merged".to_string(),
                    c.removed_merged_blocks.load(Ordering::Relaxed),
                ),
                (
                    "retention".to_string(),
                    c.removed_retention_blocks.load(Ordering::Relaxed),
                ),
            ],
        );
        crate::metrics::counter_labeled(
            out,
            "evald_metric_bytes_removed_total",
            "Bytes of metric blocks removed, by why.",
            "reason",
            &[
                (
                    "merged".to_string(),
                    c.removed_merged_bytes.load(Ordering::Relaxed),
                ),
                (
                    "retention".to_string(),
                    c.removed_retention_bytes.load(Ordering::Relaxed),
                ),
            ],
        );
        crate::metrics::counter(
            out,
            "evald_metric_maintenance_failures_total",
            "Merges, removals and retention passes that failed; the next pass, a minute later, tries again.",
            c.maintenance_failures.load(Ordering::Relaxed) as f64,
        );
        let live = c.live_blocks.load(Ordering::Relaxed);
        if live != u64::MAX {
            crate::metrics::gauge(
                out,
                "evald_metric_blocks",
                "Metric blocks a query reads, as of the last maintenance pass.",
                live as f64,
            );
        }
    }
}

/// When minute `m` closes: `close_delay` after it ends.
fn close_time_ns(m: Minute, close_delay_ns: u64) -> u64 {
    ((m + 1) as u64)
        .saturating_mul(fold::NANOS_PER_MINUTE)
        .saturating_add(close_delay_ns)
}

pub fn now_unix_nano() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Gauge,
    DeltaSum,
    CumulativeSum,
}

/// A resource, as the store names it.
struct Resource {
    /// The source key: every resource attribute, as sorted JSON.
    key: Arc<str>,
    service: Option<String>,
    host: Option<String>,
}

impl Resource {
    fn of(attrs: &[KeyValue]) -> Resource {
        let map = attr_map(attrs);
        let get = |k: &str| map.get(k).cloned();
        Resource {
            key: Arc::from(json_of(&map).as_str()),
            service: get("service.name"),
            host: get("host.name")
                .or_else(|| get("server.address"))
                .or_else(|| get("service.instance.id")),
        }
    }
}

/// Everything one point's fold needs.
struct FoldCtx<'a> {
    state: &'a mut State,
    config: &'a MetricsConfig,
    resource: &'a Resource,
    scope: &'a str,
    name: &'a str,
    unit: &'a str,
    now_ns: u64,
    close_delay_ns: u64,
    oldest_ns: u64,
    newest_ns: u64,
}

impl FoldCtx<'_> {
    /// The checks every point passes before it is folded: a time, inside the window, in a
    /// minute still open, and a stream the source may open. Returns the stream's minute slot.
    fn admit(
        &mut self,
        time_ns: u64,
        attrs: &[KeyValue],
    ) -> Result<(Minute, StreamKey, Arc<StreamMeta>), Outcome> {
        if time_ns == 0 {
            return Err(Outcome::Malformed);
        }
        if time_ns > self.newest_ns {
            return Err(Outcome::Future);
        }
        let minute = fold::minute_of(time_ns);
        let closed = self.state.last_closed.is_some_and(|m| minute <= m);
        // A minute whose close time has passed is late, unless the closer has not reached it
        // yet: then the point still makes the block.
        let past_close = close_time_ns(minute, self.close_delay_ns) <= self.now_ns;
        if time_ns < self.oldest_ns
            || closed
            || (past_close && !self.state.open.contains_key(&minute))
        {
            return Err(Outcome::Late);
        }
        let labels_map = attr_map(attrs);
        let labels: Arc<str> = Arc::from(json_of(&labels_map).as_str());
        let key = StreamKey {
            source: self.resource.key.clone(),
            scope: Arc::from(self.scope),
            name: Arc::from(self.name),
            labels: labels.clone(),
        };
        let day = &mut self.state.day;
        if !day.streams.contains_key(&key.source) && day.streams.len() >= self.config.max_sources {
            return Err(Outcome::SourceCap);
        }
        let streams = day.streams.entry(key.source.clone()).or_default();
        if !streams.contains(&key) {
            if streams.len() >= self.config.max_streams_per_source {
                return Err(Outcome::StreamCap);
            }
            streams.insert(key.clone());
        }
        let meta = Arc::new(StreamMeta {
            name: self.name.to_string(),
            unit: self.unit.to_string(),
            labels: labels.to_string(),
            resource: self.resource.key.to_string(),
            scope: self.scope.to_string(),
            service: self.resource.service.clone(),
            host: self.resource.host.clone(),
            model: [
                "model_name",
                "gen_ai.request.model",
                "gen_ai.response.model",
                "model",
            ]
            .iter()
            .find_map(|k| labels_map.get(*k).cloned()),
            gpu: labels_map.get("gpu").cloned(),
        });
        // Open the minute even if this point adds nothing to it (a counter's baseline), so
        // the close still checkpoints the state the point set.
        self.state.open.entry(minute).or_default();
        Ok((minute, key, meta))
    }

    fn slot(&mut self, minute: Minute, key: &StreamKey, meta: Arc<StreamMeta>) -> &mut Option<Agg> {
        &mut self
            .state
            .open
            .entry(minute)
            .or_default()
            .streams
            .entry(key.clone())
            .or_insert((meta, None))
            .1
    }

    /// Whether this delta point is new to its minute. The same stream, start and end time sent
    /// again (an exporter's retry) is the same point, and adds nothing the second time.
    fn first_sight(
        &mut self,
        minute: Minute,
        key: &StreamKey,
        start_ns: u64,
        time_ns: u64,
    ) -> bool {
        self.state
            .open
            .get_mut(&minute)
            .is_none_or(|m| m.seen_delta.insert((key.clone(), start_ns, time_ns)))
    }

    /// Measure a cumulative point against its stream's state with `f`, and remember the state
    /// it leaves as the stream's end of this minute, for the checkpoint once the minute closes.
    fn cumulative<T>(
        &mut self,
        minute: Minute,
        key: &StreamKey,
        f: impl FnOnce(&mut Option<Cumulative>) -> Step<T>,
    ) -> Step<T> {
        let mut st = self.state.cumulative.remove(key);
        let step = f(&mut st);
        if let Some(st) = st {
            if !matches!(step, Step::Stale) {
                if let Some(open) = self.state.open.get_mut(&minute) {
                    open.ends.insert(key.clone(), st.clone());
                }
            }
            self.state.cumulative.insert(key.clone(), st);
        }
        step
    }

    fn number(
        &mut self,
        p: &opentelemetry_proto::tonic::metrics::v1::NumberDataPoint,
        kind: Kind,
    ) -> Outcome {
        let Some(value) = p.value.as_ref().map(|v| match v {
            number_data_point::Value::AsDouble(d) => *d,
            number_data_point::Value::AsInt(i) => *i as f64,
        }) else {
            return Outcome::NoValue;
        };
        if p.flags & FLAG_NO_RECORDED_VALUE != 0 || !value.is_finite() {
            return Outcome::NoValue;
        }
        let (minute, key, meta) = match self.admit(p.time_unix_nano, &p.attributes) {
            Ok(x) => x,
            Err(o) => return o,
        };
        match kind {
            Kind::Gauge => fold::add_gauge(self.slot(minute, &key, meta), p.time_unix_nano, value),
            Kind::DeltaSum => {
                if self.first_sight(minute, &key, p.start_time_unix_nano, p.time_unix_nano) {
                    fold::add_sum(self.slot(minute, &key, meta), value);
                }
            }
            Kind::CumulativeSum => {
                let step = self.cumulative(minute, &key, |st| {
                    fold::sum_increase(st, p.start_time_unix_nano, p.time_unix_nano, value)
                });
                if let Step::Increase(d) = step {
                    fold::add_sum(self.slot(minute, &key, meta), d);
                }
            }
        }
        Outcome::Accepted
    }

    fn histogram(
        &mut self,
        p: &opentelemetry_proto::tonic::metrics::v1::HistogramDataPoint,
        delta: bool,
    ) -> Outcome {
        if p.flags & FLAG_NO_RECORDED_VALUE != 0 {
            return Outcome::NoValue;
        }
        // OTLP lets a histogram send no buckets at all (both arrays empty): count and sum only.
        let layout_ok = (p.bucket_counts.is_empty() && p.explicit_bounds.is_empty())
            || p.bucket_counts.len() == p.explicit_bounds.len() + 1;
        if !layout_ok || p.explicit_bounds.iter().any(|b| !b.is_finite()) {
            return Outcome::Malformed;
        }
        // The sum is optional in OTLP (left out by a histogram that records negative values).
        // Without it the minute's sum cannot be told, so the point is not folded.
        let Some(sum) = p.sum else {
            return Outcome::Unsupported;
        };
        // A NaN or infinite sum is no usable value, as for a number point. It must not reach
        // the checkpoint either: JSON has no NaN, and a checkpoint that does not parse stops
        // the store from opening.
        if !sum.is_finite() {
            return Outcome::NoValue;
        }
        let (minute, key, meta) = match self.admit(p.time_unix_nano, &p.attributes) {
            Ok(x) => x,
            Err(o) => return o,
        };
        if delta {
            if self.first_sight(minute, &key, p.start_time_unix_nano, p.time_unix_nano) {
                let inc = fold::HistIncrease {
                    count: p.count,
                    sum,
                    buckets: p.bucket_counts.clone(),
                };
                fold::add_histogram(self.slot(minute, &key, meta), &p.explicit_bounds, &inc);
            }
        } else {
            let step = self.cumulative(minute, &key, |st| {
                fold::histogram_increase(
                    st,
                    p.start_time_unix_nano,
                    p.time_unix_nano,
                    p.count,
                    sum,
                    &p.explicit_bounds,
                    &p.bucket_counts,
                )
            });
            if let Step::Increase(inc) = step {
                fold::add_histogram(self.slot(minute, &key, meta), &p.explicit_bounds, &inc);
            }
        }
        Outcome::Accepted
    }

    fn summary(
        &mut self,
        p: &opentelemetry_proto::tonic::metrics::v1::SummaryDataPoint,
    ) -> Outcome {
        if p.flags & FLAG_NO_RECORDED_VALUE != 0 || !p.sum.is_finite() {
            return Outcome::NoValue;
        }
        let (minute, key, meta) = match self.admit(p.time_unix_nano, &p.attributes) {
            Ok(x) => x,
            Err(o) => return o,
        };
        let step = self.cumulative(minute, &key, |st| {
            fold::summary_increase(st, p.start_time_unix_nano, p.time_unix_nano, p.count, p.sum)
        });
        if let Step::Increase(inc) = step {
            fold::add_summary(self.slot(minute, &key, meta), &inc);
        }
        Outcome::Accepted
    }
}

/// A point of a kind or temporality evald does not fold. A staleness marker is acknowledged
/// as one whatever its kind: it carries no value to refuse.
fn unsupported(flags: u32) -> Outcome {
    if flags & FLAG_NO_RECORDED_VALUE != 0 {
        Outcome::NoValue
    } else {
        Outcome::Unsupported
    }
}

/// How many data points a metric carries.
fn point_count(m: &opentelemetry_proto::tonic::metrics::v1::Metric) -> usize {
    match &m.data {
        Some(metric::Data::Gauge(g)) => g.data_points.len(),
        Some(metric::Data::Sum(s)) => s.data_points.len(),
        Some(metric::Data::Histogram(h)) => h.data_points.len(),
        Some(metric::Data::ExponentialHistogram(h)) => h.data_points.len(),
        Some(metric::Data::Summary(s)) => s.data_points.len(),
        None => 0,
    }
}

/// Attributes as a sorted map of strings.
fn attr_map(attrs: &[KeyValue]) -> BTreeMap<String, String> {
    attrs
        .iter()
        .filter_map(|kv| {
            kv.value
                .as_ref()
                .and_then(any_string)
                .map(|v| (kv.key.clone(), v))
        })
        .collect()
}

/// An attribute's value as a string; arrays and maps as their JSON.
fn any_string(v: &AnyValue) -> Option<String> {
    match v.value.as_ref()? {
        any_value::Value::StringValue(s) => Some(s.clone()),
        any_value::Value::BoolValue(b) => Some(b.to_string()),
        any_value::Value::IntValue(i) => Some(i.to_string()),
        any_value::Value::DoubleValue(d) => Some(d.to_string()),
        any_value::Value::BytesValue(b) => Some(b.iter().map(|x| format!("{x:02x}")).collect()),
        any_value::Value::ArrayValue(a) => Some(
            serde_json::Value::Array(
                a.values
                    .iter()
                    .filter_map(any_string)
                    .map(serde_json::Value::String)
                    .collect(),
            )
            .to_string(),
        ),
        any_value::Value::KvlistValue(kv) => Some(json_of(&attr_map(&kv.values))),
        #[allow(unreachable_patterns)]
        _ => None,
    }
}

/// A sorted map as a JSON object.
fn json_of(map: &BTreeMap<String, String>) -> String {
    serde_json::to_string(map).unwrap_or_else(|_| "{}".to_string())
}

#[cfg(test)]
mod tests;
