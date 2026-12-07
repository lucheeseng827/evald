//! The `rubric` judge rail (ROADMAP 5.8): several criteria scored in one call, through the real
//! binary against a fake OpenAI-compatible judge that records each request.
#![cfg(feature = "judge")]

use std::path::Path;
use std::process::Output;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::Value;

/// The fake judge: every chat request's body, and one fixed rubric answer.
#[derive(Clone, Default)]
struct Judge {
    bodies: Arc<Mutex<Vec<Value>>>,
}

async fn serve(judge: Judge) -> String {
    let app = Router::new()
        .route(
            "/v1/models",
            get(|| async { Json(serde_json::json!({"data": [{"id": "judge-model"}]})) }),
        )
        .route(
            "/v1/chat/completions",
            post(
                |State(j): State<Judge>, Json(body): Json<Value>| async move {
                    j.bodies.lock().unwrap().push(body.clone());
                    let answer = serde_json::json!({
                        "accuracy": {"score": 0.9, "reasoning": "the facts are right"},
                        "tone": {"score": 0.3, "reasoning": "curt"}
                    });
                    Json(serde_json::json!({
                        "model": body["model"],
                        "choices": [{"message": {"content": answer.to_string()}}],
                        "usage": {"prompt_tokens": 80, "completion_tokens": 30}
                    }))
                },
            ),
        )
        .with_state(judge);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// `evald <args> --data-dir <data>`, with no `EVALD_*` variable from the shell, on a blocking
/// thread (the fake judge runs on this test's runtime).
async fn evald(args: Vec<String>, data: &Path) -> Output {
    let data = data.to_path_buf();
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

async fn query(data: &Path, sql: &str) -> Vec<Value> {
    let out = evald(vec!["query".into(), sql.into()], data).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[tokio::test]
async fn a_rubric_judge_scores_each_criterion_in_one_call_and_each_gates() {
    let judge = Judge::default();
    let base = serve(judge.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("data.jsonl"),
        "{\"id\":\"a\",\"input\":\"refund?\",\"output\":\"No.\"}\n\
         {\"id\":\"b\",\"input\":\"hours?\",\"output\":\"9-5.\"}\n",
    )
    .unwrap();
    let cfg = dir.path().join("eval.yaml");
    std::fs::write(
        &cfg,
        format!(
            "name: support\ndataset: ./data.jsonl\nendpoints:\n  - name: box\n    api: \
             openai-chat\n    base_url: {base}/v1/\njudges:\n  - rail: rubric\n    endpoint: box\n    \
             model: judge-model\n    rubric:\n      - name: accuracy\n        criteria: The facts \
             are correct.\n      - name: tone\n        criteria: Warm and polite.\nthresholds:\n  \
             judge_rubric.accuracy: 0.8\n  judge_rubric.tone: 0.5\n"
        ),
    )
    .unwrap();
    let data = dir.path().join("store");
    let out = evald(
        vec![
            "eval".into(),
            "run".into(),
            "--config".into(),
            cfg.display().to_string(),
        ],
        &data,
    )
    .await;
    let stdout = String::from_utf8_lossy(&out.stdout);
    // The tone criterion misses its threshold: the gate fails on it alone.
    assert_eq!(
        out.status.code(),
        Some(1),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for name in [
        "judge_rubric.accuracy",
        "judge_rubric.tone",
        "judge_rubric ",
    ] {
        assert!(stdout.contains(name), "{name} in\n{stdout}");
    }

    // One call per item, each asking for every criterion by schema.
    let bodies = judge.bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    let schema = &bodies[0]["response_format"]["json_schema"]["schema"];
    assert_eq!(schema["required"], serde_json::json!(["accuracy", "tone"]));
    assert_eq!(schema["additionalProperties"], false);

    // Each criterion is stored as an evaluator of its own, and the judge's name is their mean.
    let aggs = query(
        &data,
        "SELECT name, num_value FROM scores WHERE name LIKE 'judge_rubric%' AND id LIKE \
         '%:agg:%' ORDER BY name",
    )
    .await;
    let got: Vec<(String, f64)> = aggs
        .iter()
        .map(|r| {
            (
                r["name"].as_str().unwrap().to_string(),
                r["num_value"].as_f64().unwrap(),
            )
        })
        .collect();
    assert_eq!(got.len(), 3, "{got:?}");
    let mean = |n: &str| got.iter().find(|(name, _)| name == n).unwrap().1;
    assert!((mean("judge_rubric.accuracy") - 0.9).abs() < 1e-9);
    assert!((mean("judge_rubric.tone") - 0.3).abs() < 1e-9);
    assert!((mean("judge_rubric") - 0.6).abs() < 1e-9);

    // The manifest names the criteria; a rerun is answered by the cache.
    let manifest = query(
        &data,
        "SELECT str_value FROM scores WHERE name = 'evald.run.manifest'",
    )
    .await;
    let m: Value = serde_json::from_str(manifest[0]["str_value"].as_str().unwrap()).unwrap();
    assert_eq!(
        m["judges"][0]["rubric"],
        serde_json::json!(["accuracy", "tone"])
    );
    let again = evald(
        vec![
            "eval".into(),
            "run".into(),
            "--config".into(),
            cfg.display().to_string(),
        ],
        &data,
    )
    .await;
    assert_eq!(again.status.code(), Some(1));
    assert_eq!(judge.bodies.lock().unwrap().len(), 2, "both items cached");
}

#[tokio::test]
async fn a_criterion_name_shares_the_evaluator_name_space() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("data.jsonl"), "{\"output\":\"x\"}\n").unwrap();
    let cfg = dir.path().join("eval.yaml");
    // A judge named like another judge's criterion would write two evaluators of one name.
    std::fs::write(
        &cfg,
        "dataset: ./data.jsonl\njudges:\n  - rail: rubric\n    name: q\n    provider: openai\n    \
         model: m\n    rubric:\n      - name: tone\n        criteria: Polite.\n  - rail: toxicity\n    \
         name: q.tone\n    provider: openai\n    model: m\n",
    )
    .unwrap();
    let out = evald(
        vec![
            "eval".into(),
            "run".into(),
            "--config".into(),
            cfg.display().to_string(),
        ],
        &dir.path().join("store"),
    )
    .await;
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("duplicate evaluator name \"q.tone\""), "{err}");
}

#[tokio::test]
async fn eval_calibrate_takes_a_criterion_as_its_judge() {
    let base = serve(Judge::default()).await;
    let dir = tempfile::tempdir().unwrap();
    // Items with a trace, so each criterion's per-item score is stored on it.
    std::fs::write(
        dir.path().join("data.jsonl"),
        "{\"id\":\"a\",\"input\":\"refund?\",\"output\":\"No.\",\"trace_id\":\"t-a\"}\n\
         {\"id\":\"b\",\"input\":\"hours?\",\"output\":\"9-5.\",\"trace_id\":\"t-b\"}\n\
         {\"id\":\"c\",\"input\":\"where?\",\"output\":\"Here.\",\"trace_id\":\"t-c\"}\n",
    )
    .unwrap();
    let cfg = dir.path().join("eval.yaml");
    std::fs::write(
        &cfg,
        format!(
            "name: support\ndataset: ./data.jsonl\nendpoints:\n  - name: box\n    api: \
             openai-chat\n    base_url: {base}/v1/\njudges:\n  - rail: rubric\n    endpoint: box\n    \
             model: judge-model\n    rubric:\n      - name: accuracy\n        criteria: The facts \
             are correct.\n      - name: tone\n        criteria: Warm and polite.\n"
        ),
    )
    .unwrap();
    let data = dir.path().join("store");
    let out = evald(
        vec![
            "eval".into(),
            "run".into(),
            "--config".into(),
            cfg.display().to_string(),
        ],
        &data,
    )
    .await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // A person's tone labels on the same traces.
    {
        let store = evald::Store::open(
            &data,
            evald::StoreConfig {
                compact_interval: None,
                ..evald::StoreConfig::default()
            },
        )
        .unwrap();
        let label = |trace: &str, v: f64| evald::Score {
            id: format!("human-{trace}"),
            target: evald::ScoreTarget::Trace(trace.into()),
            name: "tone".into(),
            num_value: Some(v),
            str_value: None,
            data_type: evald::DataType::Numeric,
            source: evald::ScoreSource::Human,
            comment: None,
            config_id: None,
            agg_stats: None,
            reviewer: Some("ana".into()),
            ts_unix_nano: 1,
        };
        store
            .put_scores(&[label("t-a", 0.3), label("t-b", 0.2), label("t-c", 0.4)])
            .unwrap();
    }
    let out = evald(
        vec![
            "eval".into(),
            "calibrate".into(),
            "--judge".into(),
            "judge_rubric.tone".into(),
            "--human".into(),
            "tone".into(),
        ],
        &data,
    )
    .await;
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{said}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(said.contains("judge `judge_rubric.tone` vs tone"), "{said}");
    assert!(said.contains("paired observations : 3"), "{said}");
}
