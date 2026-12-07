# n8n spans, built from n8n's source

`workflow-and-agent.traces.json` is what n8n 2.47 exports over OTLP for two runs. It was **built
from n8n's tracer source, not recorded from a running n8n**: the session that wrote it could not
run n8n, which needs Node 24. `tests/n8n.rs` reads it. A recording from a live n8n should replace
it, and the test should then pass unchanged or show what the source did not say.

`build.py` writes it, each span from the code below. Names, attribute
keys, value types, span kinds and the span tree follow the code. Ids, times, token counts and
names (the workflow, nodes, agent, tool) are made up.

| Spans | n8n source (`n8n-io/n8n` @ `51f8cf6`, 2026-11-15; npm `n8n` 2.47.7) |
|---|---|
| `workflow.execute`, `node.execute`, their attributes, `INTERNAL`, the resume link | `packages/cli/src/modules/otel/execution-level-tracer.ts`, `otel.constants.ts`, `execution-identity.ts` |
| The resumed segment as the parked one's child, in its trace, with the link | `packages/cli/src/modules/otel/__tests__/otel-workflow-tracing.integration.test.ts` |
| `gen_ai.*` on a chat-model node and a tool node; the AI Agent node's **summed** usage | `packages/cli/src/modules/otel/gen-ai-attributes.ts`, `packages/@n8n/ai-utilities/src/gen-ai/attributes.ts` |
| Resource: `service.name`, `service.version`, `n8n.instance.id`, `n8n.instance.role` | `packages/cli/src/modules/otel/otel.service.ts` |
| `<agent>.generate` (`invoke_agent`, the tool catalog in `gen_ai.prompt`, the thread), `execute_tool <tool>`, `query_memory` | `packages/@n8n/agents/src/runtime/telemetry/runtime-telemetry.ts` |
| One `generateText` per loop iteration, tools run by n8n between them | `packages/@n8n/agents/src/runtime/loop/generate-sink.ts`, `runtime/tools/tool-call-runner.ts` |
| `ai.telemetry.metadata.*` on every AI SDK span | `packages/@n8n/agents/src/sdk/metadata-enriched-tracer.ts` |
| `ai.generateText` (usage under `ai.usage.*` only) and its `ai.generateText.doGenerate` step (`gen_ai.system`, `gen_ai.request.model`, `gen_ai.response.*`, `gen_ai.usage.*`) | `@ai-sdk/otel` 1.0.150 `LegacyOpenTelemetry` (`dist/index.js`), the version n8n pins with `ai` 7.0.150 |

The workflow is a webhook-triggered "Support bot": an AI Agent node that calls its OpenAI chat
model twice and an HTTP Request tool once, a Wait node that parks the run, and, a minute later,
the resumed segment that sends a Slack reply. The agent is "Support agent" of the Agents
feature on Anthropic, in thread `thread-77`, with one tool call between two model calls.
