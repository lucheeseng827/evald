//! Trajectory evaluators (ROADMAP-0.6-1.0 §5.2, criterion S6.2): gate an agent session, or one
//! trace of it, on what it *did*, with no judge.
//!
//! A [`Trajectory`] is a session's or a trace's tool calls in the order they started, with the
//! model calls, cost and wall-clock time around them. It is built by the same merge the session
//! rollup uses ([`crate::sessions`]): a call reported on two signals, or traced at two layers, is
//! one call, so `evald sessions` and these evaluators never disagree about what a call was.
//!
//! A dataset item names the session (`session_id`) or trace (`trace_id`) it scores, and `eval
//! run` reads its trajectory from the store ([`attach`]). An item with no trajectory (none named,
//! or none stored) is skipped by these evaluators, never failed.
//!
//! | evaluator | passes when |
//! |---|---|
//! | `tool_choice` | the expected tools were called: all of them (`subset`), in that order (`ordered`), or exactly that sequence (`exact`) |
//! | `tool_args` | every call of a tool with a schema had arguments that validate against it |
//! | `step_budget` | the model calls (and, if set, tool calls) stayed within budget |
//! | `cost_budget` | the summed cost stayed within budget (skipped when nothing was priced) |
//! | `time_budget` | the wall-clock time stayed within budget |
//! | `loop` | no tool was called with the same arguments more than `max_identical` times in a row |
//! | `forbidden_tools` | no listed tool was called (`name*` matches a prefix) |

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::eval::{DatasetItem, Evaluator, ItemScore};
use crate::model::NormalizedSpan;
use crate::Store;

/// One tool call in a [`Trajectory`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Step {
    pub name: String,
    /// The call's arguments as recorded (usually JSON text), when the span carried them.
    pub arguments: Option<String>,
    pub failed: bool,
    pub trace_id: String,
    pub span_id: String,
}

/// What a session or a trace did, step by step.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Trajectory {
    /// Tool calls, in the order they started.
    pub steps: Vec<Step>,
    /// Model calls, and how many ended in an error.
    pub model_calls: usize,
    pub model_errors: usize,
    /// Summed `cost_usd` over spans that carry one; absent when none did.
    pub cost_usd: Option<f64>,
    pub start_unix_nano: u64,
    pub end_unix_nano: u64,
    /// The longest run of identical tool calls (same tool, same arguments, one trace).
    pub longest_repeat_run: usize,
    /// The last model call's answer: an item that names a session but carries no `output`
    /// is scored on it.
    pub final_output: Option<String>,
    /// The first model call's prompt, as recorded: what the session set out to do, for the
    /// judge rails when the item gives no `input`.
    pub first_input: Option<String>,
    pub span_count: usize,
    /// The store scan hit its cap: older spans of a long session may be missing.
    pub truncated: bool,
}

impl Trajectory {
    pub fn duration_secs(&self) -> f64 {
        self.end_unix_nano.saturating_sub(self.start_unix_nano) as f64 / 1e9
    }

    fn names(&self) -> Vec<&str> {
        self.steps.iter().map(|s| s.name.as_str()).collect()
    }

    /// The steps as a judge reads them: one numbered line per tool call, its arguments cut to
    /// [`ARGS_SHOWN`] characters and failures marked, the first [`STEPS_SHOWN`] of them; then
    /// the model-call count. Also part of a trajectory rail's cache key, so a session that ran
    /// on is judged again.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for (i, s) in self.steps.iter().take(STEPS_SHOWN).enumerate() {
            let args = s
                .arguments
                .as_deref()
                .map(|a| cut(a.trim(), ARGS_SHOWN))
                .unwrap_or_else(|| "arguments not recorded".to_string());
            out.push_str(&format!("{}. {}({args})", i + 1, s.name));
            if s.failed {
                out.push_str(" -> FAILED");
            }
            out.push('\n');
        }
        if self.steps.is_empty() {
            out.push_str("(no tool calls)\n");
        }
        if self.steps.len() > STEPS_SHOWN {
            out.push_str(&format!(
                "... and {} more tool call(s) not shown\n",
                self.steps.len() - STEPS_SHOWN
            ));
        }
        out.push_str(&format!(
            "{} model call(s), {} tool call(s), {} failed",
            self.model_calls,
            self.steps.len(),
            self.steps.iter().filter(|s| s.failed).count()
        ));
        out
    }

    /// What the session set out to do: its first prompt's words (a JSON chat request's message
    /// text), cut to [`TEXT_SHOWN`] characters.
    pub fn goal(&self) -> Option<String> {
        let words = crate::lang::prompt_text(self.first_input.as_deref()?);
        let words = words.trim();
        (!words.is_empty()).then(|| cut(words, TEXT_SHOWN))
    }
}

/// The most tool calls a judge is shown.
pub const STEPS_SHOWN: usize = 60;
/// The most characters of one call's arguments a judge is shown.
pub const ARGS_SHOWN: usize = 300;
/// The most characters of a goal or answer a judge is shown.
pub const TEXT_SHOWN: usize = 4_000;

/// `text` cut to `max` characters (on a character boundary), marked when cut.
pub fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_string(),
    }
}

/// How many recent spans a session's trajectory is read from (as `evald sessions` reads).
pub const SESSION_SCAN: usize = crate::sessions::SCAN_CAP;
/// How many spans one trace's trajectory is read from.
pub const TRACE_SCAN: usize = 20_000;

/// What [`attach`] found.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Attached {
    /// Items given a trajectory.
    pub found: usize,
    /// Items naming a session or trace the store holds no span of.
    pub missing: usize,
    /// The session scan hit its cap: a session's oldest spans may be missing.
    pub truncated: bool,
}

/// The sessions read whole: those named by an item that names no trace. An item naming both
/// reads only its trace, so its session costs no store scan.
fn sessions_read_whole(items: &[DatasetItem]) -> std::collections::BTreeSet<&str> {
    items
        .iter()
        .filter(|i| !crate::eval::named(&i.trace_id))
        .filter_map(|i| i.session_id.as_deref().filter(|s| !s.is_empty()))
        .collect()
}

/// Give every item that names a trace (`trace_id`) or, failing that, a session (`session_id`)
/// its trajectory from the store: the trace when both are named, as the item's score attaches
/// to it. An item that names no span and has an empty `output` takes the trajectory's final
/// answer.
pub fn attach(store: &Store, items: &mut [DatasetItem]) -> anyhow::Result<Attached> {
    let mut out = Attached::default();
    let wanted = sessions_read_whole(items);
    let mut sessions: HashMap<String, Vec<NormalizedSpan>> = HashMap::new();
    if !wanted.is_empty() {
        let spans = store.query(None, SESSION_SCAN)?;
        out.truncated = spans.len() >= SESSION_SCAN;
        for s in spans {
            if let Some(id) = s.session_id.as_deref().filter(|id| wanted.contains(id)) {
                sessions.entry(id.to_string()).or_default().push(s);
            }
        }
    }
    let mut traces: HashMap<String, Option<Arc<Trajectory>>> = HashMap::new();
    let mut by_session: HashMap<String, Option<Arc<Trajectory>>> = HashMap::new();
    for item in items.iter_mut() {
        // The narrowest run the item names: its trace when it names one (the run its score
        // attaches to), else its session.
        let t = if let Some(id) = item.trace_id.as_deref().filter(|t| !t.is_empty()) {
            match traces.get(id) {
                Some(t) => t.clone(),
                None => {
                    let spans = store.query(Some(id), TRACE_SCAN)?;
                    let truncated = spans.len() >= TRACE_SCAN;
                    out.truncated |= truncated;
                    let t = crate::sessions::trajectory(&spans, |s| s.trace_id == id, truncated)
                        .map(|t| Arc::new(resolve_output(store, t)));
                    traces.insert(id.to_string(), t.clone());
                    t
                }
            }
        } else if let Some(id) = item.session_id.as_deref().filter(|s| !s.is_empty()) {
            let truncated = out.truncated;
            by_session
                .entry(id.to_string())
                .or_insert_with(|| {
                    let spans = sessions.get(id).map(Vec::as_slice).unwrap_or_default();
                    crate::sessions::trajectory(spans, |_| true, truncated)
                        .map(|t| Arc::new(resolve_output(store, t)))
                })
                .clone()
        } else {
            continue;
        };
        match t {
            Some(t) => {
                // A span's item is that span's answer, even an empty one: only an item that
                // names a whole run (a session or a trace, no span) takes the run's final answer.
                if item.output.is_empty() && !crate::eval::named(&item.span_id) {
                    item.output = t.final_output.clone().unwrap_or_default();
                }
                item.trajectory = Some(t);
                out.found += 1;
            }
            None => out.missing += 1,
        }
    }
    Ok(out)
}

/// The final answer, the first prompt and each call's arguments as text: an offloaded one
/// (ingest moves a large attribute to the blob store) resolved, an unresolvable one dropped.
pub(crate) fn resolve_output(store: &Store, mut t: Trajectory) -> Trajectory {
    let fields = t
        .steps
        .iter_mut()
        .map(|s| &mut s.arguments)
        .chain([&mut t.final_output, &mut t.first_input]);
    for field in fields {
        if field
            .as_deref()
            .is_some_and(|v| v.starts_with(crate::blob::BLOB_REF_PREFIX))
        {
            *field = field
                .as_deref()
                .and_then(|r| store.get_blob(r).ok().flatten())
                .and_then(|b| String::from_utf8(b).ok());
        }
    }
    t
}

fn verdict(pass: bool, comment: String) -> Option<ItemScore> {
    Some(ItemScore {
        value: f64::from(u8::from(pass)),
        passed: pass,
        comment: Some(comment),
    })
}

fn list(names: &[&str]) -> String {
    if names.is_empty() {
        "none".to_string()
    } else {
        names.join(", ")
    }
}

/// How `tool_choice` compares the expected tools with the calls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Order {
    /// Every expected tool was called, in any order, among any others.
    #[default]
    Subset,
    /// The expected tools were called in that order, among any others.
    Ordered,
    /// The calls were exactly the expected sequence.
    Exact,
}

pub(crate) struct ToolChoice {
    pub tools: Option<Vec<String>>,
    pub order: Order,
}

impl Evaluator for ToolChoice {
    fn name(&self) -> &str {
        "tool_choice"
    }
    fn score(&self, item: &DatasetItem) -> Option<ItemScore> {
        let t = item.trajectory.as_deref()?;
        // The item's own expectation (`metadata.expected_tools`) over the config's.
        let from_item: Option<Vec<String>> = item
            .metadata
            .as_ref()
            .and_then(|m| m.get("expected_tools"))
            .and_then(|v| serde_json::from_value(v.clone()).ok());
        let expected = from_item.or_else(|| self.tools.clone())?;
        let called = t.names();
        let expected: Vec<&str> = expected.iter().map(String::as_str).collect();
        match self.order {
            Order::Subset => {
                let missing: Vec<&str> = expected
                    .iter()
                    .copied()
                    .filter(|e| !called.contains(e))
                    .collect();
                let found = expected.len() - missing.len();
                let value = if expected.is_empty() {
                    1.0
                } else {
                    found as f64 / expected.len() as f64
                };
                Some(ItemScore {
                    value,
                    passed: missing.is_empty(),
                    comment: Some(format!(
                        "missing: {}; called: {}",
                        list(&missing),
                        list(&called)
                    )),
                })
            }
            Order::Ordered => {
                let mut want = expected.iter().peekable();
                for c in &called {
                    if want.peek() == Some(&c) {
                        want.next();
                    }
                }
                let next = want.peek().map(|w| w.to_string());
                verdict(
                    next.is_none(),
                    format!(
                        "expected in order: {}; called: {}{}",
                        list(&expected),
                        list(&called),
                        next.map(|n| format!("; not reached: {n}"))
                            .unwrap_or_default()
                    ),
                )
            }
            Order::Exact => verdict(
                called == expected,
                format!("expected: {}; called: {}", list(&expected), list(&called)),
            ),
        }
    }
}

pub(crate) struct ToolArgs {
    pub schemas: BTreeMap<String, jsonschema::Validator>,
}

impl ToolArgs {
    pub fn compile(schemas: &BTreeMap<String, serde_json::Value>) -> anyhow::Result<ToolArgs> {
        anyhow::ensure!(
            !schemas.is_empty(),
            "tool_args: `schemas` names no tool (tool name → JSON Schema of its arguments)"
        );
        let schemas = schemas
            .iter()
            .map(|(tool, schema)| {
                jsonschema::validator_for(schema)
                    .map(|v| (tool.clone(), v))
                    .map_err(|e| anyhow::anyhow!("tool_args: the schema for {tool:?}: {e}"))
            })
            .collect::<anyhow::Result<_>>()?;
        Ok(ToolArgs { schemas })
    }
}

impl Evaluator for ToolArgs {
    fn name(&self) -> &str {
        "tool_args"
    }
    fn score(&self, item: &DatasetItem) -> Option<ItemScore> {
        let t = item.trajectory.as_deref()?;
        let (mut checked, mut valid) = (0usize, 0usize);
        let mut first_problem = None;
        for step in &t.steps {
            let Some(v) = self.schemas.get(&step.name) else {
                continue;
            };
            checked += 1;
            // A schema says what the arguments must be; a call that recorded none cannot show it.
            let problem = match step.arguments.as_deref() {
                None => Some("no arguments recorded".to_string()),
                Some(a) => match serde_json::from_str::<serde_json::Value>(a) {
                    Err(e) => Some(format!("arguments are not JSON: {e}")),
                    Ok(args) => v.iter_errors(&args).next().map(|e| e.to_string()),
                },
            };
            match problem {
                None => valid += 1,
                Some(p) => {
                    first_problem.get_or_insert_with(|| format!("{}: {p}", step.name));
                }
            }
        }
        if checked == 0 {
            return None;
        }
        Some(ItemScore {
            value: valid as f64 / checked as f64,
            passed: valid == checked,
            comment: Some(match first_problem {
                None => format!("{checked} call(s) checked, all valid"),
                Some(p) => format!("{valid} of {checked} call(s) valid; first: {p}"),
            }),
        })
    }
}

pub(crate) struct StepBudget {
    pub max_steps: Option<usize>,
    pub max_tool_calls: Option<usize>,
}

impl Evaluator for StepBudget {
    fn name(&self) -> &str {
        "step_budget"
    }
    fn score(&self, item: &DatasetItem) -> Option<ItemScore> {
        let t = item.trajectory.as_deref()?;
        let steps_ok = self.max_steps.is_none_or(|m| t.model_calls <= m);
        let tools_ok = self.max_tool_calls.is_none_or(|m| t.steps.len() <= m);
        let max = |m: Option<usize>| m.map_or("-".to_string(), |m| m.to_string());
        verdict(
            steps_ok && tools_ok,
            format!(
                "{} model call(s) (max {}), {} tool call(s) (max {})",
                t.model_calls,
                max(self.max_steps),
                t.steps.len(),
                max(self.max_tool_calls)
            ),
        )
    }
}

pub(crate) struct CostBudget {
    pub max_usd: f64,
}

impl Evaluator for CostBudget {
    fn name(&self) -> &str {
        "cost_budget"
    }
    fn score(&self, item: &DatasetItem) -> Option<ItemScore> {
        // Nothing priced is not "free": skipped, not passed.
        let cost = item.trajectory.as_deref()?.cost_usd?;
        verdict(
            cost <= self.max_usd,
            format!("${cost:.4} (max ${:.4})", self.max_usd),
        )
    }
}

pub(crate) struct TimeBudget {
    pub max_secs: f64,
}

impl Evaluator for TimeBudget {
    fn name(&self) -> &str {
        "time_budget"
    }
    fn score(&self, item: &DatasetItem) -> Option<ItemScore> {
        let secs = item.trajectory.as_deref()?.duration_secs();
        verdict(
            secs <= self.max_secs,
            format!("{secs:.1}s (max {:.1}s)", self.max_secs),
        )
    }
}

pub(crate) struct Loop {
    pub max_identical: usize,
}

impl Evaluator for Loop {
    fn name(&self) -> &str {
        "loop"
    }
    fn score(&self, item: &DatasetItem) -> Option<ItemScore> {
        let run = item.trajectory.as_deref()?.longest_repeat_run;
        verdict(
            run <= self.max_identical,
            format!(
                "longest run of identical calls: {run} (max {})",
                self.max_identical
            ),
        )
    }
}

pub(crate) struct ForbiddenTools {
    pub tools: Vec<String>,
}

impl ForbiddenTools {
    fn forbids(&self, name: &str) -> bool {
        self.tools.iter().any(|p| match p.strip_suffix('*') {
            Some(prefix) => name.starts_with(prefix),
            None => name == p,
        })
    }
}

impl Evaluator for ForbiddenTools {
    fn name(&self) -> &str {
        "forbidden_tools"
    }
    fn score(&self, item: &DatasetItem) -> Option<ItemScore> {
        let t = item.trajectory.as_deref()?;
        let mut hit: Vec<&str> = Vec::new();
        for n in t.steps.iter().map(|s| s.name.as_str()) {
            if self.forbids(n) && !hit.contains(&n) {
                hit.push(n);
            }
        }
        verdict(
            hit.is_empty(),
            format!("forbidden tools called: {}", list(&hit)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn step(name: &str, args: Option<&str>) -> Step {
        Step {
            name: name.into(),
            arguments: args.map(str::to_string),
            failed: false,
            trace_id: "t".into(),
            span_id: name.into(),
        }
    }

    fn item_with(t: Trajectory, metadata: Option<serde_json::Value>) -> DatasetItem {
        let mut item: DatasetItem =
            serde_json::from_value(serde_json::json!({"session_id": "s"})).unwrap();
        item.metadata = metadata;
        item.trajectory = Some(Arc::new(t));
        item
    }

    pub(super) fn trajectory(steps: Vec<Step>) -> Trajectory {
        Trajectory {
            steps,
            model_calls: 4,
            model_errors: 0,
            cost_usd: Some(0.02),
            start_unix_nano: 1_000_000_000,
            end_unix_nano: 31_000_000_000,
            longest_repeat_run: 1,
            final_output: Some("done".into()),
            first_input: Some("Find our refund policy".into()),
            span_count: 9,
            truncated: false,
        }
    }

    fn agent() -> DatasetItem {
        item_with(
            trajectory(vec![
                step("search", Some(r#"{"q":"refund policy"}"#)),
                step("read", Some(r#"{"path":"policy.md"}"#)),
                step("reply", Some(r#"{"text":"ok"}"#)),
            ]),
            None,
        )
    }

    fn choice(tools: &[&str], order: Order) -> ToolChoice {
        ToolChoice {
            tools: Some(tools.iter().map(|t| t.to_string()).collect()),
            order,
        }
    }

    /// What `attach` reads from a real store: the run an item names, its answer, and the
    /// arguments ingest moved to the blob store.
    #[tokio::test]
    async fn attach_reads_the_named_run_and_keeps_a_span_answer() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(
            dir.path(),
            crate::store::StoreConfig {
                compact_interval: None,
                blob_offload_bytes: 24, // the refund call's arguments go to the blob store
                disk_check_interval: None,
                disk_min_free_bytes: 0,
                disk_warn_free_bytes: 0,
                ..Default::default()
            },
        )
        .unwrap();
        let span = |trace: &str, id: &str, start: u64, kind: &str| {
            let mut s = crate::store::test_span(trace, id, start);
            s.session_id = Some("s1".into());
            s.oi_kind = Some(kind.into());
            s
        };
        let tool = |trace: &str, id: &str, start: u64, name: &str, args: &str| {
            let mut s = span(trace, id, start, "TOOL");
            s.raw_attributes.insert("tool.name".into(), name.into());
            s.raw_attributes
                .insert("gen_ai.tool.call.arguments".into(), args.into());
            s
        };
        let mut first = span("t1", "01", 10, "LLM");
        first.input_value = Some("Refund order 42".into());
        first.output_value = Some("Looking it up.".into());
        // The session's last model call answered nothing.
        let silent = span("t2", "03", 30, "LLM");
        let mut spans = vec![
            first,
            tool(
                "t1",
                "02",
                20,
                "refund",
                r#"{"id":42,"reason":"damaged in transit"}"#,
            ),
            silent,
            tool("t2", "04", 40, "delete_file", r#"{"p":"/"}"#),
        ];
        assert!(
            store.offload_payloads(&mut spans) >= 1,
            "the long arguments were offloaded"
        );
        store.ingest_batch(spans, &[]).await.unwrap();

        let item =
            |json: serde_json::Value| -> DatasetItem { serde_json::from_value(json).unwrap() };
        let mut items = vec![
            item(serde_json::json!({"session_id": "s1"})),
            item(serde_json::json!({"session_id": "s1", "trace_id": "t1"})),
            item(serde_json::json!({"trace_id": "t1"})),
            item(serde_json::json!({"trace_id": "t1", "span_id": "02", "output": ""})),
        ];
        let a = attach(&store, &mut items).unwrap();
        assert_eq!((a.found, a.missing), (4, 0));
        let names = |i: &DatasetItem| i.trajectory.as_deref().unwrap().names().join(",");

        // The session: both turns; its last call said nothing, so there is no final answer.
        assert_eq!(names(&items[0]), "refund,delete_file");
        assert_eq!(items[0].output, "", "not the first turn's reply");
        // An offloaded argument is read back as the arguments, not as a blob reference.
        let args = ToolArgs::compile(
            &[(
                "refund".to_string(),
                serde_json::json!({"type": "object", "required": ["id"]}),
            )]
            .into(),
        )
        .unwrap();
        assert!(args.score(&items[0]).unwrap().passed);
        // Naming a trace narrows the run to it, as the score attaches to it.
        assert_eq!(names(&items[1]), "refund");
        assert!(
            ForbiddenTools {
                tools: vec!["delete_file".into()]
            }
            .score(&items[1])
            .unwrap()
            .passed
        );
        // A trace item with no output takes its trace's answer...
        assert_eq!(items[2].output, "Looking it up.");
        // ...but a span's own empty answer stays empty (its trace answered "Looking it up."): the
        // empty answer is what is under test.
        assert_eq!(items[3].output, "");
    }

    /// Only a session read whole is scanned for: an item that also names a trace reads the trace.
    #[test]
    fn a_session_is_scanned_only_when_read_whole() {
        let item =
            |json: serde_json::Value| -> DatasetItem { serde_json::from_value(json).unwrap() };
        let items = vec![
            item(serde_json::json!({"session_id": "s1", "trace_id": "t1"})),
            item(serde_json::json!({"session_id": "s2"})),
            item(serde_json::json!({"session_id": "s3", "trace_id": ""})),
            item(serde_json::json!({"session_id": "", "trace_id": "t4"})),
        ];
        let read: Vec<&str> = sessions_read_whole(&items).into_iter().collect();
        assert_eq!(read, ["s2", "s3"]);
    }

    /// A tool traced at two layers is one call, and the layer that recorded the arguments lends
    /// them to it: `tool_args` checks them, and three such calls in a row are a loop.
    #[test]
    fn a_nested_copy_lends_its_arguments_to_the_call() {
        let mut spans = Vec::new();
        for i in 0..3u64 {
            let outer_id = format!("o{i}");
            let mut outer = crate::store::test_span("t", &outer_id, 10 * i + 1);
            outer.oi_kind = Some("TOOL".into());
            outer
                .raw_attributes
                .insert("tool.name".into(), "search".into());
            let mut inner = crate::store::test_span("t", &format!("i{i}"), 10 * i + 2);
            inner.oi_kind = Some("TOOL".into());
            inner.parent_span_id = Some(outer_id);
            inner
                .raw_attributes
                .insert("tool.name".into(), "search".into());
            inner
                .raw_attributes
                .insert("gen_ai.tool.call.arguments".into(), r#"{"q":"x"}"#.into());
            spans.extend([outer, inner]);
        }
        let t = crate::sessions::trajectory(&spans, |_| true, false).unwrap();
        assert_eq!(t.steps.len(), 3, "each call once, not its two layers");
        assert!(t
            .steps
            .iter()
            .all(|s| s.arguments.as_deref() == Some(r#"{"q":"x"}"#)));
        assert_eq!(t.longest_repeat_run, 3, "now visible as a loop");
        let item = item_with(t, None);
        assert!(!Loop { max_identical: 2 }.score(&item).unwrap().passed);
    }

    #[test]
    fn tool_choice_known_answers() {
        let a = agent();
        let s = |e: &ToolChoice| e.score(&a).unwrap();
        assert!(s(&choice(&["reply", "search"], Order::Subset)).passed);
        let partial = s(&choice(&["search", "escalate"], Order::Subset));
        assert_eq!((partial.value, partial.passed), (0.5, false));
        assert!(partial.comment.unwrap().contains("missing: escalate"));
        assert!(s(&choice(&["search", "reply"], Order::Ordered)).passed);
        assert!(!s(&choice(&["reply", "search"], Order::Ordered)).passed);
        assert!(s(&choice(&["search", "read", "reply"], Order::Exact)).passed);
        assert!(!s(&choice(&["search", "reply"], Order::Exact)).passed);
        // An item's own expectation wins over the config's.
        let mut own = agent();
        own.metadata = Some(serde_json::json!({"expected_tools": ["escalate"]}));
        assert!(
            !choice(&["search"], Order::Subset)
                .score(&own)
                .unwrap()
                .passed
        );
        // No expectation anywhere, or no trajectory: skipped.
        let none = ToolChoice {
            tools: None,
            order: Order::Subset,
        };
        assert_eq!(none.score(&a), None);
        let mut bare = agent();
        bare.trajectory = None;
        assert_eq!(choice(&["search"], Order::Subset).score(&bare), None);
    }

    #[test]
    fn tool_args_validates_each_call_with_a_schema() {
        let schema = |s: serde_json::Value| -> BTreeMap<String, serde_json::Value> {
            [("search".to_string(), s)].into()
        };
        let strict = ToolArgs::compile(&schema(serde_json::json!({
            "type": "object", "required": ["q"],
            "properties": {"q": {"type": "string", "minLength": 3}}
        })))
        .unwrap();
        assert!(strict.score(&agent()).unwrap().passed);
        let bad = item_with(
            trajectory(vec![
                step("search", Some(r#"{"q":"ok?"}"#)),
                step("search", Some(r#"{"query":"x"}"#)),
                step("search", None),
                step("search", Some("not json")),
            ]),
            None,
        );
        let r = strict.score(&bad).unwrap();
        assert_eq!((r.value, r.passed), (0.25, false));
        assert!(r.comment.unwrap().contains("1 of 4 call(s) valid"));
        // A trajectory that never called a checked tool: nothing to check, skipped.
        let other = item_with(trajectory(vec![step("read", None)]), None);
        assert_eq!(strict.score(&other), None);
        assert!(ToolArgs::compile(&BTreeMap::new()).is_err());
        assert!(ToolArgs::compile(&schema(serde_json::json!({"type": 7}))).is_err());
    }

    #[test]
    fn budgets_loops_and_forbidden_tools() {
        let a = agent();
        let steps = |s, t| StepBudget {
            max_steps: s,
            max_tool_calls: t,
        };
        assert!(steps(Some(4), None).score(&a).unwrap().passed);
        assert!(!steps(Some(3), None).score(&a).unwrap().passed);
        assert!(!steps(None, Some(2)).score(&a).unwrap().passed);
        assert!(CostBudget { max_usd: 0.02 }.score(&a).unwrap().passed);
        assert!(!CostBudget { max_usd: 0.01 }.score(&a).unwrap().passed);
        let mut unpriced = agent();
        let mut t = trajectory(vec![]);
        t.cost_usd = None;
        unpriced.trajectory = Some(Arc::new(t));
        assert_eq!(
            CostBudget { max_usd: 1.0 }.score(&unpriced),
            None,
            "nothing priced is skipped, not free"
        );
        assert!(TimeBudget { max_secs: 30.0 }.score(&a).unwrap().passed);
        assert!(!TimeBudget { max_secs: 29.9 }.score(&a).unwrap().passed);
        let mut looping = trajectory(vec![]);
        looping.longest_repeat_run = 3;
        let looping = item_with(looping, None);
        assert!(Loop { max_identical: 2 }.score(&a).unwrap().passed);
        assert!(!Loop { max_identical: 2 }.score(&looping).unwrap().passed);
        let forbid = |t: &[&str]| ForbiddenTools {
            tools: t.iter().map(|t| t.to_string()).collect(),
        };
        assert!(forbid(&["delete_repo"]).score(&a).unwrap().passed);
        let r = forbid(&["re*"]).score(&a).unwrap();
        assert!(!r.passed);
        assert_eq!(r.comment.unwrap(), "forbidden tools called: read, reply");
    }
}

/// Known answers on real recorded sessions (criterion S6.2): Claude Code 2.1.306, Codex 0.163.0
/// and Gemini CLI 0.65.0, as captured in `tests/fixtures/` by `scripts/capture-coding-agent.sh`.
#[cfg(test)]
mod recorded {
    use super::*;
    use crate::eval::EvaluatorSpec;
    use crate::logs::{normalize_logs, LogsPolicy};

    const GEMINI: &str = include_str!("../tests/fixtures/gemini-cli/0.65.0/session.logs.json");

    /// The recording's one session, as `eval run` would attach it.
    fn session(json: &str) -> (DatasetItem, crate::sessions::SessionRollup) {
        let spans = normalize_logs(&crate::claude_code::tests::logs(json), LogsPolicy::Genai).spans;
        let id = spans.iter().find_map(|s| s.session_id.clone()).unwrap();
        let t =
            crate::sessions::trajectory(&spans, |s| s.session_id.as_deref() == Some(&id), false)
                .unwrap();
        let rollup = crate::sessions::rollup(&spans, &id, false).unwrap();
        let mut item: DatasetItem =
            serde_json::from_value(serde_json::json!({ "session_id": id })).unwrap();
        item.trajectory = Some(Arc::new(t));
        (item, rollup)
    }

    /// Score `item` with the evaluator in `yaml`, as an eval config writes it.
    fn score(item: &DatasetItem, yaml: &str) -> Option<ItemScore> {
        let spec: EvaluatorSpec = serde_yaml::from_str(yaml).unwrap();
        spec.evaluate(item).unwrap()
    }

    fn passes(item: &DatasetItem, yaml: &str) -> bool {
        score(item, yaml)
            .unwrap_or_else(|| panic!("skipped: {yaml}"))
            .passed
    }

    fn names(item: &DatasetItem) -> Vec<&str> {
        item.trajectory.as_deref().unwrap().names()
    }

    #[test]
    fn the_trajectory_and_the_session_rollup_agree_on_every_recording() {
        for json in [
            crate::claude_code::tests::EVENTS_ONLY,
            crate::codex::tests::SESSION_LOGS,
            GEMINI,
        ] {
            let (item, r) = session(json);
            let t = item.trajectory.as_deref().unwrap();
            assert_eq!(t.steps.len(), r.tool_calls);
            assert_eq!(t.model_calls, r.llm_calls);
            assert_eq!(t.steps.iter().filter(|s| s.failed).count(), r.tool_errors);
            assert_eq!(t.longest_repeat_run, r.longest_repeat_run);
        }
    }

    #[test]
    fn claude_code_known_answers() {
        let (a, _) = session(crate::claude_code::tests::EVENTS_ONLY);
        assert_eq!(names(&a), ["Bash", "Write"]);
        assert!(passes(
            &a,
            "type: tool_choice\ntools: [Bash, Write]\norder: ordered"
        ));
        assert!(!passes(
            &a,
            "type: tool_choice\ntools: [Write, Bash]\norder: exact"
        ));
        assert!(!passes(&a, "type: forbidden_tools\ntools: [Bash]"));
        assert!(passes(&a, "type: step_budget\nmax_steps: 2"));
        assert!(!passes(&a, "type: step_budget\nmax_steps: 1"));
        assert!(passes(&a, "type: loop"));
        // Events-only logs record no arguments (OTEL_LOG_TOOL_DETAILS unset): a schema cannot
        // be shown to hold, so the gate fails rather than passing on no evidence.
        let r = score(&a, "type: tool_args\nschemas:\n  Bash: {type: object}").unwrap();
        assert!(!r.passed);
        assert!(r.comment.unwrap().contains("no arguments recorded"));
    }

    #[test]
    fn codex_known_answers() {
        let (a, _) = session(crate::codex::tests::SESSION_LOGS);
        assert_eq!(
            names(&a),
            [
                "exec_command",
                "tool_search",
                "mcp__weather__get_weather",
                "exec_command",
                "mcp__weather__get_weather"
            ]
        );
        assert!(passes(
            &a,
            "type: tool_choice\ntools: [exec_command, tool_search]"
        ));
        assert!(passes(
            &a,
            "type: tool_choice\ntools: [tool_search, exec_command]\norder: ordered"
        ));
        assert!(!passes(
            &a,
            "type: tool_choice\ntools: [exec_command, tool_search]\norder: exact"
        ));
        let mcp = score(&a, "type: forbidden_tools\ntools: [\"mcp__*\"]").unwrap();
        assert!(!mcp.passed);
        assert_eq!(
            mcp.comment.unwrap(),
            "forbidden tools called: mcp__weather__get_weather"
        );
        // Both shell calls name their command; neither weather call asked for Berlin.
        let shell = score(
            &a,
            "type: tool_args\nschemas:\n  exec_command: {type: object, required: [cmd], \
             properties: {cmd: {type: string}}}",
        )
        .unwrap();
        assert_eq!((shell.value, shell.passed), (1.0, true));
        let berlin = score(
            &a,
            "type: tool_args\nschemas:\n  mcp__weather__get_weather: {type: object, \
             properties: {city: {enum: [Berlin]}}}",
        )
        .unwrap();
        assert_eq!((berlin.value, berlin.passed), (0.0, false));
        assert!(
            !passes(&a, "type: step_budget\nmax_steps: 5"),
            "seven model calls"
        );
        assert!(passes(
            &a,
            "type: step_budget\nmax_steps: 7\nmax_tool_calls: 5"
        ));
        assert!(passes(&a, "type: cost_budget\nmax_usd: 0.01"));
        assert!(!passes(&a, "type: cost_budget\nmax_usd: 0.005"));
        // The two weather calls are in different turns: a retry across turns is not a loop.
        assert!(passes(&a, "type: loop\nmax_identical: 1"));
    }

    /// What a judge rail is shown of a real session: exactly these lines.
    #[test]
    fn a_judge_sees_the_codex_session_like_this() {
        let (a, _) = session(crate::codex::tests::SESSION_LOGS);
        assert_eq!(
            a.trajectory.as_deref().unwrap().render(),
            "1. exec_command({\"cmd\": \"echo evald\"})\n\
             2. tool_search(weather)\n\
             3. mcp__weather__get_weather({\"city\": \"Paris\"})\n\
             4. exec_command({\"cmd\": \"exit 3\"}) -> FAILED\n\
             5. mcp__weather__get_weather({\"city\": \"Paris\"}) -> FAILED\n\
             7 model call(s), 5 tool call(s), 2 failed"
        );
    }

    #[test]
    fn a_long_session_is_shown_bounded() {
        use super::tests::{step, trajectory};
        let long = "x".repeat(ARGS_SHOWN + 50);
        let steps: Vec<Step> = (0..STEPS_SHOWN + 10)
            .map(|i| step(&format!("t{i}"), Some(&long)))
            .collect();
        let shown = trajectory(steps).render();
        assert_eq!(
            shown.lines().filter(|l| l.contains("(xxx")).count(),
            STEPS_SHOWN
        );
        assert!(shown.contains("... and 10 more tool call(s) not shown"));
        assert!(shown.contains(&format!("({}…)", "x".repeat(ARGS_SHOWN))));
        assert_eq!(cut("héllo", 2), "hé…");
        assert_eq!(cut("hi", 2), "hi");
    }

    #[test]
    fn gemini_cli_known_answers() {
        let (a, _) = session(GEMINI);
        assert_eq!(
            names(&a),
            [
                "run_shell_command",
                "mcp__weather__get_weather",
                "run_shell_command",
                "run_shell_command"
            ]
        );
        assert!(passes(
            &a,
            "type: tool_choice\ntools: [run_shell_command, mcp__weather__get_weather]"
        ));
        assert!(!passes(
            &a,
            "type: forbidden_tools\ntools: [run_shell_command]"
        ));
        assert!(passes(&a, "type: step_budget\nmax_steps: 6"));
        assert!(
            !passes(&a, "type: step_budget\nmax_tool_calls: 3"),
            "four tool calls"
        );
        assert!(passes(&a, "type: time_budget\nmax_secs: 5"));
        assert!(!passes(&a, "type: time_budget\nmax_secs: 4"));
    }
}
