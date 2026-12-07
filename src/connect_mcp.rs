//! `evald connect --mcp <tool>`: register evald's MCP server with a coding agent and install the
//! skill pack, so that setting evald up for an agent is one command (ROADMAP 5.6).
//!
//! **Registration** goes through the tool's own command where it has one, so the entry is written
//! in the format that version of the tool reads:
//! `claude mcp add --scope project` (`.mcp.json`), `codex mcp add` (Codex keeps MCP servers in
//! `~/.codex/config.toml`) and `gemini mcp add --scope project` (`.gemini/settings.json`). An
//! earlier `evald` entry is removed first, so a rerun replaces it. A tool that is not installed
//! gets the command printed instead. Cursor has no such command: `evald` is merged into
//! `.cursor/mcp.json`.
//!
//! **The skill pack** is four short guides: curating a dataset, writing an evaluator, reading a
//! comparison and calibrating a judge. They go where the tool reads skills, as `SKILL.md` files:
//! `.claude/skills/` for Claude Code, `.agents/skills/` for Codex and Gemini CLI (both read it).
//! Cursor gets them as rules in `.cursor/rules/`. They are evald's files: a rerun rewrites them.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// The tools `evald connect --mcp` sets up.
pub const TOOLS: [&str; 4] = ["claude-code", "codex", "gemini-cli", "cursor"];

/// The name evald's server is registered under.
pub const SERVER: &str = "evald";

/// The skill pack: each guide's name and its `SKILL.md`, frontmatter included.
pub const SKILLS: [(&str, &str); 4] = [
    (
        "evald-curate-dataset",
        include_str!("skills/evald-curate-dataset.md"),
    ),
    (
        "evald-write-evaluator",
        include_str!("skills/evald-write-evaluator.md"),
    ),
    (
        "evald-read-compare",
        include_str!("skills/evald-read-compare.md"),
    ),
    (
        "evald-calibrate-judge",
        include_str!("skills/evald-calibrate-judge.md"),
    ),
];

/// How evald is registered with a tool.
#[derive(Debug, Clone, PartialEq)]
pub enum Register {
    /// Run the tool's own commands in the project directory: `remove` (its failure ignored: there
    /// may be nothing to remove), then `add`.
    Command {
        program: &'static str,
        remove: Vec<String>,
        add: Vec<String>,
        /// Where the tool keeps the entry, for the report.
        writes: &'static str,
    },
    /// Set `mcpServers.evald` in this JSON file, keeping everything else in it.
    JsonFile {
        path: PathBuf,
        server: serde_json::Value,
    },
}

/// What `evald connect --mcp <tool>` does for one tool.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub tool: &'static str,
    pub register: Register,
    /// Each skill file and its content.
    pub skills: Vec<(PathBuf, String)>,
}

/// The plan for `tool`, with evald's MCP endpoint at `url` and the project at `dir`. With
/// `token_env`, the tool sends `Authorization: Bearer` with the token read from that variable;
/// the token itself is never written.
pub fn plan(tool: &str, url: &str, token_env: Option<&str>, dir: &Path) -> anyhow::Result<Plan> {
    let bearer = |reference: String| format!("Authorization: Bearer {reference}");
    let header = |reference: String| -> Vec<String> { vec!["--header".into(), bearer(reference)] };
    let s = |v: &[&str]| -> Vec<String> { v.iter().map(|a| a.to_string()).collect() };
    let (tool, register, skills_dir) = match tool {
        "claude-code" => {
            let mut add = s(&["mcp", "add", "--scope", "project", "--transport", "http"]);
            add.extend(s(&[SERVER, url]));
            if let Some(var) = token_env {
                add.extend(header(format!("${{{var}}}")));
            }
            let register = Register::Command {
                program: "claude",
                remove: s(&["mcp", "remove", "--scope", "project", SERVER]),
                add,
                writes: ".mcp.json",
            };
            ("claude-code", register, Some(dir.join(".claude/skills")))
        }
        "codex" => {
            let mut add = s(&["mcp", "add", SERVER, "--url", url]);
            if let Some(var) = token_env {
                add.extend(s(&["--bearer-token-env-var", var]));
            }
            let register = Register::Command {
                program: "codex",
                remove: s(&["mcp", "remove", SERVER]),
                add,
                writes: "~/.codex/config.toml",
            };
            ("codex", register, Some(dir.join(".agents/skills")))
        }
        "gemini-cli" | "gemini" => {
            let mut add = s(&["mcp", "add", "--scope", "project", "--transport", "http"]);
            add.extend(s(&[SERVER, url]));
            if let Some(var) = token_env {
                add.extend(header(format!("${{{var}}}")));
            }
            let register = Register::Command {
                program: "gemini",
                remove: s(&["mcp", "remove", "--scope", "project", SERVER]),
                add,
                writes: ".gemini/settings.json",
            };
            ("gemini-cli", register, Some(dir.join(".agents/skills")))
        }
        "cursor" => {
            let mut server = serde_json::json!({ "url": url });
            if let Some(var) = token_env {
                server["headers"] =
                    serde_json::json!({ "Authorization": format!("Bearer ${{env:{var}}}") });
            }
            let register = Register::JsonFile {
                path: dir.join(".cursor/mcp.json"),
                server,
            };
            ("cursor", register, None)
        }
        other => anyhow::bail!("connect --mcp sets up {}, not {other:?}", TOOLS.join(", ")),
    };
    let skills = match skills_dir {
        Some(root) => SKILLS
            .iter()
            .map(|(name, body)| (root.join(name).join("SKILL.md"), body.to_string()))
            .collect(),
        None => SKILLS
            .iter()
            .map(|(name, body)| {
                let path = dir.join(".cursor/rules").join(format!("{name}.mdc"));
                (path, cursor_rule(body))
            })
            .collect(),
    };
    Ok(Plan {
        tool,
        register,
        skills,
    })
}

/// A skill as a Cursor rule: its description in the rule's frontmatter, applied when relevant
/// rather than always.
fn cursor_rule(skill: &str) -> String {
    let (front, body) = split_frontmatter(skill);
    let description = front
        .lines()
        .find_map(|l| l.strip_prefix("description:"))
        .map(str::trim)
        .unwrap_or_default();
    format!("---\ndescription: {description}\nalwaysApply: false\n---\n{body}")
}

/// A `SKILL.md`'s frontmatter (between the `---` lines) and the rest.
pub fn split_frontmatter(skill: &str) -> (&str, &str) {
    let Some(rest) = skill.strip_prefix("---\n") else {
        return ("", skill);
    };
    match rest.split_once("\n---\n") {
        Some((front, body)) => (front, body),
        None => ("", skill),
    }
}

/// `program` and `args` as a shell would take them, for a command to run by hand.
fn shell_line(program: &str, args: &[String]) -> String {
    let quote = |a: &str| {
        if a.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=@".contains(c))
        {
            a.to_string()
        } else {
            format!("'{}'", a.replace('\'', r"'\''"))
        }
    };
    std::iter::once(program.to_string())
        .chain(args.iter().map(|a| quote(a)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// What [`apply`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    /// One line per file written and for the registration.
    pub report: String,
    /// The tool's own command ran and refused, with what it said: the skills are installed, the
    /// server is not registered.
    pub refused: Option<String>,
}

/// Carry out `plan` in `dir` (or, with `dry_run`, only say what it would do), and report what
/// happened. The skills are written first, so a tool that refuses the registration still has
/// them.
pub fn apply(plan: &Plan, dir: &Path, dry_run: bool) -> anyhow::Result<Applied> {
    let mut out = String::new();
    let done = |report: String| {
        Ok(Applied {
            report,
            refused: None,
        })
    };
    let shown = |p: &Path| p.strip_prefix(dir).unwrap_or(p).display().to_string();
    for (path, content) in &plan.skills {
        let state = match std::fs::read_to_string(path) {
            Ok(old) if old == *content => "unchanged",
            Ok(_) => "updated",
            Err(_) => "wrote",
        };
        if !dry_run && state != "unchanged" {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| anyhow::anyhow!("creating {}: {e}", parent.display()))?;
            }
            std::fs::write(path, content)
                .map_err(|e| anyhow::anyhow!("writing {}: {e}", path.display()))?;
        }
        let state = match (dry_run, state) {
            (true, "wrote") => "would write",
            (true, "updated") => "would update",
            (_, state) => state,
        };
        let _ = writeln!(out, "skill  {}  ({state})", shown(path));
    }
    match &plan.register {
        Register::Command {
            program,
            remove,
            add,
            writes,
        } => {
            let line = shell_line(program, add);
            if dry_run {
                let _ = writeln!(out, "would run, in {}: {line}", dir.display());
                return done(out);
            }
            let run = |args: &[String]| {
                std::process::Command::new(program)
                    .args(args)
                    .current_dir(dir)
                    .output()
            };
            // Nothing to remove is the usual case on a first run; its answer does not matter.
            match run(remove) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let _ = writeln!(
                        out,
                        "{program} is not on PATH: register evald yourself, in {}:\n  {line}",
                        dir.display()
                    );
                    return done(out);
                }
                _ => {}
            }
            let ran = run(add).map_err(|e| anyhow::anyhow!("running {program}: {e}"))?;
            if !ran.status.success() {
                let said = [&ran.stderr, &ran.stdout]
                    .iter()
                    .map(|b| String::from_utf8_lossy(b).trim().to_string())
                    .filter(|t| !t.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                let _ = writeln!(out, "mcp    {SERVER} NOT registered: `{line}` failed");
                return Ok(Applied {
                    report: out,
                    refused: Some(format!("{program} ({}): {said}", ran.status)),
                });
            }
            let _ = writeln!(
                out,
                "mcp    {SERVER} registered with {program} ({writes}): {line}"
            );
        }
        Register::JsonFile { path, server } => {
            let mut doc = match std::fs::read_to_string(path) {
                Ok(text) => serde_json::from_str::<serde_json::Value>(&text).map_err(|e| {
                    anyhow::anyhow!(
                        "{} is not JSON ({e}); left as it is: add `{SERVER}` to its mcpServers by hand",
                        path.display()
                    )
                })?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
                // A file that is there but cannot be read (not UTF-8, no read permission) is
                // someone's configuration: never written over.
                Err(e) => anyhow::bail!(
                    "reading {} ({e}); left as it is: add `{SERVER}` to its mcpServers by hand",
                    path.display()
                ),
            };
            anyhow::ensure!(
                doc.is_object(),
                "{} does not hold a JSON object; left as it is",
                path.display()
            );
            if !doc["mcpServers"].is_object() {
                doc["mcpServers"] = serde_json::json!({});
            }
            doc["mcpServers"][SERVER] = server.clone();
            if dry_run {
                let _ = writeln!(out, "would set mcpServers.{SERVER} in {}", shown(path));
                return done(out);
            }
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| anyhow::anyhow!("creating {}: {e}", parent.display()))?;
            }
            let text = serde_json::to_string_pretty(&doc)? + "\n";
            std::fs::write(path, text)
                .map_err(|e| anyhow::anyhow!("writing {}: {e}", path.display()))?;
            let _ = writeln!(out, "mcp    {SERVER} set in {}", shown(path));
        }
    }
    done(out)
}

/// `evald connect --mcp <tool>`: set the tool up in `dir` and print what was done and what is
/// left to do.
pub fn command(
    tool: &str,
    url: &str,
    token_env: Option<&str>,
    dir: &Path,
    dry_run: bool,
) -> anyhow::Result<()> {
    let plan = plan(tool, url, token_env, dir)?;
    let applied = apply(&plan, dir, dry_run)?;
    print!("{}", applied.report);
    if let Some(said) = applied.refused {
        anyhow::bail!(
            "{} did not register evald; the skills are installed. It said:\n{said}",
            plan.tool
        );
    }
    if dry_run {
        return Ok(());
    }
    println!(
        "\nNext: run evald's server ({url}) with `evald serve`, which lets the agent read. To \
         let it curate datasets, label, backtest monitors and run evals, start it with \
         `--mcp-allow-writes=datasets,scores,monitors,evals`. Then restart {} so it loads the \
         server and the skills.",
        plan.tool
    );
    if plan.tool == "claude-code" {
        println!("Claude Code asks you to approve the project's evald server when it starts.");
    }
    if plan.tool == "codex" {
        println!("Codex reads a project's skills from .agents/skills.");
    }
    if plan.tool == "cursor" {
        println!("In Cursor, turn the evald server on under Settings, MCP.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "http://127.0.0.1:4318/mcp";

    #[test]
    fn each_skill_has_the_frontmatter_the_tools_read() {
        for (name, skill) in SKILLS {
            let (front, body) = split_frontmatter(skill);
            let keys: Vec<&str> = front
                .lines()
                .filter_map(|l| l.split_once(':').map(|(k, _)| k.trim()))
                .collect();
            // The Agent Skills keys only: Codex refuses a SKILL.md with others.
            assert_eq!(keys, ["name", "description"], "{name}");
            assert!(front.contains(&format!("name: {name}\n")), "{name}");
            let description = front.lines().nth(1).unwrap()["description:".len()..].trim();
            assert!(
                (20..=1024).contains(&description.len()),
                "{name}: {}",
                description.len()
            );
            assert!(
                name.chars().all(|c| c.is_ascii_lowercase() || c == '-'),
                "{name}"
            );
            assert!(body.trim_start().starts_with("# "), "{name}");
        }
    }

    #[test]
    fn each_tool_gets_its_own_command_and_skill_directory() {
        let dir = Path::new("/repo");
        let claude = plan("claude-code", URL, Some("EVALD_TOKEN"), dir).unwrap();
        assert_eq!(
            claude.register,
            Register::Command {
                program: "claude",
                remove: ["mcp", "remove", "--scope", "project", "evald"]
                    .map(String::from)
                    .to_vec(),
                add: [
                    "mcp",
                    "add",
                    "--scope",
                    "project",
                    "--transport",
                    "http",
                    "evald",
                    URL,
                    "--header",
                    "Authorization: Bearer ${EVALD_TOKEN}",
                ]
                .map(String::from)
                .to_vec(),
                writes: ".mcp.json",
            }
        );
        assert_eq!(
            claude.skills[0].0,
            Path::new("/repo/.claude/skills/evald-curate-dataset/SKILL.md")
        );

        let codex = plan("codex", URL, Some("EVALD_TOKEN"), dir).unwrap();
        let Register::Command { add, .. } = &codex.register else {
            panic!()
        };
        assert_eq!(
            add,
            &[
                "mcp",
                "add",
                "evald",
                "--url",
                URL,
                "--bearer-token-env-var",
                "EVALD_TOKEN"
            ]
            .map(String::from)
            .to_vec()
        );
        assert_eq!(
            codex.skills[1].0,
            Path::new("/repo/.agents/skills/evald-write-evaluator/SKILL.md")
        );

        let gemini = plan("gemini", URL, None, dir).unwrap();
        assert_eq!(gemini.tool, "gemini-cli");
        let Register::Command { program, add, .. } = &gemini.register else {
            panic!()
        };
        assert_eq!(*program, "gemini");
        assert!(
            !add.contains(&"--header".to_string()),
            "no token, no header"
        );
        assert!(gemini.skills[0].0.starts_with("/repo/.agents/skills"));

        let cursor = plan("cursor", URL, Some("EVALD_TOKEN"), dir).unwrap();
        assert_eq!(
            cursor.register,
            Register::JsonFile {
                path: PathBuf::from("/repo/.cursor/mcp.json"),
                server: serde_json::json!({
                    "url": URL,
                    "headers": { "Authorization": "Bearer ${env:EVALD_TOKEN}" },
                }),
            }
        );
        let (path, rule) = &cursor.skills[3];
        assert_eq!(
            path,
            Path::new("/repo/.cursor/rules/evald-calibrate-judge.mdc")
        );
        assert!(
            rule.starts_with("---\ndescription: Check whether"),
            "{rule}"
        );
        assert!(
            rule.contains("\nalwaysApply: false\n---\n\n# Calibrate"),
            "{rule}"
        );

        let err = plan("vim", URL, None, dir).unwrap_err().to_string();
        assert!(
            err.contains("claude-code, codex, gemini-cli, cursor"),
            "{err}"
        );
    }

    #[test]
    fn cursor_keeps_the_servers_already_in_its_file_and_a_rerun_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".cursor/mcp.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            r#"{"mcpServers":{"other":{"command":"x"},"evald":{"url":"http://old/mcp"}},"keep":1}"#,
        )
        .unwrap();
        let p = plan("cursor", URL, None, dir.path()).unwrap();

        let dry = apply(&p, dir.path(), true).unwrap().report;
        assert!(dry.contains("would set mcpServers.evald"), "{dry}");
        assert!(
            !dir.path().join(".cursor/rules").exists(),
            "a dry run writes nothing"
        );

        let out = apply(&p, dir.path(), false).unwrap().report;
        assert!(out.contains("(wrote)"), "{out}");
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(doc["mcpServers"]["other"]["command"], "x");
        assert_eq!(doc["mcpServers"]["evald"]["url"], URL);
        assert_eq!(doc["keep"], 1);
        assert_eq!(
            std::fs::read_dir(dir.path().join(".cursor/rules"))
                .unwrap()
                .count(),
            4
        );

        let again = apply(&p, dir.path(), false).unwrap().report;
        assert_eq!(again.matches("(unchanged)").count(), 4, "{again}");

        std::fs::write(&file, "not json").unwrap();
        let err = apply(&p, dir.path(), false).unwrap_err().to_string();
        assert!(err.contains("is not JSON"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "not json",
            "left as it was"
        );

        // A file that cannot be read as text is not taken for a missing one and written over.
        let latin1 = b"{\"mcpServers\":{\"caf\xe9\":{\"command\":\"x\"}}}".to_vec();
        std::fs::write(&file, &latin1).unwrap();
        let err = apply(&p, dir.path(), false).unwrap_err().to_string();
        assert!(err.contains("left as it is"), "{err}");
        assert_eq!(std::fs::read(&file).unwrap(), latin1, "left as it was");
    }

    #[test]
    fn a_command_to_run_by_hand_is_quoted_for_a_shell() {
        let line = shell_line(
            "claude",
            &[
                "mcp".into(),
                "add".into(),
                "Authorization: Bearer ${T}".into(),
            ],
        );
        assert_eq!(line, "claude mcp add 'Authorization: Bearer ${T}'");
    }

    /// The guides' examples are evald's own: the eval config loads, and the queries run.
    #[tokio::test]
    async fn the_guides_examples_work_against_evald() {
        let (_, guide) = SKILLS[1];
        let yaml = guide
            .split("```yaml\n")
            .nth(1)
            .and_then(|r| r.split("```").next())
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("eval.yaml");
        std::fs::write(&config, yaml).unwrap();
        let loaded = crate::eval::load_config(&config).unwrap();
        assert_eq!(loaded.judges.len(), 1);
        assert_eq!(loaded.evaluators.len(), 3);

        let store = crate::Store::open(
            &dir.path().join("data"),
            crate::StoreConfig {
                compact_interval: None,
                ..crate::StoreConfig::default()
            },
        )
        .unwrap();
        let (spans, scores) = crate::demo::build(1_900_000_000_000_000_000).unwrap();
        store.ingest_batch(spans, &scores).await.unwrap();
        let (_, guide) = SKILLS[0];
        let block = guide
            .split("```sql\n")
            .nth(1)
            .and_then(|r| r.split("```").next())
            .unwrap();
        let queries: Vec<String> = block
            .split("\n\n")
            .map(|q| {
                q.lines()
                    .filter(|l| !l.trim_start().starts_with("--"))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect();
        assert_eq!(queries.len(), 2);
        for q in &queries {
            crate::sql::query(&store, q, 100)
                .await
                .unwrap_or_else(|e| panic!("{q}: {e:#}"));
        }
    }
}
