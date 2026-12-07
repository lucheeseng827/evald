//! `--json` on the report commands (ROADMAP 5.6): an agent or a script reads the numbers a
//! table shows without parsing the table. Each report runs through the real binary on a seeded
//! store; its whole stdout must parse as one JSON document, and its numbers must be the
//! table's.
#![cfg(unix)]

use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value as Json;

const BIN: &str = env!("CARGO_BIN_EXE_evald");

/// The binary with no `EVALD_*` variable from the shell.
fn evald(args: &[&str], data: &Path) -> Output {
    let mut cmd = Command::new(BIN);
    for (key, _) in std::env::vars() {
        if key.starts_with("EVALD_") {
            cmd.env_remove(key);
        }
    }
    cmd.args(args).arg("--data-dir").arg(data).output().unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The command's stdout as one JSON document, the command having succeeded.
fn json(args: &[&str], data: &Path) -> Json {
    let out = evald(args, data);
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(&stdout(&out))
        .unwrap_or_else(|e| panic!("{args:?}: {e}\n{}", stdout(&out)))
}

fn demo(dir: &Path) -> std::path::PathBuf {
    let data = dir.join("demo");
    let out = evald(&["demo"], &data);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    data
}

#[test]
fn cost_json_is_the_table_s_rows_and_the_true_total() {
    let dir = tempfile::tempdir().unwrap();
    let data = demo(dir.path());
    let doc = json(&["cost", "--json"], &data);
    assert_eq!(doc["by"], "model");
    assert_eq!(doc["repriced_under"], Json::Null);
    let rows = doc["rows"].as_array().unwrap();
    let sonnet = rows
        .iter()
        .find(|r| r["attribution"] == "claude-sonnet-5")
        .unwrap_or_else(|| panic!("{doc}"));
    assert_eq!(sonnet["spans"], 2);
    assert_eq!(sonnet["missing_cost"], 0);
    assert!(sonnet["cost_usd"].as_f64().unwrap() > 0.0);
    // Spans with no model have no cost: `null`, never 0, with every span counted as missing.
    let untagged = rows
        .iter()
        .find(|r| r["attribution"] == "(untagged)")
        .unwrap();
    assert_eq!(untagged["cost_usd"], Json::Null);
    assert_eq!(untagged["missing_cost"], untagged["spans"]);
    // The total covers every span, and the counts are numbers, not strings.
    let spans: i64 = rows.iter().map(|r| r["spans"].as_i64().unwrap()).sum();
    assert_eq!(doc["total"]["spans"], spans);
    assert_eq!(doc["total"]["groups"], rows.len());

    // The table says the same.
    let table = stdout(&evald(&["cost"], &data));
    let line = table
        .lines()
        .find(|l| l.starts_with("claude-sonnet-5"))
        .unwrap();
    let cost = format!("${:.4}", sonnet["cost_usd"].as_f64().unwrap());
    assert!(
        line.contains(&cost) && line.contains(" 2 "),
        "{line} vs {cost}"
    );

    // --limit cuts the rows, never the total.
    let one = json(&["cost", "--json", "--limit", "1"], &data);
    assert_eq!(one["rows"].as_array().unwrap().len(), 1);
    assert_eq!(one["total"], doc["total"]);

    // Priced as a hosted model: each group and the total, with the rates used.
    let hosted = json(&["cost", "--json", "--reprice-as", "gpt-4o-mini"], &data);
    assert_eq!(hosted["as"], "gpt-4o-mini");
    assert!(hosted["input_usd_per_million"].as_f64().unwrap() > 0.0);
    assert_eq!(hosted["total"]["attribution"], "TOTAL", "{hosted}");
    let calls: i64 = hosted["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["calls"].as_i64().unwrap())
        .sum();
    assert_eq!(hosted["total"]["calls"], calls);
}

#[test]
fn latency_and_egress_json_hold_the_tables_rows() {
    let dir = tempfile::tempdir().unwrap();
    let data = demo(dir.path());
    let doc = json(&["latency", "--json", "--by", "provider"], &data);
    assert_eq!(doc["by"], "provider");
    let rows = doc["rows"].as_array().unwrap();
    assert!(!rows.is_empty(), "{doc}");
    for r in rows {
        let (p50, p95, max) = (
            r["p50_ms"].as_f64().unwrap(),
            r["p95_ms"].as_f64().unwrap(),
            r["max_ms"].as_f64().unwrap(),
        );
        assert!(p50 <= p95 && p95 <= max, "{r}");
    }
    assert_eq!(
        doc["server"],
        Json::Array(vec![]),
        "the demo has no vLLM spans"
    );
    let table = stdout(&evald(&["latency", "--by", "provider"], &data));
    let first = &rows[0];
    let line = table
        .lines()
        .find(|l| l.starts_with(first["attribution"].as_str().unwrap()))
        .unwrap();
    assert!(
        line.contains(&format!("{:.1}", first["p50_ms"].as_f64().unwrap())),
        "{line} vs {first}"
    );

    // No outbound call in the demo: an empty ledger, and whether this build could call out.
    let egress = json(&["egress", "report", "--json"], &data);
    assert_eq!(egress["rows"], Json::Array(vec![]));
    assert_eq!(
        egress["http_client"],
        cfg!(any(feature = "judge", feature = "webhook"))
    );
    assert!(
        egress["since_unix_nano"].as_u64().unwrap() < egress["until_unix_nano"].as_u64().unwrap()
    );
}

/// Two runs of one eval, the second worse on one item.
fn two_runs(dir: &Path) -> (std::path::PathBuf, String, String) {
    let data = dir.join("data");
    let mut ids = Vec::new();
    for (i, second) in ["4", "5"].iter().enumerate() {
        let d = dir.join(format!("run{i}"));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("cases.jsonl"),
            format!(
                "{{\"id\":\"a\",\"input\":\"1+1?\",\"output\":\"2\",\"expected_output\":\"2\"}}\n\
                 {{\"id\":\"b\",\"input\":\"2+2?\",\"output\":\"{second}\",\"expected_output\":\"4\"}}\n"
            ),
        )
        .unwrap();
        std::fs::write(
            d.join("eval.yaml"),
            "name: arith\ndataset: ./cases.jsonl\nevaluators:\n  - type: exact_match\n",
        )
        .unwrap();
        let report = d.join("run.json");
        let out = evald(
            &[
                "eval",
                "run",
                "--config",
                d.join("eval.yaml").to_str().unwrap(),
                "--report-json",
                report.to_str().unwrap(),
            ],
            &data,
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let doc: Json = serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
        ids.push(doc["run_id"].as_str().unwrap().to_string());
    }
    let b = ids.pop().unwrap();
    (data, ids.pop().unwrap(), b)
}

#[test]
fn eval_compare_json_is_the_report_document_and_keeps_the_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let (data, a, b) = two_runs(dir.path());
    let file = dir.path().join("compare.json");
    let doc = json(
        &[
            "eval",
            "compare",
            &a,
            &b,
            "--json",
            "--report-json",
            file.to_str().unwrap(),
        ],
        &data,
    );
    assert_eq!(doc["schema"], "evald.report/v1");
    assert_eq!(doc["kind"], "eval_compare");
    assert_eq!(
        (doc["run_a"].as_str(), doc["run_b"].as_str()),
        (Some(&*a), Some(&*b))
    );
    let exact = doc["evaluators"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "exact_match")
        .unwrap_or_else(|| panic!("{doc}"));
    assert_eq!(
        (exact["a"].as_f64(), exact["b"].as_f64()),
        (Some(1.0), Some(0.5))
    );
    assert_eq!(exact["delta"].as_f64(), Some(-0.5));
    // The same document `--report-json` writes.
    let written: Json = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(written, doc);

    // A failing gate still exits 1; stdout stays one JSON document, and the reason is on stderr.
    let out = evald(
        &["eval", "compare", &a, &b, "--json", "--fail-on-regression"],
        &data,
    );
    assert_eq!(out.status.code(), Some(1));
    let gated: Json = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(gated["passed"], false);
    assert_eq!(gated["evaluators"][0]["regressed"], true);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("--fail-on-regression set"), "{err}");

    // Without --json, the table.
    let table = stdout(&evald(&["eval", "compare", &a, &b], &data));
    assert!(table.contains("evald eval compare") && serde_json::from_str::<Json>(&table).is_err());
}
