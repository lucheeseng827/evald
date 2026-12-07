"""Write session.traces.json from OpenCode's tracing source (README.md says which files).

    python3 tests/fixtures/opencode/2.3-source/build.py
"""
import json, os, sys

T0 = 1_763_210_000_000_000_000
MS = 1_000_000

def s(k, v): return {"key": k, "value": {"stringValue": v}}
def i(k, v): return {"key": k, "value": {"intValue": str(v)}}
def d(k, v): return {"key": k, "value": {"doubleValue": v}}
def arr(k, vals): return {"key": k, "value": {"arrayValue": {"values": [{"stringValue": x} for x in vals]}}}

TRACE = "5e55a0c0de0000000000000000000001"
SESSION = [s("session.id", "ses_01JD7Q")]

def span(sid, parent, name, start, end, attrs):
    sp = {"traceId": TRACE, "spanId": sid, "name": name, "kind": 1,
          "startTimeUnixNano": str(T0 + start * MS), "endTimeUnixNano": str(T0 + end * MS),
          "attributes": attrs, "status": {"code": 0}}
    if parent: sp["parentSpanId"] = parent
    return sp

model = [s("gen_ai.provider.name", "anthropic"), s("gen_ai.request.model", "claude-sonnet-4-5")]

def step(n, start, end, inp, out, cache_read, finish, cost, first_ms, tool=None):
    run, att, stream = f"20000000000000{n}1", f"20000000000000{n}2", f"20000000000000{n}3"
    spans = [
        span(run, "1000000000000001", "SessionRunner.runStep", start, end, [*SESSION]),
        # step.ts: the attempt carries the model, the agent, and on finish the usage and cost.
        span(att, run, "SessionStep.attempt", start + 2, end - 2, [
            *model, s("gen_ai.agent.name", "build"), *SESSION,
            i("opencode.llm.first_output_ms", first_ms), arr("gen_ai.response.finish_reasons", [finish]),
            i("gen_ai.usage.input_tokens", inp), i("gen_ai.usage.output_tokens", out),
            i("gen_ai.usage.cache_read.input_tokens", cache_read),
            d("opencode.usage.cost_usd", cost)]),
        # "The span covers only the provider stream, so model time separates from tools."
        span(stream, att, "LLM.stream", start + 5, start + 5 + first_ms + 400, [*model, *SESSION]),
    ]
    if tool:
        # tool.ts: Tool.execute, run by the attempt's consumer, after the stream.
        spans.append(span(f"20000000000000{n}4", att, "Tool.execute", start + first_ms + 420, end - 10, [
            s("gen_ai.tool.name", tool), s("gen_ai.tool.call.id", "toolu_01A"), *SESSION,
            s("gen_ai.agent.name", "build")]))
    return spans

spans = [
    # llm.ts: one drain per turn, a trace root, every span in it annotated with the session.
    span("1000000000000001", None, "SessionRunner.drain", 0, 5200, [*SESSION]),
    *step(1, 10, 2200, 12_400, 96, 11_800, "tool-calls", 0.0061, 640, tool="read"),
    *step(2, 2210, 5190, 12_900, 310, 12_300, "stop", 0.0094, 590),
]
doc = {"resourceSpans": [{
    # util/observability/otlp.ts: the resource.
    "resource": {"attributes": [s("service.name", "opencode"), s("service.version", "2.3.0"),
                                s("deployment.environment.name", "latest"), s("opencode.client", "cli"),
                                s("opencode.run", "run_01JD7Q"), s("service.instance.id", "run_01JD7Q")]},
    "scopeSpans": [{"scope": {"name": "opencode"}, "spans": spans}],
}]}
out = sys.argv[1] if len(sys.argv) > 1 else os.path.join(os.path.dirname(__file__), "session.traces.json")
with open(out, "w") as f:
    json.dump(doc, f, indent=1)
print(len(spans), "spans")
