//! `evald review`: a thin queue for human labels (ROADMAP-0.6-1.0 §5.5, criterion S6.5).
//!
//! A queue is a set of targets and a rubric.
//! - The targets are the rows of a read-only query over `spans` and `scores`. Each row names a
//!   `span_id`, a `trace_id` or a `session_id`, tried in that order. Without a query, the
//!   targets are every trace evald did not write itself. `sample` keeps a fixed share of them.
//! - The rubric is the score names to label. Each is pass/fail (stored as 1 or 0) or a whole
//!   number in a range.
//!
//! A label is a human [`Score`] carrying its reviewer. It is stored under
//! `review:<target>:<name>:<reviewer>`, so relabelling replaces it. Its `num_value` is 1 or 0
//! for pass/fail, and for a range the fraction of the way up it (4 on `1..5` is 0.75), so it
//! compares with a judge's 0-1 score. `str_value` keeps what was typed. `eval calibrate` reads the
//! labels where they are, with no export step. It keeps one label per reviewer and target, and
//! measures how well the reviewers agree.
//!
//! The CLI (`evald review`) and the console's Review view (`POST /v1/review/queue`,
//! `POST /v1/review/labels`) call the same functions here.
//!
//! A sample is deterministic: two reviewers who run the same queue get the same items in the
//! same order, which is what lets their agreement be measured. This is not a labelling product:
//! there is no assignment and there are no tasks.

use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, Write};
use std::path::Path;

use datafusion::prelude::SessionContext;
use serde::{Deserialize, Serialize};

use crate::{DataType, Score, ScoreSource, ScoreTarget, Store};

/// Items in one queue, at most. A larger population needs a sample.
pub const MAX_ITEMS: usize = 1_000;
/// Rows the population query may return; a sample is drawn from them.
pub const MAX_POPULATION: usize = 100_000;
/// Score names in one rubric, at most.
pub const MAX_RUBRIC: usize = 20;
/// The population when no query is given: every trace evald did not write itself. A span sent
/// with no service name counts (`NULL NOT LIKE …` would leave it out).
pub const DEFAULT_SQL: &str =
    "SELECT DISTINCT trace_id FROM spans WHERE COALESCE(service_name, '') NOT LIKE 'evald.%'";
/// Characters of an input or output an item carries.
const FIELD_CHARS: usize = 8_000;
/// Characters of each shown in the terminal.
const SHOW_CHARS: usize = 1_200;
/// Ids per `IN (…)` list when an item's spans are looked up.
const CHUNK: usize = 200;

/// How a rubric item is answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Scale {
    /// Pass (stored as 1) or fail (stored as 0).
    Pass,
    /// A whole number from `min` to `max`.
    Range { min: i64, max: i64 },
}

/// One score name to label, and how.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RubricItem {
    pub name: String,
    pub scale: Scale,
    /// As it is written: `correct=pass`, `helpful=1..5`.
    pub spec: String,
}

impl RubricItem {
    /// `name`, `name=pass` or `name=MIN..MAX`.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let spec = spec.trim();
        let (name, scale) = match spec.split_once('=') {
            Some((n, s)) => (n.trim(), s.trim()),
            None => (spec, "pass"),
        };
        check_name(name)?;
        let scale = if scale.eq_ignore_ascii_case("pass") {
            Scale::Pass
        } else {
            let bad = || format!("rubric {spec:?}: the scale is `pass` or a range like `1..5`");
            let (a, b) = scale.split_once("..").ok_or_else(bad)?;
            let min: i64 = a.trim().parse().map_err(|_| bad())?;
            let max: i64 = b.trim().parse().map_err(|_| bad())?;
            if min >= max || max - min > 100 {
                return Err(format!(
                    "rubric {spec:?}: a range runs from a smaller to a larger whole number, \
                     at most 100 apart"
                ));
            }
            Scale::Range { min, max }
        };
        let spec = match scale {
            Scale::Pass => format!("{name}=pass"),
            Scale::Range { min, max } => format!("{name}={min}..{max}"),
        };
        Ok(RubricItem {
            name: name.to_string(),
            scale,
            spec,
        })
    }

    /// The value a reviewer typed: `p`, `pass`, `y` or `1` / `f`, `fail`, `n` or `0`; or a
    /// whole number in the range.
    pub fn read(&self, typed: &str) -> Result<f64, String> {
        let t = typed.trim().to_ascii_lowercase();
        match self.scale {
            Scale::Pass => match t.as_str() {
                "p" | "pass" | "y" | "yes" | "1" => Ok(1.0),
                "f" | "fail" | "n" | "no" | "0" => Ok(0.0),
                _ => Err(format!("{}: type p (pass) or f (fail)", self.name)),
            },
            Scale::Range { min, max } => match t.parse::<i64>() {
                Ok(v) if (min..=max).contains(&v) => Ok(v as f64),
                _ => Err(format!(
                    "{}: type a whole number from {min} to {max}",
                    self.name
                )),
            },
        }
    }

    /// A value sent as a number: 0 or 1 for pass/fail, a whole number in the range otherwise.
    pub fn check(&self, v: f64) -> Result<f64, String> {
        let ok = match self.scale {
            Scale::Pass => v == 0.0 || v == 1.0,
            Scale::Range { min, max } => v.fract() == 0.0 && v >= min as f64 && v <= max as f64,
        };
        if ok {
            Ok(v)
        } else {
            Err(match self.scale {
                Scale::Pass => format!("{}: a pass/fail label is 1 or 0 (got {v})", self.name),
                Scale::Range { min, max } => {
                    format!(
                        "{}: a whole number from {min} to {max} (got {v})",
                        self.name
                    )
                }
            })
        }
    }

    /// What to type, for a prompt.
    pub fn hint(&self) -> String {
        match self.scale {
            Scale::Pass => "p/f".to_string(),
            Scale::Range { min, max } => format!("{min}-{max}"),
        }
    }

    fn show(&self, v: f64) -> String {
        match self.scale {
            Scale::Pass if v >= 1.0 => "pass".to_string(),
            Scale::Pass => "fail".to_string(),
            Scale::Range { .. } => format!("{v}"),
        }
    }

    fn data_type(&self) -> DataType {
        match self.scale {
            Scale::Pass => DataType::Boolean,
            Scale::Range { .. } => DataType::Numeric,
        }
    }

    /// The value stored for a typed one: 1 or 0 for pass/fail; for a range, the fraction of
    /// the way up it (4 on `1..5` is 0.75), so a label compares with a judge's 0-1 score.
    pub fn stored(&self, typed: f64) -> f64 {
        match self.scale {
            Scale::Pass => typed,
            Scale::Range { min, max } => (typed - min as f64) / (max - min) as f64,
        }
    }

    /// The typed value a stored one came from.
    pub fn typed(&self, stored: f64) -> f64 {
        match self.scale {
            Scale::Pass => stored,
            Scale::Range { min, max } => (min as f64 + stored * (max - min) as f64).round(),
        }
    }
}

/// A rubric from its specs; one spec may hold several, comma-separated.
pub fn parse_rubric(specs: &[String]) -> Result<Vec<RubricItem>, String> {
    let mut out: Vec<RubricItem> = Vec::new();
    for part in specs.iter().flat_map(|s| s.split(',')) {
        if part.trim().is_empty() {
            continue;
        }
        let item = RubricItem::parse(part)?;
        if out.iter().any(|o| o.name == item.name) {
            return Err(format!("rubric: {:?} is named twice", item.name));
        }
        out.push(item);
    }
    if out.is_empty() {
        return Err("a rubric names at least one score, e.g. --rubric correct=pass".into());
    }
    if out.len() > MAX_RUBRIC {
        return Err(format!("a rubric names at most {MAX_RUBRIC} scores"));
    }
    Ok(out)
}

fn check_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if ok {
        Ok(())
    } else {
        Err(format!(
            "rubric: {name:?} is not a score name (1-64 letters, digits, `_`, `-` or `.`)"
        ))
    }
}

/// A reviewer's name: 1-64 letters, digits, spaces, `.`, `_`, `-` or `@`, trimmed.
pub fn check_reviewer(reviewer: &str) -> Result<String, String> {
    let r = reviewer.trim();
    let ok = !r.is_empty()
        && r.len() <= 64
        && r.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-' | '@'));
    if ok {
        Ok(r.to_string())
    } else {
        Err(format!(
            "reviewer {reviewer:?}: a name of 1-64 letters, digits, spaces, `.`, `_`, `-` or `@`"
        ))
    }
}

/// What a queue is made of.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Spec {
    /// The population: a read-only query whose rows name a `span_id`, `trace_id` or
    /// `session_id`. [`DEFAULT_SQL`] when absent.
    #[serde(default)]
    pub sql: Option<String>,
    /// Keep this many of the population, chosen by a hash of each target: the same ones for
    /// everyone, in the same order.
    #[serde(default)]
    pub sample: Option<usize>,
    /// The score names to label: `correct=pass`, `helpful=1..5`.
    pub rubric: Vec<String>,
    pub reviewer: String,
    /// Keep the items this reviewer has already labelled in full.
    #[serde(default)]
    pub all: bool,
}

/// One target to label, with what a reviewer needs to judge it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Item {
    #[serde(flatten)]
    pub target: ScoreTarget,
    /// The span's name; for a trace or session, its first root span's.
    pub name: Option<String>,
    pub model: Option<String>,
    /// The span's input; for a trace or session, its first root span's.
    pub input: Option<String>,
    /// The span's output; for a trace its root span's, for a session its last root span's.
    pub output: Option<String>,
    /// Spans in the target (1 for a span), and how many have an error status.
    pub spans: u64,
    pub errors: u64,
    /// Whether the store holds the target: a query over `scores` can name one it does not.
    pub found: bool,
    /// This reviewer's labels on it so far, by score name, as typed (`4` on `1..5`).
    pub labels: BTreeMap<String, f64>,
}

/// A queue, ready to label.
#[derive(Debug, Clone, Serialize)]
pub struct Queue {
    pub reviewer: String,
    pub rubric: Vec<RubricItem>,
    pub items: Vec<Item>,
    /// Targets the query named, before any sample.
    pub population: usize,
    /// Targets in the queue (the sample, or the population).
    pub queued: usize,
    /// Of those, the ones this reviewer has labelled in full.
    pub done: usize,
}

/// Build the queue a [`Spec`] names, as `spec.reviewer` sees it.
pub async fn queue(store: &Store, spec: &Spec) -> anyhow::Result<Queue> {
    let rubric = parse_rubric(&spec.rubric).map_err(anyhow::Error::msg)?;
    let reviewer = check_reviewer(&spec.reviewer).map_err(anyhow::Error::msg)?;
    if let Some(n) = spec.sample {
        anyhow::ensure!(
            (1..=MAX_ITEMS).contains(&n),
            "a sample takes 1 to {MAX_ITEMS} items (got {n})"
        );
    }
    let ctx = crate::sql::context(store).await?;
    let sql = spec
        .sql
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_SQL);
    let res = crate::sql::run(&ctx, sql, MAX_POPULATION).await?;
    anyhow::ensure!(
        !res.truncated,
        "the query returned more than {MAX_POPULATION} rows; narrow it"
    );
    anyhow::ensure!(
        res.columns
            .iter()
            .any(|c| matches!(c.as_str(), "span_id" | "trace_id" | "session_id")),
        "each row names its target in a span_id, trace_id or session_id column (the query \
         returned {})",
        res.columns.join(", ")
    );
    let mut seen = HashSet::new();
    let mut targets: Vec<ScoreTarget> = res
        .rows
        .iter()
        .filter_map(target_of)
        .filter(|t| seen.insert(t.key()))
        .collect();
    let population = targets.len();
    if let Some(n) = spec.sample {
        let mut keyed: Vec<(f64, ScoreTarget)> = targets
            .into_iter()
            .map(|t| (crate::online::unit_hash("review", &t.key()), t))
            .collect();
        keyed.sort_by(|a, b| a.0.total_cmp(&b.0));
        targets = keyed.into_iter().take(n).map(|(_, t)| t).collect();
    }
    anyhow::ensure!(
        targets.len() <= MAX_ITEMS,
        "the query names {} targets, more than {MAX_ITEMS} in one queue; take a sample",
        targets.len()
    );
    let queued = targets.len();

    let mut done = 0;
    let mut items = Vec::new();
    for target in targets {
        let labels = reviewer_labels(store, &target, &reviewer, &rubric)?;
        if rubric.iter().all(|r| labels.contains_key(&r.name)) {
            done += 1;
            if !spec.all {
                continue;
            }
        }
        items.push(Item {
            target,
            name: None,
            model: None,
            input: None,
            output: None,
            spans: 0,
            errors: 0,
            found: false,
            labels,
        });
    }
    describe(&ctx, store, &mut items).await?;
    Ok(Queue {
        reviewer,
        rubric,
        items,
        population,
        queued,
        done,
    })
}

/// The target a row names: its `span_id`, else its `trace_id`, else its `session_id`.
fn target_of(row: &serde_json::Value) -> Option<ScoreTarget> {
    let get = |k: &str| {
        row.get(k)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    get("span_id")
        .map(ScoreTarget::Span)
        .or_else(|| get("trace_id").map(ScoreTarget::Trace))
        .or_else(|| get("session_id").map(ScoreTarget::Session))
}

/// This reviewer's newest label for each rubric name on `target`.
fn reviewer_labels(
    store: &Store,
    target: &ScoreTarget,
    reviewer: &str,
    rubric: &[RubricItem],
) -> anyhow::Result<BTreeMap<String, f64>> {
    let mut mine: Vec<Score> = store
        .scores_for_target(target)?
        .into_iter()
        .filter(|s| {
            matches!(s.source, ScoreSource::Human)
                && s.reviewer.as_deref() == Some(reviewer)
                && s.num_value.is_some()
                && rubric.iter().any(|r| r.name == s.name)
        })
        .collect();
    mine.sort_by_key(|s| std::cmp::Reverse(s.ts_unix_nano));
    let mut out = BTreeMap::new();
    for s in mine {
        let (Some(v), Some(item)) = (s.num_value, rubric.iter().find(|r| r.name == s.name)) else {
            continue;
        };
        out.entry(s.name).or_insert(item.typed(v));
    }
    Ok(out)
}

/// Fill each item's name, input, output and span counts from the store.
async fn describe(ctx: &SessionContext, store: &Store, items: &mut [Item]) -> anyhow::Result<()> {
    for (kind, column) in [
        ("span", "span_id"),
        ("trace", "trace_id"),
        ("session", "session_id"),
    ] {
        let ids: Vec<String> = items
            .iter()
            .filter_map(|it| match (&it.target, kind) {
                (ScoreTarget::Span(id), "span")
                | (ScoreTarget::Trace(id), "trace")
                | (ScoreTarget::Session(id), "session") => Some(id.clone()),
                _ => None,
            })
            .collect();
        for chunk in ids.chunks(CHUNK) {
            let in_chunk: HashSet<&str> = chunk.iter().map(String::as_str).collect();
            let list = chunk
                .iter()
                .map(|id| format!("'{}'", id.replace('\'', "''")))
                .collect::<Vec<_>>()
                .join(", ");
            // Root spans first by time: a span's own row, or a trace's / session's roots. A span
            // whose parent was never stored here (the rest of a distributed trace went
            // elsewhere) is a root too, as in the trace view.
            // The parent is looked for among the target's own spans, not the whole chunk's.
            let roots = if kind == "span" {
                String::new()
            } else {
                format!(
                    " AND (s.parent_span_id IS NULL OR s.parent_span_id = '' OR NOT EXISTS \
                     (SELECT 1 FROM spans p WHERE p.{column} = s.{column} \
                     AND p.span_id = s.parent_span_id))"
                )
            };
            let rows = crate::sql::run(
                ctx,
                &format!(
                    "SELECT s.{column} AS k, s.name AS name, s.model AS model, \
                     s.input_value AS input_value, s.output_value AS output_value \
                     FROM spans s WHERE s.{column} IN ({list}){roots} \
                     ORDER BY s.start_unix_nano"
                ),
                MAX_POPULATION,
            )
            .await?
            .rows;
            let counts = crate::sql::run(
                ctx,
                &format!(
                    "SELECT {column} AS k, COUNT(*) AS n, \
                     SUM(CASE WHEN status_code = 2 THEN 1 ELSE 0 END) AS errors \
                     FROM spans WHERE {column} IN ({list}) GROUP BY {column}"
                ),
                MAX_POPULATION,
            )
            .await?
            .rows;
            for it in items.iter_mut() {
                let id = match (&it.target, kind) {
                    (ScoreTarget::Span(id), "span")
                    | (ScoreTarget::Trace(id), "trace")
                    | (ScoreTarget::Session(id), "session") => id,
                    _ => continue,
                };
                if !in_chunk.contains(id.as_str()) {
                    continue; // described by its own chunk
                }
                let mine: Vec<&serde_json::Value> = rows
                    .iter()
                    .filter(|r| r.get("k").and_then(|v| v.as_str()) == Some(id))
                    .collect();
                if let Some(c) = counts
                    .iter()
                    .find(|r| r.get("k").and_then(|v| v.as_str()) == Some(id))
                {
                    it.found = true;
                    it.spans = c.get("n").and_then(|v| v.as_u64()).unwrap_or(0);
                    it.errors = c.get("errors").and_then(|v| v.as_u64()).unwrap_or(0);
                }
                let text = |r: Option<&&serde_json::Value>, k: &str| {
                    r.and_then(|r| r.get(k))
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                };
                let first = mine.first();
                // A session's answer is its last turn; a trace's and a span's is its own.
                let last = if kind == "session" {
                    mine.last()
                } else {
                    first
                };
                it.name = text(first, "name");
                it.model = text(first, "model");
                it.input = crate::online::payload(store, &text(first, "input_value"))
                    .map(|s| clip(&s, FIELD_CHARS));
                it.output = crate::online::payload(store, &text(last, "output_value"))
                    .map(|s| clip(&s, FIELD_CHARS));
            }
        }
    }
    Ok(())
}

/// The first `n` characters of `s`, saying how many were left out.
fn clip(s: &str, n: usize) -> String {
    match s.char_indices().nth(n) {
        None => s.to_string(),
        Some((at, _)) => {
            let rest = s[at..].chars().count();
            format!("{}… ({rest} more characters)", &s[..at])
        }
    }
}

/// The labels one reviewer gives one target: a human [`Score`] per rubric name answered,
/// each checked against its scale.
pub fn labels(
    target: &ScoreTarget,
    rubric: &[RubricItem],
    reviewer: &str,
    values: &BTreeMap<String, f64>,
    comment: Option<&str>,
    now: u64,
) -> Result<Vec<Score>, String> {
    if matches!(target, ScoreTarget::Run(_)) {
        return Err("a run is not labelled: label its spans, traces or sessions".into());
    }
    let reviewer = check_reviewer(reviewer)?;
    if values.is_empty() {
        return Err("no value to label".into());
    }
    let comment = comment
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_string);
    let mut out = Vec::with_capacity(values.len());
    for (name, &v) in values {
        let item = rubric
            .iter()
            .find(|r| &r.name == name)
            .ok_or_else(|| format!("{name:?} is not in the rubric"))?;
        let v = item.check(v)?;
        out.push(Score {
            id: format!("review:{}:{name}:{reviewer}", target.key()),
            target: target.clone(),
            name: name.clone(),
            num_value: Some(item.stored(v)),
            // What was typed, for a reader of the `scores` table: `pass`, `fail`, `4`.
            str_value: Some(item.show(v)),
            data_type: item.data_type(),
            source: ScoreSource::Human,
            comment: comment.clone(),
            config_id: None,
            agg_stats: None,
            reviewer: Some(reviewer.clone()),
            ts_unix_nano: now,
        });
    }
    Ok(out)
}

/// `POST /v1/review/labels`: one reviewer's labels on one target.
#[derive(Debug, Clone, Deserialize)]
pub struct LabelRequest {
    #[serde(flatten)]
    pub target: ScoreTarget,
    pub reviewer: String,
    /// The rubric the values answer, as in the queue.
    pub rubric: Vec<String>,
    /// A value per score name: 1 or 0 for pass/fail, a whole number for a range.
    pub values: BTreeMap<String, f64>,
    #[serde(default)]
    pub comment: Option<String>,
}

impl LabelRequest {
    /// The labels it asks for, each checked against its rubric.
    pub fn scores(&self, now: u64) -> Result<Vec<Score>, String> {
        let rubric = parse_rubric(&self.rubric)?;
        labels(
            &self.target,
            &rubric,
            &self.reviewer,
            &self.values,
            self.comment.as_deref(),
            now,
        )
    }
}

/// Store a [`LabelRequest`]'s labels; their ids.
pub fn store_labels(store: &Store, req: &LabelRequest, now: u64) -> anyhow::Result<Vec<String>> {
    let scores = req.scores(now).map_err(anyhow::Error::msg)?;
    store.put_scores(&scores)?;
    Ok(scores.into_iter().map(|s| s.id).collect())
}

/// What one sitting labelled.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sitting {
    /// Items labelled in full.
    pub labelled: usize,
    /// Labels written.
    pub labels: usize,
    pub skipped: usize,
}

const HELP: &str = "  Answer each score: p or f for pass/fail, a number for a range. Add a note \
                    after it (`f wrong unit`). Enter keeps the label you gave before. s skips \
                    the item, q stops.";

/// Label a queue from `input`, one line per answer, writing each item's labels as soon as it
/// is answered in full. Prompts go to `out`. The end of the input stops the sitting.
pub fn label_queue<R: BufRead, W: Write>(
    store: &Store,
    q: &Queue,
    input: &mut R,
    out: &mut W,
    now: &dyn Fn() -> u64,
) -> anyhow::Result<Sitting> {
    let mut sitting = Sitting::default();
    let total = q.items.len();
    writeln!(
        out,
        "evald review: {total} to label as {} ({} of {} already done). Rubric: {}.",
        q.reviewer,
        q.done,
        q.queued,
        q.rubric
            .iter()
            .map(|r| r.spec.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    )?;
    writeln!(out, "{HELP}")?;
    'items: for (i, item) in q.items.iter().enumerate() {
        writeln!(out)?;
        show_item(out, i + 1, total, item)?;
        // What this sitting answered, with the note typed after each. A label kept with Enter
        // is not in it: it stays as stored, note and all.
        let mut values: BTreeMap<String, (f64, Option<String>)> = BTreeMap::new();
        for r in &q.rubric {
            let before = item.labels.get(&r.name).copied();
            loop {
                match before {
                    Some(v) => write!(out, "  {} [{}] ({}) > ", r.name, r.hint(), r.show(v))?,
                    None => write!(out, "  {} [{}] > ", r.name, r.hint())?,
                }
                out.flush()?;
                let mut line = String::new();
                if input.read_line(&mut line)? == 0 {
                    writeln!(out)?;
                    break 'items;
                }
                let line = line.trim();
                match line {
                    "q" => break 'items,
                    "s" => {
                        sitting.skipped += 1;
                        continue 'items;
                    }
                    "?" => {
                        writeln!(out, "{HELP}")?;
                        continue;
                    }
                    "" => match before {
                        Some(_) => break,
                        None => continue,
                    },
                    _ => {}
                }
                let (typed, note) = match line.split_once(char::is_whitespace) {
                    Some((t, n)) => (t, n.trim()),
                    None => (line, ""),
                };
                match r.read(typed) {
                    Ok(v) => {
                        let note = (!note.is_empty()).then(|| note.to_string());
                        values.insert(r.name.clone(), (v, note));
                        break;
                    }
                    Err(why) => writeln!(out, "  {why}")?,
                }
            }
        }
        let at = now();
        let mut scores = Vec::with_capacity(values.len());
        for (name, (v, note)) in values {
            let one = BTreeMap::from([(name, v)]);
            scores.extend(
                labels(
                    &item.target,
                    &q.rubric,
                    &q.reviewer,
                    &one,
                    note.as_deref(),
                    at,
                )
                .map_err(anyhow::Error::msg)?,
            );
        }
        if !scores.is_empty() {
            store.put_scores(&scores)?;
        }
        sitting.labelled += 1;
        sitting.labels += scores.len();
    }
    let left = total - sitting.labelled;
    writeln!(
        out,
        "\nLabelled {} item{} as {} ({} label{}); {left} left in this queue.",
        sitting.labelled,
        if sitting.labelled == 1 { "" } else { "s" },
        q.reviewer,
        sitting.labels,
        if sitting.labels == 1 { "" } else { "s" },
    )?;
    Ok(sitting)
}

fn show_item<W: Write>(out: &mut W, n: usize, total: usize, item: &Item) -> std::io::Result<()> {
    let (kind, id) = match &item.target {
        ScoreTarget::Span(id) => ("span", id),
        ScoreTarget::Trace(id) => ("trace", id),
        ScoreTarget::Session(id) => ("session", id),
        ScoreTarget::Run(id) => ("run", id),
    };
    let mut head = format!("[{n}/{total}] {kind} {id}");
    if let Some(name) = &item.name {
        head.push_str(&format!(" · {name}"));
    }
    if let Some(model) = &item.model {
        head.push_str(&format!(" ({model})"));
    }
    if item.spans > 1 {
        head.push_str(&format!(" · {} spans", item.spans));
    }
    if item.errors > 0 {
        head.push_str(&format!(", {} with an error", item.errors));
    }
    writeln!(out, "{head}")?;
    if !item.found {
        writeln!(
            out,
            "  (not in the store: label it from what you know of it)"
        )?;
    }
    for (label, text) in [("input ", &item.input), ("output", &item.output)] {
        if let Some(t) = text {
            let shown = clip(t, SHOW_CHARS).replace('\n', "\n          ");
            writeln!(out, "  {label}: {shown}")?;
        }
    }
    Ok(())
}

/// `evald review`: build the queue from `data_dir` and label it from stdin, or print it as
/// JSON with `json`.
pub async fn review_command(data_dir: &Path, spec: &Spec, json: bool) -> anyhow::Result<()> {
    let store = Store::open(
        data_dir,
        crate::StoreConfig {
            compact_interval: None,
            ..crate::StoreConfig::default()
        },
    )
    .map_err(|e| anyhow::anyhow!("opening store at {}: {e}", data_dir.display()))?;
    let q = queue(&store, spec).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&q)?);
        return Ok(());
    }
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    label_queue(
        &store,
        &q,
        &mut stdin.lock(),
        &mut stdout.lock(),
        &now_unix_nano,
    )?;
    Ok(())
}

fn now_unix_nano() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NormalizedSpan;

    fn rubric(specs: &[&str]) -> Vec<RubricItem> {
        parse_rubric(&specs.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn a_rubric_is_pass_fail_or_a_range() {
        let r = rubric(&["correct", "helpful=1..5,tone=pass"]);
        assert_eq!(r.len(), 3);
        assert_eq!(r[0].scale, Scale::Pass);
        assert_eq!(r[0].spec, "correct=pass");
        assert_eq!(r[1].scale, Scale::Range { min: 1, max: 5 });
        assert_eq!(r[2].name, "tone");
        let err = |s: &str| parse_rubric(&[s.to_string()]).unwrap_err();
        assert!(err("a=pass,a=1..3").contains("named twice"));
        assert!(err("a=5..1").contains("smaller to a larger"));
        assert!(err("a=0..1000").contains("at most 100 apart"));
        assert!(err("a=maybe").contains("`pass` or a range"));
        assert!(err("bad name=pass").contains("not a score name"));
        assert!(err(" , ").contains("at least one"));
    }

    #[test]
    fn typed_values_are_read_against_the_scale() {
        let r = rubric(&["correct", "helpful=1..5"]);
        assert_eq!(r[0].read("P"), Ok(1.0));
        assert_eq!(r[0].read("fail"), Ok(0.0));
        assert!(r[0].read("3").is_err());
        assert_eq!(r[1].read("4"), Ok(4.0));
        assert!(r[1].read("6").is_err());
        assert!(r[1].read("2.5").is_err());
        assert!(r[0].check(0.5).is_err());
        assert!(r[1].check(5.0).is_ok());
        assert!(r[1].check(4.5).is_err());
    }

    #[test]
    fn a_reviewer_is_named_plainly() {
        assert_eq!(check_reviewer("  alice@example ").unwrap(), "alice@example");
        assert!(check_reviewer("").is_err());
        assert!(
            check_reviewer("a:b").is_err(),
            "a colon would split the label id"
        );
        assert!(check_reviewer(&"x".repeat(65)).is_err());
    }

    #[test]
    fn a_label_is_a_human_score_with_its_reviewer_and_a_stable_id() {
        let r = rubric(&["correct", "helpful=1..5"]);
        let t = ScoreTarget::Span("ab".into());
        let values = BTreeMap::from([("correct".to_string(), 0.0), ("helpful".to_string(), 4.0)]);
        let scores = labels(&t, &r, " bob ", &values, Some(" wrong unit "), 7).unwrap();
        assert_eq!(scores.len(), 2);
        let c = scores.iter().find(|s| s.name == "correct").unwrap();
        assert_eq!(c.id, "review:span:ab:correct:bob");
        assert_eq!(c.reviewer.as_deref(), Some("bob"));
        assert!(matches!(c.source, ScoreSource::Human));
        assert_eq!(c.data_type, DataType::Boolean);
        assert_eq!(c.comment.as_deref(), Some("wrong unit"));
        assert_eq!(c.str_value.as_deref(), Some("fail"));
        let h = scores.iter().find(|s| s.name == "helpful").unwrap();
        assert_eq!(h.data_type, DataType::Numeric);
        assert_eq!(
            h.num_value,
            Some(0.75),
            "4 on 1..5, as a fraction of the range"
        );
        assert_eq!(h.str_value.as_deref(), Some("4"));
        assert_eq!(r[1].typed(0.75), 4.0);

        let one = |k: &str, v: f64| BTreeMap::from([(k.to_string(), v)]);
        assert!(labels(&t, &r, "bob", &one("tone", 1.0), None, 7)
            .unwrap_err()
            .contains("not in the rubric"));
        assert!(labels(&t, &r, "bob", &one("helpful", 9.0), None, 7).is_err());
        assert!(labels(&t, &r, "bob", &BTreeMap::new(), None, 7).is_err());
        assert!(labels(
            &ScoreTarget::Run("r".into()),
            &r,
            "bob",
            &one("correct", 1.0),
            None,
            7
        )
        .is_err());
    }

    #[test]
    fn clipping_keeps_whole_characters_and_says_what_it_dropped() {
        assert_eq!(clip("héllo", 10), "héllo");
        assert_eq!(clip("héllo", 2), "hé… (3 more characters)");
    }

    // ---- against a store ----

    fn answer(trace: u64, span: u64, parent: Option<u64>, at: u64, text: &str) -> NormalizedSpan {
        let mut s = crate::store::test_span(&format!("{trace:032x}"), &format!("{span:016x}"), at);
        s.parent_span_id = parent.map(|p| format!("{p:016x}"));
        s.name = "answer".into();
        s.model = Some("m-1".into());
        s.input_value = Some(format!("question {span}"));
        s.output_value = Some(text.into());
        s.session_id = Some(format!("sess-{}", trace % 2));
        s
    }

    async fn seeded(dir: &Path) -> Store {
        let store = Store::open(dir, crate::StoreConfig::default()).unwrap();
        let mut spans = Vec::new();
        for t in 1..=6u64 {
            spans.push(answer(t, t * 10, None, 1_000 + t, &format!("answer {t}")));
            // A child span: counted, never shown.
            let mut child = answer(t, t * 10 + 1, Some(t * 10), 1_001 + t, "tool");
            child.name = "tool".into();
            child.status_code = if t == 3 { 2 } else { 0 };
            spans.push(child);
        }
        store.append(spans).await.unwrap();
        store
    }

    fn spec(sql: Option<&str>, sample: Option<usize>, reviewer: &str) -> Spec {
        Spec {
            sql: sql.map(str::to_string),
            sample,
            rubric: vec!["correct=pass".into(), "helpful=1..5".into()],
            reviewer: reviewer.into(),
            all: false,
        }
    }

    #[tokio::test]
    async fn a_queue_from_sql_shows_each_target_and_what_it_said() {
        let dir = tempfile::tempdir().unwrap();
        let store = seeded(dir.path()).await;
        let q = queue(
            &store,
            &spec(
                Some("SELECT span_id FROM spans WHERE name = 'answer' ORDER BY start_unix_nano"),
                None,
                "alice",
            ),
        )
        .await
        .unwrap();
        assert_eq!((q.population, q.queued, q.done), (6, 6, 0));
        let first = &q.items[0];
        assert_eq!(first.target, ScoreTarget::Span(format!("{:016x}", 10)));
        assert_eq!(first.name.as_deref(), Some("answer"));
        assert_eq!(first.model.as_deref(), Some("m-1"));
        assert_eq!(first.input.as_deref(), Some("question 10"));
        assert_eq!(first.output.as_deref(), Some("answer 1"));
        assert_eq!((first.spans, first.found), (1, true));

        // Traces by default: the root span is shown, every span is counted.
        let q = queue(&store, &spec(None, None, "alice")).await.unwrap();
        assert_eq!(q.queued, 6);
        let t3 = q
            .items
            .iter()
            .find(|i| i.target == ScoreTarget::Trace(format!("{:032x}", 3)))
            .unwrap();
        assert_eq!(t3.output.as_deref(), Some("answer 3"));
        assert_eq!((t3.spans, t3.errors), (2, 1));

        // A session's answer is its last root span's.
        let q = queue(
            &store,
            &spec(Some("SELECT DISTINCT session_id FROM spans"), None, "alice"),
        )
        .await
        .unwrap();
        assert_eq!(q.queued, 2);
        let s1 = q
            .items
            .iter()
            .find(|i| i.target == ScoreTarget::Session("sess-1".into()))
            .unwrap();
        assert_eq!(s1.input.as_deref(), Some("question 10"));
        assert_eq!(s1.output.as_deref(), Some("answer 5"));
        assert_eq!(s1.spans, 6);

        let err = queue(&store, &spec(Some("SELECT name FROM spans"), None, "alice"))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("span_id, trace_id or session_id"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_sample_is_the_same_for_every_reviewer() {
        let dir = tempfile::tempdir().unwrap();
        let store = seeded(dir.path()).await;
        let a = queue(&store, &spec(None, Some(3), "alice")).await.unwrap();
        let b = queue(&store, &spec(None, Some(3), "bob")).await.unwrap();
        assert_eq!((a.population, a.queued), (6, 3));
        let targets = |q: &Queue| q.items.iter().map(|i| i.target.clone()).collect::<Vec<_>>();
        assert_eq!(targets(&a), targets(&b));
        assert!(queue(&store, &spec(None, Some(0), "alice")).await.is_err());
    }

    #[tokio::test]
    async fn a_sitting_writes_labels_and_the_queue_then_leaves_them_out() {
        let dir = tempfile::tempdir().unwrap();
        let store = seeded(dir.path()).await;
        let s = spec(None, Some(3), "alice");
        let q = queue(&store, &s).await.unwrap();
        // Item 1: pass with a note, 4 with a note. Item 2: a typo, then fail, 2. Item 3: skipped.
        let mut input = std::io::Cursor::new("p good\n4 clear\nmaybe\nf wrong\n2\ns\n");
        let mut out = Vec::new();
        let sitting = label_queue(&store, &q, &mut input, &mut out, &|| 42).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(
            sitting,
            Sitting {
                labelled: 2,
                labels: 4,
                skipped: 1
            }
        );
        assert!(out.contains("type p (pass) or f (fail)"), "{out}");
        assert!(out.contains("1 left in this queue"), "{out}");

        let first = &q.items[0].target;
        let stored = store.scores_for_target(first).unwrap();
        let correct = stored.iter().find(|s| s.name == "correct").unwrap();
        assert_eq!(correct.num_value, Some(1.0));
        assert_eq!(correct.reviewer.as_deref(), Some("alice"));
        assert_eq!(
            correct.comment.as_deref(),
            Some("good"),
            "a note is its label's"
        );
        let helpful = stored.iter().find(|s| s.name == "helpful").unwrap();
        assert_eq!(helpful.comment.as_deref(), Some("clear"));
        let second = store.scores_for_target(&q.items[1].target).unwrap();
        let correct = second.iter().find(|s| s.name == "correct").unwrap();
        assert_eq!(correct.comment.as_deref(), Some("wrong"));

        // The two labelled items are done for alice, not for bob.
        let again = queue(&store, &s).await.unwrap();
        assert_eq!((again.done, again.items.len()), (2, 1));
        assert_eq!(again.items[0].target, q.items[2].target);
        let bob = queue(&store, &spec(None, Some(3), "bob")).await.unwrap();
        assert_eq!(bob.items.len(), 3);

        // With `all`, a done item comes back with alice's labels, and Enter keeps them.
        let mut all = s.clone();
        all.all = true;
        let q = queue(&store, &all).await.unwrap();
        let item = q.items.iter().find(|i| &i.target == first).unwrap();
        assert_eq!(item.labels["helpful"], 4.0);
        let mut input = std::io::Cursor::new("\n5\nq\n");
        let mut out = Vec::new();
        let sitting = label_queue(&store, &q, &mut input, &mut out, &|| 43).unwrap();
        assert_eq!(sitting.labelled, 1);
        let stored = store.scores_for_target(first).unwrap();
        let mine: Vec<&Score> = stored.iter().filter(|s| s.name == "helpful").collect();
        assert_eq!(mine.len(), 1, "relabelling replaces the label");
        assert_eq!(mine[0].num_value, Some(1.0), "5 is the top of 1..5");
        let kept = stored.iter().find(|s| s.name == "correct").unwrap();
        assert_eq!(
            (kept.comment.as_deref(), kept.ts_unix_nano),
            (Some("good"), 42),
            "Enter keeps the label as it was stored, note and all"
        );
    }

    #[tokio::test]
    async fn every_item_is_described_however_many_lookups_it_takes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), crate::StoreConfig::default()).unwrap();
        let n = CHUNK as u64 + 5;
        let spans: Vec<NormalizedSpan> = (1..=n)
            .map(|i| answer(i, i, None, 1_000 + i, &format!("answer {i}")))
            .collect();
        store.append(spans).await.unwrap();
        let q = queue(
            &store,
            &spec(Some("SELECT span_id FROM spans"), None, "alice"),
        )
        .await
        .unwrap();
        assert_eq!(q.items.len(), n as usize);
        for it in &q.items {
            assert!(
                it.found && it.output.is_some(),
                "{:?} lost its description",
                it.target
            );
        }
    }

    #[tokio::test]
    async fn a_trace_whose_root_went_elsewhere_shows_its_local_root() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), crate::StoreConfig::default()).unwrap();
        // The upstream service's span (99) never reached this store.
        let top = answer(7, 70, Some(99), 1_000, "the answer");
        let mut child = answer(7, 71, Some(70), 1_001, "tool");
        child.name = "tool".into();
        store.append(vec![top, child]).await.unwrap();
        let q = queue(&store, &spec(None, None, "alice")).await.unwrap();
        let it = &q.items[0];
        assert_eq!(it.name.as_deref(), Some("answer"));
        assert_eq!(it.output.as_deref(), Some("the answer"));
        assert_eq!(it.spans, 2);
    }

    #[tokio::test]
    async fn a_parent_stored_under_another_target_does_not_hide_a_root() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), crate::StoreConfig::default()).unwrap();
        // Session sess-0 (trace 8) names a parent that is stored, but in sess-1 (trace 5):
        // both sessions are looked up together, and sess-0's span is still its own root.
        let parent = answer(5, 51, None, 1_000, "five");
        let orphan = answer(8, 80, Some(51), 1_001, "eight");
        store.append(vec![parent, orphan]).await.unwrap();
        let q = queue(
            &store,
            &spec(Some("SELECT DISTINCT session_id FROM spans"), None, "alice"),
        )
        .await
        .unwrap();
        let s0 = q
            .items
            .iter()
            .find(|i| i.target == ScoreTarget::Session("sess-0".into()))
            .unwrap();
        assert_eq!(s0.output.as_deref(), Some("eight"), "{s0:?}");
    }

    #[tokio::test]
    async fn a_label_request_is_checked_against_its_rubric() {
        let dir = tempfile::tempdir().unwrap();
        let store = seeded(dir.path()).await;
        let req: LabelRequest = serde_json::from_str(
            r#"{"target_type":"trace","target_id":"t1","reviewer":"carol",
                "rubric":["correct=pass"],"values":{"correct":1},"comment":"ok"}"#,
        )
        .unwrap();
        let ids = store_labels(&store, &req, 9).unwrap();
        assert_eq!(ids, ["review:trace:t1:correct:carol"]);
        let bad: LabelRequest = serde_json::from_str(
            r#"{"target_type":"trace","target_id":"t1","reviewer":"carol",
                "rubric":["correct=pass"],"values":{"correct":0.5}}"#,
        )
        .unwrap();
        assert!(store_labels(&store, &bad, 9).is_err());
    }
}
