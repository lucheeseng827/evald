//! ROADMAP-0.7 S7.2: `cost gpu-rate --measured` gives per-model cost that sums to the GPU bill for
//! the window.
//!
//! The GPUs' metrics arrive as a Collector's Prometheus receiver sends dcgm-exporter's
//! (`tests/server_state.rs` says how): one exporter per node, DCGM's per-GPU labels, names
//! verbatim. The calls are the app's spans of them, as `evald cost gpu-rate` counts them.

use std::path::Path;

use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{any_value, AnyValue, KeyValue};
use opentelemetry_proto::tonic::metrics::v1::{
    metric, number_data_point, Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics,
};
use opentelemetry_proto::tonic::resource::v1::Resource;

use evald::cost::{gpu_rate_measured, measured_overlay, MeasuredRate};
use evald::model::{Dialect, Tokens};
use evald::{NormalizedSpan, Store, StoreConfig};

const M: u64 = 60_000_000_000;
const S: u64 = 1_000_000_000;
/// 2025-11-24 16:00 UTC, in unix minutes.
const BASE: u64 = 29_400_000;
const QWEN: &str = "Qwen2.5-7B-Instruct";
const LLAMA: &str = "Llama-3.1-8B-Instruct";
/// A hosted model the app also calls: these GPUs do not serve it.
const HOSTED: &str = "gpt-4.1-mini";
const ENGINE: &str = "DCGM_FI_PROF_GR_ENGINE_UTIL_RATIO";
const UTIL_RATIO: &str = "DCGM_FI_DEV_GPU_UTIL_RATIO";
/// Before dcgm-exporter 4.9: a percentage.
const UTIL_PERCENT: &str = "DCGM_FI_DEV_GPU_UTIL";

fn kv(k: &str, v: &str) -> KeyValue {
    KeyValue {
        key: k.into(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(v.into())),
        }),
        ..Default::default()
    }
}

/// One scrape of a node's dcgm-exporter: GPU 0's `fields`, each at its value.
fn dcgm(node: &str, fields: &[(&str, f64)], time_ns: u64) -> ExportMetricsServiceRequest {
    let labels = [
        ("gpu", "0"),
        ("UUID", &*format!("GPU-{node}")),
        ("pci_bus_id", "00000000:18:00.0"),
        ("device", "nvidia0"),
        ("modelName", "NVIDIA H100 80GB HBM3"),
        ("Hostname", node),
    ];
    let metrics = fields
        .iter()
        .map(|(name, value)| Metric {
            name: (*name).into(),
            data: Some(metric::Data::Gauge(Gauge {
                data_points: vec![NumberDataPoint {
                    attributes: labels.iter().map(|(k, v)| kv(k, v)).collect(),
                    time_unix_nano: time_ns,
                    value: Some(number_data_point::Value::AsDouble(*value)),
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
                    kv("service.name", "dcgm"),
                    kv("service.instance.id", &format!("{node}:9400")),
                    kv("server.address", node),
                    kv("server.port", "9400"),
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

fn call(id: u64, model: &str, start: u64, end: u64, tokens: (u64, u64)) -> NormalizedSpan {
    NormalizedSpan {
        dialect: Dialect::Unknown,
        trace_id: format!("{id:032x}"),
        span_id: format!("{id:016x}"),
        parent_span_id: None,
        name: "chat".to_string(),
        otel_kind: 3,
        oi_kind: Some("LLM".into()),
        start_unix_nano: start,
        end_unix_nano: end,
        status_code: 0,
        status_message: None,
        model: Some(model.into()),
        provider: None,
        tokens: Tokens {
            prompt: Some(tokens.0),
            completion: Some(tokens.1),
            ..Tokens::default()
        },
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

/// Each minute's GPU samples (`node-a`'s exporter is 4.9's, `node-b`'s older), closed; then the
/// calls. Every minute gets a spike at :15 and its value at :45, so the minute's last sample is
/// the value.
async fn seed(data: &Path, minutes: &[(u64, [f64; 2])], calls: Vec<NormalizedSpan>) -> Store {
    let ms = evald::mstore::MetricsStore::open(
        data,
        evald::mstore::MetricsConfig {
            retention: None,
            ..evald::mstore::MetricsConfig::default()
        },
    )
    .unwrap();
    for &(minute_ns, [a, b]) in minutes {
        for (sec, a, b) in [(15, 1.0, 1.0), (45, a, b)] {
            let t = minute_ns + sec * S;
            // The 4.9 exporter sends the coarser utilisation too: the engine's share wins.
            let node_a = dcgm("node-a", &[(ENGINE, a), (UTIL_RATIO, 0.99)], t);
            let node_b = dcgm("node-b", &[(UTIL_PERCENT, b * 100.0)], t);
            for req in [node_a, node_b] {
                let r = ms.ingest(&req, t + S);
                assert_eq!(r.rejected(), 0, "{r:?}");
            }
        }
        ms.close_due(minute_ns + M + 15 * S).unwrap();
    }
    drop(ms);
    let store = Store::open(
        data,
        StoreConfig {
            compact_interval: None,
            ..StoreConfig::default()
        },
    )
    .unwrap();
    store.append(calls).await.unwrap();
    store
}

/// Two hours from `base` (unix minutes) on two nodes of one GPU each:
///
/// | minutes | calls in flight | GPUs busy |
/// |---|---|---|
/// | 0-29 | Qwen, 30 s a minute | 0.8 and 0.8 |
/// | 30-49 | Llama, 20 s a minute; the hosted model, 50 s | 0.4 and 0.4 |
/// | 50-59 | Qwen 30 s and Llama 10 s a minute | 1.0 and 1.0 |
/// | 60-69 | none | 0.5 and 0.5 |
/// | 70-119 | none | not reported |
///
/// Qwen is given 30 × 1.6 + 10 × 2.0 × ¾ = 63 busy GPU-minutes, Llama 20 × 0.8 + 10 × 2.0 × ¼ = 21.
/// The hosted model takes no share, and minutes 60-69's 10 are nobody's.
async fn two_models(data: &Path, base: u64) -> Store {
    let at = |minute: u64, sec: u64| (base + minute) * M + sec * S;
    let mut minutes = Vec::new();
    let mut calls = Vec::new();
    let mut id = 0;
    let mut add = |model: &str, minute: u64, secs: u64, tokens: (u64, u64)| {
        id += 1;
        calls.push(call(id, model, at(minute, 5), at(minute, 5 + secs), tokens));
    };
    for minute in 0..70 {
        let busy = match minute {
            0..=29 => {
                add(QWEN, minute, 30, (1_000, 200));
                0.8
            }
            30..=49 => {
                add(LLAMA, minute, 20, (500, 100));
                add(HOSTED, minute, 50, (9_000, 9_000));
                0.4
            }
            50..=59 => {
                add(QWEN, minute, 30, (1_000, 200));
                add(LLAMA, minute, 10, (500, 100));
                1.0
            }
            _ => 0.5,
        };
        minutes.push((at(minute, 0), [busy, busy]));
    }
    seed(data, &minutes, calls).await
}

fn model<'a>(r: &'a MeasuredRate, name: &str) -> &'a evald::cost::MeasuredModel {
    r.models.iter().find(|m| m.model == name).unwrap()
}

#[tokio::test]
async fn per_model_cost_from_measured_busy_time_sums_to_the_gpu_bill() {
    let dir = tempfile::tempdir().unwrap();
    let store = two_models(dir.path(), BASE).await;
    let now = (BASE + 120) * M;
    let window = std::time::Duration::from_secs(2 * 3600);
    let models = [QWEN.to_string(), LLAMA.to_string()];
    let r = gpu_rate_measured(&store, &models, window, now, 2, 3.0, 2.0)
        .await
        .unwrap();

    // The bill: 2 GPUs × $3/h × 2 h.
    assert!((r.gpu_cost_usd - 12.0).abs() < 1e-9);
    let total: f64 = r.models.iter().map(|m| m.cost_usd).sum();
    assert!(
        (total - r.gpu_cost_usd).abs() < 1e-9,
        "the models' costs sum to the bill: {total} of {}",
        r.gpu_cost_usd
    );

    let (qwen, llama) = (model(&r, QWEN), model(&r, LLAMA));
    assert_eq!(r.models[0].model, QWEN, "costliest first");
    assert!((qwen.busy_gpu_hours - 63.0 / 60.0).abs() < 1e-9, "{qwen:?}");
    assert!(
        (llama.busy_gpu_hours - 21.0 / 60.0).abs() < 1e-9,
        "{llama:?}"
    );
    assert!((qwen.share - 0.75).abs() < 1e-12);
    assert!((qwen.cost_usd - 9.0).abs() < 1e-9);
    assert!((llama.cost_usd - 3.0).abs() < 1e-9);

    // Each model's own rate: its cost over its tokens, an output token at twice an input's.
    assert_eq!(
        (qwen.calls, qwen.input_tokens, qwen.output_tokens),
        (40, 40_000, 8_000)
    );
    let qwen_rate = 9.0 / (40_000.0 + 2.0 * 8_000.0);
    assert!((qwen.input_per_token.unwrap() - qwen_rate).abs() < 1e-15);
    assert!((qwen.output_per_token.unwrap() - 2.0 * qwen_rate).abs() < 1e-15);
    let llama_rate = 3.0 / (15_000.0 + 2.0 * 3_000.0);
    assert!((llama.input_per_token.unwrap() - llama_rate).abs() < 1e-15);

    // The overlay prices each model at its own rate (to the price table's precision).
    let table = evald::price::PriceTable::from_json(&measured_overlay(&r).to_string()).unwrap();
    let (input, output) = table.lookup(LLAMA).unwrap().1.base_rates();
    assert!(
        (input / llama_rate - 1.0).abs() < 1e-12
            && (output / (2.0 * llama_rate) - 1.0).abs() < 1e-12,
        "{input} / {output} against {llama_rate}"
    );
    assert!(table.lookup(HOSTED).is_none());

    // What was measured: both GPUs, 70 minutes each, each the minute's last sample (not the
    // spike at :15), node-b's percentage as a fraction, node-a's engine share over its coarser
    // utilisation.
    assert_eq!(r.gpus_reported.len(), 2);
    for g in &r.gpus_reported {
        assert_eq!(g.gpu, "0", "{g:?}");
        assert!((g.reported_gpu_hours - 70.0 / 60.0).abs() < 1e-9, "{g:?}");
        // 30 × 0.8 + 20 × 0.4 + 10 × 1.0 + 10 × 0.5
        assert!((g.busy_gpu_hours - 47.0 / 60.0).abs() < 1e-9, "{g:?}");
    }
    assert_eq!(
        r.gpus_reported
            .iter()
            .map(|g| g.host.as_str())
            .collect::<Vec<_>>(),
        ["node-a", "node-b"]
    );
    assert!((r.busy_gpu_hours - 94.0 / 60.0).abs() < 1e-9);
    assert!((r.unattributed_gpu_hours - 10.0 / 60.0).abs() < 1e-9);
    assert!((r.coverage - 70.0 / 120.0).abs() < 1e-12);

    // The flat rate spreads the same bill by tokens instead: one rate for both. Qwen's tokens
    // took more of the GPUs' time each, so measured, it costs more than that and Llama less.
    let flat = evald::cost::gpu_rate(&store, &models, window, now, 2, 3.0, 2.0)
        .await
        .unwrap();
    assert!((flat.gpu_cost_usd - r.gpu_cost_usd).abs() < 1e-9);
    assert!((flat.input_per_token - 12.0 / (56_000.0 + 21_000.0)).abs() < 1e-15);
    assert!(llama_rate < flat.input_per_token && flat.input_per_token < qwen_rate);
}

#[tokio::test]
async fn a_call_counts_in_each_minute_it_is_in_flight_and_only_inside_the_window() {
    let dir = tempfile::tempdir().unwrap();
    let at = |minute: u64, sec: u64| (BASE + minute) * M + sec * S;
    let calls = vec![
        // Qwen: one call from 0:15 to 2:45, in flight 45 s, 60 s, then 45 s.
        call(1, QWEN, at(0, 15), at(2, 45), (100, 10)),
        // Llama: 15 s in each minute, and one call from before the window into its first 15 s.
        call(2, LLAMA, at(0, 40), at(0, 55), (100, 10)),
        call(3, LLAMA, at(1, 30), at(1, 45), (100, 10)),
        call(4, LLAMA, at(2, 0), at(2, 15), (100, 10)),
        call(5, LLAMA, at(0, 0) - 30 * S, at(0, 15), (100, 10)),
    ];
    let minutes: Vec<_> = (0..3).map(|m| (at(m, 0), [1.0, 0.0])).collect();
    let store = seed(dir.path(), &minutes, calls).await;
    let window = std::time::Duration::from_secs(180);
    let r = gpu_rate_measured(
        &store,
        &[QWEN.into(), LLAMA.into(), QWEN.into()],
        window,
        at(3, 0),
        2,
        6.0,
        1.0,
    )
    .await
    .unwrap();
    // Minute 0: Qwen 45 s, Llama 30 s; minute 1: 60 s and 15 s; minute 2: 45 s and 15 s. One GPU
    // busy throughout, the other idle.
    let qwen = 45.0 / 75.0 + 60.0 / 75.0 + 45.0 / 60.0;
    assert_eq!(r.models.len(), 2, "a model named twice is one model");
    assert!((model(&r, QWEN).busy_gpu_hours * 60.0 - qwen).abs() < 1e-9);
    assert!((model(&r, LLAMA).busy_gpu_hours * 60.0 - (3.0 - qwen)).abs() < 1e-9);
    // The call from before the window is in flight in it, but its tokens are not counted.
    assert_eq!(model(&r, LLAMA).calls, 3);
    let bill = 2.0 * 6.0 * 0.05;
    assert!((model(&r, QWEN).cost_usd - bill * qwen / 3.0).abs() < 1e-12);
    assert_eq!(r.unattributed_gpu_hours, 0.0);
}

#[tokio::test]
async fn it_says_why_when_there_is_nothing_to_measure() {
    let dir = tempfile::tempdir().unwrap();
    let at = |minute: u64, sec: u64| (BASE + minute) * M + sec * S;
    let window = std::time::Duration::from_secs(3600);
    let calls = vec![call(1, QWEN, at(0, 5), at(0, 35), (100, 10))];

    // No GPU metrics at all.
    let bare = Store::open(dir.path(), StoreConfig::default()).unwrap();
    bare.append(calls.clone()).await.unwrap();
    let err = gpu_rate_measured(&bare, &[QWEN.into()], window, at(60, 0), 1, 2.0, 1.0)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("no GPU busy time from DCGM"), "{err}");
    drop(bare);

    // GPU metrics, but the GPUs were idle while the model had calls in flight, and busy only
    // when it had none.
    let dir = tempfile::tempdir().unwrap();
    let store = seed(
        dir.path(),
        &[(at(0, 0), [0.0, 0.0]), (at(1, 0), [0.9, 0.9])],
        calls,
    )
    .await;
    let err = gpu_rate_measured(&store, &[QWEN.into()], window, at(60, 0), 1, 2.0, 1.0)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("no busy time while"), "{err}");
    let err = gpu_rate_measured(&store, &["nobody".into()], window, at(60, 0), 1, 2.0, 1.0)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("nobody"), "{err}");
}

#[tokio::test]
async fn evald_cost_gpu_rate_measured_prints_each_model_s_cost() {
    let dir = tempfile::tempdir().unwrap();
    let now_minute = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        / 60;
    drop(two_models(dir.path(), now_minute - 120).await);
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_evald"));
    for (k, _) in std::env::vars() {
        if k.starts_with("EVALD_") {
            cmd.env_remove(k);
        }
    }
    cmd.args([
        "cost",
        "gpu-rate",
        "--measured",
        "--gpu-hour-usd",
        "3",
        "--gpus",
        "2",
        "--model",
        QWEN,
        "--model",
        LLAMA,
        "--since",
        "3h",
        "--output-ratio",
        "2",
        "--data-dir",
    ])
    .arg(dir.path());
    let out = cmd.output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}{text}",
        String::from_utf8_lossy(&out.stderr)
    );
    let line = |start: &str| {
        text.lines()
            .find(|l| l.starts_with(start))
            .unwrap_or_else(|| panic!("a line for {start} in:\n{text}"))
            .to_string()
    };
    // 2 GPUs × $3/h × 3 h, split 3:1.
    assert!(line("  GPUs").contains("$18.00"), "{text}");
    assert!(line(QWEN).contains("75.0%") && line(QWEN).contains("$13.50"));
    assert!(line(LLAMA).contains("25.0%") && line(LLAMA).contains("$4.50"));
    assert!(line("TOTAL").contains("100.0%") && line("TOTAL").contains("$18.00"));
    assert!(line("node-a gpu 0").contains("1.17"), "70 minutes: {text}");
    // The calls of no listed model in minutes 60-69 are a tenth of the busy time.
    assert!(text.contains("of the busy time had none of these models' calls"));
    let overlay: serde_json::Value = serde_json::from_str(&text[text.rfind("\n{").unwrap()..])
        .unwrap_or_else(|e| panic!("{e}: the overlay at the end of:\n{text}"));
    assert!(overlay[QWEN]["input_cost_per_token"].as_f64().unwrap() > 0.0);
}

/// The window's first and last minutes count for the part of them inside it, in busy time and
/// in coverage, as the calls are clipped to the window too. A call that starts after the window
/// (a client's clock running ahead) counts in neither time nor tokens.
#[tokio::test]
async fn the_window_s_edge_minutes_count_for_the_part_inside_it() {
    let dir = tempfile::tempdir().unwrap();
    let at = |minute: u64, sec: u64| (BASE + minute) * M + sec * S;
    // The window: 0:30 to 2:30. Half of minute 0, all of minute 1, half of minute 2.
    let (cutoff, now) = (at(0, 30), at(2, 30));
    let calls = vec![
        call(1, QWEN, at(0, 10), at(0, 20), (5_000, 5_000)), // before the window
        call(2, QWEN, at(0, 31), at(0, 59), (100, 10)),
        call(3, QWEN, at(1, 0), at(1, 59), (100, 10)),
        call(4, QWEN, at(2, 0), at(2, 29), (100, 10)),
        call(5, QWEN, at(2, 40), at(2, 50), (9_000, 9_000)), // after it
    ];
    let minutes: Vec<_> = (0..3).map(|m| (at(m, 0), [1.0, 0.0])).collect();
    let store = seed(dir.path(), &minutes, calls).await;
    let window = std::time::Duration::from_nanos(now - cutoff);
    let r = gpu_rate_measured(&store, &[QWEN.into()], window, now, 2, 6.0, 1.0)
        .await
        .unwrap();
    // One GPU busy throughout: 0.5 + 1 + 0.5 busy GPU-minutes, not 3.
    assert!((r.busy_gpu_hours * 60.0 - 2.0).abs() < 1e-9, "{r:?}");
    assert!((r.coverage - 1.0).abs() < 1e-9, "{r:?}");
    let node_a = &r.gpus_reported[0];
    assert_eq!(node_a.host, "node-a");
    assert!(
        (node_a.busy_gpu_hours * 60.0 - 2.0).abs() < 1e-9,
        "{node_a:?}"
    );
    assert!(
        (node_a.reported_gpu_hours * 60.0 - 2.0).abs() < 1e-9,
        "{node_a:?}"
    );
    // The calls in the window, and their tokens: not the one before it, nor the one after.
    let qwen = model(&r, QWEN);
    assert_eq!(
        (qwen.calls, qwen.input_tokens, qwen.output_tokens),
        (3, 300, 30)
    );
    assert!((qwen.cost_usd - r.gpu_cost_usd).abs() < 1e-12);
    assert!((qwen.input_per_token.unwrap() - r.gpu_cost_usd / 330.0).abs() < 1e-15);
}
