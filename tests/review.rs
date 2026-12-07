//! S6.5, proved from outside: human labels go from a queue to `eval calibrate` with no export
//! step. Six answers and a judge's scores on them go into the real `evald serve`. Two reviewers
//! label the same queue with `evald review`, typing on stdin. `evald eval calibrate` then reads
//! their labels where they are: it pairs the judge with the reviewers' mean, and reports how
//! well the two reviewers agree.
#![cfg(unix)]

mod common;

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use common::{request, Server};

const BIN: &str = env!("CARGO_BIN_EXE_evald");
const QUEUE: &str = "SELECT span_id FROM spans WHERE name = 'answer' ORDER BY start_unix_nano";

/// The binary with no `EVALD_*` variable from the shell: an `EVALD_REVIEWER` would rename the
/// reviewer under test.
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

/// `evald review` as `reviewer`, typing `answers`; its stdout.
fn review(data: &Path, reviewer: &str, answers: &str) -> String {
    let mut child = evald()
        .args(["review", "--rubric", "correct=pass", "--sql", QUEUE])
        .args(["--reviewer", reviewer, "--data-dir"])
        .arg(data)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(answers.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

#[test]
fn labels_go_from_a_queue_to_eval_calibrate_with_no_export_step() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let mut server =
        Server::start(BIN, &data, dir.path().join("serve.log"), 1_000_000, 3_600).unwrap();
    let qa = [
        ("What is 2+2?", "4"),
        ("Capital of France?", "Lyon"),
        ("Boiling point of water at sea level?", "100 C"),
        ("Largest planet?", "Jupiter, probably"),
        ("Square root of 81?", "8"),
        ("Author of Hamlet?", "Shakespeare"),
    ];
    for (i, (q, a)) in qa.iter().enumerate() {
        assert_eq!(
            common::post_span(server.port, &answer(i as u64 + 1, q, a)),
            Some(200)
        );
    }
    // The judge's scores, as an `eval run` would have stored them.
    let judge = [0.9, 0.2, 0.8, 0.7, 0.1, 0.95];
    let scores: Vec<String> = judge
        .iter()
        .enumerate()
        .map(|(i, v)| {
            format!(
                r#"{{"span_id":"{:016x}","name":"judge_correct","value":{v},"source":"eval"}}"#,
                i + 1
            )
        })
        .collect();
    let (code, body) = request(
        server.port,
        "POST",
        "/v1/scores",
        &format!("[{}]", scores.join(",")),
    )
    .unwrap();
    assert_eq!(code, 201, "{body}");
    // `review` and `calibrate` open the data directory, which `serve` holds.
    server.kill9();

    // Alice and Bob label the same queue; they differ on the fourth answer. Alice mistypes
    // once, which is asked again.
    let alice = review(&data, "alice", "p\nf\np\nmaybe\np\nf\np\n");
    assert!(alice.contains("6 to label as alice"), "{alice}");
    assert!(alice.contains("Capital of France?"), "{alice}");
    assert!(alice.contains("type p (pass) or f (fail)"), "{alice}");
    assert!(
        alice.contains("Labelled 6 items as alice (6 labels); 0 left"),
        "{alice}"
    );
    let bob = review(&data, "bob", "p\nf\np\nf\nf\np\n");
    assert!(bob.contains("Labelled 6 items as bob"), "{bob}");
    // Done for alice: her queue is empty now.
    let again = review(&data, "alice", "");
    assert!(
        again.contains("0 to label as alice (6 of 6 already done)"),
        "{again}"
    );

    let out = evald()
        .args([
            "eval",
            "calibrate",
            "--judge",
            "judge_correct",
            "--human",
            "correct",
            "--data-dir",
        ])
        .arg(&data)
        .output()
        .unwrap();
    let report = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{report}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(report.contains("paired observations : 6"), "{report}");
    // The judge's verdicts match the reviewers' mean (0.5 on the answer they split on).
    assert!(
        report.contains("pass/fail agreement : 100.0% of 6"),
        "{report}"
    );
    assert!(
        report.contains("reviewers           : alice, bob"),
        "{report}"
    );
    // 5 of 6 the same; alice passes 4 of 6, bob 3 of 6: p_e = 0.5, so kappa = 2/3.
    assert!(
        report.contains("83.3% of 6 targets labelled by all"),
        "{report}"
    );
    assert!(report.contains("Cohen's \u{03ba} +0.667"), "{report}");
}
