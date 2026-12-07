//! Merging closed minutes into hour and day blocks, removing the blocks a merge replaced, and
//! retention (`ROADMAP-0.7-0.8.md` §4.1; `METRICS_STORE_DECISION.md` §4 and §6.5).
//!
//! **Why merge.** Every closed minute is its own block, so a day is 1,440 files. A block's
//! fixed cost (4.6 KiB) makes them about four times the bytes of the same day in one block
//! (decision §4), and every one is a file a query opens. So per-minute blocks are a transient:
//! once an hour can gain no more minutes, its blocks merge into one hour block, and once a day
//! can gain no more, everything in it merges into one day block. A row is rewritten at most
//! twice, and a store holds about one block per past day, one per past hour of today, and one
//! per minute of the current hour.
//!
//! **When a period is frozen.** The store refuses a point whose minute's close time has passed
//! unless that minute is still open, so a minute before both the oldest open minute and the
//! clock's close boundary can never gain a block. An hour or a day that ends at or before that
//! minute is frozen, and merging it cannot miss a block still to come.
//!
//! **No index, so the blocks say what they replaced.** The metrics store finds its blocks by
//! listing `metrics/`. A merged block names the blocks it replaced in its footer
//! (`evald.merged_from`: data-dir-relative paths, as a span merge writes them), and a block named
//! by any merged block on disk is not read. The merged block is written whole (temporary file,
//! fsync, rename, directory fsync) before anything is removed, so a reader sees every row once:
//! from the inputs before the rename, from the merged block after it. The inputs stay for at
//! least a grace (`--cold-merge-grace-secs`), since a query that listed them a moment before is
//! still reading them; then they are removed. A merged block names everything it replaced, its
//! inputs and theirs, as a span merge does: removing an input never brings back a block it had
//! replaced, and an export that shipped a minute's block retires it when the day's block lands,
//! though it never saw the hour's.
//!
//! A merged block's list can only name blocks in its own period, so a reader opens its footer
//! only while another block on disk lies in that period: during a merge's grace, or after a
//! crash in it. A past day's block alone in its day is read without opening its list.
//!
//! **Retention** removes whole blocks whose last minute is older than the window
//! (`--metrics-retention`, default 30 days), the blocks a merge replaced included.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use arrow_array::RecordBatch;
use datafusion::arrow::compute::{
    concat_batches, lexsort_to_indices, take_record_batch, SortColumn, SortOptions,
};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;
use parquet::file::reader::{FileReader, SerializedFileReader};

use super::block;
use super::fold::Minute;
use super::METRICS_SUBDIR;

/// The footer key listing the blocks a merged block replaced: a JSON array of data-dir-relative
/// paths. The span store's key, so a consumer reads both kinds of merge the same way.
pub const META_MERGED_FROM: &str = crate::store::cold::META_MERGED_FROM;
/// The footer key naming the unix hour an hour block covers, beside `evald.format`.
pub const META_METRICS_HOUR: &str = "evald.metrics.hour";
/// The footer key naming the unix day a day block covers.
pub const META_METRICS_DAY: &str = "evald.metrics.day";

const MINUTES_PER_HOUR: i64 = 60;
const MINUTES_PER_DAY: i64 = 1_440;
/// The store's row-group size, as the minute blocks and the span blocks use.
const ROW_GROUP_ROWS: usize = 65_536;
/// Rows read from an input at a time.
const READ_BATCH_ROWS: usize = 8_192;
/// A merge whose inputs hold at most this many bytes of column data, uncompressed, is sorted
/// series-major in memory, as a minute's block is: a stream's minutes lie together, and the
/// block compresses up to 12% better (decision §4). A larger one is written in its inputs'
/// order, one batch at a time, so a merge's memory stays bounded whatever a day holds.
const SORT_MAX_BYTES: i64 = 32 << 20;

/// What a block's file name says it covers. A file the store did not name this way is still
/// read (every `.parquet` under `metrics/` is), but never merged, removed or pruned around.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Covers {
    /// `m-<unix minute>[-n].parquet`: one closed minute.
    Minute(Minute),
    /// `h-<unix hour>[-n].parquet`: an hour's minutes, merged.
    Hour(i64),
    /// `d-<unix day>[-n].parquet`: a day's blocks, merged.
    Day(i64),
}

impl Covers {
    /// Read a block's file name.
    pub fn of(file_name: &str) -> Option<Covers> {
        let stem = file_name.strip_suffix(".parquet")?;
        let mut parts = stem.split('-');
        let tag = parts.next()?;
        let n = parts.next().filter(|n| digits(n))?.parse::<i64>().ok()?;
        if parts.next().is_some_and(|k| !digits(k)) || parts.next().is_some() {
            return None;
        }
        match tag {
            "m" => Some(Covers::Minute(n)),
            "h" => Some(Covers::Hour(n)),
            "d" => Some(Covers::Day(n)),
            _ => None,
        }
    }

    pub fn first_minute(self) -> Minute {
        match self {
            Covers::Minute(m) => m,
            Covers::Hour(h) => h * MINUTES_PER_HOUR,
            Covers::Day(d) => d * MINUTES_PER_DAY,
        }
    }

    pub fn last_minute(self) -> Minute {
        match self {
            Covers::Minute(m) => m,
            Covers::Hour(h) => h * MINUTES_PER_HOUR + MINUTES_PER_HOUR - 1,
            Covers::Day(d) => d * MINUTES_PER_DAY + MINUTES_PER_DAY - 1,
        }
    }

    fn day(self) -> i64 {
        self.first_minute().div_euclid(MINUTES_PER_DAY)
    }

    fn is_merged(self) -> bool {
        !matches!(self, Covers::Minute(_))
    }

    fn hour(self) -> Option<i64> {
        match self {
            Covers::Minute(m) => Some(m.div_euclid(MINUTES_PER_HOUR)),
            Covers::Hour(h) => Some(h),
            Covers::Day(_) => None,
        }
    }

    /// Minutes first, then hours, then days: the order blocks are removed in, inputs before
    /// what replaced them.
    fn rank(self) -> u8 {
        match self {
            Covers::Minute(_) => 0,
            Covers::Hour(_) => 1,
            Covers::Day(_) => 2,
        }
    }
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// One block on disk.
#[derive(Debug, Clone)]
pub struct Block {
    /// Its data-dir-relative path, `/`-separated: `metrics/YYYY/MM/DD/HH/m-<minute>.parquet`.
    /// What a merged block's `evald.merged_from` names.
    pub rel: String,
    pub path: PathBuf,
    pub covers: Option<Covers>,
    pub bytes: u64,
    pub modified: Option<SystemTime>,
    /// What a merged block replaced, as its footer says. Read only while another block on disk
    /// lies in its period (empty otherwise, when it has replaced nothing still on disk), and
    /// always empty for a minute's block.
    pub merged_from: Vec<String>,
    /// A merged block whose footer could not be read. It replaces nothing, so whatever it
    /// replaced is read again while still on disk, and a query that reads it fails on it,
    /// loudly, rather than this listing failing every query.
    pub unreadable: bool,
}

/// The blocks under `metrics/`, and which of them a merge has replaced.
#[derive(Debug, Default)]
pub struct Inventory {
    pub blocks: Vec<Block>,
    /// Each replaced block, and since when: the oldest modification time among the merged
    /// blocks naming it (`None`: none could be read, so its grace has not started).
    replaced: BTreeMap<String, Option<SystemTime>>,
}

impl Inventory {
    /// List `metrics_dir`. A merged block's footer is read only while another block on disk lies
    /// in its period. A block removed while this lists is left out; a missing `metrics_dir` (a
    /// format-1 store) is no blocks.
    pub fn read(metrics_dir: &Path) -> io::Result<Inventory> {
        let mut blocks = Vec::new();
        for path in block::block_files(metrics_dir)? {
            let meta = match fs::metadata(&path) {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let covers = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(Covers::of);
            blocks.push(Block {
                rel: rel_of(metrics_dir, &path),
                path,
                covers,
                bytes: meta.len(),
                modified: meta.modified().ok(),
                merged_from: Vec::new(),
                unreadable: false,
            });
        }
        let spans: Vec<(usize, Minute, Minute)> = blocks
            .iter()
            .enumerate()
            .filter_map(|(i, b)| b.covers.map(|c| (i, c.first_minute(), c.last_minute())))
            .collect();
        let mut vanished = BTreeSet::new();
        for &(i, first, last) in &spans {
            if !blocks[i].covers.is_some_and(Covers::is_merged) {
                continue;
            }
            let shares_period = spans
                .iter()
                .any(|&(j, f, l)| j != i && f >= first && l <= last);
            if !shares_period {
                continue;
            }
            match read_footer(&blocks[i].path) {
                Ok(f) => blocks[i].merged_from = f.merged_from,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    vanished.insert(i);
                }
                Err(e) => {
                    tracing::warn!(path = %blocks[i].path.display(), error = %e, "a merged metrics block's footer is unreadable");
                    blocks[i].unreadable = true;
                }
            }
        }
        if !vanished.is_empty() {
            let mut i = 0;
            blocks.retain(|_| {
                i += 1;
                !vanished.contains(&(i - 1))
            });
        }
        let mut replaced: BTreeMap<String, Option<SystemTime>> = BTreeMap::new();
        for b in &blocks {
            for r in &b.merged_from {
                let since = replaced.entry(r.clone()).or_insert(b.modified);
                *since = match (*since, b.modified) {
                    (Some(a), Some(c)) => Some(a.min(c)),
                    (a, c) => a.or(c),
                };
            }
        }
        Ok(Inventory { blocks, replaced })
    }

    /// Whether a block is read: no merged block on disk names it.
    pub fn is_live(&self, rel: &str) -> bool {
        !self.replaced.contains_key(rel)
    }

    /// The blocks a query reads.
    pub fn live(&self) -> impl Iterator<Item = &Block> {
        self.blocks.iter().filter(|b| self.is_live(&b.rel))
    }
}

/// The blocks a query reads, sorted: every block under `metrics_dir` that no merged block on
/// disk has replaced.
pub fn live_blocks(metrics_dir: &Path) -> io::Result<Vec<PathBuf>> {
    Ok(Inventory::read(metrics_dir)?
        .live()
        .map(|b| b.path.clone())
        .collect())
}

/// What a block's footer says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Footer {
    pub rows: u64,
    /// The blocks it replaced (empty unless it is a merge).
    pub merged_from: Vec<String>,
}

/// Read a metrics block's footer.
pub fn read_footer(path: &Path) -> io::Result<Footer> {
    let reader = SerializedFileReader::new(File::open(path)?).map_err(io::Error::other)?;
    let meta = reader.metadata().file_metadata();
    let merged_from = match meta
        .key_value_metadata()
        .and_then(|kv| kv.iter().find(|e| e.key == META_MERGED_FROM))
        .and_then(|e| e.value.as_deref())
    {
        Some(s) => serde_json::from_str::<Vec<String>>(s).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("its {META_MERGED_FROM} is not a JSON array of paths: {e}"),
            )
        })?,
        None => Vec::new(),
    };
    Ok(Footer {
        rows: meta.num_rows().max(0) as u64,
        merged_from,
    })
}

/// `metrics/` and the path under `metrics_dir`, `/`-separated.
fn rel_of(metrics_dir: &Path, path: &Path) -> String {
    let under = path.strip_prefix(metrics_dir).unwrap_or(path);
    std::iter::once(METRICS_SUBDIR.to_string())
        .chain(
            under
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned()),
        )
        .collect::<Vec<_>>()
        .join("/")
}

/// What a merge pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeReport {
    /// Merged blocks written.
    pub merges: usize,
    /// Blocks they replaced.
    pub blocks_in: usize,
    pub rows: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub outputs: Vec<PathBuf>,
    /// Merges that failed: logged, and tried again by the next pass.
    pub failed: usize,
}

/// Merge every frozen period holding two blocks or more: each day ending at or before
/// `frozen_before` into a day block, then each such hour of a day still open into an hour block.
/// A day merges everything in it, so its last hour is not first merged alone. Fails only if
/// `metrics_dir` cannot be listed; a merge that fails is logged, counted, and the rest go on.
pub fn merge_frozen(metrics_dir: &Path, frozen_before: Minute) -> io::Result<MergeReport> {
    let inventory = Inventory::read(metrics_dir)?;
    let present: BTreeSet<&str> = inventory.blocks.iter().map(|b| b.rel.as_str()).collect();
    let mut days: BTreeMap<i64, Vec<&Block>> = BTreeMap::new();
    let mut hours: BTreeMap<i64, Vec<&Block>> = BTreeMap::new();
    for b in inventory.live() {
        let Some(c) = b.covers else { continue };
        days.entry(c.day()).or_default().push(b);
        if let Some(h) = c.hour() {
            hours.entry(h).or_default().push(b);
        }
    }
    let mut report = MergeReport::default();
    let run = |covers: Covers, inputs: &[&Block], report: &mut MergeReport| {
        // A merged block that cannot be read is not merged into another: what it holds is
        // unknown, and what it replaced may be on disk and read again.
        if inputs.iter().any(|b| b.unreadable) {
            return;
        }
        match write_merged(metrics_dir, covers, inputs, &present) {
            Ok(out) => {
                report.merges += 1;
                report.blocks_in += inputs.len();
                report.rows += out.rows;
                report.bytes_in += inputs.iter().map(|b| b.bytes).sum::<u64>();
                report.bytes_out += out.bytes;
                report.outputs.push(out.path);
            }
            Err(e) => {
                report.failed += 1;
                tracing::error!(?covers, inputs = inputs.len(), error = %e, "metrics merge failed; its blocks stay as they are");
            }
        }
    };
    let mut merged_days = BTreeSet::new();
    for (&day, blocks) in &days {
        if (day + 1) * MINUTES_PER_DAY <= frozen_before && blocks.len() >= 2 {
            merged_days.insert(day);
            run(Covers::Day(day), blocks, &mut report);
        }
    }
    for (&hour, blocks) in &hours {
        let day = hour.div_euclid(24);
        if !merged_days.contains(&day)
            && (hour + 1) * MINUTES_PER_HOUR <= frozen_before
            && blocks.len() >= 2
        {
            run(Covers::Hour(hour), blocks, &mut report);
        }
    }
    Ok(report)
}

struct Output {
    path: PathBuf,
    bytes: u64,
    rows: u64,
}

/// Write `inputs` as one block covering `covers`, durably, under a name no block on disk has
/// and none of its inputs' lists names.
fn write_merged(
    metrics_dir: &Path,
    covers: Covers,
    inputs: &[&Block],
    present: &BTreeSet<&str>,
) -> io::Result<Output> {
    let (dir_rel, stem, key, n) = match covers {
        Covers::Hour(h) => (
            block::block_path(h * MINUTES_PER_HOUR)
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default(),
            format!("h-{h}"),
            META_METRICS_HOUR,
            h,
        ),
        Covers::Day(d) => (day_dir(d), format!("d-{d}"), META_METRICS_DAY, d),
        Covers::Minute(_) => {
            return Err(io::Error::other(
                "a minute's block is written by its close, not merged",
            ))
        }
    };
    let dir = metrics_dir.join(dir_rel);
    block::create_dir_durable(metrics_dir, &dir)?;

    // What it replaces: its inputs, and everything they replaced, as their own lists say.
    let mut merged_from: BTreeSet<String> = BTreeSet::new();
    for b in inputs {
        merged_from.insert(b.rel.clone());
        if b.covers.is_some_and(Covers::is_merged) {
            merged_from.extend(
                read_footer(&b.path)
                    .map_err(|e| with_path(e, &b.path))?
                    .merged_from,
            );
        }
    }
    // A name no block on disk has, and that no list names: a list naming it would hide it.
    let mut path = dir.join(format!("{stem}.parquet"));
    let mut k = 1;
    while path.exists() || {
        let rel = rel_of(metrics_dir, &path);
        present.contains(rel.as_str()) || merged_from.contains(&rel)
    } {
        path = dir.join(format!("{stem}-{k}.parquet"));
        k += 1;
    }

    // The inputs in time order. Their sizes first, from the footers alone; then each is opened
    // only while it is read, so a merge holds one input's descriptor at a time, however many
    // inputs a period has (a day never merged by hour is up to 1,440).
    let ordered: Vec<&Path> = {
        let mut v: Vec<&&Block> = inputs.iter().collect();
        v.sort_by_key(|b| (b.covers.map(Covers::first_minute), b.rel.clone()));
        v.into_iter().map(|b| b.path.as_path()).collect()
    };
    let mut uncompressed: i64 = 0;
    for p in &ordered {
        uncompressed += SerializedFileReader::new(File::open(p)?)
            .map_err(|e| with_path(io::Error::other(e), p))?
            .metadata()
            .row_groups()
            .iter()
            .map(|rg| rg.total_byte_size())
            .sum::<i64>();
    }

    let tmp = path.with_extension("parquet.tmp");
    let props = WriterProperties::builder()
        .set_compression(Compression::SNAPPY)
        .set_max_row_group_row_count(Some(ROW_GROUP_ROWS))
        .set_key_value_metadata(Some(vec![
            KeyValue::new(
                crate::store::cold::META_FORMAT.to_string(),
                crate::store::format::FORMAT_VERSION.to_string(),
            ),
            KeyValue::new(key.to_string(), n.to_string()),
            KeyValue::new(
                META_MERGED_FROM.to_string(),
                serde_json::to_string(&merged_from).map_err(io::Error::other)?,
            ),
        ]))
        .build();
    let mut rows = 0u64;
    let written = (|| -> io::Result<()> {
        let file = File::create(&tmp)?;
        let mut w =
            ArrowWriter::try_new(file, block::schema(), Some(props)).map_err(io::Error::other)?;
        if uncompressed <= SORT_MAX_BYTES {
            let mut batches = Vec::new();
            for p in &ordered {
                read_each(p, |batch| {
                    batches.push(batch);
                    Ok(())
                })?;
            }
            let all = concat_batches(&block::schema(), &batches).map_err(io::Error::other)?;
            drop(batches);
            let sorted = sort_series_major(&all)?;
            rows = sorted.num_rows() as u64;
            w.write(&sorted).map_err(io::Error::other)?;
        } else {
            for p in &ordered {
                read_each(p, |batch| {
                    rows += batch.num_rows() as u64;
                    w.write(&batch).map_err(io::Error::other)
                })?;
            }
        }
        w.close().map_err(io::Error::other)?;
        // Through a handle opened for writing: Windows flushes a file (FlushFileBuffers) only
        // through one, and refuses a read-only handle with "Access is denied".
        fs::OpenOptions::new().write(true).open(&tmp)?.sync_all()?;
        fs::rename(&tmp, &path)
    })();
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    block::fsync_dir(&dir)?;
    let bytes = fs::metadata(&path)?.len();
    Ok(Output { path, bytes, rows })
}

/// Open the block at `path`, hand each of its batches to `f` under the block schema, and close
/// it again.
fn read_each(path: &Path, mut f: impl FnMut(RecordBatch) -> io::Result<()>) -> io::Result<()> {
    let reader = ParquetRecordBatchReaderBuilder::try_new(File::open(path)?)
        .and_then(|b| b.with_batch_size(READ_BATCH_ROWS).build())
        .map_err(|e| with_path(io::Error::other(e), path))?;
    for batch in reader {
        let batch = batch.map_err(|e| with_path(io::Error::other(e), path))?;
        f(conform(batch, path)?)?;
    }
    Ok(())
}

/// `YYYY/MM/DD` for unix day `d`.
fn day_dir(d: i64) -> PathBuf {
    let dt = chrono::DateTime::from_timestamp(d * MINUTES_PER_DAY * 60, 0)
        .unwrap_or(chrono::DateTime::UNIX_EPOCH);
    PathBuf::from(dt.format("%Y/%m/%d").to_string())
}

/// A block's batch, under the block schema: one with other columns is not a metrics block.
fn conform(batch: RecordBatch, path: &Path) -> io::Result<RecordBatch> {
    RecordBatch::try_new(block::schema(), batch.columns().to_vec()).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not a metrics block: {e}", path.display()),
        )
    })
}

/// Sorted as a minute's block is: service, name, labels, source, scope, then minute.
fn sort_series_major(batch: &RecordBatch) -> io::Result<RecordBatch> {
    let options = SortOptions {
        descending: false,
        nulls_first: true,
    };
    let columns: Vec<SortColumn> = [
        "service",
        "name",
        "labels",
        "resource",
        "scope",
        "minute_unix",
    ]
    .iter()
    .map(|c| -> io::Result<SortColumn> {
        Ok(SortColumn {
            values: batch
                .column_by_name(c)
                .ok_or_else(|| io::Error::other(format!("no {c} column")))?
                .clone(),
            options: Some(options),
        })
    })
    .collect::<io::Result<_>>()?;
    let indices = lexsort_to_indices(&columns, None).map_err(io::Error::other)?;
    take_record_batch(batch, &indices).map_err(io::Error::other)
}

fn with_path(e: io::Error, path: &Path) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

/// What a removal pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Removed {
    pub blocks: usize,
    pub bytes: u64,
    /// Blocks a query reads after the pass.
    pub live: usize,
    /// Removals, or syncs of a directory after them, that failed: logged, and the rest of their
    /// phase still made, so the counts above are what was removed. A phase with a failure ends
    /// the pass, and the next pass tries again.
    pub failed: usize,
}

/// Remove every block a merge replaced at least `grace` before `now`. A query that listed it
/// earlier has had the grace to read it.
pub fn remove_replaced(
    metrics_dir: &Path,
    grace: Duration,
    now: SystemTime,
    frozen_before: Minute,
) -> io::Result<Removed> {
    let inventory = Inventory::read(metrics_dir)?;
    let due: Vec<&Block> = inventory
        .blocks
        .iter()
        .filter(|b| {
            inventory.replaced.get(&b.rel).is_some_and(|since| {
                since.is_some_and(|t| now.duration_since(t).is_ok_and(|age| age >= grace))
            })
        })
        .collect();
    let mut removed = remove(metrics_dir, &due, frozen_before);
    removed.live = inventory.live().count();
    Ok(removed)
}

/// Remove every block whose last minute is before `cutoff`, whether a query reads it or a merge
/// replaced it: minutes first, then hours, then days.
pub fn remove_before(
    metrics_dir: &Path,
    cutoff: Minute,
    frozen_before: Minute,
) -> io::Result<Removed> {
    let inventory = Inventory::read(metrics_dir)?;
    let mut due: Vec<&Block> = inventory
        .blocks
        .iter()
        .filter(|b| b.covers.is_some_and(|c| c.last_minute() < cutoff))
        .collect();
    due.sort_by_key(|b| (b.covers.map(Covers::rank), b.rel.clone()));
    let mut removed = remove(metrics_dir, &due, frozen_before);
    removed.live = inventory
        .live()
        .filter(|b| !b.covers.is_some_and(|c| c.last_minute() < cutoff))
        .count();
    Ok(removed)
}

/// Remove `blocks`, make the removals durable, and remove the directories of frozen periods
/// left empty. A block already gone is not an error; one that cannot be removed is logged and
/// counted, and the others are still removed.
fn remove(metrics_dir: &Path, blocks: &[&Block], frozen_before: Minute) -> Removed {
    let mut removed = Removed::default();
    let failed = |removed: &mut Removed, what: &str, path: &Path, e: io::Error| {
        removed.failed += 1;
        tracing::error!(path = %path.display(), error = %e, "metrics store could not {what}");
    };
    // In phases: minutes, then hours, then days. Each phase's removals are made durable before
    // the next phase begins, and a phase with a failure ends the pass, so a block is never
    // removed before the blocks it replaced are gone for good: a crash, or a removal that
    // failed, never brings back a block whose merge is gone. The next pass tries again.
    let mut phases: BTreeMap<u8, Vec<&Block>> = BTreeMap::new();
    for b in blocks {
        phases
            .entry(b.covers.map_or(u8::MAX, Covers::rank))
            .or_default()
            .push(b);
    }
    let mut all_dirs = BTreeSet::new();
    let mut gone = Vec::new();
    for phase in phases.values() {
        let failures = removed.failed;
        let mut dirs = BTreeSet::new();
        for b in phase {
            match fs::remove_file(&b.path) {
                Ok(()) => {
                    gone.push(*b);
                    if let Some(d) = b.path.parent() {
                        dirs.insert(d.to_path_buf());
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => failed(&mut removed, "remove a block", &b.path, e),
            }
        }
        for d in dirs.iter().rev() {
            if let Err(e) = block::fsync_dir(d) {
                failed(&mut removed, "sync a directory after removing blocks", d, e);
            }
        }
        all_dirs.extend(dirs);
        if removed.failed > failures {
            break;
        }
    }
    // Deepest first, so an hour's directory goes before its day's.
    for d in all_dirs.iter().rev() {
        if let Err(e) = prune(metrics_dir, d, frozen_before) {
            failed(&mut removed, "remove an empty directory", d, e);
        }
    }
    removed.blocks = gone.len();
    removed.bytes = gone.iter().map(|b| b.bytes).sum();
    removed
}

/// Remove `dir` and each parent left empty, up to `metrics_dir`, while it is a frozen period's
/// directory: nothing will be written into it again, so removing it races no write.
fn prune(metrics_dir: &Path, dir: &Path, frozen_before: Minute) -> io::Result<()> {
    let mut dir = dir.to_path_buf();
    while dir != metrics_dir {
        let Ok(under) = dir.strip_prefix(metrics_dir) else {
            return Ok(());
        };
        let parts: Vec<String> = under
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        if !period_end(&parts).is_some_and(|end| end <= frozen_before) {
            return Ok(());
        }
        match fs::remove_dir(&dir) {
            Ok(()) => {}
            // Not empty, or already gone: either way nothing more to prune up this path.
            Err(_) => return Ok(()),
        }
        let Some(parent) = dir.parent().map(Path::to_path_buf) else {
            return Ok(());
        };
        block::fsync_dir(&parent)?;
        dir = parent;
    }
    Ok(())
}

/// The first minute after the period a directory under `metrics/` holds: `YYYY/MM/DD/HH`,
/// `YYYY/MM/DD`, `YYYY/MM` or `YYYY`. `None` for anything else.
fn period_end(parts: &[String]) -> Option<Minute> {
    use chrono::NaiveDate;
    let num = |i: usize, len: usize| -> Option<u32> {
        let p = parts.get(i)?;
        (p.len() == len && digits(p)).then(|| p.parse().ok())?
    };
    let year = num(0, 4)? as i32;
    let end = match parts.len() {
        1 => NaiveDate::from_ymd_opt(year + 1, 1, 1)?.and_hms_opt(0, 0, 0)?,
        2 => {
            let month = num(1, 2)?;
            let (y, m) = if month == 12 {
                (year + 1, 1)
            } else {
                (year, month + 1)
            };
            NaiveDate::from_ymd_opt(year, month, 1)?;
            NaiveDate::from_ymd_opt(y, m, 1)?.and_hms_opt(0, 0, 0)?
        }
        3 => NaiveDate::from_ymd_opt(year, num(1, 2)?, num(2, 2)?)?
            .succ_opt()?
            .and_hms_opt(0, 0, 0)?,
        4 => {
            NaiveDate::from_ymd_opt(year, num(1, 2)?, num(2, 2)?)?.and_hms_opt(num(3, 2)?, 0, 0)?
                + chrono::TimeDelta::try_hours(1)?
        }
        _ => return None,
    };
    Some(end.and_utc().timestamp().div_euclid(60))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_block_name_says_what_it_covers() {
        assert_eq!(
            Covers::of("m-28333333.parquet"),
            Some(Covers::Minute(28333333))
        );
        assert_eq!(
            Covers::of("m-28333333-1.parquet"),
            Some(Covers::Minute(28333333))
        );
        assert_eq!(Covers::of("h-472222.parquet"), Some(Covers::Hour(472222)));
        assert_eq!(Covers::of("d-19675-2.parquet"), Some(Covers::Day(19675)));
        for other in [
            "m-.parquet",
            "m-12x.parquet",
            "m-1-2-3.parquet",
            "m-1-.parquet",
            "x-1.parquet",
            "m-1.parquet.tmp",
            "state.json",
            "merged-1-2.parquet",
        ] {
            assert_eq!(Covers::of(other), None, "{other}");
        }
        let h = Covers::Hour(472222);
        assert_eq!((h.first_minute(), h.last_minute()), (28333320, 28333379));
        let d = Covers::Day(19675);
        assert_eq!(
            (d.first_minute(), d.last_minute()),
            (19675 * 1440, 19675 * 1440 + 1439)
        );
        assert_eq!(Covers::Minute(28333333).hour(), Some(472222));
        assert_eq!(Covers::Minute(28333333).day(), 19675);
    }

    #[test]
    fn a_block_that_cannot_be_removed_keeps_the_block_that_replaced_it() {
        let dir = tempfile::tempdir().unwrap();
        let metrics = dir.path().join("metrics");
        let hour = metrics.join("2023/11/14/22");
        fs::create_dir_all(&hour).unwrap();
        // A minute's "block" that unlink refuses (it is a directory), and the day block that
        // replaced it, both due.
        let stuck = hour.join("m-28333333.parquet");
        fs::create_dir(&stuck).unwrap();
        let day = metrics.join("2023/11/14/d-19675.parquet");
        fs::write(&day, b"x").unwrap();
        let block = |path: &Path, covers| Block {
            rel: rel_of(&metrics, path),
            path: path.to_path_buf(),
            covers: Some(covers),
            bytes: 1,
            modified: None,
            merged_from: Vec::new(),
            unreadable: false,
        };
        let (m, d) = (
            block(&stuck, Covers::Minute(28333333)),
            block(&day, Covers::Day(19675)),
        );
        // Given day first: removal still goes minutes first, and stops at the failure.
        let removed = remove(&metrics, &[&d, &m], Minute::MAX);
        assert_eq!((removed.blocks, removed.failed), (0, 1));
        assert!(
            day.exists(),
            "the day block outlives the minute it replaced"
        );

        fs::remove_dir(&stuck).unwrap();
        fs::write(&stuck, b"x").unwrap();
        let removed = remove(&metrics, &[&d, &m], Minute::MAX);
        assert_eq!((removed.blocks, removed.failed), (2, 0));
        assert!(
            !metrics.join("2023").exists(),
            "the emptied past periods go too"
        );
    }

    #[test]
    fn a_directory_s_period_ends_where_the_calendar_says() {
        let p = |s: &str| s.split('/').map(String::from).collect::<Vec<_>>();
        let minute = |y, m, d, h| {
            chrono::NaiveDate::from_ymd_opt(y, m, d)
                .unwrap()
                .and_hms_opt(h, 0, 0)
                .unwrap()
                .and_utc()
                .timestamp()
                / 60
        };
        assert_eq!(
            period_end(&p("2023/11/14/22")),
            Some(minute(2023, 11, 14, 23))
        );
        assert_eq!(
            period_end(&p("2023/11/14/23")),
            Some(minute(2023, 11, 15, 0))
        );
        assert_eq!(period_end(&p("2023/11/30")), Some(minute(2023, 12, 1, 0)));
        assert_eq!(period_end(&p("2023/12")), Some(minute(2024, 1, 1, 0)));
        assert_eq!(period_end(&p("2024/02")), Some(minute(2024, 3, 1, 0)));
        assert_eq!(period_end(&p("2023")), Some(minute(2024, 1, 1, 0)));
        for other in [
            "2023/13",
            "2023/11/31",
            "2023/11/14/24",
            "23/11",
            "2023/11/14/22/x",
            "x",
        ] {
            assert_eq!(period_end(&p(other)), None, "{other}");
        }
    }
}
