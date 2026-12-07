//! What a closed minute is on disk: one Parquet block under `metrics/YYYY/MM/DD/HH/`, and the
//! checkpoint (`metrics/state.json`) that carries each cumulative stream's last point across a
//! restart (`METRICS_STORE_DECISION.md` §4, §6.4–6.5).
//!
//! Both are written durably — a temporary file, fsynced, renamed into place, then the
//! directory fsynced — and in that order: the checkpoint first, then the block. A crash
//! between the two loses that minute, which the loss bound already allows; the other order
//! would count a counter's increase twice after a restart.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow_array::builder::{Float64Builder, ListBuilder, StringBuilder, UInt64Builder};
use arrow_array::{ArrayRef, Int64Array, RecordBatch};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;
use serde::{Deserialize, Serialize};

use super::fold::{Agg, Cumulative, Minute};

/// The checkpoint's file name, inside `metrics/`.
pub const CHECKPOINT_FILE: &str = "state.json";

/// The footer key naming what a metrics block holds, beside `evald.format`.
pub const META_METRICS_MINUTE: &str = "evald.metrics.minute";

/// The store's row-group size, as the span blocks use.
const ROW_GROUP_ROWS: usize = 65_536;

/// Who a stream is: everything but its values. Shared by every minute the stream appears in.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StreamMeta {
    pub name: String,
    pub unit: String,
    /// The point's attributes, as a JSON object of strings with sorted keys.
    pub labels: String,
    /// The resource's attributes, the same way.
    pub resource: String,
    /// The instrumentation scope's name (empty when the sender gives none). Part of the
    /// stream's identity: two libraries reporting one metric are two streams.
    pub scope: String,
    pub service: Option<String>,
    pub host: Option<String>,
    pub model: Option<String>,
    pub gpu: Option<String>,
}

/// One stream's rollup for one minute.
#[derive(Debug, Clone)]
pub struct Row {
    pub minute: Minute,
    pub meta: Arc<StreamMeta>,
    pub agg: Agg,
}

/// The block schema. Column order is part of the on-disk format (`docs/FORMAT.md`).
pub fn schema() -> SchemaRef {
    let u64_list = DataType::List(Arc::new(Field::new("item", DataType::UInt64, true)));
    Arc::new(Schema::new(vec![
        Field::new("minute_unix", DataType::Int64, false),
        Field::new("name", DataType::Utf8, false),
        Field::new("unit", DataType::Utf8, false),
        Field::new("kind", DataType::Utf8, false),
        Field::new("labels", DataType::Utf8, false),
        Field::new("resource", DataType::Utf8, false),
        Field::new("scope", DataType::Utf8, false),
        Field::new("service", DataType::Utf8, true),
        Field::new("host", DataType::Utf8, true),
        Field::new("model", DataType::Utf8, true),
        Field::new("gpu", DataType::Utf8, true),
        Field::new("gauge_last", DataType::Float64, true),
        Field::new("gauge_min", DataType::Float64, true),
        Field::new("gauge_max", DataType::Float64, true),
        Field::new("sum_delta", DataType::Float64, true),
        Field::new("hist_count", DataType::UInt64, true),
        Field::new("hist_sum", DataType::Float64, true),
        Field::new("hist_bounds", DataType::Utf8, true),
        Field::new("hist_buckets", u64_list, true),
    ]))
}

/// The rows as one record batch, sorted series-major (service, name, labels): a query on one
/// metric finds its rows together.
pub fn build_batch(rows: &mut [Row]) -> io::Result<RecordBatch> {
    rows.sort_by(|a, b| {
        (
            &a.meta.service,
            &a.meta.name,
            &a.meta.labels,
            &a.meta.resource,
            &a.meta.scope,
            a.minute,
        )
            .cmp(&(
                &b.meta.service,
                &b.meta.name,
                &b.meta.labels,
                &b.meta.resource,
                &b.meta.scope,
                b.minute,
            ))
    });
    let n = rows.len();
    let mut minute = Vec::with_capacity(n);
    let mut name = StringBuilder::new();
    let mut unit = StringBuilder::new();
    let mut kind = StringBuilder::new();
    let mut labels = StringBuilder::new();
    let mut resource = StringBuilder::new();
    let mut scope = StringBuilder::new();
    let mut service = StringBuilder::new();
    let mut host = StringBuilder::new();
    let mut model = StringBuilder::new();
    let mut gpu = StringBuilder::new();
    let mut g_last = Float64Builder::new();
    let mut g_min = Float64Builder::new();
    let mut g_max = Float64Builder::new();
    let mut delta = Float64Builder::new();
    let mut h_count = UInt64Builder::new();
    let mut h_sum = Float64Builder::new();
    let mut h_bounds = StringBuilder::new();
    let mut h_buckets = ListBuilder::new(UInt64Builder::new());
    for r in rows.iter() {
        minute.push(r.minute * 60);
        name.append_value(&r.meta.name);
        unit.append_value(&r.meta.unit);
        kind.append_value(r.agg.kind());
        labels.append_value(&r.meta.labels);
        resource.append_value(&r.meta.resource);
        scope.append_value(&r.meta.scope);
        service.append_option(r.meta.service.as_deref());
        host.append_option(r.meta.host.as_deref());
        model.append_option(r.meta.model.as_deref());
        gpu.append_option(r.meta.gpu.as_deref());
        let (gauge, d, hist) = match &r.agg {
            Agg::Gauge { last, min, max, .. } => (Some((*last, *min, *max)), None, None),
            Agg::Sum { delta } => (None, Some(*delta), None),
            Agg::Histogram {
                count,
                sum,
                bounds,
                buckets,
            } => (None, None, Some((*count, *sum, Some((bounds, buckets))))),
            Agg::Summary { count, sum } => (None, None, Some((*count, *sum, None))),
        };
        match gauge {
            Some((l, lo, hi)) => {
                g_last.append_value(l);
                g_min.append_value(lo);
                g_max.append_value(hi);
            }
            None => {
                g_last.append_null();
                g_min.append_null();
                g_max.append_null();
            }
        }
        delta.append_option(d);
        match hist {
            Some((c, s, buckets)) => {
                h_count.append_value(c);
                h_sum.append_value(s);
                match buckets {
                    Some((bounds, counts)) => {
                        h_bounds
                            .append_value(serde_json::to_string(bounds).map_err(io::Error::other)?);
                        h_buckets.values().append_slice(counts);
                        h_buckets.append(true);
                    }
                    None => {
                        h_bounds.append_null();
                        h_buckets.append(false);
                    }
                }
            }
            None => {
                h_count.append_null();
                h_sum.append_null();
                h_bounds.append_null();
                h_buckets.append(false);
            }
        }
    }
    let columns: Vec<ArrayRef> = vec![
        Arc::new(Int64Array::from(minute)),
        Arc::new(name.finish()),
        Arc::new(unit.finish()),
        Arc::new(kind.finish()),
        Arc::new(labels.finish()),
        Arc::new(resource.finish()),
        Arc::new(scope.finish()),
        Arc::new(service.finish()),
        Arc::new(host.finish()),
        Arc::new(model.finish()),
        Arc::new(gpu.finish()),
        Arc::new(g_last.finish()),
        Arc::new(g_min.finish()),
        Arc::new(g_max.finish()),
        Arc::new(delta.finish()),
        Arc::new(h_count.finish()),
        Arc::new(h_sum.finish()),
        Arc::new(h_bounds.finish()),
        Arc::new(h_buckets.finish()),
    ];
    RecordBatch::try_new(schema(), columns).map_err(io::Error::other)
}

/// Where a minute's block goes, relative to `metrics/`: `YYYY/MM/DD/HH/m-<unix minute>.parquet`.
pub fn block_path(minute: Minute) -> PathBuf {
    let dt =
        chrono::DateTime::from_timestamp(minute * 60, 0).unwrap_or(chrono::DateTime::UNIX_EPOCH);
    PathBuf::from(dt.format("%Y/%m/%d/%H").to_string()).join(format!("m-{minute}.parquet"))
}

/// Write a closed minute's rows as one durable block under `metrics_dir`. Returns the block's
/// path and size. A block already there (a minute closed twice is a bug, not data) is kept and
/// the new one written beside it rather than over it.
pub fn write_block(
    metrics_dir: &Path,
    minute: Minute,
    rows: &mut [Row],
) -> io::Result<(PathBuf, u64)> {
    let batch = build_batch(rows)?;
    let rel = block_path(minute);
    let mut path = metrics_dir.join(&rel);
    let dir = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| metrics_dir.to_path_buf());
    create_dir_durable(metrics_dir, &dir)?;
    let mut n = 1;
    while path.exists() {
        path = dir.join(format!("m-{minute}-{n}.parquet"));
        n += 1;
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
            KeyValue::new(META_METRICS_MINUTE.to_string(), minute.to_string()),
        ]))
        .build();
    let written = (|| -> io::Result<()> {
        let file = File::create(&tmp)?;
        let mut w =
            ArrowWriter::try_new(file, batch.schema(), Some(props)).map_err(io::Error::other)?;
        w.write(&batch).map_err(io::Error::other)?;
        w.close().map_err(io::Error::other)?;
        // Through a handle opened for writing: Windows flushes a file (FlushFileBuffers) only
        // through one, and refuses a read-only handle with "Access is denied".
        fs::OpenOptions::new().write(true).open(&tmp)?.sync_all()?;
        fs::rename(&tmp, &path)
    })();
    if let Err(e) = written {
        // A failed write (a full disk, say) leaves nothing behind; a crash's is swept on open.
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fsync_dir(&dir)?;
    let size = fs::metadata(&path)?.len();
    Ok((path, size))
}

/// Every block under `metrics_dir`, sorted: each `*.parquet`, wherever it is in the tree. A block
/// is published by an atomic rename, so every one listed is whole; a `*.tmp` is a write in
/// progress and the checkpoint is not a block. No `metrics_dir` (a format-1 store, or one the
/// metrics store has never opened) is no blocks.
pub fn block_files(metrics_dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![metrics_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "parquet") {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Remove every `*.tmp` under `metrics_dir`: a block or checkpoint a crash left half-written.
/// Neither is data (the checkpoint it would have replaced is still there, and a block is only
/// written after its checkpoint), so nothing is lost by it. Returns how many were removed.
pub fn sweep_tmp(metrics_dir: &Path) -> io::Result<usize> {
    let mut removed = 0;
    let mut stack = vec![metrics_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                stack.push(entry.path());
            } else if entry.file_name().to_string_lossy().ends_with(".tmp") {
                fs::remove_file(entry.path())?;
                removed += 1;
            }
        }
    }
    Ok(removed)
}

/// What the checkpoint holds.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Checkpoint {
    /// The checkpoint's own layout version.
    pub version: u32,
    /// The newest minute closed: a point for it or anything older is late.
    pub last_closed_minute: Option<Minute>,
    /// Every cumulative stream's last point.
    pub streams: Vec<CheckpointStream>,
}

/// One cumulative stream's last point, and who it is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckpointStream {
    pub source: String,
    /// The instrumentation scope's name; empty when the sender gave none.
    #[serde(default)]
    pub scope: String,
    pub name: String,
    pub labels: String,
    pub state: Cumulative,
}

/// Read the checkpoint; `None` when there is none yet.
pub fn read_checkpoint(metrics_dir: &Path) -> io::Result<Option<Checkpoint>> {
    let path = metrics_dir.join(CHECKPOINT_FILE);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} is not a metrics checkpoint ({e}). evald will not guess each counter's \
                     last value: restore the file from a backup, or remove it and every counter \
                     starts again from its next point (the increases in between are not counted)",
                    path.display()
                ),
            )
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Write the checkpoint durably.
pub fn write_checkpoint(metrics_dir: &Path, checkpoint: &Checkpoint) -> io::Result<u64> {
    fs::create_dir_all(metrics_dir)?;
    let bytes = serde_json::to_vec(checkpoint).map_err(io::Error::other)?;
    let tmp = metrics_dir.join(format!("{CHECKPOINT_FILE}.tmp"));
    {
        let mut f = File::create(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, metrics_dir.join(CHECKPOINT_FILE))?;
    fsync_dir(metrics_dir)?;
    Ok(bytes.len() as u64)
}

/// Create `dir` (under `root`) and fsync each directory that gained an entry, so a block's
/// path survives a crash along with the block.
pub(super) fn create_dir_durable(root: &Path, dir: &Path) -> io::Result<()> {
    if dir.exists() {
        return Ok(());
    }
    let mut missing = Vec::new();
    let mut d = dir.to_path_buf();
    while !d.exists() && d.starts_with(root) {
        missing.push(d.clone());
        if !d.pop() {
            break;
        }
    }
    fs::create_dir_all(dir)?;
    for m in missing.iter().rev() {
        if let Some(parent) = m.parent() {
            fsync_dir(parent)?;
        }
    }
    Ok(())
}

// Windows cannot open a directory to fsync it, and NTFS journals metadata itself.
#[cfg(unix)]
pub(super) fn fsync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
pub(super) fn fsync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

    fn meta(name: &str, labels: &str) -> Arc<StreamMeta> {
        Arc::new(StreamMeta {
            name: name.into(),
            unit: String::new(),
            labels: labels.into(),
            resource: r#"{"service.name":"vllm"}"#.into(),
            scope: "otelcol/prometheusreceiver".into(),
            service: Some("vllm".into()),
            host: Some("gpu-node-1".into()),
            model: Some("Qwen2.5-7B-Instruct".into()),
            gpu: None,
        })
    }

    #[test]
    fn a_block_lands_in_its_hour_and_reads_back_row_for_row() {
        let dir = tempfile::tempdir().unwrap();
        let minute: Minute = 29_400_000; // 2025-11-24 16:00 UTC
        let mut rows = vec![
            Row {
                minute,
                meta: meta("vllm:kv_cache_usage_perc", "{}"),
                agg: Agg::Gauge {
                    last: 0.5,
                    last_ns: 0,
                    min: 0.2,
                    max: 0.7,
                },
            },
            Row {
                minute,
                meta: meta("vllm:prompt_tokens_total", "{}"),
                agg: Agg::Sum { delta: 840.0 },
            },
            Row {
                minute,
                meta: meta("vllm:e2e_request_latency_seconds", "{}"),
                agg: Agg::Histogram {
                    count: 3,
                    sum: 2.5,
                    bounds: vec![0.3, 1.0],
                    buckets: vec![1, 1, 1],
                },
            },
            Row {
                minute,
                meta: meta("tgi_request_skipped_tokens", "{}"),
                agg: Agg::Summary { count: 4, sum: 9.0 },
            },
        ];
        let (path, size) = write_block(dir.path(), minute, &mut rows).unwrap();
        assert!(size > 0);
        assert_eq!(path, dir.path().join("2025/11/24/16/m-29400000.parquet"));
        assert!(!path.with_extension("parquet.tmp").exists());

        let reader = ParquetRecordBatchReaderBuilder::try_new(File::open(&path).unwrap()).unwrap();
        let kv = reader
            .metadata()
            .file_metadata()
            .key_value_metadata()
            .cloned()
            .unwrap_or_default();
        assert!(kv
            .iter()
            .any(|k| k.key == META_METRICS_MINUTE && k.value.as_deref() == Some("29400000")));
        let batches: Vec<RecordBatch> = reader.build().unwrap().map(|b| b.unwrap()).collect();
        let batch = &batches[0];
        assert_eq!(batch.num_rows(), 4);
        assert_eq!(batch.schema(), schema());
        let kind = batch
            .column(3)
            .as_any()
            .downcast_ref::<arrow_array::StringArray>()
            .unwrap();
        let kinds: Vec<&str> = (0..4).map(|i| kind.value(i)).collect();
        // Series-major: by name within the one service (`tgi_…` sorts before `vllm:…`).
        assert_eq!(kinds, ["summary", "histogram", "gauge", "sum"]);
    }

    #[test]
    fn a_second_block_for_the_same_minute_is_written_beside_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let mut rows = vec![Row {
            minute: 5,
            meta: meta("vllm:x", "{}"),
            agg: Agg::Sum { delta: 1.0 },
        }];
        let (a, _) = write_block(dir.path(), 5, &mut rows.clone()).unwrap();
        let (b, _) = write_block(dir.path(), 5, &mut rows).unwrap();
        assert_ne!(a, b);
        assert!(a.exists() && b.exists());
    }

    #[test]
    fn the_checkpoint_round_trips_and_a_corrupt_one_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_checkpoint(dir.path()).unwrap(), None);
        let cp = Checkpoint {
            version: 1,
            last_closed_minute: Some(42),
            streams: vec![CheckpointStream {
                source: "{}".into(),
                scope: String::new(),
                name: "vllm:prompt_tokens_total".into(),
                labels: "{}".into(),
                state: Cumulative {
                    start_ns: 1,
                    last_ns: 2,
                    value: 3.0,
                    count: 0,
                    bounds: vec![],
                    buckets: vec![],
                },
            }],
        };
        write_checkpoint(dir.path(), &cp).unwrap();
        assert_eq!(read_checkpoint(dir.path()).unwrap(), Some(cp));
        fs::write(dir.path().join(CHECKPOINT_FILE), b"{not json").unwrap();
        let err = read_checkpoint(dir.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        // It says what to do about it, since it stops the store from opening.
        assert!(err.to_string().contains("remove it"), "{err}");
    }
}
