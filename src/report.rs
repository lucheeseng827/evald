//! The machine-readable CI report (`--report-json`): one versioned JSON document per `eval run`
//! or `eval compare`, for a pipeline to read instead of parsing the printed table.
//!
//! `schema` is `evald.report/v1`, and [`SCHEMA`] (docs/schemas/report-v1.schema.json) is its
//! JSON Schema. Within v1, fields are only added, so a consumer ignores fields it does not know;
//! a field renamed, removed or retyped is v2. A command that could not run still writes a
//! report, `{"passed": false, "error": …}`, and a comparison with nothing to compare with (`eval
//! compare previous` on an eval's first run) writes `{"passed": true, "skipped": …}`, so a
//! pipeline always has one to read.
//!
//! `--report-markdown` renders the same document as Markdown ([`markdown`]): the body of a pull
//! request comment, a merge-request note or a job summary. It is drawn from the JSON document
//! itself, so what a comment says and what the exit code says cannot disagree. It opens with
//! [`MARKER`], which is how `ops/pr-comment.sh` finds its own comment to edit on a re-run.

use std::path::Path;

use serde_json::{json, Value};

use crate::eval::{CompareOpts, CompareReport, RunReport};

/// The `schema` every report carries.
pub const VERSION: &str = "evald.report/v1";

/// The JSON Schema a v1 report validates against.
pub const SCHEMA: &str = include_str!("../docs/schemas/report-v1.schema.json");

fn header(kind: &str, passed: bool) -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    m.insert("schema".into(), VERSION.into());
    m.insert("kind".into(), kind.into());
    m.insert("evald_version".into(), env!("CARGO_PKG_VERSION").into());
    m.insert("passed".into(), passed.into());
    m
}

/// The report of an `eval run`.
pub fn run(report: &RunReport) -> Value {
    let mut m = header("eval_run", report.passed());
    m.insert("run_id".into(), report.run_id.clone().into());
    m.insert("name".into(), json!(report.name));
    m.insert("items".into(), report.item_count.into());
    m.insert(
        "evaluators".into(),
        report
            .aggregates
            .iter()
            .map(|a| {
                let mut e = json!({
                    "name": a.name,
                    "mean": a.mean,
                    "pass_rate": a.pass_rate,
                    "scored": a.scored,
                    "skipped": a.skipped,
                    "threshold": a.threshold,
                    "threshold_met": a.threshold_met,
                });
                // A categorical judge's items per label; no other evaluator has the key.
                if let Some(labels) = &a.labels {
                    e["labels"] = json!(labels);
                }
                e
            })
            .collect(),
    );
    m.insert(
        "slices".into(),
        report
            .slices
            .iter()
            .map(|s| {
                json!({
                    "key": s.key,
                    "value": s.value,
                    "evaluator": s.evaluator,
                    "items": s.n,
                    "mean": s.mean,
                })
            })
            .collect(),
    );
    Value::Object(m)
}

/// The report of an `eval compare`, with the gates it applied and whether they passed.
pub fn compare(report: &CompareReport, opts: &CompareOpts, passed: bool) -> Value {
    let mut m = header("eval_compare", passed);
    m.insert("run_a".into(), report.run_a.clone().into());
    m.insert("run_b".into(), report.run_b.clone().into());
    if let Some(facet) = &report.facet {
        m.insert("by".into(), facet.clone().into());
    }
    m.insert("alpha".into(), opts.alpha.into());
    m.insert(
        "gates".into(),
        json!({
            "fail_on_regression": opts.fail_on_regression,
            "tolerance": opts.tolerance,
            "significance": opts.significance,
            "non_inferior_margin": opts.non_inferior_margin,
            "same_dataset": opts.same_dataset,
        }),
    );
    m.insert(
        "evaluators".into(),
        report
            .rows
            .iter()
            .map(|r| {
                json!({
                    "name": r.evaluator,
                    "a": r.a,
                    "b": r.b,
                    "delta": r.delta,
                    "n_a": r.n_a,
                    "n_b": r.n_b,
                    "test": r.test.as_ref().map(crate::eval::TestUsed::name),
                    "p_value": r.signif.map(|s| s.p_two_sided),
                    "ci_low": r.signif.map(|s| s.ci_low),
                    "ci_high": r.signif.map(|s| s.ci_high),
                    "bootstrap_ci": r.bootstrap_ci.map(|(lo, hi)| [lo, hi]),
                    "regressed": r.is_regression(opts.tolerance),
                })
            })
            .collect(),
    );
    m.insert("judge_changes".into(), json!(report.judge_changes));
    m.insert("dataset_change".into(), json!(report.dataset_change));
    m.insert(
        "non_inferiority".into(),
        report
            .non_inferiority
            .iter()
            .map(crate::eval::NonInferiorRow::to_json)
            .collect(),
    );
    m.insert(
        "replay".into(),
        json!({ "a": report.replay_a, "b": report.replay_b }),
    );
    Value::Object(m)
}

/// The first line of every Markdown report: an HTML comment, invisible when rendered, that a CI
/// step searches for to edit its own comment in place rather than add another.
pub const MARKER: &str = "<!-- evald-report -->";

/// A comment platform's ceiling is 65,536 characters (GitHub); past this a report is cut, at a
/// line, with a note saying so.
const MARKDOWN_MAX: usize = 60_000;

/// Rows a Markdown table shows before it says how many more there are.
const ROWS_SHOWN: usize = 100;

/// A report as Markdown: a heading with the verdict, then the tables of a run or a comparison.
/// Every figure comes from the v1 document, the one `--report-json` writes.
pub fn markdown(doc: &Value) -> String {
    let mut out = String::new();
    let passed = doc["passed"].as_bool().unwrap_or(false);
    let kind = doc["kind"].as_str().unwrap_or("");
    let what = match kind {
        "eval_compare" => "eval compare",
        _ => "eval run",
    };
    out.push_str(MARKER);
    out.push('\n');
    if let Some(err) = doc["error"].as_str() {
        out.push_str(&format!(
            "### evald {what}: could not run\n\n{}",
            fenced("text", err)
        ));
        bound(&mut out);
        return out;
    }
    if let Some(why) = doc["skipped"].as_str() {
        out.push_str(&format!(
            "### evald {what}: ⚠️ skipped, nothing to compare with\n\n{}.\n\nNo comparison gate \
             was applied to this run. If you expected a baseline, check that the data directory \
             is restored from the default branch's last run.\n",
            cell(why)
        ));
        bound(&mut out);
        return out;
    }
    let verdict = if passed {
        "✅ passed"
    } else {
        "❌ the gate failed"
    };
    out.push_str(&format!("### evald {what}: {verdict}\n\n"));
    match kind {
        "eval_compare" => compare_markdown(doc, &mut out),
        _ => run_markdown(doc, &mut out),
    }
    out.push_str(&format!(
        "\n<sub>evald {} · `{}`</sub>\n",
        doc["evald_version"].as_str().unwrap_or("?"),
        doc["schema"].as_str().unwrap_or(VERSION)
    ));
    bound(&mut out);
    out
}

/// `text` in a code fence that it cannot close: longer than any run of backticks in it.
fn fenced(info: &str, text: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat((longest + 1).max(3));
    format!("{fence}{info}\n{}\n{fence}\n", text.trim_end_matches('\n'))
}

/// Cut `out` to [`MARKDOWN_MAX`] bytes: at a line, never inside a character, and with any code
/// fence or `<details>` the cut left open closed again, so the note after it renders as text.
/// The closers and the note count toward the limit.
fn bound(out: &mut String) {
    const NOTE: &str = "\n\n… cut to fit a comment; the full report is the `--report-json` file.\n";
    if out.len() <= MARKDOWN_MAX {
        return;
    }
    let room = MARKDOWN_MAX - NOTE.len();
    let mut budget = room;
    loop {
        let mut end = budget.min(out.len());
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        let cut = out[..end].rfind('\n').unwrap_or(end);
        let closers = closers(&out[..cut]);
        // A fence long enough for the text it holds is as long to close: cut earlier until the
        // closers fit too. Each pass cuts strictly earlier, so this ends.
        if cut + closers.len() <= room || cut == 0 {
            out.truncate(cut);
            out.push_str(&closers);
            out.push_str(NOTE);
            return;
        }
        budget = room.saturating_sub(closers.len()).min(cut - 1);
    }
}

/// What closes the code fence and the `<details>` elements left open at the end of `text`.
fn closers(text: &str) -> String {
    let mut fence: Option<String> = None;
    let mut details = 0usize;
    for line in text.lines() {
        let t = line.trim();
        match &fence {
            Some(f) if t.starts_with(f.as_str()) && t.chars().all(|c| c == '`') => fence = None,
            Some(_) => {}
            None if t.starts_with("```") => {
                fence = Some(t.chars().take_while(|&c| c == '`').collect());
            }
            None => {
                details += t.matches("<details").count();
                details = details.saturating_sub(t.matches("</details>").count());
            }
        }
    }
    let mut out = String::new();
    if let Some(f) = fence {
        out.push('\n');
        out.push_str(&f);
    }
    for _ in 0..details {
        out.push_str("\n</details>");
    }
    out
}

fn run_markdown(doc: &Value, out: &mut String) {
    let name = doc["name"]
        .as_str()
        .map(|n| format!("`{}` · ", cell(n)))
        .unwrap_or_default();
    out.push_str(&format!(
        "{name}run `{}` · {} item(s)\n\n",
        cell(doc["run_id"].as_str().unwrap_or("?")),
        doc["items"].as_u64().unwrap_or(0)
    ));
    out.push_str(
        "| Evaluator | Mean | Pass rate | Scored | Threshold | |\n|---|---:|---:|---:|---:|---|\n",
    );
    let evaluators = rows(&doc["evaluators"]);
    for e in evaluators.iter().take(ROWS_SHOWN) {
        let nothing_scored = e["scored"].as_u64() == Some(0);
        let (threshold, status) = match e["threshold"].as_f64() {
            // Nothing to judge: neither a pass nor a failure, as in the JUnit report.
            Some(t) if nothing_scored => (format!("≥ {t:.3}"), "skipped, nothing scored"),
            Some(t) if e["threshold_met"].as_bool() == Some(false) => {
                (format!("≥ {t:.3}"), "❌ below")
            }
            Some(t) => (format!("≥ {t:.3}"), "✅"),
            None => ("—".to_string(), ""),
        };
        let skipped = e["skipped"].as_u64().filter(|n| *n > 0);
        // A categorical judge: its mean is only the share of items labelled, so the row shows
        // its labels and their counts, most first, rather than a mean that reads as a score.
        let labels = e["labels"].as_object().map(|labels| {
            let mut counts: Vec<(&String, u64)> = labels
                .iter()
                .map(|(label, n)| (label, n.as_u64().unwrap_or(0)))
                .collect();
            counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
            counts
                .iter()
                .map(|(label, n)| format!("`{}` {n}", cell(label)))
                .collect::<Vec<_>>()
                .join(" · ")
        });
        let (mean, status) = match &labels {
            Some(l) if l.is_empty() => ("labels".to_string(), "none"),
            Some(l) => ("labels".to_string(), l.as_str()),
            None => (num(&e["mean"]), status),
        };
        out.push_str(&format!(
            "| `{}` | {} | {} | {}{} | {threshold} | {status} |\n",
            cell(e["name"].as_str().unwrap_or("?")),
            mean,
            pct(&e["pass_rate"]),
            e["scored"].as_u64().unwrap_or(0),
            skipped
                .map(|n| format!(" ({n} skipped)"))
                .unwrap_or_default(),
        ));
    }
    more(out, evaluators.len());
    let slices = rows(&doc["slices"]);
    if !slices.is_empty() {
        out.push_str("\n<details><summary>By slice</summary>\n\n| Slice | Evaluator | Items | Mean |\n|---|---|---:|---:|\n");
        for s in slices.iter().take(ROWS_SHOWN) {
            out.push_str(&format!(
                "| {}={} | `{}` | {} | {} |\n",
                cell(s["key"].as_str().unwrap_or("?")),
                cell(&scalar(&s["value"])),
                cell(s["evaluator"].as_str().unwrap_or("?")),
                s["items"].as_u64().unwrap_or(0),
                num(&s["mean"]),
            ));
        }
        more(out, slices.len());
        out.push_str("\n</details>\n");
    }
}

fn compare_markdown(doc: &Value, out: &mut String) {
    let alpha = doc["alpha"].as_f64().unwrap_or(0.05);
    let (a, b) = (
        cell(doc["run_a"].as_str().unwrap_or("?")),
        cell(doc["run_b"].as_str().unwrap_or("?")),
    );
    match doc["by"].as_str() {
        Some(by) => out.push_str(&format!(
            "{} `{a}` → `{b}`, on production traffic\n\n",
            cell(by)
        )),
        None => out.push_str(&format!("run A `{a}` → run B `{b}`\n\n")),
    }
    if let Some(change) = doc["dataset_change"].as_object() {
        let items = |k: &str| {
            change
                .get(k)
                .and_then(Value::as_u64)
                .map_or("?".into(), |n| n.to_string())
        };
        out.push_str(&format!(
            "> ⚠️ The runs were scored on **different test cases** ({} item(s) in A, {} in B): their deltas mix the system and the data.\n\n",
            items("items_a"),
            items("items_b")
        ));
    }
    let level = 100.0 * (1.0 - alpha);
    out.push_str(&format!(
        "| Evaluator | A | B | Δ (B − A) | {level:.0}% CI | Test | p | |\n|---|---:|---:|---:|---|---|---:|---|\n"
    ));
    let evaluators = rows(&doc["evaluators"]);
    for e in evaluators.iter().take(ROWS_SHOWN) {
        let ci = match (e["ci_low"].as_f64(), e["ci_high"].as_f64()) {
            (Some(lo), Some(hi)) => format!("[{lo:+.3}, {hi:+.3}]"),
            _ => match e["bootstrap_ci"].as_array().map(Vec::as_slice) {
                Some([lo, hi]) => format!(
                    "[{:+.3}, {:+.3}] (bootstrap)",
                    lo.as_f64().unwrap_or(0.0),
                    hi.as_f64().unwrap_or(0.0)
                ),
                _ => "—".into(),
            },
        };
        let delta = e["delta"]
            .as_f64()
            .map_or("—".into(), |d| format!("{d:+.3}"));
        let status = if e["regressed"].as_bool() == Some(true) {
            "▼ regressed"
        } else {
            ""
        };
        out.push_str(&format!(
            "| `{}` | {} | {} | {delta} | {ci} | {} | {} | {status} |\n",
            cell(e["name"].as_str().unwrap_or("?")),
            num(&e["a"]),
            num(&e["b"]),
            e["test"].as_str().unwrap_or("—"),
            e["p_value"]
                .as_f64()
                .map_or("—".into(), |p| format!("{p:.3}")),
        ));
    }
    more(out, evaluators.len());
    let ni = rows(&doc["non_inferiority"]);
    if !ni.is_empty() {
        let margin = doc["gates"]["non_inferior_margin"].as_f64();
        out.push_str(&format!(
            "\n**Non-inferiority**{}\n\n| Evaluator | Slice | Verdict | Pairs | Mean Δ | Lower bound | p |\n|---|---|---|---:|---:|---:|---:|\n",
            margin.map(|m| format!(" (margin {m})")).unwrap_or_default()
        ));
        for r in ni.iter().take(ROWS_SHOWN) {
            let slice = r["slice"].as_object().map_or("all".into(), |s| {
                format!(
                    "{}={}",
                    cell(s.get("key").and_then(Value::as_str).unwrap_or("?")),
                    cell(&s.get("value").map(scalar).unwrap_or_default())
                )
            });
            let verdict = match r["verdict"].as_str().unwrap_or("?") {
                "non-inferior" => "✅ non-inferior",
                "inferior" => "❌ inferior",
                v => v,
            };
            out.push_str(&format!(
                "| `{}` | {slice} | {verdict} | {} | {} | {} | {} |\n",
                cell(r["evaluator"].as_str().unwrap_or("?")),
                r["pairs"].as_u64().map_or("—".into(), |n| n.to_string()),
                r["mean_delta"]
                    .as_f64()
                    .map_or("—".into(), |d| format!("{d:+.3}")),
                r["lower_bound"]
                    .as_f64()
                    .map_or("—".into(), |d| format!("{d:+.3}")),
                r["p_value"]
                    .as_f64()
                    .map_or("—".into(), |p| format!("{p:.3}")),
            ));
        }
        more(out, ni.len());
    }
    let judges = rows(&doc["judge_changes"]);
    if !judges.is_empty() {
        out.push_str("\n**Judges changed between the runs**\n\n");
        for j in judges.iter().take(ROWS_SHOWN) {
            out.push_str(&format!(
                "- `{}`: {} `{}` → `{}`\n",
                cell(j["judge"].as_str().unwrap_or("?")),
                j["what"].as_str().unwrap_or("?"),
                cell(&scalar(&j["a"])),
                cell(&scalar(&j["b"])),
            ));
        }
    }
    let gates = &doc["gates"];
    let mut applied = Vec::new();
    if gates["fail_on_regression"].as_bool() == Some(true) {
        applied.push(format!(
            "fail on regression (tolerance {})",
            gates["tolerance"].as_f64().unwrap_or(0.0)
        ));
    }
    if gates["significance"].as_bool() == Some(true) {
        applied.push(format!("significant regressions only (α = {alpha})"));
    }
    if gates["non_inferior_margin"].as_f64().is_some() {
        applied.push("non-inferiority".to_string());
    }
    if gates["same_dataset"].as_bool() == Some(true) {
        applied.push("same test cases".to_string());
    }
    out.push_str(&format!(
        "\nGates: {}\n",
        if applied.is_empty() {
            "none (report only)".to_string()
        } else {
            applied.join(", ")
        }
    ));
}

/// A JSON array's elements, or none.
fn rows(v: &Value) -> Vec<Value> {
    v.as_array().cloned().unwrap_or_default()
}

fn more(out: &mut String, total: usize) {
    if total > ROWS_SHOWN {
        out.push_str(&format!(
            "\n… and {} more row(s) in the JSON report.\n",
            total - ROWS_SHOWN
        ));
    }
}

fn num(v: &Value) -> String {
    v.as_f64().map_or("—".into(), |x| format!("{x:.3}"))
}

fn pct(v: &Value) -> String {
    v.as_f64()
        .map_or("—".into(), |x| format!("{:.1} %", 100.0 * x))
}

/// A string as it is, anything else as its JSON text, `—` for null.
fn scalar(v: &Value) -> String {
    match v {
        Value::Null => "—".into(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Text that is safe inside a table cell and a code span: no pipe, newline or backtick from a
/// name or a metadata value can break the table.
fn cell(s: &str) -> String {
    s.replace(['\n', '\r'], " ")
        .replace('|', "\\|")
        .replace('`', "'")
}

/// The report of a command that could not run.
pub fn error(kind: &str, message: &str) -> Value {
    let mut m = header(kind, false);
    m.insert("error".into(), message.into());
    Value::Object(m)
}

/// The report of a comparison with nothing to compare with: `eval compare previous` on the first
/// run of an eval. The gate passed (there was none to fail), and `skipped` says why.
pub fn skipped(run_b: &str, why: &str) -> Value {
    let mut m = header("eval_compare", true);
    m.insert("run_b".into(), run_b.into());
    m.insert("skipped".into(), why.into());
    Value::Object(m)
}

/// Where a command writes its report: the v1 JSON document (`--report-json`), the same
/// document as Markdown (`--report-markdown`), and the JSON on stdout in place of the table
/// (`--json`).
#[derive(Debug, Clone, Copy, Default)]
pub struct Outputs<'a> {
    pub json: Option<&'a Path>,
    pub markdown: Option<&'a Path>,
    pub stdout: bool,
}

/// Write the report for `result` to `path` (nothing when `None`): built by `build` on success,
/// the error report otherwise. A report that cannot be written fails the command, unless the
/// command had already failed (then its own error is the one worth seeing).
pub fn write_after<T>(
    path: Option<&Path>,
    result: &anyhow::Result<T>,
    build: impl FnOnce(&T) -> Value,
    kind: &str,
) -> anyhow::Result<()> {
    let out = Outputs {
        json: path,
        markdown: None,
        stdout: false,
    };
    write_reports(out, result, build, kind)
}

/// [`write_after`] for every report asked for: one document, built once, written as JSON and
/// as Markdown.
pub fn write_reports<T>(
    out: Outputs<'_>,
    result: &anyhow::Result<T>,
    build: impl FnOnce(&T) -> Value,
    kind: &str,
) -> anyhow::Result<()> {
    if out.json.is_none() && out.markdown.is_none() && !out.stdout {
        return Ok(());
    }
    let doc = match result {
        Ok(v) => build(v),
        Err(e) => error(kind, &format!("{e:#}")),
    };
    if out.stdout {
        println!(
            "{}",
            serde_json::to_string_pretty(&doc).expect("plain data serializes")
        );
    }
    if let Some(path) = out.json {
        let text = serde_json::to_string_pretty(&doc).expect("plain data serializes") + "\n";
        write_file(path, &text, "--report-json", result.is_err())?;
    }
    if let Some(path) = out.markdown {
        write_file(path, &markdown(&doc), "--report-markdown", result.is_err())?;
    }
    Ok(())
}

fn write_file(path: &Path, text: &str, flag: &str, failed: bool) -> anyhow::Result<()> {
    match std::fs::write(path, text) {
        Ok(()) => Ok(()),
        Err(w) if failed => {
            eprintln!("evald: could not write {flag} {}: {w}", path.display());
            Ok(())
        }
        Err(w) => Err(anyhow::anyhow!("writing {flag} {}: {w}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name or a metadata value cannot break a table: a pipe, a newline or a backtick in it
    /// is neutralised in the cell.
    #[test]
    fn a_cell_cannot_break_its_table() {
        let doc = json!({
            "schema": VERSION, "kind": "eval_run", "evald_version": "0", "passed": true,
            "run_id": "r1", "name": "a|b\nc", "items": 1,
            "evaluators": [{"name": "x`y", "mean": 1.0, "pass_rate": 1.0, "scored": 1,
                            "skipped": 0, "threshold": null, "threshold_met": null}],
            "slices": [{"key": "k", "value": "v|w", "evaluator": "x", "items": 1, "mean": 1.0}],
        });
        let text = markdown(&doc);
        assert!(text.contains("`a\\|b c` · run `r1`"), "{text}");
        assert!(text.contains("| `x'y` |"), "{text}");
        assert!(text.contains("| k=v\\|w |"), "{text}");
    }

    /// A report with more rows than a comment holds says how many it left out, and a report
    /// longer than a comment is cut at a line with a note.
    #[test]
    fn a_long_report_is_bounded() {
        let evaluators: Vec<Value> = (0..150)
            .map(|i| json!({"name": format!("e{i}"), "mean": 0.5, "pass_rate": 0.5, "scored": 2}))
            .collect();
        let slices: Vec<Value> = (0..4000)
            .map(|i| json!({"key": "user", "value": format!("{i:0>40}"), "evaluator": "e", "items": 1, "mean": 0.5}))
            .collect();
        let doc = json!({
            "schema": VERSION, "kind": "eval_run", "evald_version": "0", "passed": true,
            "run_id": "r1", "items": 2, "evaluators": evaluators, "slices": slices,
        });
        let text = markdown(&doc);
        assert!(
            text.contains("… and 50 more row(s) in the JSON report."),
            "{}",
            &text[..2000]
        );
        assert!(text.len() <= MARKDOWN_MAX + 200, "{}", text.len());
        let small = json!({
            "schema": VERSION, "kind": "eval_run", "evald_version": "0", "passed": true,
            "run_id": "r1", "items": 2, "evaluators": [], "slices": [],
        });
        assert!(!markdown(&small).contains("… cut to fit"));
        let mut huge = small.clone();
        huge["name"] = json!("n".repeat(MARKDOWN_MAX));
        assert!(markdown(&huge).ends_with("the full report is the `--report-json` file.\n"));
    }

    #[test]
    fn a_cut_never_splits_a_character_and_closes_what_it_left_open() {
        // The limit falls on each byte of a multibyte character in turn.
        for shift in 0..4 {
            let mut s = format!("{}\n", "a".repeat(MARKDOWN_MAX - 10 + shift));
            s.push_str(&"✅".repeat(100));
            bound(&mut s);
            assert!(s.ends_with("the full report is the `--report-json` file.\n"));
            assert!(s.len() <= MARKDOWN_MAX + 100, "{}", s.len());
        }
        // A cut inside a fence and a <details> closes both before the note.
        let mut s = String::from("<details><summary>x</summary>\n\n````text\n");
        s.push_str(&"line ✅ → ≥\n".repeat(MARKDOWN_MAX / 10));
        bound(&mut s);
        let tail = &s[s.len() - 120..];
        assert!(tail.contains("\n````\n</details>\n\n… cut"), "{tail:?}");
        // An error whose text is all multibyte, longer than the limit, renders without a panic.
        let doc = error("eval_run", &"Δ".repeat(MARKDOWN_MAX));
        assert!(markdown(&doc).contains("… cut to fit"));
        // A fence as long as the text needs is as long to close, and the close fits too.
        let doc = error("eval_run", &"`".repeat(40_000));
        let text = markdown(&doc);
        assert!(text.len() <= MARKDOWN_MAX, "{}", text.len());
        assert!(text.ends_with("the full report is the `--report-json` file.\n"));
    }

    #[test]
    fn an_evaluator_that_scored_nothing_is_not_a_pass() {
        let doc = json!({
            "schema": VERSION, "kind": "eval_run", "evald_version": "0", "passed": true,
            "run_id": "r1", "items": 2, "slices": [],
            "evaluators": [{"name": "exact_match", "mean": 0.0, "pass_rate": 0.0, "scored": 0,
                            "skipped": 2, "threshold": 0.9, "threshold_met": true}],
        });
        let text = markdown(&doc);
        assert!(
            text.contains("| ≥ 0.900 | skipped, nothing scored |"),
            "{text}"
        );
        assert!(!text.contains("| ≥ 0.900 | ✅ |"), "{text}");
    }

    /// A categorical judge's row shows its labels and counts, most first, and no mean: its mean
    /// is only the share of items labelled, and 1.000 would read as a perfect score.
    #[test]
    fn a_categorical_row_shows_its_labels_not_a_mean() {
        let doc = json!({
            "schema": VERSION, "kind": "eval_run", "evald_version": "0", "passed": true,
            "run_id": "r1", "items": 3, "slices": [],
            "evaluators": [{"name": "why_failed", "mean": 1.0, "pass_rate": 1.0, "scored": 3,
                            "labels": {"looped": 1, "gave_up": 2}}],
        });
        let text = markdown(&doc);
        assert!(
            text.contains("| `why_failed` | labels | 100.0 % | 3 | — | `gave_up` 2 · `looped` 1 |"),
            "{text}"
        );
        assert!(!text.contains("1.000"), "{text}");
    }

    #[test]
    fn error_text_cannot_break_out_of_its_fence() {
        let doc = error("eval_run", "boom\n```\n## injected heading\n```");
        let text = markdown(&doc);
        assert!(
            text.contains("````text\nboom\n```\n## injected heading\n```\n````"),
            "{text}"
        );
    }

    #[test]
    fn a_comparison_by_version_names_the_versions_not_runs() {
        let doc = |by: Option<&str>| {
            let mut d = json!({
                "schema": VERSION, "kind": "eval_compare", "evald_version": "0", "passed": true,
                "run_a": "1.4.0", "run_b": "1.5.0", "alpha": 0.05, "gates": {},
                "evaluators": [], "judge_changes": [], "non_inferiority": [], "replay": null,
            });
            if let Some(by) = by {
                d["by"] = json!(by);
            }
            d
        };
        let text = markdown(&doc(Some("version")));
        assert!(
            text.contains("version `1.4.0` → `1.5.0`, on production traffic"),
            "{text}"
        );
        assert!(!text.contains("run A"), "{text}");
        assert!(markdown(&doc(None)).contains("run A `1.4.0` → run B `1.5.0`"));
    }

    #[test]
    fn a_skipped_comparison_says_so() {
        let text = markdown(&skipped("r2", "no earlier run of this eval"));
        assert!(text.starts_with(MARKER));
        assert!(
            text.contains("⚠️ skipped, nothing to compare with"),
            "{text}"
        );
        assert!(text.contains("No comparison gate was applied"), "{text}");
    }
}
