"""Write workflow-and-agent.traces.json from n8n's tracer source (README.md says which files).

    python3 tests/fixtures/n8n/2.47-source/build.py
"""
import json, os, sys

T0 = 1_763_200_000_000_000_000  # 2025-11-15T09:46:40Z
MS = 1_000_000

def s(k, v): return {"key": k, "value": {"stringValue": v}}
def i(k, v): return {"key": k, "value": {"intValue": str(v)}}
def b(k, v): return {"key": k, "value": {"boolValue": v}}
def arr(k, vals): return {"key": k, "value": {"arrayValue": {"values": [{"stringValue": x} for x in vals]}}}

WF_TRACE = "a1b2c3d4e5f60718293a4b5c6d7e8f90"
AG_TRACE = "0f1e2d3c4b5a69788796a5b4c3d2e1f0"

def span(trace, sid, parent, name, start_ms, end_ms, attrs, status=1, links=None):
    sp = {"traceId": trace, "spanId": sid, "name": name, "kind": 1,
          "startTimeUnixNano": str(T0 + start_ms * MS), "endTimeUnixNano": str(T0 + end_ms * MS),
          "attributes": attrs, "status": {"code": status}}
    if parent: sp["parentSpanId"] = parent
    if links: sp["links"] = links
    return sp

# --- The legacy AI Agent node workflow: n8n-workflow tracer (execution-level-tracer.ts) -------
identity = [s("n8n.execution.id", "1042"), s("n8n.workflow.id", "wfSupport01"),
            s("n8n.workflow.name", "Support bot"), s("n8n.project.id", "pRj0x1")]
W1, W2 = "1000000000000001", "1000000000000002"
def wf(sid, parent, start, end, status, links=None):
    attrs = [s("n8n.workflow.name", "Support bot"), s("n8n.workflow.version_id", "6f0c2b7e-v12"),
             i("n8n.workflow.node_count", 7), s("n8n.project.id", "pRj0x1"), *identity,
             s("n8n.execution.mode", "webhook"), s("n8n.execution.status", status),
             b("n8n.execution.is_retry", False)]
    return span(WF_TRACE, sid, parent, "workflow.execute", start, end, attrs, links=links)

def node(sid, parent, start, end, node_id, name, ntype, tv, items_in, items_out, gen_ai=()):
    attrs = [s("n8n.node.id", node_id), s("n8n.node.name", name), s("n8n.node.type", ntype),
             i("n8n.node.type_version", tv), *identity,
             i("n8n.node.items.input", items_in), i("n8n.node.items.output", items_out), *gen_ai]
    return span(WF_TRACE, sid, parent, "node.execute", start, end, attrs)

AGENT_NODE = "3b9f2c10-agent"
chat = lambda inp, out: [s("gen_ai.operation.name", "chat"), s("gen_ai.provider.name", "openai"),
                         s("gen_ai.request.model", "gpt-4o-mini"),
                         s("gen_ai.response.model", "gpt-4o-mini-2024-07-18"),
                         i("gen_ai.usage.input_tokens", inp), i("gen_ai.usage.output_tokens", out)]
workflow_spans = [
    wf(W1, None, 0, 4200, "waiting"),
    node("2000000000000001", W1, 5, 20, "0a1d-webhook", "Webhook", "n8n-nodes-base.webhook", 2, 0, 1),
    # gen-ai-attributes.ts: the AI Agent node sums its chat calls' usage onto its own span.
    node("2000000000000002", W1, 25, 4100, AGENT_NODE, "AI Agent", "@n8n/n8n-nodes-langchain.agent", 2, 1, 1,
         [s("gen_ai.operation.name", "invoke_agent"), s("gen_ai.agent.name", "AI Agent"),
          s("gen_ai.agent.id", AGENT_NODE), s("gen_ai.provider.name", "openai"),
          s("gen_ai.request.model", "gpt-4o-mini"), s("gen_ai.response.model", "gpt-4o-mini-2024-07-18"),
          i("gen_ai.usage.input_tokens", 1500), i("gen_ai.usage.output_tokens", 300)]),
    node("2000000000000003", W1, 30, 1800, "5c2e-chat", "OpenAI Chat Model",
         "@n8n/n8n-nodes-langchain.lmChatOpenAi", 1, 1, 1, chat(1000, 200)),
    node("2000000000000004", W1, 1810, 2300, "7d4a-tool", "Lookup order",
         "n8n-nodes-base.httpRequestTool", 4, 1, 1,
         [s("gen_ai.operation.name", "execute_tool"), s("gen_ai.tool.name", "Lookup order")]),
    node("2000000000000005", W1, 2310, 4050, "5c2e-chat", "OpenAI Chat Model",
         "@n8n/n8n-nodes-langchain.lmChatOpenAi", 1, 1, 1, chat(500, 100)),
    node("2000000000000006", W1, 4110, 4190, "9e8f-wait", "Wait", "n8n-nodes-base.wait", 1, 1, 1),
    # The resumed segment: a child of the parked span in its trace, and a link to it.
    wf(W2, W1, 60_000, 60_400, "success",
       links=[{"traceId": WF_TRACE, "spanId": W1, "attributes": [s("n8n.continuation.reason", "resume")]}]),
]
workflow_spans.append(span(WF_TRACE, "2000000000000007", W2, "node.execute", 60_010, 60_380,
    [s("n8n.node.id", "c3b1-slack"), s("n8n.node.name", "Send reply"), s("n8n.node.type", "n8n-nodes-base.slack"),
     i("n8n.node.type_version", 2), *identity, i("n8n.node.items.input", 1), i("n8n.node.items.output", 1)]))

# --- An agent of n8n's Agents feature: @n8n/agents (runtime-telemetry.ts), with the AI SDK's
# legacy spans (@ai-sdk/otel 1.0.150 LegacyOpenTelemetry, ai 7.0.150) under it. ---------------
R = "3000000000000001"
meta = [s("ai.telemetry.metadata.agent_id", "agt_01"), s("ai.telemetry.metadata.thread_id", "thread-77"),
        s("ai.telemetry.metadata.model_id", "anthropic/claude-haiku-4-5"),
        s("ai.telemetry.metadata.source", "chat"), s("ai.telemetry.metadata.project_id", "pRj0x1")]
catalog = json.dumps({"agent": "Support agent", "tool_count": 1, "tools": [
    {"name": "lookup_order", "description": "Find an order by id", "type": "local",
     "input_schema": {"type": "object", "properties": {"order_id": {"type": "string"}}}}]},
    separators=(",", ":"))
def gen(sid, d, start, end, inp, out, finish):
    """One loop iteration: generateText, and its one doGenerate step."""
    base = [s("operation.name", "ai.generateText Support agent"), s("ai.operationId", "ai.generateText"),
            s("resource.name", "Support agent"), s("ai.telemetry.functionId", "Support agent"), *meta,
            s("ai.model.provider", "anthropic.messages"), s("ai.model.id", "claude-haiku-4-5")]
    root = span(AG_TRACE, sid, R, "ai.generateText", start, end, base + [
        s("ai.response.finishReason", finish), i("ai.usage.inputTokens", inp),
        i("ai.usage.outputTokens", out), i("ai.usage.totalTokens", inp + out)])
    step = span(AG_TRACE, d, sid, "ai.generateText.doGenerate", start + 5, end - 5, [
        s("operation.name", "ai.generateText.doGenerate Support agent"),
        s("ai.operationId", "ai.generateText.doGenerate"), s("resource.name", "Support agent"),
        s("ai.telemetry.functionId", "Support agent"), *meta,
        s("ai.model.provider", "anthropic.messages"), s("ai.model.id", "claude-haiku-4-5"),
        s("gen_ai.system", "anthropic.messages"), s("gen_ai.request.model", "claude-haiku-4-5"),
        s("ai.response.finishReason", finish), s("ai.response.model", "claude-haiku-4-5-20251001"),
        i("ai.usage.inputTokens", inp), i("ai.usage.outputTokens", out), i("ai.usage.totalTokens", inp + out),
        arr("gen_ai.response.finish_reasons", [finish]), s("gen_ai.response.id", f"msg_{d[-4:]}"),
        s("gen_ai.response.model", "claude-haiku-4-5-20251001"),
        i("gen_ai.usage.input_tokens", inp), i("gen_ai.usage.output_tokens", out)])
    return [root, step]
agent_spans = [
    span(AG_TRACE, R, None, "Support agent.generate", 0, 3000, [
        s("gen_ai.operation.name", "invoke_agent"), s("gen_ai.agent.name", "Support agent"),
        s("gen_ai.agent.id", "agt_01"), s("gen_ai.provider.name", "anthropic"),
        s("gen_ai.request.model", "anthropic/claude-haiku-4-5"),
        s("gen_ai.conversation.id", "thread-77"), s("gen_ai.prompt", catalog), *meta]),
    span(AG_TRACE, "3000000000000002", R, "query_memory", 2, 40, [
        s("gen_ai.operation.name", "query_memory"), s("gen_ai.agent.name", "Support agent")]),
    *gen("3000000000000003", "3000000000000004", 50, 1250, 600, 60, "tool-calls"),
    span(AG_TRACE, "3000000000000005", R, "execute_tool lookup_order", 1260, 1500, [
        s("operation.name", "ai.toolCall Support agent"), s("ai.operationId", "ai.toolCall"),
        s("resource.name", "Support agent"), s("ai.telemetry.functionId", "Support agent"), *meta,
        s("gen_ai.operation.name", "execute_tool"), s("gen_ai.tool.name", "lookup_order"),
        s("gen_ai.tool.call.id", "toolu_01"), s("gen_ai.agent.name", "Support agent"),
        s("ai.toolCall.name", "lookup_order"), s("ai.toolCall.id", "toolu_01"),
        s("ai.toolCall.args", '{"order_id":"A-1001"}'), s("gen_ai.tool.call.arguments", '{"order_id":"A-1001"}'),
        s("ai.toolCall.result", '{"status":"shipped"}'), s("gen_ai.tool.call.result", '{"status":"shipped"}')]),
    *gen("3000000000000006", "3000000000000007", 1510, 2950, 700, 80, "stop"),
]

resource = {"attributes": [s("service.name", "n8n"), s("service.version", "2.47.7"),
                           s("n8n.instance.id", "4c1a0e2bd2f8"), s("n8n.instance.role", "main")]}
doc = {"resourceSpans": [{
    "resource": resource,
    "scopeSpans": [{"scope": {"name": "n8n-workflow"}, "spans": workflow_spans},
                   {"scope": {"name": "@n8n/agents"}, "spans": agent_spans}],
}]}
out = sys.argv[1] if len(sys.argv) > 1 else os.path.join(os.path.dirname(__file__), "workflow-and-agent.traces.json")
with open(out, "w") as f:
    json.dump(doc, f, indent=1)
print(len(workflow_spans), "workflow spans,", len(agent_spans), "agent spans")
