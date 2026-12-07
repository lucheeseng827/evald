//! `evald backup` and `evald restore` (ROADMAP-0.6-1.0 §5.10), through the binary: a cold backup
//! with a checksum manifest, and a restore that checks it before writing anything and opens what
//! it put back. `ops/restore-drill.sh` drills the pair end to end on every push.

use std::path::Path;
use std::process::Output;

use evald::{DataType, Score, ScoreSource, ScoreTarget, Store, StoreConfig};
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};
use serde_json::Value;
use sha2::Digest;

/// A vLLM export at `time_ns`: a gauge, and a counter at `total`.
fn vllm_metrics(time_ns: u64, total: f64) -> ExportMetricsServiceRequest {
    use opentelemetry_proto::tonic::common::v1::{any_value, AnyValue, KeyValue};
    use opentelemetry_proto::tonic::metrics::v1::{
        metric::Data, number_data_point::Value as V, Gauge, Metric, NumberDataPoint,
        ResourceMetrics, ScopeMetrics, Sum,
    };
    let point = |v: f64| NumberDataPoint {
        time_unix_nano: time_ns,
        value: Some(V::AsDouble(v)),
        ..Default::default()
    };
    ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            resource: Some(opentelemetry_proto::tonic::resource::v1::Resource {
                attributes: vec![KeyValue {
                    key: "service.name".into(),
                    value: Some(AnyValue {
                        value: Some(any_value::Value::StringValue("vllm".into())),
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            scope_metrics: vec![ScopeMetrics {
                metrics: vec![
                    Metric {
                        name: "vllm:num_requests_running".into(),
                        data: Some(Data::Gauge(Gauge {
                            data_points: vec![point(1.0)],
                        })),
                        ..Default::default()
                    },
                    Metric {
                        name: "vllm:prompt_tokens_total".into(),
                        data: Some(Data::Sum(Sum {
                            data_points: vec![point(total)],
                            aggregation_temporality: 2,
                            is_monotonic: true,
                        })),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}

/// A store with spans in Parquet blocks and in the WAL, two scores, and two closed minutes of
/// the metrics store (three rows, and a checkpointed counter).
async fn seed(dir: &Path) {
    let store = Store::open(
        dir,
        StoreConfig {
            compact_interval: None,
            ..StoreConfig::default()
        },
    )
    .unwrap();
    let spans = |ids: std::ops::Range<u8>| {
        let spans = ids
            .map(|i| Span {
                trace_id: vec![i + 1; 16],
                span_id: vec![i + 1; 8],
                name: "chat".into(),
                start_time_unix_nano: 1_700_000_000_000_000_000 + u64::from(i),
                end_time_unix_nano: 1_700_000_000_500_000_000,
                ..Default::default()
            })
            .collect();
        evald::normalize::normalize_request(&ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans,
                    ..Default::default()
                }],
                ..Default::default()
            }],
        })
    };
    store.ingest_batch(spans(0..30), &[]).await.unwrap();
    store.seal_now().await.unwrap();
    store.compact_now().await.unwrap();
    // These stay in the WAL: a backup must carry them too.
    store.ingest_batch(spans(30..42), &[]).await.unwrap();
    let score = |id: &str, span: u8| Score {
        id: id.into(),
        target: ScoreTarget::Span(hex::encode([span; 8])),
        name: "quality".into(),
        num_value: Some(0.5),
        str_value: None,
        data_type: DataType::Numeric,
        source: ScoreSource::Api,
        comment: None,
        config_id: None,
        agg_stats: None,
        reviewer: None,
        ts_unix_nano: 1,
    };
    store.put_scores(&[score("a", 1), score("b", 40)]).unwrap();

    // Minute 0: the gauge, and the counter's baseline. Minute 1: the gauge, and an increase of 30.
    let metrics =
        evald::mstore::MetricsStore::open(dir, evald::mstore::MetricsConfig::default()).unwrap();
    let (m0, s) = (29_400_000 * 60_000_000_000u64, 1_000_000_000u64); // 2025-11-24 16:00 UTC
    metrics.ingest(&vllm_metrics(m0 + 10 * s, 100.0), m0 + 11 * s);
    metrics.ingest(&vllm_metrics(m0 + 70 * s, 130.0), m0 + 71 * s);
    metrics.close_due(m0 + 140 * s).unwrap();
}

/// `evald <args>`, with no `EVALD_*` variable from the shell, off the runtime's thread.
async fn evald(args: Vec<String>) -> Output {
    tokio::task::spawn_blocking(move || {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_evald"));
        for (k, _) in std::env::vars() {
            if k.starts_with("EVALD_") {
                cmd.env_remove(k);
            }
        }
        cmd.args(args).output().unwrap()
    })
    .await
    .unwrap()
}

fn args(a: &[&dyn AsRef<std::ffi::OsStr>]) -> Vec<String> {
    a.iter()
        .map(|x| x.as_ref().to_string_lossy().into_owned())
        .collect()
}

async fn backup(data: &Path, to: &Path) -> Output {
    evald(args(&[&"backup", &"--data-dir", &data, &"--to", &to])).await
}

async fn restore(from: &Path, data: &Path) -> Output {
    evald(args(&[&"restore", &"--from", &from, &"--data-dir", &data])).await
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

async fn count(data: &Path, table: &str) -> u64 {
    let out = evald(args(&[
        &"query",
        &format!("SELECT count(*) AS n FROM {table}"),
        &"--data-dir",
        &data,
    ]))
    .await;
    assert!(out.status.success(), "{}", stderr(&out));
    let rows: Value = serde_json::from_slice(&out.stdout).unwrap();
    rows[0]["n"].as_u64().unwrap()
}

#[tokio::test]
async fn a_backup_restores_every_span_score_and_metric_it_holds() {
    let dir = tempfile::tempdir().unwrap();
    let (data, copy, back) = (
        dir.path().join("data"),
        dir.path().join("backup"),
        dir.path().join("restored"),
    );
    seed(&data).await;
    let (spans, scores) = (count(&data, "spans").await, count(&data, "scores").await);
    assert_eq!((spans, scores), (42, 2));
    assert_eq!(count(&data, "metrics").await, 3);

    let out = backup(&data, &copy).await;
    assert!(out.status.success(), "{}", stderr(&out));
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(copy.join("evald-backup.json")).unwrap()).unwrap();
    assert_eq!(manifest["kind"], "evald.backup/v1");
    // A store this evald creates is the current format: 2, format 1 plus the metrics store.
    assert_eq!(manifest["format"], 2);
    let paths: Vec<&str> = manifest["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    for want in ["FORMAT", "index.redb", "scores.redb"] {
        assert!(paths.contains(&want), "{want} in {paths:?}");
    }
    assert!(paths.iter().any(|p| p.starts_with("wal/")), "{paths:?}");
    assert!(paths.iter().any(|p| p.starts_with("blocks/")), "{paths:?}");
    // The metrics store: its minute blocks, and the checkpoint its counters resume from.
    assert!(paths.contains(&"metrics/state.json"), "{paths:?}");
    assert!(
        paths
            .iter()
            .any(|p| p.starts_with("metrics/") && p.ends_with(".parquet")),
        "{paths:?}"
    );
    assert!(
        manifest["files"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["sha256"].as_str().unwrap().len() == 64),
        "every file has its checksum"
    );

    let out = restore(&copy, &back).await;
    assert!(out.status.success(), "{}", stderr(&out));
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains("42 span(s), 2 score(s) and 3 metric row(s)"),
        "{said}"
    );
    assert_eq!(count(&back, "spans").await, 42);
    assert_eq!(count(&back, "scores").await, 2);
    assert_eq!(count(&back, "metrics").await, 3);
    assert_eq!(
        std::fs::read(back.join("metrics/state.json")).unwrap(),
        std::fs::read(data.join("metrics/state.json")).unwrap(),
        "the counters resume where they were"
    );
    // The backup is left as it was, and still restores.
    let again = dir.path().join("again");
    assert!(restore(&copy, &again).await.status.success());
}

#[tokio::test]
async fn a_store_a_running_evald_holds_is_not_backed_up() {
    let dir = tempfile::tempdir().unwrap();
    let (data, copy) = (dir.path().join("data"), dir.path().join("backup"));
    seed(&data).await;
    // Held, as `serve` holds it.
    let held = Store::open(
        &data,
        StoreConfig {
            compact_interval: None,
            ..StoreConfig::default()
        },
    )
    .unwrap();
    let out = backup(&data, &copy).await;
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("a running evald holds the store"),
        "{}",
        stderr(&out)
    );
    assert!(!copy.join("evald-backup.json").exists());
    drop(held);
}

#[tokio::test]
async fn what_backup_and_restore_refuse() {
    let dir = tempfile::tempdir().unwrap();
    let (data, copy) = (dir.path().join("data"), dir.path().join("backup"));
    seed(&data).await;

    // Nothing to back up; a target that holds something.
    let out = backup(&dir.path().join("nothing"), &copy).await;
    assert!(
        stderr(&out).contains("holds no evald store"),
        "{}",
        stderr(&out)
    );
    let busy = dir.path().join("busy");
    std::fs::create_dir_all(&busy).unwrap();
    std::fs::write(busy.join("x"), b"x").unwrap();
    assert!(stderr(&backup(&data, &busy).await).contains("is not empty"));
    assert!(backup(&data, &copy).await.status.success());

    // A restore over anything, refused, and the target left as it was.
    let out = restore(&copy, &busy).await;
    assert!(stderr(&out).contains("is not empty"), "{}", stderr(&out));
    assert_eq!(std::fs::read_dir(&busy).unwrap().count(), 1);

    // A backup that changed since it was taken: refused before anything is written.
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(copy.join("evald-backup.json")).unwrap()).unwrap();
    let block = manifest["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap().to_string())
        .find(|p| p.starts_with("blocks/"))
        .unwrap();
    let wal = manifest["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap().to_string())
        .find(|p| p.starts_with("wal/"))
        .unwrap();
    let damage = |what: &str, f: &dyn Fn(&Path)| {
        let bad = dir.path().join(format!("bad-{what}"));
        copy_dir(&copy, &bad);
        f(&bad);
        bad
    };
    for (what, bad, says) in [
        (
            "a flipped byte",
            damage("flip", &|b| {
                let p = b.join(&block);
                let mut bytes = std::fs::read(&p).unwrap();
                bytes[10] ^= 0xff;
                std::fs::write(&p, bytes).unwrap();
            }),
            format!("{block}: its checksum does not match"),
        ),
        (
            "a WAL segment left out",
            damage("wal", &|b| std::fs::remove_file(b.join(&wal)).unwrap()),
            format!("{wal}: "),
        ),
        (
            "a file it does not name",
            damage("extra", &|b| {
                std::fs::write(b.join("blocks/stray.parquet"), b"x").unwrap()
            }),
            "blocks/stray.parquet: not in the manifest".to_string(),
        ),
        (
            "no manifest",
            damage("unfinished", &|b| {
                std::fs::remove_file(b.join("evald-backup.json")).unwrap()
            }),
            "not an evald backup, or one that did not finish".to_string(),
        ),
    ] {
        let target = dir.path().join(format!("target-{what}"));
        let out = restore(&bad, &target).await;
        assert!(!out.status.success(), "{what}");
        assert!(stderr(&out).contains(&says), "{what}: {}", stderr(&out));
        assert!(!target.exists(), "{what}: nothing written");
    }

    // A crafted manifest that names a file outside the backup, with its true size and
    // checksum: it must not be read, nor written outside the target. Unchecked, `../x` read
    // `x` beside the backup and wrote it beside the target, in `deep/`.
    let payload = b"not the store's".to_vec();
    let outside = dir.path().join("x");
    std::fs::write(&outside, &payload).unwrap();
    let entry = |path: &str| {
        serde_json::json!({
            "path": path,
            "bytes": payload.len(),
            "sha256": hex::encode(sha2::Sha256::digest(&payload)),
        })
    };
    let first = manifest["files"][0]["path"].as_str().unwrap().to_string();
    for (what, extra, says) in [
        (
            "dotdot",
            entry("../x"),
            "\"../x\": not a path inside the backup".to_string(),
        ),
        (
            "absolute",
            entry(&outside.to_string_lossy()),
            "not a path inside the backup".to_string(),
        ),
        (
            "twice",
            manifest["files"][0].clone(),
            format!("{first:?}: named twice"),
        ),
    ] {
        let bad = damage(&format!("crafted-{what}"), &|b| {
            let mut m = manifest.clone();
            m["files"].as_array_mut().unwrap().push(extra.clone());
            std::fs::write(b.join("evald-backup.json"), m.to_string()).unwrap();
        });
        let target = dir.path().join("deep").join(format!("target-{what}"));
        let out = restore(&bad, &target).await;
        assert!(!out.status.success(), "{what}");
        assert!(stderr(&out).contains(&says), "{what}: {}", stderr(&out));
        assert!(!target.exists(), "{what}: nothing written");
        assert!(
            !dir.path().join("deep/x").exists(),
            "{what}: nothing written outside"
        );
        assert_eq!(
            std::fs::read(&outside).unwrap(),
            payload,
            "{what}: left as it was"
        );
    }

    // A backup inside the store it backs up would be part of every later backup.
    let out = backup(&data, &data.join("bk")).await;
    assert!(
        stderr(&out).contains("is inside --data-dir"),
        "{}",
        stderr(&out)
    );
    assert!(!data.join("bk").exists(), "nothing left in the store");
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), dest).unwrap();
        }
    }
}
