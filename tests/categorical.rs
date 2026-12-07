//! The `categorical` judge rail (ROADMAP 5.7 step 1): each item labelled with one of the
//! judge's categories, stored as a categorical score, through the real binary against a fake
//! OpenAI-compatible judge that records each request and answers by what it was shown.
#![cfg(feature = "judge")]

mod common;

use std::path::Path;
use std::process::Output;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::Value;

/// The fake judge: every chat request's body. It answers `tool_failed` for an item about a
/// refund, `gave_up` for one about opening hours, and `timeout` (not a category) for anything
/// else.
#[derive(Clone, Default)]
struct Judge {
    bodies: Arc<Mutex<Vec<Value>>>,
}

fn user_message(body: &Value) -> String {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "user")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string()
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
                    let user = user_message(&body).to_lowercase();
                    let category = if user.contains("refund") {
                        "tool_failed"
                    } else if user.contains("hours") {
                        "gave_up"
                    } else {
                        "timeout"
                    };
                    let answer = serde_json::json!({
                        "category": category,
                        "reasoning": format!("looks like {category}")
                    });
                    Json(serde_json::json!({
                        "model": body["model"],
                        "choices": [{"message": {"content": answer.to_string()}}],
                        "usage": {"prompt_tokens": 80, "completion_tokens": 12}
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

async fn eval_run(cfg: &Path, data: &Path) -> Output {
    evald(
        vec![
            "eval".into(),
            "run".into(),
            "--config".into(),
            cfg.display().to_string(),
        ],
        data,
    )
    .await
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

/// A categorical judge named `failure`, its three categories, on endpoint `box` at `base`.
fn judge_yaml(base: &str) -> String {
    format!(
        "endpoints:\n  - name: box\n    api: openai-chat\n    base_url: {base}/v1/\njudges:\n  \
         - rail: categorical\n    name: failure\n    endpoint: box\n    model: judge-model\n    \
         criteria: Why did this answer fail?\n    categories:\n      - name: tool_failed\n        \
         description: A tool call the answer needed failed.\n      - name: gave_up\n        \
         description: The agent stopped before answering.\n      - name: other\n        \
         description: None of the above.\n"
    )
}

#[tokio::test]
async fn failing_items_are_labelled_and_a_group_by_counts_the_labels() {
    let judge = Judge::default();
    let base = serve(judge.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    // Three failing answers, each on a trace: two refunds, one about opening hours, and one the
    // judge answers outside its categories.
    std::fs::write(
        dir.path().join("failing.jsonl"),
        "{\"id\":\"a\",\"input\":\"refund order 1\",\"output\":\"Sorry.\",\"trace_id\":\"t-a\"}\n\
         {\"id\":\"b\",\"input\":\"refund order 2\",\"output\":\"Error.\",\"trace_id\":\"t-b\"}\n\
         {\"id\":\"c\",\"input\":\"opening hours?\",\"output\":\"...\",\"trace_id\":\"t-c\"}\n\
         {\"id\":\"d\",\"input\":\"weather?\",\"output\":\"?\",\"trace_id\":\"t-d\"}\n",
    )
    .unwrap();
    let cfg = dir.path().join("eval.yaml");
    std::fs::write(
        &cfg,
        format!(
            "name: failures\ndataset: ./failing.jsonl\n{}",
            judge_yaml(&base)
        ),
    )
    .unwrap();
    let data = dir.path().join("store");
    let out = eval_run(&cfg, &data).await;
    let stdout = String::from_utf8_lossy(&out.stdout);
    // A categorical judge never gates, even with an item it could not label.
    assert!(
        out.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The report counts the items per label, under the judge's row.
    let has = |words: &str| {
        stdout
            .lines()
            .any(|l| l.split_whitespace().collect::<Vec<_>>().join(" ") == words)
    };
    assert!(has("tool_failed 2"), "{stdout}");
    assert!(has("gave_up 1"), "{stdout}");
    assert!(
        has("(unlabelled) 1 (answered outside the categories)"),
        "{stdout}"
    );

    // One call per item, the answer held to the names by schema.
    let bodies = judge.bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 4);
    let schema = &bodies[0]["response_format"]["json_schema"]["schema"];
    assert_eq!(
        schema["properties"]["category"]["enum"],
        serde_json::json!(["tool_failed", "gave_up", "other"])
    );
    let user = user_message(&bodies[0]);
    assert!(
        user.contains("WHAT TO LABEL:\nWhy did this answer fail?"),
        "{user}"
    );

    // Each label is a categorical score on its trace: what is failing, and how often.
    let rows = query(
        &data,
        "SELECT str_value AS label, COUNT(*) AS n FROM scores WHERE name = 'failure' AND \
         data_type = 'categorical' GROUP BY str_value ORDER BY n DESC",
    )
    .await;
    assert_eq!(
        rows,
        [
            serde_json::json!({"label": "tool_failed", "n": 2}),
            serde_json::json!({"label": "gave_up", "n": 1}),
        ]
    );
    let labelled = query(
        &data,
        "SELECT target_type, target_id, num_value, comment FROM scores WHERE name = 'failure' \
         AND target_id = 't-c'",
    )
    .await;
    assert_eq!(labelled.len(), 1, "{labelled:?}");
    assert_eq!(labelled[0]["target_type"], "trace");
    assert!(labelled[0]["num_value"].is_null());
    assert_eq!(labelled[0]["comment"], "looks like gave_up");

    // The run's aggregate counts the labels and is not a mean `eval compare` would read.
    let agg = query(
        &data,
        "SELECT num_value, str_value FROM scores WHERE name = 'failure' AND id LIKE '%:agg:%'",
    )
    .await;
    assert_eq!(agg.len(), 1);
    assert!(agg[0]["num_value"].is_null());
    let counts: Value = serde_json::from_str(agg[0]["str_value"].as_str().unwrap()).unwrap();
    assert_eq!(
        counts,
        serde_json::json!({"labels": {"gave_up": 1, "tool_failed": 2}, "unlabelled": 1})
    );

    // The manifest names the labels; a rerun is the cache's, but for the item it could not
    // label, which is asked again.
    let manifest = query(
        &data,
        "SELECT str_value FROM scores WHERE name = 'evald.run.manifest'",
    )
    .await;
    let m: Value = serde_json::from_str(manifest[0]["str_value"].as_str().unwrap()).unwrap();
    assert_eq!(
        m["judges"][0]["categories"],
        serde_json::json!(["tool_failed", "gave_up", "other"])
    );
    let again = eval_run(&cfg, &data).await;
    assert!(again.status.success());
    assert_eq!(judge.bodies.lock().unwrap().len(), 5);
}

#[tokio::test]
async fn a_threshold_on_a_categorical_judge_is_refused_before_any_call() {
    let judge = Judge::default();
    let base = serve(judge.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("d.jsonl"), "{\"output\":\"x\"}\n").unwrap();
    let cfg = dir.path().join("eval.yaml");
    std::fs::write(
        &cfg,
        format!(
            "dataset: ./d.jsonl\n{}thresholds:\n  failure: 0.5\n",
            judge_yaml(&base)
        ),
    )
    .unwrap();
    let out = eval_run(&cfg, &dir.path().join("store")).await;
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("a categorical judge labels items"), "{err}");
    assert!(judge.bodies.lock().unwrap().is_empty());
}

/// OTLP-JSON, one request per span, of agent session `s1`: asked to refund order 42, it looks
/// the order up, its refund call fails, and it answers "Your refund is done."
fn refund_session() -> Vec<String> {
    let attr = |k: &str, v: &str| {
        format!(
            r#"{{"key":"{k}","value":{{"stringValue":{}}}}}"#,
            Value::String(v.into())
        )
    };
    let span = |seq: u64, attrs: Vec<String>, error: bool| {
        format!(
            r#"{{"resourceSpans":[{{"scopeSpans":[{{"spans":[{{"traceId":"{:032x}","spanId":"{seq:016x}","name":"s","kind":1,"startTimeUnixNano":"{}","endTimeUnixNano":"{}","attributes":[{}]{}}}]}}]}}]}}"#,
            7u64,
            1_700_000_000_000_000_000u64 + seq * 1_000_000_000,
            1_700_000_000_000_000_000u64 + seq * 1_000_000_000 + 1,
            attrs.join(","),
            if error { r#","status":{"code":2}"# } else { "" },
        )
    };
    let session = |kind: &str| {
        vec![
            attr("openinference.span.kind", kind),
            attr("session.id", "s1"),
        ]
    };
    let llm = |input: &str, output: &str| {
        let mut a = session("LLM");
        a.extend([attr("input.value", input), attr("output.value", output)]);
        a
    };
    let tool = |name: &str| {
        let mut a = session("TOOL");
        a.extend([
            attr("tool.name", name),
            attr("gen_ai.tool.call.arguments", r#"{"id":42}"#),
        ]);
        a
    };
    vec![
        span(1, llm("Refund order 42", "Looking it up."), false),
        span(2, tool("lookup_order"), false),
        span(3, tool("refund"), true),
        span(4, llm("tool results", "Your refund is done."), false),
    ]
}

/// Backfill: a stored session named by an item is labelled on what it did (its goal, its steps
/// with the failure marked, its final answer), and the label lands on the session.
#[tokio::test]
async fn a_stored_session_is_labelled_on_what_it_did() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("store");
    std::fs::create_dir_all(&data).unwrap();
    {
        let mut server = common::Server::start(
            env!("CARGO_BIN_EXE_evald"),
            &data,
            dir.path().join("serve.log"),
            1_000_000,
            3600,
        )
        .unwrap();
        for body in refund_session() {
            assert_eq!(common::post_span(server.port, &body), Some(200));
        }
        server.kill9();
    }

    let judge = Judge::default();
    let base = serve(judge.clone()).await;
    std::fs::write(
        dir.path().join("sessions.jsonl"),
        "{\"session_id\":\"s1\"}\n",
    )
    .unwrap();
    let cfg = dir.path().join("eval.yaml");
    std::fs::write(
        &cfg,
        format!("dataset: ./sessions.jsonl\n{}", judge_yaml(&base)),
    )
    .unwrap();
    let out = eval_run(&cfg, &data).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let sent = judge.bodies.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "one session, one call");
    let user = user_message(&sent[0]);
    assert!(user.contains("GOAL:\nRefund order 42\n"), "{user}");
    assert!(
        user.contains("1. lookup_order({\"id\":42})\n2. refund({\"id\":42}) -> FAILED\n"),
        "{user}"
    );
    assert!(
        user.ends_with("FINAL ANSWER:\nYour refund is done."),
        "{user}"
    );

    let rows = query(
        &data,
        "SELECT target_type, target_id, data_type, str_value FROM scores WHERE name = 'failure' \
         AND target_type <> 'run'",
    )
    .await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["target_type"], "session");
    assert_eq!(rows[0]["target_id"], "s1");
    assert_eq!(rows[0]["data_type"], "categorical");
    assert_eq!(rows[0]["str_value"], "tool_failed");
}
