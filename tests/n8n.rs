//! n8n's native OTLP, as evald reads it (ROADMAP-0.6-1.0 §5.9). The fixture is built from n8n's
//! own tracer source, not recorded from a running n8n: `tests/fixtures/n8n/2.47-source/README.md`
//! says what it follows and what a recording should replace.
//!
//! Two shapes: a workflow whose legacy AI Agent node calls a chat model twice and a tool, parks on
//! a Wait node and resumes; and an agent of n8n's Agents feature, with the Vercel AI SDK's legacy
//! spans under it. The checks are evald's reading: model calls typed LLM with their model, tokens
//! and a price, the agent spans' summed usage not counted twice, the tools under one key, the
//! resume's span link, and the agent's session.

use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use serde_json::{json, Value};

use evald::model::NormalizedSpan;
use evald::{Store, StoreConfig};

const FIXTURE: &str = include_str!("fixtures/n8n/2.47-source/workflow-and-agent.traces.json");
const WORKFLOW_TRACE: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90";
const AGENT_TRACE: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f0";

fn request() -> ExportTraceServiceRequest {
    evald::ingest::decode_otlp_json(FIXTURE.as_bytes()).expect("the fixture decodes")
}

fn spans() -> Vec<NormalizedSpan> {
    evald::normalize::normalize_request(&request())
}

fn span<'a>(spans: &'a [NormalizedSpan], id: &str) -> &'a NormalizedSpan {
    spans
        .iter()
        .find(|s| s.span_id == id)
        .unwrap_or_else(|| panic!("no span {id}"))
}

fn kind(s: &NormalizedSpan) -> Option<&str> {
    s.oi_kind.as_deref()
}

#[test]
fn a_workflow_s_model_calls_are_counted_once_and_its_agent_node_s_sum_is_not() {
    let spans = spans();
    let workflow: Vec<_> = spans
        .iter()
        .filter(|s| s.trace_id == WORKFLOW_TRACE)
        .collect();
    assert_eq!(workflow.len(), 9);
    for s in &workflow {
        assert_eq!(s.service_name.as_deref(), Some("n8n"));
        assert_eq!(s.scope_name.as_deref(), Some("n8n-workflow"));
        assert_eq!(s.raw_attributes["service.version"], json!("2.47.7"));
        assert_eq!(s.raw_attributes["n8n.execution.id"], json!("1042"));
    }

    // The two chat-model node runs: model calls, priced from their tokens.
    for (id, prompt, completion) in [
        ("2000000000000003", 1000, 200),
        ("2000000000000005", 500, 100),
    ] {
        let call = span(&spans, id);
        assert_eq!(kind(call), Some("LLM"), "{id}");
        assert_eq!(call.model.as_deref(), Some("gpt-4o-mini-2024-07-18"));
        assert_eq!(call.provider.as_deref(), Some("openai"));
        assert_eq!(
            (call.tokens.prompt, call.tokens.completion),
            (Some(prompt), Some(completion))
        );
        assert!(call.cost_usd.unwrap_or(0.0) > 0.0, "{id} is priced");
    }

    // The AI Agent node sums its chat calls onto its own span: kept, but not counted again.
    let agent = span(&spans, "2000000000000002");
    assert_eq!(kind(agent), Some("AGENT"));
    assert!(agent.tokens.is_empty(), "{:?}", agent.tokens);
    assert_eq!(agent.cost_usd, None);
    assert_eq!(agent.raw_attributes["evald.usage"], json!("aggregate"));
    assert_eq!(
        agent.raw_attributes["gen_ai.usage.input_tokens"],
        json!(1500)
    );

    // A node connected as a tool.
    let tool = span(&spans, "2000000000000004");
    assert_eq!(kind(tool), Some("TOOL"));
    assert_eq!(
        tool.raw_attributes["gen_ai.tool.name"],
        json!("Lookup order")
    );

    // The workflow and plain nodes are not model calls.
    for id in ["1000000000000001", "1000000000000002", "2000000000000001"] {
        let s = span(&spans, id);
        assert_eq!(kind(s), None, "{}", s.name);
        assert!(s.tokens.is_empty() && s.cost_usd.is_none(), "{}", s.name);
    }
}

#[test]
fn an_agent_run_s_model_calls_tools_and_session() {
    let spans = spans();
    let agent: Vec<_> = spans.iter().filter(|s| s.trace_id == AGENT_TRACE).collect();
    assert_eq!(agent.len(), 7);

    // The root: an agent, in the conversation's session. Its `gen_ai.prompt` is n8n's catalog of
    // the agent's tools, not a prompt, so it is not the span's input.
    let root = span(&spans, "3000000000000001");
    assert_eq!(kind(root), Some("AGENT"));
    assert_eq!(root.session_id.as_deref(), Some("thread-77"));
    assert_eq!(root.input_value, None, "the tool catalog is not an input");
    assert!(root.raw_attributes["gen_ai.prompt"]
        .as_str()
        .unwrap()
        .contains("\"tool_count\":1"));

    // Each loop iteration's doGenerate step is the model call; the generateText span around it
    // reports the same usage under `ai.usage.*` only, which evald does not count.
    for (id, prompt, completion) in [("3000000000000004", 600, 60), ("3000000000000007", 700, 80)] {
        let call = span(&spans, id);
        assert_eq!(kind(call), Some("LLM"), "{id}");
        assert_eq!(call.model.as_deref(), Some("claude-haiku-4-5-20251001"));
        assert_eq!(
            (call.tokens.prompt, call.tokens.completion),
            (Some(prompt), Some(completion))
        );
        assert!(call.cost_usd.unwrap_or(0.0) > 0.0, "{id} is priced");
    }
    for id in ["3000000000000003", "3000000000000006"] {
        let wrapper = span(&spans, id);
        assert_eq!(wrapper.name, "ai.generateText");
        assert!(wrapper.tokens.is_empty() && wrapper.cost_usd.is_none());
    }

    let tool = span(&spans, "3000000000000005");
    assert_eq!(kind(tool), Some("TOOL"));
    assert_eq!(
        tool.raw_attributes["gen_ai.tool.call.id"],
        json!("toolu_01")
    );

    // n8n's memory search.
    assert_eq!(kind(span(&spans, "3000000000000002")), Some("RETRIEVER"));

    // The thread is the session of every model and tool call under the agent, not of the
    // agent span alone.
    let session = evald::sessions::rollup(&spans, "thread-77", false).expect("a session");
    assert_eq!(session.trace_count, 1);
    assert_eq!(
        (session.llm_calls, session.tool_calls),
        (2, 1),
        "{session:?}"
    );
    assert_eq!(session.agents, vec!["Support agent".to_string()]);
    assert_eq!(
        session.models,
        vec!["claude-haiku-4-5-20251001".to_string()]
    );
    let calls = span(&spans, "3000000000000004").cost_usd.unwrap()
        + span(&spans, "3000000000000007").cost_usd.unwrap();
    assert!(
        (session.cost_usd.unwrap() - calls).abs() < 1e-12,
        "{session:?}"
    );
}

async fn rows(store: &Store, sql: &str) -> Vec<Value> {
    evald::sql::query(store, sql, 100).await.unwrap().rows
}

#[tokio::test]
async fn stored_the_resume_is_a_span_link_and_spend_is_the_model_calls() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(
        dir.path(),
        StoreConfig {
            compact_interval: None,
            ..StoreConfig::default()
        },
    )
    .unwrap();
    let all = spans();
    let calls: f64 = [
        "2000000000000003",
        "2000000000000005",
        "3000000000000004",
        "3000000000000007",
    ]
    .iter()
    .map(|id| span(&all, id).cost_usd.unwrap())
    .sum();
    store.ingest_batch(all, &[]).await.unwrap();

    // The resumed segment links to the parked one, as well as being its child.
    let links = rows(
        &store,
        "SELECT span_id, linked_span_id, attr(link_attributes_json, 'n8n.continuation.reason') AS why \
         FROM span_links",
    )
    .await;
    assert_eq!(
        links,
        vec![
            json!({"span_id": "1000000000000002", "linked_span_id": "1000000000000001", "why": "resume"})
        ]
    );

    // Spend is the four model calls, by trace, with nothing counted twice.
    let by_trace = rows(
        &store,
        "SELECT trace_id, sum(cost_usd) AS usd, sum(total_tokens) AS tokens FROM spans \
         GROUP BY trace_id ORDER BY trace_id",
    )
    .await;
    let usd: f64 = by_trace.iter().map(|r| r["usd"].as_f64().unwrap()).sum();
    assert!((usd - calls).abs() < 1e-12, "{by_trace:?}");
    let tokens: Vec<u64> = by_trace
        .iter()
        .map(|r| r["tokens"].as_u64().unwrap())
        .collect();
    assert_eq!(
        tokens,
        vec![660 + 780, 1200 + 600],
        "agent trace, then workflow"
    );

    // The cost of each n8n release, from the resource's service.version.
    let by_version = evald::cost::cost_rows(
        &store,
        &evald::cost::Dimension::parse("version").unwrap(),
        10,
    )
    .await
    .unwrap();
    assert_eq!(by_version.len(), 1);
    assert_eq!(by_version[0]["attribution"], "2.47.7");
}
