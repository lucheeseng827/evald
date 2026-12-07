//! The GitHub Action's run step (`ops/action.yml`), as the runner executes it: its script taken
//! from the YAML and run by bash with the built `evald` on PATH and the runner's files
//! (`GITHUB_OUTPUT`, `GITHUB_STEP_SUMMARY`, `RUNNER_TEMP`) in a temporary directory.
//!
//! What it holds: a first build has nothing to compare with and passes; a later build that
//! regresses fails on the comparison, and the comment body puts the comparison first, under the
//! marker the comment step finds it by; a bad `command` is "could not run". The comment step
//! itself is `ops/pr-comment.sh`, tested in `tests/pr_comment.rs`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

const MARKER: &str = "<!-- evald-report -->";

/// A file under `ops/` here, which the public mirror moves to its root (`.ossync.yaml`).
fn ops_file(name: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let here = root.join("ops").join(name);
    if here.exists() {
        here
    } else {
        root.join(name)
    }
}

/// The `run` script of the step named `name` in ops/action.yml.
fn step(name: &str) -> String {
    let yaml = std::fs::read_to_string(ops_file("action.yml")).unwrap();
    let doc: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
    doc["runs"]["steps"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|s| s["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("no step {name:?} in action.yml"))["run"]
        .as_str()
        .unwrap()
        .to_string()
}

struct Build {
    outputs: HashMap<String, String>,
    summary: String,
    body: String,
}

/// One build: the run step with these inputs, in the job's working directory `work`.
fn build(work: &Path, inputs: &[(&str, &str)]) -> Build {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_evald"));
    build_with(work, inputs, bin.parent().unwrap())
}

/// [`build`] with the `evald` found in `bin_dir`.
fn build_with(work: &Path, inputs: &[(&str, &str)], bin_dir: &Path) -> Build {
    let runner = tempfile::tempdir().unwrap();
    let (output, summary) = (runner.path().join("output"), runner.path().join("summary"));
    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd = std::process::Command::new("bash");
    cmd.arg("-c")
        .arg(step("Run the eval"))
        .current_dir(work)
        .env("SCRIPT", ops_file("evald-ci.sh"))
        .env("PATH", path)
        .env("RUNNER_TEMP", runner.path())
        .env("GITHUB_OUTPUT", &output)
        .env("GITHUB_STEP_SUMMARY", &summary)
        .env("GITHUB_SERVER_URL", "https://github.example")
        .env("GITHUB_REPOSITORY", "acme/agent")
        .env("GITHUB_RUN_ID", "99")
        .env("EVALD_NO_COLOR", "1");
    let defaults = [
        ("COMMAND", "eval"),
        ("CONFIG", "eval.yaml"),
        ("DATA_DIR", ".evald-data"),
        ("JUNIT", "evald-junit.xml"),
        ("ARGS", ""),
        ("COMPARE", ""),
        ("COMPARE_ARGS", ""),
    ];
    for (k, v) in defaults {
        cmd.env(k, v);
    }
    for (k, v) in inputs {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "the run step itself never fails\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let outputs: HashMap<String, String> = std::fs::read_to_string(&output)
        .unwrap()
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let body = std::fs::read_to_string(&outputs["report-markdown"]).unwrap();
    let summary = std::fs::read_to_string(&summary).unwrap();
    // The runner directory goes away with this build; keep what the assertions read.
    Build {
        outputs,
        summary,
        body,
    }
}

fn write_eval(work: &Path, answer: &str) {
    std::fs::write(
        work.join("data.jsonl"),
        format!(
            "{{\"id\":\"q1\",\"output\":\"{answer}\",\"expected_output\":\"Paris\"}}\n\
             {{\"id\":\"q2\",\"output\":\"{answer}\",\"expected_output\":\"Paris\"}}\n"
        ),
    )
    .unwrap();
    std::fs::write(
        work.join("eval.yaml"),
        "name: capitals\ndataset: ./data.jsonl\nevaluators:\n  - type: exact_match\n",
    )
    .unwrap();
}

#[test]
fn the_action_compares_with_the_previous_build_and_writes_one_report() {
    let work = tempfile::tempdir().unwrap();
    write_eval(work.path(), "Paris");
    let compare = [
        ("COMPARE", "previous"),
        ("COMPARE_ARGS", "--fail-on-regression"),
    ];

    // The first build of this eval: nothing to compare with yet. That passes, and the comment
    // leads with saying so, so a baseline that went missing is not mistaken for a pass.
    let first = build(work.path(), &compare);
    assert_eq!(first.outputs["exit-code"], "0", "{}", first.summary);
    assert!(!first.outputs["run-id"].is_empty());
    assert!(first.body.starts_with(MARKER), "{}", first.body);
    let skipped = first
        .body
        .find("### evald eval compare: ⚠️ skipped, nothing to compare with")
        .unwrap_or_else(|| panic!("{}", first.body));
    let run = first.body.find("### evald eval run: ✅ passed").unwrap();
    assert!(skipped < run, "{}", first.body);
    assert!(first.outputs["report-json"].ends_with("evald-compare.json"));
    assert!(first
        .body
        .contains("[The CI run](https://github.example/acme/agent/actions/runs/99)"));
    assert!(first.summary.contains("### evald eval run: ✅ passed"));

    // The next build regresses: the run has no threshold, so the comparison is what fails, and
    // the comment leads with it.
    write_eval(work.path(), "Lyon");
    let second = build(work.path(), &compare);
    assert_eq!(second.outputs["exit-code"], "1", "{}", second.summary);
    assert!(second.body.starts_with(MARKER), "{}", second.body);
    let cmp = second
        .body
        .find("### evald eval compare: ❌ the gate failed")
        .unwrap();
    let run = second.body.find("### evald eval run: ✅ passed").unwrap();
    assert!(cmp < run, "the comparison first\n{}", second.body);
    assert!(
        second.body.contains(&format!(
            "run A `{}` → run B `{}`",
            first.outputs["run-id"], second.outputs["run-id"]
        )),
        "{}",
        second.body
    );
    assert!(second.body.contains("▼ regressed"), "{}", second.body);
    assert!(second.outputs["report-json"].ends_with("evald-compare.json"));
}

#[test]
fn a_bad_command_could_not_run() {
    let work = tempfile::tempdir().unwrap();
    write_eval(work.path(), "Paris");
    let b = build(work.path(), &[("COMMAND", "evaluate")]);
    assert_eq!(b.outputs["exit-code"], "2");
    assert!(b.body.starts_with(MARKER));
    assert!(
        b.body
            .contains("### evald evaluate: could not run (exit 2)"),
        "{}",
        b.body
    );
    // No config at all is the same: the report says why.
    let b = build(work.path(), &[("CONFIG", "")]);
    assert_eq!(b.outputs["exit-code"], "2");
    assert!(b.body.contains("CONFIG is not set"), "{}", b.body);
}

/// The last step fails the job exactly on the recorded verdict.
#[test]
fn the_gate_step_exits_with_the_verdict() {
    for (code, want) in [("0", 0), ("1", 1), ("2", 2), ("", 2)] {
        let status = std::process::Command::new("bash")
            .arg("-c")
            .arg(step("Gate on the result"))
            .env("CODE", code)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(want), "CODE={code:?}");
    }
}

/// A comparison and a run, each near the report's 60,000-byte cut, would make a comment GitHub
/// refuses (65,536 characters). The comment keeps the comparison and points to the run's report,
/// which the job summary still carries.
#[test]
fn the_comment_fits_when_both_reports_are_long() {
    let work = tempfile::tempdir().unwrap();
    let stub = tempfile::tempdir().unwrap();
    // An `evald` that writes ~59,400-byte reports (under the 60,000-byte cut), with multibyte
    // text, for whatever it runs.
    let script = r####"#!/usr/bin/env bash
what="$1 $2"; json=; md=
while [ $# -gt 0 ]; do
  case "$1" in --report-json) json=$2; shift ;; --report-markdown) md=$2; shift ;; esac
  shift
done
[ -n "$json" ] && echo '{"run_id": "r2"}' >"$json"
if [ -n "$md" ]; then
  {
    echo '<!-- evald-report -->'
    echo "### evald $what: ✅ passed"
    awk 'BEGIN { for (i = 1; i <= 1100; i++) printf "| row %04d | ✅ → ≥ %s |\n", i, "xxxxxxxxxxxxxxxxxxxxxxxxxx" }'
  } >"$md"
fi
exit 0
"####;
    let evald = stub.path().join("evald");
    std::fs::write(&evald, script).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&evald, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(work.path().join("eval.yaml"), "name: x\n").unwrap();
    let b = build_with(work.path(), &[("COMPARE", "previous")], stub.path());
    assert!(b.body.starts_with(MARKER), "{}", &b.body[..200]);
    assert!(
        b.body.chars().count() <= 65_536 && b.body.len() <= 64_100,
        "{} bytes",
        b.body.len()
    );
    assert!(b.body.contains("### evald eval compare: ✅ passed"));
    assert!(!b.body.contains("### evald eval run: ✅ passed"));
    assert!(
        b.body.contains("does not fit in this comment too"),
        "{}",
        &b.body[b.body.len() - 400..]
    );
    assert!(b
        .body
        .ends_with("[The CI run](https://github.example/acme/agent/actions/runs/99)\n"));
    assert!(
        b.summary.contains("### evald eval run: ✅ passed"),
        "the summary keeps the run"
    );
}

/// A comparison that was asked for and cannot run (no run id to compare) is "could not run",
/// not a pass: the requested gate is never skipped quietly.
#[test]
fn a_requested_comparison_that_cannot_run_is_not_a_pass() {
    let work = tempfile::tempdir().unwrap();
    let stub = tempfile::tempdir().unwrap();
    let evald = stub.path().join("evald");
    // An eval that passes and writes a report with no run id.
    std::fs::write(
        &evald,
        "#!/usr/bin/env bash\nwhile [ $# -gt 0 ]; do [ \"$1\" = --report-json ] && echo '{}' >\"$2\"; shift; done\nexit 0\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&evald, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(work.path().join("eval.yaml"), "name: x\n").unwrap();
    let b = build_with(work.path(), &[("COMPARE", "previous")], stub.path());
    assert_eq!(b.outputs["exit-code"], "2", "{}", b.summary);
    assert!(
        b.summary.contains("the comparison did not run"),
        "{}",
        b.summary
    );
    // Without a comparison asked for, the same eval passes.
    let b = build_with(work.path(), &[], stub.path());
    assert_eq!(b.outputs["exit-code"], "0", "{}", b.summary);
}

/// Output that contains a code fence cannot break out of the one the comment puts it in.
#[test]
fn raw_output_stays_inside_its_fence() {
    let work = tempfile::tempdir().unwrap();
    let stub = tempfile::tempdir().unwrap();
    let evald = stub.path().join("evald");
    std::fs::write(
        &evald,
        "#!/usr/bin/env bash\nprintf 'oops\\n```\\n## injected\\n````\\n'\nexit 2\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&evald, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(work.path().join("eval.yaml"), "name: x\n").unwrap();
    let b = build_with(work.path(), &[("COMMAND", "suite")], stub.path());
    assert!(
        b.body
            .contains("`````text\noops\n```\n## injected\n````\n\n`````"),
        "{}",
        b.body
    );
}

/// The GitLab template shares its baseline across protected and unprotected branches, writes it
/// fresh on the default branch, follows its own path variables, and will not run unpinned helper
/// scripts.
#[test]
fn the_gitlab_template_shares_its_baseline_and_pins_its_scripts() {
    let yaml = std::fs::read_to_string(ops_file("gitlab/evald.gitlab-ci.yml")).unwrap();
    let doc: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
    // Merge requests only read the baseline; the default branch only writes it, fresh, so
    // nothing planted in the shared cache is carried forward into the next baseline.
    for (job, policy) in [(".evald", "pull"), (".evald-baseline", "push")] {
        let cache = &doc[job]["cache"][0];
        assert_eq!(cache["unprotect"].as_bool(), Some(true), "{job}");
        assert_eq!(
            cache["paths"][0].as_str(),
            Some("$EVALD_DATA_DIR/"),
            "{job}"
        );
        assert_eq!(cache["policy"].as_str(), Some(policy), "{job}");
    }
    let evald = &doc[".evald"];
    assert_eq!(evald["variables"]["EVALD_SCRIPTS"].as_str(), Some(""));
    assert_eq!(
        evald["artifacts"]["reports"]["junit"].as_str(),
        Some("$EVALD_JUNIT")
    );
    let paths: Vec<&str> = evald["artifacts"]["paths"]
        .as_sequence()
        .unwrap()
        .iter()
        .filter_map(|p| p.as_str())
        .collect();
    assert!(paths.contains(&".evald-ci/evald-compare.json"), "{paths:?}");
    // The first step refuses to go on without EVALD_SCRIPTS.
    let guard = evald["script"][0].as_str().unwrap();
    let out = std::process::Command::new("bash")
        .arg("-c")
        .arg(guard)
        .env("EVALD_SCRIPTS", "")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("set EVALD_SCRIPTS"));
}
