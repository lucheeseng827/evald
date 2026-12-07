//! S6.6, proved from outside: a coding agent can curate, label and backtest through MCP, writes
//! are off by default and scoped per tool, and a write without its scope is refused and audited.
//! The real `evald serve` grants scopes with `--mcp-allow-writes=<scopes>`; the flag given bare,
//! and its environment variable set to `true`, still grant `add_score` alone, as they did before
//! writes were scoped. `evald mcp --allow-writes=<scopes>` grants them on stdio.
#![cfg(unix)]

mod common;

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use common::{request, Server};
use serde_json::{json, Value as Json};

const BIN: &str = env!("CARGO_BIN_EXE_evald");

/// The binary with no `EVALD_*` variable from the shell.
fn evald() -> Command {
    let mut cmd = Command::new(BIN);
    for (key, _) in std::env::vars() {
        if key.starts_with("EVALD_") {
            cmd.env_remove(key);
        }
    }
    cmd
}

/// One OTLP span named `answer`, with its question and answer.
fn answer(seq: u64, question: &str, said: &str) -> String {
    let start = 1_700_000_000_000_000_000u64 + seq * 1_000_000;
    format!(
        r#"{{"resourceSpans":[{{"resource":{{"attributes":[{{"key":"service.name","value":{{"stringValue":"app"}}}}]}},"scopeSpans":[{{"spans":[{{"traceId":"{seq:032x}","spanId":"{seq:016x}","name":"answer","kind":1,"startTimeUnixNano":"{start}","endTimeUnixNano":"{}","attributes":[{{"key":"input.value","value":{{"stringValue":"{question}"}}}},{{"key":"output.value","value":{{"stringValue":"{said}"}}}}]}}]}}]}}]}}"#,
        start + 1_000
    )
}

/// One JSON-RPC request to `POST /mcp`; the reply.
fn mcp(port: u16, method: &str, params: Json) -> Json {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let (code, resp) = request(port, "POST", "/mcp", &body.to_string()).expect("POST /mcp");
    assert_eq!(code, 200, "{resp}");
    let body = resp.split_once("\r\n\r\n").map_or("", |(_, b)| b);
    serde_json::from_str(body).unwrap_or_else(|e| panic!("{e}: {resp}"))
}

fn write_tools(list: &Json) -> Vec<String> {
    let writes = ["add_to_dataset", "add_score", "monitor_test", "run_eval"];
    list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .filter(|n| writes.contains(n))
        .map(str::to_string)
        .collect()
}

/// `evald serve` on a fresh data directory, with `extra` flags and `env`.
fn serve(dir: &Path, extra: &[&str], env: &[(&str, &str)]) -> Server {
    let name = format!("serve-{}.log", common::free_port());
    Server::start_with_env(
        BIN,
        &dir.join("data"),
        dir.join(name),
        1_000_000,
        3_600,
        extra,
        env,
    )
    .unwrap()
}

#[test]
fn serve_runs_the_scoped_write_tools_and_audits_a_refused_write() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = serve(dir.path(), &["--mcp-allow-writes=datasets,monitors"], &[]);
    let port = server.port;
    for (i, (q, a)) in [("2+2?", "4"), ("Capital of France?", "Paris")]
        .iter()
        .enumerate()
    {
        assert_eq!(
            common::post_span(port, &answer(i as u64 + 1, q, a)),
            Some(200)
        );
    }

    let list = mcp(port, "tools/list", json!({}));
    assert_eq!(write_tools(&list), ["add_to_dataset", "monitor_test"]);
    let init = mcp(port, "initialize", json!({}));
    let says = init["result"]["instructions"].as_str().unwrap();
    assert!(says.contains("add_to_dataset, monitor_test"), "{says}");

    // Curate: the answers become a dataset, with a manifest naming this call.
    let picked = mcp(
        port,
        "tools/call",
        json!({ "name": "add_to_dataset", "arguments": {
            "dataset": "answers",
            "sql": "SELECT span_id, trace_id, input_value, output_value FROM spans WHERE name = 'answer'",
        }}),
    );
    assert_eq!(picked["result"]["isError"], false, "{picked}");
    assert_eq!(
        picked["result"]["structuredContent"]["added"], 2,
        "{picked}"
    );
    let path = dir.path().join("data/datasets/answers.jsonl");
    assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 2);
    let manifest = std::fs::read_to_string(path.with_extension("manifest.json")).unwrap();
    assert!(
        manifest.contains("\"kind\": \"mcp\"") || manifest.contains("\"kind\":\"mcp\""),
        "{manifest}"
    );

    // Backtest: a rule over the last week (the spans are from 2023: it counts 0 and never fires).
    let rules = "monitors:\n  - name: answers\n    sql: SELECT COUNT(*) AS value FROM spans WHERE name = 'answer' AND start_unix_nano >= {start} AND start_unix_nano < {end}\n    above: 0\n    window: 1d\n    every: 1d\n";
    let bt = mcp(
        port,
        "tools/call",
        json!({ "name": "monitor_test", "arguments": { "rules": rules, "since": "7d" } }),
    );
    assert_eq!(bt["result"]["isError"], false, "{bt}");
    let m = &bt["result"]["structuredContent"]["monitors"][0];
    assert_eq!(m["windows"], 7, "{m}");
    assert_eq!(m["windows_with_rows"], 7, "{m}");
    assert!(
        m["verdict"]
            .as_str()
            .unwrap()
            .starts_with("never fired: values 0 .. 0"),
        "{m}"
    );

    // Label: not granted, so refused, and nothing is written.
    let refused = mcp(
        port,
        "tools/call",
        json!({ "name": "add_score", "arguments": {
            "target_type": "span", "target_id": format!("{:016x}", 1), "name": "correct", "value": 1,
        }}),
    );
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    let why = refused["error"]["message"].as_str().unwrap();
    assert!(why.contains("`scores` write scope"), "{why}");

    // The audit trail: the two calls and the refusal, as evald.mcp spans.
    let audit = mcp(
        port,
        "tools/call",
        json!({ "name": "sql", "arguments": { "sql":
            "SELECT attr(raw_attributes_json, 'evald.mcp.tool') AS tool, \
             attr(raw_attributes_json, 'evald.mcp.outcome') AS outcome \
             FROM spans WHERE service_name = 'evald.mcp' ORDER BY start_unix_nano" } }),
    );
    let rows = &audit["result"]["structuredContent"]["rows"];
    let got: Vec<(String, String)> = rows
        .as_array()
        .unwrap_or_else(|| panic!("{audit}"))
        .iter()
        .map(|r| {
            (
                r["tool"].as_str().unwrap().to_string(),
                r["outcome"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            ("add_to_dataset".to_string(), "ok".to_string()),
            ("monitor_test".to_string(), "ok".to_string()),
            ("add_score".to_string(), "refused".to_string()),
        ]
    );
    let scores = mcp(
        port,
        "tools/call",
        json!({ "name": "sql", "arguments": { "sql": "SELECT COUNT(*) AS n FROM scores" } }),
    );
    assert_eq!(scores["result"]["structuredContent"]["rows"][0]["n"], 0);
    server.kill9();
    let log = std::fs::read_to_string(&server.stderr_log).unwrap();
    assert!(
        log.contains("datasets,monitors"),
        "the startup line names the scopes"
    );
    assert!(log.contains("mcp: write refused"), "{log}");
}

#[test]
fn the_bare_flag_and_the_old_switch_still_mean_add_score() {
    let dir = tempfile::tempdir().unwrap();
    for (extra, env, want) in [
        (&["--mcp-allow-writes"][..], &[][..], &["add_score"][..]),
        (&[], &[("EVALD_MCP_ALLOW_WRITES", "true")], &["add_score"]),
        (&[], &[("EVALD_MCP_ALLOW_WRITES", "false")], &[]),
        (&[], &[], &[]),
        (
            &[],
            &[("EVALD_MCP_ALLOW_WRITES", "evals,judge-calls")],
            &["run_eval"],
        ),
    ] {
        let sub = tempfile::tempdir_in(dir.path()).unwrap();
        let mut server = serve(sub.path(), extra, env);
        let list = mcp(server.port, "tools/list", json!({}));
        assert_eq!(write_tools(&list), want, "{extra:?} {env:?}");
        server.kill9();
    }
    // A scope evald does not know stops `serve` before it starts, naming the scopes.
    let out = evald()
        .args(["serve", "--mcp-allow-writes=everything", "--data-dir"])
        .arg(dir.path().join("never"))
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("\"everything\"") && err.contains("datasets, scores, monitors"),
        "{err}"
    );
}

#[test]
fn evald_mcp_on_stdio_grants_scopes_and_audits_too() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let session = |allow: &str, lines: &[Json]| -> Vec<Json> {
        let mut child = evald()
            .args(["mcp", allow, "--data-dir"])
            .arg(&data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        for l in lines {
            writeln!(stdin, "{l}").unwrap();
        }
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
            .collect()
    };
    let call = |id: u64, name: &str, arguments: Json| json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": name, "arguments": arguments } });
    let replies = session(
        "--allow-writes=datasets",
        &[
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
            call(
                2,
                "add_to_dataset",
                json!({ "dataset": "given", "items": [{ "input": "q", "output": "a", "session_id": "s1" }] }),
            ),
            call(
                3,
                "add_score",
                json!({ "target_type": "session", "target_id": "s1", "name": "ok", "value": 1 }),
            ),
        ],
    );
    assert_eq!(replies.len(), 3, "{replies:?}");
    assert_eq!(write_tools(&replies[0]), ["add_to_dataset"]);
    assert_eq!(replies[1]["result"]["isError"], false, "{}", replies[1]);
    assert!(data.join("datasets/given.jsonl").exists());
    assert_eq!(replies[2]["error"]["code"], -32602, "{}", replies[2]);

    // A read-only session afterwards reads the audit the first one left in the store.
    let replies = session(
        "--allow-writes=false",
        &[call(
            1,
            "sql",
            json!({ "sql": "SELECT attr(raw_attributes_json, 'evald.mcp.tool') AS tool, \
                     attr(raw_attributes_json, 'evald.mcp.outcome') AS outcome \
                     FROM spans WHERE service_name = 'evald.mcp' ORDER BY start_unix_nano" }),
        )],
    );
    assert_eq!(
        replies[0]["result"]["structuredContent"]["rows"],
        json!([
            { "tool": "add_to_dataset", "outcome": "ok" },
            { "tool": "add_score", "outcome": "refused" },
        ]),
        "{}",
        replies[0]
    );
}
