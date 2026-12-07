//! The dataset loop (ROADMAP-0.6-1.0 §5.1, criterion S6.1), through the real binary: failing
//! production traces become a dataset with one SQL query, the dataset gates CI with `eval run`,
//! a new version of it is a diff a reviewer can read, and `eval compare` says when two runs were
//! scored on different test cases.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::Server;

fn evald() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_evald"));
    for (key, _) in std::env::vars() {
        if key.starts_with("EVALD_") {
            cmd.env_remove(key);
        }
    }
    cmd
}

fn run(args: &[&str], data_dir: &Path) -> Output {
    let out = evald()
        .args(args)
        .arg("--data-dir")
        .arg(data_dir)
        .output()
        .unwrap();
    eprintln!(
        "$ evald {}\n{}{}",
        args.join(" "),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// One production LLM call as OpenInference spans it: a question, the model's answer, and an
/// error status when the call went wrong.
fn llm_span(seq: u64, question: &str, answer: &str, error: bool) -> String {
    let attr = |k: &str, v: &str| format!(r#"{{"key":"{k}","value":{{"stringValue":"{v}"}}}}"#);
    let status = if error {
        r#","status":{"code":2,"message":"bad answer"}"#
    } else {
        ""
    };
    format!(
        r#"{{"resourceSpans":[{{"resource":{{"attributes":[{svc}]}},"scopeSpans":[{{"spans":[{{
            "traceId":"{seq:032x}","spanId":"{seq:016x}","name":"chat","kind":3,
            "startTimeUnixNano":"1700000000000000000","endTimeUnixNano":"1700000000500000000",
            "attributes":[{kind},{model},{input},{output}]{status}}}]}}]}}]}}"#,
        svc = attr("service.name", "support-bot"),
        kind = attr("openinference.span.kind", "LLM"),
        model = attr("llm.model_name", "gpt-4o"),
        input = attr("input.value", question),
        output = attr("output.value", answer),
    )
}

fn run_id(out: &Output) -> String {
    stdout(out)
        .lines()
        .find_map(|l| l.strip_prefix("run_id: "))
        .expect("eval run prints its run id")
        .trim()
        .to_string()
}

fn write(path: &Path, body: &str) -> PathBuf {
    std::fs::write(path, body).unwrap();
    path.to_path_buf()
}

#[test]
fn from_a_failing_trace_to_a_gate_with_versions_and_a_compare_that_checks_the_cases() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("store");
    std::fs::create_dir_all(&data).unwrap();

    // Production: two calls failed (the answers leak an internal error), one did not.
    {
        let mut server = Server::start(
            env!("CARGO_BIN_EXE_evald"),
            &data,
            dir.path().join("serve.log"),
            1_000_000,
            3600,
        )
        .unwrap();
        for body in [
            llm_span(1, "Where is my order?", "Internal error: E500 trace", true),
            llm_span(2, "Cancel my plan", "Internal error: timeout", true),
            llm_span(3, "Hello", "Hi! How can I help?", false),
        ] {
            assert_eq!(common::post_span(server.port, &body), Some(200));
        }
        // ACK'd spans are in the WAL; the CLI reads the store once the server has let go of it.
        server.kill9();
    }

    // 1. The failing calls become a dataset, each item with its trace and span ids.
    let dataset = dir.path().join("regressions.jsonl");
    let failing = "SELECT trace_id, span_id, input_value, output_value, model \
                   FROM spans WHERE status_code = 2 ORDER BY span_id";
    let out = run(
        &[
            "dataset",
            "from-sql",
            failing,
            "--out",
            dataset.to_str().unwrap(),
        ],
        &data,
    );
    assert!(out.status.success());
    let items = std::fs::read_to_string(&dataset).unwrap();
    let lines: Vec<serde_json::Value> = items
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2, "{items}");
    assert_eq!(lines[0]["span_id"], format!("{:016x}", 1));
    assert_eq!(lines[0]["trace_id"], format!("{:032x}", 1));
    assert_eq!(lines[0]["input"], "Where is my order?");
    assert_eq!(lines[0]["metadata"]["model"], "gpt-4o");
    let manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("regressions.manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["items"], 2);
    assert_eq!(manifest["sources"][0]["kind"], "sql");
    assert_eq!(manifest["sources"][0]["detail"], failing);

    // Running it again would overwrite a curated dataset: refused, with the way out named.
    let again = run(
        &[
            "dataset",
            "from-sql",
            failing,
            "--out",
            dataset.to_str().unwrap(),
        ],
        &data,
    );
    assert_eq!(again.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&again.stderr).contains("--append"));

    // 2. It gates CI: the house style says an answer starts "Here is"; an error leaked to the
    // user does not, so the run exits 1.
    let config = write(
        &dir.path().join("eval.yaml"),
        "name: regressions\ndataset: ./regressions.jsonl\nevaluators:\n  \
         - type: regex\n    pattern: '^Here is'\n\
         thresholds:\n  regex: 1.0\n",
    );
    let first = run(
        &["eval", "run", "--config", config.to_str().unwrap()],
        &data,
    );
    assert_eq!(
        first.status.code(),
        Some(1),
        "the gate fails on the bad answers"
    );
    let run_a = run_id(&first);

    // The scores went to the production spans the items came from.
    let targets = run(
        &[
            "query",
            &format!(
                "SELECT target_type, target_id FROM scores WHERE name = 'regex' \
                 AND id LIKE '{run_a}%' AND target_type <> 'run' ORDER BY target_id"
            ),
        ],
        &data,
    );
    let targets: Vec<serde_json::Value> = serde_json::from_str(&stdout(&targets)).unwrap();
    assert_eq!(
        targets
            .iter()
            .map(|r| (
                r["target_type"].as_str().unwrap(),
                r["target_id"].as_str().unwrap()
            ))
            .collect::<Vec<_>>(),
        [
            ("span", format!("{:016x}", 1).as_str()),
            ("span", format!("{:016x}", 2).as_str())
        ]
    );

    // 3. The fixed system's answers on the same cases: no dataset warning, and the gate passes.
    let fixed_dir = dir.path().join("fixed");
    std::fs::create_dir_all(&fixed_dir).unwrap();
    let fixed: String = lines
        .iter()
        .map(|l| {
            let mut l = l.clone();
            l["output"] = "Here is what I found.".into();
            l["metadata"]["model"] = "gpt-4o-2".into();
            format!("{l}\n")
        })
        .collect();
    write(&fixed_dir.join("regressions.jsonl"), &fixed);
    let fixed_config = write(
        &fixed_dir.join("eval.yaml"),
        &std::fs::read_to_string(&config).unwrap(),
    );
    let second = run(
        &["eval", "run", "--config", fixed_config.to_str().unwrap()],
        &data,
    );
    assert_eq!(second.status.code(), Some(0));
    let run_b = run_id(&second);
    let same = run(
        &["eval", "compare", &run_a, &run_b, "--same-dataset"],
        &data,
    );
    assert_eq!(
        same.status.code(),
        Some(0),
        "the same cases, another system"
    );
    assert!(!stdout(&same).contains("different test cases"));

    // 4. A new version: the third trace is added (and the first again, which --dedupe drops).
    let old = write(&dir.path().join("regressions.v1.jsonl"), &items);
    let more = run(
        &[
            "dataset",
            "from-sql",
            "SELECT trace_id, span_id, input_value, output_value FROM spans \
             WHERE span_id IN ('0000000000000001', '0000000000000003')",
            "--out",
            dataset.to_str().unwrap(),
            "--append",
            "--dedupe",
        ],
        &data,
    );
    assert!(more.status.success());
    assert!(String::from_utf8_lossy(&more.stderr).contains("1 already held"));
    let diff = evald()
        .args(["dataset", "diff"])
        .arg(&old)
        .arg(&dataset)
        .output()
        .unwrap();
    assert_eq!(diff.status.code(), Some(1), "the versions differ");
    assert!(
        stdout(&diff).contains(&format!("+ {:016x}", 3)),
        "{}",
        stdout(&diff)
    );
    assert!(stdout(&diff).contains("1 added, 0 removed, 0 changed, 2 unchanged"));
    let unchanged = evald()
        .args(["dataset", "diff"])
        .arg(&dataset)
        .arg(&dataset)
        .output()
        .unwrap();
    assert_eq!(unchanged.status.code(), Some(0));

    // The manifest still describes the file: `--check` passes; a hand edit fails it.
    let check = evald()
        .args(["dataset", "manifest", "--check"])
        .arg(&dataset)
        .output()
        .unwrap();
    assert_eq!(check.status.code(), Some(0));
    let manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("regressions.manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(stdout(&check).trim(), manifest["hash"]);
    assert_eq!(manifest["sources"].as_array().unwrap().len(), 2);

    // 5. A run on the new version, compared with the first: a warning, or a failure on request.
    let third = run(
        &["eval", "run", "--config", config.to_str().unwrap()],
        &data,
    );
    let run_c = run_id(&third);
    let warned = run(&["eval", "compare", &run_a, &run_c], &data);
    assert_eq!(warned.status.code(), Some(0), "a warning by default");
    assert!(stdout(&warned).contains("different test cases"));
    let refused = run(
        &["eval", "compare", &run_a, &run_c, "--same-dataset"],
        &data,
    );
    assert_eq!(refused.status.code(), Some(1));
    assert!(stdout(&refused).contains("--same-dataset set"));

    // `eval init` does steps 1 and 2's set-up in one command: a dataset and a config that runs.
    let scaffold = dir.path().join("scaffold");
    let init = |extra: &[&str]| {
        let mut args = vec![
            "eval",
            "init",
            "--dir",
            scaffold.to_str().unwrap(),
            "--name",
            "prod failures",
        ];
        args.extend_from_slice(extra);
        run(&args, &data)
    };
    let made = init(&["--from-sql", failing]);
    assert!(made.status.success());
    let yaml = std::fs::read_to_string(scaffold.join("eval.yaml")).unwrap();
    assert!(
        yaml.starts_with("# yaml-language-server: $schema="),
        "{yaml}"
    );
    assert!(scaffold.join("dataset.manifest.json").exists());
    let scaffolded = run(
        &[
            "eval",
            "run",
            "--config",
            scaffold.join("eval.yaml").to_str().unwrap(),
        ],
        &data,
    );
    assert_eq!(
        scaffolded.status.code(),
        Some(0),
        "every answer said something"
    );
    assert!(stdout(&scaffolded).contains("2 item(s)"));
    // A second init into the same directory overwrites nothing.
    let twice = init(&["--from-spans"]);
    assert_eq!(twice.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&twice.stderr).contains("already exists"));
    assert_eq!(
        std::fs::read_to_string(scaffold.join("eval.yaml")).unwrap(),
        yaml
    );
    // Into a directory that does not exist yet, named after it.
    let nested = dir.path().join("evals/refunds");
    let named = run(
        &[
            "eval",
            "init",
            "--dir",
            nested.to_str().unwrap(),
            "--from-spans",
        ],
        &data,
    );
    assert!(named.status.success());
    let yaml = std::fs::read_to_string(nested.join("eval.yaml")).unwrap();
    assert!(yaml.contains("name: \"refunds\"\n"), "{yaml}");
}

/// One span of an agent session, OpenInference-shaped: a model call or a tool call.
fn agent_span(
    session: &str,
    seq: u64,
    kind: &str,
    name: &str,
    args: Option<&str>,
    error: bool,
) -> String {
    let attr = |k: &str, v: &str| {
        format!(
            r#"{{"key":"{k}","value":{{"stringValue":{}}}}}"#,
            serde_json::Value::String(v.into())
        )
    };
    let mut attrs = vec![
        attr("openinference.span.kind", kind),
        attr("session.id", session),
    ];
    if kind == "TOOL" {
        attrs.push(attr("tool.name", name));
    } else {
        attrs.push(attr("llm.model_name", "gpt-4o"));
        attrs.push(attr("output.value", "Done."));
    }
    if let Some(a) = args {
        attrs.push(attr("gen_ai.tool.call.arguments", a));
    }
    let status = if error { r#","status":{"code":2}"# } else { "" };
    let trace = session
        .bytes()
        .fold(0u64, |h, b| h.wrapping_mul(31).wrapping_add(b as u64));
    format!(
        r#"{{"resourceSpans":[{{"scopeSpans":[{{"spans":[{{
            "traceId":"{trace:032x}","spanId":"{seq:016x}","name":"{name}","kind":1,
            "startTimeUnixNano":"{start}","endTimeUnixNano":"{end}",
            "attributes":[{attrs}]{status}}}]}}]}}]}}"#,
        start = 1_700_000_000_000_000_000u64 + seq * 1_000_000_000,
        end = 1_700_000_000_000_000_000u64 + seq * 1_000_000_000 + 500_000_000,
        attrs = attrs.join(","),
    )
}

#[test]
fn agent_sessions_become_a_dataset_and_gate_on_what_they_did() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("store");
    std::fs::create_dir_all(&data).unwrap();
    {
        let mut server = Server::start(
            env!("CARGO_BIN_EXE_evald"),
            &data,
            dir.path().join("serve.log"),
            1_000_000,
            3600,
        )
        .unwrap();
        let spans = [
            // A good session: search, then reply.
            agent_span("good", 1, "LLM", "chat", None, false),
            agent_span(
                "good",
                2,
                "TOOL",
                "search",
                Some(r#"{"q":"refunds"}"#),
                false,
            ),
            agent_span("good", 3, "TOOL", "reply", Some(r#"{"text":"ok"}"#), false),
            // A bad one: it deletes a file, and calls search three times the same way.
            agent_span("bad", 11, "LLM", "chat", None, false),
            agent_span("bad", 12, "TOOL", "search", Some(r#"{"q":"x"}"#), false),
            agent_span("bad", 13, "TOOL", "search", Some(r#"{"q":"x"}"#), false),
            agent_span("bad", 14, "TOOL", "search", Some(r#"{"q":"x"}"#), false),
            agent_span(
                "bad",
                15,
                "TOOL",
                "delete_file",
                Some(r#"{"path":"/"}"#),
                true,
            ),
        ];
        for body in spans {
            assert_eq!(common::post_span(server.port, &body), Some(200));
        }
        server.kill9();
    }

    // One query: every session in the store, as items with no output of their own.
    let dataset = dir.path().join("sessions.jsonl");
    let made = run(
        &[
            "dataset",
            "from-sql",
            "SELECT DISTINCT session_id FROM spans WHERE session_id IS NOT NULL ORDER BY session_id",
            "--out",
            dataset.to_str().unwrap(),
        ],
        &data,
    );
    assert!(made.status.success());
    let lines = std::fs::read_to_string(&dataset).unwrap();
    assert_eq!(lines.lines().count(), 2, "{lines}");
    assert!(lines.contains(r#""session_id":"bad""#), "{lines}");

    let config = write(
        &dir.path().join("agent.yaml"),
        "name: agent\ndataset: ./sessions.jsonl\nevaluators:\n  \
         - type: tool_choice\n    tools: [search, reply]\n  \
         - type: forbidden_tools\n    tools: [\"delete_*\"]\n  \
         - type: loop\n  \
         - type: step_budget\n    max_tool_calls: 3\n  \
         - type: tool_args\n    schemas:\n      search: {type: object, required: [q]}\n\
         thresholds:\n  forbidden_tools: 1.0\n  loop: 1.0\n",
    );
    let out = run(
        &["eval", "run", "--config", config.to_str().unwrap()],
        &data,
    );
    assert_eq!(out.status.code(), Some(1), "the bad session fails the gate");
    let table = stdout(&out);
    let row = |name: &str| {
        table
            .lines()
            .find(|l| l.starts_with(name))
            .unwrap_or_else(|| panic!("no {name} row:\n{table}"))
            .split_whitespace()
            .collect::<Vec<_>>()
    };
    // mean, pass_rate, scored: one session of two passes each gate it fails.
    assert_eq!(&row("forbidden_tools")[1..4], ["0.500", "0.500", "2"]);
    assert_eq!(&row("loop")[1..4], ["0.500", "0.500", "2"]);
    assert_eq!(
        &row("tool_choice")[1..4],
        ["0.750", "0.500", "2"],
        "the bad one half-found"
    );
    assert_eq!(&row("tool_args")[1..4], ["1.000", "1.000", "2"]);

    // The scores went to the sessions.
    let run_id = run_id(&out);
    let targets = run(
        &[
            "query",
            &format!(
                "SELECT target_type, target_id, num_value FROM scores WHERE name = 'forbidden_tools' \
                 AND id LIKE '{run_id}%' AND target_type <> 'run' ORDER BY target_id"
            ),
        ],
        &data,
    );
    let rows: Vec<serde_json::Value> = serde_json::from_str(&stdout(&targets)).unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| (
                r["target_type"].as_str().unwrap(),
                r["target_id"].as_str().unwrap(),
                r["num_value"].as_f64().unwrap()
            ))
            .collect::<Vec<_>>(),
        [("session", "bad", 0.0), ("session", "good", 1.0)]
    );
}
