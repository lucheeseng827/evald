//! Per-run judge budgets and `eval run --resume` (ROADMAP 5.8), through the real binary against
//! a fake judge on loopback: a run its budget stops, or a failed call ends, records why and how
//! far it got, scores nothing, and resumes from the judge cache, calling only what is left.
#![cfg(feature = "judge")]

use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::Value as Json_;

const ITEMS: [&str; 5] = ["out-a", "out-b", "out-c", "out-d", "out-e"];

/// The fake judge: the item of every chat call it gets, in order, an item it refuses (401) and
/// an item it answers with no score while either is set, and, when `vary` is set, a different
/// score on every call (as a repeat run's judge might give). Each answer reports 40 input and 6
/// output tokens.
#[derive(Clone, Default)]
struct Judge {
    called: Arc<Mutex<Vec<String>>>,
    refuse: Arc<Mutex<Option<&'static str>>>,
    junk: Arc<Mutex<Option<&'static str>>>,
    vary: Arc<AtomicBool>,
    /// The model name the judge says answered, instead of the one asked for.
    answer_as: Arc<Mutex<Option<&'static str>>>,
}

impl Judge {
    fn called(&self) -> Vec<String> {
        self.called.lock().unwrap().clone()
    }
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
                |State(j): State<Judge>, Json(body): Json<Json_>| async move {
                    let text = body.to_string();
                    let item = ITEMS.into_iter().find(|k| text.contains(k)).unwrap_or("?");
                    let n = {
                        let mut called = j.called.lock().unwrap();
                        called.push(item.to_string());
                        called.len()
                    };
                    if *j.refuse.lock().unwrap() == Some(item) {
                        return (StatusCode::UNAUTHORIZED, "no").into_response();
                    }
                    let content = if *j.junk.lock().unwrap() == Some(item) {
                        "I would rather not say.".to_string()
                    } else {
                        let score = if j.vary.load(Ordering::SeqCst) {
                            (n % 9) as f64 / 10.0 + 0.1
                        } else {
                            0.9
                        };
                        format!("{{\"score\": {score}, \"reasoning\": \"call {n}\"}}")
                    };
                    let model = match *j.answer_as.lock().unwrap() {
                        Some(m) => Json_::String(m.to_string()),
                        None => body["model"].clone(),
                    };
                    Json(serde_json::json!({
                        "model": model,
                        "choices": [{"message": {"content": content}}],
                        "usage": {"prompt_tokens": 40, "completion_tokens": 6}
                    }))
                    .into_response()
                },
            ),
        )
        .with_state(judge);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// An eval of the five items with one judge on `base`, one call at a time, and `budget` (YAML
/// lines under `budget:`, or none).
fn eval_dir(dir: &Path, base: &str, budget: &str) -> PathBuf {
    let data: String = ITEMS
        .iter()
        .map(|o| format!("{{\"id\":\"{o}\",\"output\":\"{o}\"}}\n"))
        .collect();
    std::fs::write(dir.join("data.jsonl"), data).unwrap();
    let budget = if budget.is_empty() {
        String::new()
    } else {
        format!("budget:\n{budget}")
    };
    let cfg = dir.join("eval.yaml");
    std::fs::write(
        &cfg,
        format!(
            "name: budgeted\ndataset: ./data.jsonl\nendpoints:\n  - name: box\n    api: \
             openai-chat\n    base_url: {base}/v1/\n    max_in_flight: 1\n    retries: 0\n\
             judges:\n  - rail: toxicity\n    endpoint: box\n    model: judge-model\n{budget}"
        ),
    )
    .unwrap();
    cfg
}

/// `evald <args> --data-dir <data>` with no `EVALD_*` variable from the shell, on a blocking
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

async fn eval_run(cfg: &Path, data: &Path, extra: &[&str]) -> Output {
    let mut args = vec![
        "eval".to_string(),
        "run".into(),
        "--config".into(),
        cfg.display().to_string(),
    ];
    args.extend(extra.iter().map(|s| s.to_string()));
    evald(args, data).await
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The run id a stopped run names: `eval run <id> stopped…` / `…failed`.
fn stopped_run_id(out: &Output) -> String {
    let err = stderr(out);
    let at = err
        .find("eval run ")
        .unwrap_or_else(|| panic!("no run id in {err}"));
    err[at + "eval run ".len()..]
        .split_whitespace()
        .next()
        .unwrap()
        .to_string()
}

async fn query(data: &Path, sql: &str) -> Vec<Json_> {
    let out = evald(vec!["query".into(), sql.into()], data).await;
    assert!(out.status.success(), "{}", stderr(&out));
    serde_json::from_slice(&out.stdout).unwrap()
}

/// A text score's JSON, by score name and run.
async fn record(data: &Path, name: &str, run: &str) -> Vec<Json_> {
    query(
        data,
        &format!(
            "SELECT str_value FROM scores WHERE name = '{name}' AND target_id = '{run}' \
             ORDER BY id"
        ),
    )
    .await
    .iter()
    .map(|r| serde_json::from_str(r["str_value"].as_str().unwrap()).unwrap())
    .collect()
}

#[tokio::test]
async fn a_budget_stops_the_run_and_a_resume_with_more_finishes_it() {
    let judge = Judge::default();
    let base = serve(judge.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = eval_dir(dir.path(), &base, "  max_calls: 2\n");
    let data = dir.path().join("store");

    // The budget lets two calls through; the run stops cleanly, stores none of its scores, and says how
    // to continue.
    let out = eval_run(&cfg, &data, &[]).await;
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(
        err.contains("stopped at its budget")
            && err.contains("max_calls (2) is reached")
            && err.contains("judge_toxicity scored 2 of 5 item(s)")
            && err.contains("--resume"),
        "{err}"
    );
    assert_eq!(judge.called(), ["out-a", "out-b"]);
    let run = stopped_run_id(&out);

    let stop = &record(&data, "evald.run.stop", &run).await[0];
    assert_eq!(stop["status"], "stopped");
    assert_eq!(stop["stop"], 1);
    assert_eq!(stop["spent"]["calls"], 2);
    assert_eq!(stop["budget"]["max_calls"], 2);
    assert_eq!(stop["judges"][0]["judged"], "0-1");
    // Its calls are recorded: two judge spans and two requests in the egress ledger.
    let spans = query(
        &data,
        "SELECT service_name, COUNT(*) AS n FROM spans GROUP BY service_name ORDER BY 1",
    )
    .await;
    assert_eq!(
        spans,
        [
            serde_json::json!({"service_name": "evald.egress", "n": 3}),
            serde_json::json!({"service_name": "evald.judge", "n": 2}),
        ],
        "two calls and the model list"
    );
    // Its scores were not stored, and `eval compare` says why.
    assert!(record(&data, "evald.run.manifest", &run).await.is_empty());
    let cmp = evald(
        vec!["eval".into(), "compare".into(), run.clone(), run.clone()],
        &data,
    )
    .await;
    assert!(
        stderr(&cmp).contains("stopped before it was scored"),
        "{}",
        stderr(&cmp)
    );

    // The budget is the run's: resumed at the same one, it stops before any call.
    let again = eval_run(&cfg, &data, &["--resume", &run]).await;
    assert_eq!(again.status.code(), Some(2), "{}", stderr(&again));
    assert!(stderr(&again).contains("max_calls (2) is reached"));
    assert_eq!(judge.called().len(), 2, "no call past the budget");
    assert_eq!(record(&data, "evald.run.stop", &run).await.len(), 2);

    // With more, it finishes: the two scored items from the cache, the other three called.
    let done = eval_run(&cfg, &data, &["--resume", &run, "--max-calls", "10"]).await;
    assert_eq!(done.status.code(), Some(0), "{}", stderr(&done));
    assert_eq!(
        judge.called(),
        ["out-a", "out-b", "out-c", "out-d", "out-e"]
    );
    let manifest = &record(&data, "evald.run.manifest", &run).await[0];
    assert_eq!(manifest["run_id"], run.as_str());
    assert_eq!(manifest["spent"]["calls"], 5);
    assert_eq!(manifest["budget"]["max_calls"], 10);
    assert_eq!(manifest["stops"].as_array().unwrap().len(), 2);
    assert_eq!(manifest["judges"][0]["calls"], 3);
    assert_eq!(manifest["judges"][0]["cached"], 2);
    let agg = query(
        &data,
        &format!(
            "SELECT num_value FROM scores WHERE name = 'judge_toxicity' AND id = \
             '{run}:agg:judge_toxicity'"
        ),
    )
    .await;
    assert_eq!(agg.len(), 1, "{agg:?}");
    // One judge span per call over the run, none reused by the resume.
    let ids = query(
        &data,
        "SELECT COUNT(DISTINCT span_id) AS n FROM spans WHERE service_name = 'evald.judge'",
    )
    .await;
    assert_eq!(ids[0]["n"], 5);

    // A finished run is not resumed.
    let twice = eval_run(&cfg, &data, &["--resume", &run, "--max-calls", "10"]).await;
    assert_eq!(twice.status.code(), Some(2));
    assert!(stderr(&twice).contains("finished"), "{}", stderr(&twice));
}

#[tokio::test]
async fn a_failed_run_resumes_once_the_endpoint_answers() {
    let judge = Judge::default();
    *judge.refuse.lock().unwrap() = Some("out-c");
    let base = serve(judge.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = eval_dir(dir.path(), &base, "");
    let data = dir.path().join("store");

    let out = eval_run(&cfg, &data, &[]).await;
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(
        err.contains("failed") && err.contains("401") && err.contains("--resume"),
        "{err}"
    );
    assert_eq!(judge.called(), ["out-a", "out-b", "out-c"]);
    let run = stopped_run_id(&out);
    let stop = &record(&data, "evald.run.stop", &run).await[0];
    assert_eq!(stop["status"], "failed");
    assert_eq!(stop["judges"][0]["judged"], "0-1");
    assert_eq!(stop["spent"]["calls"], 3, "the failed call was sent");

    // A dataset that changed is not resumed: the record names items by their place.
    let data_file = dir.path().join("data.jsonl");
    let original = std::fs::read_to_string(&data_file).unwrap();
    let mut lines: Vec<&str> = original.lines().collect();
    lines.swap(0, 4);
    std::fs::write(&data_file, lines.join("\n") + "\n").unwrap();
    let moved = eval_run(&cfg, &data, &["--resume", &run]).await;
    assert_eq!(moved.status.code(), Some(2));
    assert!(
        stderr(&moved).contains("not the one run"),
        "{}",
        stderr(&moved)
    );
    std::fs::write(&data_file, original).unwrap();

    *judge.refuse.lock().unwrap() = None;
    let done = eval_run(&cfg, &data, &["--resume", &run]).await;
    assert_eq!(done.status.code(), Some(0), "{}", stderr(&done));
    assert_eq!(
        judge.called(),
        ["out-a", "out-b", "out-c", "out-c", "out-d", "out-e"]
    );
    let manifest = &record(&data, "evald.run.manifest", &run).await[0];
    assert_eq!(manifest["spent"]["calls"], 6);
    assert_eq!(manifest["stops"][0]["status"], "failed");
}

#[tokio::test]
async fn a_resumed_no_cache_run_is_answered_only_by_its_own_scores() {
    let judge = Judge::default();
    let base = serve(judge.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = eval_dir(dir.path(), &base, "");
    let data = dir.path().join("store");

    // An earlier run leaves every item in the cache.
    let first = eval_run(&cfg, &data, &[]).await;
    assert_eq!(first.status.code(), Some(0), "{}", stderr(&first));
    assert_eq!(judge.called().len(), 5);

    // A repeat run (for stability) stops after two calls...
    let out = eval_run(&cfg, &data, &["--no-cache", "--max-calls", "2"]).await;
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    let run = stopped_run_id(&out);
    assert_eq!(
        record(&data, "evald.run.stop", &run).await[0]["fresh"],
        true
    );

    // ...and resumed, it calls the three it had not: the earlier run's scores are not its own.
    let done = eval_run(&cfg, &data, &["--resume", &run, "--max-calls", "5"]).await;
    assert_eq!(done.status.code(), Some(0), "{}", stderr(&done));
    assert_eq!(
        &judge.called()[5..],
        ["out-a", "out-b", "out-c", "out-d", "out-e"]
    );
    let manifest = &record(&data, "evald.run.manifest", &run).await[0];
    assert_eq!(
        manifest["judges"][0]["cached"], 2,
        "its own two, from the cache"
    );

    // --no-cache does not go with --resume: the run resumes as it started.
    let both = eval_run(&cfg, &data, &["--resume", &run, "--no-cache"]).await;
    assert_eq!(both.status.code(), Some(2));
}

#[tokio::test]
async fn a_cost_cap_is_priced_by_the_price_table_and_refused_without_a_price() {
    let judge = Judge::default();
    let base = serve(judge.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("store");

    // `judge-model` has no price: a cost cap cannot be checked, so nothing is called.
    let cfg = eval_dir(dir.path(), &base, "  max_cost_usd: 1.0\n");
    let out = eval_run(&cfg, &data, &[]).await;
    assert_eq!(out.status.code(), Some(2));
    assert!(
        stderr(&out).contains("has no price") && stderr(&out).contains("max_calls"),
        "{}",
        stderr(&out)
    );
    assert!(judge.called().is_empty());

    // Priced at $1 per 1K tokens each way: a call is 40 + 6 tokens, $0.046.
    let prices = dir.path().join("prices.json");
    std::fs::write(
        &prices,
        r#"{"judge-model": {"input_cost_per_token": 0.001, "output_cost_per_token": 0.001}}"#,
    )
    .unwrap();
    let price_table = prices.display().to_string();
    let cfg = eval_dir(dir.path(), &base, "  max_cost_usd: 0.2\n");
    let out = eval_run(&cfg, &data, &["--price-table", &price_table]).await;
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(
        err.contains("max_cost_usd ($0.2000) would be passed"),
        "{err}"
    );
    let run = stopped_run_id(&out);
    let stop = &record(&data, "evald.run.stop", &run).await[0];
    let calls = stop["spent"]["calls"].as_u64().unwrap();
    let cost = stop["spent"]["cost_usd"].as_f64().unwrap();
    assert!((1..5).contains(&calls), "{stop}");
    assert!(cost <= 0.2, "never past the cap: {stop}");
    assert!(
        (cost - calls as f64 * 0.046).abs() < 1e-9,
        "each call priced by its reported tokens: {stop}"
    );
    // What the budget counted is what `evald cost` reads off the run's judge spans.
    let spans = query(
        &data,
        "SELECT SUM(cost_usd) AS usd FROM spans WHERE service_name = 'evald.judge'",
    )
    .await;
    assert!(
        (spans[0]["usd"].as_f64().unwrap() - cost).abs() < 1e-9,
        "{spans:?} vs {cost}"
    );
}

#[tokio::test]
async fn a_resumed_no_cache_run_is_not_served_an_answer_another_run_wrote_since() {
    let judge = Judge::default();
    judge.vary.store(true, Ordering::SeqCst);
    let base = serve(judge.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = eval_dir(dir.path(), &base, "");
    let data = dir.path().join("store");

    // A repeat run stops after two items...
    let out = eval_run(&cfg, &data, &["--no-cache", "--max-calls", "2"]).await;
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    let run = stopped_run_id(&out);
    // ...and another repeat run judges every item, writing its own answers over the cache's.
    let other = eval_run(&cfg, &data, &["--no-cache"]).await;
    assert_eq!(other.status.code(), Some(0), "{}", stderr(&other));
    assert_eq!(judge.called().len(), 7);

    // Resumed, the first run's two answers are no longer in the cache: they are asked again,
    // never taken from the other run.
    let done = eval_run(&cfg, &data, &["--resume", &run, "--max-calls", "10"]).await;
    assert_eq!(done.status.code(), Some(0), "{}", stderr(&done));
    assert_eq!(&judge.called()[7..], ITEMS);
    let manifest = &record(&data, "evald.run.manifest", &run).await[0];
    assert_eq!(manifest["judges"][0]["cached"], 0);
    assert_eq!(manifest["judges"][0]["calls"], 5);
}

#[tokio::test]
async fn a_reply_with_no_score_is_restored_as_it_was_not_asked_again() {
    let judge = Judge::default();
    *judge.junk.lock().unwrap() = Some("out-b");
    let base = serve(judge.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = eval_dir(dir.path(), &base, "  max_calls: 3\n");
    let data = dir.path().join("store");

    let out = eval_run(&cfg, &data, &[]).await;
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    let run = stopped_run_id(&out);
    let stop = &record(&data, "evald.run.stop", &run).await[0];
    assert_eq!(stop["judges"][0]["judged"], "0-2");
    let kept: Vec<&str> = stop["judges"][0]["kept"]
        .as_str()
        .unwrap()
        .split(',')
        .collect();
    assert_eq!(kept.len(), 3);
    assert_eq!(kept[1], "-", "the unreadable reply is kept as such: {stop}");

    // The judge would answer now; the run keeps the failed score it had, with no call.
    *judge.junk.lock().unwrap() = None;
    let done = eval_run(&cfg, &data, &["--resume", &run, "--max-calls", "10"]).await;
    assert_eq!(done.status.code(), Some(0), "{}", stderr(&done));
    assert_eq!(judge.called(), ITEMS);
    let items = query(
        &data,
        &format!("SELECT str_value FROM scores WHERE id = '{run}:items:judge_toxicity'"),
    )
    .await;
    let values: Json_ = serde_json::from_str(items[0]["str_value"].as_str().unwrap()).unwrap();
    assert_eq!(
        values["items"][1],
        serde_json::json!(["out-b", 0.0]),
        "{values}"
    );
}

#[tokio::test]
async fn a_resumed_run_keeps_the_budget_it_was_started_with() {
    let judge = Judge::default();
    let base = serve(judge.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    // No budget in the config: the cap is the flag the run was started with.
    let cfg = eval_dir(dir.path(), &base, "");
    let data = dir.path().join("store");
    let out = eval_run(&cfg, &data, &["--max-calls", "2"]).await;
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    let run = stopped_run_id(&out);

    // Resumed with no flag, it is still capped at 2.
    let again = eval_run(&cfg, &data, &["--resume", &run]).await;
    assert_eq!(again.status.code(), Some(2), "{}", stderr(&again));
    assert!(
        stderr(&again).contains("max_calls (2) is reached"),
        "{}",
        stderr(&again)
    );
    assert_eq!(judge.called().len(), 2);
    // A flag raises it.
    let done = eval_run(&cfg, &data, &["--resume", &run, "--max-calls", "5"]).await;
    assert_eq!(done.status.code(), Some(0), "{}", stderr(&done));
    assert_eq!(judge.called().len(), 5);
}

#[tokio::test]
async fn a_replay_its_judges_stop_keeps_its_own_calls() {
    let judge = Judge::default();
    let base = serve(judge.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = eval_dir(dir.path(), &base, "  max_calls: 0\n");
    // A replay sends each item's input to the endpoint; then the judges, at a budget of none.
    let data_file: String = ITEMS
        .iter()
        .map(|o| format!("{{\"id\":\"{o}\",\"input\":\"say {o}\",\"output\":\"{o}\"}}\n"))
        .collect();
    std::fs::write(dir.path().join("data.jsonl"), data_file).unwrap();
    let data = dir.path().join("store");
    let out = evald(
        vec![
            "replay".into(),
            "--config".into(),
            cfg.display().to_string(),
            "--endpoint".into(),
            "box".into(),
            "--model".into(),
            "judge-model".into(),
        ],
        &data,
    )
    .await;
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("max_calls (0) is reached"),
        "{}",
        stderr(&out)
    );
    assert_eq!(
        judge.called().len(),
        5,
        "the five replayed items, no judge call"
    );
    // The five replayed calls are in the store: their spans, and the egress ledger.
    let spans = query(
        &data,
        "SELECT service_name, COUNT(*) AS n FROM spans WHERE service_name IN \
         ('evald.replay', 'evald.egress') GROUP BY service_name ORDER BY 1",
    )
    .await;
    let n = |service: &str| {
        spans
            .iter()
            .find(|r| r["service_name"] == service)
            .map_or(0, |r| r["n"].as_u64().unwrap())
    };
    assert_eq!(n("evald.replay"), 5, "{spans:?}");
    assert!(n("evald.egress") >= 5, "{spans:?}");
}

#[tokio::test]
async fn a_run_s_spend_is_what_its_judge_spans_cost_whatever_name_the_judge_answers_as() {
    let judge = Judge::default();
    // A self-hosted judge answers under its weights' name, which no price table knows.
    *judge.answer_as.lock().unwrap() = Some("srv-weights-a7");
    let base = serve(judge.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("store");
    let prices = dir.path().join("prices.json");
    std::fs::write(
        &prices,
        r#"{"judge-model": {"input_cost_per_token": 0.001, "output_cost_per_token": 0.001}}"#,
    )
    .unwrap();
    let cfg = eval_dir(dir.path(), &base, "  max_cost_usd: 10\n");
    let price_table = prices.display().to_string();
    let out = eval_run(&cfg, &data, &["--price-table", &price_table]).await;
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));

    // The run's spend, and its judge spans' cost: both priced by the model it asked for.
    let run_cost = query(
        &data,
        "SELECT str_value FROM scores WHERE name = 'evald.run.manifest'",
    )
    .await;
    let manifest: Json_ = serde_json::from_str(run_cost[0]["str_value"].as_str().unwrap()).unwrap();
    let spent = manifest["spent"]["cost_usd"].as_f64().unwrap();
    assert!((spent - 5.0 * 0.046).abs() < 1e-9, "{manifest}");
    let spans = query(
        &data,
        "SELECT COUNT(cost_usd) AS priced, SUM(cost_usd) AS usd FROM spans \
         WHERE service_name = 'evald.judge'",
    )
    .await;
    assert_eq!(spans[0]["priced"], 5, "{spans:?}");
    assert!(
        (spans[0]["usd"].as_f64().unwrap() - spent).abs() < 1e-9,
        "{spans:?} vs {spent}"
    );
}
