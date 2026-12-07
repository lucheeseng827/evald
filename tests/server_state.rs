//! ROADMAP-0.7 S7.1: vLLM and DCGM behind an OpenTelemetry Collector, pointed at evald, give a
//! SQL join of p95 latency with KV-cache use by minute, and `evald latency --server-state` prints
//! it.
//!
//! The metrics arrive as the Collector's Prometheus receiver sends them
//! (`METRICS_STORE_DECISION.md` §3): names verbatim, the job as `service.name`, the target as
//! `service.instance.id` and `server.address`/`server.port`, vLLM's labels `model_name` and
//! `engine`, DCGM's per-GPU labels, and no start time on the exporter's gauges. The stack's own
//! smoke test (`ops/stacks/smoke.py vllm-cpu`) runs the real Collector config against the same
//! shapes.

use std::path::Path;

use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{any_value, AnyValue, KeyValue};
use opentelemetry_proto::tonic::metrics::v1::{
    metric, number_data_point, Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics,
};
use opentelemetry_proto::tonic::resource::v1::Resource;

use evald::model::{Dialect, Tokens};
use evald::{NormalizedSpan, Store, StoreConfig};

const M: u64 = 60_000_000_000;
const S: u64 = 1_000_000_000;
/// 2025-11-24 16:00 UTC, in unix minutes.
const BASE: u64 = 29_400_000;
const QWEN: &str = "Qwen2.5-7B-Instruct";
const TGI_MODEL: &str = "llama-3.1-8b";

fn at(minute: u64, sec: u64) -> u64 {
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

/// One gauge sample: its name, its labels, its value.
type Sample<'a> = (&'a str, &'a [(&'a str, &'a str)], f64);

/// A scrape, as the Collector's Prometheus receiver exports it: one resource per target.
fn scrape(
    job: &str,
    host: &str,
    port: &str,
    gauges: Vec<Sample>,
    time_ns: u64,
) -> ExportMetricsServiceRequest {
    let metrics = gauges
        .into_iter()
        .map(|(name, labels, value)| Metric {
            name: name.into(),
            data: Some(metric::Data::Gauge(Gauge {
                data_points: vec![NumberDataPoint {
                    attributes: labels.iter().map(|(k, v)| kv(k, v)).collect(),
                    time_unix_nano: time_ns,
                    value: Some(number_data_point::Value::AsDouble(value)),
                    ..Default::default()
                }],
            })),
            ..Default::default()
        })
        .collect();
    ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            resource: Some(Resource {
                attributes: vec![
                    kv("service.name", job),
                    kv("service.instance.id", &format!("{host}:{port}")),
                    kv("server.address", host),
                    kv("server.port", port),
                    kv("url.scheme", "http"),
                ],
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

/// vLLM's serving gauges for its one model.
fn vllm(kv_cache: f64, running: f64, waiting: f64, time_ns: u64) -> ExportMetricsServiceRequest {
    let labels: &[(&str, &str)] = &[("model_name", QWEN), ("engine", "0")];
    scrape(
        "vllm",
        "vllm",
        "8000",
        vec![
            ("vllm:kv_cache_usage_perc", labels, kv_cache),
            ("vllm:num_requests_running", labels, running),
            ("vllm:num_requests_waiting", labels, waiting),
        ],
        time_ns,
    )
}

/// TGI's: unlabelled, one model per server.
fn tgi(batch: f64, queue: f64, time_ns: u64) -> ExportMetricsServiceRequest {
    scrape(
        "tgi",
        "tgi",
        "3000",
        vec![
            ("tgi_batch_current_size", &[], batch),
            ("tgi_queue_size", &[], queue),
        ],
        time_ns,
    )
}

/// Two GPUs on one node, through dcgm-exporter: `names` are the busy fields this exporter
/// version sends.
fn dcgm(names: &[&str], busy: [f64; 2], time_ns: u64) -> ExportMetricsServiceRequest {
    let gpu0: &[(&str, &str)] = &[
        ("gpu", "0"),
        ("UUID", "GPU-0f1e2d3c"),
        ("pci_bus_id", "00000000:18:00.0"),
        ("device", "nvidia0"),
        ("modelName", "NVIDIA H100 80GB HBM3"),
        ("Hostname", "gpu-node-1"),
    ];
    let gpu1: &[(&str, &str)] = &[
        ("gpu", "1"),
        ("UUID", "GPU-4b5a6978"),
        ("pci_bus_id", "00000000:2A:00.0"),
        ("device", "nvidia1"),
        ("modelName", "NVIDIA H100 80GB HBM3"),
        ("Hostname", "gpu-node-1"),
    ];
    let mut gauges = Vec::new();
    for name in names {
        gauges.push((*name, gpu0, busy[0]));
        gauges.push((*name, gpu1, busy[1]));
    }
    scrape("dcgm", "dcgm-exporter", "9400", gauges, time_ns)
}

fn call(id: u64, model: &str, start: u64, ms: u64) -> NormalizedSpan {
    NormalizedSpan {
        dialect: Dialect::Unknown,
        trace_id: format!("{id:032x}"),
        span_id: format!("{id:016x}"),
        parent_span_id: None,
        name: "chat".to_string(),
        otel_kind: 3,
        oi_kind: Some("LLM".into()),
        start_unix_nano: start,
        end_unix_nano: start + ms * 1_000_000,
        status_code: 0,
        status_message: None,
        model: Some(model.into()),
        provider: None,
        tokens: Tokens::default(),
        cost_usd: None,
        input_value: None,
        output_value: None,
        session_id: None,
        user_id: None,
        service_name: Some("app".into()),
        scope_name: None,
        scope_version: None,
        raw_attributes: Default::default(),
    }
}

/// Three minutes of a vLLM server, a TGI server and two GPUs, closed; and calls in each.
///
/// - Minute 0, calm: vLLM's KV cache at 30%, nothing waiting; the GPUs at 40% and 55%; calls of
///   ~200 ms.
/// - Minute 1, the spike: the KV cache full (97%), 12 waiting; the GPUs at 99%; three of its
///   twenty calls take 4 s.
/// - Minute 2: an exporter older than 4.9 (`DCGM_FI_DEV_GPU_UTIL`, a percentage), and TGI's
///   unlabelled gauges for its calls.
async fn seed(data: &Path) -> Store {
    let ms = evald::mstore::MetricsStore::open(
        data,
        evald::mstore::MetricsConfig {
            retention: None,
            ..evald::mstore::MetricsConfig::default()
        },
    )
    .unwrap();
    let engine = &[
        "DCGM_FI_PROF_GR_ENGINE_UTIL_RATIO",
        "DCGM_FI_DEV_GPU_UTIL_RATIO",
    ];
    for (minute, kv_samples, waiting, gpus) in [
        (0, [0.25, 0.30], 0.0, [0.40, 0.55]),
        (1, [0.90, 0.97], 12.0, [0.99, 0.97]),
    ] {
        for (i, k) in kv_samples.into_iter().enumerate() {
            let t = at(minute, 15 + 30 * i as u64);
            for req in [vllm(k, 64.0 * k, waiting, t), dcgm(engine, gpus, t)] {
                let r = ms.ingest(&req, t + S);
                assert_eq!(r.rejected(), 0, "{r:?}");
            }
        }
    }
    let t = at(2, 20);
    for req in [
        tgi(8.0, 3.0, t),
        dcgm(&["DCGM_FI_DEV_GPU_UTIL"], [61.0, 72.0], t),
    ] {
        let r = ms.ingest(&req, t + S);
        assert_eq!(r.rejected(), 0, "{r:?}");
    }
    ms.close_due(at(3, 15)).unwrap();
    drop(ms);

    let store = Store::open(
        data,
        StoreConfig {
            compact_interval: None,
            ..StoreConfig::default()
        },
    )
    .unwrap();
    let mut calls = Vec::new();
    for i in 0..20 {
        calls.push(call(i, QWEN, at(0, 5 + i), 180 + i));
    }
    for i in 0..17 {
        calls.push(call(100 + i, QWEN, at(1, 5 + i), 300));
    }
    for i in 0..3 {
        calls.push(call(200 + i, QWEN, at(1, 40 + i), 4_000));
    }
    for i in 0..5 {
        calls.push(call(300 + i, TGI_MODEL, at(2, 10 + i), 900));
    }
    store.append(calls).await.unwrap();
    store
}

#[tokio::test]
async fn each_minute_s_calls_sit_beside_the_kv_cache_queue_and_gpus_slowest_first() {
    let dir = tempfile::tempdir().unwrap();
    let store = seed(dir.path()).await;
    let rows = evald::latency::server_state_rows(&store, at(0, 0), 10)
        .await
        .unwrap();
    assert_eq!(rows.len(), 3, "{rows:#?}");

    // The spike first: its p95 is a 4 s call, beside a full KV cache, a queue, busy GPUs.
    let spike = &rows[0];
    assert_eq!(
        (spike.minute_unix, spike.model.as_str(), spike.calls),
        (((BASE + 1) * 60) as i64, QWEN, 20)
    );
    assert_eq!(spike.p95_ms, 4_000.0);
    assert_eq!(spike.p50_ms, 300.0);
    assert_eq!(spike.kv_cache_max, Some(0.97));
    assert_eq!(spike.waiting_max, Some(12.0));
    assert_eq!(spike.running_max, Some(64.0 * 0.97));
    assert_eq!(spike.gpu_busy_max, Some(0.99), "the busiest GPU's engine");

    // TGI labels no model: its gauges stand for its calls' minute. Its exporter is older, so GPU
    // busy is DCGM_FI_DEV_GPU_UTIL, a percentage, as a ratio.
    let tgi = &rows[1];
    assert_eq!((tgi.model.as_str(), tgi.calls), (TGI_MODEL, 5));
    assert_eq!((tgi.running_max, tgi.waiting_max), (Some(8.0), Some(3.0)));
    assert_eq!(tgi.kv_cache_max, None, "TGI reports no KV cache");
    assert_eq!(tgi.gpu_busy_max, Some(0.72));

    let calm = &rows[2];
    assert_eq!((calm.calls, calm.p50_ms, calm.p95_ms), (20, 189.0, 198.0));
    assert_eq!(
        (calm.kv_cache_max, calm.waiting_max, calm.gpu_busy_max),
        (Some(0.30), Some(0.0), Some(0.55))
    );

    // Calls before the window are not in it.
    let later = evald::latency::server_state_rows(&store, at(2, 0), 10)
        .await
        .unwrap();
    assert_eq!(later.len(), 1);
}

/// A server that labels its model stands for that model's minute alone: a server that labels
/// none fills in only when no labelled one reports the model in the minute. And each GPU's busy
/// share is its graphics engine's where it reports one, else its utilisation, so a GPU whose
/// exporter sends only the coarser field still counts.
#[tokio::test]
async fn the_state_falls_back_per_server_and_per_gpu() {
    let dir = tempfile::tempdir().unwrap();
    let ms = evald::mstore::MetricsStore::open(
        dir.path(),
        evald::mstore::MetricsConfig {
            retention: None,
            ..evald::mstore::MetricsConfig::default()
        },
    )
    .unwrap();
    let t = at(0, 30);
    let qwen: &[(&str, &str)] = &[("model_name", QWEN), ("engine", "0")];
    let gpu0: &[(&str, &str)] = &[("gpu", "0")];
    let gpu1: &[(&str, &str)] = &[("gpu", "1")];
    for req in [
        // vLLM sends only its KV cache this minute.
        scrape(
            "vllm",
            "vllm",
            "8000",
            vec![("vllm:kv_cache_usage_perc", qwen, 0.5)],
            t,
        ),
        tgi(8.0, 3.0, t),
        scrape(
            "dcgm",
            "dcgm-exporter",
            "9400",
            vec![
                ("DCGM_FI_PROF_GR_ENGINE_UTIL_RATIO", gpu0, 0.3),
                ("DCGM_FI_DEV_GPU_UTIL_RATIO", gpu0, 0.9),
                ("DCGM_FI_DEV_GPU_UTIL_RATIO", gpu1, 0.6),
            ],
            t,
        ),
    ] {
        let r = ms.ingest(&req, t + S);
        assert_eq!(r.rejected(), 0, "{r:?}");
    }
    ms.close_due(at(1, 15)).unwrap();
    drop(ms);
    let store = Store::open(
        dir.path(),
        StoreConfig {
            compact_interval: None,
            ..StoreConfig::default()
        },
    )
    .unwrap();
    store
        .append(vec![
            call(1, QWEN, at(0, 5), 200),
            call(2, TGI_MODEL, at(0, 6), 300),
        ])
        .await
        .unwrap();
    let rows = evald::latency::server_state_rows(&store, at(0, 0), 10)
        .await
        .unwrap();
    let row = |model: &str| rows.iter().find(|r| r.model == model).unwrap();
    let (qwen, tgi) = (row(QWEN), row(TGI_MODEL));
    assert_eq!(qwen.kv_cache_max, Some(0.5));
    assert_eq!(
        (qwen.running_max, qwen.waiting_max),
        (None, None),
        "vLLM reports Qwen in this minute, so TGI's gauges are not Qwen's"
    );
    assert_eq!((tgi.running_max, tgi.waiting_max), (Some(8.0), Some(3.0)));
    // GPU 0's engine at 30% (its coarser 90% set aside), GPU 1's utilisation at 60%.
    assert_eq!(qwen.gpu_busy_max, Some(0.6));
    assert_eq!(tgi.gpu_busy_max, Some(0.6));
}

/// Every name `tests/fixtures/surface/metrics.txt` records as read is read (docs/STABILITY.md):
/// a server or exporter sending only that name, and the minute's row shows its value. The cases
/// come from the same lists the fixture records, so a reader that stopped consulting one of its
/// names fails here, not only a fixture that still lists it. llama.cpp and TGI label no model, so
/// each server here labels none and its state is the model's.
#[tokio::test]
async fn every_name_recorded_as_read_is_read() {
    use evald::latency::{
        GPU_ENGINE_METRICS, GPU_UTIL_METRICS, KV_CACHE_METRICS, RUNNING_METRICS, WAITING_METRICS,
    };
    #[derive(Debug, Clone, Copy)]
    enum Read {
        KvCache,
        Running,
        Waiting,
        GpuBusy,
    }
    // (name, the column it lands in, the value sent, the value read)
    let mut cases: Vec<(&str, Read, f64, f64)> = Vec::new();
    cases.extend(
        KV_CACHE_METRICS
            .iter()
            .map(|n| (*n, Read::KvCache, 0.42, 0.42)),
    );
    cases.extend(
        RUNNING_METRICS
            .iter()
            .map(|n| (*n, Read::Running, 7.0, 7.0)),
    );
    cases.extend(
        WAITING_METRICS
            .iter()
            .map(|n| (*n, Read::Waiting, 5.0, 5.0)),
    );
    cases.extend(
        GPU_ENGINE_METRICS
            .iter()
            .map(|n| (*n, Read::GpuBusy, 0.33, 0.33)),
    );
    assert_eq!(GPU_UTIL_METRICS.len(), 2, "a ratio, then a percentage");
    cases.push((GPU_UTIL_METRICS[0], Read::GpuBusy, 0.44, 0.44));
    cases.push((GPU_UTIL_METRICS[1], Read::GpuBusy, 55.0, 0.55));
    for (name, column, sent, read) in cases {
        let dir = tempfile::tempdir().unwrap();
        let ms = evald::mstore::MetricsStore::open(
            dir.path(),
            evald::mstore::MetricsConfig {
                retention: None,
                ..evald::mstore::MetricsConfig::default()
            },
        )
        .unwrap();
        let t = at(0, 30);
        let labels: &[(&str, &str)] = match column {
            Read::GpuBusy => &[("gpu", "0")],
            _ => &[],
        };
        let r = ms.ingest(
            &scrape("server", "server", "9000", vec![(name, labels, sent)], t),
            t + S,
        );
        assert_eq!(r.rejected(), 0, "{name}: {r:?}");
        ms.close_due(at(1, 15)).unwrap();
        drop(ms);
        let store = Store::open(
            dir.path(),
            StoreConfig {
                compact_interval: None,
                ..StoreConfig::default()
            },
        )
        .unwrap();
        store
            .append(vec![call(1, QWEN, at(0, 5), 200)])
            .await
            .unwrap();
        let rows = evald::latency::server_state_rows(&store, at(0, 0), 10)
            .await
            .unwrap();
        let row = rows
            .iter()
            .find(|r| r.model == QWEN)
            .unwrap_or_else(|| panic!("{name}: no row for the call: {rows:?}"));
        let got = match column {
            Read::KvCache => row.kv_cache_max,
            Read::Running => row.running_max,
            Read::Waiting => row.waiting_max,
            Read::GpuBusy => row.gpu_busy_max,
        };
        assert_eq!(got, Some(read), "{name} ({column:?}) was not read");
    }
}

/// The join `docs/API.md` § "Latency beside the server's state" gives, word for word: p95 by
/// minute and model, with the KV cache's peak in that minute.
pub const DOCUMENTED_JOIN: &str = "WITH lat AS ( \
  SELECT CAST(start_unix_nano / 60000000000 AS BIGINT) * 60 AS minute_unix, model, \
         approx_percentile_cont(0.95) WITHIN GROUP (ORDER BY end_unix_nano - start_unix_nano) / 1e6 AS p95_ms, \
         count(*) AS calls \
  FROM spans WHERE model IS NOT NULL GROUP BY 1, 2), \
kv AS ( \
  SELECT minute_unix, model, max(gauge_max) AS kv_cache_max \
  FROM metrics WHERE name = 'vllm:kv_cache_usage_perc' GROUP BY minute_unix, model) \
SELECT lat.minute_unix, lat.model, lat.calls, lat.p95_ms, kv.kv_cache_max \
FROM lat JOIN kv ON kv.minute_unix = lat.minute_unix AND kv.model = lat.model \
ORDER BY lat.p95_ms DESC";

#[tokio::test]
async fn the_documented_join_puts_p95_beside_the_kv_cache_by_minute() {
    let dir = tempfile::tempdir().unwrap();
    let store = seed(dir.path()).await;
    let r = evald::sql::query(&store, DOCUMENTED_JOIN, 10)
        .await
        .unwrap();
    assert_eq!(r.rows.len(), 2, "vLLM's two minutes: {:?}", r.rows);
    assert_eq!(r.rows[0]["minute_unix"], ((BASE + 1) * 60) as i64);
    assert_eq!(r.rows[0]["kv_cache_max"], 0.97);
    assert_eq!(r.rows[0]["calls"], 20);
    assert!(
        r.rows[0]["p95_ms"].as_f64().unwrap() > 300.0,
        "the spike's p95: {:?}",
        r.rows[0]
    );
    assert_eq!(r.rows[1]["kv_cache_max"], 0.30);
    let docs =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/docs/API.md")).unwrap();
    let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        flat(&docs).contains(&flat(DOCUMENTED_JOIN)),
        "docs/API.md no longer gives the join this test runs"
    );
}

#[tokio::test]
async fn evald_latency_server_state_prints_it() {
    let dir = tempfile::tempdir().unwrap();
    drop(seed(dir.path()).await);
    let run = |json: bool| {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_evald"));
        for (k, _) in std::env::vars() {
            if k.starts_with("EVALD_") {
                cmd.env_remove(k);
            }
        }
        cmd.args([
            "latency",
            "--server-state",
            "--since",
            "3650d",
            "--data-dir",
        ])
        .arg(dir.path());
        if json {
            cmd.arg("--json");
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let doc: serde_json::Value = serde_json::from_str(&run(true)).unwrap();
    let state = doc["server_state"].as_array().unwrap();
    assert_eq!(state.len(), 3);
    assert_eq!(state[0]["kv_cache_max"], 0.97);
    assert_eq!(state[0]["p95_ms"], 4000.0);

    let text = run(false);
    assert!(text.contains("server state"), "{text}");
    let spike = text
        .lines()
        .find(|l| l.starts_with("2025-11-24 16:01"))
        .unwrap_or_else(|| panic!("the spike's minute in:\n{text}"));
    for cell in [QWEN, "4000.0", "97.0%", "12", "99.0%"] {
        assert!(spike.contains(cell), "{cell} in {spike:?}");
    }
}
