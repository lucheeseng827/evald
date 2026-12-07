# OpenCode spans, built from OpenCode's source

`session.traces.json` is what OpenCode 2.3 exports over OTLP for one turn of a session: two
model calls and a tool call between them. It was **built from OpenCode's tracing source, not
recorded from a running OpenCode**. `tests/opencode.rs` reads it. A recording should replace it,
and the test should then pass unchanged or show what the source did not say.

`build.py` writes it, each span from the code below. Names, attribute keys, value types and the
span tree follow the code. Ids, times, token counts and the price are made up. The
instrumentation scope's name is Effect's choice and was not confirmed from the source;
evald keys OpenCode's fix-up on `service.name`, not on it.

| Spans | OpenCode source (`anomalyco/opencode` `dev` @ `6c5ef96`, 2026-11-15; release 2.3.0) |
|---|---|
| Resource: `service.name = opencode`, `service.version`, `deployment.environment.name`, `opencode.client`, `opencode.run`, `service.instance.id` | `packages/util/src/observability/otlp.ts` |
| `SessionRunner.drain` (a trace root), `SessionRunner.runStep`, `session.id` on every span in a drain | `packages/core/src/session/runner/llm.ts` |
| `SessionStep.attempt` with the provider, model and agent, then `gen_ai.response.finish_reasons`, `gen_ai.usage.*`, `opencode.llm.first_output_ms`, `opencode.usage.cost_usd`; `LLM.stream` inside it with the provider and model only | `packages/core/src/session/runner/step.ts` |
| `Tool.execute` with `gen_ai.tool.name`, `gen_ai.tool.call.id`, `session.id`, `gen_ai.agent.name` | `packages/core/src/tool.ts` |
| OTLP/HTTP JSON to `${OTEL_EXPORTER_OTLP_ENDPOINT}/v1/traces`, headers from `OTEL_EXPORTER_OTLP_HEADERS` | `packages/util/src/observability/otlp.ts`, `packages/util/src/observability.ts` |
