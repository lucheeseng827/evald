//! `evald connect --mcp <tool>` through the binary (ROADMAP 5.6). The tools' own commands are
//! stand-ins on `PATH` that record the directory and arguments they were run with; the commands
//! were checked against the real tools by hand (Claude Code 2.1.325, Codex 0.169.0, Gemini CLI
//! 0.68.0), as docs/CONFIG.md § evald connect --mcp says.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_evald");

/// A stand-in for `name` that appends `name|<dir>|<args>` to `$FAKE_LOG` and exits `code`.
fn stand_in(bin: &Path, name: &str, code: i32) {
    let path = bin.join(name);
    std::fs::write(
        &path,
        format!("#!/bin/sh\necho \"{name}|$(pwd -P)|$*\" >> \"$FAKE_LOG\"\nexit {code}\n"),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

struct Setup {
    _dir: tempfile::TempDir,
    bin: PathBuf,
    project: PathBuf,
    log: PathBuf,
}

fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    let project = dir.path().join("project");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    let log = dir.path().join("calls.log");
    Setup {
        project: project.canonicalize().unwrap(),
        _dir: dir,
        bin,
        log,
    }
}

fn connect(s: &Setup, tool: &str, extra: &[&str]) -> Output {
    let mut cmd = Command::new(BIN);
    for (key, _) in std::env::vars() {
        if key.starts_with("EVALD_") {
            cmd.env_remove(key);
        }
    }
    cmd.args([
        "connect",
        "--mcp",
        tool,
        "--otlp-http",
        "127.0.0.1:4999",
        "--dir",
    ])
    .arg(&s.project)
    .args(extra)
    // The stand-ins alone: a tool installed on this machine is never found instead. They use
    // only shell builtins, under an absolute `/bin/sh`.
    .env("PATH", &s.bin)
    .env("FAKE_LOG", &s.log)
    .output()
    .unwrap()
}

fn calls(s: &Setup) -> Vec<String> {
    std::fs::read_to_string(&s.log)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn skills_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|d| {
            d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

const PACK: [&str; 4] = [
    "evald-calibrate-judge",
    "evald-curate-dataset",
    "evald-read-compare",
    "evald-write-evaluator",
];

#[test]
fn each_tool_is_registered_through_its_own_command_and_gets_the_skills() {
    let url = "http://127.0.0.1:4999/mcp";
    for (tool, program, skills, remove, add) in [
        (
            "claude-code",
            "claude",
            ".claude/skills",
            "mcp remove --scope project evald".to_string(),
            format!("mcp add --scope project --transport http evald {url} --header Authorization: Bearer ${{EVALD_TOKEN}}"),
        ),
        (
            "codex",
            "codex",
            ".agents/skills",
            "mcp remove evald".to_string(),
            format!("mcp add evald --url {url} --bearer-token-env-var EVALD_TOKEN"),
        ),
        (
            "gemini-cli",
            "gemini",
            ".agents/skills",
            "mcp remove --scope project evald".to_string(),
            format!("mcp add --scope project --transport http evald {url} --header Authorization: Bearer ${{EVALD_TOKEN}}"),
        ),
    ] {
        let s = setup();
        stand_in(&s.bin, program, 0);
        let out = connect(&s, tool, &["--token-env", "EVALD_TOKEN"]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{tool}: {stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let dir = s.project.display();
        assert_eq!(
            calls(&s),
            [
                format!("{program}|{dir}|{remove}"),
                format!("{program}|{dir}|{add}")
            ],
            "{tool}"
        );
        assert_eq!(skills_in(&s.project.join(skills)), PACK, "{tool}");
        let skill =
            std::fs::read_to_string(s.project.join(skills).join(PACK[1]).join("SKILL.md")).unwrap();
        assert!(skill.starts_with("---\nname: evald-curate-dataset\ndescription: "), "{skill}");
        assert!(stdout.contains(&format!("evald registered with {program}")), "{stdout}");
        assert!(!stdout.contains("would"), "{stdout}");
    }
}

#[test]
fn a_tool_that_refuses_keeps_the_skills_and_fails_the_command() {
    let s = setup();
    stand_in(&s.bin, "gemini", 1);
    let out = connect(&s, "gemini-cli", &[]);
    assert!(!out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stdout.contains("evald NOT registered"), "{stdout}");
    assert!(
        stderr.contains("gemini-cli did not register evald; the skills are installed"),
        "{stderr}"
    );
    assert_eq!(skills_in(&s.project.join(".agents/skills")), PACK);
}

#[test]
fn a_tool_not_installed_gets_its_command_and_a_dry_run_changes_nothing() {
    let s = setup();
    let out = connect(&s, "claude-code", &[]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("claude is not on PATH: register evald yourself")
            && stdout.contains(
                "claude mcp add --scope project --transport http evald http://127.0.0.1:4999/mcp"
            ),
        "{stdout}"
    );
    assert_eq!(skills_in(&s.project.join(".claude/skills")), PACK);

    let s = setup();
    stand_in(&s.bin, "codex", 0);
    let out = connect(&s, "codex", &["--dry-run"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("would run, in"), "{stdout}");
    assert!(stdout.contains("(would write)"), "{stdout}");
    assert!(calls(&s).is_empty(), "nothing was run");
    assert!(
        std::fs::read_dir(&s.project).unwrap().next().is_none(),
        "nothing was written"
    );
}

#[test]
fn cursor_gets_its_mcp_json_and_its_rules() {
    let s = setup();
    let out = connect(&s, "cursor", &["--token-env", "EVALD_TOKEN"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mcp: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(s.project.join(".cursor/mcp.json")).unwrap())
            .unwrap();
    assert_eq!(
        mcp["mcpServers"]["evald"],
        serde_json::json!({
            "url": "http://127.0.0.1:4999/mcp",
            "headers": { "Authorization": "Bearer ${env:EVALD_TOKEN}" },
        })
    );
    let rules = skills_in(&s.project.join(".cursor/rules"));
    assert_eq!(rules, PACK.map(|p| format!("{p}.mdc")));
    // Without --mcp, connect still prints the telemetry snippet, and --dir needs --mcp.
    let out = Command::new(BIN)
        .args(["connect", "claude-code", "--dir", "x"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--mcp"));
}
