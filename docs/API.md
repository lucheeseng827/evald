# evald HTTP API reference

Every endpoint `evald serve` exposes, on one listener (default
`127.0.0.1:4318`). Source of truth: the axum router in
[`src/ingest.rs`](../src/ingest.rs) (`build_router`); regenerate this file when
it changes.

**Authentication: optional, OFF by default.** The OSS core binds **loopback** by
default and, with no token configured, is unauthenticated — the threat model is a
laptop or a locked-down CI runner. To expose `:4318`/`:4317` beyond localhost, either
(a) arm the built-in bearer-token gate with `--auth-token` / `EVALD_AUTH_TOKEN` /
`--auth-token-file` (see below), or (b) put it behind a reverse proxy that adds
authn/z and TLS, or (c) use the separately-licensed ee fleet layer. See
[OPERATIONS.md § Security posture](./OPERATIONS.md#security-posture).

When the gate is armed, **every** request (OTLP ingest, all `/v1/*`, and the SPA)
must carry `Authorization: Bearer <token>`; a missing or wrong token is `401`. This
is a shared-secret gate, **not** TLS — terminate TLS at a proxy if the transport is
untrusted.

```bash
# a token added to every call — curl, an OTLP exporter, a CI step
curl -s http://HOST:4318/v1/spans -H "Authorization: Bearer $EVALD_TOKEN"
# OTLP SDKs: OTEL_EXPORTER_OTLP_HEADERS="Authorization=Bearer $EVALD_TOKEN"
```

**Writes from a page on another site are refused.** Every write (any method but `GET`, `HEAD`
or `OPTIONS`) that a browser sends from a page on another site gets `403`. Without this, a page
you visit could make your browser post spans, scores, labels or SQL to a local evald: a
`text/plain` POST needs no CORS preflight. evald answers no CORS, so no client that works
across origins today is turned away.
- A client that sends no `Origin` (an OTLP SDK, curl, a script, an agent) is not affected.
- With the bearer gate armed, a request with a valid token is accepted from anywhere.
- Without the gate, a browser write is accepted from a loopback origin, or from the console
  evald serves (`Origin` is the `Host`) when that host is `localhost` or an IP address. A
  matching DNS name is not enough without the gate: under DNS rebinding an attacker's name
  resolves to this server, and the browser sends it as both. Open the console at an address,
  or arm the gate.
- The console sends no token itself. Behind the gate it is reached through a proxy that adds
  one, so that proxy decides who may write: it must authenticate the browser (a login in front
  of evald, or client certificates) and refuse requests from other sites itself. evald trusts
  what carries the token.
- `/mcp` is stricter still: only a loopback `Origin` ([§ POST /mcp](#post-mcp)).

Errors are plain text (`evald: <message>\n`) unless noted. Cross-cutting
responses:

| Status | When | Body / headers |
|---|---|---|
| `401 Unauthorized` | auth gate armed and the request had no / a wrong `Authorization: Bearer <token>` | `WWW-Authenticate: Bearer`, `evald: unauthorized — set Authorization: Bearer <token>` |
| `403 Forbidden` | a write from a browser page on another site (above) | `evald: a write from a page on another site is refused` |
| `429 Too Many Requests` | ingest channel full (overload shed — never a silent drop) | `Retry-After: 1`, `evald: overloaded, retry shortly` |
| `413 Payload Too Large` | request body over 16 MiB **decompressed** (the cap is applied after gzip inflation) | axum default body |
| `503 Service Unavailable` | the data-dir filesystem is below `--disk-min-free` | `Retry-After: 30`, `evald: out of disk headroom, retry later`. Distinct from the `429` above: a backlog drains on its own, so the client should slow down; a full disk is neither the client's fault nor within its power to fix, and clears only when space is freed or retention runs. |
| `503 Service Unavailable` | the store writer failed (WAL write/fsync error, shutdown) | `evald: store unavailable` |

---

## POST /v1/traces

OTLP/HTTP trace export — point any OpenInference/OTel SDK at the server
(`OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318`). Accepts both wire
formats; the reply mirrors the request format. `Content-Encoding: gzip` bodies
are inflated transparently.

- `Content-Type: application/x-protobuf` — OTLP protobuf (`ExportTraceServiceRequest`).
- `Content-Type: application/json` — OTLP-JSON (int64-as-string fields like
  `intValue` are accepted per the protobuf JSON mapping, numeric spellings too).

The response is only sent **after** the spans are fsynced to the WAL — a `200`
means durable.

```bash
curl -s http://localhost:4318/v1/traces \
  -H 'Content-Type: application/json' \
  -d '{"resourceSpans":[{"scopeSpans":[{"spans":[{
        "traceId":"0123456789abcdef0123456789abcdef","spanId":"0123456789abcdef",
        "name":"chat","kind":3,
        "startTimeUnixNano":"1700000000000000000","endTimeUnixNano":"1700000000500000000",
        "attributes":[{"key":"gen_ai.request.model","value":{"stringValue":"gpt-4o"}}]}]}]}]}'
# -> {}    (an empty ExportTraceServiceResponse = full success)
```

| Status | Meaning |
|---|---|
| `200` | all spans normalized + durably stored (empty `partial_success`). |
| `400` | body did not decode as OTLP protobuf / OTLP-JSON (message says which). |
| `413` / `429` / `503` | see the cross-cutting table. |

**Evaluation events.** A span event named `gen_ai.evaluation.result` in the export is also
stored as a [score](#post-v1scores) (`source: eval`) targeting the span the event is attached
to, on the HTTP protobuf, OTLP-JSON and OTLP/gRPC receivers alike. The mapping:

| Event attribute | Score field |
|---|---|
| `gen_ai.evaluation.name` (required) | `name` |
| `gen_ai.evaluation.score.value` | `num_value` (`data_type: numeric`). A non-numeric or non-finite value is ignored. |
| `gen_ai.evaluation.score.label` | `str_value` (`data_type: categorical` when there is no numeric value). |
| `gen_ai.evaluation.explanation` | `comment` |
| `error.type` | appended to `comment`; an event with only an `error.type` is stored as the label `error` |
| event time | `ts_unix_nano` (the span's end time when the event carries none) |

The score `id` is a hash of the trace, span, evaluation name and event time, so an exporter
retry of the same batch overwrites the score instead of duplicating it. An event with no
evaluation name, or with none of a numeric value, a label or an `error.type`, is dropped and
counted in `evald_eval_events_malformed_total`; the spans in the same request are stored
regardless. Names, labels and error types are capped at 256 bytes and explanations at 4 KiB.
`gen_ai.response.id` is not stored. The same event sent as an OTLP **log record** is ingested by
[`POST /v1/logs`](#post-v1logs), with the same mapping.

This follows OpenTelemetry semantic-conventions-genai at commit `cc07f72` (2026-09-21;
semantic conventions v1.44.0), where the event is at **Development** stability. The attribute
names may change upstream; the pin above is what this build implements. Read them back with
`evald scores export --format gen_ai-event` ([CONFIG.md](./CONFIG.md#evald-scores-export)).

## POST /v1/logs

OTLP/HTTP logs export, the signal coding agents use for their events. The formats, gzip
handling, durability and replies are those of [`POST /v1/traces`](#post-v1traces); the
OTLP/gRPC `LogsService` on the gRPC listener takes the same requests. Point an exporter's logs
at it with `OTEL_EXPORTER_OTLP_LOGS_ENDPOINT=http://localhost:4318/v1/logs`, or set
`OTEL_EXPORTER_OTLP_ENDPOINT` and every signal finds its path.

evald is not a log store. A record is kept only when it is recognised, and then it becomes an
ordinary span or score:

| Record | Becomes |
|---|---|
| A `gen_ai.evaluation.result` event | a score, mapped [as the span event is](#post-v1traces), targeting the span the record's trace context names (or its trace, without a span id) |
| A Claude Code event (scope `com.anthropic.claude_code.events`) | a span: `api_request` an LLM span with tokens and Claude Code's own cost, `tool_result` a TOOL span, and so on. The table is in [INSTRUMENTATION.md § Claude Code](./INSTRUMENTATION.md#claude-code) |
| A Codex CLI event (scope `codex_otel.*`, service `codex*`) | a span: a stream's `response.completed` an LLM span with tokens, `tool_result` a TOOL span, and so on ([INSTRUMENTATION.md § Codex CLI](./INSTRUMENTATION.md#codex-cli)) |
| A Gemini CLI event (service `gemini-cli`) | a span: `api_response` an LLM span with tokens and thinking tokens, `tool_call` a TOOL span, and so on ([INSTRUMENTATION.md § Gemini CLI](./INSTRUMENTATION.md#gemini-cli)) |
| Anything else | dropped and counted, unless `--logs all` ([CONFIG.md](./CONFIG.md#evald-serve)) keeps it as a zero-duration span carrying its attributes plus `log.body`, `log.severity_text` and `log.severity_number` |

A record's event name is read from the `event.name` attribute, then the OTLP `event_name`
field, then a string body. The attribute comes first because the field is not always a name:
Rust's `opentelemetry-appender-tracing` fills it with a `tracing` callsite (Codex does).
An attribute sent as an empty value (`"value": {}`, which Node's JSON exporters send for an
undefined one) is read as no value. Every received record is counted in
`evald_log_records_total{outcome}`, and the outcomes add up to the records received.

| Status | Meaning |
|---|---|
| `200` | every record processed. A record evald does not keep is still acknowledged: dropping it is the policy, not a failure an exporter should retry. |
| `400` | body did not decode as OTLP protobuf / OTLP-JSON. |
| `413` / `429` / `503` | see the cross-cutting table. |

**One call, one span.** Claude Code with tracing on reports every API call twice, as an event
here and as a span on `/v1/traces`. Both copies get the same span id, and the second to
arrive is dropped at ingest (`evald_duplicate_calls_dropped_total`), so cost, tokens and the
usage series count the call once. What this does and does not cover is in
[INSTRUMENTATION.md § Claude Code](./INSTRUMENTATION.md#claude-code).

## POST /v1/metrics

OTLP/HTTP metrics export, for the LLM-serving metrics store: what a vLLM, TGI or llama.cpp
server and the DCGM GPU exporter publish, and the OTel GenAI SDK metrics. The formats and gzip
handling are those of [`POST /v1/traces`](#post-v1traces); the OTLP/gRPC `MetricsService` on
the gRPC listener takes the same requests. The usual sender is an OpenTelemetry Collector whose
`prometheus` receiver scrapes the servers' `/metrics` and whose `otlphttp` exporter posts here.

evald is not a general metrics store. It keeps what explains LLM serving, and keeps it small:

- **Only allowlisted names.** `vllm:*`, `tgi_*`, `llamacpp:*`, `DCGM_FI_*` and `gen_ai.*`,
  plus `--metrics-allow` ([CONFIG.md](./CONFIG.md#evald-serve)). Any other metric is
  acknowledged, counted and dropped, so a Collector that forwards a whole scrape costs nothing.
- **One row per stream per minute.** A stream is a metric name and its labels, from one source
  (an OTLP resource: a scraped server, an SDK process) and one instrumentation scope. A gauge
  keeps the minute's last value, minimum and maximum. A counter keeps its increase over the
  minute, worked out from the cumulative totals it is sent as; a restart (a moved start time, or
  a total that fell) counts from zero, never as a negative, except that a point whose start time
  is its own time (OTLP's reset with an unknown start) only sets a new baseline. A histogram
  keeps the minute's increase in count, sum and each bucket. A summary keeps count and sum.
- **A resend changes nothing.** A cumulative point no newer than the stream's last is ignored,
  and a delta point already folded (the same stream, start and end time: an exporter's retry)
  is not added again. Both are acknowledged.
- **A minute closes 15 s after it ends**, into one Parquet block under `metrics/`
  ([FORMAT.md § Metrics blocks](./FORMAT.md#metrics-blocks)). A clean stop closes the open
  minutes on the way out. The closed minutes are the SQL `metrics` table, joinable with `spans`
  ([§ Spans beside the server's state](#spans-beside-the-servers-state)).
- **Merged, and kept for a window.** A past hour's minute blocks merge into one block, and a
  past day's into one, so a query opens about a block per day. Blocks older than
  `--metrics-retention` (default 30 days) are removed. Merging never changes or drops a row;
  retention removes whole blocks past the window.
- **Bounded.** One source opens at most `--metrics-max-streams` streams (default 1000) in a UTC
  day, and at most `--metrics-max-sources` sources (default 256) send in one.

A point is acknowledged at the buffer, not at a write-ahead log: a crash loses the minutes still
open, about 75 seconds of samples, and never counts an increase twice. A cumulative counter's first point
after the restart carries the increase of those minutes, into its own minute.

| Status | Meaning |
|---|---|
| `200` | the request was processed. Points the exporter should hear about are counted in `partial_success`: `rejectedDataPoints`, and an `errorMessage` like `evald metrics store refused 3 data point(s): 2 late, 1 stream_cap`. A point dropped by policy (not on the allowlist, or a staleness marker with no value) is acknowledged without being counted there. |
| `400` | body did not decode as OTLP protobuf / OTLP-JSON. |
| `404` | the metrics store is off, with a `google.rpc.Status` of code `12` (`UNIMPLEMENTED`) that says why: the data-dir is still on-disk format 1 (run [`evald migrate`](./CONFIG.md#evald-migrate)), or `--metrics-max-streams 0`. |
| `413` / `503` | see the cross-cutting table. The disk floor refuses metrics as it refuses spans. |

What is refused, by reason:

| Reason | A point is refused when |
|---|---|
| `late` | its minute has closed, or it is more than 10 minutes old. A cumulative counter's next point still carries its increase, unless the counter resets before it; a delta point's increase is lost. |
| `future` | it is more than 2 minutes ahead of evald's clock. |
| `stream_cap` / `source_cap` | it opens a stream or source past the day's cap. |
| `unsupported` | it is an exponential histogram, a sum or histogram with no aggregation temporality, or a histogram that leaves out its (optional) sum. (A cumulative sum that is not monotonic, an up-down counter, is kept as a gauge.) |
| `malformed` | it has no timestamp, or a histogram has a bucket count that does not match its bounds, or a bound that is not a finite number. (A histogram with no buckets and no bounds at all is valid: its count and sum are kept.) |

A staleness marker is acknowledged as `no_value` whatever its kind, and so is a point whose value
or sum is NaN or infinite.

Every point is counted in `evald_metric_points_total{outcome}` on [`/metrics`](#get-metrics),
and the outcomes add up to the points received.

```bash
curl -s -X POST http://localhost:4318/v1/metrics -H 'Content-Type: application/json' -d '{
  "resourceMetrics": [{
    "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "vllm"}}]},
    "scopeMetrics": [{"metrics": [{
      "name": "vllm:num_requests_running",
      "gauge": {"dataPoints": [{"timeUnixNano": "'"$(date +%s%N)"'", "asDouble": 4}]}
    }]}]
  }]
}'
# -> {}
```

## OTLP conformance

All three export paths (`/v1/traces`, `/v1/logs`, `/v1/metrics`) behave as the OTLP/HTTP
specification requires, and `tests/otlp_conformance.rs` holds each rule:

- **The reply is in the request's own format.** A protobuf request is answered in
  `application/x-protobuf`, a JSON one (with or without `; charset=utf-8`) in `application/json`.
  Full success is `200` with an empty `Export*ServiceResponse` (`{}` in JSON).
- **Every 4xx and 5xx body is a `google.rpc.Status`**, in that same encoding, with evald's
  message in `message`. This covers a malformed body (`400`), a bad gzip stream, a missing token
  (`401`), the wrong method (`405`) and a full disk (`503`). In JSON it reads
  `{"code": 3, "message": "evald: could not decode OTLP protobuf: …"}`. Strict exporters (Java,
  .NET, PHP) decode the error body, and a plain-text one breaks them.
- **A refusal to store is retryable, and says when.** A full ingest queue answers `429` with
  `Retry-After: 1`. A disk below its floor answers `503` with `Retry-After: 30`. The exporter
  keeps the batch and retries instead of dropping it.
- **A metrics store that is off refuses as OTLP, too.** An exporter configured for every signal
  posts to `/v1/metrics` whether or not evald takes metrics. On a format-1 data-dir, or with
  `--metrics-max-streams 0`, it gets a `404` `Status` (`UNIMPLEMENTED`) saying why, not a false
  success.
- **A partly refused request is a `200` with `partial_success`**, as the specification has it:
  the refused points' count and the reasons, so the exporter logs them and does not retry what
  would be refused again.

## GET /v1/spans

Recent spans (hot ∪ cold, deduped by `(trace_id, span_id)`), most-recent-first,
as an array of normalized-span JSON objects.

Query params: `trace_id` (optional filter), `limit` (default 100, clamped to
`[1, 10000]`).

```bash
curl -s 'http://localhost:4318/v1/spans?limit=1'
# -> [{"dialect":"mixed","trace_id":"abab…","span_id":"cdcd…","name":"openai.chat.completions",
#      "oi_kind":"LLM","model":"claude-opus-4-8","provider":"anthropic",
#      "tokens":{"prompt":1875,"completion":432,"total":2307},"service_name":"demo-app", …}]
```

`500` with `evald: query failed` on a store read error.

## GET /v1/traces/{trace_id}

All spans of one trace, in chronological (start-time) order.

| Status | Meaning |
|---|---|
| `200` | JSON array of the trace's spans. |
| `404` | `evald: no spans for that trace_id`. |

## GET /v1/sessions/{session_id}

One session rolled up: what an agent or a chat did across its traces. Spans are matched on
`session_id` (`session.id`, or `gen_ai.conversation.id`).

```bash
curl -s http://localhost:4318/v1/sessions/6cefe7a6-bc13-5da8-a6cd-980ff9a20596
# -> {"session_id":"6cefe7a6-…","span_count":33,"trace_count":3,"cost_usd":0.01167107,
#     "tokens":{"prompt":262,"completion":962,"total":443549,"cache_read":392877,"cache_write":49448},
#     "start_unix_nano":…,"end_unix_nano":…,
#     "llm_calls":14,"llm_errors":0,"tool_calls":6,"tool_errors":0,
#     "models":["claude-haiku-5-5"],"tools":{"Bash":6},"scanned":33,"truncated":false}
```

| Field | Meaning |
|---|---|
| `span_count`, `trace_count` | Spans and distinct traces (one trace per turn, for Claude Code). |
| `cost_usd`, `tokens` | Summed over the spans that carry them; `cost_usd` is absent when none did. |
| `start_unix_nano`, `end_unix_nano` | Earliest start and latest end: the session's wall-clock extent. |
| `llm_calls`, `llm_errors` | LLM spans, and those that ended in an error status. |
| `tool_calls`, `tool_errors` | **Distinct tool calls**, by `gen_ai.tool.call.id` (or an alias) when a span carries one, so a call reported on two signals counts once; a tool span without an id under a tool span of the same tool (a framework's span and the MCP `tools/call` span inside it) is the same call. A call fails if any copy has an error status; a refused tool is a failure. |
| `models`, `tools` | Models called (sorted), and tool calls by tool name. |
| `agents` | Agents that ran (`gen_ai.agent.name`, or OpenInference's `agent.name`), sorted; absent when none named itself. |
| `steps_per_trace` | Model calls per trace: how many steps a turn took. |
| `tool_error_rate` | `tool_errors / tool_calls`; absent without tool calls. A call with an `error.type` (an MCP `isError` result) is a failure too. |
| `repeated_tool_calls`, `longest_repeat_run`, `loop_suspected` | Tool calls identical to the call just before them in the same trace (same tool, same arguments), the longest run of identical calls, and whether it reached 3: a suspected loop. Only calls that carry their arguments can repeat (`gen_ai.tool.call.arguments` or an alias; Claude Code sends them with `OTEL_LOG_TOOL_DETAILS=1`), so a tool that reports none never raises a false alarm. |
| `scanned`, `truncated` | The rollup reads the most recent 50,000 spans (there is no session index yet). `truncated: true` means the scan hit that cap and older spans of the session may be missing. |

| Status | Meaning |
|---|---|
| `200` | The rollup. |
| `404` | `evald: no spans for that session_id` (among the spans scanned). |

## GET /v1/sessions

The most recently active sessions, each rolled up as above, newest first. `?limit=` (default 20,
at most 1000). It is what `evald sessions --json` prints, for a store a running server holds
(the CLI cannot open the store while the server has it: the lock is exclusive).

```bash
curl -s 'http://localhost:4318/v1/sessions?limit=5'
# -> [{"session_id":"…","llm_calls":14,"tool_calls":6,…}, …]
```

## GET /v1/stats

Ingest-pipeline load: the in-memory hot-tier backlog, the shed/backpressure counters, and
the ingest channel depth — the signal for when the store is approaching its shed threshold.
The embedded SPA's Dashboard reads this shape.

```bash
curl -s http://localhost:4318/v1/stats
# -> {"hot_spans":128,"max_hot_spans":1000000,"channel_capacity":1024,"rejections":0,
#     "shedding":false,"spans_ingested":4096,"compactions":12,"compaction_failures":0}
```

| Field | Meaning |
|---|---|
| `hot_spans` | Un-compacted spans resident in the hot tier (memory the compactor must drain). |
| `max_hot_spans` | The configured hot-tier bound (`0` = unbounded). |
| `channel_capacity` | Ingest channel depth (in-flight append commands before a channel-full shed). |
| `rejections` | Cumulative spans shed because the hot tier was at its bound. |
| `shedding` | `true` once `hot_spans ≥ max_hot_spans` — ingest is currently shedding (`429 + Retry-After`). |
| `spans_ingested` | Cumulative spans durably ACK'd since process start (counted at the committing fsync). |
| `compactions` | Background compaction passes completed since process start. |
| `compaction_failures` | Background compaction passes that failed since process start. |
| `disk_free_bytes` | Free bytes at the guardrail's last sample; `null` when the guardrail is off or the probe failed. |
| `disk_blocked` | `true` while ingest is refused because free space is under the floor. |
| `disk_blocked_spans` | Cumulative spans refused by the disk floor. |
| `retention_sweeps` / `retention_blocks_dropped` / `retention_bytes_reclaimed` | Automatic retention outcomes since process start. |
| `cold_blocks` | Committed cold Parquet blocks right now — the file set a full scan opens. |
| `cold_merges` / `cold_blocks_merged` | Cold-to-cold merges completed since process start, and the blocks they consumed. |
| `cold_merge_failures` | Cold-to-cold merge passes that failed since process start. |

For scraping rather than polling, the same numbers are on [`GET /metrics`](#get-metrics)
in Prometheus format.

## GET /v1/meta

Edition/capability handshake, on both the OSS store and the EE `fleet-query` node — same
shape, different values. Each node embeds its own SPA bundle (the OSS binary's is EE-free;
`fleet-query`'s adds the Fleet · EE views) — that's the real edition boundary, decided at
build time. `/v1/meta` isn't a gate; it only drives the console's edition badge.

```bash
curl -s http://localhost:4318/v1/meta
# -> {"edition":"oss","fleet":false,"judge":false,"version":"0.6.0","price_table":"9ab2a1fc@2026-12-06","semconv":"1.38.0"}
```

| Field | Meaning |
|---|---|
| `edition` | `"oss"` or `"ee"` — which binary answered. |
| `fleet` | `true` on the EE `fleet-query` node; drives the console's edition badge only — the EE views are already present or absent per which binary's bundle is serving. |
| `judge` | Whether this build has the managed/BYO-key judge path compiled in (`--features judge`). |
| `version` | `CARGO_PKG_VERSION` of the serving binary. |
| `semconv` | The OpenTelemetry semantic-conventions release the span mapping is written against ([INSTRUMENTATION.md § Semantic conventions](./INSTRUMENTATION.md#semantic-conventions)). |
| `price_table` | The price table deriving `cost_usd` right now: the built-in baseline's `<commit>@<date>`, or `<file's version>+<baseline>` under `--price-table`. Nothing per span records its table; each Parquet block names the one in force when it was written (`evald.price_tables`). |

## POST /v1/scores

Upsert one score or an array of scores (evald-native shape). A score needs
**one target id** — the most specific present wins: `span_id` > `trace_id` >
`session_id` > `run_id` — and **a value**: `value` (number / string / bool,
type inferred) or explicit `num_value` / `str_value`.

Optional fields: `id` (upsert key; else a fresh UUID), `data_type`
(`numeric` | `categorical` | `boolean` | `text`), `source`
(`eval` | `human` | `api`; default `api`), `comment`, `config_id`,
`reviewer` (who gave a human label; [`eval calibrate`](./CONFIG.md#evald-eval-calibrate) keeps
one label per reviewer and measures their agreement), `ts_unix_nano`.

```bash
curl -s http://localhost:4318/v1/scores \
  -d '{"span_id":"cdcdcdcdcdcdcdcd","name":"exact_match","value":1}'
# -> 201  {"ids":["c4f649a2-55c4-4630-858f-a5240d603584"]}
```

| Status | Meaning |
|---|---|
| `201` | stored; body `{"ids":[…]}` in input order. |
| `400` | invalid JSON, missing target, or missing value (message says which). |
| `500` | `evald: could not store scores`. |

## GET /v1/scores

Scores for a target, or recent scores across all targets when no target param is
given. Query params: `span_id` / `trace_id` / `session_id` / `run_id` (first
present wins, same precedence as POST), `limit` (no-target listing only; default
100, clamped to `[1, 10000]`).

```bash
curl -s 'http://localhost:4318/v1/scores?span_id=cdcdcdcdcdcdcdcd'
# -> [{"id":"…","target_type":"span","target_id":"cdcdcdcdcdcdcdcd","name":"exact_match",
#      "num_value":1.0,"data_type":"numeric","source":"api","ts_unix_nano":…}]
```

## GET /v1/scores/{id}

One score by id — `200` with the score object, or `404`
(`evald: no score with that id`).

## POST /v1/span_annotations

**Phoenix-compatible** span-annotation endpoint, so Phoenix REST clients work
unchanged. Envelope: `{"data":[{"span_id","name","annotator_kind","result":
{"label","score","explanation"},"identifier"}]}`. Each annotation is mapped onto
a span-targeted Score (`annotator_kind: "HUMAN"` → source `human`; `LLM`/`CODE` →
`eval`; `metadata.reviewer` becomes the score's `reviewer`, and other metadata is ignored).
A non-empty
`identifier` derives a stable id (`<span_id>:<name>:<identifier>`) so re-posting
**upserts** — Phoenix semantics.

```bash
curl -s http://localhost:4318/v1/span_annotations \
  -d '{"data":[{"span_id":"cdcdcdcdcdcdcdcd","name":"correctness","annotator_kind":"HUMAN",
       "result":{"label":"correct","score":1.0,"explanation":"looks right"},"identifier":"rev-1"}]}'
# -> 200  {"data":[{"id":"cdcdcdcdcdcdcdcd:correctness:rev-1"}]}
```

| Status | Meaning |
|---|---|
| `200` | `{"data":[{"id":…}]}`, in input order. |
| `422` | malformed body — mirrors Phoenix/FastAPI's validation contract: `{"detail":[{"loc","msg","type"}]}` (not evald's plain-text 400), so Phoenix clients' error handling works unchanged. |
| `500` | `evald: could not store annotations`. |

## Review

The queue [`evald review`](./CONFIG.md#evald-review) labels, over HTTP. The console's Review
view uses these two routes, and they call the same code as the command.

A write from a browser page on another site is refused with `403`, as on every route
(see [writes from a page on another site](#evald-http-api-reference), at the top of this page).

### POST /v1/review/queue

Build a queue as one reviewer sees it. The body:

| Field | Required | Meaning |
|---|---|---|
| `rubric` | yes | Score names to label: `["correct=pass", "helpful=1..5"]`. One entry may hold several, comma-separated. |
| `reviewer` | yes | Who is labelling. |
| `sql` | no | The targets: a read-only query whose rows name a `span_id`, `trace_id` or `session_id`. Default: every trace. |
| `sample` | no | Keep N targets (1-1000), the same N for every reviewer, in the same order. |
| `all` | no | Include the items this reviewer has already labelled. |

```bash
curl -s http://localhost:4318/v1/review/queue \
  -d '{"rubric":["correct=pass"],"reviewer":"alice","sample":20}'
# -> 200  {"reviewer":"alice","rubric":[{"name":"correct","scale":{"kind":"pass"},"spec":"correct=pass"}],
#          "population":340,"queued":20,"done":0,
#          "items":[{"target_type":"trace","target_id":"…","name":"chat","model":"gpt-4o-mini",
#                    "input":"…","output":"…","spans":4,"errors":0,"found":true,"labels":{}}, …]}
```

- An item's `labels` are the reviewer's labels so far, as typed (`4` on `1..5`).
- `input` and `output` are cut at 8,000 characters.
- `400`: a rubric, reviewer, sample or query that is not valid, or a query whose rows name no
  target. The message says which.

### POST /v1/review/labels

One reviewer's labels on one target:

```bash
curl -s http://localhost:4318/v1/review/labels \
  -d '{"target_type":"trace","target_id":"…","reviewer":"alice",
       "rubric":["correct=pass","helpful=1..5"],"values":{"correct":0,"helpful":2},
       "comment":"wrong unit"}'
# -> 201  {"ids":["review:trace:…:correct:alice","review:trace:…:helpful:alice"]}
```

- `values` holds 1 or 0 for a pass/fail score, and a whole number in the range for a range.
- Each label is a human score carrying `reviewer`, stored under
  `review:<target>:<name>:<reviewer>`, so posting again replaces it.
- A range label's `num_value` is the fraction of the way up the range (2 on `1..5` is 0.25),
  so it compares with a judge's 0-1 score. `str_value` keeps what was given.

| Status | Meaning |
|---|---|
| `201` | stored; `{"ids":[…]}`. |
| `400` | a value off its scale, a name not in the rubric, no value, or a run as the target. |
| `403` | from a page on another site (above). |
| `500` | `evald: storing the labels failed`. |

## Datasets

The datasets a server keeps under `<data_dir>/datasets/`, the directory MCP `add_to_dataset`
writes to. The console's Sessions view lists them and adds the sessions you pick. A write is the
same as [`evald dataset from-sql --append`](./CONFIG.md#evald-dataset-from-sql) and MCP
`add_to_dataset`: the lines already there are kept byte for byte, the manifest beside the file is
refreshed, and the request is recorded in it as a source of kind `ui`.

A write from a browser page on another site is refused with `403`, as on every route
(see [writes from a page on another site](#evald-http-api-reference), at the top of this page).

### GET /v1/datasets

```bash
curl -s http://localhost:4318/v1/datasets
# -> 200  [{"name":"loops","items":3,"hash":"sha256:…"},{"name":"golden"}]
```

`items` and `hash` come from each dataset's manifest. A dataset written by hand without one is
listed by name only. Each `name` leads back to its own file when it is posted to, so
`golden.jsonl.jsonl` is listed under that whole name rather than as `golden.jsonl`.

### POST /v1/datasets/{name}/items

Add items to `<data_dir>/datasets/<name>.jsonl`, made if it is not there. The body is
`{"items": [...]}`, dataset items as [`eval run`](./CONFIG.md#evald-eval-run) reads them, at
most 10,000. A session item names the session, and `eval run` scores it as it ran:

```bash
curl -s http://localhost:4318/v1/datasets/loops/items \
  -d '{"items":[{"session_id":"sess-42"},{"session_id":"sess-43"}]}'
# -> 201  {"dataset":"loops","path":"datasets/loops.jsonl","added":2,"duplicates":0,"total":2,
#          "hash":"sha256:…"}
```

- An item already in the dataset is left out and counted in `duplicates`: for a session, the same
  session; otherwise the same input and expected output. `"dedupe": false` keeps it.
- `name` is letters, digits, `.`, `_` and `-`, not starting with `.`, so the file stays in that
  directory. One trailing `.jsonl` is dropped, once: `golden` and `golden.jsonl` are the same
  dataset, and `golden.jsonl.jsonl` is another. The reply's `dataset` and `path` name the file
  written.
- Writes to datasets are made one at a time, here and through MCP `add_to_dataset`. A request
  whose client goes away still finishes its write before the next one starts.

| Status | Meaning |
|---|---|
| `201` | added; what the write did. |
| `400` | a name that is not one, no items, more than 10,000, or an item that is not a dataset item (no output, and no span, trace or session to read one from). |
| `403` | from a page on another site (above). |
| `500` | `evald: adding to the dataset failed` (the server log says why). |

## Saved queries

The queries [`evald queries`](./CONFIG.md#evald-queries) keeps under `<data_dir>/queries/`, one
read-only statement per `<name>.sql`. The console's SQL view lists, saves and deletes them here;
`evald query --saved NAME` runs one. Writes are refused from a page on another site, as on every
route.

```bash
curl -s -X PUT http://localhost:4318/v1/queries/by-model \
  -d '{"sql":"SELECT model, COUNT(*) AS n FROM spans GROUP BY model"}'
# -> 201  {"name":"by-model"}          (200 when it replaced a query of that name)
curl -s http://localhost:4318/v1/queries
# -> 200  [{"name":"by-model","sql":"SELECT model, …\n","modified_unix_ms":1794955200000}]
curl -s -X DELETE http://localhost:4318/v1/queries/by-model
# -> 204                               (404 when there is no such query)
```

- `PUT` takes `{"sql": "…"}`: one read-only statement of at most 64 KiB, checked as `POST
  /v1/sql` checks a query. Anything else is `400`, with the reason.
- A name is letters, digits, `.`, `_` and `-`, not starting with `.`. One trailing `.sql` is
  dropped, once: `report` and `report.sql` are the same query, and `report.sql.sql` is another.
  The `PUT` reply and the list name each query so that it leads back to its own file.
- 64 KiB is the file's size, its final newline included, so a query read back saves again.

## Eval runs

The runs [`evald eval run`](./CONFIG.md#evald-eval-run) wrote to this data directory, and one
against another as [`evald eval compare`](./CONFIG.md#evald-eval-compare-run_a-run_b) reports
it, item by item. The console's Evals view reads both. Both are reads.

### GET /v1/eval/runs

```bash
curl -s http://localhost:4318/v1/eval/runs
# -> 200  [{"run_id":"36a4…","name":"support","ts_unix_nano":1794971838775684980,"items":4,
#           "dataset":"./d.jsonl","dataset_hash":"sha256:…","means":{"exact_match":0.75}}, …]
```

Newest first, from each run's manifest, with each evaluator's mean. `?limit=` takes 1 to 500
(50 by default). A run that stopped before it was scored has empty `means`.

### GET /v1/eval/compare

```bash
curl -s 'http://localhost:4318/v1/eval/compare?a=ac64…&b=36a4…'
# -> 200  {"kind":"eval_compare","passed":true,"run_a":"ac64…","run_b":"36a4…",
#          "evaluators":[{"name":"exact_match","a":1.0,"b":0.75,"delta":-0.25,"p_value":0.39,…}],
#          "items":{"exact_match":{"pairs":[{"key":"0000000000000002","a":1.0,"b":0.0,
#            "delta":-1.0,"target":{"type":"span","id":"0000000000000002"}},…],
#            "only_a":0,"only_b":0}}}
```

- The document is the one `eval compare --json` writes, with `items` added. Under `items`, each
  evaluator's items both runs scored, worst change first. `target` is the span, trace or
  session the item is, as each run recorded it when it scored the item. An item keyed by its
  own `id` keeps its span, trace or session; an item with only an `id` has none. A run
  recorded by an earlier build kept no such record: its items' targets come from its per-item
  scores, each of which names its item by dataset index, when the run scored every item. A run
  that skipped an item cannot say which score was which item, and its items have no `target`.
  An evaluator whose items cannot be paired (an item with no key, a key that repeats, a run
  that did not score it) has `{"error": "…"}` instead.
- `a` and `b` take any run in the data directory, not only the ones `GET /v1/eval/runs` lists;
  the console names an older run by its id.
- `b` defaults to the newest run. `a` defaults to the run before it of the same eval, as
  `eval compare previous` finds it.
- `passed` is the verdict of `eval compare --fail-on-regression --significance`, at `alpha`
  (0.05 by default, between 0 and 1) and `tolerance` (0 by default). With `significance=false`,
  any drop past the tolerance fails.

| Status | Meaning |
|---|---|
| `200` | the comparison. |
| `400` | `alpha` or `tolerance` out of range. |
| `404` | no runs yet, a run unknown here or not scored (the reason says which), or no run before `b` to default `a` to. |

## POST /v1/sql

Read-only DataFusion SQL over the store. Registered tables:

- `spans` — a view over the hot tier ∪ the committed cold Parquet blocks, with
  one row per `(trace_id, span_id)` within the hot tier, within a block, and
  across the two (the hot copy wins). So a span sent twice (a client's resend, an
  exporter's retry of a request evald had already taken) counts once, and a query
  misses no span across an in-flight compaction. Copies flushed from two
  different WAL segments sit in two blocks and count twice until a merge puts
  them in one: an hour partition's merge, its day's, or `evald compact`
  ([FORMAT.md § Merged blocks](./FORMAT.md#merged-blocks)). A day of more than
  `--cold-merge-max-spans` spans is more than one block, so copies can stay
  apart there. Deduping across blocks at query time would hold every cold key in
  memory and keep a filter on `start_unix_nano` from reaching the Parquet scan;
  the `GET` reads above do dedupe across blocks. Columns = the flat Parquet schema
  ([`src/store/cold.rs`](../src/store/cold.rs) `schema()`): `trace_id`,
  `span_id`, `name`, `oi_kind`, `model`, `provider`, `prompt_tokens`,
  `completion_tokens`, `total_tokens`, `cost_usd`, `input_value`,
  `output_value`, `session_id`, `user_id`, `service_name`,
  `raw_attributes_json` (JSON string), ….
- `scores` — the score store; `target_id` joins to `spans.span_id`
  (the OTel-native join).
- `span_links` — one row per OTel span link: the span that carries it
  (`trace_id`, `span_id`, `start_unix_nano`), the span it points to
  (`linked_trace_id`, `linked_span_id`) and the link's own attributes
  (`link_attributes_json`). See [Span links](#span-links).
- `metrics` — the metrics store ([`POST /v1/metrics`](#post-v1metrics)): one row per stream
  per closed minute, read from its blocks, with the columns in
  [FORMAT.md § Metrics blocks](./FORMAT.md#metrics-blocks). A minute is here once it closes,
  15 s after it ends. On a format-1 data-dir, or before the first minute closes, it is empty.

### Spans beside the server's state

`metrics.minute_unix` is the minute's start in Unix seconds, so a span's minute is
`CAST(start_unix_nano / 60000000000 AS BIGINT) * 60`. `metrics` has a row per stream, and one
model's metric can be several streams in a minute: two servers serving it, or labels beyond the
model (a GPU's index, a finish reason). So reduce the metric to one row per minute and model
first, then join, and each call is counted once:

```sql
-- calls, their mean latency, and vLLM's KV-cache use, minute by minute
WITH kv AS (
  SELECT minute_unix, model, max(gauge_max) AS kv_cache_max
  FROM metrics
  WHERE name = 'vllm:kv_cache_usage_perc'
  GROUP BY minute_unix, model
)
SELECT kv.minute_unix,
       count(*) AS calls,
       avg((s.end_unix_nano - s.start_unix_nano) / 1000000) AS avg_ms,
       max(kv.kv_cache_max) AS kv_cache_max
FROM spans s JOIN kv
  ON kv.minute_unix = CAST(s.start_unix_nano / 60000000000 AS BIGINT) * 60
 AND kv.model = s.model
GROUP BY kv.minute_unix ORDER BY kv.minute_unix
```

A gauge's minute is `gauge_last`, `gauge_min` and `gauge_max`; a counter's is `sum_delta`, its
increase in the minute; a histogram's is `hist_count`, `hist_sum` and `hist_buckets` against
`hist_bounds`. Reduce each the way it adds up across streams: a gauge by `max` or `avg`, a
counter's `sum_delta` and a histogram's counts by `sum`.

### Latency beside the server's state

Why did p95 spike at 14:00? Put each minute's p95 beside what the server reported in it:

```sql
-- p95 latency by minute and model, beside vLLM's KV-cache peak in that minute, slowest first
WITH lat AS (
  SELECT CAST(start_unix_nano / 60000000000 AS BIGINT) * 60 AS minute_unix, model,
         approx_percentile_cont(0.95) WITHIN GROUP (ORDER BY end_unix_nano - start_unix_nano) / 1e6 AS p95_ms,
         count(*) AS calls
  FROM spans WHERE model IS NOT NULL GROUP BY 1, 2),
kv AS (
  SELECT minute_unix, model, max(gauge_max) AS kv_cache_max
  FROM metrics WHERE name = 'vllm:kv_cache_usage_perc' GROUP BY minute_unix, model)
SELECT lat.minute_unix, lat.model, lat.calls, lat.p95_ms, kv.kv_cache_max
FROM lat JOIN kv ON kv.minute_unix = lat.minute_unix AND kv.model = lat.model
ORDER BY lat.p95_ms DESC
```

`evald latency --server-state` prints the same, and more: each minute's LLM calls by model (over
`--since`, default 24 hours), with exact nearest-rank p50 and p95, beside the peak in that
minute of:

| Column | From |
|---|---|
| `kv cache` | `vllm:kv_cache_usage_perc` (a fraction, shown as a percentage) |
| `running` | `vllm:num_requests_running`, `tgi_batch_current_size`, `llamacpp:requests_processing` |
| `waiting` | `vllm:num_requests_waiting`, `tgi_queue_size`, `llamacpp:requests_deferred` |
| `gpu busy` | each GPU's `DCGM_FI_PROF_GR_ENGINE_UTIL_RATIO` (dcgm-exporter 4.9) or `DCGM_FI_PROF_GR_ENGINE_ACTIVE` (before it): the graphics engine's busy share; else, for a GPU that reports neither, `DCGM_FI_DEV_GPU_UTIL_RATIO`, or `DCGM_FI_DEV_GPU_UTIL` (a percentage) |

The slowest minutes come first, up to `--limit`. A server's columns are the busiest server's
that reports the model in that minute. When none does, a server that labels no model (TGI,
llama.cpp) stands in. `gpu busy` is the busiest GPU's, whatever it serves. Unlike the recipe
above, which takes every span with a model, it counts model calls only (an agent's or a tool's
span is not one) and times them as `evald latency` does, so its p95 can differ from the recipe's.
`--json` adds them as `server_state`:
`minute_unix`, `model`, `calls`, `p50_ms`, `p95_ms`, `kv_cache_max`, `running_max`,
`waiting_max` and `gpu_busy_max`, with fractions from 0 to 1 and `null` where nothing reported.
The metrics come from a Collector's metrics pipeline
([INFERENCE-SERVERS.md § Server state](./INFERENCE-SERVERS.md#server-state)).

### Any attribute is queryable

Every attribute a span carried, under the key it was sent with, is in `raw_attributes_json`.
`attr(raw_attributes_json, 'key')` reads one back: no vendor prefix to adopt, no mapping to
configure, nothing renamed. A string comes back as it is, a number or boolean as its text, an
array or map as its JSON, and an absent key as `NULL`. The same holds for an attribute evald
also promotes to a column (`gen_ai.request.model` is in `model` *and* in `attr(…)`), and for
the hot tier and cold Parquet alike (`tests/any_attribute.rs`):

```sql
SELECT attr(raw_attributes_json, 'acme.tenant.id') AS tenant, count(*) AS calls, sum(cost_usd) AS usd
FROM spans
WHERE CAST(attr(raw_attributes_json, 'app.retry_count') AS BIGINT) > 2
GROUP BY 1 ORDER BY usd DESC
```

A key with a quote in it doubles the quote, as SQL does: `attr(raw_attributes_json, 'it''s')`.

### Span links

An OTel span link joins a span to another that caused it, in the same trace or another, where a
parent is wrong or not enough: a sub-agent or a queued job to the request that started it, a
model call to the provider's own trace (Claude Code links `claude_code.llm_request` to the
Anthropic API's `traceresponse`), a workflow resumed after a wait to the run that paused. n8n
keeps the resumed `workflow.execute` span in the paused one's trace, as its child, and also links
it to the paused span with `n8n.continuation.reason = resume`, so a query can tell a resume from
an ordinary child. Before 0.6 evald dropped links.

evald keeps a span's links with the span, as the attribute `evald.links`: a JSON array of
`{"trace_id", "span_id"}` (hex), in the order sent, with the link's `trace_state` and
`attributes` when it has them. Up to 128 links per span are kept, the OTel SDKs' default limit.
Those past it, those with no valid trace or span id, and those the SDK dropped are counted in
`evald.links.dropped`. Kept as an attribute, the links ride the WAL, the Parquet blocks, merges
and redaction like any other attribute, so the on-disk format is unchanged and an older evald
keeps them through a merge. `evald.` keys are evald's: a span that carries links replaces an
attribute a client sent under that name.

The `span_links` view reads them back, one row per link, from the hot tier and cold Parquet alike
(`tests/span_links.rs`). The link's attributes are JSON, read with `attr()`:

```sql
-- What caused this trace: each link, and the span it points to (NULL when evald never got it).
SELECT l.linked_trace_id, c.name AS cause, attr(l.link_attributes_json, 'n8n.continuation.reason') AS reason
FROM span_links l
LEFT JOIN spans c ON c.trace_id = l.linked_trace_id AND c.span_id = l.linked_span_id
WHERE l.trace_id = '4bf92f3577b34da6a3ce929d0e0e4736'

-- What this span started: the links that point at it.
SELECT s.trace_id, s.name
FROM span_links l
JOIN spans s ON s.trace_id = l.trace_id AND s.span_id = l.span_id
WHERE l.linked_trace_id = '4bf92f3577b34da6a3ce929d0e0e4736' AND l.linked_span_id = '00f067aa0ba902b7'
```

The view skips the spans with no links by a substring test before it parses any JSON, so it costs
one scan of `raw_attributes_json`. `links(raw_attributes_json)`, the function it unnests, is
there for a query of your own. Anything under `evald.links` that is not a list of links (a
client's own attribute of that name) gives no rows rather than an error.

Body: `{"sql": "...", "limit": 1000}` — `limit` caps the **result** (default
1 000, max 100 000; `truncated: true` when the tail was dropped), not the scan.

**Write guard:** only a single read statement is accepted — a `SELECT`/`WITH`
query or a plain `EXPLAIN` (not `EXPLAIN ANALYZE`, which executes). The check is
on the **parsed statement type**, not a leading keyword, so `INSERT`, `COPY TO`,
`CREATE EXTERNAL TABLE`, and `EXPLAIN ANALYZE INSERT …` are all rejected with
`400`. ([`src/sql.rs`](../src/sql.rs) `ensure_read_only` is the canonical guard.)

```bash
curl -s http://localhost:4318/v1/sql \
  -d '{"sql":"SELECT s.model, AVG(sc.num_value) score FROM spans s JOIN scores sc ON sc.target_id = s.span_id GROUP BY s.model"}'
# -> {"columns":["model","score"],"rows":[{"model":"claude-opus-4-8","score":1.0}],
#     "row_count":1,"truncated":false}

curl -s http://localhost:4318/v1/sql -d '{"sql":"INSERT INTO spans VALUES (1)"}'
# -> 400  evald: SQL error: only read queries are allowed — SELECT / WITH, or EXPLAIN (without ANALYZE) over a read query
```

| Status | Meaning |
|---|---|
| `200` | `{columns, rows, row_count, truncated}` — rows are JSON objects keyed by column name. |
| `400` | invalid body, non-read statement, SQL parse/plan/execution error (message included, so the SPA console can show it). |

Note: queries are ad-hoc full scans over the blocks — cheap at laptop scale, but
consider the scan cost before pointing dashboards at a large store
(the measured numbers are in the [README's Performance section](../README.md#performance)).

## GET /v1/traces/{trace_id}/scores

**What did this trace score?** For a multi-span agent trace this is not the same question as
[`GET /v1/scores?trace_id=`](#get-v1scores), which returns only scores stated about the
trace *itself* — so a trace whose every span is scored reads as unscored through it.

```bash
curl -s http://localhost:4318/v1/traces/<trace_id>/scores
# -> [{"name":"faithfulness","value":0.5,"measured":false,"function":"mean","n":2,
#      "contributing_span_ids":["bb","dd"],"data_type":"numeric"}]
```

| Field | Meaning |
|---|---|
| `measured` | `true` when a score of this name is attached to the trace itself — authoritative, returned verbatim. `false` when derived from span scores. |
| `function` | The combining function, absent for a measured score. |
| `n` | How many spans contributed. |
| `contributing_span_ids` | The spans behind a derived value, so it is traceable to its evidence. |
| `data_type` | `numeric` or `boolean`. A boolean rollup stays boolean, so `0.0` from `all` reads as "a step failed" rather than "the mean was zero". Contributors of differing types degrade to `numeric` — a set that is not uniformly boolean has no boolean answer. |

Semantics (full statement in `PLAN.md` §2.4):

- **Measured beats derived.** A score on the trace is never overridden by a computed one.
- **A derived value is labelled**, with its `n` and function. A rolled-up number is an
  inference, not a measurement.
- **Absent stays absent.** A name nothing carries is simply not in the list — never `0`.
- **A scored span is authoritative for its subtree.** For
  `root → {retrieve, synthesize → {llm_1, llm_2}}`, a score on `synthesize` represents its
  children rather than being averaged alongside them.
- **The function is per score name and declared** (`--rollup name=fn`): `mean` (default,
  numeric), `all` (default, boolean), `min`, `max`, `sum`, `any`. Categorical and free-text
  scores are skipped — there is no defensible mean of two category labels.

Rollup is computed at read time, so a score attached later is reflected with no rebuild, and
changing `--rollup` changes the answer for traces already stored.

## GET /metrics

Prometheus metrics, [text exposition format][expfmt] 0.0.4
(`Content-Type: text/plain; version=0.0.4; charset=utf-8`).

[expfmt]: https://prometheus.io/docs/instrumenting/exposition_formats/

```bash
curl -s http://localhost:4318/metrics
# -> # HELP evald_spans_ingested_total Spans durably ACK'd since process start, ...
#    # TYPE evald_spans_ingested_total counter
#    evald_spans_ingested_total 4096
#    ...
```

| Series | Type | Meaning |
|---|---|---|
| `evald_build_info{version}` | gauge | Always `1`; the running version rides the label. |
| `evald_spans_ingested_total` | counter | Spans durably ACK'd, counted at the committing fsync. |
| `evald_spans_shed_total` | counter | Spans shed by durable-backlog backpressure (answered `429`). |
| `evald_hot_spans` | gauge | Un-compacted spans resident in the hot tier. |
| `evald_hot_spans_max` | gauge | Configured hot-tier bound (`0` = unbounded). |
| `evald_ingest_shedding` | gauge | `1` while ingest is shedding. |
| `evald_ingest_channel_capacity` | gauge | In-flight appends before a channel-full shed. |
| `evald_compactions_total` | counter | Background compaction passes completed. |
| `evald_compaction_failures_total` | counter | Background compaction passes that failed. |
| `evald_cold_blocks` | gauge | Committed cold Parquet blocks — the file set a full scan opens. Merging bounds it; unbounded growth here is what ends in `EMFILE` on the read path. |
| `evald_cold_merges_total` | counter | Cold-to-cold merges completed. |
| `evald_cold_blocks_merged_total` | counter | Cold blocks consumed by those merges. |
| `evald_cold_merge_failures_total` | counter | Cold-to-cold merge passes that failed. |
| `evald_wal_bytes` | gauge | Bytes currently held in the write-ahead log. |
| `evald_disk_free_bytes` | gauge | Free bytes at the disk guardrail's last sample. **Omitted** when the guardrail is off or the probe failed — a `0` there would read as "disk full" to every alert built on it. |
| `evald_disk_blocked` | gauge | `1` while ingest is refused because free space is under the floor. |
| `evald_spans_disk_blocked_total` | counter | Spans refused by the disk floor (distinct from `evald_spans_shed_total`). |
| `evald_retention_sweeps_total` | counter | Automatic retention sweeps completed. |
| `evald_retention_blocks_dropped_total` | counter | Cold blocks dropped by automatic retention. |
| `evald_retention_bytes_reclaimed_total` | counter | Bytes reclaimed by automatic retention. |
| `evald_eval_events_ingested_total` | counter | `gen_ai.evaluation.result` events (span events or log records) stored as scores. |
| `evald_eval_events_malformed_total` | counter | `gen_ai.evaluation.result` events dropped as malformed (everything else in the same request is unaffected). |
| `evald_log_records_total{outcome}` | counter | OTLP log records received, by what became of them: `span` or `score` (kept), `folded` (recognised, and covered by another record: an accepted tool decision, an assistant response), `unmapped` (not recognised; dropped under `--logs genai`), `off` (dropped under `--logs off`), `malformed` (an evaluation result too malformed to keep). Every outcome is published from start-up, zeros included. Counted when a request is mapped, so a request the store then refuses is counted again when it is retried. |
| `evald_duplicate_calls_dropped_total` | counter | Spans dropped at ingest as a second copy of a call already stored: the same call sent as a log event and a span, or re-sent. |
| `evald_redactions_total{rule}` | counter | Sensitive values rewritten on ingest, one series per rule. Counts **occurrences in the stored representation**, not distinct values — `input.value` is promoted to `input_value` *and* preserved in `raw_attributes`, so one email in a prompt is rewritten in both copies. Absent entirely when redaction is off. |
| `evald_metric_points_total{outcome}` | counter | OTLP metric data points received ([`POST /v1/metrics`](#post-v1metrics), gRPC `MetricsService`), by what became of them: `accepted` (a resend included), `not_allowed` and `no_value` (dropped by policy, and acknowledged), or refused: `stream_cap`, `source_cap`, `late`, `future`, `unsupported`, `malformed`. Every outcome is published from start-up, zeros included. Absent while the metrics store is off, as are the series below. |
| `evald_metric_streams_today` | gauge | Distinct metric streams opened today (UTC), across sources. Against `--metrics-max-streams` per source, it says how close a server is to its cap. |
| `evald_metric_sources_today` | gauge | Distinct sources that opened a stream today (UTC). |
| `evald_metric_minutes_closed_total` | counter | Minutes closed: checkpointed, and written when they held rows. |
| `evald_metric_blocks_written_total` | counter | Metric blocks written durably under `metrics/`. |
| `evald_metric_rows_written_total` | counter | Rollup rows written: one per stream per minute. |
| `evald_metric_bytes_written_total` | counter | Bytes of metric blocks written. |
| `evald_metric_write_failures_total` | counter | Checkpoint or block writes that failed; each loses its minute. Alert on any increase. |
| `evald_metric_merges_total` | counter | Hour and day blocks written by merging a past period's blocks ([FORMAT.md § Metrics blocks](./FORMAT.md#metrics-blocks)). |
| `evald_metric_merged_blocks_total` | counter | Blocks those merges replaced. |
| `evald_metric_blocks_removed_total{reason}` | counter | Metric blocks removed: `merged` (replaced by a merge, removed at least `--cold-merge-grace-secs` after it) or `retention` (past `--metrics-retention`). |
| `evald_metric_bytes_removed_total{reason}` | counter | Their bytes, by the same reasons. |
| `evald_metric_maintenance_failures_total` | counter | Merges, removals and retention passes that failed. The blocks stay as they were and the next pass, a minute later, tries again; alert on a steady increase. |
| `evald_metric_blocks` | gauge | Metric blocks a query reads, as of the last pass (about one per past day, one per past hour of today, and one per minute of this hour). Absent until the first pass, a minute after start. |

### LLM usage series

Recorded for every **LLM span** (an OpenInference `LLM` kind, a resolved model, or `gen_ai.request.*` /
`gen_ai.response.*` / `gen_ai.usage.*` attributes on a span that is not an agent, chain or tool) at the
same commit point as `evald_spans_ingested_total`, so they cover exactly the spans that were accepted.
Retriever, tool, chain and agent spans are not counted: an agent span names its model and may report the
usage of the whole run, which its model calls already reported. A restart does not re-count spans recovered from the WAL. Turn them off
with `--no-usage-metrics`.

**Labels** on every per-span series: `gen_ai_provider_name`, `gen_ai_request_model`, `service_name`
(`unknown` when a span carries none). Never user or session. Each is capped; a value past its cap is
folded into `other` and counted in `evald_usage_labels_folded_total` (models: `--metrics-model-cap`,
default 100; providers 16; services 32; and at most 2048 label tuples overall).

| Series | Type | Meaning |
|---|---|---|
| `evald_llm_requests_total` | counter | LLM spans accepted. |
| `evald_llm_request_errors_total` | counter | …of which carried an error status. |
| `evald_llm_cost_usd_total` | counter | Sum of `cost_usd` over spans that carry one. **Partial** while `evald_llm_spans_without_cost_total` is rising. |
| `evald_llm_spans_without_cost_total` | counter | Spans with no `cost_usd`: the cost counter understates spend by what these cost. |
| `evald_llm_input_tokens_total` | counter | Input (prompt) tokens as the span reported them; whether that includes cached tokens depends on the instrumentation. |
| `evald_llm_output_tokens_total` | counter | Output (completion) tokens. |
| `evald_llm_cache_read_tokens_total` | counter | Cache-read input tokens. |
| `evald_llm_cache_write_tokens_total` | counter | Cache-write (creation) input tokens. |
| `evald_llm_reasoning_tokens_total` | counter | Reasoning output tokens. |
| `gen_ai_client_operation_duration_seconds` | histogram | Wall time of the span (`end − start`), seconds. Buckets: `0.01 … 81.92` (the OpenTelemetry GenAI advisory boundaries, doubling from 10 ms) plus `163.84`, `327.68` for long generations and reasoning models. |
| `gen_ai_client_operation_time_to_first_chunk_seconds` | histogram | Time to first chunk, seconds, same buckets. **Only series whose spans carried a time-to-first-token attribute appear**; spans without one are never observed and never estimated. Attributes read: `gen_ai.response.time_to_first_chunk` (s), `ai.response.msToFirstChunk`, `ai.stream.msToFirstChunk`, `time_to_first_token_ms` (ms), `gen_ai.latency.time_to_first_token` (s, vLLM's own request span). |
| `evald_eval_score_mean{evaluator}` | gauge | Mean of the most recent numeric scores per evaluator (window below). Run-level aggregates are excluded. Boolean scores read as a pass rate. |
| `evald_eval_score_window_samples{evaluator}` | gauge | Scores currently in that window (at most 1024). |
| `evald_eval_scores_untracked_total` | counter | Numeric scores ignored because 64 evaluator names were already tracked. Present only once that happens. |
| `evald_usage_series` | gauge | Label tuples currently tracked (bounded at 2048). |
| `evald_usage_labels_folded_total` | counter | Spans whose provider, model, service or tool label was folded into `other`. Non-zero means raise `--metrics-model-cap` or run one evald per fleet segment. |
| `evald_tool_calls_total{gen_ai_tool_name,service_name}` | counter | Tool spans accepted. Tool names are capped at 64 and pairs at 512, past which a call counts under `other`. A call traced at two layers (a framework's tool span and the MCP span inside it) counts at each; the session rollup is the exact count. |
| `evald_tool_call_errors_total{gen_ai_tool_name,service_name}` | counter | …of which carried an error status or an `error.type`. The ratio of the two is the tool-error rate. |
| `evald_online_eval_considered_total` | counter | With `--online-eval`: model calls with an output that passed the spec's `only:` filter. With `sample: session`: closed sessions with such a model call. |
| `evald_online_eval_sampled_total{why}` | counter | …of which were picked for judging: `error`, `cost` (`always:`) or `rate`. |
| `evald_online_eval_shed_total` | counter | Picked calls (or sessions) dropped because the judge queue was full, or, with `sample: session`, new sessions dropped because 100,000 were already followed. Ingest never waits; this is the cost of a judge slower than the sample. |
| `evald_online_eval_judged_total{outcome}` | counter | (call or session, judge) pairs handled: `scored`, `failed` (the call failed), `unscorable` (the rail needs a field the call lacks, or the session could not be read back), `budget` (the day's token cap was spent), `paused`. |
| `evald_online_eval_open_sessions` | gauge | With `sample: session`: sessions seen and not yet idle. |
| `evald_online_eval_tokens_total` | counter | Tokens the online judge calls spent. |
| `evald_online_eval_tokens_today` / `evald_online_eval_daily_token_cap` | gauge | Spend so far this UTC day, and the cap. |
| `evald_online_eval_queue_depth` | gauge | Picked calls (or closed sessions) waiting for the judge. |
| `evald_online_eval_colocated` | gauge | `1` once a production model call went to a judge endpoint's own server. |
| `evald_online_eval_paused` | gauge | `1` while judging is paused for slow production calls on that server. |

**How to read them.** Counters are *since process start* and **approximate under exporter retries**: an
OTLP exporter that re-sends a batch it never got an ACK for is counted twice, because the store only
de-duplicates at read time. `POST /v1/sql` over the stored spans is the exact figure. The score gauge is a
per-process rolling mean of the last 1024 scores per evaluator, not a historical average. Series names are
a compatibility surface; they will not be renamed within a minor version.

Total spans and total scores are deliberately **not** exposed here: both need a full scan,
and paying for one on every scrape would make the monitoring endpoint the outage. Query
them through [`POST /v1/sql`](#post-v1sql), where the cost is the caller's choice.

Unlike the probes below, `/metrics` **is** subject to the bearer-token gate when it is
armed — a scrape exposes ingest rates and backlog depth. Prometheus supports that with
`authorization:` / `bearer_token_file:` in `scrape_configs`.

## GET /healthz, GET /readyz

Kubernetes probes. **Both are exempt from the bearer-token gate** — a kubelet sends no
`Authorization` header, and a liveness probe that `401`s is a crash loop. Neither reveals
anything a port scan would not.

| Endpoint | Answers | Responses |
|---|---|---|
| `/healthz` | liveness — is this still a working server? | always `200 ok`. It does **not** consult the store: failing liveness on a slow disk or a wedged compactor would have the kubelet kill a process that still holds a good WAL. |
| `/readyz` | readiness — should traffic come here? | `200 ready`, or `503` once the store's writer task is gone and nothing can be made durable. |

Shedding is **not** a readiness failure: `429 + Retry-After` is the documented backpressure
contract, so a node under load stays ready and keeps applying it rather than being pulled
from rotation exactly when that matters.

```bash
curl -s -o /dev/null -w '%{http_code}\n' http://localhost:4318/healthz   # 200
curl -s -o /dev/null -w '%{http_code}\n' http://localhost:4318/readyz    # 200
```

## POST /mcp

A [Model Context Protocol](https://modelcontextprotocol.io) server, so a coding agent can ask
evald about this store: "which session cost the most today?", "why did the eval regress?". The
Streamable HTTP transport, answering each POST with JSON (no event stream, no session state);
protocol revisions `2025-06-18`, `2025-03-26` and `2024-11-05`. Behind the bearer gate like
every route. A request carrying an `Origin` that is not loopback is refused with `403`, so a
web page cannot drive a local evald through the browser, DNS rebinding included (an `Origin`
that matches the request's `Host` is refused too: under rebinding the browser sends the
attacker's name as both). Agents and CLIs send no `Origin`.

```bash
claude mcp add --transport http evald http://127.0.0.1:4318/mcp
# with the gate armed:   --header "Authorization: Bearer $EVALD_AUTH_TOKEN"
```

| Tool | Answers |
|---|---|
| `sql` | Read-only SQL over `spans`, `scores` and `metrics`, as [`POST /v1/sql`](#post-v1sql). |
| `get_trace` | A trace's spans in start order, with its scores. |
| `list_sessions`, `get_session` | The session rollups above. |
| `cost_report` | `evald cost`: tokens and cost by model, user, session, service or provider, or by `version`, `prompt_version` or `attr:<key>`. |
| `latency_report` | `evald latency`: model-call percentiles by model, provider or service. |
| `compare_runs` | `evald eval compare`: per-evaluator delta between two eval runs, with a t-test where the runs carry statistics: `test` is `paired` (the same items in both runs, with `bootstrap_ci`) or `welch` (with `unpaired_because`). With `by` (`version`, `prompt_version`, `attr:<key>`), `run_a` and `run_b` are two values of that facet and the scores compared are those stored on each value's production traffic ([CONFIG.md](./CONFIG.md#compare-two-versions---by)). |
| `failing_items` | A run's lowest per-item scores (below `below`, default 1), each with the span or trace it scored. |

Results come as JSON text and as `structuredContent`; strings longer than 2,000 characters (a
captured prompt) are cut and say so, so one trace cannot fill the agent's context. A failing
tool returns `isError: true` with the reason. `GET` and `DELETE /mcp` are `405`. For a store no
server holds, `evald mcp --data-dir` serves the same tools on stdio
([CONFIG.md](./CONFIG.md#evald-mcp)).

### Write tools and their scopes

The tools above only read. Each write tool sits behind its own scope, and **none is granted by
default**. `serve --mcp-allow-writes=<scopes>` grants them, comma-separated
([CONFIG.md](./CONFIG.md#evald-serve)). A tool whose scope is not granted is not listed, and a
call to it is refused with JSON-RPC error `-32602`, which names the scope and the flag.

| Tool | Scope | Does |
|---|---|---|
| `add_to_dataset` | `datasets` | Adds items to `<data_dir>/datasets/<dataset>.jsonl` and refreshes its manifest, recording the call as a source of kind `mcp`. The items are the rows of `sql` (mapped as [`evald dataset from-sql`](./CONFIG.md#evald-dataset-from-sql) maps them, with `map` for `--map`, at most 10,000 rows) or the dataset items given in `items`. It adds to an existing dataset unless `create: true`; an item whose input and expected output are already there is left out unless `dedupe: false`. `dataset` is a name of letters, digits, `.`, `_` and `-`, so the file stays in that directory. |
| `add_score` | `scores` | Writes a score (`value`, or a `label`) onto a span, trace or session, as source `api`. |
| `monitor_test` | `monitors` | Replays `rules` (a monitors file's YAML) over the last `since` (default `7d`), as [`evald monitor test`](./MONITORS.md#before-you-enable-a-rule-evald-monitor-test) does: each rule's windows, values and when it would have fired and resolved. At most 5,000 windows across all the rules (`step` makes them coarser). Nothing is sent and no state is written; it is behind a scope because each window is a query on the server. |
| `run_eval` | `evals` | Runs the eval config at `config` as `evald eval run` does, and stores the run. The config, and the dataset it names, must be files under the eval root: the data directory (where `add_to_dataset` writes), or the directory `serve --mcp-eval-root` names. A path outside it, a `..` or a symlink out of it included, is refused before it is read, in the same words whether or not it exists. Returns its `run_id` (for `compare_runs` and `failing_items`), each evaluator's mean, pass rate and threshold, and `passed`. The config's [`budget:`](./CONFIG.md#budgets-and---resume) holds its judge calls: a run that reaches it does not store its scores, and the error names the run id that `evald eval run --resume` continues. |
| *(none)* | `judge-calls` | Lets `run_eval` call its judges' endpoints, which sends the items off the machine. Without it a judge makes no call: each item is answered from the judge cache (as an earlier `eval run` left it), and an item the cache does not hold fails the run, its scores not stored. Needs `evals`. |

`add_score` and `run_eval` write to the store, and `add_to_dataset` writes a file, so they are
not `readOnlyHint`. Granting `evals` lets the agent make evald read eval configs and datasets
under the eval root; granting `judge-calls` lets an agent-written config send them to any
endpoint it names, within the egress policy ([`--offline`, `--egress-allow`](./CONFIG.md#outbound-calls---offline---egress-allow)).

**Every call to a write tool is audited**, refused or not: a span of service `evald.mcp`, named
`mcp <tool>`, whose attributes are `evald.mcp.tool`, `evald.mcp.scope`, `evald.mcp.outcome`
(`ok`, `failed` or `refused`), `evald.mcp.arguments` (cut at 2,000 characters) and, unless it
succeeded, `evald.mcp.error`, with an error status naming the outcome. The same goes to the log
(`mcp: write refused` at warn). Read tools are not audited. The span is written once the call
has ended, best-effort: a store that cannot take it logs a warning, and the call's answer
stands. It passes through `--redact` like any span.

`add_to_dataset` calls on one server run one at a time, so parallel calls to one dataset each
keep their items.

```sql
SELECT start_unix_nano, attr(raw_attributes_json, 'evald.mcp.tool') AS tool,
       attr(raw_attributes_json, 'evald.mcp.outcome') AS outcome
FROM spans WHERE service_name = 'evald.mcp' ORDER BY start_unix_nano DESC
```

| Status | Meaning |
|---|---|
| `200` | The JSON-RPC response (or a batch of them). |
| `202` | The message was a notification or a response: nothing to answer. |
| `400` | The body is not JSON (a JSON-RPC parse error). |
| `403` | A browser `Origin` from another site. |

## Everything else — the embedded SPA

Any `GET` not matched above falls through to the embedded single-page app
(rust-embed: traces, sessions, evals, scores, review, a SQL console and cost) with an
`index.html` fallback for client-side routes. It is registered as the router
**fallback**, so it can never shadow a `/v1/*` API route. Works air-gapped —
all assets are compiled into the binary.

The fallback is for a browser: any other method, and any path under `/v1/`, is
`404 evald: no such endpoint: <METHOD> <path>`. So an OTLP exporter pointed at a
signal evald does not take (`POST /v1/profiles`) sees a failure instead of a `200`
it would read as accepted.

```bash
curl -s -o /dev/null -w '%{http_code} %{content_type}\n' http://localhost:4318/
# -> 200 text/html; charset=utf-8
curl -s -o /dev/null -w '%{http_code}\n' -X POST http://localhost:4318/v1/profiles
# -> 404
```
