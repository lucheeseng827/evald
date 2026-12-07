//! `evald export`: the cold tier as date-partitioned Parquet that a warehouse's external tables
//! read (`ROADMAP-0.6-1.0.md` 5.10).
//!
//! **What it writes.** Every committed block, as it is (the same Parquet, the same schema as
//! `spans` in SQL), under `spans/dt=YYYY-MM-DD/` by the UTC day its spans started: the Hive
//! layout BigQuery, Athena, Snowflake, DuckDB and Spark read as a partitioned table, with `dt` as
//! the partition column. The metrics store's blocks (format 2) go the same way, under
//! `metrics/dt=YYYY-MM-DD/` by the day of their minutes, with the schema of `metrics` in SQL. A
//! manifest at the target's root, `_evald_export.json`, records what has been exported, so a run
//! exports only what is new or changed.
//!
//! **Beside a running evald.** It reads the block files and nothing else, so it takes no lock on
//! the store and runs from cron while `serve` writes (it takes one on the target, so two runs do
//! not interleave). A block counts once it has been stable for a grace window
//! (blocks are published by atomic rename, so a `.parquet` it sees is whole). Spans still in the
//! WAL or the hot tier are exported once they are flushed.
//!
//! **No span twice.** A merge replaces blocks with one, and names them in the merged block's
//! `evald.merged_from`. The export writes the merged block, records it, then deletes the blocks
//! it replaced from the target, and never exports them again. So the target holds each span once,
//! as the store does: between the write and the deletes a reader can see a span twice, and a span
//! sent twice is in two blocks until a merge, the window `POST /v1/sql` has too. A metrics
//! store's hour and day merges name what they replaced the same way, so its rows are there once
//! too.
//!
//! **An archive, not a mirror.** A block retention deletes from the store stays exported.
//!
//! **Targets.** `file://` (a directory), and with the `objstore` feature `s3://` and `gs://` (a
//! bucket and a prefix: [`crate::objstore`]). Every request to a bucket goes through the egress
//! door and is recorded in the ledger, which is in the store, so a bucket is exported by
//! `serve --export-to` ([`attach`]) or by `evald export` on a store no evald holds. Scores are not
//! blocks; `evald scores export` writes them.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The manifest's name, at the target's root.
pub const MANIFEST: &str = "_evald_export.json";
/// What the manifest says it is.
pub const KIND: &str = "evald.export/v1";

/// Where an export writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A local directory: `file:///abs/path`.
    Dir(PathBuf),
    /// A bucket: `s3://bucket/prefix` or `gs://bucket/prefix` (feature `objstore`).
    Remote(Remote),
}

/// The object store a [`Remote`] is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    /// Amazon S3, or a store that speaks its API (`AWS_ENDPOINT_URL`).
    S3,
    /// Google Cloud Storage, through its XML API with an HMAC key.
    Gcs,
}

impl Service {
    pub fn scheme(self) -> &'static str {
        match self {
            Service::S3 => "s3",
            Service::Gcs => "gs",
        }
    }
}

/// A bucket, and the prefix in it the export owns (empty: the whole bucket).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    pub service: Service,
    pub bucket: String,
    pub prefix: String,
}

impl Remote {
    /// The object key of `path`, a path relative to the target.
    pub fn key(&self, path: &str) -> String {
        if self.prefix.is_empty() {
            path.to_string()
        } else {
            format!("{}/{path}", self.prefix)
        }
    }
}

impl std::fmt::Display for Remote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}://{}", self.service.scheme(), self.bucket)?;
        if !self.prefix.is_empty() {
            write!(f, "/{}", self.prefix)?;
        }
        Ok(())
    }
}

impl Target {
    /// `file:///path`, `s3://bucket[/prefix]` or `gs://bucket[/prefix]`. A bucket in a build
    /// without the `objstore` feature is refused with what it needs.
    pub fn parse(s: &str) -> anyhow::Result<Target> {
        if let Some(path) = s.strip_prefix("file://") {
            anyhow::ensure!(
                path.starts_with('/'),
                "--to {s}: a file:// target is an absolute path, as in file:///var/backups/evald"
            );
            return Ok(Target::Dir(PathBuf::from(path)));
        }
        for service in [Service::S3, Service::Gcs] {
            if let Some(rest) = s.strip_prefix(&format!("{}://", service.scheme())) {
                return parse_remote(s, service, rest).map(Target::Remote);
            }
        }
        anyhow::bail!("--to {s}: give file:///path, s3://bucket/prefix or gs://bucket/prefix")
    }
}

fn parse_remote(s: &str, service: Service, rest: &str) -> anyhow::Result<Remote> {
    anyhow::ensure!(
        cfg!(feature = "objstore"),
        "--to {s}: this build has no object-store client. Export to s3:// and gs:// is in builds \
         with the `objstore` feature, through the egress door; this one exports to file://, and \
         that directory can be synced to a bucket"
    );
    let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
    let edge = |c: Option<char>| c.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    anyhow::ensure!(
        (3..=222).contains(&bucket.len())
            && bucket
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c))
            && edge(bucket.chars().next())
            && edge(bucket.chars().last()),
        "--to {s}: {bucket:?} is not a bucket name (3 to 222 of a-z, 0-9, '.', '-', '_', starting \
         and ending with a letter or a digit)"
    );
    let prefix = prefix.trim_end_matches('/');
    anyhow::ensure!(
        prefix.is_empty()
            || prefix.split('/').all(|p| {
                !matches!(p, "" | "." | "..") && !p.chars().any(|c| c.is_control() || c == '\\')
            }),
        "--to {s}: the prefix {prefix:?} has an empty, '.' or '..' segment, or a control \
         character"
    );
    Ok(Remote {
        service,
        bucket: bucket.to_string(),
        prefix: prefix.to_string(),
    })
}

/// One exported block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exported {
    /// Where it is, relative to the target.
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
    /// Rows in it: spans, or a metrics block's rollups.
    pub rows: u64,
    pub exported_unix_secs: u64,
}

/// `_evald_export.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub kind: String,
    /// Each exported block, by its path in the store (`blocks/…` or `metrics/…`).
    pub blocks: BTreeMap<String, Exported>,
    /// Blocks a merge replaced: never exported again while the store still has them.
    pub retired: BTreeSet<String>,
    /// Files a merge replaced, committed here before they are deleted: a run that stopped
    /// between the two makes them on the next run.
    #[serde(default)]
    pub pending_deletes: BTreeSet<String>,
    pub last_run_unix_secs: u64,
}

impl Default for Manifest {
    fn default() -> Self {
        Manifest {
            kind: KIND.into(),
            blocks: BTreeMap::new(),
            retired: BTreeSet::new(),
            pending_deletes: BTreeSet::new(),
            last_run_unix_secs: 0,
        }
    }
}

/// What one run did: the span blocks' counts at the top level, as before format 2, and the
/// metrics blocks' beside them.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    #[serde(flatten)]
    pub spans: Counts,
    /// The metrics store's blocks (`metrics/`): rows are rollups, one per stream per minute.
    pub metrics: Counts,
}

/// What one run did with one kind of block.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Counts {
    /// Committed blocks seen in the store.
    pub blocks_seen: usize,
    /// Written this run (new, or changed since the last).
    pub exported: usize,
    pub exported_bytes: u64,
    pub exported_rows: u64,
    /// Deleted from the target this run: a merge replaced them.
    pub retired: usize,
    /// Blocks younger than the grace window, left for the next run.
    pub too_new: usize,
    /// Blocks not known to be committed yet, left for a later run: the store's index does not
    /// name them, or, without the index, a block the merge replaced is still on disk
    /// ([`export_to`]).
    pub uncommitted: usize,
    /// Every block the target holds after the run, and its rows.
    pub total_blocks: usize,
    pub total_rows: u64,
}

impl Report {
    /// The counts for the block at `rel`, a path in the store.
    fn of(&mut self, rel: &str) -> &mut Counts {
        if is_metrics(rel) {
            &mut self.metrics
        } else {
            &mut self.spans
        }
    }
}

/// Whether a path in the store is the metrics store's.
fn is_metrics(rel: &str) -> bool {
    rel.starts_with(METRICS_PREFIX)
}

const METRICS_PREFIX: &str = "metrics/";

/// Held by a run, at the target's root: two runs on one target would each commit an inventory
/// the other did not see. Never a lock on the store.
pub const LOCK: &str = "_evald_export.lock";

/// Where an export writes: a directory, or a bucket ([`crate::objstore`]). The export itself
/// ([`export_to`]) is the same for both.
pub trait Sink {
    /// Take the target for this run and read its manifest. A target with none must be empty: it
    /// gets a new manifest, committed before any block is written. One that is not an export's,
    /// or that names a path export does not write, is refused.
    fn begin(&mut self) -> anyhow::Result<Manifest>;
    /// Write `bytes` at `path` (relative to the target), whole or not at all.
    fn put(&mut self, path: &str, bytes: Vec<u8>) -> anyhow::Result<()>;
    /// Delete `path`. One already gone is not an error.
    fn delete(&mut self, path: &str) -> anyhow::Result<()>;
    /// Write the manifest.
    fn commit(&mut self, manifest: &Manifest) -> anyhow::Result<()>;
}

/// A directory target: written by temporary file and rename, held by a lock file.
struct DirSink {
    dir: TargetDir,
    lock: Option<File>,
}

impl Sink for DirSink {
    fn begin(&mut self) -> anyhow::Result<Manifest> {
        // One run at a time on a target, until the sink is dropped.
        self.lock = Some(self.dir.lock()?);
        read_manifest(&self.dir)
    }

    fn put(&mut self, path: &str, bytes: Vec<u8>) -> anyhow::Result<()> {
        self.dir.write(path, &bytes)
    }

    fn delete(&mut self, path: &str) -> anyhow::Result<()> {
        self.dir.delete(path)
    }

    fn commit(&mut self, manifest: &Manifest) -> anyhow::Result<()> {
        commit(&self.dir, manifest)
    }
}

/// That `data_dir` is an evald store, before anything opens or reads it.
pub(crate) fn check_store(data_dir: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        data_dir.join("blocks").is_dir()
            || data_dir.join(crate::store::format::FORMAT_FILE).exists(),
        "{} holds no evald store",
        data_dir.display()
    );
    Ok(())
}

/// Export `data_dir`'s committed blocks to a directory. A bucket goes through
/// [`crate::objstore`], which records its requests in the store's egress ledger. `committed` is
/// the store's committed span blocks, from its index, when the caller has the store open
/// ([`export_to`]).
pub fn export(
    data_dir: &Path,
    target: &Target,
    grace: Duration,
    committed: Option<&BTreeSet<String>>,
) -> anyhow::Result<Report> {
    let root = match target {
        Target::Dir(root) => root,
        Target::Remote(r) => anyhow::bail!(
            "{r}: a bucket is exported by `serve --export-to`, or by `evald export` on a store no \
             evald holds, so that its requests are recorded in the egress ledger"
        ),
    };
    check_store(data_dir)?;
    let created = !root.exists();
    fs::create_dir_all(root)?;
    // An export inside the store would be read back as its blocks.
    if fs::canonicalize(root)?.starts_with(fs::canonicalize(data_dir)?) {
        if created {
            let _ = fs::remove_dir(root);
        }
        anyhow::bail!(
            "--to {} is inside --data-dir {}: export to a directory outside the store",
            root.display(),
            data_dir.display()
        );
    }
    export_to(
        data_dir,
        &mut DirSink {
            dir: TargetDir::open(root)?,
            lock: None,
        },
        grace,
        committed,
    )
}

/// Export `data_dir`'s committed blocks to `sink`.
///
/// **Only what the store committed.** A merge renames its output into place and then commits it
/// to the store's index. A crash or a failed commit between the two leaves an output the store
/// never reads and later removes, while the blocks it would have replaced stay live. Exporting it
/// would retire those blocks from the target, and a later merge of a different set of blocks
/// would bring the same spans back under another name. So:
/// - with `committed` (the index's span blocks, from a caller that has the store open, as
///   `serve --export-to` does), a span block the index does not name is left for a later run;
/// - without it (`evald export`, which reads files and never opens the store, so that it runs
///   beside a `serve` holding the index), a merged span block is taken as committed once no block
///   it replaced is left on disk, and no other block on disk claims one of them ([`contested`]).
///   The store unlinks a merge's inputs only once a merge of them is committed, and then after
///   its grace. That merge, or a later one of it, is still on disk, and claims them too, since a
///   merge's provenance names its inputs' inputs. So an uncommitted merge whose inputs a
///   committed one took waits beside it until the store removes it, and is never shipped.
///
/// The metrics store has no index: a merged metrics block is written whole before anything it
/// replaced is removed, and on disk it is what the store reads.
pub fn export_to(
    data_dir: &Path,
    sink: &mut dyn Sink,
    grace: Duration,
    committed: Option<&BTreeSet<String>>,
) -> anyhow::Result<Report> {
    check_store(data_dir)?;
    let mut manifest = sink.begin()?;
    let mut report = Report::default();
    let now = SystemTime::now();

    // First every stable block's provenance, so a block a merge replaced is not exported in
    // the same run that exports the merge. Read on every run, not only for new blocks: a run
    // that died after writing a merged block retires its inputs on the next one.
    let mut present = BTreeSet::new();
    let mut stable = Vec::new();
    // What each merged span block on disk replaced, a block younger than the grace too: the
    // commit rule below weighs every block that claims an input.
    let mut claims: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (rel, abs) in committed_blocks(data_dir)? {
        report.of(&rel).blocks_seen += 1;
        present.insert(rel.clone());
        let settled = fs::metadata(&abs)
            .and_then(|m| m.modified())
            .map(|t| now.duration_since(t).unwrap_or_default() >= grace)
            .unwrap_or(false);
        if !settled {
            report.of(&rel).too_new += 1;
        }
        if !settled && is_metrics(&rel) {
            continue;
        }
        let provenance = if is_metrics(&rel) {
            crate::mstore::merge::read_footer(&abs).map(|f| (f.merged_from, f.rows))
        } else {
            crate::store::cold::read_provenance(&abs).map(|(p, rows)| (p.merged_from, rows))
        };
        let (merged_from, rows) = match provenance {
            Ok(p) => p,
            // A merge's grace ran out mid-run: gone, and its spans are in the merged block.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(anyhow::anyhow!("{}: {e}", abs.display())),
        };
        if !is_metrics(&rel) && !merged_from.is_empty() {
            claims.insert(rel.clone(), merged_from.iter().cloned().collect());
        }
        if settled {
            stable.push((rel, abs, rows, merged_from));
        }
    }

    // Then what the store has committed (above), and only that: nothing else is exported, and
    // nothing else retires a block.
    let unknown = if committed.is_none() {
        merges_not_known_committed(&claims, &present)
    } else {
        BTreeSet::new()
    };
    let (stable, waiting): (Vec<_>, Vec<_>) =
        stable
            .into_iter()
            .partition(|(rel, ..): &(String, PathBuf, u64, Vec<String>)| {
                is_metrics(rel)
                    || match committed {
                        Some(index) => index.contains(rel),
                        None => !unknown.contains(rel),
                    }
            });
    // A committed merge's inputs are out of the index while they wait out its grace: replaced,
    // not waiting. What is counted is a merge not yet known to be committed.
    let replaced_on_disk: BTreeSet<&String> = claims.values().flatten().collect();
    for (rel, ..) in &waiting {
        if !replaced_on_disk.contains(rel) {
            report.of(rel).uncommitted += 1;
        }
    }
    let superseded: BTreeSet<String> = stable
        .iter()
        .flat_map(|(_, _, _, from)| from.iter().cloned())
        .collect();

    for (rel, abs, rows, _) in &stable {
        if superseded.contains(rel) || manifest.retired.contains(rel) {
            continue;
        }
        let bytes = match fs::read(abs) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        let sha256 = hex::encode(Sha256::digest(&bytes));
        if manifest.blocks.get(rel).is_some_and(|e| e.sha256 == sha256) {
            continue;
        }
        let dest = destination(rel)?;
        let len = bytes.len() as u64;
        sink.put(&dest, bytes)?;
        let counts = report.of(rel);
        counts.exported += 1;
        counts.exported_bytes += len;
        counts.exported_rows += *rows;
        manifest.blocks.insert(
            rel.clone(),
            Exported {
                path: dest,
                bytes: len,
                sha256,
                rows: *rows,
                exported_unix_secs: unix(now),
            },
        );
    }

    // A merge's inputs leave the target only once the merge is in it. A merged block that
    // vanished mid-run (retention) retires nothing.
    let lists: Vec<(&str, &[String])> = stable
        .iter()
        .map(|(rel, _, _, from)| (rel.as_str(), from.as_slice()))
        .collect();
    let replaced = replaced(&lists, |rel| manifest.blocks.contains_key(rel));
    for rel in &replaced {
        if let Some(e) = manifest.blocks.remove(rel) {
            manifest.pending_deletes.insert(e.path);
            report.of(rel).retired += 1;
        }
        manifest.retired.insert(rel.clone());
    }
    // A retired block the store no longer has will not come back.
    manifest.retired.retain(|rel| present.contains(rel));
    manifest.last_run_unix_secs = unix(now);
    // Committed before anything is deleted, with the deletes it owes: a run that stops between
    // the two leaves them recorded, and the next run makes them.
    sink.commit(&manifest)?;
    if !manifest.pending_deletes.is_empty() {
        for path in std::mem::take(&mut manifest.pending_deletes) {
            sink.delete(&path)?;
        }
        sink.commit(&manifest)?;
    }
    for (rel, e) in &manifest.blocks {
        let counts = report.of(rel);
        counts.total_blocks += 1;
        counts.total_rows += e.rows;
    }
    Ok(report)
}

/// The blocks the target no longer needs: every block a merge in it replaced (`landed`), and
/// every block those replaced while they are still on disk (a merge of a merge the store wrote
/// before merged blocks carried their ancestry).
fn replaced(stable: &[(&str, &[String])], landed: impl Fn(&str) -> bool) -> BTreeSet<String> {
    let lists: BTreeMap<&str, &[String]> = stable.iter().copied().collect();
    let mut queue: Vec<&String> = stable
        .iter()
        .filter(|(rel, _)| landed(rel))
        .flat_map(|(_, from)| from.iter())
        .collect();
    let mut out = BTreeSet::new();
    while let Some(rel) = queue.pop() {
        if out.insert(rel.clone()) {
            if let Some(from) = lists.get(rel.as_str()) {
                queue.extend(from.iter());
            }
        }
    }
    out
}

/// The merged span blocks on disk that a reader without the store's index cannot take as
/// committed yet: one whose inputs are not all gone from disk, or one that shares an input with
/// another merged block on disk when neither replaced the other. The store unlinks a merge's
/// inputs only after a merge of them is committed, and a merge's provenance names its inputs'
/// inputs, so a merge outside this set is committed. `claims` is each merged block on disk with
/// what it replaced; `present` is every block on disk, a block younger than any grace included.
/// Used by `evald export` and by the fleet uploader, which both read a store a running node holds.
pub fn merges_not_known_committed(
    claims: &BTreeMap<String, BTreeSet<String>>,
    present: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut out = contested(claims);
    for (rel, from) in claims {
        if from.iter().any(|f| present.contains(f)) {
            out.insert(rel.clone());
        }
    }
    out
}

/// The merged blocks on disk that share an input with another one, neither having replaced the
/// other: of two such, at most one is committed (a block leaves the index once, in one merge),
/// and which cannot be told without the index. So both wait until the store has removed the one
/// it never committed. `claims` is each merged block's inputs, its inputs' inputs among them.
fn contested(claims: &BTreeMap<String, BTreeSet<String>>) -> BTreeSet<String> {
    let mut by_input: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (rel, from) in claims {
        for input in from {
            by_input.entry(input).or_default().push(rel);
        }
    }
    let mut out = BTreeSet::new();
    for claimants in by_input.values() {
        for (i, a) in claimants.iter().enumerate() {
            for b in &claimants[i + 1..] {
                let (from_a, from_b) = (&claims[*a], &claims[*b]);
                if !from_a.contains(*b) && !from_b.contains(*a) {
                    out.insert(a.to_string());
                    out.insert(b.to_string());
                }
            }
        }
    }
    out
}

/// The target's manifest, or a new one, committed before any block is written: a target with
/// no manifest must be empty, so nothing an export did not write is ever written over. One
/// that is not an export's, or that names a path export does not write, is refused.
fn read_manifest(dir: &TargetDir) -> anyhow::Result<Manifest> {
    let at = dir.path.join(MANIFEST).display().to_string();
    match dir.read(MANIFEST)? {
        None => {
            anyhow::ensure!(
                !dir.holds_more_than_the_lock()?,
                "{} holds files and no {MANIFEST}: give an empty directory, or one an earlier \
                 export wrote",
                dir.path.display()
            );
            let m = Manifest::default();
            commit(dir, &m)?;
            Ok(m)
        }
        Some(bytes) => parse_manifest(&bytes, &at),
    }
}

/// A manifest read from `at`, checked. Blocks are deleted from the target at the paths the
/// manifest gives: one that is not where export puts that block (an edited manifest, `../…`
/// or an absolute path) would delete outside the target, so it is refused.
pub(crate) fn parse_manifest(bytes: &[u8], at: &str) -> anyhow::Result<Manifest> {
    let m: Manifest = serde_json::from_slice(bytes).map_err(|e| anyhow::anyhow!("{at}: {e}"))?;
    anyhow::ensure!(m.kind == KIND, "{at} is a {:?}, not an {KIND}", m.kind);
    for (rel, e) in &m.blocks {
        anyhow::ensure!(
            is_export_path(&e.path) && destination(rel).is_ok_and(|d| d == e.path),
            "{at}: {rel} is listed at {:?}, not where evald export puts it. The manifest was \
             edited or not written by evald export, so nothing is written or deleted",
            e.path
        );
    }
    for p in &m.pending_deletes {
        anyhow::ensure!(
            is_export_path(p),
            "{at}: a delete of {p:?}, not a path evald export writes. The manifest was edited or \
             not written by evald export, so nothing is written or deleted"
        );
    }
    Ok(m)
}

/// `serve --export-to`: what to export, how often, and the grace a block must have.
#[derive(Debug, Clone)]
pub struct Job {
    /// The target as given, for the log.
    pub to: String,
    pub target: Target,
    pub every: Duration,
    pub grace: Duration,
}

/// Export `data_dir` on `job`'s schedule from inside `serve`, which holds the store, so a
/// bucket's requests land in the egress ledger. The first run is at start; a failed run is
/// logged, and the next one tries again.
pub fn attach(store: &crate::Store, data_dir: &Path, job: Job) {
    tracing::info!(
        to = %job.to,
        every_secs = job.every.as_secs(),
        grace_secs = job.grace.as_secs(),
        "export: exporting the cold tier on a schedule"
    );
    let (store, data_dir) = (store.clone(), data_dir.to_path_buf());
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(job.every);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            match run_job(&store, &data_dir, &job).await {
                Ok(r) => tracing::info!(
                    to = %job.to,
                    exported = r.spans.exported,
                    exported_rows = r.spans.exported_rows,
                    retired = r.spans.retired,
                    too_new = r.spans.too_new,
                    total_blocks = r.spans.total_blocks,
                    metric_blocks_exported = r.metrics.exported,
                    metric_blocks_retired = r.metrics.retired,
                    metric_blocks = r.metrics.total_blocks,
                    "export: done"
                ),
                Err(e) => {
                    tracing::error!(to = %job.to, error = %format!("{e:#}"), "export: run failed")
                }
            }
        }
    });
}

async fn run_job(store: &crate::Store, data_dir: &Path, job: &Job) -> anyhow::Result<Report> {
    match &job.target {
        Target::Dir(_) => {
            let (data_dir, target, grace) = (data_dir.to_path_buf(), job.target.clone(), job.grace);
            let store = store.clone();
            tokio::task::spawn_blocking(move || {
                // Read before the export lists the blocks: a merge committed in between waits
                // for the next run, and never ships uncommitted.
                let committed = store.committed_block_paths()?;
                export(&data_dir, &target, grace, Some(&committed))
            })
            .await?
        }
        #[cfg(feature = "objstore")]
        Target::Remote(remote) => crate::objstore::run(store, data_dir, remote, job.grace).await,
        #[cfg(not(feature = "objstore"))]
        Target::Remote(remote) => {
            let _ = store;
            anyhow::bail!("{remote}: this build has no object-store client")
        }
    }
}

/// Write the manifest.
fn commit(dir: &TargetDir, manifest: &Manifest) -> anyhow::Result<()> {
    dir.write(MANIFEST, serde_json::to_string_pretty(manifest)?.as_bytes())
}

/// Every `.parquet` under `blocks/` and `metrics/`, by its path in the store, sorted. A `.tmp`
/// is a write in progress and never exported.
fn committed_blocks(data_dir: &Path) -> anyhow::Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    let mut dirs = vec![
        data_dir.join("blocks"),
        data_dir.join(crate::mstore::METRICS_SUBDIR),
    ];
    while let Some(dir) = dirs.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "parquet") {
                let rel = path
                    .strip_prefix(data_dir)
                    .unwrap_or(&path)
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                out.push((rel, path));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// `blocks/YYYY/MM/DD/[HH/]<file>` → `spans/dt=YYYY-MM-DD/<file>`, and
/// `metrics/YYYY/MM/DD/[HH/]<file>` → `metrics/dt=YYYY-MM-DD/<file>`. A block's file name is
/// unique within its day (a span block's names its WAL seqnos, a metrics block's its minute, hour
/// or day), so an hour's and a day's blocks share a partition.
fn destination(rel: &str) -> anyhow::Result<String> {
    let parts: Vec<&str> = rel.split('/').collect();
    let table = match parts.first() {
        Some(&"blocks") => "spans",
        Some(&"metrics") => "metrics",
        _ => anyhow::bail!("{rel} is not in blocks/ or metrics/"),
    };
    let date = (parts.len() >= 5
        && [parts[1], parts[2], parts[3]]
            .iter()
            .all(|p| p.chars().all(|c| c.is_ascii_digit())))
    .then(|| format!("{}-{}-{}", parts[1], parts[2], parts[3]))
    .ok_or_else(|| anyhow::anyhow!("{rel} is not in a {}/YYYY/MM/DD partition", parts[0]))?;
    Ok(format!("{table}/dt={date}/{}", parts[parts.len() - 1]))
}

/// `spans/dt=YYYY-MM-DD/<file>` or `metrics/dt=YYYY-MM-DD/<file>`: where export writes a block,
/// and all it ever deletes.
fn is_export_path(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    let date = |d: &str| {
        d.len() == 10
            && d.chars().enumerate().all(|(i, c)| {
                if i == 4 || i == 7 {
                    c == '-'
                } else {
                    c.is_ascii_digit()
                }
            })
    };
    parts.len() == 3
        && matches!(parts[0], "spans" | "metrics")
        && parts[1].strip_prefix("dt=").is_some_and(date)
        && !matches!(parts[2], "" | "." | "..")
}

/// A directory target, opened once. Every write, read and delete is of a path inside it, and
/// none follows a symbolic link: `spans/` or a `dt=` directory linked elsewhere would carry a
/// write or a delete out of the target.
///
/// On unix the target is held by a descriptor, and each path is walked from it one component at
/// a time with `openat(O_NOFOLLOW)`, the file opened, renamed or unlinked relative to the
/// directory reached. There is no check apart from the use, so nothing can be swapped for a link
/// in between. Elsewhere each path is checked for links, component by component, before it is
/// used.
struct TargetDir {
    path: PathBuf,
    #[cfg(unix)]
    fd: rustix::fd::OwnedFd,
}

fn refused(at: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "{} is a symbolic link: export writes and deletes only inside the target",
        at.display()
    )
}

/// `fd` as a file, when it is a regular one: a FIFO or a device at a name export reads or
/// locks is refused, not read.
#[cfg(unix)]
fn regular(fd: rustix::fd::OwnedFd, at: &Path) -> anyhow::Result<File> {
    use rustix::fs::{fstat, FileType};
    let st =
        fstat(&fd).map_err(|e| anyhow::anyhow!("{}: {}", at.display(), std::io::Error::from(e)))?;
    anyhow::ensure!(
        FileType::from_raw_mode(st.st_mode) == FileType::RegularFile,
        "{} is not a regular file: export reads and writes only its own files there",
        at.display()
    );
    Ok(File::from(fd))
}

/// The temporary name a write of `name` goes through: its own, created exclusively, so an
/// existing file or link of that name is never followed or truncated.
fn temp_name(name: &str, attempt: u32) -> String {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(".{name}.{}-{nanos}-{attempt}.tmp", std::process::id())
}

/// `rel`'s directories and its last component, refusing `.`, `..` and empty parts.
fn split_rel(rel: &str) -> anyhow::Result<(Vec<&str>, &str)> {
    let mut parts: Vec<&str> = rel.split('/').collect();
    let name = parts.pop().unwrap_or_default();
    anyhow::ensure!(
        parts
            .iter()
            .chain(std::iter::once(&name))
            .all(|p| !matches!(*p, "" | "." | "..")),
        "{rel:?} is not a path inside the target"
    );
    Ok((parts, name))
}

#[cfg(unix)]
impl TargetDir {
    /// The target itself is the operator's to name, a link included: it is resolved once, here.
    fn open(path: &Path) -> anyhow::Result<TargetDir> {
        use rustix::fs::{openat, Mode, OFlags, CWD};
        let fd = openat(
            CWD,
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| anyhow::anyhow!("{}: {}", path.display(), std::io::Error::from(e)))?;
        Ok(TargetDir {
            path: path.to_path_buf(),
            fd,
        })
    }

    /// The directory holding `rel`'s last component, walked from the target without following a
    /// link, and that component. Missing directories are made when `create`; without it, a
    /// missing one is `None`.
    fn parent<'r>(
        &self,
        rel: &'r str,
        create: bool,
    ) -> anyhow::Result<Option<(rustix::fd::OwnedFd, &'r str)>> {
        use rustix::fs::{mkdirat, openat, Mode, OFlags};
        use rustix::io::Errno;
        const DIR: OFlags = OFlags::RDONLY
            .union(OFlags::DIRECTORY)
            .union(OFlags::NOFOLLOW)
            .union(OFlags::CLOEXEC);
        let (dirs, name) = split_rel(rel)?;
        let mut dir = openat(&self.fd, ".", DIR, Mode::empty()).map_err(std::io::Error::from)?;
        let mut walked = self.path.clone();
        for part in dirs {
            walked.push(part);
            let opened = match openat(&dir, part, DIR, Mode::empty()) {
                Err(Errno::NOENT) if create => {
                    match mkdirat(&dir, part, Mode::from_bits_truncate(0o755)) {
                        Ok(()) | Err(Errno::EXIST) => {}
                        Err(e) => {
                            return Err(anyhow::anyhow!(
                                "{}: {}",
                                walked.display(),
                                std::io::Error::from(e)
                            ))
                        }
                    }
                    openat(&dir, part, DIR, Mode::empty())
                }
                Err(Errno::NOENT) => return Ok(None),
                other => other,
            };
            dir = opened.map_err(|e| self.why(&dir, part, &walked, e))?;
        }
        Ok(Some((dir, name)))
    }

    /// Why `name` in `dir` could not be opened: a link (whatever error the platform gives for
    /// `O_NOFOLLOW` on one), or the error itself.
    fn why(
        &self,
        dir: &rustix::fd::OwnedFd,
        name: &str,
        at: &Path,
        e: rustix::io::Errno,
    ) -> anyhow::Error {
        use rustix::fs::{statat, AtFlags, FileType};
        match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode).is_symlink() => refused(at),
            _ => anyhow::anyhow!("{}: {}", at.display(), std::io::Error::from(e)),
        }
    }

    /// The file at `rel`, or `None` when it is not there.
    fn read(&self, rel: &str) -> anyhow::Result<Option<Vec<u8>>> {
        use rustix::fs::{openat, Mode, OFlags};
        use std::io::Read;
        let Some((dir, name)) = self.parent(rel, false)? else {
            return Ok(None);
        };
        // Non-blocking, so that a FIFO at `rel` is refused below rather than waited on.
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        match openat(&dir, name, flags, Mode::empty()) {
            Ok(fd) => {
                let at = self.path.join(rel);
                let file = regular(fd, &at)?;
                let mut bytes = Vec::new();
                (&file)
                    .read_to_end(&mut bytes)
                    .map_err(|e| anyhow::anyhow!("{}: {e}", at.display()))?;
                Ok(Some(bytes))
            }
            Err(rustix::io::Errno::NOENT) => Ok(None),
            Err(e) => Err(self.why(&dir, name, &self.path.join(rel), e)),
        }
    }

    /// Whether the target holds anything but the run lock, listed from the held descriptor.
    fn holds_more_than_the_lock(&self) -> anyhow::Result<bool> {
        let entries = rustix::fs::Dir::read_from(&self.fd)
            .map_err(|e| anyhow::anyhow!("{}: {}", self.path.display(), std::io::Error::from(e)))?;
        for entry in entries {
            let entry = entry.map_err(|e| {
                anyhow::anyhow!("{}: {}", self.path.display(), std::io::Error::from(e))
            })?;
            let name = entry.file_name().to_bytes();
            if !matches!(name, b"." | b"..") && name != LOCK.as_bytes() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Write `bytes` at `rel` by a fsynced temporary file, a rename and a fsync of the
    /// directory: whole or not at all. The rename replaces a link at `rel`, never follows it.
    fn write(&self, rel: &str, bytes: &[u8]) -> anyhow::Result<()> {
        use rustix::fs::{fsync, openat, renameat, unlinkat, AtFlags, Mode, OFlags};
        let (dir, name) = self.parent(rel, true)?.ok_or_else(|| {
            anyhow::anyhow!("{}: no directory for it", self.path.join(rel).display())
        })?;
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut opened = None;
        for attempt in 0..8 {
            let tmp = temp_name(name, attempt);
            match openat(&dir, tmp.as_str(), flags, Mode::from_bits_truncate(0o644)) {
                Ok(fd) => {
                    opened = Some((tmp, File::from(fd)));
                    break;
                }
                Err(rustix::io::Errno::EXIST) => continue,
                Err(e) => return Err(std::io::Error::from(e).into()),
            }
        }
        let (tmp, mut f) = opened.ok_or_else(|| {
            anyhow::anyhow!(
                "{}: no free temporary name beside it",
                self.path.join(rel).display()
            )
        })?;
        let written = f
            .write_all(bytes)
            .and_then(|()| f.sync_all())
            .and_then(|()| renameat(&dir, tmp.as_str(), &dir, name).map_err(Into::into))
            .and_then(|()| fsync(&dir).map_err(Into::into));
        if let Err(e) = written {
            let _ = unlinkat(&dir, tmp.as_str(), AtFlags::empty());
            return Err(anyhow::anyhow!("{}: {e}", self.path.join(rel).display()));
        }
        Ok(())
    }

    /// Delete `rel`: the file itself, or the link at it, never what a link names. One already
    /// gone is not an error.
    fn delete(&self, rel: &str) -> anyhow::Result<()> {
        use rustix::fs::{unlinkat, AtFlags};
        let Some((dir, name)) = self.parent(rel, false)? else {
            return Ok(());
        };
        match unlinkat(&dir, name, AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(()),
            Err(e) => Err(anyhow::anyhow!(
                "{}: {}",
                self.path.join(rel).display(),
                std::io::Error::from(e)
            )),
        }
    }

    /// The run lock's file, opened without following a link.
    fn lock_file(&self) -> anyhow::Result<File> {
        use rustix::fs::{openat, Mode, OFlags};
        // Non-blocking, so that a FIFO at the lock's name is refused below rather than waited on.
        let flags =
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let at = self.path.join(LOCK);
        match openat(&self.fd, LOCK, flags, Mode::from_bits_truncate(0o644)) {
            Ok(fd) => regular(fd, &at),
            Err(e) => {
                let dir = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
                Err(match openat(&self.fd, ".", dir, Mode::empty()) {
                    Ok(dir) => self.why(&dir, LOCK, &at, e),
                    Err(_) => anyhow::anyhow!("{}: {}", at.display(), std::io::Error::from(e)),
                })
            }
        }
    }
}

#[cfg(not(unix))]
impl TargetDir {
    fn open(path: &Path) -> anyhow::Result<TargetDir> {
        Ok(TargetDir {
            path: path.to_path_buf(),
        })
    }

    /// Refuse a symbolic link on the way to `rel`.
    fn confined(&self, rel: &str) -> anyhow::Result<()> {
        split_rel(rel)?;
        let mut at = self.path.clone();
        for part in rel.split('/') {
            at.push(part);
            match fs::symlink_metadata(&at) {
                Ok(m) if m.file_type().is_symlink() => return Err(refused(&at)),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn read(&self, rel: &str) -> anyhow::Result<Option<Vec<u8>>> {
        self.confined(rel)?;
        match fs::read(self.path.join(rel)) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(anyhow::anyhow!("{}: {e}", self.path.join(rel).display())),
        }
    }

    fn holds_more_than_the_lock(&self) -> anyhow::Result<bool> {
        for entry in fs::read_dir(&self.path)? {
            if entry?.file_name() != LOCK {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn write(&self, rel: &str, bytes: &[u8]) -> anyhow::Result<()> {
        self.confined(rel)?;
        let dest = self.path.join(rel);
        let dir = dest.parent().unwrap_or(&self.path).to_path_buf();
        fs::create_dir_all(&dir)?;
        let name = dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut opened = None;
        for attempt in 0..8 {
            let tmp = dir.join(temp_name(&name, attempt));
            match File::options().write(true).create_new(true).open(&tmp) {
                Ok(f) => {
                    opened = Some((tmp, f));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        let (tmp, mut f) = opened.ok_or_else(|| {
            anyhow::anyhow!("{}: no free temporary name beside it", dest.display())
        })?;
        let written = f
            .write_all(bytes)
            .and_then(|()| f.sync_all())
            .and_then(|()| fs::rename(&tmp, &dest));
        if let Err(e) = written {
            let _ = fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(())
    }

    fn delete(&self, rel: &str) -> anyhow::Result<()> {
        self.confined(rel)?;
        match fs::remove_file(self.path.join(rel)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    fn lock_file(&self) -> anyhow::Result<File> {
        self.confined(LOCK)?;
        Ok(File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.path.join(LOCK))?)
    }
}

impl TargetDir {
    /// Take the target's run lock, or say another run holds it.
    fn lock(&self) -> anyhow::Result<File> {
        let f = self.lock_file()?;
        match f.try_lock() {
            Ok(()) => Ok(f),
            Err(fs::TryLockError::WouldBlock) => anyhow::bail!(
                "another evald export is writing to {}: one run at a time on a target",
                self.path.display()
            ),
            Err(fs::TryLockError::Error(e)) => {
                anyhow::bail!("could not lock {}: {e}", self.path.join(LOCK).display())
            }
        }
    }
}

fn unix(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `evald.export/v1` only gains fields, and each has a default (docs/STABILITY.md), so a
    /// target's manifest written before a field was added is carried on from, not refused.
    /// `pending_deletes` is the field with a default today: a manifest without it reads.
    #[test]
    fn a_v1_manifest_without_its_defaulted_field_still_reads() {
        let first = r#"{ "kind": "evald.export/v1", "blocks": {
            "blocks/2023/11/14/22/a.parquet": { "path": "spans/dt=2023-11-14/a.parquet",
                "bytes": 10, "sha256": "ab", "rows": 3, "exported_unix_secs": 1700000000 } },
            "retired": [], "last_run_unix_secs": 1700000000 }"#;
        let m: Manifest = serde_json::from_str(first).unwrap();
        assert_eq!(m.kind, KIND);
        assert_eq!(
            m.blocks["blocks/2023/11/14/22/a.parquet"].path,
            "spans/dt=2023-11-14/a.parquet"
        );
        assert!(m.retired.is_empty());
        assert!(m.pending_deletes.is_empty());
    }

    #[test]
    fn a_merge_retires_its_inputs_only_once_it_is_in_the_target() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let (m, n) = (s(&["a", "b"]), s(&["m", "c"]));
        let none: Vec<String> = Vec::new();
        // N is in the target and replaced M, which is still on disk and replaced A and B.
        let stable = [
            ("m", m.as_slice()),
            ("n", n.as_slice()),
            ("d", none.as_slice()),
        ];
        let landed = |rel: &str| rel == "n" || rel == "d";
        let got: Vec<String> = replaced(&stable, landed).into_iter().collect();
        assert_eq!(got, s(&["a", "b", "c", "m"]));
        // A merge that is not in the target (it vanished mid-run) retires nothing.
        assert!(replaced(&stable, |rel| rel == "d").is_empty());
        // A merge that carries its ancestry retires all of it without M on disk.
        let full = s(&["m", "a", "b", "c"]);
        let got: Vec<String> = replaced(&[("n", full.as_slice())], |_| true)
            .into_iter()
            .collect();
        assert_eq!(got, s(&["a", "b", "c", "m"]));
    }

    #[test]
    fn only_spans_and_metrics_dt_paths_are_export_paths() {
        assert!(is_export_path("spans/dt=2026-11-15/a.parquet"));
        assert!(is_export_path("metrics/dt=2026-11-15/h-490000.parquet"));
        for bad in [
            "metrics/2026/11/15/m-1.parquet",
            "metrics/state.json",
            "scores/dt=2026-11-15/a.parquet",
            "../x",
            "/etc/passwd",
            "spans/dt=2026-11-15/..",
            "spans/dt=26-11-15/a.parquet",
            "spans/x/a.parquet",
            "spans/dt=2026-11-15/a/b.parquet",
            "blocks/2026/11/15/a.parquet",
        ] {
            assert!(!is_export_path(bad), "{bad}");
        }
    }

    #[test]
    fn a_block_lands_in_its_day_s_partition() {
        assert_eq!(
            destination("blocks/2026/11/15/09/00000000000000000041-0.parquet").unwrap(),
            "spans/dt=2026-11-15/00000000000000000041-0.parquet"
        );
        assert_eq!(
            destination("blocks/2026/11/15/day-00000000000000000001-00000000000000000099.parquet")
                .unwrap(),
            "spans/dt=2026-11-15/day-00000000000000000001-00000000000000000099.parquet"
        );
        assert!(destination("blocks/stray.parquet").is_err());
        assert_eq!(
            destination("metrics/2025/11/24/16/m-29400000.parquet").unwrap(),
            "metrics/dt=2025-11-24/m-29400000.parquet"
        );
        assert_eq!(
            destination("metrics/2025/11/24/d-20416.parquet").unwrap(),
            "metrics/dt=2025-11-24/d-20416.parquet"
        );
        assert!(destination("metrics/state.json").is_err());
        assert!(destination("wal/2025/11/24/x.parquet").is_err());
    }

    #[test]
    fn targets() {
        assert_eq!(
            Target::parse("file:///var/archive").unwrap(),
            Target::Dir("/var/archive".into())
        );
        assert!(Target::parse("file://relative").is_err());
        assert!(Target::parse("/var/archive").is_err());
        if !cfg!(feature = "objstore") {
            let s3 = Target::parse("s3://bucket/evald").unwrap_err().to_string();
            assert!(s3.contains("`objstore` feature"), "{s3}");
            return;
        }
        assert_eq!(
            Target::parse("s3://my-bucket/evald/prod/").unwrap(),
            Target::Remote(Remote {
                service: Service::S3,
                bucket: "my-bucket".into(),
                prefix: "evald/prod".into(),
            })
        );
        let gs = Target::parse("gs://archive.example.com").unwrap();
        let Target::Remote(gs) = gs else {
            panic!("not a bucket")
        };
        assert_eq!((gs.service, gs.prefix.as_str()), (Service::Gcs, ""));
        assert_eq!(
            gs.key("spans/dt=2026-11-15/a.parquet"),
            "spans/dt=2026-11-15/a.parquet"
        );
        assert_eq!(gs.to_string(), "gs://archive.example.com");
        for bad in [
            "s3://ab",
            "s3://Bucket/x",
            "s3://-bucket",
            "s3://bucket/../x",
            "s3://bucket/a//b",
            "gs://bucket/./x",
        ] {
            assert!(Target::parse(bad).is_err(), "{bad}");
        }
    }

    /// The target is walked from a descriptor, one component at a time, and no operation follows
    /// a link anywhere on its path: a write, a read, a delete and the lock all refuse one at each
    /// depth, and nothing outside the target is written, read or removed. A link at the last
    /// component is a name in the target: a write replaces it and a delete removes it, and what
    /// it pointed to is untouched.
    #[cfg(unix)]
    #[test]
    fn the_target_is_walked_without_following_a_link() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let (root, outside) = (tmp.path().join("target"), tmp.path().join("outside"));
        fs::create_dir_all(root.join("spans/dt=2026-11-25")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("victim.parquet"), b"not the export's").unwrap();
        let dir = TargetDir::open(&root).unwrap();

        // Writes make what is missing and land inside.
        dir.write("metrics/dt=2026-11-25/a.parquet", b"a").unwrap();
        assert_eq!(
            fs::read(root.join("metrics/dt=2026-11-25/a.parquet")).unwrap(),
            b"a"
        );
        assert_eq!(
            dir.read("metrics/dt=2026-11-25/a.parquet")
                .unwrap()
                .unwrap(),
            b"a"
        );
        assert_eq!(
            dir.read("metrics/dt=2026-11-26/none.parquet").unwrap(),
            None
        );

        // A link at the first or the second directory: every operation through it is refused.
        let refuses = |rel: &str| {
            let at = |r: anyhow::Result<()>| {
                let e = r.expect_err(rel).to_string();
                assert!(e.contains("is a symbolic link"), "{rel}: {e}");
            };
            at(dir.write(rel, b"x"));
            at(dir.delete(rel));
            at(dir.read(rel).map(|_| ()));
        };
        fs::rename(root.join("spans"), tmp.path().join("spans-moved")).unwrap();
        symlink(&outside, root.join("spans")).unwrap();
        refuses("spans/victim.parquet");
        refuses("spans/dt=2026-11-25/victim.parquet");
        fs::remove_file(root.join("spans")).unwrap();
        fs::create_dir_all(root.join("spans")).unwrap();
        symlink(&outside, root.join("spans/dt=2026-11-25")).unwrap();
        refuses("spans/dt=2026-11-25/victim.parquet");
        assert_eq!(
            fs::read(outside.join("victim.parquet")).unwrap(),
            b"not the export's"
        );
        assert_eq!(
            fs::read_dir(&outside).unwrap().count(),
            1,
            "nothing written there"
        );

        // A link as the last component: replaced by a write, removed by a delete, followed by
        // neither, and not read through.
        fs::remove_file(root.join("spans/dt=2026-11-25")).unwrap();
        fs::create_dir_all(root.join("spans/dt=2026-11-25")).unwrap();
        let leaf = root.join("spans/dt=2026-11-25/b.parquet");
        symlink(outside.join("victim.parquet"), &leaf).unwrap();
        assert!(dir
            .read("spans/dt=2026-11-25/b.parquet")
            .unwrap_err()
            .to_string()
            .contains("is a symbolic link"));
        dir.write("spans/dt=2026-11-25/b.parquet", b"b").unwrap();
        assert!(!fs::symlink_metadata(&leaf)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&leaf).unwrap(), b"b");
        symlink(
            outside.join("victim.parquet"),
            root.join("spans/dt=2026-11-25/c.parquet"),
        )
        .unwrap();
        dir.delete("spans/dt=2026-11-25/c.parquet").unwrap();
        assert!(fs::symlink_metadata(root.join("spans/dt=2026-11-25/c.parquet")).is_err());
        assert_eq!(
            fs::read(outside.join("victim.parquet")).unwrap(),
            b"not the export's"
        );

        // The lock, linked elsewhere, is refused rather than created through the link.
        symlink(outside.join("lock"), root.join(LOCK)).unwrap();
        assert!(dir
            .lock()
            .unwrap_err()
            .to_string()
            .contains("is a symbolic link"));
        assert!(!outside.join("lock").exists());

        // And no path leaves the target by `..`.
        assert!(dir.write("../escape.parquet", b"x").is_err());
        assert!(dir.delete("spans/../../outside/victim.parquet").is_err());
        assert_eq!(
            fs::read(outside.join("victim.parquet")).unwrap(),
            b"not the export's"
        );

        // Every operation goes through the descriptor taken at open, never the path again: with
        // the target moved and a link to elsewhere put at its path, a write still lands in the
        // target. A check of the path followed by a use of the path would have written through
        // the link.
        let moved = tmp.path().join("target-moved");
        fs::rename(&root, &moved).unwrap();
        symlink(&outside, &root).unwrap();
        dir.write("spans/dt=2026-11-25/d.parquet", b"d").unwrap();
        assert_eq!(
            fs::read(moved.join("spans/dt=2026-11-25/d.parquet")).unwrap(),
            b"d"
        );
        assert!(
            !outside.join("spans").exists(),
            "nothing written through the link"
        );
    }

    /// The check that a new target is empty lists the directory export holds, not whatever is
    /// at its path by then; and a FIFO where export reads or locks is refused, not waited on.
    #[cfg(unix)]
    #[test]
    fn the_target_is_listed_through_its_descriptor_and_only_files_are_read() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let (root, elsewhere) = (tmp.path().join("target"), tmp.path().join("elsewhere"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("theirs.csv"), b"not the export's").unwrap();
        let dir = TargetDir::open(&root).unwrap();
        assert!(!dir.holds_more_than_the_lock().unwrap());
        fs::write(root.join(LOCK), b"").unwrap();
        assert!(!dir.holds_more_than_the_lock().unwrap(), "the lock alone");

        // Moved, with a link to a directory that holds files put at its path: still empty.
        let moved = tmp.path().join("target-moved");
        fs::rename(&root, &moved).unwrap();
        symlink(&elsewhere, &root).unwrap();
        assert!(!dir.holds_more_than_the_lock().unwrap());
        fs::write(moved.join("x"), b"").unwrap();
        assert!(dir.holds_more_than_the_lock().unwrap());
        fs::remove_file(moved.join("x")).unwrap();

        // A FIFO at the manifest's name and at the lock's: refused at once.
        fs::remove_file(moved.join(LOCK)).unwrap();
        for name in [MANIFEST, LOCK] {
            let c = std::ffi::CString::new(moved.join(name).into_os_string().into_encoded_bytes())
                .unwrap();
            // SAFETY: `c` is a NUL-terminated path that outlives the call.
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0, "{name}");
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let read = dir.read(MANIFEST).map(|_| ()).map_err(|e| e.to_string());
            let lock = dir.lock().map(|_| ()).map_err(|e| e.to_string());
            tx.send((read, lock)).unwrap();
        });
        let (read, lock) = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("a FIFO is refused, not waited on");
        for r in [read, lock] {
            let e = r.expect_err("a FIFO is not read");
            assert!(e.contains("is not a regular file"), "{e}");
        }
    }

    /// Two merges on disk claiming one block, neither having replaced the other: one of them
    /// was never committed, so both wait. A merge and a later merge of it are not in conflict.
    #[test]
    fn two_merges_that_claim_one_block_are_contested() {
        let claims = |list: &[(&str, &[&str])]| -> BTreeMap<String, BTreeSet<String>> {
            list.iter()
                .map(|(rel, from)| {
                    (
                        rel.to_string(),
                        from.iter().map(|f| f.to_string()).collect(),
                    )
                })
                .collect()
        };
        // An orphan of A, B, C beside the committed merge of A, B, C and D.
        assert_eq!(
            contested(&claims(&[
                ("o", &["a", "b", "c"]),
                ("m", &["a", "b", "c", "d"])
            ])),
            BTreeSet::from(["o".into(), "m".into()])
        );
        // A later merge of `m` and E names `m` and its inputs: no conflict.
        assert!(contested(&claims(&[("m", &["a", "b"]), ("n", &["m", "a", "b", "e"])])).is_empty());
        // Disjoint merges do not conflict, and a conflict marks only the two that share a block.
        assert!(contested(&claims(&[("m", &["a", "b"]), ("n", &["c", "d"])])).is_empty());
        let three = contested(&claims(&[
            ("o", &["a", "b"]),
            ("m", &["a", "b", "c"]),
            ("n", &["d"]),
        ]));
        assert_eq!(three, BTreeSet::from(["o".into(), "m".into()]));
    }
}
