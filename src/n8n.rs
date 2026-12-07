//! n8n's own OTLP traces (n8n 2.x, `ROADMAP-0.6-1.0.md` 5.9).
//!
//! n8n exports traces natively (`N8N_OTEL_ENABLED`, docs/INSTRUMENTATION.md § n8n), and evald
//! reads them as they are, which `tests/n8n.rs` checks against spans built from n8n's tracer
//! source (`tests/fixtures/n8n/2.47-source/`):
//!
//! - **`n8n-workflow`**: a `workflow.execute` span per run (per segment, when a Wait node parks
//!   it), and a `node.execute` span per node. A chat-model node's span carries the call's
//!   `gen_ai.*` model and usage, so it is a model call, priced. The legacy AI Agent node's span
//!   carries the **sum** of its chat calls' usage: an `INTERNAL` agent span, so
//!   [`crate::agent`] keeps that sum aside and the calls are counted once. A node connected as a
//!   tool is `execute_tool`. A resumed segment links to the parked one
//!   (`n8n.continuation.reason = resume`), a row of `span_links`.
//! - **`@n8n/agents`**: an agent of the Agents feature, a `<agent>.generate` / `.stream` root
//!   (`invoke_agent`, its thread as `gen_ai.conversation.id`), the Vercel AI SDK's legacy spans
//!   under it (the `doGenerate` / `doStream` step carries the call's `gen_ai.usage.*`; the
//!   `generateText` around it repeats it under `ai.usage.*` only, which evald does not count),
//!   and n8n's own `execute_tool <tool>` spans.
//!
//! What this module fixes, on those two scopes only:
//!
//! - The Agents root span puts a **catalog of the agent's tools** in `gen_ai.prompt`
//!   (`{"agent", "tool_count", "tools"}`), where evald reads a prompt. It is not one, so it is
//!   not the span's input. The attribute is kept.
//! - n8n names a memory search `query_memory` where the GenAI conventions say `search_memory`,
//!   so it is a RETRIEVER span, as `search_memory` is.
//! - Only the Agents root span names the conversation (`gen_ai.conversation.id`, the agent's
//!   thread). Every AI SDK span and tool span under it carries the same thread as
//!   `ai.telemetry.metadata.thread_id`, so it is their session too: the session view of a thread
//!   holds its model and tool calls, not only the agent span.

use crate::model::NormalizedSpan;

/// The tracer of n8n's workflow and node spans.
pub const WORKFLOW_SCOPE: &str = "n8n-workflow";
/// The tracer of n8n's Agents feature.
pub const AGENTS_SCOPE: &str = "@n8n/agents";

/// Whether spans of this instrumentation scope are n8n's.
pub(crate) fn is_trace_scope(scope_name: Option<&str>) -> bool {
    matches!(scope_name, Some(WORKFLOW_SCOPE | AGENTS_SCOPE))
}

/// The fix-ups above, on one of n8n's spans.
pub(crate) fn fix_trace_span(n: &mut NormalizedSpan) {
    let operation = n
        .raw_attributes
        .get("gen_ai.operation.name")
        .and_then(|v| v.as_str());
    if operation == Some("query_memory") {
        n.oi_kind = Some("RETRIEVER".to_string());
    }
    if operation == Some("invoke_agent") && is_tool_catalog(n) {
        n.input_value = None;
    }
    if n.session_id.is_none() {
        n.session_id = n
            .raw_attributes
            .get(THREAD_ATTRIBUTE)
            .and_then(|v| v.as_str())
            .filter(|t| !t.is_empty())
            .map(str::to_string);
    }
}

/// Where n8n's Agents feature puts the agent's thread on every AI SDK span.
const THREAD_ATTRIBUTE: &str = "ai.telemetry.metadata.thread_id";

/// Whether the span's input is n8n's tool catalog, read from `gen_ai.prompt`.
fn is_tool_catalog(n: &NormalizedSpan) -> bool {
    let Some(input) = n.input_value.as_deref() else {
        return false;
    };
    if n.raw_attributes
        .get("gen_ai.prompt")
        .and_then(|v| v.as_str())
        != Some(input)
    {
        return false;
    }
    serde_json::from_str::<serde_json::Value>(input).is_ok_and(|v| {
        v.get("tool_count").is_some_and(|c| c.is_u64())
            && v.get("tools").is_some_and(|t| t.is_array())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn agent_root(prompt: &str) -> NormalizedSpan {
        let mut n = crate::store::test_span("t", "s", 1);
        n.raw_attributes
            .insert("gen_ai.operation.name".into(), json!("invoke_agent"));
        n.raw_attributes
            .insert("gen_ai.prompt".into(), json!(prompt));
        n.input_value = Some(prompt.to_string());
        n
    }

    #[test]
    fn the_tool_catalog_is_not_an_input_but_a_prompt_is() {
        let mut n = agent_root(r#"{"agent":"a","tool_count":0,"tools":[]}"#);
        fix_trace_span(&mut n);
        assert_eq!(n.input_value, None);
        assert!(n.raw_attributes.contains_key("gen_ai.prompt"), "kept");

        // A real prompt in the same attribute stays the input.
        let mut n = agent_root("Where is order A-1001?");
        fix_trace_span(&mut n);
        assert_eq!(n.input_value.as_deref(), Some("Where is order A-1001?"));

        // So does an input read from another attribute.
        let mut n = agent_root(r#"{"agent":"a","tool_count":0,"tools":[]}"#);
        n.input_value = Some("from input.value".into());
        fix_trace_span(&mut n);
        assert_eq!(n.input_value.as_deref(), Some("from input.value"));
    }

    #[test]
    fn a_span_under_an_agent_is_in_the_agent_s_thread_unless_it_names_one() {
        let mut n = crate::store::test_span("t", "s", 1);
        n.raw_attributes
            .insert(THREAD_ATTRIBUTE.into(), json!("thread-77"));
        fix_trace_span(&mut n);
        assert_eq!(n.session_id.as_deref(), Some("thread-77"));
        n.session_id = Some("its-own".into());
        fix_trace_span(&mut n);
        assert_eq!(n.session_id.as_deref(), Some("its-own"));
    }

    #[test]
    fn only_n8n_s_scopes_are_n8n_s() {
        assert!(is_trace_scope(Some("n8n-workflow")));
        assert!(is_trace_scope(Some("@n8n/agents")));
        assert!(!is_trace_scope(Some("n8n")));
        assert!(!is_trace_scope(None));
    }
}
