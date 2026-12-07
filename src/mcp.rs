//! MCP: a coding agent asks evald about your own traces, sessions, costs and eval runs.
//!
//! The [Model Context Protocol](https://modelcontextprotocol.io) server, on two transports:
//!
//! * **`POST /mcp` on `evald serve`** (Streamable HTTP, JSON responses, no session state): the
//!   normal setup, since the running server holds the store. Behind the same bearer gate as every
//!   other route. `claude mcp add --transport http evald http://127.0.0.1:4318/mcp`.
//! * **`evald mcp --data-dir <dir>`** on stdio, for a store no server holds (a CI run's store,
//!   a copy, `evald demo`): the store's lock is exclusive, so it cannot share a running server's.
//!
//! **Read-only by default.** The read tools are thin layers over what the CLI and the REST reads
//! already do: [`crate::sql`], the session rollup, `evald cost`, `evald latency`,
//! `evald eval compare`. Each write tool sits behind its own [`Scope`], granted with
//! `--mcp-allow-writes=<scopes>` (serve) or `--allow-writes=<scopes>` (stdio): `scores`
//! (`add_score`), `datasets` (`add_to_dataset`), `monitors` (`monitor_test`) and `evals`
//! (`run_eval`). A tool whose scope is not granted is not listed, and a call to it is refused.
//! Every call to a write tool, refused or not, is audited: an `evald.mcp` span in the store and a
//! log line.
//!
//! Nothing here makes an outbound call unless `judge-calls` is granted: an answer comes from the
//! local store and stays on the machine. Without it `run_eval` reads its judges' scores from the
//! judge cache and fails on an item the cache does not hold.
//!
//! Long strings in an answer (a captured prompt, a completion) are cut at [`MAX_STRING`]
//! characters, marked, so one trace cannot fill the agent's context; the REST reads and SQL
//! return them whole.

use std::path::Path;

use serde_json::{json, Map, Value as Json};

use crate::{DataType, Score, ScoreSource, ScoreTarget, Store, StoreConfig};

/// Protocol revisions this server speaks, newest first. `initialize` answers with the client's
/// revision when it is one of these, else with the newest.
pub const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

/// Longest string kept in a tool result before it is cut.
pub const MAX_STRING: usize = 2_000;

/// One thing a connected agent may be allowed to do beyond reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// `add_to_dataset`: add items to a dataset under `<data_dir>/datasets/`.
    Datasets,
    /// `add_score`: write a score onto a span, trace or session.
    Scores,
    /// `monitor_test`: replay monitor rules over stored history.
    Monitors,
    /// `run_eval`: run an eval config and store its scores.
    Evals,
    /// Let `run_eval` call its judges' endpoints, which sends items off the machine. Without it
    /// a judge is answered from the judge cache or the run fails.
    JudgeCalls,
}

impl Scope {
    pub const ALL: [Scope; 5] = [
        Scope::Datasets,
        Scope::Scores,
        Scope::Monitors,
        Scope::Evals,
        Scope::JudgeCalls,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Scope::Datasets => "datasets",
            Scope::Scores => "scores",
            Scope::Monitors => "monitors",
            Scope::Evals => "evals",
            Scope::JudgeCalls => "judge-calls",
        }
    }

    fn bit(self) -> u8 {
        1 << self as u8
    }
}

/// What the connected agent may do: the [`Scope`]s granted. The default grants none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Access {
    scopes: u8,
}

impl Access {
    /// Read-only: no write tool is listed or callable.
    pub const READ_ONLY: Access = Access { scopes: 0 };

    /// `self` with `scope` granted too.
    pub const fn grant(self, scope: Scope) -> Access {
        Access {
            scopes: self.scopes | 1 << scope as u8,
        }
    }

    pub fn allows(self, scope: Scope) -> bool {
        self.scopes & scope.bit() != 0
    }

    pub fn scopes(self) -> impl Iterator<Item = Scope> {
        Scope::ALL.into_iter().filter(move |s| self.allows(*s))
    }

    /// The granted scopes, comma-separated, or `read-only`.
    pub fn describe(self) -> String {
        let names: Vec<&str> = self.scopes().map(Scope::name).collect();
        if names.is_empty() {
            "read-only".into()
        } else {
            names.join(",")
        }
    }

    /// `--mcp-allow-writes` / `--allow-writes`: a comma-separated list of scopes. The flag given
    /// bare, or `true` (and the other truthy words a switch took), grants `scores`, which is all
    /// it granted before writes were scoped; `false`, `off`, `none` and the empty string grant
    /// none.
    pub fn parse(spec: &str) -> anyhow::Result<Access> {
        let spec = spec.trim().to_ascii_lowercase();
        match spec.as_str() {
            "true" | "t" | "yes" | "y" | "on" | "1" => {
                return Ok(Access::READ_ONLY.grant(Scope::Scores))
            }
            "" | "false" | "f" | "no" | "n" | "off" | "0" | "none" => return Ok(Access::READ_ONLY),
            _ => {}
        }
        let mut access = Access::READ_ONLY;
        for word in spec.split(',').map(str::trim).filter(|w| !w.is_empty()) {
            let scope = Scope::ALL
                .into_iter()
                .find(|s| s.name() == word || s.name().replace('-', "_") == word)
                .ok_or_else(|| {
                    let names: Vec<&str> = Scope::ALL.into_iter().map(Scope::name).collect();
                    anyhow::anyhow!(
                        "unknown write scope {word:?}: the scopes are {}",
                        names.join(", ")
                    )
                })?;
            access = access.grant(scope);
        }
        anyhow::ensure!(
            !access.allows(Scope::JudgeCalls) || access.allows(Scope::Evals),
            "judge-calls lets run_eval call a judge, so it needs evals too (evals,judge-calls)"
        );
        Ok(access)
    }
}

/// What a server grants its MCP clients: the write scopes, and the directory `run_eval` may read
/// eval configs and datasets from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Grant {
    pub access: Access,
    /// `None`: the store's data directory, where `add_to_dataset` writes.
    pub eval_root: Option<std::path::PathBuf>,
}

impl From<Access> for Grant {
    fn from(access: Access) -> Grant {
        Grant {
            access,
            eval_root: None,
        }
    }
}

/// The scope a write tool needs; `None` for a read tool.
fn scope_of(tool: &str) -> Option<Scope> {
    WRITE_TOOLS
        .iter()
        .find(|(name, _)| *name == tool)
        .map(|(_, scope)| *scope)
}

/// The service name of the spans that audit write calls.
pub const MCP_SERVICE: &str = "evald.mcp";

/// JSON-RPC error codes.
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// Handle one message (or a batch, which the 2025-03-26 revision allows). `None` when nothing
/// is owed in reply: a notification, or a response from the client.
pub async fn handle(store: &Store, grant: &Grant, msg: Json) -> Option<Json> {
    let access = grant.access;
    if let Json::Array(batch) = msg {
        if batch.is_empty() {
            return Some(error(Json::Null, INVALID_REQUEST, "empty batch"));
        }
        let mut out = Vec::new();
        for m in batch {
            if let Some(r) = Box::pin(handle(store, grant, m)).await {
                out.push(r);
            }
        }
        return (!out.is_empty()).then_some(Json::Array(out));
    }
    let Json::Object(m) = msg else {
        return Some(error(
            Json::Null,
            INVALID_REQUEST,
            "a message is a JSON object",
        ));
    };
    let id = m.get("id").cloned();
    let Some(method) = m.get("method").and_then(Json::as_str) else {
        // A response or an error from the client (to nothing we asked): nothing owed.
        return None;
    };
    // A notification (no id) gets no reply, whatever it is.
    let id = id?;
    let params = m.get("params").cloned().unwrap_or(Json::Null);
    Some(match method {
        "initialize" => ok(id, initialize(&params, access)),
        "ping" => ok(id, json!({})),
        "tools/list" => ok(id, json!({ "tools": tools(access) })),
        "tools/call" => match call(store, grant, &params).await {
            Ok(result) => ok(id, result),
            Err(msg) => error(id, INVALID_PARAMS, &msg),
        },
        // No resources or prompts: say so in the shape a client expects, rather than an error.
        "resources/list" => ok(id, json!({ "resources": [] })),
        "prompts/list" => ok(id, json!({ "prompts": [] })),
        other => error(id, METHOD_NOT_FOUND, &format!("method not found: {other}")),
    })
}

/// The JSON-RPC error for a body that is not JSON at all.
pub fn parse_error(detail: &str) -> Json {
    error(Json::Null, PARSE_ERROR, &format!("parse error: {detail}"))
}

fn ok(id: Json, result: Json) -> Json {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error(id: Json, code: i64, message: &str) -> Json {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn initialize(params: &Json, access: Access) -> Json {
    let asked = params.get("protocolVersion").and_then(Json::as_str);
    let version = asked
        .filter(|v| PROTOCOL_VERSIONS.contains(v))
        .unwrap_or(PROTOCOL_VERSIONS[0]);
    let writes = if access == Access::READ_ONLY {
        " Read-only.".to_string()
    } else {
        let tools: Vec<&str> = WRITE_TOOLS
            .iter()
            .filter(|(_, scope)| access.allows(*scope))
            .map(|(name, _)| *name)
            .collect();
        let judges = if access.allows(Scope::JudgeCalls) {
            "run_eval may call its judges' endpoints."
        } else if access.allows(Scope::Evals) {
            "run_eval answers judges from the judge cache only."
        } else {
            ""
        };
        format!(" Write tools: {}. {judges}", tools.join(", "))
            .trim_end()
            .to_string()
    };
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": "evald", "version": env!("CARGO_PKG_VERSION") },
        "instructions": format!(
            "evald stores this machine's LLM and agent traces, sessions, costs and eval runs. \
             Start with list_sessions or cost_report; sql answers anything else (tables `spans`, \
             `scores` and `span_links`; spans.raw_attributes_json holds every attribute).{writes}"
        ),
    })
}

/// One tool's listing.
fn tool(
    name: &str,
    title: &str,
    description: &str,
    properties: Json,
    required: &[&str],
    read_only: bool,
) -> Json {
    json!({
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": { "type": "object", "properties": properties, "required": required },
        "annotations": { "readOnlyHint": read_only, "openWorldHint": false },
    })
}

/// The write tools, each behind the scope [`scope_of`] names.
/// The write tools and the scope each needs: the one list [`scope_of`], [`initialize`] and the
/// gate in [`call`] read. A tool missing from it is a read tool, listed to every client.
const WRITE_TOOLS: [(&str, Scope); 4] = [
    ("add_to_dataset", Scope::Datasets),
    ("add_score", Scope::Scores),
    ("monitor_test", Scope::Monitors),
    ("run_eval", Scope::Evals),
];

fn tools(access: Access) -> Vec<Json> {
    let limit = json!({ "type": "integer", "minimum": 1, "description": "Most rows to return." });
    let mut out = vec![
        tool(
            "sql",
            "Run a read-only SQL query",
            "DataFusion SQL over the store, read-only. Tables: `spans` (trace_id, span_id, \
             parent_span_id, name, oi_kind, model, provider, prompt_tokens, completion_tokens, \
             total_tokens, cost_usd, input_value, output_value, session_id, user_id, \
             service_name, start_unix_nano, end_unix_nano, status_code, raw_attributes_json) \
             and `scores` (id, target_type, target_id, name, num_value, str_value, source, \
             comment, config_id, ts_unix_nano). scores.target_id joins spans.span_id. \
             `span_links` (trace_id, span_id, start_unix_nano, linked_trace_id, linked_span_id, \
             link_attributes_json) has one row per OTel span link, from a span to another \
             (often in another trace) that caused it.",
            json!({ "sql": { "type": "string" }, "limit": limit }),
            &["sql"],
            true,
        ),
        tool(
            "get_trace",
            "Get one trace",
            "Every span of a trace in start order, with the scores attached to it.",
            json!({ "trace_id": { "type": "string", "description": "32 hex characters" } }),
            &["trace_id"],
            true,
        ),
        tool(
            "list_sessions",
            "List recent sessions",
            "The most recently active sessions (an agent's or a chat's run across traces): \
             model and tool calls, failures, cost, steps per trace, suspected tool loops.",
            json!({ "limit": limit }),
            &[],
            true,
        ),
        tool(
            "get_session",
            "Get one session",
            "One session rolled up: duration, traces, model calls, tool calls by tool, tool \
             error rate, repeated identical tool calls, cost, models, agents.",
            json!({ "session_id": { "type": "string" } }),
            &["session_id"],
            true,
        ),
        tool(
            "cost_report",
            "Spend by model, user, session, service, provider or version",
            "Tokens and USD cost grouped by one dimension, biggest spend first. Spans without a \
             price are counted in missing_cost, never as $0. `version` is the app's \
             service.version, `prompt_version` the prompt's, and `attr:<key>` any attribute.",
            json!({
                "by": { "anyOf": [
                    { "type": "string", "enum": ["model", "user", "session", "service", "provider", "version", "prompt_version"] },
                    { "type": "string", "pattern": "^attr:.+" }
                ] },
                "limit": limit,
            }),
            &[],
            true,
        ),
        tool(
            "latency_report",
            "Model-call latency percentiles",
            "Exact p50 / p95 / p99 / max of model-call duration (ms) and time to first token, \
             grouped by model, provider or service.",
            json!({
                "by": { "type": "string", "enum": ["model", "provider", "service"] },
                "limit": limit,
            }),
            &[],
            true,
        ),
        tool(
            "compare_runs",
            "Compare two eval runs",
            "Per evaluator: run A's and run B's mean, the delta (B - A), and where both runs \
             carry statistics a t-test (p-value, confidence interval on the delta): paired on \
             the per-item differences when both runs scored the same items (with a bootstrap \
             interval), else Welch's, with why. A negative delta is a regression. With a \
             `margin`, also a one-sided paired non-inferiority verdict per evaluator and per \
             slice: is B no worse than A by more than the margin. With `by`, run_a and run_b are \
             two values of a facet instead (`by: version`, 1.4.0 and 1.5.0), and the scores \
             compared are those stored on each value's production spans, traces and sessions, \
             with Welch's test.",
            json!({
                "run_a": { "type": "string", "description": "baseline run id, or with `by` the baseline value" },
                "run_b": { "type": "string", "description": "candidate run id, or with `by` the candidate value" },
                "by": { "type": "string", "description": "compare production traffic by a facet: version (service.version), prompt_version, or attr:<key>" },
                "alpha": { "type": "number", "description": "significance level, default 0.05" },
                "margin": { "type": "number", "description": "non-inferiority margin (e.g. 0.02); omit for none" },
            }),
            &["run_a", "run_b"],
            true,
        ),
        tool(
            "failing_items",
            "The lowest-scoring items of an eval run",
            "A run's per-item scores below a value (default 1, i.e. anything not perfect), \
             lowest first, each with the span or trace it scored: get_trace shows what happened.",
            json!({
                "run_id": { "type": "string" },
                "evaluator": { "type": "string", "description": "only this evaluator" },
                "below": { "type": "number" },
                "limit": limit,
            }),
            &["run_id"],
            true,
        ),
    ];
    if access.allows(Scope::Datasets) {
        out.push(tool(
            "add_to_dataset",
            "Add items to a dataset",
            "Add items to the dataset `<data_dir>/datasets/<dataset>.jsonl`, which an eval \
             config names as its `dataset:`, and refresh its manifest, recording this call as a \
             source. Give `sql` (a read-only query whose rows become items, as `evald dataset \
             from-sql` maps them: id, input/input_value, output/output_value, \
             expected/expected_output, context, trace_id, span_id, session_id; the other \
             columns go into metadata) or `items` (dataset items as JSON objects). Existing lines \
             are kept; an item whose input and expected output are already there is left out \
             unless `dedupe` is false.",
            json!({
                "dataset": { "type": "string", "description": "dataset name: letters, digits, '.', '_' or '-'" },
                "sql": { "type": "string" },
                "map": { "type": "array", "items": { "type": "string" }, "description": "field=column, as `dataset from-sql --map`" },
                "items": { "type": "array", "items": { "type": "object" } },
                "create": { "type": "boolean", "description": "refuse if the dataset exists (default false: add to it)" },
                "dedupe": { "type": "boolean", "description": "default true" },
            }),
            &["dataset"],
            false,
        ));
    }
    if access.allows(Scope::Scores) {
        out.push(tool(
            "add_score",
            "Score a span, trace or session",
            "Write a score (a number, or a label) onto a span, trace or session, as source `api`.",
            json!({
                "target_type": { "type": "string", "enum": ["span", "trace", "session"] },
                "target_id": { "type": "string" },
                "name": { "type": "string" },
                "value": { "type": "number" },
                "label": { "type": "string" },
                "comment": { "type": "string" },
            }),
            &["target_type", "target_id", "name"],
            false,
        ));
    }
    if access.allows(Scope::Monitors) {
        out.push(tool(
            "monitor_test",
            "Backtest monitor rules",
            "Replay monitor rules (a monitors file's YAML) over the store's history as the live \
             evaluator would have run them, as `evald monitor test` does: per rule, how many \
             windows matched, the range of values, and each time it would have fired and \
             resolved. Nothing is sent and no state is written.",
            json!({
                "rules": { "type": "string", "description": "monitors YAML: `monitors:` (and `webhooks:`, which are not called)" },
                "since": { "type": "string", "description": "how far back, e.g. 7d, 12h (default 7d)" },
                "step": { "type": "string", "description": "evaluate every this long instead of each rule's `every`" },
            }),
            &["rules"],
            true,
        ));
    }
    if access.allows(Scope::Evals) {
        let judges = if access.allows(Scope::JudgeCalls) {
            "Judges are called for items the judge cache does not hold."
        } else {
            "Judges make no call: each item is answered from the judge cache, and the run fails \
             on one the cache does not hold."
        };
        out.push(tool(
            "run_eval",
            "Run an eval config",
            &format!(
                "Run an eval config (eval.yaml) as `evald eval run` does, and store the run: its \
                 per-item scores, aggregates and manifest. Returns the run id (for compare_runs \
                 and failing_items), each evaluator's mean and pass rate, and whether every \
                 threshold passed. {judges}"
            ),
            json!({
                "config": { "type": "string", "description": "path of the eval config on the machine evald runs on" },
            }),
            &["config"],
            false,
        ));
    }
    out
}

/// `tools/call`. `Err` is a protocol error (no such tool); a tool that fails returns
/// `isError: true` with the reason, which the agent can read and act on.
async fn call(store: &Store, grant: &Grant, params: &Json) -> Result<Json, String> {
    let access = grant.access;
    let name = params
        .get("name")
        .and_then(Json::as_str)
        .ok_or("tools/call needs a tool name")?;
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let scope = scope_of(name);
    if let Some(scope) = scope.filter(|s| !access.allows(*s)) {
        let why = format!(
            "{name} needs the `{}` write scope, which this server was not given: add `{0}` to \
             the scopes of evald serve --mcp-allow-writes, or of evald mcp --allow-writes",
            scope.name()
        );
        audit(
            store,
            name,
            scope,
            &args,
            Outcome::Refused(&why),
            unix_nanos(),
        )
        .await;
        return Err(why);
    }
    let known = tools(access)
        .iter()
        .any(|t| t["name"].as_str() == Some(name));
    if !known {
        return Err(format!("unknown tool: {name}"));
    }
    let start = unix_nanos();
    let result = run(store, grant, name, &args).await;
    if let Some(scope) = scope {
        let failed = result.as_ref().err().map(|e| format!("{e:#}"));
        let outcome = failed.as_deref().map_or(Outcome::Done, Outcome::Failed);
        audit(store, name, scope, &args, outcome, start).await;
    }
    Ok(match result {
        Ok(value) => {
            let value = trim(value);
            let structured = match value {
                Json::Object(_) => value,
                other => json!({ "result": other }),
            };
            json!({
                "content": [{ "type": "text", "text": structured.to_string() }],
                "structuredContent": structured,
                "isError": false,
            })
        }
        Err(e) => json!({
            "content": [{ "type": "text", "text": format!("{e:#}") }],
            "isError": true,
        }),
    })
}

fn arg_str<'a>(args: &'a Json, key: &str) -> anyhow::Result<&'a str> {
    args.get(key)
        .and_then(Json::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("`{key}` is required"))
}

fn arg_limit(args: &Json, default: usize, max: usize) -> usize {
    args.get("limit")
        .and_then(Json::as_u64)
        .map_or(default, |n| n as usize)
        .clamp(1, max)
}

/// A string literal for SQL built here (single quotes doubled).
fn sql_str(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn unix_nanos() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

/// How a call to a write tool ended, for its [`audit`] span.
#[derive(Debug, Clone, Copy)]
enum Outcome<'a> {
    Done,
    /// The tool ran and failed, saying why.
    Failed(&'a str),
    /// Its scope was not granted, so it did not run.
    Refused(&'a str),
}

/// Record a call to a write tool: an [`MCP_SERVICE`] span in the store (refused, failed or done,
/// with the tool, its scope and its arguments) and a log line. Best-effort: a store that cannot
/// take the span is logged, and the call's own answer stands.
async fn audit(
    store: &Store,
    tool: &str,
    scope: Scope,
    args: &Json,
    outcome: Outcome<'_>,
    start_unix_nano: u64,
) {
    use crate::logs::{derive_id, kv_str};
    use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
    use opentelemetry_proto::tonic::common::v1::InstrumentationScope;
    use opentelemetry_proto::tonic::resource::v1::Resource;
    use opentelemetry_proto::tonic::trace::v1::{
        span::SpanKind, status::StatusCode, ResourceSpans, ScopeSpans, Span, Status,
    };
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let (label, error) = match outcome {
        Outcome::Done => ("ok", None),
        Outcome::Failed(why) => ("failed", Some(why)),
        Outcome::Refused(why) => ("refused", Some(why)),
    };
    // The arguments as given, cut so that one call (10,000 items) cannot make a huge span.
    let arguments = {
        let text = args.to_string();
        let total = text.chars().count();
        if total > MAX_STRING {
            let kept: String = text.chars().take(MAX_STRING).collect();
            format!("{kept}… [{} more characters]", total - MAX_STRING)
        } else {
            text
        }
    };
    match outcome {
        Outcome::Done => tracing::info!(tool, scope = scope.name(), "mcp: write tool called"),
        Outcome::Failed(why) => {
            tracing::warn!(tool, scope = scope.name(), "mcp: write tool failed: {why}")
        }
        Outcome::Refused(why) => {
            tracing::warn!(tool, scope = scope.name(), "mcp: write refused: {why}")
        }
    }
    let end = unix_nanos().max(start_unix_nano);
    let seq = SEQ
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        .to_string();
    let start = start_unix_nano.to_string();
    let ids = ["evald.mcp", tool, start.as_str(), seq.as_str()];
    let mut attributes = vec![
        kv_str("evald.mcp.tool", tool),
        kv_str("evald.mcp.scope", scope.name()),
        kv_str("evald.mcp.outcome", label),
        kv_str("evald.mcp.arguments", &arguments),
    ];
    if let Some(why) = error {
        attributes.push(kv_str("evald.mcp.error", why));
    }
    let span = Span {
        trace_id: derive_id(16, &ids),
        span_id: derive_id(8, &ids),
        name: format!("mcp {tool}"),
        kind: SpanKind::Server as i32,
        start_time_unix_nano: start_unix_nano,
        end_time_unix_nano: end,
        attributes,
        // The status says only how it ended: redaction scans attributes, not the status
        // message, and the error can quote what the caller sent.
        status: error.map(|_| Status {
            code: StatusCode::Error as i32,
            message: label.to_string(),
        }),
        ..Default::default()
    };
    let spans = crate::normalize::normalize_request(&ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: Some(Resource {
                attributes: vec![kv_str("service.name", MCP_SERVICE)],
                ..Default::default()
            }),
            scope_spans: vec![ScopeSpans {
                scope: Some(InstrumentationScope {
                    name: MCP_SERVICE.into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    ..Default::default()
                }),
                spans: vec![span],
                ..Default::default()
            }],
            ..Default::default()
        }],
    });
    if let Err(e) = store.ingest_batch(spans, &[]).await {
        tracing::warn!(tool, error = %e, "mcp: could not record the write call's audit span");
    }
}

async fn run(store: &Store, grant: &Grant, name: &str, args: &Json) -> anyhow::Result<Json> {
    let access = grant.access;
    match name {
        "sql" => {
            let sql = arg_str(args, "sql")?;
            let r = crate::sql::query(store, sql, arg_limit(args, 200, 10_000)).await?;
            Ok(serde_json::to_value(r)?)
        }
        "get_trace" => {
            let trace_id = arg_str(args, "trace_id")?;
            let spans = store.trace(trace_id)?;
            anyhow::ensure!(!spans.is_empty(), "no spans for trace {trace_id}");
            let scores = store.trace_scores(trace_id)?;
            Ok(json!({ "trace_id": trace_id, "spans": spans, "scores": scores }))
        }
        "list_sessions" => {
            let spans = store.query(None, crate::sessions::SCAN_CAP)?;
            let truncated = spans.len() >= crate::sessions::SCAN_CAP;
            let mut rows = crate::sessions::rollups(&spans, truncated);
            rows.truncate(arg_limit(args, 20, 1_000));
            Ok(json!({ "sessions": rows }))
        }
        "get_session" => {
            let id = arg_str(args, "session_id")?;
            let spans = store.query(None, crate::sessions::SCAN_CAP)?;
            let truncated = spans.len() >= crate::sessions::SCAN_CAP;
            let r = crate::sessions::rollup(&spans, id, truncated)
                .ok_or_else(|| anyhow::anyhow!("no spans carry session id {id}"))?;
            Ok(serde_json::to_value(r)?)
        }
        "cost_report" => {
            let by = crate::cost::Dimension::parse(
                args.get("by").and_then(Json::as_str).unwrap_or("model"),
            )?;
            let rows = crate::cost::cost_rows(store, &by, arg_limit(args, 20, 1_000)).await?;
            Ok(json!({ "rows": rows }))
        }
        "latency_report" => {
            let by = crate::latency::Dimension::parse(
                args.get("by").and_then(Json::as_str).unwrap_or("model"),
            )?;
            let rows = crate::latency::latency_rows(store, by, arg_limit(args, 20, 1_000)).await?;
            Ok(json!({ "rows": rows }))
        }
        "compare_runs" => {
            let alpha = args.get("alpha").and_then(Json::as_f64).unwrap_or(0.05);
            anyhow::ensure!(alpha > 0.0 && alpha < 1.0, "`alpha` is between 0 and 1");
            let (run_a, run_b) = (arg_str(args, "run_a")?, arg_str(args, "run_b")?);
            let by = match args.get("by").and_then(Json::as_str) {
                Some(by) => Some(crate::facet::Facet::parse(by)?.ok_or_else(|| {
                    anyhow::anyhow!(
                        "unknown `by` {by:?} (expected one of: {})",
                        crate::facet::FACETS_HELP
                    )
                })?),
                None => None,
            };
            let margin = args.get("margin").and_then(Json::as_f64);
            anyhow::ensure!(
                by.is_none() || margin.is_none(),
                "`margin` needs two runs of the same items, not `by`"
            );
            let r = match &by {
                Some(facet) => {
                    crate::eval::compare_facet(store, facet, run_a, run_b, alpha).await?
                }
                None => crate::eval::compare_runs(store, run_a, run_b, alpha)?,
            };
            if let Some(m) = margin {
                anyhow::ensure!(m.is_finite() && m > 0.0, "`margin` is a positive number");
            }
            let non_inferiority: Option<Vec<Json>> = match margin {
                Some(m) => Some(
                    crate::eval::non_inferiority_rows(store, run_a, run_b, m, alpha)?
                        .iter()
                        .map(crate::eval::NonInferiorRow::to_json)
                        .collect(),
                ),
                None => None,
            };
            let rows: Vec<Json> = r
                .rows
                .iter()
                .map(|row| {
                    json!({
                        "evaluator": row.evaluator,
                        "a": row.a,
                        "b": row.b,
                        "delta": row.delta,
                        "n_a": row.n_a,
                        "n_b": row.n_b,
                        "p_value": row.signif.map(|s| s.p_two_sided),
                        "ci_low": row.signif.map(|s| s.ci_low),
                        "ci_high": row.signif.map(|s| s.ci_high),
                        "test": row.test.as_ref().map(crate::eval::TestUsed::name),
                        "unpaired_because": match &row.test {
                            Some(crate::eval::TestUsed::Welch { why }) => Some(why.as_str()),
                            _ => None,
                        },
                        "bootstrap_ci": row.bootstrap_ci.map(|(lo, hi)| [lo, hi]),
                    })
                })
                .collect();
            Ok(json!({
                "run_a": r.run_a,
                "run_b": r.run_b,
                "by": r.facet,
                "alpha": alpha,
                "rows": rows,
                "judge_changes": r.judge_changes,
                "dataset_change": r.dataset_change,
                "replay_a": r.replay_a,
                "replay_b": r.replay_b,
                "margin": margin,
                "non_inferiority": non_inferiority,
            }))
        }
        "failing_items" => {
            let run = arg_str(args, "run_id")?;
            let below = args.get("below").and_then(Json::as_f64).unwrap_or(1.0);
            anyhow::ensure!(below.is_finite(), "`below` is a number");
            let evaluator = match args.get("evaluator").and_then(Json::as_str) {
                Some(e) => format!(" AND name = {}", sql_str(e)),
                None => String::new(),
            };
            // A run's per-item scores carry its id as config_id; its aggregates are `<run>:agg:*`.
            let sql = format!(
                "SELECT name AS evaluator, num_value AS value, target_type, target_id, comment, id \
                 FROM scores WHERE config_id = {run_lit} AND NOT starts_with(id, {agg}) \
                 AND num_value < {below}{evaluator} ORDER BY num_value ASC, id",
                run_lit = sql_str(run),
                agg = sql_str(&format!("{run}:agg:")),
            );
            let r = crate::sql::query(store, &sql, arg_limit(args, 50, 10_000)).await?;
            Ok(json!({ "run_id": run, "below": below, "items": r.rows, "truncated": r.truncated }))
        }
        "add_score" => add_score(store, args),
        "add_to_dataset" => add_to_dataset(store, args).await,
        "monitor_test" => monitor_test(store, args).await,
        "run_eval" => {
            let config = std::path::absolute(arg_str(args, "config")?)?;
            let calls = if access.allows(Scope::JudgeCalls) {
                crate::judge::Calls::Live
            } else {
                crate::judge::Calls::CachedOnly
            };
            let root = grant
                .eval_root
                .as_deref()
                .unwrap_or_else(|| store.data_dir());
            let report = crate::eval::run_on(store, &config, calls, root).await?;
            let aggregates: Vec<Json> = report
                .aggregates
                .iter()
                .map(|a| {
                    let mut e = json!({
                        "evaluator": a.name,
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
                .collect();
            let slices: Vec<Json> = report
                .slices
                .iter()
                .map(|m| json!({ "key": m.key, "value": m.value, "evaluator": m.evaluator, "n": m.n, "mean": m.mean }))
                .collect();
            Ok(json!({
                "run_id": report.run_id,
                "name": report.name,
                "config": config,
                "items": report.item_count,
                "passed": report.passed(),
                "aggregates": aggregates,
                "slices": slices,
                "judge_calls": calls == crate::judge::Calls::Live,
            }))
        }
        other => anyhow::bail!("unknown tool: {other}"),
    }
}

fn add_score(store: &Store, args: &Json) -> anyhow::Result<Json> {
    let id = arg_str(args, "target_id")?.to_string();
    let target = match arg_str(args, "target_type")? {
        "span" => ScoreTarget::Span(id),
        "trace" => ScoreTarget::Trace(id),
        "session" => ScoreTarget::Session(id),
        other => anyhow::bail!("`target_type` is span, trace or session, not {other}"),
    };
    let name = arg_str(args, "name")?.to_string();
    let num_value = args.get("value").and_then(Json::as_f64);
    let str_value = args.get("label").and_then(Json::as_str).map(str::to_string);
    anyhow::ensure!(
        num_value.is_some() != str_value.is_some(),
        "give `value` (a number) or `label` (a string), one of them"
    );
    let ts_unix_nano = unix_nanos();
    let score = Score {
        reviewer: None,
        id: format!("mcp:{}:{name}:{ts_unix_nano}", target.key()),
        target,
        name,
        data_type: if num_value.is_some() {
            DataType::Numeric
        } else {
            DataType::Categorical
        },
        num_value,
        str_value,
        source: ScoreSource::Api,
        comment: args
            .get("comment")
            .and_then(Json::as_str)
            .map(str::to_string),
        config_id: None,
        agg_stats: None,
        ts_unix_nano,
    };
    store.put_scores(std::slice::from_ref(&score))?;
    Ok(json!({ "stored": score }))
}

/// The most rows `add_to_dataset` takes from one query.
const DATASET_ROWS: usize = 10_000;

/// The most windows `monitor_test` evaluates, across all its rules: a backtest runs one query
/// per window on the server, so an agent's is held well under `evald monitor test`'s.
pub const MCP_BACKTEST_WINDOWS: u64 = 5_000;

async fn add_to_dataset(store: &Store, args: &Json) -> anyhow::Result<Json> {
    use crate::dataset::version::{self, WriteMode};
    let name = arg_str(args, "dataset")?;
    // The name is checked before any query runs, and the error names the argument.
    crate::dataset::named_path(store.data_dir(), name)
        .map_err(|e| anyhow::anyhow!("`dataset`: {e}"))?;
    let sql = args
        .get("sql")
        .and_then(Json::as_str)
        .filter(|s| !s.trim().is_empty());
    let given = args.get("items").filter(|v| !v.is_null());
    let (items, skipped, detail) = match (sql, given) {
        (Some(sql), None) => {
            let map: Vec<String> = match args.get("map") {
                None | Some(Json::Null) => Vec::new(),
                Some(v) => serde_json::from_value(v.clone())
                    .map_err(|_| anyhow::anyhow!("`map` is a list of field=column strings"))?,
            };
            let map = crate::dataset::FieldMap::parse(&map)?;
            let (items, skipped) = crate::dataset::from_sql(store, sql, &map, DATASET_ROWS).await?;
            (items, skipped, sql.to_string())
        }
        (None, Some(v)) => {
            let items: Vec<crate::eval::DatasetItem> = serde_json::from_value(v.clone())
                .map_err(|e| anyhow::anyhow!("`items` is a list of dataset items: {e}"))?;
            let detail = format!("{} item(s) given", items.len());
            (items, crate::dataset::Skipped::default(), detail)
        }
        _ => anyhow::bail!("give `sql` (a query whose rows become items) or `items`, one of them"),
    };
    anyhow::ensure!(
        !items.is_empty(),
        "no items to add ({} row(s) had no output, {} named no span, trace or session)",
        skipped.no_output,
        skipped.no_provenance
    );
    let mode = if args.get("create").and_then(Json::as_bool).unwrap_or(false) {
        WriteMode::Create
    } else {
        WriteMode::Append
    };
    let dedupe = args.get("dedupe").and_then(Json::as_bool).unwrap_or(true);
    let source = version::Source::now("mcp", detail);
    let (path, report) =
        crate::dataset::add_named(store.data_dir(), name, items, mode, dedupe, source).await?;
    Ok(json!({
        "path": path,
        "added": report.added,
        "duplicates": report.duplicates,
        "skipped_no_output": skipped.no_output,
        "skipped_no_provenance": skipped.no_provenance,
        "total": report.total,
        "hash": report.hash,
    }))
}

async fn monitor_test(store: &Store, args: &Json) -> anyhow::Result<Json> {
    use crate::monitor;
    let rules = monitor::Rules::parse(arg_str(args, "rules")?, Path::new("."))
        .map_err(|e| anyhow::anyhow!("rules: {e:#}"))?;
    let since = monitor::parse_duration(args.get("since").and_then(Json::as_str).unwrap_or("7d"))?;
    let step = match args.get("step").and_then(Json::as_str) {
        Some(s) => Some(monitor::parse_duration(s)?),
        None => None,
    };
    let to = unix_nanos();
    let from = to.saturating_sub(u64::try_from(since.as_nanos()).unwrap_or(u64::MAX));
    let limits = monitor::Windows {
        per_rule: MCP_BACKTEST_WINDOWS,
        in_all: MCP_BACKTEST_WINDOWS,
    };
    let results = monitor::backtest_capped(store, &rules, from, to, step, limits).await?;
    let monitors: Vec<Json> = results
        .iter()
        .map(|b| {
            let mut v = serde_json::to_value(b).unwrap_or(Json::Null);
            v["verdict"] = Json::String(b.verdict());
            v
        })
        .collect();
    Ok(json!({
        "from": monitor::rfc3339(from),
        "to": monitor::rfc3339(to),
        "monitors": monitors,
    }))
}

/// Cut every string longer than [`MAX_STRING`] characters, saying how much was cut.
fn trim(v: Json) -> Json {
    match v {
        Json::String(s) if s.chars().count() > MAX_STRING => {
            let total = s.chars().count();
            let kept: String = s.chars().take(MAX_STRING).collect();
            Json::String(format!(
                "{kept}… [{} more characters; SQL returns the whole value]",
                total - MAX_STRING
            ))
        }
        Json::Array(a) => Json::Array(a.into_iter().map(trim).collect()),
        Json::Object(o) => Json::Object(
            o.into_iter()
                .map(|(k, v)| (k, trim(v)))
                .collect::<Map<_, _>>(),
        ),
        other => other,
    }
}

/// `evald mcp`: the server on stdio, over the store at `data_dir`. One JSON-RPC message per
/// line in, one per line out; logs go to stderr, so stdout carries nothing but the protocol.
pub async fn stdio_command(data_dir: &Path, grant: Grant) -> anyhow::Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let store = Store::open(
        data_dir,
        StoreConfig {
            compact_interval: None,
            ..StoreConfig::default()
        },
    )
    .map_err(|e| {
        anyhow::anyhow!(
            "opening store at {}: {e} (a running `evald serve` holds its store: point the agent at \
             its POST /mcp instead)",
            data_dir.display()
        )
    })?;
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Json>(&line) {
            Ok(msg) => handle(&store, &grant, msg).await,
            Err(e) => Some(parse_error(&e.to_string())),
        };
        if let Some(reply) = reply {
            let mut out = reply.to_string();
            out.push('\n');
            stdout.write_all(out.as_bytes()).await?;
            stdout.flush().await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn demo_store() -> (Store, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            dir.path(),
            StoreConfig {
                compact_interval: None,
                ..StoreConfig::default()
            },
        )
        .unwrap();
        let (spans, scores) = crate::demo::build(1_900_000_000_000_000_000).unwrap();
        store.ingest_batch(spans, &scores).await.unwrap();
        (store, dir)
    }

    async fn rpc(store: &Store, access: Access, method: &str, params: Json) -> Json {
        handle(
            store,
            &Grant::from(access),
            json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }),
        )
        .await
        .expect("a request gets a reply")
    }

    async fn tool_call(store: &Store, access: Access, name: &str, arguments: Json) -> Json {
        rpc(
            store,
            access,
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
        .await["result"]
            .clone()
    }

    #[tokio::test]
    async fn initialize_lists_read_only_tools_and_negotiates_the_revision() {
        let (store, _d) = demo_store().await;
        let r = rpc(
            &store,
            Access::default(),
            "initialize",
            json!({ "protocolVersion": "2025-03-26" }),
        )
        .await;
        assert_eq!(r["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(r["result"]["serverInfo"]["name"], "evald");
        let r = rpc(
            &store,
            Access::default(),
            "initialize",
            json!({ "protocolVersion": "1999-01-01" }),
        )
        .await;
        assert_eq!(r["result"]["protocolVersion"], PROTOCOL_VERSIONS[0]);

        let tools = rpc(&store, Access::default(), "tools/list", json!({})).await["result"]
            ["tools"]
            .clone();
        let names: Vec<&str> = tools
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "sql",
                "get_trace",
                "list_sessions",
                "get_session",
                "cost_report",
                "latency_report",
                "compare_runs",
                "failing_items"
            ]
        );
        assert!(tools
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["annotations"]["readOnlyHint"] == true));
        let scores = Access::READ_ONLY.grant(Scope::Scores);
        let with_writes = rpc(&store, scores, "tools/list", json!({})).await;
        assert!(with_writes["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "add_score"));
    }

    #[tokio::test]
    async fn notifications_get_no_reply_and_unknown_methods_an_error() {
        let (store, _d) = demo_store().await;
        let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        assert_eq!(handle(&store, &Grant::default(), note).await, None);
        let r = rpc(&store, Access::default(), "no/such", json!({})).await;
        assert_eq!(r["error"]["code"], METHOD_NOT_FOUND);
        assert_eq!(r["id"], 1);
        // A batch answers each request in it, and nothing for its notifications.
        let batch = json!([
            { "jsonrpc": "2.0", "id": 7, "method": "ping" },
            { "jsonrpc": "2.0", "method": "notifications/initialized" },
        ]);
        let r = handle(&store, &Grant::default(), batch).await.unwrap();
        assert_eq!(r.as_array().unwrap().len(), 1);
        assert_eq!(r[0]["id"], 7);
    }

    #[tokio::test]
    async fn the_read_tools_answer_from_the_store() {
        let (store, _d) = demo_store().await;
        let a = Access::default();
        let sessions = tool_call(&store, a, "list_sessions", json!({})).await;
        assert_eq!(sessions["isError"], false);
        let list = sessions["structuredContent"]["sessions"]
            .as_array()
            .unwrap();
        assert_eq!(
            list.len(),
            3,
            "the demo's Claude Code session and two app sessions"
        );
        let id = list
            .iter()
            .find(|s| s["tool_calls"].as_u64() > Some(0))
            .unwrap()["session_id"]
            .clone();
        let one = tool_call(&store, a, "get_session", json!({ "session_id": id })).await;
        assert!(one["structuredContent"]["tools"]
            .as_object()
            .unwrap()
            .contains_key("Bash"));

        let cost = tool_call(&store, a, "cost_report", json!({ "by": "model" })).await;
        let rows = cost["structuredContent"]["rows"].as_array().unwrap();
        assert!(rows.iter().any(|r| r["attribution"] == "claude-sonnet-5"));
        let lat = tool_call(&store, a, "latency_report", json!({})).await;
        assert!(!lat["structuredContent"]["rows"]
            .as_array()
            .unwrap()
            .is_empty());

        let sql = tool_call(&store, a, "sql", json!({ "sql": "SELECT trace_id FROM spans WHERE service_name = 'support-bot' LIMIT 1" })).await;
        let trace = sql["structuredContent"]["rows"][0]["trace_id"]
            .as_str()
            .unwrap()
            .to_string();
        let t = tool_call(&store, a, "get_trace", json!({ "trace_id": trace })).await;
        assert_eq!(t["structuredContent"]["spans"].as_array().unwrap().len(), 3);
        assert!(
            !t["structuredContent"]["scores"]
                .as_array()
                .unwrap()
                .is_empty(),
            "the faithfulness score"
        );
        // The text content is the same answer, for clients that read only text.
        let text: Json = serde_json::from_str(t["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text, t["structuredContent"]);
    }

    #[tokio::test]
    async fn a_tool_that_fails_says_why_and_writes_are_refused_unless_allowed() {
        let (store, _d) = demo_store().await;
        let a = Access::default();
        let bad = tool_call(&store, a, "sql", json!({ "sql": "DELETE FROM spans" })).await;
        assert_eq!(bad["isError"], true);
        assert!(
            bad["content"][0]["text"].as_str().unwrap().contains("read"),
            "{bad}"
        );
        let missing = tool_call(
            &store,
            a,
            "get_trace",
            json!({ "trace_id": "00".repeat(16) }),
        )
        .await;
        assert_eq!(missing["isError"], true);

        let score =
            json!({ "target_type": "session", "target_id": "s1", "name": "helpful", "value": 1.0 });
        let refused = rpc(
            &store,
            a,
            "tools/call",
            json!({ "name": "add_score", "arguments": score }),
        )
        .await;
        assert_eq!(
            refused["error"]["code"], INVALID_PARAMS,
            "not listed, not callable"
        );
        assert!(store
            .scores_for_target(&ScoreTarget::Session("s1".into()))
            .unwrap()
            .is_empty());

        let w = Access::READ_ONLY.grant(Scope::Scores);
        let stored = tool_call(&store, w, "add_score", score).await;
        assert_eq!(stored["isError"], false, "{stored}");
        assert_eq!(
            store
                .scores_for_target(&ScoreTarget::Session("s1".into()))
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn compare_runs_by_a_facet_compares_each_version_s_traffic() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), StoreConfig::default()).unwrap();
        let mut spans = Vec::new();
        let mut scores = Vec::new();
        for (i, (version, v)) in [
            ("1.4.0", 0.9),
            ("1.4.0", 0.7),
            ("1.5.0", 0.4),
            ("1.5.0", 0.2),
        ]
        .into_iter()
        .enumerate()
        {
            let mut span =
                crate::store::test_span("t", &format!("s{i}"), 1_700_000_000_000_000_000);
            span.raw_attributes
                .insert("service.version".into(), json!(version));
            spans.push(span);
            scores.push(Score {
                reviewer: None,
                id: format!("q{i}"),
                target: ScoreTarget::Span(format!("s{i}")),
                name: "quality".into(),
                num_value: Some(v),
                str_value: None,
                data_type: DataType::Numeric,
                source: ScoreSource::Eval,
                comment: None,
                config_id: Some(crate::online::ONLINE_CONFIG_ID.into()),
                agg_stats: None,
                ts_unix_nano: 1,
            });
        }
        store.ingest_batch(spans, &scores).await.unwrap();
        let args = json!({ "run_a": "1.4.0", "run_b": "1.5.0", "by": "version" });
        let cmp = tool_call(&store, Access::default(), "compare_runs", args).await;
        let out = &cmp["structuredContent"];
        assert_eq!(out["by"], "version", "{cmp}");
        let row = &out["rows"][0];
        assert_eq!(row["evaluator"], "quality");
        assert!((row["delta"].as_f64().unwrap() + 0.5).abs() < 1e-9, "{row}");
        assert_eq!(
            (row["n_a"].as_u64(), row["n_b"].as_u64()),
            (Some(2), Some(2))
        );
        assert_eq!(row["test"], "welch");

        // A margin needs two runs of the same items.
        let args = json!({ "run_a": "1.4.0", "run_b": "1.5.0", "by": "version", "margin": 0.1 });
        let refused = tool_call(&store, Access::default(), "compare_runs", args).await;
        assert_eq!(refused["isError"], true, "{refused}");
    }

    #[tokio::test]
    async fn compare_runs_and_failing_items_read_eval_runs() {
        let (store, _d) = demo_store().await;
        let item = |run: &str, name: &str, idx: usize, v: f64| Score {
            reviewer: None,
            id: format!("{run}:{name}:{idx}"),
            target: ScoreTarget::Span(format!("{idx:016x}")),
            name: name.into(),
            num_value: Some(v),
            str_value: None,
            data_type: DataType::Numeric,
            source: ScoreSource::Eval,
            comment: None,
            config_id: Some(run.into()),
            agg_stats: None,
            ts_unix_nano: 1,
        };
        let agg = |run: &str, mean: f64| Score {
            id: format!("{run}:agg:exact_match"),
            target: ScoreTarget::Run(run.into()),
            ..item(run, "exact_match", 0, mean)
        };
        store
            .put_scores(&[
                item("run_a", "exact_match", 0, 1.0),
                item("run_a", "exact_match", 1, 1.0),
                item("run_b", "exact_match", 0, 1.0),
                item("run_b", "exact_match", 1, 0.0),
                agg("run_a", 1.0),
                agg("run_b", 0.5),
            ])
            .unwrap();
        let a = Access::default();
        let cmp = tool_call(
            &store,
            a,
            "compare_runs",
            json!({ "run_a": "run_a", "run_b": "run_b" }),
        )
        .await;
        assert_eq!(cmp["structuredContent"]["rows"][0]["delta"], -0.5);
        assert!(
            cmp["structuredContent"]["non_inferiority"].is_null(),
            "no margin, no test"
        );

        // With a margin: a non-inferiority verdict on the runs' per-item values.
        let values = |run: &str, v: [f64; 2]| {
            Score {
            id: format!("{run}:items:exact_match"),
            target: ScoreTarget::Run(run.into()),
            name: crate::eval::ITEMS_NAME.into(),
            num_value: None,
            str_value: Some(
                json!({"evaluator": "exact_match", "items": [["q0", v[0]], ["q1", v[1]]], "unkeyed": 0})
                    .to_string(),
            ),
            data_type: DataType::Text,
            ..item(run, "exact_match", 0, 0.0)
        }
        };
        store
            .put_scores(&[values("run_a", [1.0, 1.0]), values("run_b", [1.0, 0.0])])
            .unwrap();
        let ni = tool_call(
            &store,
            a,
            "compare_runs",
            json!({ "run_a": "run_a", "run_b": "run_b", "margin": 0.1 }),
        )
        .await;
        let rows = &ni["structuredContent"]["non_inferiority"];
        assert_eq!(rows[0]["verdict"], "inconclusive", "{ni}");
        assert_eq!(rows[0]["pairs"], 2);
        assert_eq!(ni["structuredContent"]["margin"], 0.1);
        let failing = tool_call(&store, a, "failing_items", json!({ "run_id": "run_b" })).await;
        let items = failing["structuredContent"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "{failing}");
        assert_eq!(items[0]["target_id"], format!("{:016x}", 1));
        let none = tool_call(&store, a, "failing_items", json!({ "run_id": "run_a" })).await;
        assert!(none["structuredContent"]["items"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn long_strings_are_cut_and_say_so() {
        let v = trim(json!({ "input_value": "x".repeat(MAX_STRING + 10), "n": 1 }));
        let s = v["input_value"].as_str().unwrap();
        assert!(s.starts_with(&"x".repeat(MAX_STRING)));
        assert!(s.contains("10 more characters"));
        assert_eq!(v["n"], 1);
    }

    fn every_scope_but(scope: Scope) -> Access {
        Scope::ALL
            .into_iter()
            .filter(|s| *s != scope && *s != Scope::JudgeCalls)
            .fold(Access::READ_ONLY, Access::grant)
    }

    /// The `evald.mcp` audit spans in the store: (tool, scope, outcome, error).
    async fn audits(store: &Store) -> Vec<(String, String, String, Option<String>)> {
        let r = crate::sql::query(
            store,
            "SELECT attr(raw_attributes_json, 'evald.mcp.tool') AS tool, \
             attr(raw_attributes_json, 'evald.mcp.scope') AS scope, \
             attr(raw_attributes_json, 'evald.mcp.outcome') AS outcome, \
             attr(raw_attributes_json, 'evald.mcp.error') AS error \
             FROM spans WHERE service_name = 'evald.mcp' ORDER BY start_unix_nano",
            1_000,
        )
        .await
        .unwrap();
        r.rows
            .iter()
            .map(|row| {
                let s = |k: &str| row[k].as_str().map(str::to_string);
                (
                    s("tool").unwrap(),
                    s("scope").unwrap(),
                    s("outcome").unwrap(),
                    s("error"),
                )
            })
            .collect()
    }

    fn listed(tools: &Json) -> Vec<String> {
        tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn write_scopes_parse_and_the_bare_flag_means_scores() {
        let scores = Access::READ_ONLY.grant(Scope::Scores);
        for bare in ["true", "1", "yes", "on", " True "] {
            assert_eq!(Access::parse(bare).unwrap(), scores, "{bare}");
        }
        for off in ["", "false", "0", "no", "off", "none"] {
            assert_eq!(Access::parse(off).unwrap(), Access::READ_ONLY, "{off}");
        }
        let a = Access::parse("datasets, monitors").unwrap();
        assert!(a.allows(Scope::Datasets) && a.allows(Scope::Monitors));
        assert!(!a.allows(Scope::Scores) && !a.allows(Scope::Evals));
        assert_eq!(a.describe(), "datasets,monitors");
        let e = Access::parse("evals,judge_calls").unwrap();
        assert!(e.allows(Scope::JudgeCalls));
        assert_eq!(e.describe(), "evals,judge-calls");
        assert_eq!(Access::READ_ONLY.describe(), "read-only");

        let err = Access::parse("scores,everything").unwrap_err().to_string();
        assert!(
            err.contains("\"everything\"") && err.contains("judge-calls"),
            "{err}"
        );
        let err = Access::parse("judge-calls").unwrap_err().to_string();
        assert!(err.contains("needs evals"), "{err}");
    }

    /// S6.6, the scope test: every write tool is listed and runs only with its own scope. With
    /// every other scope granted it is not listed, a call to it is refused and changes nothing,
    /// and the refusal is audited; with its scope the call runs and is audited too.
    #[tokio::test]
    async fn a_write_without_its_scope_is_refused_and_audited() {
        let (store, dir) = demo_store().await;
        std::fs::write(
            dir.path().join("cases.jsonl"),
            "{\"input\":\"2+2?\",\"output\":\"4\",\"expected_output\":\"4\"}\n",
        )
        .unwrap();
        let config = dir.path().join("eval.yaml");
        std::fs::write(
            &config,
            "name: scope\ndataset: ./cases.jsonl\nevaluators:\n  - type: exact_match\n",
        )
        .unwrap();
        let calls = [
            (
                "add_score",
                Scope::Scores,
                json!({ "target_type": "session", "target_id": "s1", "name": "ok", "value": 1.0 }),
            ),
            (
                "add_to_dataset",
                Scope::Datasets,
                json!({ "dataset": "picked", "items": [{ "input": "q", "output": "a", "trace_id": "t1" }] }),
            ),
            (
                "monitor_test",
                Scope::Monitors,
                json!({ "rules": "monitors:\n  - name: any\n    sql: SELECT COUNT(*) AS value FROM spans WHERE start_unix_nano >= {start} AND start_unix_nano < {end}\n    above: 0\n    window: 1h\n    every: 1h\n", "since": "1d" }),
            ),
            ("run_eval", Scope::Evals, json!({ "config": config })),
        ];
        let runs = || async {
            crate::sql::query(
                &store,
                "SELECT COUNT(*) AS n FROM scores WHERE name = 'evald.run.manifest'",
                1,
            )
            .await
            .unwrap()
            .rows[0]["n"]
                .as_i64()
                .unwrap()
        };
        let runs_before = runs().await;
        for (tool, scope, args) in &calls {
            let without = every_scope_but(*scope);
            let tools = rpc(&store, without, "tools/list", json!({})).await;
            assert!(
                !listed(&tools).contains(&tool.to_string()),
                "{tool} listed without {scope:?}"
            );
            let refused = rpc(
                &store,
                without,
                "tools/call",
                json!({ "name": tool, "arguments": args }),
            )
            .await;
            assert_eq!(
                refused["error"]["code"], INVALID_PARAMS,
                "{tool}: {refused}"
            );
            let msg = refused["error"]["message"].as_str().unwrap();
            assert!(
                msg.contains(&format!("`{}` write scope", scope.name()))
                    && msg.contains(&format!("add `{}` to the scopes of", scope.name())),
                "{msg}"
            );
            let last = audits(&store).await.pop().expect("the refusal is audited");
            assert_eq!(
                (last.0.as_str(), last.1.as_str(), last.2.as_str()),
                (*tool, scope.name(), "refused")
            );
            assert_eq!(last.3.as_deref(), Some(msg));
        }
        // Nothing was written by the refused calls.
        assert!(store
            .scores_for_target(&ScoreTarget::Session("s1".into()))
            .unwrap()
            .is_empty());
        assert!(!dir.path().join("datasets/picked.jsonl").exists());
        assert_eq!(runs().await, runs_before);

        for (tool, scope, args) in &calls {
            let only = Access::READ_ONLY.grant(*scope);
            let tools = rpc(&store, only, "tools/list", json!({})).await;
            assert!(listed(&tools).contains(&tool.to_string()), "{tool}");
            let r = tool_call(&store, only, tool, args.clone()).await;
            assert_eq!(r["isError"], false, "{tool}: {r}");
            let last = audits(&store).await.pop().unwrap();
            assert_eq!(
                (last.0.as_str(), last.2.as_str(), last.3),
                (*tool, "ok", None)
            );
        }
        assert_eq!(
            store
                .scores_for_target(&ScoreTarget::Session("s1".into()))
                .unwrap()
                .len(),
            1
        );
        assert!(dir.path().join("datasets/picked.jsonl").exists());
        assert_eq!(runs().await, runs_before + 1);
        // Read tools are not audited: four refusals and four calls.
        assert_eq!(audits(&store).await.len(), 8);
    }

    #[tokio::test]
    async fn add_to_dataset_writes_items_from_sql_or_given_with_a_manifest() {
        let (store, dir) = demo_store().await;
        let a = Access::READ_ONLY.grant(Scope::Datasets);
        // The demo's spans carry no output: each row's name stands in for one. evald's own spans
        // (this tool's audit spans among them) are left out, as a curating query should.
        let sql = "SELECT span_id, trace_id, span_id AS input, name AS output FROM spans \
                   WHERE COALESCE(service_name, '') NOT LIKE 'evald.%' \
                   ORDER BY start_unix_nano, span_id LIMIT 3";
        let r = tool_call(
            &store,
            a,
            "add_to_dataset",
            json!({ "dataset": "picked", "sql": sql }),
        )
        .await;
        assert_eq!(r["isError"], false, "{r}");
        let out = &r["structuredContent"];
        assert_eq!(out["added"], 3, "{out}");
        assert_eq!(out["total"], 3);
        let path = dir.path().join("datasets/picked.jsonl");
        assert_eq!(out["path"], json!(path));
        let items = crate::eval::load_dataset(&path).unwrap();
        assert_eq!(items.len(), 3);
        assert!(items
            .iter()
            .all(|i| i.span_id.is_some() && !i.output.is_empty()));
        let manifest = crate::dataset::version::Manifest::read(&path)
            .unwrap()
            .unwrap();
        assert_eq!(manifest.sources.len(), 1);
        assert_eq!(manifest.sources[0].kind, "mcp");
        assert_eq!(manifest.sources[0].detail, sql);
        assert_eq!(out["hash"], json!(manifest.hash));

        // The same rows again are duplicates; given items are added after them.
        let again = tool_call(
            &store,
            a,
            "add_to_dataset",
            json!({ "dataset": "picked.jsonl", "sql": sql }),
        )
        .await;
        assert_eq!(again["structuredContent"]["added"], 0, "{again}");
        assert_eq!(again["structuredContent"]["duplicates"], 3);
        let given =
            json!([{ "input": "q", "output": "a", "expected_output": "a", "session_id": "s9" }]);
        let more = tool_call(
            &store,
            a,
            "add_to_dataset",
            json!({ "dataset": "picked", "items": given }),
        )
        .await;
        assert_eq!(more["structuredContent"]["added"], 1, "{more}");
        assert_eq!(more["structuredContent"]["total"], 4);
        let manifest = crate::dataset::version::Manifest::read(&path)
            .unwrap()
            .unwrap();
        assert_eq!(manifest.sources.len(), 3);
        assert_eq!(manifest.sources[2].detail, "1 item(s) given");

        // Refusals: an existing dataset with `create`, both or neither source, a name that
        // leaves the datasets directory, a query that writes.
        for (args, says) in [
            (
                json!({ "dataset": "picked", "items": given, "create": true }),
                "already exists",
            ),
            (
                json!({ "dataset": "x", "items": given, "sql": sql }),
                "one of them",
            ),
            (json!({ "dataset": "x" }), "one of them"),
            (
                json!({ "dataset": "../escape", "items": given }),
                "letters, digits",
            ),
            (
                json!({ "dataset": ".hidden", "items": given }),
                "letters, digits",
            ),
            (
                json!({ "dataset": "x", "sql": "DELETE FROM spans" }),
                "read",
            ),
            (
                json!({ "dataset": "x", "items": [{ "input": 3 }] }),
                "dataset items",
            ),
        ] {
            let r = tool_call(&store, a, "add_to_dataset", args.clone()).await;
            assert_eq!(r["isError"], true, "{args}");
            let text = r["content"][0]["text"].as_str().unwrap();
            assert!(text.contains(says), "{args}: {text}");
        }
        assert!(!dir.path().join("escape.jsonl").exists());
        assert_eq!(crate::eval::load_dataset(&path).unwrap().len(), 4);
    }

    #[tokio::test]
    async fn monitor_test_replays_rules_over_recent_history() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), StoreConfig::default()).unwrap();
        // The demo's spans, two hours ago.
        let at = unix_nanos() - 2 * 3_600 * 1_000_000_000;
        let (spans, scores) = crate::demo::build(at).unwrap();
        store.ingest_batch(spans, &scores).await.unwrap();
        let a = Access::READ_ONLY.grant(Scope::Monitors);
        let rules = "monitors:\n  - name: busy\n    sql: SELECT COUNT(*) AS value FROM spans WHERE start_unix_nano >= {start} AND start_unix_nano < {end}\n    above: 0\n    window: 1h\n    every: 1h\n";
        let r = tool_call(
            &store,
            a,
            "monitor_test",
            json!({ "rules": rules, "since": "1d" }),
        )
        .await;
        assert_eq!(r["isError"], false, "{r}");
        let m = &r["structuredContent"]["monitors"][0];
        assert_eq!(m["monitor"], "busy");
        assert_eq!(m["windows"], 24, "{m}");
        assert_eq!(m["episodes"].as_array().unwrap().len(), 1, "{m}");
        assert!(
            m["verdict"].as_str().unwrap().starts_with("fired 1 time"),
            "{m}"
        );

        // An agent's backtest is held to MCP_BACKTEST_WINDOWS windows, for one rule ...
        let fine = rules.replace("every: 1h", "every: 1m");
        let r = tool_call(
            &store,
            a,
            "monitor_test",
            json!({ "rules": fine, "since": "30d" }),
        )
        .await;
        assert_eq!(r["isError"], true);
        let text = r["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains(&format!("at most {MCP_BACKTEST_WINDOWS}")),
            "{text}"
        );
        let r = tool_call(
            &store,
            a,
            "monitor_test",
            json!({ "rules": fine, "since": "30d", "step": "1d" }),
        )
        .await;
        assert_eq!(r["isError"], false, "{r}");
        // ... and across all its rules: two of 3,000 windows each are 6,000 in all.
        let second = rules.replace("name: busy", "name: busy-again");
        let two = format!("{rules}{}", second.trim_start_matches("monitors:\n"));
        let two = two.replace("every: 1h", "every: 1m");
        let r = tool_call(
            &store,
            a,
            "monitor_test",
            json!({ "rules": two, "since": "50h" }),
        )
        .await;
        assert_eq!(r["isError"], true, "{r}");
        let text = r["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("6000 windows across 2 rules") && text.contains("in all"),
            "{text}"
        );
        let r = tool_call(
            &store,
            a,
            "monitor_test",
            json!({ "rules": "monitors: []" }),
        )
        .await;
        assert!(
            r["content"][0]["text"].as_str().unwrap().contains("rules:"),
            "{r}"
        );
    }

    /// `run_eval` makes no judge call without `judge-calls`: a judged item the cache holds is
    /// scored from it (the cache stays open elsewhere in the process, as online eval holds it on
    /// `serve`), and one it does not hold fails the run with nothing stored.
    #[tokio::test]
    async fn run_eval_answers_judges_from_the_cache_unless_judge_calls_is_granted() {
        let (store, dir) = demo_store().await;
        let d = dir.path();
        std::fs::write(
            d.join("cases.jsonl"),
            "{\"id\":\"a\",\"input\":\"2+2?\",\"output\":\"4\",\"expected_output\":\"4\"}\n\
             {\"id\":\"b\",\"input\":\"3+3?\",\"output\":\"7\",\"expected_output\":\"6\"}\n",
        )
        .unwrap();
        let yaml = "name: judged\ndataset: ./cases.jsonl\n\
                    endpoints:\n  - name: local\n    api: openai-chat\n    base_url: http://127.0.0.1:9/v1\n\
                    evaluators:\n  - type: exact_match\n\
                    judges:\n  - rail: qa_correctness\n    endpoint: local\n    model: m\n";
        let config = d.join("eval.yaml");
        std::fs::write(&config, yaml).unwrap();

        // Fill the cache for both items with a mock judge, and keep it open.
        let cfg = crate::eval::load_config(&config).unwrap();
        let endpoints = crate::endpoint::resolve_all(&cfg.endpoints, d).unwrap();
        let spec = &cfg.judges[0];
        let ep = spec.resolve_endpoint(&endpoints).unwrap();
        let items = crate::eval::load_dataset(&d.join("cases.jsonl")).unwrap();
        let cache = crate::judge::JudgeCache::open(d).unwrap();
        // As a live `eval run` leaves it: the endpoint named its model, and the entries say so.
        let mock = crate::judge::MockBackend::new(r#"{"score":0.8,"reasoning":"fine"}"#)
            .with_identity("/models/judge-v1");
        crate::judge::judge_items(spec, &ep, &items, &mock, &cache)
            .await
            .unwrap();

        let evals = Access::READ_ONLY.grant(Scope::Evals);
        let r = tool_call(&store, evals, "run_eval", json!({ "config": config })).await;
        assert_eq!(r["isError"], false, "{r}");
        let out = &r["structuredContent"];
        assert_eq!(out["items"], 2);
        assert_eq!(out["judge_calls"], false);
        let judge = out["aggregates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["evaluator"] == "judge_qa_correctness")
            .unwrap_or_else(|| panic!("{out}"));
        assert_eq!(judge["scored"], 2);
        assert!(
            (judge["mean"].as_f64().unwrap() - 0.8).abs() < 1e-9,
            "{judge}"
        );
        let run_id = out["run_id"].as_str().unwrap();
        let stored = crate::sql::query(
            &store,
            &format!("SELECT COUNT(*) AS n FROM scores WHERE config_id = '{run_id}'"),
            1,
        )
        .await
        .unwrap();
        assert!(stored.rows[0]["n"].as_i64().unwrap() > 0);
        drop(cache);

        // An item the cache does not hold: no call, the run fails, nothing is stored.
        std::fs::write(
            d.join("cases.jsonl"),
            "{\"id\":\"c\",\"input\":\"4+4?\",\"output\":\"8\",\"expected_output\":\"8\"}\n",
        )
        .unwrap();
        let before = audits(&store).await.len();
        let r = tool_call(&store, evals, "run_eval", json!({ "config": config })).await;
        assert_eq!(r["isError"], true);
        let text = r["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("not in the judge cache"), "{text}");
        let audit = audits(&store).await;
        assert_eq!(audit.len(), before + 1);
        assert_eq!(audit[before].2, "failed");
        let egress = crate::sql::query(
            &store,
            "SELECT COUNT(*) AS n FROM spans WHERE service_name = 'evald.egress'",
            1,
        )
        .await
        .unwrap();
        assert_eq!(egress.rows[0]["n"], 0, "no call went out");

        // With judge-calls the run calls the endpoint (or, without the judge feature, says it
        // has no backend to): it is not answered from the cache.
        let live = evals.grant(Scope::JudgeCalls);
        let r = tool_call(&store, live, "run_eval", json!({ "config": config })).await;
        assert_eq!(r["isError"], true, "nothing listens on port 9");
        let text = r["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains("not in the judge cache"), "{text}");
        if cfg!(not(feature = "judge")) {
            assert!(text.contains("--features judge"), "{text}");
        }
    }

    #[tokio::test]
    async fn an_audit_span_keeps_a_cut_copy_of_the_arguments() {
        let (store, _d) = demo_store().await;
        let items: Vec<Json> = (0..100)
            .map(|i| json!({ "input": format!("{i:0>40}"), "output": "a", "trace_id": "t" }))
            .collect();
        let args = json!({ "dataset": "big", "items": items });
        let whole = args.to_string().chars().count();
        assert!(whole > MAX_STRING);
        let refused = rpc(
            &store,
            Access::READ_ONLY,
            "tools/call",
            json!({ "name": "add_to_dataset", "arguments": args }),
        )
        .await;
        assert_eq!(refused["error"]["code"], INVALID_PARAMS);
        let r = crate::sql::query(
            &store,
            "SELECT attr(raw_attributes_json, 'evald.mcp.arguments') AS a FROM spans \
             WHERE service_name = 'evald.mcp'",
            1,
        )
        .await
        .unwrap();
        let kept = r.rows[0]["a"].as_str().unwrap();
        assert!(kept.starts_with("{\"dataset\":\"big\""), "{kept}");
        assert!(
            kept.ends_with(&format!("… [{} more characters]", whole - MAX_STRING)),
            "{kept}"
        );
    }

    /// Every tool that is not read-only sits behind a scope: a write tool listed without one
    /// would be callable by every client.
    #[tokio::test]
    async fn every_tool_that_writes_has_a_scope() {
        let (store, _d) = demo_store().await;
        let all = Scope::ALL
            .into_iter()
            .fold(Access::READ_ONLY, Access::grant);
        let tools = rpc(&store, all, "tools/list", json!({})).await;
        let tools = tools["result"]["tools"].as_array().unwrap();
        for t in tools {
            let name = t["name"].as_str().unwrap();
            if t["annotations"]["readOnlyHint"] != true {
                assert!(scope_of(name).is_some(), "{name} writes with no scope");
            }
        }
        for (name, _) in WRITE_TOOLS {
            assert!(
                tools.iter().any(|t| t["name"] == name),
                "{name} is never listed"
            );
        }
    }

    /// The audit span goes through the store's redaction like any span: a value the policy
    /// detects reaches neither its arguments, nor its error, nor its status.
    #[tokio::test]
    async fn an_audit_span_is_redacted_like_any_span() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            dir.path(),
            StoreConfig {
                compact_interval: None,
                redactor: crate::redact::Redactor::build(&["all".into()], &[], "redact").unwrap(),
                ..StoreConfig::default()
            },
        )
        .unwrap();
        let secret = "alice@example.com";
        let items = json!([{ "input": format!("mail {secret}"), "output": "ok", "trace_id": "t" }]);
        // Refused: the address is in the arguments.
        let refused = rpc(
            &store,
            Access::READ_ONLY,
            "tools/call",
            json!({ "name": "add_to_dataset", "arguments": { "dataset": "d", "items": items } }),
        )
        .await;
        assert_eq!(refused["error"]["code"], INVALID_PARAMS);
        // Failed: the error quotes the dataset name the caller sent, which the caller is told.
        let a = Access::READ_ONLY.grant(Scope::Datasets);
        let failed = tool_call(
            &store,
            a,
            "add_to_dataset",
            json!({ "dataset": secret, "items": items }),
        )
        .await;
        assert_eq!(failed["isError"], true);
        assert!(failed["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(secret));

        let spans: Vec<_> = store
            .query(None, 100)
            .unwrap()
            .into_iter()
            .filter(|s| s.service_name.as_deref() == Some(MCP_SERVICE))
            .collect();
        assert_eq!(spans.len(), 2);
        for span in &spans {
            let stored = serde_json::to_string(span).unwrap();
            assert!(!stored.contains(secret), "{stored}");
            assert!(stored.contains("[REDACTED:email]"), "{stored}");
        }
        let mut statuses: Vec<_> = spans.iter().map(|s| s.status_message.clone()).collect();
        statuses.sort();
        assert_eq!(
            statuses,
            [Some("failed".to_string()), Some("refused".to_string())]
        );
    }

    /// Parallel calls on one server (an agent's parallel tool calls) each read the dataset and
    /// write it whole; taken one at a time, none loses another's items.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parallel_writes_to_one_dataset_keep_every_item() {
        let (store, dir) = demo_store().await;
        let a = Access::READ_ONLY.grant(Scope::Datasets);
        let calls: Vec<_> = (0..16)
            .map(|i| {
                let store = store.clone();
                tokio::spawn(async move {
                    let item = json!({ "input": format!("q{i}"), "output": "a", "trace_id": "t" });
                    tool_call(
                        &store,
                        a,
                        "add_to_dataset",
                        json!({ "dataset": "many", "items": [item] }),
                    )
                    .await
                })
            })
            .collect();
        for call in calls {
            let r = call.await.unwrap();
            assert_eq!(r["isError"], false, "{r}");
        }
        let path = dir.path().join("datasets/many.jsonl");
        assert_eq!(crate::eval::load_dataset(&path).unwrap().len(), 16);
        let manifest = crate::dataset::version::Manifest::read(&path)
            .unwrap()
            .unwrap();
        assert_eq!(manifest.sources.len(), 16);
    }

    /// `run_eval` reads its config and its dataset only from under the eval root (the data
    /// directory unless the server names another): a path outside it, a `..` out of it, a
    /// symlink out of it or a dataset outside it is refused, in the same words whether or not
    /// the file exists.
    #[tokio::test]
    async fn run_eval_reads_only_under_its_root() {
        let (store, dir) = demo_store().await;
        let outside = tempfile::tempdir().unwrap();
        let config = |dataset: &str| {
            format!("name: r\ndataset: {dataset}\nevaluators:\n  - type: exact_match\n")
        };
        for d in [dir.path(), outside.path()] {
            std::fs::write(
                d.join("cases.jsonl"),
                "{\"id\":\"a\",\"input\":\"1+1?\",\"output\":\"2\",\"expected_output\":\"2\"}\n",
            )
            .unwrap();
            std::fs::write(d.join("eval.yaml"), config("./cases.jsonl")).unwrap();
        }
        let outside_cases = outside.path().join("cases.jsonl");
        std::fs::write(
            dir.path().join("reach.yaml"),
            config(&outside_cases.display().to_string()),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("eval.yaml"),
            dir.path().join("link.yaml"),
        )
        .unwrap();
        let evals = Access::READ_ONLY.grant(Scope::Evals);
        let run = |grant: Grant, config: std::path::PathBuf| {
            let store = store.clone();
            async move {
                handle(
                    &store,
                    &grant,
                    json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                            "params": { "name": "run_eval", "arguments": { "config": config } } }),
                )
                .await
                .unwrap()["result"]
                    .clone()
            }
        };

        let inside = run(evals.into(), dir.path().join("eval.yaml")).await;
        assert_eq!(inside["isError"], false, "{inside}");

        let up = dir
            .path()
            .join("..")
            .join(outside.path().file_name().unwrap())
            .join("eval.yaml");
        let mut words = Vec::new();
        for path in [
            outside.path().join("eval.yaml"),
            up,
            dir.path().join("link.yaml"),
            dir.path().join("reach.yaml"),
            outside.path().join("missing.yaml"),
        ] {
            let r = run(evals.into(), path.clone()).await;
            assert_eq!(r["isError"], true, "{path:?}: {r}");
            let text = r["content"][0]["text"].as_str().unwrap().to_string();
            assert!(
                text.contains("is not a file under the eval root"),
                "{path:?}: {text}"
            );
            words.push(text);
        }
        // The dataset a config names is checked too, and a missing file reads like one that
        // exists.
        assert!(
            words[3].contains(&outside_cases.display().to_string()),
            "{}",
            words[3]
        );
        let strip = |t: &str, p: &str| t.replace(p, "<path>");
        assert_eq!(
            strip(
                &words[0],
                &outside.path().join("eval.yaml").display().to_string()
            ),
            strip(
                &words[4],
                &outside.path().join("missing.yaml").display().to_string()
            )
        );

        // A server that names the other directory as its eval root runs from there.
        let elsewhere = Grant {
            access: evals,
            eval_root: Some(outside.path().to_path_buf()),
        };
        let r = run(elsewhere, outside.path().join("eval.yaml")).await;
        assert_eq!(r["isError"], false, "{r}");
    }
}
