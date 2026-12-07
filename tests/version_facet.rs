//! Versions from spans (ROADMAP-0.6-1.0 §5.9): the app's `service.version`, a prompt's version or
//! any attribute becomes a facet that `evald cost` and `evald eval compare` group by, with no SDK
//! and no prompt registry. Through the binary, over a store written as ingest writes it.

use std::path::Path;
use std::process::Output;

use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::{any_value::Value, AnyValue, KeyValue};
use opentelemetry_proto::tonic::resource::v1::Resource;
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};
use serde_json::{json, Value as Json};

use evald::{DataType, Score, ScoreSource, ScoreTarget, Store, StoreConfig};

fn kv(k: &str, v: &str) -> KeyValue {
    KeyValue {
        key: k.into(),
        value: Some(AnyValue {
            value: Some(Value::StringValue(v.into())),
        }),
        ..Default::default()
    }
}

fn kv_f(k: &str, v: f64) -> KeyValue {
    KeyValue {
        key: k.into(),
        value: Some(AnyValue {
            value: Some(Value::DoubleValue(v)),
        }),
        ..Default::default()
    }
}

/// A model call costing `usd`, in trace `trace`, with `extra` attributes of its own.
fn call(trace: u8, id: u8, usd: f64, extra: Vec<KeyValue>) -> Span {
    let mut attributes = vec![
        kv("gen_ai.operation.name", "chat"),
        kv("gen_ai.request.model", "m"),
        kv_f("gen_ai.usage.cost", usd),
    ];
    attributes.extend(extra);
    Span {
        trace_id: vec![trace; 16],
        span_id: vec![id; 8],
        name: "chat m".into(),
        start_time_unix_nano: 1_700_000_000_000_000_000 + u64::from(id),
        end_time_unix_nano: 1_700_000_000_500_000_000,
        attributes,
        ..Default::default()
    }
}

/// One resource's spans: `version` as its `service.version`, or none.
fn resource(version: Option<&str>, spans: Vec<Span>) -> ResourceSpans {
    let mut attributes = vec![kv("service.name", "shop-bot")];
    if let Some(v) = version {
        attributes.push(kv("service.version", v));
    }
    ResourceSpans {
        resource: Some(Resource {
            attributes,
            ..Default::default()
        }),
        scope_spans: vec![ScopeSpans {
            spans,
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn hex(byte: u8, len: usize) -> String {
    format!("{byte:02x}").repeat(len)
}

fn score(id: &str, target: ScoreTarget, name: &str, v: f64) -> Score {
    Score {
        id: id.into(),
        target,
        name: name.into(),
        num_value: Some(v),
        str_value: None,
        data_type: DataType::Numeric,
        source: ScoreSource::Eval,
        comment: None,
        config_id: None,
        agg_stats: None,
        reviewer: None,
        ts_unix_nano: 1,
    }
}

/// Version 1.4.0 serves traces 0x01–0x03 at $0.01 a call; 1.5.0 serves 0x04–0x06 at $0.02. Trace
/// 0x07 has a span of each version. One span has no version, and one says its own.
///
/// Scores: `helpfulness` on each call (1.4.0: 0.9, 0.8, 0.85; 1.5.0: 0.5, 0.4, 0.45),
/// `user_feedback` on traces (1.4.0: 1, 1; 1.5.0: 0, 1; the mixed trace: 0), `resolved` on a
/// session of each, and two eval runs' `helpfulness` (one from before runs wrote a manifest),
/// which is not traffic.
async fn seed(dir: &Path) {
    let canary = |id| call(0x03, id, 0.01, vec![kv("deploy.ring", "canary")]);
    let req = ExportTraceServiceRequest {
        resource_spans: vec![
            resource(
                Some("1.4.0"),
                vec![
                    call(0x01, 0x11, 0.01, vec![kv("session.id", "s-old")]),
                    call(
                        0x02,
                        0x12,
                        0.01,
                        vec![kv("llm.prompt_template.version", "p3")],
                    ),
                    canary(0x13),
                    call(0x07, 0x17, 0.01, vec![]),
                    // The span's own attribute wins over its resource's.
                    call(0x08, 0x18, 0.05, vec![kv("service.version", "9.9.9")]),
                ],
            ),
            resource(
                Some("1.5.0"),
                vec![
                    call(0x04, 0x14, 0.02, vec![kv("session.id", "s-new")]),
                    call(0x05, 0x15, 0.02, vec![kv("gen_ai.prompt.version", "p4")]),
                    call(0x06, 0x16, 0.02, vec![kv("deploy.ring", "stable")]),
                    call(0x07, 0x27, 0.02, vec![]),
                ],
            ),
            resource(None, vec![call(0x09, 0x19, 0.04, vec![])]),
        ],
    };
    let store = Store::open(
        dir,
        StoreConfig {
            compact_interval: None,
            ..StoreConfig::default()
        },
    )
    .unwrap();
    store
        .ingest_batch(evald::normalize::normalize_request(&req), &[])
        .await
        .unwrap();
    let span = |id: u8| ScoreTarget::Span(hex(id, 8));
    let trace = |id: u8| ScoreTarget::Trace(hex(id, 16));
    let mut scores = vec![];
    for (i, (id, v)) in [
        (0x11, 0.9),
        (0x12, 0.8),
        (0x13, 0.85),
        (0x14, 0.5),
        (0x15, 0.4),
        (0x16, 0.45),
    ]
    .into_iter()
    .enumerate()
    {
        scores.push(score(&format!("h{i}"), span(id), "helpfulness", v));
    }
    for (i, (id, v)) in [
        (0x01, 1.0),
        (0x02, 1.0),
        (0x04, 0.0),
        (0x05, 1.0),
        (0x07, 0.0),
    ]
    .into_iter()
    .enumerate()
    {
        scores.push(score(&format!("f{i}"), trace(id), "user_feedback", v));
    }
    scores.push(score(
        "r-old",
        ScoreTarget::Session("s-old".into()),
        "resolved",
        1.0,
    ));
    scores.push(score(
        "r-new",
        ScoreTarget::Session("s-new".into()),
        "resolved",
        0.0,
    ));
    scores.push(score(
        "run1:agg:helpfulness",
        ScoreTarget::Run("run1".into()),
        "helpfulness",
        0.1,
    ));
    // An eval run's item score attaches to its item's span, but is the run's, not traffic's.
    scores.push(Score {
        config_id: Some("run1".into()),
        ..score("run1:helpfulness:0", span(0x14), "helpfulness", 0.0)
    });
    scores.push(Score {
        num_value: None,
        str_value: Some("{}".into()),
        data_type: DataType::Categorical,
        ..score(
            "run1:manifest",
            ScoreTarget::Run("run1".into()),
            "evald.run.manifest",
            0.0,
        )
    });
    // So is the item score of a run from before runs wrote a manifest: its aggregate says it is
    // a run's.
    scores.push(score(
        "run0:agg:helpfulness",
        ScoreTarget::Run("run0".into()),
        "helpfulness",
        0.2,
    ));
    scores.push(Score {
        config_id: Some("run0".into()),
        ..score("run0:helpfulness:0", span(0x11), "helpfulness", 0.0)
    });
    store.put_scores(&scores).unwrap();
}

/// `evald <args> --data-dir <data>`, with no `EVALD_*` variable from the shell, off the
/// runtime's thread.
async fn evald(args: &[&str], data: &Path) -> Output {
    let (args, data): (Vec<String>, _) = (
        args.iter().map(|a| a.to_string()).collect(),
        data.to_path_buf(),
    );
    tokio::task::spawn_blocking(move || {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_evald"));
        for (k, _) in std::env::vars() {
            if k.starts_with("EVALD_") {
                cmd.env_remove(k);
            }
        }
        cmd.args(args).arg("--data-dir").arg(data).output().unwrap()
    })
    .await
    .unwrap()
}

fn json_of(out: &Output) -> Json {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "{e}: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

/// `{attribution: [spans, cost_usd]}` of an `evald cost --json` report.
fn by_group(doc: &Json) -> Vec<(String, u64, f64)> {
    let mut rows: Vec<(String, u64, f64)> = doc["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            let cost = r["cost_usd"].as_f64().unwrap();
            (
                r["attribution"].as_str().unwrap().to_string(),
                r["spans"].as_u64().unwrap(),
                (cost * 1000.0).round() / 1000.0,
            )
        })
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    rows
}

#[tokio::test]
async fn cost_splits_spend_by_the_app_s_version_the_prompt_s_or_any_attribute() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path()).await;

    let out = evald(&["cost", "--by", "version", "--json"], dir.path()).await;
    assert!(out.status.success(), "{out:?}");
    let doc = json_of(&out);
    assert_eq!(doc["by"], "version");
    assert_eq!(
        by_group(&doc),
        vec![
            ("(untagged)".into(), 1, 0.04),
            ("1.4.0".into(), 4, 0.04),
            ("1.5.0".into(), 4, 0.08),
            ("9.9.9".into(), 1, 0.05),
        ]
    );

    let out = evald(&["cost", "--by", "prompt_version", "--json"], dir.path()).await;
    let groups = by_group(&json_of(&out));
    assert!(groups.contains(&("p3".into(), 1, 0.01)), "{groups:?}");
    assert!(groups.contains(&("p4".into(), 1, 0.02)), "{groups:?}");

    let out = evald(&["cost", "--by", "attr:deploy.ring", "--json"], dir.path()).await;
    let groups = by_group(&json_of(&out));
    assert!(groups.contains(&("canary".into(), 1, 0.01)), "{groups:?}");
    assert!(groups.contains(&("stable".into(), 1, 0.02)), "{groups:?}");

    let out = evald(&["cost", "--by", "release"], dir.path()).await;
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("attr:<key>"),
        "the error names the facets: {out:?}"
    );
}

#[tokio::test]
async fn compare_by_version_tests_each_evaluator_on_each_version_s_traffic() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path()).await;

    let out = evald(
        &[
            "eval",
            "compare",
            "--by",
            "version",
            "1.4.0",
            "1.5.0",
            "--fail-on-regression",
            "--tolerance",
            "0.05",
            "--json",
        ],
        dir.path(),
    )
    .await;
    assert_eq!(out.status.code(), Some(1), "helpfulness fell: {out:?}");
    let doc = json_of(&out);
    assert_eq!(doc["by"], "version");
    let schema: Json = serde_json::from_str(evald::report::SCHEMA).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    assert!(validator.is_valid(&doc), "the report fits report-v1: {doc}");
    assert_eq!(
        (doc["run_a"].as_str(), doc["run_b"].as_str()),
        (Some("1.4.0"), Some("1.5.0"))
    );
    let row = |name: &str| {
        doc["evaluators"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == name)
            .unwrap_or_else(|| panic!("no {name} in {doc}"))
            .clone()
    };

    // Span scores: three a side, the eval runs' item scores and aggregates left out (one run has
    // no manifest).
    let h = row("helpfulness");
    assert!((h["a"].as_f64().unwrap() - 0.85).abs() < 1e-9, "{h}");
    assert!((h["b"].as_f64().unwrap() - 0.45).abs() < 1e-9, "{h}");
    assert_eq!((h["n_a"].as_u64(), h["n_b"].as_u64()), (Some(3), Some(3)));
    assert_eq!(h["test"], "welch");
    assert!(h["p_value"].as_f64().unwrap() < 0.01, "{h}");
    assert_eq!(h["regressed"], true);

    // Trace scores: the trace with a span of each version is on neither side.
    let f = row("user_feedback");
    assert_eq!((f["a"].as_f64(), f["b"].as_f64()), (Some(1.0), Some(0.5)));
    assert_eq!((f["n_a"].as_u64(), f["n_b"].as_u64()), (Some(2), Some(2)));

    // Session scores: one a side, so no test.
    let r = row("resolved");
    assert_eq!((r["a"].as_f64(), r["b"].as_f64()), (Some(1.0), Some(0.0)));
    assert_eq!(r["p_value"], Json::Null);

    // The other way round, nothing fell.
    let out = evald(
        &[
            "eval",
            "compare",
            "--by",
            "version",
            "1.5.0",
            "1.4.0",
            "--fail-on-regression",
            "--tolerance",
            "0.05",
        ],
        dir.path(),
    )
    .await;
    assert!(out.status.success(), "{out:?}");
    let table = String::from_utf8_lossy(&out.stdout);
    assert!(table.contains("A: version = 1.5.0"), "{table}");
}

#[tokio::test]
async fn compare_by_any_attribute_and_what_it_refuses() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path()).await;

    let out = evald(
        &[
            "eval",
            "compare",
            "--by",
            "attr:deploy.ring",
            "canary",
            "stable",
            "--json",
        ],
        dir.path(),
    )
    .await;
    assert!(out.status.success(), "{out:?}");
    let doc = json_of(&out);
    assert_eq!(doc["by"], "attr:deploy.ring");
    // One scored call a side: the means and the drop, but no test.
    let h = &doc["evaluators"][0];
    assert_eq!(h["name"], "helpfulness");
    assert!((h["delta"].as_f64().unwrap() + 0.4).abs() < 1e-9, "{h}");
    assert_eq!((h["n_a"].as_u64(), h["n_b"].as_u64()), (Some(1), Some(1)));
    assert_eq!((&h["test"], &h["p_value"]), (&json!("welch"), &Json::Null));

    // A version no scored traffic ran: said, with how many spans carry it.
    let out = evald(
        &["eval", "compare", "--by", "version", "1.4.0", "9.9.9"],
        dir.path(),
    )
    .await;
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("version is \"9.9.9\" (1 span(s) carry it)"),
        "{err}"
    );

    // Two runs of the same items is what these need.
    for flag in [
        &["--non-inferior", "--margin", "0.1"][..],
        &["--same-dataset"],
    ] {
        let mut args = vec!["eval", "compare", "--by", "version", "1.4.0", "1.5.0"];
        args.extend_from_slice(flag);
        let out = evald(&args, dir.path()).await;
        assert_eq!(out.status.code(), Some(2), "{flag:?}: {out:?}");
    }
    let out = evald(&["eval", "compare", "--by", "build", "a", "b"], dir.path()).await;
    assert!(!out.status.success());
}
