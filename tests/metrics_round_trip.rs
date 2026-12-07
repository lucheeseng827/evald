//! ROADMAP-0.7 S7.4: a format-1 data-dir migrates, and backup, restore and export round-trip the
//! metrics. Each step is the CLI an operator runs, in the order they run them: `evald migrate` on
//! a 0.6 store, a minute of vLLM's metrics into it, `evald backup`, `evald restore` onto a new
//! directory, and `evald export` from the restored one.

use std::fs;
use std::path::{Path, PathBuf};

use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{any_value, AnyValue, KeyValue};
use opentelemetry_proto::tonic::metrics::v1::{
    metric, number_data_point, Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics,
};
use opentelemetry_proto::tonic::resource::v1::Resource;

use evald::{Store, StoreConfig};

const M: u64 = 60_000_000_000;
const S: u64 = 1_000_000_000;

fn copy_tree(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let to = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &to);
        } else {
            fs::copy(entry.path(), &to).unwrap();
        }
    }
}

fn evald(args: &[&str], dirs: &[&Path]) -> String {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_evald"));
    for (k, _) in std::env::vars() {
        if k.starts_with("EVALD_") || k.starts_with("AWS_") {
            cmd.env_remove(k);
        }
    }
    cmd.args(args);
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "evald {args:?} {dirs:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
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

/// vLLM's three serving gauges at `time_ns`, as the Collector sends them.
fn vllm(time_ns: u64, kv_cache: f64) -> ExportMetricsServiceRequest {
    let labels = || vec![kv("model_name", "Qwen2.5-7B-Instruct"), kv("engine", "0")];
    let gauge = |name: &str, value: f64| Metric {
        name: name.into(),
        data: Some(metric::Data::Gauge(Gauge {
            data_points: vec![NumberDataPoint {
                attributes: labels(),
                time_unix_nano: time_ns,
                value: Some(number_data_point::Value::AsDouble(value)),
                ..Default::default()
            }],
        })),
        ..Default::default()
    };
    ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            resource: Some(Resource {
                attributes: vec![
                    kv("service.name", "vllm"),
                    kv("service.instance.id", "vllm:8000"),
                ],
                ..Default::default()
            }),
            scope_metrics: vec![ScopeMetrics {
                metrics: vec![
                    gauge("vllm:kv_cache_usage_perc", kv_cache),
                    gauge("vllm:num_requests_running", 8.0),
                    gauge("vllm:num_requests_waiting", 1.0),
                ],
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}

fn metric_rows(data: &Path) -> (i64, i64) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let store = Store::open(
            data,
            StoreConfig {
                compact_interval: None,
                ..StoreConfig::default()
            },
        )
        .unwrap();
        let n = |sql: &str| {
            let store = &store;
            let sql = sql.to_string();
            async move {
                evald::sql::query(store, &sql, 1).await.unwrap().rows[0]["n"]
                    .as_i64()
                    .unwrap()
            }
        };
        (
            n("SELECT count(*) AS n FROM metrics").await,
            n("SELECT count(*) AS n FROM spans").await,
        )
    })
}

#[test]
fn a_format_1_store_migrates_and_its_metrics_survive_backup_restore_and_export() {
    let tmp = tempfile::tempdir().unwrap();
    let path = |p: &str| -> PathBuf { tmp.path().join(p) };
    let (data, backup, restored, archive) = (
        path("data"),
        path("backup"),
        path("restored"),
        path("archive"),
    );
    let s = |p: &Path| p.display().to_string();

    // A 0.6 store: format 1, no metrics/.
    copy_tree(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/format-v1"),
        &data,
    );
    assert!(!data.join("metrics").exists());
    evald(&["migrate", "--data-dir", &s(&data)], &[&data]);
    assert!(data.join("metrics").is_dir(), "migrate adds metrics/");

    // Two minutes of vLLM's gauges into the migrated store: six rows once they close.
    let minute = 29_400_000u64;
    let ms = evald::mstore::MetricsStore::open(
        &data,
        evald::mstore::MetricsConfig {
            retention: None,
            ..evald::mstore::MetricsConfig::default()
        },
    )
    .unwrap();
    for (i, kv_cache) in [0.25, 0.75].into_iter().enumerate() {
        let t = (minute + i as u64) * M + 10 * S;
        let r = ms.ingest(&vllm(t, kv_cache), t + S);
        assert_eq!(r.rejected(), 0, "{r:?}");
    }
    ms.close_due((minute + 2) * M + 15 * S).unwrap();
    drop(ms);
    let (metrics, spans) = metric_rows(&data);
    assert_eq!(
        (metrics, spans),
        (6, 5),
        "the fixture's five spans, and six rows"
    );

    evald(
        &["backup", "--data-dir", &s(&data), "--to", &s(&backup)],
        &[&data, &backup],
    );
    let said = evald(
        &[
            "restore",
            "--from",
            &s(&backup),
            "--data-dir",
            &s(&restored),
        ],
        &[&backup, &restored],
    );
    assert!(said.contains("and 6 metric row(s)"), "{said}");
    assert_eq!(metric_rows(&restored), (6, 5));
    assert_eq!(
        fs::read(data.join("metrics/state.json")).unwrap(),
        fs::read(restored.join("metrics/state.json")).unwrap(),
        "the checkpoint comes back as it was"
    );

    let report: serde_json::Value = serde_json::from_str(&evald(
        &[
            "export",
            "--data-dir",
            &s(&restored),
            "--to",
            &format!("file://{}", archive.display()),
            "--grace-secs",
            "0",
            "--json",
        ],
        &[&restored, &archive],
    ))
    .unwrap();
    assert_eq!(report["metrics"]["total_rows"], 6, "{report}");
    assert_eq!(
        report["total_rows"], 4,
        "the cold tier's spans; the fifth is in the WAL"
    );
    let dt = archive.join("metrics/dt=2025-11-24");
    let exported: u64 = fs::read_dir(&dt)
        .unwrap()
        .map(|e| {
            evald::mstore::merge::read_footer(&e.unwrap().path())
                .unwrap()
                .rows
        })
        .sum();
    assert_eq!(exported, 6, "every metric row in the archive once");
}
