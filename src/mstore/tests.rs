//! The metrics store, driven the way a Collector drives it: OTLP requests in, blocks out, with
//! the clock passed explicitly so every close is deterministic.

use super::*;
use arrow_array::{Array, Float64Array, Int64Array, StringArray, UInt64Array};
use opentelemetry_proto::tonic::metrics::v1::{
    number_data_point::Value, ExponentialHistogram, ExponentialHistogramDataPoint, Gauge,
    Histogram, HistogramDataPoint, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, Sum,
    Summary, SummaryDataPoint,
};
use opentelemetry_proto::tonic::resource::v1::Resource as PbResource;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

const M: u64 = fold::NANOS_PER_MINUTE;
const S: u64 = 1_000_000_000;
/// 2025-11-24 16:00 UTC, in unix minutes.
const BASE: u64 = 29_400_000;

fn t(minute: u64, sec: u64) -> u64 {
    (BASE + minute) * M + sec * S
}

fn kv(k: &str, v: &str) -> KeyValue {
    KeyValue {
        key: k.into(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(v.into())),
        }),
        ..Default::default()
    }
}

fn request(resource: &[(&str, &str)], metrics: Vec<Metric>) -> ExportMetricsServiceRequest {
    ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            resource: Some(PbResource {
                attributes: resource.iter().map(|(k, v)| kv(k, v)).collect(),
                ..Default::default()
            }),
            scope_metrics: vec![ScopeMetrics {
                metrics,
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}

fn vllm(metrics: Vec<Metric>) -> ExportMetricsServiceRequest {
    request(
        &[
            ("service.name", "vllm"),
            ("service.instance.id", "vllm:8000"),
        ],
        metrics,
    )
}

fn point(time_ns: u64, start_ns: u64, value: f64, labels: &[(&str, &str)]) -> NumberDataPoint {
    NumberDataPoint {
        attributes: labels.iter().map(|(k, v)| kv(k, v)).collect(),
        start_time_unix_nano: start_ns,
        time_unix_nano: time_ns,
        value: Some(Value::AsDouble(value)),
        ..Default::default()
    }
}

fn gauge(name: &str, points: Vec<NumberDataPoint>) -> Metric {
    Metric {
        name: name.into(),
        data: Some(metric::Data::Gauge(Gauge {
            data_points: points,
        })),
        ..Default::default()
    }
}

fn counter(name: &str, points: Vec<NumberDataPoint>) -> Metric {
    Metric {
        name: name.into(),
        data: Some(metric::Data::Sum(Sum {
            data_points: points,
            aggregation_temporality: TEMPORALITY_CUMULATIVE,
            is_monotonic: true,
        })),
        ..Default::default()
    }
}

fn delta_sum(name: &str, points: Vec<NumberDataPoint>) -> Metric {
    Metric {
        name: name.into(),
        data: Some(metric::Data::Sum(Sum {
            data_points: points,
            aggregation_temporality: TEMPORALITY_DELTA,
            is_monotonic: true,
        })),
        ..Default::default()
    }
}

fn histogram(
    name: &str,
    time_ns: u64,
    count: u64,
    sum: f64,
    bounds: &[f64],
    buckets: &[u64],
) -> Metric {
    Metric {
        name: name.into(),
        data: Some(metric::Data::Histogram(Histogram {
            data_points: vec![HistogramDataPoint {
                time_unix_nano: time_ns,
                count,
                sum: Some(sum),
                explicit_bounds: bounds.to_vec(),
                bucket_counts: buckets.to_vec(),
                ..Default::default()
            }],
            aggregation_temporality: TEMPORALITY_CUMULATIVE,
        })),
        ..Default::default()
    }
}

fn store(dir: &Path) -> MetricsStore {
    MetricsStore::open(dir, MetricsConfig::default()).unwrap()
}

/// Every row in every block: (minute_unix, name, kind, labels, gauge_last, sum_delta, hist_count, buckets).
#[derive(Debug, Clone, PartialEq)]
struct R {
    minute: i64,
    name: String,
    kind: String,
    labels: String,
    last: Option<f64>,
    delta: Option<f64>,
    count: Option<u64>,
    model: Option<String>,
}

fn rows(data_dir: &Path) -> Vec<R> {
    let mut files = Vec::new();
    let mut stack = vec![data_dir.join(METRICS_SUBDIR)];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "parquet") {
                files.push(p);
            }
        }
    }
    files.sort();
    rows_of(&files)
}

/// The rows a query reads: every block no merge on disk has replaced.
fn live_rows(data_dir: &Path) -> Vec<R> {
    rows_of(&merge::live_blocks(&data_dir.join(METRICS_SUBDIR)).unwrap())
}

fn rows_of(files: &[PathBuf]) -> Vec<R> {
    let mut out = Vec::new();
    for f in files {
        let reader = ParquetRecordBatchReaderBuilder::try_new(std::fs::File::open(f).unwrap())
            .unwrap()
            .build()
            .unwrap();
        for b in reader {
            let b = b.unwrap();
            let col = |n: &str| b.column(b.schema().index_of(n).unwrap()).clone();
            let minute = col("minute_unix");
            let minute = minute.as_any().downcast_ref::<Int64Array>().unwrap();
            let s = |n: &str| {
                col(n)
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap()
                    .clone()
            };
            let f64c = |n: &str| {
                col(n)
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .unwrap()
                    .clone()
            };
            let (name, kind, labels, model) = (s("name"), s("kind"), s("labels"), s("model"));
            let (last, delta) = (f64c("gauge_last"), f64c("sum_delta"));
            let count = col("hist_count");
            let count = count.as_any().downcast_ref::<UInt64Array>().unwrap();
            for i in 0..b.num_rows() {
                out.push(R {
                    minute: minute.value(i),
                    name: name.value(i).into(),
                    kind: kind.value(i).into(),
                    labels: labels.value(i).into(),
                    last: (!last.is_null(i)).then(|| last.value(i)),
                    delta: (!delta.is_null(i)).then(|| delta.value(i)),
                    count: (!count.is_null(i)).then(|| count.value(i)),
                    model: (!model.is_null(i)).then(|| model.value(i).to_string()),
                });
            }
        }
    }
    out
}

fn minute_unix(minute: u64) -> i64 {
    ((BASE + minute) * 60) as i64
}

#[test]
fn a_metric_off_the_allowlist_is_dropped_and_counted_but_not_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let ms = store(dir.path());
    let r = ms.ingest(
        &vllm(vec![gauge(
            "process_resident_memory_bytes",
            vec![point(t(0, 5), 0, 1e9, &[])],
        )]),
        t(0, 10),
    );
    assert_eq!(r.count(Outcome::NotAllowed), 1);
    assert_eq!(r.rejected(), 0, "a policy drop is not an exporter's error");
    assert_eq!(ms.open_minutes(), 0);
}

#[test]
fn a_gauge_closes_into_one_row_once_its_minute_is_past_the_delay() {
    let dir = tempfile::tempdir().unwrap();
    let ms = store(dir.path());
    let labels = [("model_name", "Qwen2.5-7B-Instruct"), ("engine", "0")];
    let pts = vec![
        point(t(0, 0), 0, 0.2, &labels),
        point(t(0, 30), 0, 0.9, &labels),
        point(t(0, 45), 0, 0.5, &labels),
    ];
    let r = ms.ingest(
        &vllm(vec![gauge("vllm:kv_cache_usage_perc", pts)]),
        t(0, 50),
    );
    assert_eq!(r.count(Outcome::Accepted), 3);

    // Not yet: the minute ends at 1:00 and closes at 1:15.
    assert_eq!(ms.close_due(t(1, 14)).unwrap().minutes_closed, 0);
    let report = ms.close_due(t(1, 15)).unwrap();
    assert_eq!(
        (
            report.minutes_closed,
            report.blocks_written,
            report.rows_written
        ),
        (1, 1, 1)
    );
    let rows = rows(dir.path());
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.minute, minute_unix(0));
    assert_eq!(row.kind, "gauge");
    assert_eq!(row.last, Some(0.5), "the newest sample by time");
    assert_eq!(row.model.as_deref(), Some("Qwen2.5-7B-Instruct"));
    assert_eq!(
        row.labels,
        r#"{"engine":"0","model_name":"Qwen2.5-7B-Instruct"}"#
    );
}

#[test]
fn a_counter_becomes_per_minute_increases_across_minutes() {
    let dir = tempfile::tempdir().unwrap();
    let ms = store(dir.path());
    // No start time (as TGI, llama.cpp and dcgm-exporter send): the first point is a baseline.
    let c = |time, v| {
        vllm(vec![counter(
            "vllm:prompt_tokens_total",
            vec![point(time, 0, v, &[])],
        )])
    };
    for (time, v) in [
        (t(0, 0), 1000.0),
        (t(0, 15), 1300.0),
        (t(0, 30), 1500.0),
        (t(1, 0), 1600.0),
        (t(1, 30), 2100.0),
    ] {
        assert_eq!(ms.ingest(&c(time, v), time).count(Outcome::Accepted), 1);
    }
    ms.close_due(t(2, 30)).unwrap();
    let deltas: Vec<(i64, Option<f64>)> = rows(dir.path())
        .iter()
        .map(|r| (r.minute, r.delta))
        .collect();
    assert_eq!(
        deltas,
        [(minute_unix(0), Some(500.0)), (minute_unix(1), Some(600.0))]
    );
}

#[test]
fn a_point_for_a_closed_minute_is_late_and_the_next_point_carries_its_increase() {
    let dir = tempfile::tempdir().unwrap();
    let ms = store(dir.path());
    let c = |time, v| {
        vllm(vec![counter(
            "vllm:generation_tokens_total",
            vec![point(time, 0, v, &[])],
        )])
    };
    ms.ingest(&c(t(0, 0), 100.0), t(0, 1));
    ms.ingest(&c(t(0, 30), 150.0), t(0, 31));
    ms.close_due(t(1, 20)).unwrap();
    // A point stamped in minute 0, arriving after minute 0 closed.
    assert_eq!(
        ms.ingest(&c(t(0, 50), 170.0), t(1, 21))
            .count(Outcome::Late),
        1
    );
    // The next point's increase is measured from 150, so the late 20 is not lost from the total.
    ms.ingest(&c(t(1, 40), 200.0), t(1, 41));
    ms.close_due(t(2, 20)).unwrap();
    let deltas: Vec<Option<f64>> = rows(dir.path()).iter().map(|r| r.delta).collect();
    assert_eq!(deltas, [Some(50.0), Some(50.0)]);
}

#[test]
fn a_resent_batch_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let ms = store(dir.path());
    let req = vllm(vec![counter(
        "vllm:prompt_tokens_total",
        vec![point(t(0, 0), 0, 10.0, &[]), point(t(0, 20), 0, 25.0, &[])],
    )]);
    ms.ingest(&req, t(0, 21));
    let again = ms.ingest(&req, t(0, 22));
    assert_eq!(
        again.count(Outcome::Accepted),
        2,
        "a resend is not the exporter's error"
    );
    ms.close_due(t(1, 30)).unwrap();
    assert_eq!(rows(dir.path())[0].delta, Some(15.0));
}

#[test]
fn a_cumulative_histogram_becomes_bucket_increases() {
    let dir = tempfile::tempdir().unwrap();
    let ms = store(dir.path());
    let b = [0.3, 1.0];
    ms.ingest(
        &vllm(vec![histogram(
            "vllm:e2e_request_latency_seconds",
            t(0, 0),
            10,
            4.0,
            &b,
            &[5, 3, 2],
        )]),
        t(0, 1),
    );
    ms.ingest(
        &vllm(vec![histogram(
            "vllm:e2e_request_latency_seconds",
            t(0, 30),
            16,
            7.0,
            &b,
            &[8, 5, 3],
        )]),
        t(0, 31),
    );
    ms.close_due(t(1, 30)).unwrap();
    let r = &rows(dir.path())[0];
    assert_eq!((r.kind.as_str(), r.count), ("histogram", Some(6)));
}

#[test]
fn a_delta_sum_adds_as_it_comes() {
    let dir = tempfile::tempdir().unwrap();
    let ms = store(dir.path());
    let req = request(
        &[("service.name", "rag-api")],
        vec![delta_sum(
            "gen_ai.client.inference.usage.input_tokens",
            vec![point(t(0, 5), 0, 30.0, &[]), point(t(0, 35), 0, 12.0, &[])],
        )],
    );
    ms.ingest(&req, t(0, 40));
    ms.close_due(t(1, 30)).unwrap();
    assert_eq!(rows(dir.path())[0].delta, Some(42.0));
}

#[test]
fn a_source_opens_at_most_its_streams_a_day_and_the_store_its_sources() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = MetricsConfig {
        max_streams_per_source: 2,
        max_sources: 1,
        ..MetricsConfig::default()
    };
    let ms = MetricsStore::open(dir.path(), cfg).unwrap();
    let pts: Vec<NumberDataPoint> = (0..3)
        .map(|g| point(t(0, 5), 0, 1.0, &[("gpu", &g.to_string())]))
        .collect();
    let r = ms.ingest(
        &vllm(vec![gauge("DCGM_FI_DEV_GPU_UTIL_RATIO", pts.clone())]),
        t(0, 6),
    );
    assert_eq!(
        (r.count(Outcome::Accepted), r.count(Outcome::StreamCap)),
        (2, 1)
    );
    // The streams already open keep being accepted.
    let r = ms.ingest(
        &vllm(vec![gauge("DCGM_FI_DEV_GPU_UTIL_RATIO", pts[..2].to_vec())]),
        t(0, 7),
    );
    assert_eq!(r.count(Outcome::Accepted), 2);
    let other = request(
        &[("service.name", "dcgm-exporter")],
        vec![gauge(
            "DCGM_FI_DEV_GPU_UTIL_RATIO",
            vec![point(t(0, 5), 0, 1.0, &[])],
        )],
    );
    assert_eq!(ms.ingest(&other, t(0, 8)).count(Outcome::SourceCap), 1);
    // A new UTC day starts the count again.
    let tomorrow = t(24 * 60, 0);
    let pts: Vec<NumberDataPoint> = (3..5)
        .map(|g| point(tomorrow, 0, 1.0, &[("gpu", &g.to_string())]))
        .collect();
    assert_eq!(
        ms.ingest(
            &vllm(vec![gauge("DCGM_FI_DEV_GPU_UTIL_RATIO", pts)]),
            tomorrow + S
        )
        .count(Outcome::Accepted),
        2
    );
}

#[test]
fn malformed_future_unsupported_and_valueless_points_are_each_counted() {
    let dir = tempfile::tempdir().unwrap();
    let ms = store(dir.path());
    let now = t(10, 0);
    let mut stale = point(t(10, 0) - S, 0, 1.0, &[]);
    stale.flags = FLAG_NO_RECORDED_VALUE;
    let mut empty = point(t(10, 0) - S, 0, 1.0, &[]);
    empty.value = None;
    let expo = Metric {
        name: "vllm:x".into(),
        data: Some(metric::Data::ExponentialHistogram(ExponentialHistogram {
            data_points: vec![ExponentialHistogramDataPoint {
                time_unix_nano: now,
                ..Default::default()
            }],
            aggregation_temporality: TEMPORALITY_DELTA,
        })),
        ..Default::default()
    };
    let bad_buckets = histogram("vllm:y", now, 1, 1.0, &[1.0], &[1]);
    let summary = Metric {
        name: "tgi_request_skipped_tokens".into(),
        data: Some(metric::Data::Summary(Summary {
            data_points: vec![SummaryDataPoint {
                time_unix_nano: now - S,
                count: 3,
                sum: 1.5,
                ..Default::default()
            }],
        })),
        ..Default::default()
    };
    let r = ms.ingest(
        &vllm(vec![
            gauge(
                "vllm:a",
                vec![
                    point(0, 0, 1.0, &[]),
                    point(now + 3 * M, 0, 1.0, &[]),
                    point(now - 11 * M, 0, 1.0, &[]),
                ],
            ),
            gauge("vllm:b", vec![stale, empty]),
            expo,
            bad_buckets,
            summary,
        ]),
        now,
    );
    assert_eq!(
        r.count(Outcome::Malformed),
        2,
        "no timestamp; buckets that do not fit the bounds"
    );
    assert_eq!(r.count(Outcome::Future), 1);
    assert_eq!(r.count(Outcome::Late), 1, "older than the store keeps open");
    assert_eq!(r.count(Outcome::NoValue), 2);
    assert_eq!(r.count(Outcome::Unsupported), 1);
    assert_eq!(r.count(Outcome::Accepted), 1, "the summary's baseline");
    assert_eq!(r.rejected(), 5);
    assert!(
        r.rejection_message().contains("2 malformed"),
        "{}",
        r.rejection_message()
    );
}

#[test]
fn a_restart_resumes_each_counter_from_the_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let c = |time, v| {
        vllm(vec![counter(
            "vllm:prompt_tokens_total",
            vec![point(time, 0, v, &[])],
        )])
    };
    {
        let ms = store(dir.path());
        ms.ingest(&c(t(0, 0), 100.0), t(0, 1));
        ms.ingest(&c(t(0, 30), 160.0), t(0, 31));
        ms.close_due(t(1, 20)).unwrap();
    }
    let ms = store(dir.path());
    // Minute 0 closed before the restart: still late after it.
    assert_eq!(
        ms.ingest(&c(t(0, 59), 170.0), t(1, 21))
            .count(Outcome::Late),
        1
    );
    // The first point after the restart is an increase over the checkpointed 160, not a baseline.
    ms.ingest(&c(t(1, 30), 190.0), t(1, 31));
    ms.close_due(t(2, 20)).unwrap();
    let deltas: Vec<Option<f64>> = rows(dir.path()).iter().map(|r| r.delta).collect();
    assert_eq!(deltas, [Some(60.0), Some(30.0)]);
}

#[test]
fn a_crash_between_the_checkpoint_and_the_block_loses_the_minute_and_never_counts_twice() {
    let dir = tempfile::tempdir().unwrap();
    let c = |time, v| {
        vllm(vec![counter(
            "vllm:prompt_tokens_total",
            vec![point(time, 0, v, &[])],
        )])
    };
    {
        let ms = store(dir.path());
        ms.ingest(&c(t(0, 0), 100.0), t(0, 1));
        ms.ingest(&c(t(0, 30), 160.0), t(0, 31));
        let report = ms.close_due(t(1, 20)).unwrap();
        // The crash: the checkpoint is durable, the block never made it.
        for b in &report.blocks {
            std::fs::remove_file(b).unwrap();
        }
    }
    let ms = store(dir.path());
    ms.ingest(&c(t(1, 30), 190.0), t(1, 31));
    ms.close_due(t(2, 20)).unwrap();
    // Minute 0's 60 is gone (inside the loss bound); minute 1 is 30, not 90.
    let deltas: Vec<(i64, Option<f64>)> = rows(dir.path())
        .iter()
        .map(|r| (r.minute, r.delta))
        .collect();
    assert_eq!(deltas, [(minute_unix(1), Some(30.0))]);
}

#[test]
fn a_crash_s_half_written_block_and_checkpoint_are_swept_on_open() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ms = store(dir.path());
        ms.ingest(
            &vllm(vec![gauge(
                "vllm:num_requests_running",
                vec![point(t(0, 5), 0, 3.0, &[])],
            )]),
            t(0, 6),
        );
        ms.close_due(t(1, 20)).unwrap();
    }
    let metrics = dir.path().join(METRICS_SUBDIR);
    let hour = metrics
        .join(block::block_path(BASE as i64 + 1))
        .parent()
        .unwrap()
        .to_path_buf();
    std::fs::create_dir_all(&hour).unwrap();
    let torn_block = hour.join(format!("m-{}.parquet.tmp", BASE + 1));
    let torn_checkpoint = metrics.join(format!("{}.tmp", block::CHECKPOINT_FILE));
    std::fs::write(&torn_block, b"PAR1 half a block").unwrap();
    std::fs::write(&torn_checkpoint, b"{\"version\":1,").unwrap();

    let ms = store(dir.path());
    assert!(!torn_block.exists() && !torn_checkpoint.exists(), "swept");
    // What was durable is untouched: the closed minute's block and its checkpoint.
    assert_eq!(rows(dir.path()).len(), 1);
    assert_eq!(ms.state.lock().unwrap().last_closed, Some(BASE as i64));
}

#[test]
fn a_clean_stop_closes_the_open_minute_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let ms = store(dir.path());
    ms.ingest(
        &vllm(vec![gauge(
            "vllm:num_requests_running",
            vec![point(t(0, 10), 0, 4.0, &[])],
        )]),
        t(0, 11),
    );
    assert_eq!(ms.close_due(t(0, 12)).unwrap().minutes_closed, 0);
    assert_eq!(ms.close_all().unwrap().blocks_written, 1);
    assert_eq!(rows(dir.path()).len(), 1);
    // After a restart the minute is closed: a point for it is late, not a second row.
    let ms = store(dir.path());
    let r = ms.ingest(
        &vllm(vec![gauge(
            "vllm:num_requests_running",
            vec![point(t(0, 20), 0, 5.0, &[])],
        )]),
        t(0, 21),
    );
    assert_eq!(r.count(Outcome::Late), 1);
}

#[test]
fn a_minute_of_only_baselines_still_checkpoints_them() {
    let dir = tempfile::tempdir().unwrap();
    let c = |time, v| {
        vllm(vec![counter(
            "vllm:prompt_tokens_total",
            vec![point(time, 0, v, &[])],
        )])
    };
    {
        let ms = store(dir.path());
        ms.ingest(&c(t(0, 0), 100.0), t(0, 1));
        let report = ms.close_due(t(1, 20)).unwrap();
        assert_eq!((report.minutes_closed, report.blocks_written), (1, 0));
    }
    let ms = store(dir.path());
    ms.ingest(&c(t(1, 30), 140.0), t(1, 31));
    ms.close_due(t(2, 20)).unwrap();
    assert_eq!(
        rows(dir.path())[0].delta,
        Some(40.0),
        "measured from the checkpointed baseline"
    );
}

#[test]
fn the_store_publishes_every_outcome_on_metrics() {
    let dir = tempfile::tempdir().unwrap();
    let ms = store(dir.path());
    ms.ingest(
        &vllm(vec![gauge("up", vec![point(t(0, 5), 0, 1.0, &[])])]),
        t(0, 6),
    );
    let mut out = String::new();
    ms.render(&mut out);
    for o in Outcome::ALL {
        assert!(
            out.contains(&format!(
                "evald_metric_points_total{{outcome=\"{}\"}}",
                o.label()
            )),
            "{o:?}\n{out}"
        );
    }
    assert!(
        out.contains("evald_metric_points_total{outcome=\"not_allowed\"} 1"),
        "{out}"
    );
    assert!(out.contains("evald_metric_blocks_written_total 0"), "{out}");
}

#[test]
fn a_counter_s_increase_in_minutes_open_at_a_crash_is_carried_by_its_next_point() {
    let dir = tempfile::tempdir().unwrap();
    let c = |time, v| {
        vllm(vec![counter(
            "vllm:prompt_tokens_total",
            vec![point(time, 0, v, &[])],
        )])
    };
    {
        let ms = store(dir.path());
        ms.ingest(&c(t(0, 0), 100.0), t(0, 1));
        ms.ingest(&c(t(0, 30), 110.0), t(0, 31));
        // Minute 1's first point arrives before minute 0 closes.
        ms.ingest(&c(t(1, 5), 130.0), t(1, 6));
        ms.close_due(t(1, 20)).unwrap();
        // The crash: minute 1 is still open, and lost.
    }
    let ms = store(dir.path());
    ms.ingest(&c(t(2, 0), 135.0), t(2, 1));
    ms.close_due(t(3, 20)).unwrap();
    // The checkpoint stood at minute 0's end (110), not at minute 1's 130: the next point
    // carries minute 1's 20 along with its own 5. Nothing is counted twice, nothing is lost.
    let deltas: Vec<(i64, Option<f64>)> = rows(dir.path())
        .iter()
        .map(|r| (r.minute, r.delta))
        .collect();
    assert_eq!(
        deltas,
        [(minute_unix(0), Some(10.0)), (minute_unix(2), Some(25.0))]
    );
}

#[test]
fn a_delta_point_sent_twice_is_counted_once() {
    let dir = tempfile::tempdir().unwrap();
    let ms = store(dir.path());
    let first = vllm(vec![delta_sum(
        "vllm:generation_tokens",
        vec![point(t(0, 15), t(0, 0), 7.0, &[])],
    )]);
    let hist = |start, time, count| Metric {
        name: "vllm:e2e_request_latency_seconds".into(),
        data: Some(metric::Data::Histogram(Histogram {
            data_points: vec![HistogramDataPoint {
                start_time_unix_nano: start,
                time_unix_nano: time,
                count,
                sum: Some(count as f64),
                explicit_bounds: vec![1.0],
                bucket_counts: vec![count, 0],
                ..Default::default()
            }],
            aggregation_temporality: TEMPORALITY_DELTA,
        })),
        ..Default::default()
    };
    ms.ingest(&first, t(0, 16));
    ms.ingest(&vllm(vec![hist(t(0, 0), t(0, 15), 3)]), t(0, 16));
    // The exporter's retry: the same points again.
    let again = ms.ingest(&first, t(0, 20));
    assert_eq!(
        again.count(Outcome::Accepted),
        1,
        "acknowledged, not refused"
    );
    ms.ingest(&vllm(vec![hist(t(0, 0), t(0, 15), 3)]), t(0, 20));
    // The next interval is a new point.
    ms.ingest(
        &vllm(vec![delta_sum(
            "vllm:generation_tokens",
            vec![point(t(0, 30), t(0, 15), 5.0, &[])],
        )]),
        t(0, 31),
    );
    ms.ingest(&vllm(vec![hist(t(0, 15), t(0, 30), 2)]), t(0, 31));
    ms.close_due(t(1, 20)).unwrap();
    let r = rows(dir.path());
    let sum = r.iter().find(|r| r.kind == "sum").unwrap();
    assert_eq!(sum.delta, Some(12.0), "7 + 5, not 7 + 7 + 5");
    let h = r.iter().find(|r| r.kind == "histogram").unwrap();
    assert_eq!(h.count, Some(5), "3 + 2, not 3 + 3 + 2");
}

#[test]
fn two_instrumentation_scopes_reporting_one_metric_are_two_streams() {
    use opentelemetry_proto::tonic::common::v1::InstrumentationScope;
    let dir = tempfile::tempdir().unwrap();
    let ms = store(dir.path());
    let scoped = |scope: &str, v: f64| ScopeMetrics {
        scope: Some(InstrumentationScope {
            name: scope.into(),
            ..Default::default()
        }),
        metrics: vec![gauge(
            "gen_ai.server.request.duration",
            vec![point(t(0, 5), 0, v, &[])],
        )],
        ..Default::default()
    };
    let mut req = request(&[("service.name", "app")], vec![]);
    req.resource_metrics[0].scope_metrics = vec![
        scoped("instrumentation-a", 1.0),
        scoped("instrumentation-b", 2.0),
    ];
    assert_eq!(ms.ingest(&req, t(0, 6)).count(Outcome::Accepted), 2);
    ms.close_due(t(1, 20)).unwrap();
    let mut last: Vec<f64> = rows(dir.path()).iter().filter_map(|r| r.last).collect();
    last.sort_by(f64::total_cmp);
    assert_eq!(last, [1.0, 2.0], "neither overwrote the other");
}

#[test]
fn a_non_finite_sum_or_bound_never_reaches_the_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let now = t(0, 10);
    let with = |sum: f64, bounds: Vec<f64>| {
        let buckets = vec![1; bounds.len() + 1];
        Metric {
            name: "vllm:e2e_request_latency_seconds".into(),
            data: Some(metric::Data::Histogram(Histogram {
                data_points: vec![HistogramDataPoint {
                    time_unix_nano: now - S,
                    count: buckets.len() as u64,
                    sum: Some(sum),
                    explicit_bounds: bounds,
                    bucket_counts: buckets,
                    ..Default::default()
                }],
                aggregation_temporality: TEMPORALITY_CUMULATIVE,
            })),
            ..Default::default()
        }
    };
    let summary = |sum: f64| Metric {
        name: "tgi_request_skipped_tokens".into(),
        data: Some(metric::Data::Summary(Summary {
            data_points: vec![SummaryDataPoint {
                time_unix_nano: now - S,
                count: 3,
                sum,
                ..Default::default()
            }],
        })),
        ..Default::default()
    };
    {
        let ms = store(dir.path());
        let r = ms.ingest(
            &vllm(vec![
                with(f64::NAN, vec![1.0]),
                with(1.0, vec![f64::INFINITY]),
                summary(f64::INFINITY),
                // A good one, so the close writes a checkpoint with a stream in it.
                counter(
                    "vllm:prompt_tokens_total",
                    vec![point(now - S, 0, 5.0, &[])],
                ),
            ]),
            now,
        );
        assert_eq!(r.count(Outcome::NoValue), 2, "a NaN or infinite sum");
        assert_eq!(r.count(Outcome::Malformed), 1, "an infinite bound");
        assert_eq!(r.count(Outcome::Accepted), 1);
        ms.close_due(t(1, 20)).unwrap();
    }
    // The checkpoint parses, so the store opens again.
    let ms = store(dir.path());
    assert_eq!(ms.state.lock().unwrap().durable.len(), 1);
}

#[test]
fn a_histogram_with_no_buckets_folds_and_one_with_no_sum_is_unsupported() {
    let dir = tempfile::tempdir().unwrap();
    let ms = store(dir.path());
    ms.ingest(
        &vllm(vec![histogram("vllm:x", t(0, 5), 3, 8.0, &[], &[])]),
        t(0, 6),
    );
    let r = ms.ingest(
        &vllm(vec![histogram("vllm:x", t(0, 20), 5, 10.0, &[], &[])]),
        t(0, 21),
    );
    assert_eq!(
        r.count(Outcome::Accepted),
        1,
        "both arrays empty is valid OTLP"
    );
    let mut no_sum = histogram("vllm:y", t(0, 20), 5, 0.0, &[1.0], &[2, 3]);
    if let Some(metric::Data::Histogram(h)) = no_sum.data.as_mut() {
        h.data_points[0].sum = None;
    }
    let r = ms.ingest(&vllm(vec![no_sum]), t(0, 21));
    assert_eq!(
        r.count(Outcome::Unsupported),
        1,
        "its sum's increase cannot be told"
    );
    ms.close_due(t(1, 20)).unwrap();
    let r = rows(dir.path());
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].count, Some(2));
}

#[test]
fn a_staleness_marker_of_a_kind_evald_does_not_fold_is_still_only_a_marker() {
    let dir = tempfile::tempdir().unwrap();
    let ms = store(dir.path());
    let now = t(0, 10);
    let expo = |flags| Metric {
        name: "vllm:x".into(),
        data: Some(metric::Data::ExponentialHistogram(ExponentialHistogram {
            data_points: vec![ExponentialHistogramDataPoint {
                time_unix_nano: now,
                flags,
                ..Default::default()
            }],
            aggregation_temporality: TEMPORALITY_DELTA,
        })),
        ..Default::default()
    };
    let mut flagged = point(now, 0, 1.0, &[]);
    flagged.flags = FLAG_NO_RECORDED_VALUE;
    let no_temporality = Metric {
        name: "vllm:y".into(),
        data: Some(metric::Data::Sum(Sum {
            data_points: vec![flagged],
            aggregation_temporality: 0,
            is_monotonic: true,
        })),
        ..Default::default()
    };
    let r = ms.ingest(
        &vllm(vec![expo(FLAG_NO_RECORDED_VALUE), no_temporality, expo(0)]),
        now,
    );
    assert_eq!(r.count(Outcome::NoValue), 2);
    assert_eq!(r.count(Outcome::Unsupported), 1, "the unflagged one");
    assert_eq!(r.rejected(), 1);
}

#[test]
fn a_clean_stop_writes_every_minute_it_can_and_reports_the_one_it_could_not() {
    let dir = tempfile::tempdir().unwrap();
    let ms = store(dir.path());
    let g = |time| {
        vllm(vec![gauge(
            "vllm:num_requests_running",
            vec![point(time, 0, 1.0, &[])],
        )])
    };
    // Minute 59 is in the 16:00 hour, minute 60 in the 17:00 one.
    ms.ingest(&g(t(59, 50)), t(60, 5));
    ms.ingest(&g(t(60, 1)), t(60, 5));
    // The 16:00 hour's directory cannot be made: a file is in its place.
    let hour = dir
        .path()
        .join(METRICS_SUBDIR)
        .join(block::block_path((BASE + 59) as i64))
        .parent()
        .unwrap()
        .to_path_buf();
    std::fs::create_dir_all(hour.parent().unwrap()).unwrap();
    std::fs::write(&hour, b"in the way").unwrap();

    assert!(ms.close_all().is_err(), "the lost minute is reported");
    let minutes: Vec<i64> = rows(dir.path()).iter().map(|r| r.minute).collect();
    assert_eq!(
        minutes,
        [minute_unix(60)],
        "the minute after it was still written"
    );
    assert_eq!(ms.open_minutes(), 0);
    let mut out = String::new();
    ms.render(&mut out);
    assert!(out.contains("evald_metric_write_failures_total 1"), "{out}");
}

#[tokio::test]
async fn closed_minutes_are_the_metrics_table_and_join_spans_by_minute_and_model() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::Store::open(
        dir.path(),
        crate::StoreConfig {
            compact_interval: None,
            ..crate::StoreConfig::default()
        },
    )
    .unwrap();
    let count = "SELECT count(*) AS n FROM metrics";
    let none = crate::sql::query(&store, count, 10).await.unwrap();
    assert_eq!(
        none.rows[0]["n"], 0,
        "no blocks yet: an empty table, not an error"
    );

    let ms = MetricsStore::open(dir.path(), MetricsConfig::default()).unwrap();
    let kv = |time, v| point(time, 0, v, &[("model_name", "qwen")]);
    ms.ingest(
        &vllm(vec![gauge(
            "vllm:kv_cache_usage_perc",
            vec![kv(t(0, 10), 0.25), kv(t(0, 40), 0.75)],
        )]),
        t(0, 41),
    );
    // A second server serving the same model in the same minute: a second stream.
    ms.ingest(
        &request(
            &[
                ("service.name", "vllm"),
                ("service.instance.id", "vllm-b:8000"),
            ],
            vec![gauge("vllm:kv_cache_usage_perc", vec![kv(t(0, 15), 0.9)])],
        ),
        t(0, 41),
    );
    // Minute 1 is still open: in memory, not yet in the table.
    ms.ingest(
        &vllm(vec![gauge(
            "vllm:kv_cache_usage_perc",
            vec![kv(t(1, 5), 0.5)],
        )]),
        t(1, 6),
    );
    ms.close_due(t(1, 20)).unwrap();

    let mut calls = Vec::new();
    for (i, at) in [t(0, 20), t(0, 30)].into_iter().enumerate() {
        let mut s = crate::store::test_span("t1", &format!("s{i}"), at);
        s.end_unix_nano = at + 400_000_000;
        s.model = Some("qwen".into());
        calls.push(s);
    }
    store.append(calls).await.unwrap();

    let rows = crate::sql::query(
        &store,
        "SELECT minute_unix, host, model, gauge_last, gauge_max FROM metrics ORDER BY gauge_last",
        10,
    )
    .await
    .unwrap();
    assert_eq!(rows.rows.len(), 2, "the closed minute, one row per server");
    assert_eq!(rows.rows[0]["minute_unix"], minute_unix(0));
    assert_eq!(rows.rows[0]["model"], "qwen");
    assert_eq!(rows.rows[0]["gauge_last"], 0.75);

    // The join API.md documents, word for word: the metric reduced to one row per minute and
    // model, then each minute's calls beside it. Two servers, and still two calls.
    let joined = crate::sql::query(
        &store,
        "WITH kv AS ( \
           SELECT minute_unix, model, max(gauge_max) AS kv_cache_max \
           FROM metrics \
           WHERE name = 'vllm:kv_cache_usage_perc' \
           GROUP BY minute_unix, model \
         ) \
         SELECT kv.minute_unix, \
                count(*) AS calls, \
                avg((s.end_unix_nano - s.start_unix_nano) / 1000000) AS avg_ms, \
                max(kv.kv_cache_max) AS kv_cache_max \
         FROM spans s JOIN kv \
           ON kv.minute_unix = CAST(s.start_unix_nano / 60000000000 AS BIGINT) * 60 \
          AND kv.model = s.model \
         GROUP BY kv.minute_unix ORDER BY kv.minute_unix",
        10,
    )
    .await
    .unwrap();
    assert_eq!(joined.rows.len(), 1);
    assert_eq!(
        joined.rows[0]["calls"], 2,
        "each call once, not once per server"
    );
    assert_eq!(joined.rows[0]["avg_ms"], 400.0);
    assert_eq!(joined.rows[0]["kv_cache_max"], 0.9, "the busier server");
}

// --- merging, removal and retention ---------------------------------------------------------

/// Every file under `metrics/`, relative to it, sorted.
fn tree(data_dir: &Path) -> Vec<String> {
    let root = data_dir.join(METRICS_SUBDIR);
    let mut out = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p.strip_prefix(&root).unwrap().display().to_string());
            }
        }
    }
    out.sort();
    out
}

fn footer_kv(path: &Path) -> BTreeMap<String, String> {
    use parquet::file::reader::{FileReader, SerializedFileReader};
    let r = SerializedFileReader::new(std::fs::File::open(path).unwrap()).unwrap();
    r.metadata()
        .file_metadata()
        .key_value_metadata()
        .unwrap()
        .iter()
        .map(|k| (k.key.clone(), k.value.clone().unwrap_or_default()))
        .collect()
}

fn sorted(mut rows: Vec<R>) -> Vec<R> {
    rows.sort_by(|a, b| {
        (a.minute, &a.name, &a.labels)
            .partial_cmp(&(b.minute, &b.name, &b.labels))
            .unwrap()
    });
    rows
}

/// A gauge and a counter in each of `minutes`, each minute closed into its own block.
fn minutes_of_vllm(ms: &MetricsStore, minutes: &[u64]) {
    let start = t(minutes[0], 0) - S;
    for (i, &m) in minutes.iter().enumerate() {
        ms.ingest(
            &vllm(vec![
                gauge(
                    "vllm:num_requests_running",
                    vec![point(t(m, 10), 0, m as f64, &[("model_name", "qwen")])],
                ),
                counter(
                    "vllm:prompt_tokens_total",
                    vec![point(
                        t(m, 20),
                        start,
                        100.0 * (i + 1) as f64,
                        &[("model_name", "qwen")],
                    )],
                ),
            ]),
            t(m, 21),
        );
        ms.close_due(t(m + 1, 15)).unwrap();
    }
}

fn no_retention() -> MetricsConfig {
    MetricsConfig {
        retention: None,
        ..MetricsConfig::default()
    }
}

/// Removing what merges replaced, at the real clock: their grace is measured from the merged
/// block's modification time, which a test's fixed clock cannot reach.
fn remove_replaced_now(data_dir: &Path, frozen_before: fold::Minute) -> merge::Removed {
    merge::remove_replaced(
        &data_dir.join(METRICS_SUBDIR),
        Duration::ZERO,
        SystemTime::now() + Duration::from_secs(1),
        frozen_before,
    )
    .unwrap()
}

#[tokio::test]
async fn an_hour_that_can_gain_no_more_minutes_merges_into_one_block_read_once() {
    let dir = tempfile::tempdir().unwrap();
    let ms = MetricsStore::open(dir.path(), no_retention()).unwrap();
    minutes_of_vllm(&ms, &[0, 1, 2, 61]);
    let before = sorted(live_rows(dir.path()));
    assert_eq!(before.len(), 8, "a gauge and an increase in each minute");
    let hour = (BASE / 60) as i64;
    let minute_blocks: Vec<String> = (0..3)
        .map(|m| format!("2025/11/24/16/m-{}.parquet", BASE + m))
        .collect();

    // The hour's last minute closes at 17:00:15. Until then it could still gain a block.
    assert_eq!(ms.maintain(t(60, 14)).unwrap().merged.merges, 0);
    let report = ms.maintain(t(60, 15)).unwrap();
    assert_eq!(report.frozen_before, (BASE + 60) as i64);
    assert_eq!(
        (
            report.merged.merges,
            report.merged.blocks_in,
            report.merged.rows
        ),
        (1, 3, 6)
    );
    assert_eq!(report.replaced.blocks, 0, "the inputs wait out the grace");

    // Merged, with its inputs still on disk (a crash now would leave both): each row once.
    let merged = format!("2025/11/24/16/h-{hour}.parquet");
    let mut expect = minute_blocks.clone();
    expect.push(merged.clone());
    expect.push(format!("2025/11/24/17/m-{}.parquet", BASE + 61));
    expect.push("state.json".into());
    expect.sort();
    assert_eq!(tree(dir.path()), expect);
    assert_eq!(sorted(live_rows(dir.path())), before);
    let store = crate::Store::open(
        dir.path(),
        crate::StoreConfig {
            compact_interval: None,
            ..crate::StoreConfig::default()
        },
    )
    .unwrap();
    let n = crate::sql::query(&store, "SELECT count(*) AS n FROM metrics", 10)
        .await
        .unwrap();
    assert_eq!(n.rows[0]["n"], 8, "SQL reads the merge, not its inputs too");

    // Its footer says what it is and what it replaced.
    let kv = footer_kv(&dir.path().join(METRICS_SUBDIR).join(&merged));
    assert_eq!(kv["evald.format"], "2");
    assert_eq!(kv["evald.metrics.hour"], hour.to_string());
    let from: Vec<String> = serde_json::from_str(&kv["evald.merged_from"]).unwrap();
    assert_eq!(
        from,
        minute_blocks
            .iter()
            .map(|b| format!("metrics/{b}"))
            .collect::<Vec<_>>()
    );

    // Sorted series-major, as a minute's block is: each stream's minutes together.
    let in_block = rows_of(&[dir.path().join(METRICS_SUBDIR).join(&merged)]);
    let names: Vec<&str> = in_block.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "vllm:num_requests_running",
            "vllm:num_requests_running",
            "vllm:num_requests_running",
            "vllm:prompt_tokens_total",
            "vllm:prompt_tokens_total",
            "vllm:prompt_tokens_total"
        ]
    );

    // A merge pass again finds nothing to do: the hour is one block.
    assert_eq!(ms.maintain(t(60, 30)).unwrap().merged.merges, 0);

    // Once the grace has run, the inputs go; the rows stay.
    let removed = remove_replaced_now(dir.path(), report.frozen_before);
    assert_eq!((removed.blocks, removed.live), (3, 2));
    assert_eq!(
        tree(dir.path()),
        [
            merged.clone(),
            format!("2025/11/24/17/m-{}.parquet", BASE + 61),
            "state.json".into()
        ]
    );
    assert_eq!(sorted(live_rows(dir.path())), before);
}

#[test]
fn a_day_merges_everything_in_it_and_what_it_replaced_goes_after_the_grace() {
    let dir = tempfile::tempdir().unwrap();
    let ms = MetricsStore::open(dir.path(), no_retention()).unwrap();
    minutes_of_vllm(&ms, &[0, 1, 60, 61, 120]);
    let before = sorted(live_rows(dir.path()));
    let day = (BASE / 1440) as i64;
    let day_end = (day + 1) * 1440 - BASE as i64; // minutes after BASE

    // 18:00:15: hours 16 and 17 merge; hour 18 is still open.
    let hours = ms.maintain(t(120, 15)).unwrap();
    assert_eq!((hours.merged.merges, hours.merged.blocks_in), (2, 4));
    assert_eq!(sorted(live_rows(dir.path())), before);

    // The day ends: everything in it, the hour blocks and hour 18's minute, becomes one block.
    // The hours' inputs are still on disk, so it names them too.
    let at = t(day_end as u64, 15);
    let days = ms.maintain(at).unwrap();
    assert_eq!((days.merged.merges, days.merged.blocks_in), (1, 3));
    let merged = dir
        .path()
        .join(METRICS_SUBDIR)
        .join(format!("2025/11/24/d-{day}.parquet"));
    let kv = footer_kv(&merged);
    assert_eq!(kv["evald.metrics.day"], day.to_string());
    let from: Vec<String> = serde_json::from_str(&kv["evald.merged_from"]).unwrap();
    assert_eq!(
        from.len(),
        7,
        "two hours, their four minutes, and hour 18's: {from:?}"
    );
    assert_eq!(sorted(live_rows(dir.path())), before);

    // A crash part-way through removing them: an hour block gone, its minutes still there. The
    // day block names them, so they are not read again.
    std::fs::remove_file(
        dir.path()
            .join(METRICS_SUBDIR)
            .join(format!("2025/11/24/16/h-{}.parquet", BASE / 60)),
    )
    .unwrap();
    assert_eq!(sorted(live_rows(dir.path())), before);

    // After the grace, only the day block is left, and the hours' directories with it go.
    let removed = remove_replaced_now(dir.path(), days.frozen_before);
    assert_eq!((removed.blocks, removed.live), (6, 1));
    assert_eq!(
        tree(dir.path()),
        [format!("2025/11/24/d-{day}.parquet"), "state.json".into()]
    );
    assert_eq!(sorted(live_rows(dir.path())), before);
}

#[test]
fn a_period_with_a_minute_still_open_is_not_merged() {
    let dir = tempfile::tempdir().unwrap();
    let ms = MetricsStore::open(dir.path(), no_retention()).unwrap();
    minutes_of_vllm(&ms, &[0, 1]);
    // Minute 59 took a point and has not been closed yet.
    ms.ingest(
        &vllm(vec![gauge(
            "vllm:num_requests_running",
            vec![point(t(59, 50), 0, 1.0, &[])],
        )]),
        t(59, 51),
    );
    let r = ms.maintain(t(60, 20)).unwrap();
    assert_eq!(
        r.frozen_before,
        (BASE + 59) as i64,
        "the open minute holds it"
    );
    assert_eq!(r.merged.merges, 0);

    ms.close_due(t(60, 20)).unwrap();
    let r = ms.maintain(t(60, 20)).unwrap();
    assert_eq!((r.merged.merges, r.merged.blocks_in), (1, 3));
}

#[test]
fn retention_removes_blocks_past_the_window_merged_or_replaced_alike() {
    let dir = tempfile::tempdir().unwrap();
    let config = MetricsConfig {
        retention: Some(Duration::from_secs(2 * 3600)),
        ..MetricsConfig::default()
    };
    let ms = MetricsStore::open(dir.path(), config).unwrap();
    minutes_of_vllm(&ms, &[0, 1, 70, 180]);
    // A file the store did not name: read, never merged or removed.
    let foreign = dir
        .path()
        .join(METRICS_SUBDIR)
        .join("2025/11/24/16/kept.parquet");
    std::fs::copy(
        dir.path()
            .join(METRICS_SUBDIR)
            .join(format!("2025/11/24/16/m-{BASE}.parquet")),
        &foreign,
    )
    .unwrap();

    // Hour 16 merges (with the foreign file left out of it); nothing is past the window yet.
    let first = ms.maintain(t(60, 15)).unwrap();
    assert_eq!(first.retention.blocks, 0);
    assert_eq!(first.merged.blocks_in, 2);

    // At 19:01, the window starts at 17:01: hour 16's block and the minutes it replaced go,
    // the foreign file stays, and so does its directory.
    let r = ms.maintain(t(181, 20)).unwrap();
    assert_eq!(r.retention.blocks, 3, "{r:?}");
    assert_eq!(
        tree(dir.path()),
        [
            "2025/11/24/16/kept.parquet".to_string(),
            format!("2025/11/24/17/m-{}.parquet", BASE + 70),
            format!("2025/11/24/19/m-{}.parquet", BASE + 180),
            "state.json".into(),
        ]
    );

    // With no window, nothing is removed.
    let kept = MetricsStore::open(dir.path(), no_retention()).unwrap();
    assert_eq!(kept.maintain(t(10_000, 0)).unwrap().retention.blocks, 0);
}

#[test]
fn a_merged_block_that_cannot_be_read_replaces_nothing_and_is_not_merged_again() {
    let dir = tempfile::tempdir().unwrap();
    let ms = MetricsStore::open(dir.path(), no_retention()).unwrap();
    minutes_of_vllm(&ms, &[0, 1]);
    let before = sorted(live_rows(dir.path()));
    let r = ms.maintain(t(60, 15)).unwrap();
    assert_eq!(r.merged.merges, 1);
    let merged = r.merged.outputs[0].clone();
    std::fs::write(&merged, b"not parquet").unwrap();

    // Its inputs are read again; the broken block is listed, so a query over it fails on it.
    let live = merge::live_blocks(&dir.path().join(METRICS_SUBDIR)).unwrap();
    assert_eq!(live.len(), 3, "{live:?}");
    assert!(live.contains(&merged));
    let inputs: Vec<PathBuf> = live.into_iter().filter(|p| *p != merged).collect();
    assert_eq!(sorted(rows_of(&inputs)), before);

    // Not merged into the day, and nothing it named is removed.
    let day_end = (BASE / 1440 + 1) * 1440 - BASE;
    let r = ms.maintain(t(day_end, 15)).unwrap();
    assert_eq!(r.merged.merges, 0);
    assert_eq!(remove_replaced_now(dir.path(), r.frozen_before).blocks, 0);
}

#[test]
fn maintenance_is_published_on_metrics() {
    let dir = tempfile::tempdir().unwrap();
    let ms = MetricsStore::open(dir.path(), no_retention()).unwrap();
    let mut out = String::new();
    ms.render(&mut out);
    assert!(out.contains("evald_metric_merges_total 0"), "{out}");
    assert!(
        !out.contains("evald_metric_blocks "),
        "no count before the first pass: {out}"
    );
    minutes_of_vllm(&ms, &[0, 1]);
    ms.maintain(t(60, 15)).unwrap();
    let mut out = String::new();
    ms.render(&mut out);
    for line in [
        "evald_metric_merges_total 1",
        "evald_metric_merged_blocks_total 2",
        "evald_metric_blocks_removed_total{reason=\"merged\"} 0",
        "evald_metric_blocks_removed_total{reason=\"retention\"} 0",
        "evald_metric_maintenance_failures_total 0",
        "evald_metric_blocks 1",
    ] {
        assert!(out.contains(line), "{line} in {out}");
    }
}

#[test]
fn a_day_block_names_the_minutes_its_hours_replaced_though_they_are_gone() {
    let dir = tempfile::tempdir().unwrap();
    let ms = MetricsStore::open(dir.path(), no_retention()).unwrap();
    minutes_of_vllm(&ms, &[0, 1, 60, 61]);
    let before = sorted(live_rows(dir.path()));
    let hours = ms.maintain(t(120, 15)).unwrap();
    assert_eq!(hours.merged.merges, 2);
    // The hours' minutes go after the grace, before the day ends.
    assert_eq!(
        remove_replaced_now(dir.path(), hours.frozen_before).blocks,
        4
    );

    let day_end = (BASE / 1440 + 1) * 1440 - BASE;
    let days = ms.maintain(t(day_end, 15)).unwrap();
    assert_eq!((days.merged.merges, days.merged.blocks_in), (1, 2));
    let merged = &days.merged.outputs[0];
    let from = merge::read_footer(merged).unwrap().merged_from;
    let mut expect: Vec<String> = [0u64, 1, 60, 61]
        .iter()
        .map(|m| format!("metrics/2025/11/24/{}/m-{}.parquet", 16 + m / 60, BASE + m))
        .chain((0..2).map(|h| format!("metrics/2025/11/24/{}/h-{}.parquet", 16 + h, BASE / 60 + h)))
        .collect();
    expect.sort();
    assert_eq!(
        from, expect,
        "an export that shipped the minutes, and never saw the hours, retires them by this list"
    );
    assert_eq!(sorted(live_rows(dir.path())), before);

    // Alone in its day once the hours go, the day block is read without opening its list: a
    // footer that cannot be read is not even looked at.
    remove_replaced_now(dir.path(), days.frozen_before);
    std::fs::write(merged, b"not parquet").unwrap();
    let inventory = merge::Inventory::read(&dir.path().join(METRICS_SUBDIR)).unwrap();
    assert_eq!(inventory.blocks.len(), 1);
    assert!(!inventory.blocks[0].unreadable && inventory.blocks[0].merged_from.is_empty());
}

#[test]
fn a_retention_window_longer_than_the_clock_removes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let config = MetricsConfig {
        // 100,000 years: more nanoseconds than a u64 holds.
        retention: Some(Duration::from_secs(100_000 * 365 * 86_400)),
        ..MetricsConfig::default()
    };
    let ms = MetricsStore::open(dir.path(), config).unwrap();
    minutes_of_vllm(&ms, &[0, 1]);
    let r = ms.maintain(t(10_000, 0)).unwrap();
    assert_eq!(r.retention.blocks, 0, "{r:?}");
}
