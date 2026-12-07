# evald configuration reference

Every knob evald reads, in one place. evald is configured by **CLI flags with
`EVALD_*` environment-variable fallbacks** (flag wins over env, env wins over the
default) plus **one YAML file per eval run** (`evald eval run --config`). There is
no config file for the server. Source of truth: the clap derives in
[`src/main.rs`](../src/main.rs) and the serde structs in
[`src/eval.rs`](../src/eval.rs) / [`src/judge.rs`](../src/judge.rs); regenerate
this file when they change.

## Logging — `RUST_LOG`

The one environment variable that is not `EVALD_*`, because it is the standard Rust
one. It applies to **every** command, takes the full
[`EnvFilter`](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html)
syntax, and writes to **stderr** so stdout stays parseable.

| `RUST_LOG` | What `evald serve` logs on the ingest path |
|---|---|
| *(unset)* → `info` | **The default.** One line per `POST /v1/traces` (`resource_spans`, `spans`), plus startup, compaction, recovery and guardrail lines. |
| `evald=debug` | Adds the **per-span** detail line — dialect, trace/span id, name, `oi_kind`, model, provider, token counts, `cost_usd`, duration, attribute count. For inspecting what an SDK actually sends. |
| `evald::ingest=debug` | The same per-span line, without turning up the rest of the crate. |
| `warn` | Quietest useful setting. What the throughput numbers in the [README's Performance section](../README.md#performance) assume. |

**The per-span line is `debug` on purpose, and it is not free to turn on.** Formatting
and colouring its ~14 fields measured **~38,000 instructions per span, about a third of
the ingest hot path**; end to end on a fsync-bound 4-vCPU VM it still cost **+14% of the
server's CPU per span and −7% throughput**. It is off by default and does not belong on
a loaded server. Turning the default *down* to `warn` buys nothing — the two measured
within 0.5% of each other. See [OPERATIONS.md § Logs](./OPERATIONS.md#logs).

## Outbound calls: `--offline`, `--egress-allow`

Two flags every command takes. The default build has no HTTP client at all, so it makes no
outbound call whatever they say. In the `judge` build they decide what the judge (in `eval run`,
`serve --online-eval`, `judge probe`, `doctor --judge-config`) may call; in the `webhook` build,
a monitor's webhook; in the `objstore` build, an [export to a bucket](#evald-export):

| Flag | Env var | What it does |
|---|---|---|
| `--offline` | `EVALD_OFFLINE` | No outbound connection at all: no HTTP client is built, no name is resolved. A judge that must call out fails with an error naming the flag; one whose scores are all cached still runs. |
| `--egress-allow` | `EVALD_EGRESS_ALLOW` | Only these destinations (repeatable or comma-separated): a host name (matched whole, case-insensitively), an IP address, or a CIDR (`10.0.0.0/8`, `fd00::/8`). A host is resolved when its client is built and admitted by its name or by an address it resolved to; the client is then pinned to that address, so a DNS change cannot move it, and redirects are not followed. `HTTP_PROXY`, `HTTPS_PROXY` and `ALL_PROXY` are ignored: a proxy is a host the list does not name, and it would carry the call anywhere. Anything else is refused before it connects (exit `2`). Without the flag, those proxy variables are honoured, except by a monitor webhook on this machine (`localhost`, a loopback address), which is always reached directly. |

Giving both is refused (`--offline` would make the list meaningless). Every request that goes out
and every one refused is recorded in the **egress ledger** ([`evald egress report`](#evald-egress-report)).

## Exit codes

Every command follows one contract, so a CI step can tell a regression from a broken setup:

| Code | Meaning |
|---|---|
| `0` | Done; every gate passed. |
| `1` | A gate failed: a threshold missed (`eval run`), a regression (`eval compare --fail-on-regression`), a failed suite (`suite run`), a judge that needs recalibration (`eval calibrate --fail-on-divergence`), a failed `doctor` check. |
| `2` | evald could not do what was asked: an invalid flag or address, a missing or malformed config or dataset, a store it cannot open. The message on stderr starts with `Error:`. |

Before 0.4.0, the `2` cases also exited `1`. A script that tests for a non-zero exit is
unaffected.

`evald serve` drains and exits `0` on `SIGTERM` (what `docker stop`, a Kubernetes pod
deletion and systemd send) as it does on Ctrl-C.

## `evald serve`

Runs the OTLP/HTTP receiver + durable store + query/SQL API + embedded SPA.

| Flag | Env var | Type | Default | What it does / when to change it |
|---|---|---|---|---|
| `--otlp-http` | `EVALD_OTLP_HTTP_ADDR` | `host:port` | `127.0.0.1:4318` | Bind address for the whole HTTP surface (OTLP ingest, `/v1/*` API, SPA). Loopback by default — it never listens on the network unasked; binding wider is a deliberate act (see [OPERATIONS.md § Security posture](./OPERATIONS.md#security-posture)). |
| `--otlp-grpc` | `EVALD_OTLP_GRPC_ADDR` | `host:port` | `127.0.0.1:4317` | Bind address for the OTLP/gRPC receiver (traces, logs and metrics, behind the same auth gate). Empty disables gRPC ingest. Loopback by default, like `--otlp-http`. |
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | Directory for all durable state: `wal/`, `blocks/`, `index.redb`, `scores.redb` (layout in [OPERATIONS.md](./OPERATIONS.md#what-the-state-is----data-dir-layout)). Created if absent. |
| `--seal-threshold` | `EVALD_SEAL_THRESHOLD` | int (spans) | `50000` | Seal the active WAL segment after this many spans; sealed segments become eligible for compaction to Parquet. Lower it to get smaller, more frequent Parquet blocks (and a smaller WAL replay on restart); raise it for fewer, larger blocks. |
| `--compact-interval-secs` | `EVALD_COMPACT_INTERVAL_SECS` | int (seconds) | `5` | Background compaction interval. `0` disables background compaction entirely — spans then stay in the WAL + hot tier (reads still see them; the WAL is never truncated). |
| `--cold-merge-threshold` | `EVALD_COLD_MERGE_THRESHOLD` | int (blocks) | `16` | Merge an hour partition's cold blocks once this many of a similar size have accumulated. Every sealed segment becomes a block, so without merging the block count only grows — and the file set a query opens with it. `0` turns merging off on the compactor's tick; `evald compact` still merges on demand. |
| `--cold-merge-max-spans` | `EVALD_COLD_MERGE_MAX_SPANS` | int (spans) | `1000000` | A merged block never exceeds this many spans; a partition with more becomes several blocks. Keeps retention (which drops blocks whole) and merge memory granular. |
| `--cold-merge-days` | `EVALD_COLD_MERGE_DAYS` | bool | `true` | Also collapse each fully-past UTC day into day blocks, so a low-volume store's block count grows per day rather than per hour. |
| `--cold-merge-day-quiet-secs` | `EVALD_COLD_MERGE_DAY_QUIET_SECS` | int (seconds) | `3600` | A closed day collapses only once nothing has been written into it for this long, so a backfill (or a client with a skewed clock) does not have the whole day rewritten on every tick. |
| `--cold-merge-grace-secs` | `EVALD_COLD_MERGE_GRACE_SECS` | int (seconds) | `60` | How long a merge input stays on disk after it leaves the index, so a query that listed it moments before the merge can still read it. Raise it above your slowest query if a long scan ever races a merge. The metrics store's hour and day merges keep their inputs as long. `evald export` and the fleet uploader, which read the store beside a running evald, rely on it too: they take a merge as committed once its inputs are gone, and the grace is what keeps a merge's inputs on disk for the length of one of their scans. Keep it above 0 when either runs; the default is far longer than a scan. |
| `--max-hot-spans` | `EVALD_MAX_HOT_SPANS` | int (spans) | `300000` | Durable-backlog bound: shed ingest (`429 + Retry-After`) once this many un-compacted spans are resident in memory. Everything accepted is already durable in the WAL, so this bounds **memory**, not durability — it stops a lagging compactor from OOMing the process. `0` disables the bound. **Size it against your container limit** — see below. |
| `--blob-offload-bytes` | `EVALD_BLOB_OFFLOAD_BYTES` | int (bytes) | `262144` | Offload a span's input/output payload larger than this to the blob store, leaving a compact `evald-blob:<key>` reference on the span (fetch it with `GET /v1/blobs/{key}`). Keeps a large RAG context or tool output out of the WAL, the Parquet blocks and query responses. `0` keeps payloads inline. |
| `--auth-token` | `EVALD_AUTH_TOKEN` | string (repeatable) | *(none)* | Require `Authorization: Bearer <token>` on **every** request — HTTP (OTLP ingest, `/v1/*`, SPA; `401` on failure) and OTLP/gRPC (`authorization` metadata; `UNAUTHENTICATED` on failure). Each flag occurrence is **one whole token** (a comma is part of the token); repeat it for several accepted tokens (rotation / per-client revocation). `EVALD_AUTH_TOKEN` is a **comma-separated** list, **unioned** with the flag(s) and the file — not overridden. Tokens must be **≥16 printable-ASCII chars** (rejected at boot). **Nothing set — or a present-but-empty value — ⇒ auth OFF** (the default local posture). Arm it before exposing evald on a shared/public network (see [OPERATIONS.md § Security posture](./OPERATIONS.md#security-posture)). Shared-secret gate, **not** TLS. |
| `--rollup` | `EVALD_ROLLUP` | `name=fn` (repeatable, comma-separated) | *(defaults)* | How a score name combines when [`GET /v1/traces/{id}/scores`](./API.md#get-v1tracestrace_idscores) rolls span scores into a trace-level value: `mean` \| `min` \| `max` \| `sum` \| `all` \| `any`. Defaults: `mean` for numeric, `all` for boolean. **A CI gate usually wants `min`** — one bad step in a ten-step agent should fail the trace, and a mean dilutes it. Read-time only: nothing is rewritten, and changing this changes the answer for traces already stored. |
| `--price-table` | `EVALD_PRICE_TABLE` | path | *(built-in table)* | A model price table (the LiteLLM `model_prices_and_context_window.json` shape, or any subset of it) laid over the built-in one; it wins for every model it names. Used at ingest to fill `cost_usd` for spans that carry a model and token counts but no cost of their own. Re-read when the file's modification time changes (a bad edit keeps the previous table); a file that does not parse stops `serve` at start-up. evald makes no network call to update it. Logs a warning when the table is older than 90 days. |
| `--no-usage-metrics` | `EVALD_NO_USAGE_METRICS` | flag | off | Do not record the LLM usage series (cost, tokens, latency, rolling evaluator scores) on `/metrics`. They are on by default: one lock per committed batch and a bounded number of series. evald's own health series are unaffected. See [API.md § LLM usage series](./API.md#llm-usage-series). |
| `--metrics-model-cap` | `EVALD_METRICS_MODEL_CAP` | int | `100` | Distinct model names carried as the `gen_ai_request_model` label before the rest fold into `other` (counted by `evald_usage_labels_folded_total`). Bounds the series count, and so the scrape size (~4–5 KB per series) and the scraper's memory. Providers (16) and services (32) have fixed caps, and there are at most 2048 label tuples. |
| `--logs` | `EVALD_LOGS` | `genai` \| `all` \| `off` | `genai` | What the OTLP logs door (`POST /v1/logs`, gRPC `LogsService`) keeps. `genai`: records evald recognises (`gen_ai.evaluation.result`, Claude Code, Codex CLI and Gemini CLI events) become spans and scores; every other record is acknowledged, counted (`evald_log_records_total{outcome="unmapped"}`) and dropped, so an application's ordinary logs never fill the store. `all`: those are kept too, each as a zero-duration span with its attributes, body and severity, in the record's own trace or, without one, a trace of its own: useful to see what a new tool sends, but it makes evald a log store. `off`: every record is acknowledged and dropped. See [API.md § POST /v1/logs](./API.md#post-v1logs). |
| `--metrics-allow` | `EVALD_METRICS_ALLOW` | name patterns, comma-separated (repeatable) | *(defaults only)* | Metric names the metrics store takes (`POST /v1/metrics`, gRPC `MetricsService`) on top of the defaults: `vllm:*`, `tgi_*`, `llamacpp:*`, `DCGM_FI_*` and `gen_ai.*`. `*` matches any run of characters. Anything else is acknowledged, counted (`evald_metric_points_total{outcome="not_allowed"}`) and dropped, so a Collector that forwards a whole scrape costs nothing. See [API.md § POST /v1/metrics](./API.md#post-v1metrics). |
| `--metrics-max-streams` | `EVALD_METRICS_MAX_STREAMS` | int | `1000` | Distinct streams (a metric name and its labels) one source may open in a UTC day. Points for a stream past it are refused (`stream_cap`), and the exporter is told in OTLP `partial_success`. A vLLM server opens a few hundred. `0` turns the metrics store off: the door then answers that it is off. |
| `--metrics-max-sources` | `EVALD_METRICS_MAX_SOURCES` | int | `256` | Distinct sources (OTLP resources: a scraped server, an SDK process) the metrics store takes in a UTC day; a new one past it is refused (`source_cap`). |
| `--metrics-retention` | `EVALD_METRICS_RETENTION` | window (`30d`/`72h`/`90m`/`3600s`), or `off` | `30d` | Remove metric blocks whose minutes all predate `now − window`, checked every minute; `off` keeps them. Unlike `--retention`, on unless turned off: the metrics are a bounded rollup of the servers' state, read beside recent spans, and about 4 MiB a day for a vLLM server on an 8-GPU node. A block goes whole, so a day block goes once its whole day is past the window ([FORMAT.md § Metrics blocks](./FORMAT.md#metrics-blocks)). |
| `--mcp-allow-writes[=<scopes>]` | `EVALD_MCP_ALLOW_WRITES` | scope list | off | Let MCP clients on [`POST /mcp`](./API.md#post-mcp) use the write tools of these scopes, comma-separated: `datasets` (`add_to_dataset`), `scores` (`add_score`), `monitors` (`monitor_test`), `evals` (`run_eval`) and `judge-calls` (`run_eval` may call its judges; without it they answer from the judge cache only; needs `evals`). Given bare, or the variable set to `true`, it grants `scores`, as the switch did before writes were scoped; `false` grants none. Without it a connected agent can only read. Every write call, refused or not, is audited as an `evald.mcp` span ([API.md](./API.md#write-tools-and-their-scopes)). |
| `--mcp-eval-root` | `EVALD_MCP_EVAL_ROOT` | path | `--data-dir` | The directory MCP's `run_eval` may read eval configs and their datasets from. A path outside it, a symlink out of it included, is refused before it is read. To run a repository's `eval.yaml`, name the repository. |
| `--online-eval` | `EVALD_ONLINE_EVAL` | path | unset | Judge a sample of the model calls (or, with `sample: session`, of the agent sessions) this server ingests, per the spec file ([below](#online-sampled-evals)). Off unless given. Needs `--features judge`; without it `serve` refuses to start (exit `2`). |
| `--monitors` | `EVALD_MONITORS` | path | unset | Evaluate the SQL rules in this file on their schedules, and alert on a breach: a signed Alertmanager-format webhook, once per breach, with state that survives a restart ([MONITORS.md](./MONITORS.md)). Backtest them first with `evald monitor test`. A rule that names a webhook needs `--features webhook`; without one, a breach is recorded and logged. A bad rule, an unset secret or a webhook the egress door refuses stops `serve` at startup (exit `2`). |
| `--export-to` | `EVALD_EXPORT_TO` | URL | unset | Export the cold tier on a schedule, as [`evald export`](#evald-export) does: to `file:///path`, or, with the `objstore` feature, `s3://bucket/prefix` or `gs://bucket/prefix`. The first run is at start; a failed run is logged and the next one tries again. A bucket's requests go through the egress door and into its ledger, which is why a bucket is exported from here. A bad target, a bucket whose credentials or endpoint are missing or wrong, or a bucket in a build without `objstore`, stops `serve` at startup (exit `2`). |
| `--export-every` | `EVALD_EXPORT_EVERY` | seconds | `3600` | How often `--export-to` runs. |
| `--export-grace-secs` | `EVALD_EXPORT_GRACE_SECS` | seconds | `10` | For `--export-to`: a block is exported once it has been stable this long. |
| `--redact` | `EVALD_REDACT` | classes, comma-separated, or `all` (repeatable) | *(none)* | **Redact sensitive values before anything is written.** Classes: `email`, `credit_card` (Luhn-checked), `ssn`, `phone`, `ip`, `api_key`, `jwt`. Applies to prompts (`input_value`), completions (`output_value`) and every string in `raw_attributes` (recursing into nested JSON). **Unset ⇒ no redaction** — the rewrite is irreversible, since the raw value never reaches the WAL, a blob or a Parquet block, so it is always an explicit choice. Not scanned: `user_id`, `session_id`, `service_name`, span name — see [OPERATIONS.md § Redaction](./OPERATIONS.md#redaction). |
| `--redact-action` | `EVALD_REDACT_ACTION` | `redact` \| `hash` \| `drop` | `redact` | `redact` → `[REDACTED:<class>]`. `hash` → `[<class>:<16 hex>]`: unrecoverable, but **equal values hash equally**, so "how many distinct users" stays answerable without the store holding the value. `drop` removes the match entirely. |
| `--redact-custom` | — | `name=regex` (repeatable) | *(none)* | An extra rule, e.g. `employee_id=EMP-[0-9]{6}`. Compiled at startup, so a bad pattern fails the process rather than silently never matching under load. |
| `--retention` | `EVALD_RETENTION` | window (`30d`/`72h`/`90m`/`3600s`) | *(none)* | Automatically drop cold Parquet blocks whose spans **all** predate `now − window`, on a timer. **Unset ⇒ no automatic deletion** — evald never removes data unless asked. A block is dropped whole (index entry first, then `unlink`), so reclamation is `O(unlink)` with no row-by-row delete and no vacuum. `evald retention --dry-run` previews the same sweep. |
| `--retention-interval-secs` | `EVALD_RETENTION_INTERVAL_SECS` | int (seconds) | `3600` | How often the automatic sweep runs. Ignored when `--retention` is unset. |
| `--disk-min-free` | `EVALD_DISK_MIN_FREE` | bytes (`512MiB`, `2g`, or a count) | `256MiB` | **Disk floor.** While the data-dir filesystem has less than this free, ingest is refused with `503 + Retry-After: 30` — a clean refusal *before* a write hits `ENOSPC` mid-segment. `0` disables the floor. Measured as space available to an unprivileged process (`statvfs` `f_bavail`), so the root reserve is not counted as usable. |
| `--disk-warn-free` | `EVALD_DISK_WARN_FREE` | bytes | `1GiB` | Log a warning once free space falls below this, while still accepting ingest — the signal before the floor. `0` disables. Must be **greater than** `--disk-min-free`, or `serve` refuses to start (a warning that can never fire before the floor is worse than none). |
| `--disk-check-interval-secs` | `EVALD_DISK_CHECK_INTERVAL_SECS` | int (seconds) | `10` | How often free space is sampled. `0` disables the guardrail entirely — no probe, no floor. Sampling is on a timer, not per request, so an append pays one relaxed atomic read. The guardrail **fails open**: if free space cannot be read (a non-Unix target, or a failing probe) it never blocks ingest, and says so once in the log. |
| `--auth-token-file` | `EVALD_AUTH_TOKEN_FILE` | path | *(none)* | A file of bearer tokens — one per line; blank lines and `#` comments ignored — unioned with any `--auth-token` values. Keeps secrets out of argv/env; rotate by editing the file. |

### Online sampled evals

`evald serve --online-eval spec.yaml` judges a sample of the live model calls it ingests, with
the same judges and endpoints as an eval config, and writes each result as an ordinary score
on the call's span (`source = eval`, `config_id = 'online'`). Example:
[`examples/eval/online.yaml`](../examples/eval/online.yaml). Source:
[`src/online.rs`](../src/online.rs).

**Ingest never waits on the judge.** The ingest path picks spans (a hash and a few comparisons
per model call) and, once the batch is durable, offers them to a bounded queue without
waiting. A full queue sheds the span and counts it (`evald_online_eval_shed_total`); a slow or
failed judge call is a metric and a log line, never ingest latency or an ingest error. The judge
runs on a thread and runtime of its own, and sees what was stored: redacted, the same as every
other reader. Measured on one 4-CPU machine, 6 interleaved rounds of the same release binary
with the worker off and on (5 % sampled, a judge taking 50 ms a call, so the queue was full and
shedding throughout): 49.6k vs 48.9k spans/s at 32 connections × 10 spans (−1.4 %), 33.8k vs
32.8k at 32 × 100 (−3.0 %, the ranges overlapping). The cost is the sampling and the worker's
score writes sharing the disk with ingest.

Which calls are judged (with the default `sample: span`): model calls (`is a model call`, as `evald cost` counts them) that have
an output, are not evald's own judge calls, and pass `only:`. Of those, every call that errored
and every call over `always.cost_usd_over`, and the rest at `sample_rate`, decided by a hash of
the span id, so a span re-sent by an exporter gets the same answer. Each picked call is judged by
every judge in the spec; a rail that needs a field the call lacks (`expected_output`, `context`)
is counted `unscorable`.

| Key | Type | Default | What it does |
|---|---|---|---|
| `endpoints` | list | `[]` | As in an eval config ([`endpoints:` entries](#endpoints-entries)). The endpoint's `max_in_flight` (default `1`) caps the judge's concurrent calls to it. |
| `judges` | list | *required* | As in an eval config, but each **must** name an `endpoint:`; `provider:` is refused (an online judge has no implicit endpoint). |
| `sample_rate` | float in [0, 1] | `0.01` | Share of the eligible calls judged. |
| `always.errors` | bool | `true` | Judge every call whose span status is an error. |
| `always.cost_usd_over` | float | unset | Judge every call that cost at least this. |
| `only.services`, `only.models` | lists | any | Only calls from these services / with these models. |
| `daily_token_cap` | integer > 0 | *required* | Judge tokens (input + output, as the server reports them, else estimated) one UTC day may spend. Once spent, no new call starts until the next day (`outcome="budget"`). A call already in flight finishes, so the day can end one call over. |
| `queue` | integer > 0 | `256` | Picked calls (or closed sessions) waiting for the judge before new ones are shed. |
| `pause.p95_ms_over` | float | unset | Pause judging while the p95 duration of recent production calls **to the judge's own server** is over this (`outcome="paused"`). |
| `pause.window` | integer ≥ 20 | `200` | How many recent calls that p95 is over. |
| `sample` | `span` or `session` | `span` | What one judgement covers: a model call, or a whole agent session ([below](#judging-sessions-sample-session)). |
| `idle_secs` | integer > 0 | `300` | With `sample: session` only: a session is judged once no span of it has arrived for this long. |

#### Judging sessions (`sample: session`)

With `sample: session` the unit is an agent session (the spans that carry one `session.id`,
across all its traces) instead of a model call. Example:
[`examples/eval/online-sessions.yaml`](../examples/eval/online-sessions.yaml).

- **When.** Ingest notes each session's activity once its batch is stored (a map update per
  span that names one; a batch the store sheds leaves no note, so a session is never closed or
  judged on spans that were not stored). A session is closed once no span of it has arrived
  for `idle_secs`, measured by evald's clock at ingest, and no batch of it is still being
  stored (so its last trace is never left out); the worker checks for idle sessions at a quarter of `idle_secs` (between 50 ms
  and 5 s). Each session is judged **once** per judge: a span that arrives after its session
  was closed does not open it again, and a judge whose score on the session is already stored
  (from before a restart, say) does not judge it again. So set `idle_secs` above the longest
  pause you expect inside one session. A session still open when `serve` stops is followed
  afresh after the restart, from the spans that arrive then, and judged on those traces.
- **Which.** A session is a candidate when one of its model calls passes `only:`. Of those:
  every session in which such a model call errored (`always.errors`; a failed tool call does not
  count, as tool failures are what the trajectory evaluators gate on), every session whose model
  calls cost at least `always.cost_usd_over` in all, and the rest at `sample_rate`, by a hash of
  the session id.
- **What the judge sees.** The session read back from the store, as `eval run` reads a session
  item ([Sessions and traces as items](#sessions-and-traces-as-items)): its first prompt as the
  input, its last model call's answer as the output, and its tool calls for `goal_completion`
  and `tool_selection`. Those two rails need `sample: session`; a span rail such as
  `answer_relevancy` scores the session's final answer against its first prompt. A
  `categorical` judge labels the session from its steps, as `eval run` does
  ([Labelling failures](#labelling-failures-categorical)), and stores the label as
  `str_value`; a reply naming none of its categories stores nothing and counts as failed.
- **Where the score goes.** On the session (`target_type = 'session'`, `config_id = 'online'`);
  the judge's own call names it in `evald.judge.target_session_id`.
- **Bounds.** Session ids come from clients, so what evald holds for them is capped: at most
  100,000 sessions followed at once (a new session past that is shed, counted in
  `evald_online_eval_shed_total`, and never judged); a session id over 256 bytes is not
  followed (logged once); and at most 500,000 trace ids across all open sessions, 1,000 per
  session. A session past either trace limit is read back through the traces remembered, each
  up to 20,000 spans. `evald_online_eval_open_sessions` is the number followed now.

```bash
evald query "SELECT target_id AS session, name, num_value, comment FROM scores
             WHERE config_id = 'online' AND target_type = 'session' ORDER BY num_value"
```

**When the judge shares production's server.** A model call evald ingests that went to a judge
endpoint's own host and port (its `server.address` / `server.port`) means the judge competes
with production for the same GPU. evald logs that once and sets `evald_online_eval_colocated` to
`1`. Use a separate endpoint; or set `pause:` so judging stops while those calls are slow (it
needs at least 20 of them in the window before it pauses).

What a judged call leaves behind: the score on the span, and the judge's own call as an
`evald.judge` span (one trace per UTC day, `evald.judge.target_span_id` naming the span it
judged), so the judge's spend is in `evald cost --by service`. The scores are advisory: nothing
gates on them. Before trusting one judge's online scores, measure it: `evald judge probe`, and
`eval calibrate` against human labels and over repeat runs ([`eval calibrate`](#evald-eval-calibrate)).

```bash
evald query "SELECT s.model, AVG(sc.num_value) AS relevancy, COUNT(*) AS judged
             FROM scores sc JOIN spans s ON s.span_id = sc.target_id
             WHERE sc.config_id = 'online' GROUP BY s.model"
```

Its series on `/metrics` are listed in [API.md § `/metrics`](./API.md#get-metrics).

Fixed (not flag-exposed) server limits, from [`src/ingest.rs`](../src/ingest.rs)
and `StoreConfig::default()` in [`src/store/mod.rs`](../src/store/mod.rs):

| Constant | Value | Effect |
|---|---|---|
| request body cap | 16 MiB **decompressed** | `POST /v1/traces` bodies larger than this → `413` (the cap is applied after gzip inflation, so a decompression bomb is stopped). |
| ingest channel depth | 1024 batches | When the bounded ingest channel is full, requests are shed with `429 + Retry-After: 1` — never a silent drop. |
| `GET /v1/spans` / `GET /v1/scores` limit | default 100, max 10 000 | `?limit=` is clamped into `[1, 10000]`. |
| `POST /v1/sql` row cap | default 1 000, max 100 000 | `limit` in the request body is clamped; the *result* is capped (`truncated: true`), not the scan. |

### Sizing the hot tier

Un-compacted spans live in memory until the compactor writes them to Parquet, so the hot
tier's size is **ingest rate × `--compact-interval-secs`**, capped by `--max-hot-spans`.
Measured at roughly **1.9 KiB resident per span** for an LLM span with a 1 KiB
prompt/completion payload (`HOT_TIER_DECISION.md` §3 — reproduce with
`cargo test --release --test hot_tier_bounds -- --ignored --nocapture`; scale it by your own
payload size, which dominates):

| sustained ingest | hot tier after one 5 s interval | resident |
|---|---|---|
| 1,000 spans/s | 5,000 spans | ~10 MiB |
| 10,000 spans/s | 50,000 spans | ~93 MiB |
| 50,000 spans/s | 250,000 spans | ~460 MiB |

At ordinary rates this is small. The number to size is the **bound**.

The tier alone is not what to size against — compaction and reads have transients of their
own, and they land at the same time on a busy node. Measured peak for the **whole process**
across a full cycle (tier filled, a bounded read, compaction, a cold merge, a SQL aggregate),
at a 1 KiB payload, plus ~114 MiB for a real `serve` process:

| `--max-hot-spans` | spans resident | process peak | vs a 1 GiB limit |
|---|---|---|---|
| 200,000 | 375 MiB | ~668 MiB | 65% |
| 250,000 | 467 MiB | ~760 MiB | 74% |
| **300,000** (default) | **560 MiB** | **~852 MiB** | **83%** |
| 350,000 | 652 MiB | ~945 MiB | 92% |
| 500,000 | 929 MiB | ~1,222 MiB | over |

The default leaves the **1 GiB limit** in the shipped k3s and Helm manifests a margin of
roughly 172 MiB for a query heavier than the one measured. Drop to 250,000 if you would
rather trade ingest backlog for query headroom; go above 300,000 only alongside a larger
memory limit, since 350,000 already reaches 92%.

Three things make up that peak, and they scale differently:

- **The spans**, ~1.9 KiB each at a 1 KiB payload. Scales with `--max-hot-spans`.
- **The read path's hot/cold dedup set**, ~0.07 KiB per resident span. Also scales with the
  bound. A read keys every resident span to decide what a cold block may contribute; the key
  is the ids decoded back to bytes, which is exact and needs no heap.
- **Compaction**, ~155 MiB: one sealed segment cloned plus the Arrow batch built from it.
  This scales with `--seal-threshold`, *not* with the bound, so lowering the seal threshold
  is the way to shrink it.

To set your own: take your p99 span size (the prompt and completion dominate — offloaded
payloads above `--blob-offload-bytes` do not count, they live on disk), budget ~2 KiB per
span at the bound for spans plus dedup, add compaction's ~155 MiB and the process's ~114 MiB,
then leave margin for queries. Going the other way is just as valid: pick the bound from the
limit you already have.

One read is still unbounded by nature: `GET /v1/traces/{id}` and anything that counts the
whole store materialise every matching span. A single trace is small, so this matters only
if you ask for all of a very large store at once.

Watch `evald_hot_spans` against `evald_hot_spans_max`, and `evald_ingest_shedding` for when
the bound is actually biting. Sustained shedding with a healthy compactor means the bound is
too low for your rate; raise it **and** the memory limit together.

Lowering `--compact-interval-secs` shrinks the window directly and costs more, smaller
Parquet blocks — which cold-to-cold merging then collapses, so it is a cheaper knob than it
used to be.

## `evald eval init`

Starts an eval from stored traces: writes `dataset.jsonl` (with its
[manifest](#dataset-versions)) and an `eval.yaml` beside it, into `--dir`. It refuses to
overwrite either. Give it the query that finds the calls that went wrong, then run the config it
wrote:

```bash
evald eval init --dir evals/refunds \
  --from-sql "SELECT trace_id, span_id, input_value, output_value, model FROM spans
              WHERE status_code = 2 AND service_name = 'support-bot'"
evald eval run --config evals/refunds/eval.yaml
```

The config's first line names its [JSON Schema](#editor-support-the-json-schema), so an editor
checks and completes it from the start. It gates on `non_empty` (every answer says something),
adds `exact_match` and `levenshtein` (reported, not gated) when items carry an
`expected_output`, and lists the other evaluators and a judge as comments to fill in.

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--from-sql` | — | SQL | one of the two | Make the dataset from this query, as [`dataset from-sql`](#evald-dataset-from-sql) does. |
| `--from-spans` | — | flag | one of the two | Make it from stored spans with a captured answer, as [`dataset from-spans`](#evald-dataset-from-spans) does. |
| `--map` | — | `field=column,…` | by name | With `--from-sql`: which column fills which field. |
| `--trace-id`, `--model` | — | string | all | With `--from-spans`: only this trace's, or this model's, calls. |
| `--limit` | — | int | `1000` | Most rows, or spans, to read. |
| `--dedupe` | — | flag | off | Leave out an item whose input and expected output an earlier one has. |
| `--dir` | — | path | `.` | Where to write `eval.yaml` and `dataset.jsonl`. |
| `--name` | — | string | the directory's name | The eval's `name:`. |
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | The traces to start from. |

## `evald eval run`

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--config` | — | path | `eval.yaml` | The eval YAML (below). |
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | Where per-item + aggregate Scores are persisted (and the judge cache lives). Must **not** be a data-dir a live `evald serve` holds open — the redb lock is exclusive (see [OPERATIONS.md](./OPERATIONS.md#troubleshooting)). |
| `--estimate` | — | flag | off | Preview the judge token usage + cost for this config **without any network call**, then exit: each call priced by evald's price table, as the [budget](#budgets-and---resume) counts it, and whether the run fits its budget. Tier-1 evaluators are zero-cost, so with no `judges:` it just says so. |
| `--junit` | — | path | — | Also write a [JUnit XML report](#junit-xml-reports) here: one test case per evaluator, failing when its threshold is missed. |
| `--no-cache` | — | flag | off | Judge every item again instead of serving cached judge scores (new scores still replace the cached ones). A repeat run, for `eval calibrate --runs` to measure the judge's stability over. |
| `--report-json` | — | path | — | Also write the run as a [versioned JSON report](#json-reports) (`evald.report/v1`), for a pipeline to read. |
| `--report-markdown` | — | path | — | Also write the same report as [Markdown](#markdown-reports): the body of a PR comment or a job summary. |
| `--max-calls` | — | int | the config's `budget.max_calls` | The most judge calls the run may make ([budgets](#budgets-and---resume)). |
| `--max-cost-usd` | — | USD | the config's `budget.max_cost_usd` | The most the run's judge calls may cost, priced by evald's price table. |
| `--resume` | — | run id | — | Continue a run its budget stopped or a failed judge call ended ([below](#budgets-and---resume)). Not with `--no-cache` or `--estimate`. |
| `--price-table` | `EVALD_PRICE_TABLE` | path | built in | A model price table laid over the built-in one, as [`evald cost --price-table`](#evald-cost): what the budget and `--estimate` price judge calls by. |

Besides the per-item scores (on the item's span or trace, when it names one) and each
evaluator's aggregate, a run stores every scored item's value under the item's key (its `id`,
else its `span_id`, else its `trace_id`) as one score per evaluator, `evald.run.items`, on the
run. That is what `eval compare` pairs and `eval calibrate --runs` matches. Give dataset items an
`id` to get both.

The run's manifest records the dataset's hash and its **test cases' hash**
([dataset versions](#dataset-versions)), which `eval compare` checks. A dataset whose
manifest no longer matches its items (edited by hand since) runs as it is, with a warning.

Exit code: `0` when every configured threshold is met, `1` on a threshold
regression — the CI gate — and `2` when the run could not happen ([exit codes](#exit-codes)),
its budget stopped it, or a judge call failed.

### Budgets and `--resume`

A run's judge calls can be capped: `budget:` in the eval YAML, or `--max-calls` and
`--max-cost-usd`, each of which replaces the config's limit. A budget is checked as the config
loads: a cap that is not a finite amount of at least `0` is an error before anything is called.

```yaml
budget:
  max_calls: 500       # judge calls, over every judge; a cached score is not a call
  max_cost_usd: 2.00   # what they may cost, priced by evald's price table
```

- **Before each call**, the run holds the call's estimated cost (its prompt at ~4 characters a
  token, and 32 output tokens, or 64 a criterion for a rubric). It sends the call only if what it has spent, plus what its calls
  in flight hold, plus this call, stays within the budget. When the reply comes back, the hold
  becomes the call's price from the tokens the server reported. So a run never sends a call
  that its estimate says would pass the cap. A reply much longer than 32 tokens can still take
  the total past the cap by the difference.
- **Prices** come from evald's price table, the one [`evald cost`](#evald-cost) reads: the
  model that answered, or else the model the judge asked for. So a run's spend and its
  `evald.judge` spans' cost agree. `max_cost_usd` is refused before any call when a judge's
  model has no price (a team's own server, say): give it one with `--price-table`, or cap the
  run with `max_calls`.
- **A call's retries are part of the call.** A call that failed counts as a call, with no
  cost. Its request is in the egress ledger; only an answered call is an `evald.judge` span.
- **An [`evald replay`](#evald-replay)'s judges** are held to the config's budget too. When they
  stop, the replay's own calls are still recorded (its spans and egress), but a replay is not
  resumed: `--out` writes its candidates, which `eval run` can judge.

**When the budget is reached**, no further call is sent and the calls in flight are awaited.
The run then exits `2`, as it does when a judge call fails. Either way, a run that stops
**does not store its scores**, only a stop record: a gate on part of the dataset would
mislead. Its stderr says what it did and how to go on:

```text
Error: eval run 2e4788f4-… stopped at its budget: judge_toxicity scored 2 of 5 item(s); 2 judge
call(s), $0.0920 spent. Its scores were not stored; `evald eval run --config eval.yaml --resume
2e4788f4-…` continues it, with a higher budget (--max-calls / --max-cost-usd)

Caused by:
    the budget's max_calls (2) is reached
```

What the run did is kept:

- **Its calls** are `evald.judge` spans and requests in the [egress ledger](#evald-egress-report).
  So what it cost shows in `evald cost`, and where it sent data shows in `evald egress report`.
- **Each score a judge got** is in the judge cache.
- **A stop record**, a text score `evald.run.stop` on the run (id `<run_id>:stop:<n>`, its `n`th
  stop), holds:
  - `status`: `stopped` for the budget, `failed` for a judge call;
  - `reason`;
  - `budget` (the one the run is held to) and `spent`: calls, `cost_usd` and `unpriced_calls`,
    over the run so far;
  - `judges[]`, for each judge:
    - `judged`, the items it scored, by index in the dataset (`0-41,45`);
    - `kept`, for each of those: a fingerprint of the answer, or `-` for a reply that held no
      score;
    - its calls;
  - the config and the dataset, the dataset's hash, and whether it was a `--no-cache` run.

```bash
evald query "SELECT target_id, str_value FROM scores WHERE name = 'evald.run.stop'"
```

**`--resume <run_id>`** runs it again under the same id:

- **What it scored is restored, and only the rest is called.**
  - An answer is served from the judge cache while the entry is still that answer (its
    fingerprint matches). An answer another run wrote over it since is never taken for this
    run's: that item is asked again.
  - A reply that held no score is restored as the failed `0.0` it scored, not asked again, so
    the resumed run scores what the run would have scored had it not stopped.
- **The budget is the run's, across its resumes.**
  - A resumed run keeps the budget it stopped under (from its config or from the flags it was
    started with), counting on from what it spent.
  - `--max-calls` and `--max-cost-usd` replace a limit. The config's `budget:` is read for a new
    run only.
  - So a run that stopped at its budget continues only with a higher one, and one that failed
    continues within the same.
- **A `--no-cache` run resumes as one.** Items it had not reached are called afresh, and its own
  answers are restored by fingerprint, never an earlier or later run's. So `eval calibrate
  --runs` still measures fresh calls.
- A resume is refused when:
  - the run finished;
  - it never stopped;
  - the config is another eval (`name`);
  - the dataset's items, or their order, changed since it stopped (the record names items by
    their place);
  - it was an [`evald replay`](#evald-replay) run.
- A resumed run that finishes writes its manifest as any run does, with three more fields:
  - `budget`;
  - `spent`, over all its segments;
  - `stops`: each time it stopped, with the reason.
- Its `evald.judge` spans carry on the numbering of the calls made before the stop, so each
  call is one span in the run's trace.

`eval compare` on a run that stopped says so, and how to resume it, rather than "no aggregate
scores found".

## `evald eval compare <run_a> <run_b>`

`run_a` may be `previous`: the newest run of the same eval (its `name`) stored in `--data-dir`
before run B. That is what a CI job that caches its data directory between builds compares
against, with no run id to carry over. When there is no earlier run of that eval (its first
build, an empty cache), there is nothing to compare: it says so and exits `0`. Every report asked for
says so too: `--report-json` writes `{"passed": true, "skipped": …}`, `--report-markdown` opens with
"⚠️ skipped, nothing to compare with", and `--junit` holds one skipped case.

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | Where the two runs' aggregate Scores are read from. |
| `--fail-on-regression` | — | flag | off | Exit non-zero when any shared evaluator dropped (B below A) beyond `--tolerance`. |
| `--tolerance` | — | float ≥ 0 | `0.0` | How far an evaluator may drop before it counts as a regression. Negative / non-finite values are rejected at parse time. |
| `--significance` | — | flag | off | Gate only on *statistically significant* regressions: a drop fails the build only when the t-test shows the `(1 − alpha)` CI on the delta excludes 0. A regression that **cannot** be tested (a run persisted without stats, n < 2, or every item moved by exactly the same amount) still gates — it is not forgiven. |
| `--alpha` | — | float in (0, 1) | `0.05` | Significance level for `--significance` and the printed CI (`0.05` → 95 % CI). |
| `--junit` | — | path | — | Also write a [JUnit XML report](#junit-xml-reports): one test case per evaluator delta, failing exactly when the gate above fails. |
| `--non-inferior` | — | flag | off | Gate on [non-inferiority](#non-inferiority---non-inferior---margin): exit `1` unless every shared evaluator is shown no worse in run B than in run A by more than `--margin`. Needs `--margin`. |
| `--margin` | — | float > 0 | *required with `--non-inferior`* | The largest drop (on the evaluator's own 0–1 scale) you accept as "no worse". Never defaulted. |
| `--price-table` | `EVALD_PRICE_TABLE` | path | — | Price both runs' replays at this table's base rates (over the built-in one), from their recorded tokens. |
| `--report-json` | — | path | — | Also write the comparison as a [versioned JSON report](#json-reports): every delta, test, verdict and gate. |
| `--report-markdown` | — | path | — | Also write the same report as [Markdown](#markdown-reports): the body of a PR comment or a job summary. |
| `--same-dataset` | — | flag | off | Exit `1` when the runs were scored on different test cases (below). Without it, that is a warning. |
| `--by` | — | `version` \| `prompt_version` \| `attr:<key>` | *(two runs)* | Compare **production traffic** instead of two eval runs: `<run_a>` and `<run_b>` are two values of the facet, and the scores compared are those stored on each value's spans, traces and sessions ([below](#compare-two-versions---by)). Not with `--non-inferior` or `--same-dataset`; `--price-table` does nothing with it (no call is replayed to price). |
| `--json` | — | flag | off | Print the comparison as JSON instead of the table: the same `evald.report/v1` document `--report-json` writes. The exit code is unchanged, and why a gate fails goes to stderr, so stdout is one JSON document. |

Which t-test: when both runs scored exactly the same items (by item key, above), the **paired**
test on the per-item differences, with a percentile bootstrap interval (2,000 resamples, a fixed
seed, so the same runs print the same interval) as a check that does not assume normal scores.
Pairing removes the items' own spread from the noise, so a drop on the same items is seen that
an unpaired test would call noise. Otherwise **Welch's** two-sample test on the runs' statistics,
and the line under the table says why the runs could not be paired (items without an `id`, a
different item set, repeated ids, or a run written before per-item values were recorded):

```text
evaluator          run_a     run_b     delta  change  p-value            95% CI Δ verdict
exact_match        0.500     0.375    -0.125  DOWN     0.0234     [-0.232,-0.018]  signif

  exact_match    paired t on 40 items scored in both runs; bootstrap 95% CI [-0.250,-0.025]
```

The same scores without item ids: `Welch (unpaired): 40 item(s) have no id`, p = 0.27, noise.

**When the judge changed.** A judge's scores move when its weights do, so a drop between two
runs can be the judge's rather than the system's. `eval compare` reads both runs' manifests
([below](#which-weights-answered)) and, for each judge in both, names what differs: its
`weights` (the digest where the server gave one, else the model id it listed), `quantization`,
the `model` name it asked for, its `base_url`, or the `judge_version` of evald's judge prompts.
Here the same Ollama tag was pulled again over new weights between the runs:

```text
evaluator          run_a     run_b     delta  change
judge_toxicity     0.900     0.600    -0.300  DOWN

warning: a judge changed between the runs, so its deltas are the judge's as much as the system's:
  judge_toxicity weights       sha256:aaaaaaaaaaaa… -> sha256:bbbbbbbbbbbb…

REGRESSION — 1 evaluator(s) dropped > 0.000 from run A to run B.
```

The warning does not change the gate: a regression still fails `--fail-on-regression`, because
which side moved is for you to decide (rerun run A's judge on the new weights, or pin the
digest). Runs written before 0.5 have no provenance in their manifest; runs with no manifest
are compared without the check. The MCP `compare_runs` tool returns the same list as
`judge_changes`.

**When the test cases changed.** Two runs of different systems score different outputs, and
that is the comparison. Two runs on different *test cases* (an item added, a question reworded,
an expected answer fixed) mix a change in the system with a change in the data. Each run's
manifest records its test cases' hash: each item's key, input, expected output and context,
not its output or metadata ([dataset versions](#dataset-versions)). When the two differ,
`eval compare` says so under the table, and `--same-dataset` makes it fail the gate:

```text
warning: the runs were scored on different test cases, so their deltas mix a change in the system with a change in the data:
  a: evals/refunds/dataset.jsonl (2 item(s), cases sha256:a8e13fb5be18…)
  b: evals/refunds/dataset.jsonl (3 item(s), cases sha256:46dface6f966…)
  `evald dataset diff` lists the items that differ.
```

The JSON report and the MCP `compare_runs` tool carry it as `dataset_change`. Runs written
before 0.6 record no hash and are compared without the check.

### Compare two versions: `--by`

An eval run asks how a version does on a dataset. `--by` asks how it did on the traffic it
served: the scores your online evals, human labels and API calls stored on each version's spans,
version against version, with no SDK and no prompt registry.

```sh
evald eval compare --by version 1.4.0 1.5.0 --fail-on-regression --significance
evald eval compare --by prompt_version p3 p4
evald eval compare --by attr:deploy.ring canary stable
```

- **`version`** is the app's `service.version`: the OTel resource attribute the SDKs read from
  `OTEL_RESOURCE_ATTRIBUTES` (`service.version=1.5.0`) or a `Resource` set in code ([INSTRUMENTATION.md](./INSTRUMENTATION.md#versions-cost-and-quality-per-release)).
  **`prompt_version`** is `gen_ai.prompt.version`, else OpenInference's
  `llm.prompt_template.version`. **`attr:<key>`** is any attribute.
- **What is compared:** every numeric score stored on a span, trace or session. A span's score
  takes its span's value. A trace's or session's takes the one value its spans carry, and is left
  out when they carry two (a trace that crossed a deploy). An eval run's item scores are left
  out, though they attach to their items' spans: a run is compared with a run.
- **Spans ingested before 0.6** carry no `service.version`: evald kept only `service.name` from
  the resource then, and nothing backfills it. They are on neither side of `--by version`.
- **The test:** the two sides are different traffic, so each evaluator gets **Welch's** test on
  its scores, `n` per side in the table. A side with one score has no test.
- The gates (`--fail-on-regression`, `--tolerance`, `--significance`) and the reports
  (`--json`, `--report-json`, `--report-markdown`, `--junit`) work as for two runs, and the JSON
  report names the facet in `by`. `--non-inferior` and `--same-dataset` need two runs of the
  same items, and are refused. `--price-table` does nothing here: no call is replayed to price.
- A value no scored traffic ran is an error that says how many spans carry it.

```text
evald eval compare
A: version = 1.4.0 (its production scores)
B: version = 1.5.0
evaluator          run_a     run_b     delta  change  p-value            95% CI Δ verdict
helpfulness        0.850     0.450    -0.400  DOWN     0.0006     [-0.513,-0.287]  signif
resolved           1.000     0.000    -1.000  DOWN          -                   -     n/a
user_feedback      1.000     0.500    -0.500  DOWN     0.5000     [-6.853,+5.853]   noise

  helpfulness    Welch (unpaired): each version is different traffic: no item is on both sides
  …
```

That is `tests/version_facet.rs`' store: three scored calls a side for `helpfulness`, two
scored traces a side for `user_feedback`, one scored session a side for `resolved`.

The MCP `compare_runs` tool takes the same `by`.

### Non-inferiority: `--non-inferior --margin`

"No significant difference" is absence of evidence, and a small dataset gives it for free. The
question a migration asks is different: **is B no worse than A by more than δ?** With
`--non-inferior --margin δ`, `eval compare` answers it with a one-sided paired test on the items
both runs scored (`H0: mean(b − a) ≤ −δ`), at level `--alpha`:

- **non-inferior**: the one-sided `(1 − alpha)` lower bound on the mean difference is above `−δ`;
- **inferior**: even the upper bound is below `−δ`, so B is shown worse by more than δ;
- **inconclusive**: neither, and the gate fails. More items narrow the bounds; a wider margin is
  a decision you would have to defend.

`--alpha 0.05` gives a one-sided 95 % bound; `--alpha 0.025` matches the convention of reading the
lower end of a two-sided 95 % interval. The margin is on the evaluator's own scale (a pass/fail
evaluator: `0.02` is two items in a hundred) and has no default: what loss is acceptable is yours
to decide. Every evaluator in both runs gets a verdict over all its paired items, which is what
gates, and one per **slice**: the value of each item `metadata` key the run recorded
([`slice_by:`](#top-level), by default `language`, `route` and `task`). Slices are reported, not
gated. A slice that matters on its own (one language you serve) is gated by giving it a dataset of
its own. The runs must have scored the same items, by item `id`, or the row says why not.

Two replays of 200 items (`evald replay`, below), an exact-match evaluator: B got two `ms`
items wrong. The paired t-test calls that noise; at a 0.02 margin it is not shown non-inferior:

```text
evaluator          run_a     run_b     delta  change  p-value            95% CI Δ verdict
exact_match        1.000     0.990    -0.010  DOWN     0.1578     [-0.024,+0.004]   noise

  exact_match    paired t on 200 items scored in both runs; bootstrap 95% CI [-0.025,+0.000]

replay         run_a                          run_b                          delta
endpoint       hosted (gpt-4o-mini)           gpu-box (qwen2.5:7b)
jurisdiction   US                             MY
calls          200                            200
tokens in/out  4000 / 400                     5000 / 400
cost           $0.0008                        $0.0003                        -0.0005 $
latency p50    33 ms                          15 ms                          -18 ms
latency p95    35 ms                          17 ms                          -18 ms

non-inferiority: is run B no worse than run A by more than 0.02? (paired, one-sided 95% lower bound)
evaluator              slice                 pairs    mean Δ  lower bound  verdict
exact_match            all                     200    -0.010      -0.0217  inconclusive
exact_match            language=en             120    +0.000      +0.0000  non-inferior
exact_match            language=ms              80    -0.025      -0.0542  inconclusive
NOT SHOWN NON-INFERIOR — exact_match (inconclusive). Inconclusive is not a pass: more items, or a wider margin you can defend, decide it.
```

The `replay` block appears when either run was an `evald replay`: where each ran (endpoint,
model, the endpoint's `jurisdiction:` label), its tokens, its cost at the price table's rates
(`unpriced` for a model the table does not know: give a self-hosted one its GPU rate in a
`--price-table` entry, as [`evald cost gpu-rate`](#evald-cost-gpu-rate) prints it, and
`eval compare --price-table` prices both replays from their recorded tokens at its rates), and
its latency. A JUnit report (`--junit`) gets one `non-inferior: <evaluator>` case per evaluator,
failing as the gate does; the MCP `compare_runs` tool takes a `margin` and returns the same
verdicts. A walk-through of the whole gate: [MIGRATING.md](./MIGRATING.md).

Exit code: `0`, or `1` when `--fail-on-regression` is set and the (raw or
significance-mode) gate trips, or `--non-inferior` is set and an evaluator is not shown
non-inferior, or `2` when the comparison could not run.

## `evald replay`

Sends an eval config's dataset prompts to another endpoint and scores the answers with the
config's own evaluators and judges, as a run of its own: the candidate run of a migration gate
(`--features judge`). Each item's `input` is the user message, sent at temperature 0 with a
fixed seed and no system message or response format; each item needs an `id` (to pair with the
baseline run) and an `input`, and a dataset where one does not is refused before any call. The
calls go through the [egress door](#outbound-calls---offline---egress-allow) as purpose `replay`,
up to the endpoint's `max_in_flight` at once with its `retries`, and each is stored as a model
call span (`service.name = evald.replay`, the prompt and answer as `input.value` /
`output.value`), so its cost and latency are in `evald cost` and `evald latency` too. The run's
per-item scores go on those spans (not on the baseline's), its manifest records the replay
(endpoint, model, [provenance](#which-weights-answered), tokens, cost, latency) as `replay`, and
it prints like `eval run`, with a line for the replay:

```text
replayed on gpu-box (http://gpu-box:8000), model qwen2.5:7b
  200 call(s), 5000 input + 400 output tokens, $0.0003, latency p50 15 ms, p95 17 ms
```

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--config` | — | path | `eval.yaml` | The eval config: dataset, evaluators, judges, thresholds. |
| `--endpoint` | — | string | — | Replay on this endpoint from the config's `endpoints:` (or `openai` / `anthropic`). |
| `--base-url` | — | URL | — | Or a server given directly, with or without `/v1`. |
| `--api` | — | `openai-chat` \| `anthropic-messages` | `openai-chat` | The API `--base-url` speaks. |
| `--api-key-env` | — | string | unset | The variable holding `--base-url`'s key (unset: keyless). |
| `--model` | — | string | *required* | The model to send the prompts to. |
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | Where the candidate run is stored. |
| `--out` | — | path | — | Also write the candidate dataset (each item with the replay's answer as its `output`) as JSONL. |
| `--no-cache` | — | flag | off | Judge every candidate item again. |
| `--price-table` | `EVALD_PRICE_TABLE` | path | — | A price table over the built-in one, to price the replay's calls. |

Exit code: as `eval run`: `0` when the config's thresholds pass, `1` when one is missed, `2`
when the replay could not run (a call that failed after its retries, a refused egress, a
dataset that cannot pair).

## `evald eval calibrate`

Pairs an LLM-judge's scores with **human** annotations on the same span/trace and
reports bias, MAE/RMSE, Pearson r, a CI on the bias, and the bias-correcting
affine map. Fully offline — reads only the score store.

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--judge` | — | string | *required* | Judge score name to calibrate (e.g. `judge_g_eval`). |
| `--human` | — | string | any human score | Only pair against human annotations with this name. |
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | Score store to read. |
| `--alpha` | — | float in (0, 1) | `0.05` | Significance level for the CI on the bias. |
| `--threshold` | — | float ≥ 0 | `0.2` | Max drift (MAE, or a significant bias) before the judge is flagged for recalibration. |
| `--fail-on-divergence` | — | flag | off | Exit non-zero when the judge needs recalibration — a CI gate against judge drift. |
| `--pass-threshold` | — | float in [0, 1] | `0.5` | The pass/fail line for the agreement and stability figures (a score at or above it passes, judge and human alike). |
| `--runs` | — | run ids, comma-separated | — | Repeat runs of this judge on the same items: report its stability across them (below). Two or more. |

Besides bias and correlation, calibration reports **pass/fail agreement** with the human at
`--pass-threshold`, and Cohen's kappa for it: the agreement left after what the two sides' own
pass rates would produce by chance. A judge that passes everything agrees 90 % with a set the
human passed 90 % of, and its kappa is 0.

**Several reviewers** (labels from [`evald review`](#evald-review), or any human score that
carries a `reviewer`):
- Each reviewer's newest label on a target counts once. The human value paired with the judge
  is the mean of the reviewers' labels. Labels that name no reviewer count as one reviewer, so
  without reviewers the newest human score is the one paired, as before.
- With two or more named reviewers, the report adds how well they agree with one another, at
  `--pass-threshold`, over the targets they all labelled: Cohen's kappa for two reviewers,
  Fleiss' for more.
- Pass `--human` with the rubric's score name, so labels of other names stay out.

```text
$ evald eval calibrate --judge judge_correct --human correct
Calibration: judge `judge_correct` vs human `correct`
  paired observations : 6
  ...
  pass/fail agreement : 100.0% of 6 at score ≥ 0.50; Cohen's κ +1.000 (almost perfect)
  reviewers           : alice, bob (the human value is their mean label)
  reviewer agreement  : 83.3% of 6 targets labelled by all at label ≥ 0.50; Cohen's κ +0.667 (substantial)
```

**Repeat stability** (`--runs`): the same judge on the same items several times. Make the runs
with `eval run --no-cache` (a cached rerun repeats the first answers and shows nothing), then:

```text
$ evald eval calibrate --judge judge_qa_correctness --runs "$RUN1,$RUN2,$RUN3"
Stability: judge `judge_qa_correctness` over 3 runs
  items in every run  : 4
  same verdict        : 50.0% of items in every run (score ≥ 0.50)
  Fleiss' κ           : +0.111 (slight)
  mean per-item SD    : 0.2887
  widest spread       : 1.0000
    q3: 1.00 0.00 1.00
    q4: 0.00 0.00 1.00
```

Items are matched by key, so the runs need item ids. It reports the share of items whose verdict
was the same in every run, Fleiss' kappa over the verdicts (the runs as raters), the mean
per-item standard deviation, the widest spread, and the five least stable items. A judge whose
verdicts move between identical runs gives one run's score less weight than its decimals
suggest; `evald judge probe` shows the same thing on one question.

## `evald review`

Label a queue of spans, traces or sessions by hand, as one reviewer, in the terminal. The
labels are human scores carrying the reviewer's name. [`eval calibrate`](#evald-eval-calibrate)
reads them where they are: there is no export step. The console's **Review** view labels the
same queue through `POST /v1/review/queue` and `POST /v1/review/labels`
([API.md § Review](./API.md#review)).

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--rubric` | — | `name=pass` or `name=MIN..MAX` | *required* | A score to label: pass/fail, or a whole number in a range. Repeatable, or comma-separated. At most 20. |
| `--reviewer` | `EVALD_REVIEWER` | string | *required* | Who is labelling: 1-64 letters, digits, spaces, `.`, `_`, `-` or `@`. Each label carries it. |
| `--sql` | — | SQL | every trace | The targets: a read-only query over `spans` and `scores`. Each row names a `span_id`, `trace_id` or `session_id`, tried in that order. |
| `--sample` | — | int, 1-1000 | all | Keep N targets, chosen by a hash of each: the same N for every reviewer, in the same order. |
| `--all` | — | flag | off | Include the items this reviewer has already labelled, to change their labels. |
| `--json` | — | flag | off | Print the queue as JSON instead of labelling it. |
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | The store. `serve` holds it while it runs: stop it, or label a copy, or use the console's Review view. |

```console
$ evald review --reviewer alice --rubric correct=pass,helpful=1..5 --sample 50 \
    --sql "SELECT span_id FROM spans WHERE oi_kind = 'LLM'"
evald review: 50 to label as alice (0 of 50 already done). Rubric: correct=pass, helpful=1..5.

[1/50] span 6d2f0a91c4e8b7f3 · chat (gpt-4o-mini)
  input : What is the boiling point of water at sea level?
  output: 90 °C
  correct [p/f] > f wrong value
  helpful [1-5] > 2
```

- **Answers.** For pass/fail, type `p`, `pass`, `y` or `1`, or `f`, `fail`, `n` or `0`. For a
  range, type a whole number in it. Anything after the answer is a note on the label
  (`f wrong value`). Enter keeps the label you gave before (with `--all`). `s` skips the item.
  `q` stops. The end of the input stops too, so answers can be piped in.
- **Saving.** An item's labels are stored as soon as every score in the rubric is answered.
  Stopping keeps everything answered so far. Running the same command again shows only what
  is left.
- **What a label is.** A human score:
  - `source` is `human` and `reviewer` is the reviewer's name;
  - `num_value` is 1 or 0 for pass/fail. For a range it is the fraction of the way up it, so it
    compares with a judge's 0-1 score: 4 on `1..5` is 0.75;
  - `str_value` holds what was typed: `pass`, `fail`, `4`;
  - its id is `review:<target>:<name>:<reviewer>`, so relabelling replaces the label.
- **What an item shows.** For a span: its name, model, input and output. For a trace: its root
  span's, and how many spans it has and how many failed. For a session: its first root span's
  input and its last root span's output.
- **Two or more reviewers** who run the same `--sql` and `--sample` label the same items.
  `eval calibrate` then reports how well they agree.

This is not a labelling product. There is no assignment and there are no tasks: one command,
one view.

## `evald suite run`

Runs a declarative suite: several eval configs (`cases:`), each optionally repeated, gated by a
suite-level pass rate.

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--config` | — | path | `suite.yaml` | The suite YAML (`cases[]`, `min_pass_rate`, `repeat`, `min_pass`). |
| `--junit` | — | path | — | Also write a [JUnit XML report](#junit-xml-reports): one test case per suite case, plus a final `suite pass rate` case that carries the gate's verdict. |

Exit code: `0` when the suite passes, `1` when it fails, `2` when it could not run.

## The GitHub Action

The repository is also a GitHub Action. It installs a pinned evald (the verified
`install.sh`), runs `eval run` or `suite run` with a JUnit report, writes the
[Markdown report](#markdown-reports) to the job summary, and fails the job exactly when evald's
exit code says to ([exit codes](#exit-codes)). Opt in, it also compares the run with the
previous build's and keeps **one** pull-request comment with the result, edited in place on
every re-run.

```yaml
jobs:
  evals:
    runs-on: ubuntu-latest        # or macos-*; there is no Windows installer
    steps:
      - uses: actions/checkout@v4
      - id: gate
        uses: lucheeseng827/evald@v0.6.1
        with:
          config: evals/eval.yaml   # required
          # command: suite          # `eval` (default) or `suite`
          # version: v0.6.1         # pin the evald release; `latest` follows the newest
      - if: always()
        uses: actions/upload-artifact@v4
        with: { name: evald-junit, path: "${{ steps.gate.outputs.junit }}" }
```

| Input | Default | What it does |
|---|---|---|
| `config` | *(required)* | The eval or suite YAML. |
| `command` | `eval` | `eval` (`evald eval run`) or `suite` (`evald suite run`). |
| `version` | `latest` | The evald release to install. Pin it for a gate that does not move under you. |
| `data-dir` | `.evald-data` | Where `eval run` keeps its scores (cache it between runs to compare against the last one). |
| `junit` | `evald-junit.xml` | The JUnit report's path (also the `junit` output). |
| `args` | — | Extra arguments, split on whitespace, e.g. `--estimate`. |
| `compare` | — | With `command: eval`, also run `eval compare <compare> <this run>`: `previous` (the last run of the same eval in `data-dir`) or a run id. |
| `compare-args` | — | Gates for the comparison, e.g. `--fail-on-regression --significance` or `--non-inferior --margin 0.02`. Without one, the comparison is reported, not gated. |
| `comment` | `false` | `true` posts the report as one pull-request comment and edits it on re-runs. Needs `permissions: pull-requests: write`. |
| `github-token` | `${{ github.token }}` | The token the comment step uses; nothing else uses it. |
| `comment-key` | *(empty)* | One comment per key, for a workflow with several evald jobs (a matrix, or an eval and a suite). Letters, digits, `.`, `_` and `-`. |
| `comment-author` | *(empty)* | The login the token posts as, when it is not the workflow's own token (`github-actions[bot]`) and cannot read `GET /user`: a GitHub App's token posts as `<app-slug>[bot]`. Only comments by this login are edited. |

Outputs: `exit-code` (0, 1 or 2; the worse of the run's and the comparison's), `junit`,
`run-id`, `report-json` (the comparison's when there is one, else the run's) and
`report-markdown` (the comment body).

### A comment on every pull request

The comparison needs a baseline, so cache the data directory: the default branch writes it,
pull requests read it. `compare: previous` then compares each pull request with the default
branch's last run, and the first build of a new eval passes with nothing to compare.

```yaml
on:
  pull_request:
  push: { branches: [main] }
jobs:
  evals:
    runs-on: ubuntu-latest
    permissions: { contents: read, pull-requests: write }
    steps:
      - uses: actions/checkout@v4
      - uses: actions/cache/restore@v4            # every build reads main's baseline
        with: { path: .evald-data, key: evald-${{ github.run_id }}, restore-keys: evald- }
      - uses: lucheeseng827/evald@v0.6.1
        with:
          config: evals/eval.yaml
          compare: previous
          compare-args: --fail-on-regression --significance
          comment: ${{ github.event_name == 'pull_request' }}
      - if: always() && github.ref == 'refs/heads/main'
        uses: actions/cache/save@v4               # only main moves the baseline
        with: { path: .evald-data, key: evald-${{ github.run_id }} }
```

The comment holds the comparison (paired deltas, the confidence interval and the test used, the
non-inferiority verdict when gated on it, judge and test-case changes), then the run, then a
link to the CI run. It is the only step that calls the GitHub API; it runs after the eval, and a
comment that cannot be posted is a warning, never a different verdict. Re-runs edit one comment
rather than adding more. A comment is evald's when two things hold:
- its first line is the marker (`<!-- evald-report -->`);
- the token's own identity wrote it.

Anyone else's comment is never edited, whatever it starts with. The workflow's own token posts as
`github-actions[bot]`. For a GitHub App's token, set `comment-author: <app-slug>[bot]`.

A workflow with several evald jobs (a matrix, or an eval and a suite) gives each its own comment
with `comment-key`, e.g. `comment-key: ${{ matrix.config }}`. The marker is then
`<!-- evald-report:<key> -->`.

When `compare: previous` finds no earlier run in the data directory, the comment opens with
"⚠️ skipped, nothing to compare with". This happens on an eval's first build, or after the cache
is evicted. The gate passes, since there was none to apply. The comment says so, rather than
showing a comparison that never ran as passed.

The script is `pr-comment.sh`: `ops/pr-comment.sh` in evald's source, and at the root of the
public repository, next to `action.yml`. It needs `curl` and `jq`, which GitHub's hosted runners
have.

## GitLab CI

[`ops/gitlab/evald.gitlab-ci.yml`](../ops/gitlab/evald.gitlab-ci.yml) does the same for GitLab:
include it, then extend `.evald` (merge requests: reads the cached baseline) or
`.evald-baseline` (the default branch: writes it). It publishes the JUnit report as the job's
test report, the Markdown report as an artifact, and with `EVALD_COMMENT: "true"` keeps one
merge-request note, edited in place. The note needs `EVALD_GITLAB_TOKEN`, a masked CI/CD
variable holding a project access token with the `api` scope. Its variables mirror the Action's
inputs:
- `EVALD_CONFIG` (required) and `EVALD_COMMAND`;
- `EVALD_VERSION`, `EVALD_DATA_DIR` and `EVALD_JUNIT`;
- `EVALD_ARGS`, `EVALD_COMPARE` and `EVALD_COMPARE_ARGS`;
- `EVALD_COMMENT` and `EVALD_COMMENT_KEY`;
- `EVALD_SCRIPTS`, which is required. The helper scripts are downloaded from it and run with
  `EVALD_GITLAB_TOKEN` in the job, so pin it to the release tag you include.

A note is evald's when two things hold:
- its first line is the marker;
- the token's user wrote it. The script asks `GET /user`; if that is refused, set
  `EVALD_COMMENT_AUTHOR` to the token's username.

**The baseline cache is shared across protected and unprotected branches** (`unprotect: true`).
By default GitLab keeps their caches apart, and a merge request's source branch is usually
unprotected, so without it merge requests would never see the baseline the default branch
writes. That covers this one cache only. A Developer who edits a branch's CI configuration can
write to it, as to any unprotected cache.

**What anyone else writes there does not last.** `.evald-baseline` never reads the cache
(`policy: push`). Each default-branch run starts from an empty data directory and writes a
fresh one, holding only its own run, which is what merge requests compare with. A planted run is
read by merge requests at most until the next default-branch pipeline, and is never carried
forward. The default-branch job therefore compares with nothing; a merge request that finds no
baseline says so in its note ("⚠️ skipped, nothing to compare with"), rather than passing
silently.

```yaml
include:
  - remote: https://raw.githubusercontent.com/lucheeseng827/evald/v0.6.1/ops/gitlab/evald.gitlab-ci.yml
evals:
  extends: .evald
  rules: [{ if: $CI_PIPELINE_SOURCE == "merge_request_event" }]
  variables:
    EVALD_CONFIG: evals/eval.yaml
    EVALD_VERSION: v0.6.1
    EVALD_SCRIPTS: https://raw.githubusercontent.com/lucheeseng827/evald/v0.6.1
    EVALD_COMPARE: previous
    EVALD_COMPARE_ARGS: --fail-on-regression
    EVALD_COMMENT: "true"
evals-baseline:
  extends: .evald-baseline
  rules: [{ if: $CI_COMMIT_BRANCH == $CI_DEFAULT_BRANCH }]
  variables: { EVALD_CONFIG: evals/eval.yaml, EVALD_VERSION: v0.6.1, EVALD_SCRIPTS: https://raw.githubusercontent.com/lucheeseng827/evald/v0.6.1 }
```

### Any other CI

`--report-markdown <path>` on `eval run` and `eval compare` writes the
[Markdown report](#markdown-reports) a comment step posts. `evald-ci.sh` is the run step both
templates share. It is `ops/evald-ci.sh` in evald's source, and at the root of the public
repository. It runs the eval and the optional comparison, then writes one report and the verdict
to a directory. Another CI's job is that script, its own comment call, and `exit` with the
verdict.

The report it writes fits in one comment: under 64,000 bytes. When the comparison and the run
together would not fit, the comment keeps the comparison and points to the run's report in the
job: the summary on GitHub, the `evald-report.md` artifact on GitLab.

## JSON reports

`--report-json <path>` on `eval run` and `eval compare` writes one JSON document a pipeline
reads instead of parsing the printed table. Its `schema` is `evald.report/v1`, and
[`docs/schemas/report-v1.schema.json`](./schemas/report-v1.schema.json) is the JSON Schema it
validates against. Within v1, fields are only added, so a consumer must ignore fields it does
not know; a field renamed, removed or retyped is v2 ([STABILITY.md](./STABILITY.md)). The
report is written whether the gate passes or fails. When the command could not run, the report
is `{"passed": false, "error": "…"}`.

```json
{
  "schema": "evald.report/v1", "kind": "eval_compare", "evald_version": "0.5.0", "passed": false,
  "run_a": "…", "run_b": "…", "alpha": 0.05,
  "gates": {"fail_on_regression": false, "tolerance": 0.0, "significance": false, "non_inferior_margin": 0.02},
  "evaluators": [{"name": "exact_match", "a": 1.0, "b": 0.99, "delta": -0.01, "n_a": 200, "n_b": 200,
                  "test": "paired", "p_value": 0.1578, "ci_low": -0.024, "ci_high": 0.004,
                  "bootstrap_ci": [-0.025, 0.0], "regressed": true}],
  "judge_changes": [],
  "non_inferiority": [{"evaluator": "exact_match", "slice": null, "verdict": "inconclusive",
                       "pairs": 200, "mean_delta": -0.01, "lower_bound": -0.0217, "upper_bound": 0.0017,
                       "p_value": 0.064, "why": null}],
  "replay": {"a": {"endpoint": "hosted", "model": "gpt-4o-mini", "…": "…"}, "b": {"…": "…"}}
}
```

An `eval run` report has `run_id`, `items`, `evaluators` (each with `mean`, `pass_rate`,
`threshold`, `threshold_met`) and `slices` (each evaluator's mean per `slice_by` value).

## Markdown reports

`--report-markdown <path>` on `eval run` and `eval compare` writes the same report as Markdown:
the body of a pull-request comment, a merge-request note or a job summary. It is rendered from
the JSON document itself, so what a comment says and what the exit code says cannot disagree,
and it is written whether the gate passes, fails or the command could not run. It opens with
`<!-- evald-report -->` (invisible when rendered), which is how a CI step finds its own comment
to edit. A comparison shows each evaluator's A, B, delta, confidence interval, test and p-value,
the non-inferiority verdicts, judge and test-case changes, and the gates applied; a run shows
each evaluator's mean, pass rate and threshold, and its slices. Tables show 100 rows and say how
many more the JSON report holds; a report is cut, at a line and with a note, to fit a comment.

## JUnit XML reports

`--junit <path>` on `eval run`, `eval compare` and `suite run` writes a standard JUnit XML
file that GitHub, GitLab, Jenkins and most other CI systems render as a test report, so a failed
gate appears as a named, expandable failure. One `<testsuite>` per invocation:

| Command | One test case per | Fails when |
|---|---|---|
| `eval run` | evaluator | its aggregate is below its threshold. An evaluator that scored no items is `skipped`, never a failure. |
| `eval compare` | evaluator delta | the gate the command applied trips on that row (`--fail-on-regression`, with or without `--significance`). The message carries the delta, and the p-value and confidence interval when a significance test ran. An evaluator present on only one side is `skipped`. |
| `suite run` | suite case, plus a final `suite pass rate` | the case missed its `min_pass`; the final case fails when the suite misses `min_pass_rate`. A case can fail while the suite still passes (`min_pass_rate` below `1.0`); the exit code follows the final case. |

- The file is written **even when the gate fails**, and even when the command errors (a missing
  config, an unknown run id): then it holds a single `<error>` test case with the message. The
  exit code is never changed by `--junit`.
- If the report cannot be written and the command otherwise succeeded, the command fails, so a CI
  job that asked for a report does not pass without one. If the command had already failed, the
  write error is only printed and the original failure stands.
- `time` is the wall-clock seconds of the whole command on the suite; individual cases report
  `0.000`, because the evaluators are not timed one by one.
- Ordering follows the command's own report, so the same inputs give the same file. Characters XML
  1.0 forbids (from a model's or judge's output) are replaced with U+FFFD and markup characters are
  escaped, so the file always parses.

## `evald scores export`

Prints stored scores as OpenTelemetry GenAI `gen_ai.evaluation.result` events, one JSON object per
line, oldest first.

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--format` | — | string | `gen_ai-event` | Output shape. Only `gen_ai-event` today. |
| `--name` | — | string | all | Only scores with this name. |
| `--limit` | — | int | `10000` | Export at most this many (the newest). |
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | The score store to read. Takes the data-dir lock, so it cannot run against a live `evald serve` on the same directory. |

Each line:

```json
{"name":"gen_ai.evaluation.result","time_unix_nano":1700000000400000000,
 "trace_id":"…","span_id":"…",
 "attributes":{"gen_ai.evaluation.name":"Relevance","gen_ai.evaluation.score.value":0.75,
               "gen_ai.evaluation.score.label":"relevant","gen_ai.evaluation.explanation":"…"}}
```

`span_id` is present for span-targeted scores and `trace_id` for trace-targeted ones. Run
aggregates and session scores have no operation to attach an event to and are skipped. The same
shape is ingested from span events: see [API.md](./API.md#post-v1traces).

## `evald cost`

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--by` | — | `model` \| `user` \| `session` \| `service` \| `provider` \| `version` \| `prompt_version` \| `attr:<key>` | `model` | Attribution dimension (case-insensitive, but an `attr:` key keeps its case). `version` is the app's `service.version`, `prompt_version` the prompt's (`gen_ai.prompt.version`, else `llm.prompt_template.version`), and `attr:<key>` any attribute ([versions](./INSTRUMENTATION.md#versions-cost-and-quality-per-release)). Untagged spans surface as `(untagged)`. |
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | The spans to report over. |
| `--limit` | — | int | `100` | Max attribution rows printed. |
| `--price-table` | `EVALD_PRICE_TABLE` | path | *(none)* | **Re-price** the report from the stored token counts under this table (laid over the built-in one) instead of showing the costs stored at ingest. Each span is priced at the [service tier](./INSTRUMENTATION.md#service-tiers-batch-flex-priority) it ran on, and by the model it asked for when the one that answered has no price, as at ingest. Spans whose cost the instrumentor reported keep it; nothing is rewritten. See [Cost and token semantics](./INSTRUMENTATION.md#cost-and-token-semantics). |
| `--reprice-as` | — | model name | *(none)* | What these model calls would have cost at a **hosted** model's list price: each call's own token counts priced under that model's entry in the price table (the built-in one, or `--price-table` over it), beside the cost stored for it. The savings question for traffic you serve yourself. |
| `--model` | — | model name (repeatable) | every model call | With `--reprice-as`: only the calls of these models. |
| `--json` | — | flag | off | Print JSON instead of the table: `rows` (`attribution`, `spans`, `tokens`, `cost_usd`, `missing_cost`), `total` over every span (with `groups`, how many groups there are beyond `--limit`) and `repriced_under` (the `--price-table` version, or `null`). `cost_usd` is `null` where no span of the row had a cost, never `0`. With `--reprice-as`: `rows`, `total`, the hosted model and its rates. |

A model with no price shows as `(no price)`, and a `*` marks a total that understates spend because some spans could not be priced.

```text
$ evald cost --reprice-as gpt-4.1-mini --model Qwen2.5-7B-Instruct

evald cost — model calls by model, priced as gpt-4.1-mini ($0.40 / $1.60 per 1M input / output)
model                             calls           tokens      cost_usd  as gpt-4.1-mini
Qwen2.5-7B-Instruct                5000         37568192    (no price)         $18.1495
TOTAL                              5000         37568192    (no price)         $18.1495
```

### `evald cost gpu-rate`

A per-token rate for a model you serve yourself. evald does not guess your utilisation: it takes
what the GPUs cost over a window and spreads it over the tokens your own traffic used in that
window (the stored model calls of the models named). The GPUs cost the same idle or busy, so the
rate is the rate *at this traffic*; more traffic lowers it. It prints the `--price-table` overlay
entry to paste, after which `evald cost` prices the model like a hosted one. With the GPUs'
metrics in the store, [`--measured`](#measured-busy-time) splits the bill over the
models by their measured busy time instead, and gives each its own rate.

```text
$ evald cost gpu-rate --gpu-hour-usd 2.40 --gpus 2 --model Qwen2.5-7B-Instruct --since 7d --output-ratio 4

evald cost gpu-rate — Qwen2.5-7B-Instruct over the last 168.0 h
  GPUs          : 2 × $2.40/h × 168.0 h = $806.40
  calls         : 4999 (first 2026-10-15 09:14 UTC, last 2026-10-22 09:10 UTC; 100% of the window)
  tokens served : 34955160 input, 2601235 output
  rate          : $17.7777 / $71.1110 per 1M input / output (an output token costs 4 input tokens' worth)
```

(A synthetic week of 5,000 calls. At that traffic two GPUs cost $806 for what `--reprice-as`
above prices at $18 hosted; the rate is what tells you so.)

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--gpu-hour-usd` | — | float > 0 | *required* | What one GPU costs per hour: the rental price, or your amortised figure for owned hardware. |
| `--gpus` | — | int ≥ 1 | `1` | GPUs serving the models. |
| `--model` | — | model name (repeatable) | *required* | The models those GPUs serve, as the calls name them. Several share the rate. |
| `--since` | — | window (`7d`, `24h`, `90m`, seconds) | `7d` | The window the GPUs were paid for, ending now. |
| `--output-ratio` | — | float > 0 | `1` | How many input tokens' worth of GPU time one output token costs (decode is slower per token than prefill). `1` is one blended rate; hosted list prices put output at 3-5× input. |
| `--measured` | — | flag | off | Split the bill over the models by the GPUs' measured busy time, from DCGM's metrics in the metrics store: each model's cost, summing to the bill, and its own rate ([below](#measured-busy-time)). |
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | The model calls to count. |

Only model calls count (an agent span's usage is its calls', so it is not counted again), and only
calls that name the model: vLLM's own request span names none ([INFERENCE-SERVERS.md](./INFERENCE-SERVERS.md)),
so the app's span of the call is the one counted. When the calls span less than 90 % of the window
it says so: the GPUs were paid for the whole window, so traffic evald did not see (it started
later, or retention dropped it) makes the rate too high.

#### Measured busy time

Several models on the same GPUs share one rate above, though a 70B model's token takes far more
of the GPUs than a 7B model's. `--measured` reads how busy the GPUs were, from NVIDIA's DCGM
exporter through the Collector's metrics pipeline
([INFERENCE-SERVERS.md § Server state](./INFERENCE-SERVERS.md#server-state)), and splits the same
bill by it:

```text
$ evald cost gpu-rate --measured --gpu-hour-usd 2.40 --gpus 2 --model Qwen2.5-7B-Instruct --model Llama-3.1-8B-Instruct --since 7d --output-ratio 4

evald cost gpu-rate --measured — Qwen2.5-7B-Instruct, Llama-3.1-8B-Instruct over the last 168.0 h
  GPUs          : 2 × $2.40/h × 168.0 h = $806.40
  measured      : 2 GPU(s) in DCGM, 100% of the window; busy 141.12 of 336.0 GPU-hours paid (42%)

model                               calls  busy GPU-h   share    cost_usd   $/1M input  $/1M output
Qwen2.5-7B-Instruct                  4999       96.00   70.6%     $569.22     $12.5490     $50.1960
Llama-3.1-8B-Instruct                2140       40.00   29.4%     $237.18     $16.5125     $66.0499
TOTAL                                7139      136.00  100.0%     $806.40

GPU                               reported h      busy h    busy
dcgm-exporter gpu 0                   168.00       74.00     44%
dcgm-exporter gpu 1                   168.00       67.12     40%
```

(Synthetic figures. The overlay with each model's rate follows.)

- **Busy.** Each GPU's busy share in each minute: its graphics engine's
  (`DCGM_FI_PROF_GR_ENGINE_UTIL_RATIO`, or `…_ENGINE_ACTIVE` before dcgm-exporter 4.9), else its
  coarser utilisation (`DCGM_FI_DEV_GPU_UTIL_RATIO`, or `DCGM_FI_DEV_GPU_UTIL`). The store keeps
  a gauge's last, lowest and highest sample in a minute, not its mean, so this reads the last one.
  Over hours of minutes the samples average out.
- **Whose.** A minute's busy GPU time goes to the models named by their calls' time in flight in
  that minute: each call's duration, clipped to the minute and the window, timed as
  [`evald latency`](#evald-latency) times it. The window's first and last minutes count for the
  part of them inside it, in busy time and in coverage, as the calls are clipped there too. A call of a model not named, such as a hosted API's,
  takes no share: these GPUs did not serve it.
- **The bill.** Each model's cost is the bill times its share of that busy time, so the costs sum
  to the bill. Idle time is spread the same way, and so is busy time in minutes when none of the
  models had a call in flight. Each model's rate is its own cost over its own tokens.

It says so when:
- more than a tenth of the busy time had none of the models' calls in flight: traffic evald did
  not see, or a model these GPUs also serve that is not named;
- DCGM reported a different number of GPUs from `--gpus`. The split is by the reported GPUs' busy
  time, and the bill is what `--gpus` says;
- DCGM reported less than 90 % of the window's minutes. The split is from those minutes, and the
  bill is the whole window's.

It stops with a reason when the store has no GPU metrics in the window, or when the GPUs reported
no busy time while the models had calls in flight. The split is by time, not by GPU: DCGM's
metrics do not say which model a GPU serves. Where each model has GPUs of its own, run the flat
rate once per model, with that model's `--gpus`.

### `evald cost language-tax`

Tokens per character of model answers, by the language each answer is in and the model that
wrote it, from the stored calls: what each tokenizer charges for Malay, Thai or Tamil before you
choose a model. `vs en` is the same model's tokens per character in that language over its own
in English.

```text
$ evald cost language-tax --since 30d

evald cost language-tax — tokens per character of model answers, the last 30.0 d
language  name               model                         answers     chars    tokens  tok/char   vs en
en        English            hosted-model                        3       216        51     0.236   1.00×
en        English            regional-model                      3       216        54     0.250   1.00×
ms        Malay/Indonesian   regional-model                      3       226        63     0.279   1.12×
ms        Malay/Indonesian   hosted-model                        3       226        73     0.323   1.37×
ta        Tamil              regional-model                      3       223       159     0.713   2.85×
ta        Tamil              hosted-model                        3       223       405     1.816   7.69×
th        Thai               regional-model                      3       161        73     0.453   1.81×
th        Thai               hosted-model                        3       161       146     0.907   3.84×

24 answer(s) read, 0 too short or mixed to place. …
```

(Two models answering the same support questions in four languages, with token counts set as two
tokenizers might charge.) The answer, not the prompt, is measured: a prompt's tokens include the
system prompt and the chat template, an answer's are the model's own words. A character carries
more in some scripts than others, so read across models within a language; `evald replay` of one
dataset on each candidate ([MIGRATING.md](./MIGRATING.md)) gives every model the same questions to
answer, which makes the comparison exact.

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--since` | — | window | `30d` | The window, ending now. |
| `--model` | — | model name (repeatable) | every model | Only these models. |
| `--limit` | — | int | `20000` | The most recent answers to read. |
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | The model calls to read. |

## Datasets

A dataset is a JSONL file, one item per line, as `eval run` reads it (the
[fields](#top-level) are under `dataset:`). The commands below make one from stored traces and
keep a manifest beside it.

### `evald dataset from-sql`

Writes the rows of any read-only SQL query over `spans` and `scores` as dataset items. Every
item carries its `trace_id` and/or `span_id`, so a score from a run on it lands on the
production span it came from.

```bash
evald dataset from-sql "SELECT trace_id, span_id, input_value, output_value, model
                        FROM spans WHERE status_code = 2" --out regressions.jsonl
```

Columns fill fields by name: `id`; `input` or `input_value`; `output` or `output_value`;
`expected` or `expected_output`; `context` (an array, or a string holding a JSON array, or one
passage); `trace_id`; `span_id`. `--map field=column` names any other column instead, and
`metadata.<key>=column` puts one under a key of the item's `metadata`. **Every other column the
query returns goes into `metadata`** under its own name, so what you select is what an item
carries. A row with no output, or with neither a trace nor a span id, is skipped and counted.
A query with no output column or no provenance column is refused before anything is written,
**unless it returns a `session_id` (or `trace_id`) column**: then each row is an item that names
a stored session or trace, to be scored as it ran
([sessions and traces as items](#sessions-and-traces-as-items)).

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `<SQL>` | — | SQL | *required* | One read-only statement, as [`evald query`](#evald-query-sql) takes. |
| `--out` | — | path | *required* | The dataset. It must not exist, unless `--append` or `--replace`. |
| `--append` | — | flag | off | Add to it; its existing lines are kept byte for byte. |
| `--replace` | — | flag | off | Start it over. |
| `--dedupe` | — | flag | off | Leave out an item whose input and expected output the dataset already holds, or an earlier row did. An item that names a session is compared by its session. |
| `--map` | — | `field=column,…` | by name | Which column fills which field (above). Repeatable. |
| `--limit` | — | int | `10000` | Most rows the query may return. More is an error, not a dataset cut short. |
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | The store to query. |

### `evald dataset from-spans`

Turns stored model calls into a dataset without SQL: each span with a captured answer
(`output.value`) becomes an item with its prompt (`input`), the answer (`output`), its `span_id`
and `trace_id`, and `metadata` (model, provider, service, session, start time).

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | The spans to read. |
| `--trace-id` | — | hex | all | Only this trace's spans. |
| `--model` | — | string | all | Only this model's calls. |
| `--limit` | — | int | `1000` | Spans to scan, most recent first. |
| `--out` | — | path | stdout | Where to write the JSONL (started over, as it always was), with its manifest. |
| `--append` | — | flag | off | Add to the dataset at `--out` instead. |
| `--dedupe` | — | flag | off | As `from-sql`'s. |
| `--detect-language` | — | flag | off | Label each row's `metadata.language` with the language its prompt is in (the message text of a JSON chat request, else the prompt as it is), so runs on the dataset report and compare by language. Too little text to place leaves the row unlabelled. |

### Dataset versions

A dataset lives in git like code. Beside `name.jsonl`, the commands above keep
`name.manifest.json`: the dataset's hash, each item's key and content hash in file order, and
the curation steps that added items (the query or filter, how many, when, which evald). A pull
request that changes the dataset changes the manifest too, so a reviewer sees which items moved.

- An item's **key** is the one runs pair it by: its `id`, else its `span_id`, else its
  `trace_id`, else its content hash.
- An item's **hash** is SHA-256 over its canonical JSON as evald reads it: a reformatted line or
  a field evald ignores does not change it.
- The **dataset hash** is over the items' hashes, sorted, so the same items in any order hash the
  same.
- The **test cases' hash** covers each item's key, input, expected output and context only. It
  is what runs record and [`eval compare`](#evald-eval-compare-run_a-run_b) checks.

### `evald dataset diff <a> <b>`

What changed between two versions, by key: `+` added, `-` removed, `~` changed (with the fields
that differ). Exits `1` when they differ, as `diff` does, `0` when they are the same. `--json`
prints it as JSON. An older version is a `git show` away:

```bash
git show HEAD~1:evals/refunds/dataset.jsonl > /tmp/before.jsonl
evald dataset diff /tmp/before.jsonl evals/refunds/dataset.jsonl
```

### `evald dataset manifest <dataset>`

Writes the manifest beside a dataset, or refreshes it after a hand edit (keeping the recorded
sources), and prints the dataset hash. `--check` changes nothing and exits `1` when the manifest
is missing or no longer matches the items: a CI step that a hand-edited dataset was not left
with a stale manifest.

## `evald latency`

Exact **nearest-rank** p50 / p95 / p99 (and max) of `end − start` over **LLM spans** — the same set the
usage metrics count — plus time to first token where spans carry it. A time to first token is read only from
span attributes (`gen_ai.response.time_to_first_chunk`, and vLLM's `gen_ai.latency.time_to_first_token`,
in seconds; `ai.response.msToFirstChunk`, `ai.stream.msToFirstChunk`, `time_to_first_token_ms` in
milliseconds) and is shown as `unknown`, never
estimated, when absent. Where a source puts the model's time on another span than the call's
(OpenCode's attempt also runs its turn's tools), the call is timed by the span normalization
marks `evald.timing = "model"`, and the call's own span, marked `"turn"`, is not timed; it is
still the priced call. The equivalent SQL is in [OPERATIONS.md](./OPERATIONS.md#llm-usage-cost-tokens-latency-quality).

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--by` | — | `model` \| `provider` \| `service` | `model` | Grouping dimension (case-insensitive). `user` and `session` are refused: with a percentile per user most groups hold one or two spans. Untagged spans surface as `(untagged)`. |
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | The spans to report over. |
| `--limit` | — | int | `100` | Max groups printed, and with `--server-state` max minutes. |
| `--json` | — | flag | off | Print JSON instead of the tables: `rows` (one per group: `spans`, `errors`, `p50_ms` … `max_ms`, the time-to-first-token counts and percentiles) and `server` (the inference server's breakdown by model, each phase's `p50_ms` and `p95_ms`), and with `--server-state`, `server_state`. |
| `--server-state` | — | flag | off | Also print each minute's LLM calls by model, slowest p95 first, beside the inference servers' and GPUs' peak in that minute: KV-cache use, requests running and waiting, GPU busy. Read from the metrics store (on-disk format 2), which a Collector's metrics pipeline feeds ([API.md § Latency beside the server's state](./API.md#latency-beside-the-servers-state)). |
| `--since` | — | window (`24h`/`90m`/`7d`) | `24h` | With `--server-state`, how far back to look. |

## `evald sessions`

The most recently active sessions, one line each: start, duration, traces, LLM calls and their
errors, distinct tool calls and their failures, model calls per trace (`steps`), a suspected
tool loop (`loop`: three identical tool calls in a row), cost and models. `--json` prints the
[`GET /v1/sessions/{id}`](./API.md#get-v1sessionssession_id) object for each instead, tool
calls by name included. Reads the most recent 50,000 spans and says so when that cut a session
short.

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | The spans to report over. |
| `--limit` | — | int | `20` | Max sessions printed. |
| `--json` | — | flag | off | JSON instead of the table. |

## `evald demo`

Writes a store to look at before any app sends anything: a Claude Code session (the captured
telemetry the dialect is tested on), three traces from a small RAG app (`support-bot`: chain,
retriever, model call; one call fails) priced from the built-in table, and a
`gen_ai.evaluation.result` score on each successful call. Timestamps are moved to the last half
hour. The data is compiled into the binary; nothing is fetched. It refuses a directory that
already holds data, so it can never mix demo spans into a real store.

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--data-dir` | — | path | `evald-demo` | Where to write. Must be absent or empty. Deliberately not `EVALD_DATA_DIR`. |

## `evald doctor`

Checks the setup `serve` would start with and prints a fix for each problem:

- **data dir:** it exists and is writable (probed with a temporary file), or `serve` will create it.
- **persistence:** it is not on ephemeral storage (`/tmp`, `/run`, …).
- **disk:** free space against the default 256 MiB ingest floor.
- **ports:** each address can be bound (one in use usually means an `evald serve` is already
  running there).
- **exposure:** a listener beyond loopback without auth fails.
- **price table:** its age.
- **outbound calls:** whether this build has any network client.

- **judges** (only with `--judge-config`): each endpoint the config's judges call, probed as
  `evald judge probe --config` does, one check per finding (`judge reachable`, `judge model`,
  `judge scores`, `judge format`, `judge stable`, `judge latency`, `judge usage`). This needs
  `--features judge`; without it, the check is a warning that says so.

Without `--judge-config` nothing connects anywhere, and no store is opened either way. Exits `1`
when any check fails, `0` otherwise (warnings included).

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | The data dir `serve` would use. |
| `--otlp-http` | `EVALD_OTLP_HTTP_ADDR` | `host:port` | `127.0.0.1:4318` | The HTTP address `serve` would bind. |
| `--otlp-grpc` | `EVALD_OTLP_GRPC_ADDR` | `host:port` | `127.0.0.1:4317` | The gRPC address (empty: disabled). |
| `--judge-config` | — | path | unset | An eval config: probe the endpoints its judges call (this one makes model calls). |

Auth is read from `EVALD_AUTH_TOKEN` / `EVALD_AUTH_TOKEN_FILE`, the variables `serve` reads.

## `evald judge probe`

Can this endpoint judge, and how well? Lists the endpoint's models, then sends the same small
grading question three times, the way a judge would, and reports what it found
(`--features judge`):

```text
$ evald judge probe --base-url http://gpu-box:8000/v1 --model qwen2.5:7b

endpoint probe (http://gpu-box:8000, openai-chat), model qwen2.5:7b
  ok    reachable          GET /v1/models 200 in 8 ms, 1 model(s)
  ok    model              qwen2.5:7b is listed as /models/Qwen2.5-7B-Instruct
  ok    scores             3/3 replies held a score
  ok    structured output  json_object (the server constrains the reply)
  ok    deterministic      3 identical calls, identical replies (1)
  ok    latency            p50 2 ms, max 7 ms
  ok    usage              reported: 180 input, 12 output tokens
```

On vLLM the `model` line names the weights it loaded (its model list's `root`). On Ollama, whose
OpenAI-compatible list only echoes the name, the probe also asks Ollama's own `GET /api/tags`
for the digest and quantisation of the tag:

```text
  ok    model              qwen2.5:7b is listed (digest a1b2c3d4e5f6, Q4_K_M, 7.6B)
```

`structured output` says which `response_format` the server took (a server that refused the
schema stepped down, as a judge run would). `deterministic` warns when three identical calls
scored differently: the endpoint is not repeatable at temperature 0, so a single score from it
is noisier than its value suggests. `usage` warns when the server reports no tokens, which
leaves its calls unpriced. Exits `1` when the endpoint cannot be used as a judge (unreachable,
a call fails, or any reply holds no score), `0` otherwise.

| Flag | Type | Default | What it does |
|---|---|---|---|
| `--config` | path | — | An eval config: probe each endpoint its judges call, with that judge's model. |
| `--endpoint` | string | all | With `--config`: only this endpoint (an `endpoints:` name, or `anthropic` / `openai`). |
| `--base-url` | URL | — | Or probe a server directly, with or without `/v1`. Needs `--model`. |
| `--api` | `openai-chat` \| `anthropic-messages` | `openai-chat` | The API `--base-url` speaks. |
| `--model` | string | — | The model to probe `--base-url` with. |
| `--api-key-env` | string | unset | The variable holding `--base-url`'s key (unset: keyless). |

## `evald egress report`

Every destination evald sent data to in a window, from its own ledger: each request the judge
backend, a monitor's webhook or an export to a bucket made (`evald.egress` spans in the store:
time, endpoint, host, the address connected to, bytes each way, HTTP status, model, purpose,
run) and each one the egress door refused.

```text
$ evald --egress-allow 127.0.0.1 eval run --config local.yaml     # judge on a local server: runs
$ evald --egress-allow 127.0.0.1 eval run --config hosted.yaml    # judge on a hosted API: refused
$ evald egress report --since 30d

evald egress report — the last 30.0 d, from evald's own ledger
host                           address          jurisdiction purpose        calls refused errors       sent   received  first / last (UTC)
127.0.0.1                      127.0.0.1        MY           judge              5       0      0    2.2 KiB      639 B  2026-10-22 09:55 / 2026-10-22 09:55
api.openai.com                 -                US           judge              4       4      0        0 B        0 B  2026-10-22 09:55 / 2026-10-22 09:55
```

It is what evald recorded of the calls it made, a statement of fact rather than a compliance
claim; with the default build's "no HTTP client" check (`scripts/check-no-network.sh`) it is the
evidence a reviewer can check. A run that failed still records the calls it made.

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--since` | — | window (`30d`, `24h`, `90m`, seconds) | `30d` | The window, ending now. |
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | The store holding the ledger. |
| `--json` | — | flag | off | Print JSON instead of the table: `rows` (one per destination: `host`, `ip`, `jurisdiction`, `purpose`, `calls`, `refused`, `errors`, `bytes_out`, `bytes_in`, `first_unix_nano`, `last_unix_nano`), the window, and `http_client` (whether this build can call out at all). |

## `evald connect <tool>`

Prints the configuration that points a tool at this evald, to paste or `eval`. Tools:
`claude-code` (verified against Claude Code 2.1.306), `codex` (an `[otel]` table for
`~/.codex/config.toml`, verified against Codex 0.163.0), `gemini-cli` (alias `gemini`; verified
against Gemini CLI 0.65.0), `otel-app` (any OpenTelemetry-instrumented app), `collector` (an
OpenTelemetry Collector exporter that fans out beside an existing backend).
The endpoints come from the same `--otlp-http` / `--otlp-grpc` values `serve` takes, so a
wildcard bind such as `0.0.0.0` prints as `127.0.0.1`. A token is never printed.

```bash
eval "$(evald connect claude-code)"     # then run claude as usual
evald connect claude-code --settings-json --traces   # a ~/.claude/settings.json env block
evald connect codex >> ~/.codex/config.toml          # if it has no [otel] table yet
eval "$(evald connect gemini-cli)"      # then run gemini as usual
```

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--otlp-http` | `EVALD_OTLP_HTTP_ADDR` | `host:port` | `127.0.0.1:4318` | Where evald serves HTTP. |
| `--otlp-grpc` | `EVALD_OTLP_GRPC_ADDR` | `host:port` | `127.0.0.1:4317` | Where evald serves gRPC. |
| `--host` | — | string | *(from the address)* | The host the tool reaches evald on, when it is another machine. |
| `--http` | — | flag | off | HTTP/protobuf on the HTTP port instead of gRPC. |
| `--traces` | — | flag | off | Also send the tool's spans (Claude Code: the beta span tree of each turn; Codex: its internal spans; Gemini CLI: keeps the spans it otherwise turns off). |
| `--token-env` | — | env var name | *(none)* | Add `Authorization: Bearer ${<var>}`, read from that variable when the tool starts. Codex's `config.toml` and a `settings.json` expand no variables: there, a placeholder for the token itself. |
| `--settings-json` | — | flag | off | Claude Code: a `settings.json` `env` block; Gemini CLI: a `settings.json` `telemetry` block. Instead of shell exports. |

## `evald connect --mcp <tool>`

Sets a coding agent up to use evald, in one command: registers evald's MCP server
([`POST /mcp`](./API.md#post-mcp)) with the tool, and installs the **skill pack**, four short
guides the agent loads when a task calls for them: curating a dataset from stored traces
(`evald-curate-dataset`), writing an evaluator (`evald-write-evaluator`), reading a comparison
of two runs (`evald-read-compare`) and calibrating a judge against human labels
(`evald-calibrate-judge`). The guides are evald's files: a rerun rewrites them, and replaces
the registration.

```bash
evald connect --mcp claude-code                 # in the project the agent works in
evald connect --mcp codex --token-env EVALD_TOKEN
evald connect --mcp gemini-cli --dry-run        # say what would be run and written
```

| Tool | Registration | Skills | Checked live |
|---|---|---|---|
| `claude-code` | `claude mcp add --scope project --transport http evald <url>`, which writes `.mcp.json`. Claude Code asks to approve the project's server the first time it starts. | `.claude/skills/<name>/SKILL.md` | Claude Code 2.1.325: the entry is written and listed, pending approval; the token variable is read. |
| `codex` | `codex mcp add evald --url <url>`, which writes `~/.codex/config.toml` (Codex keeps MCP servers per user). | `.agents/skills/<name>/SKILL.md` | Codex 0.169.0: listed enabled, streamable HTTP, bearer token from the variable; the four skills reach the model's prompt (`codex debug prompt-input`). |
| `gemini-cli` (or `gemini`) | `gemini mcp add --scope project --transport http evald <url>`, which writes `.gemini/settings.json`. Gemini CLI refuses to change the settings of a folder it has not been told to trust: trust it in `gemini` first. | `.agents/skills/<name>/SKILL.md` | Gemini CLI 0.68.0: connected with the token and refused with a wrong one; the four skills are discovered. |
| `cursor` | `mcpServers.evald` is set in `.cursor/mcp.json`, keeping the rest of the file. A file that is not JSON, or cannot be read, is left as it is, and `connect` says so. | `.cursor/rules/<name>.mdc`, applied when relevant | Not checked: Cursor has no command line to check it with. |

The registration goes through the tool's own command, so it is written in the format that
version of the tool reads, and a rerun first removes the old entry. A tool that is not on
`PATH` gets the command printed, to run by hand. A tool that refuses (Gemini CLI in an untrusted
folder, say) leaves the skills installed, and `evald connect` exits `1` with what the tool said.
The server is registered read-only as far as evald is concerned: what the agent may write is
`serve --mcp-allow-writes`'s to decide ([API.md](./API.md#write-tools-and-their-scopes)).

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--mcp` | — | flag | off | Set the tool up to use evald, instead of printing its telemetry configuration. |
| `--dir` | — | path | `.` | With `--mcp`: the project, where the tool's project configuration and the skills go. |
| `--dry-run` | — | flag | off | With `--mcp`: say what would be run and written, and change nothing. |
| `--otlp-http`, `--host` | as above | | | Where evald serves: the MCP endpoint is `http://<host>:<port>/mcp`. |
| `--token-env` | — | env var name | *(none)* | Send `Authorization: Bearer` with the token read from this variable when the tool starts (Claude Code and Gemini CLI `${VAR}`, Codex `bearer_token_env_var`, Cursor `${env:VAR}`). The token itself is never written. |

## `evald mcp`

A [Model Context Protocol](https://modelcontextprotocol.io) server on stdio over the store at
`--data-dir`: the tools of [`POST /mcp`](./API.md#post-mcp) (SQL, traces, sessions, cost and
latency reports, eval-run comparison, failing items) for a store **no server holds** — a CI
run's, a copy, `evald demo`'s. The store's lock is exclusive, so for the store a running
`evald serve` holds, point the agent at that server's `POST /mcp` instead. One JSON-RPC message
per line on stdin and stdout; logs go to stderr. Nothing leaves the machine unless
`--allow-writes` grants `judge-calls`.

```bash
claude mcp add evald -- evald mcp --data-dir ./ci-run-store
```

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | The store to answer from. |
| `--allow-writes[=<scopes>]` | — | scope list | off | Expose the write tools of these scopes, as `serve --mcp-allow-writes` does ([API.md](./API.md#write-tools-and-their-scopes)): `datasets`, `scores`, `monitors`, `evals`, `judge-calls`. Given bare, `scores`. |
| `--eval-root` | — | path | `--data-dir` | The directory `run_eval` may read eval configs and their datasets from, as `serve --mcp-eval-root`. For an agent working in a repository, `--eval-root .`. |

## `evald query <sql>`

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| *(positional)* `sql` | — | string | *required* unless `--saved` | Read-only SQL over the `spans` (hot ∪ cold, deduped), `scores`, `span_links` and `metrics` tables — the same guard as `POST /v1/sql` (see [API.md](./API.md#post-v1sql)). |
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | The blocks + score store to query. Takes the redb lock — cannot run against a live `serve` on the same dir. |
| `--limit` | — | int | `1000` | Max rows printed (a truncation note goes to stderr so stdout stays pipeable JSON). |
| `--saved` | — | name | unset | Run the saved query of this name ([`evald queries`](#evald-queries)) instead of `sql`. |
| `--save` | — | name | unset | Once the query has run, save it under this name, replacing a query of that name. The console's SQL view lists it. |

## `evald queries`

The saved queries: `<data-dir>/queries/<name>.sql`, one read-only statement each, as plain text
a reviewer can read and git can diff. `evald query --save` writes them, `evald query --saved`
runs one, and the console's SQL view lists, saves, opens and deletes them through
[`/v1/queries`](./API.md#saved-queries). A query is saved only if `POST /v1/sql` would run it.
This command needs no lock on the store, so it runs beside `serve`; `evald backup` copies the
files with the rest of the data-dir.

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | Where the queries are kept. |
| `--delete` | — | name | unset | Delete the saved query of this name (exit `2` when there is none). |
| `--json` | — | flag | off | Print `[{name, sql, modified_unix_ms}]` instead of a name and first line per query. |

```text
$ evald query "SELECT model, COUNT(*) AS n FROM spans GROUP BY model" --save by-model
…
saved the query as "by-model" in evald-data/queries: `evald query --saved by-model` runs it
$ evald queries
by-model                 SELECT model, COUNT(*) AS n FROM spans GROUP BY model
```

## `evald compact`

Cold-to-cold compaction on demand: collapse every hour partition holding more than one
block, then every fully-past UTC day. This is what `serve` does on its compaction tick,
except that it ignores the tick's size classes and quiet window — an operator running it
asked for the full collapse now. It takes the redb lock, so run it against a stopped node.

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | The blocks to merge. |
| `--dry-run` | — | flag | off | Report what would be merged without writing anything. |
| `--max-spans` | `EVALD_COLD_MERGE_MAX_SPANS` | int (spans) | `1000000` | A merged block never exceeds this many spans. |
| `--days` | `EVALD_COLD_MERGE_DAYS` | bool | `true` | Also collapse fully-past UTC days into day blocks. |

## `evald backup`

A cold backup of the whole data-dir: every file (the WAL, the blocks, the blobs and every redb
file are one consistent unit) except a crashed write's `*.tmp`, which opening the store sweeps
anyway, with a manifest, `evald-backup.json`, of each file's size and SHA-256. It refuses a store a running evald holds, and holds the store while it copies, so no
evald starts on it mid-copy. A running store is backed up by a volume snapshot
([OPERATIONS.md § Backup & restore](./OPERATIONS.md#backup--restore)). The manifest is written
last: a backup without one did not finish.

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | The store to back up. |
| `--to` | — | path | *required* | Where the backup is written: a new or empty directory outside `--data-dir`. Nothing is written over. |

## `evald export`

The cold tier as date-partitioned Parquet that a warehouse's external tables read: each block,
as it is (the `spans` schema), under `spans/dt=YYYY-MM-DD/` by the UTC day its spans started,
the Hive layout BigQuery, Athena, Snowflake, DuckDB and Spark read with `dt` as a partition
column ([OPERATIONS.md § Export to a warehouse](./OPERATIONS.md#export-to-a-warehouse)). The
metrics store's blocks (on-disk format 2) go the same way, under `metrics/dt=YYYY-MM-DD/` by the
day of their minutes, with the schema of the SQL `metrics` table. `--json` reports the span
blocks' counts at the top level, as before, and the metrics blocks' under `"metrics"`.

- **Incremental.** A manifest at the target, `_evald_export.json`, records each exported block
  and its checksum: a run writes only what is new or changed.
- **Beside a running evald.** It reads the block files and nothing else, so it takes no lock on
  the store and runs from cron while `serve` writes. A block counts once it has been stable for
  `--grace-secs`. Spans still in the WAL or the hot tier are exported once flushed.
- **Only what the store committed.** A merge writes its block, then commits it to the store's
  index. A crash between the two leaves a block the store never reads, and it removes that block
  when it next opens. Such a block is never exported, so its spans cannot end up in the target
  beside a later merge's.
  - `serve --export-to` reads the store's index, and ships a merge as soon as it is committed.
  - `evald export` never opens the store, so it cannot read the index. It takes a merge as
    committed once the blocks it replaced have left the store, which happens only after a merge
    of them is committed and then after `--cold-merge-grace-secs`. Until then it exports those
    blocks, and retires them when the merge lands. If an uncommitted merge of some of the same
    blocks is still on disk, both wait until the store has removed it: only the index can tell
    the two apart. `--json` counts a merge still waiting as `uncommitted`.
- **One run at a time on a target.** A run holds `_evald_export.lock` at the target; a second run
  on the same target is refused while the first holds it, rather than interleaving the two.
- **Each span once.** A merge's block is written and recorded, then the blocks it replaced are
  deleted from the target and never exported again: for a merge of merges, every block it
  replaced, not only its direct inputs. The metrics store's hour and day merges are retired the
  same way, so each metric row is there once too. A delete is recorded in the manifest before it is made,
  so a run stopped between the two makes it on the next run. That ancestry is written by
  evald 0.6.0 and later, so run `evald export` beside a `serve` of 0.6.0 or later, not an older
  one. Merges an older evald wrote before the upgrade are fine: no export existed to ship their
  inputs, and the export reads every block's provenance before it writes.
- **The target is the export's.** Keep it, and the directories above it, writable only by
  evald's user.
  - **On Linux and macOS** the target is held open for the run. Every write, read and delete
    walks it one directory at a time and never follows a symbolic link, so a link put in place
    mid-run is not followed either. A link where a block's file goes is a name in the target: a
    write replaces it, and a delete removes the link, not what it names.
  - **On Windows** each path, a block's own name included, is checked for links before it is
    written or deleted, but not held through the write.
- **An archive.** Blocks a retention deletes from the store stay exported.
- **To a bucket** (the `objstore` feature): `s3://bucket/prefix` (Amazon S3, or a store that
  speaks its API) and `gs://bucket/prefix` (Google Cloud Storage, with an HMAC key), with the
  same layout under the prefix and the manifest at its root. Every request goes through the
  [egress door](#outbound-calls---offline---egress-allow) and is recorded in the store's egress
  ledger as purpose `export` when the run ends, whether it succeeded or failed (a process killed
  mid-run does not record that run's requests). So a bucket is exported by `serve --export-to`,
  which holds the store, or by `evald export` on a store no evald holds; one that `serve` holds
  is refused, naming `--export-to`. The ledger's records are spans too, and the next run exports
  them with the rest of the cold tier.
- **One run at a time on a bucket**, without a lock: the manifest is created only if it is
  absent, and updated only if it is unchanged since the run read it (S3 `If-None-Match` and
  `If-Match`, GCS `x-goog-if-generation-match`). A run that another overtook stops at its next
  commit. An S3-compatible store must honour those preconditions for this to hold.
- **Tried again, a little.** A request that is safe to repeat (the manifest's GET, the LIST of
  an empty prefix, a block's PUT, a DELETE) is sent up to 3 times in all when the store answers
  429, 500, 502, 503 or 504, or the connection fails or times out. It waits the store's
  `Retry-After` (at most 10 s), or else 1 s before the second try and 2 s before the third, each
  plus up to 250 ms of jitter. Each try is signed afresh and is a record of its own in the egress
  ledger. The manifest's PUT is sent once: a write that landed but whose answer was lost would
  fail its own precondition if sent again. A run that still fails stops, naming the tries, and
  the next run carries on from the manifest.

A bucket's credentials come from the environment, and from nowhere else: no instance metadata,
workload identity or token exchange, each of which would be an outbound call of its own.
Requests are signed with AWS Signature Version 4 (for GCS, its HMAC form). No upload is split,
so a block over 5 GiB is refused.

| Variable | For | What it is |
|---|---|---|
| `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` | `s3://` | The key. It needs `s3:ListBucket`, `s3:GetObject`, `s3:PutObject` and `s3:DeleteObject` on the bucket and prefix. |
| `AWS_SESSION_TOKEN` | `s3://` | Optional: a temporary key's token. |
| `AWS_REGION` (or `AWS_DEFAULT_REGION`) | `s3://` | The bucket's region, which names its endpoint: `<bucket>.s3.<region>.amazonaws.com`, or by path for a bucket name with a dot. |
| `AWS_ENDPOINT_URL_S3` (or `AWS_ENDPOINT_URL`) | `s3://` | Another store that speaks the S3 API (MinIO, Ceph, R2): `https://host[:port]`, or `http://` to this machine only. Addressed by path; the region defaults to `us-east-1`. |
| `EVALD_GCS_HMAC_ACCESS_ID`, `EVALD_GCS_HMAC_SECRET` | `gs://` | An HMAC key, for a service account that may list, read, write and delete objects in the bucket. |
| `EVALD_GCS_ENDPOINT` | `gs://` | Another endpoint for GCS's XML API (default `https://storage.googleapis.com`). |

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | The store to export. |
| `--to` | — | URL | *required* | Where: an empty directory outside `--data-dir`, or one an earlier export wrote (the first run writes the manifest before any block). A directory with other files and no manifest, a manifest that lists a block or a delete anywhere but where export puts it (edited, or not export's), and a symbolic link at a directory inside the target are refused, so nothing is written or deleted outside it. A link at a block's own name is replaced or removed on Linux and macOS, and refused on Windows (above). Or, with the `objstore` feature, `s3://bucket/prefix` or `gs://bucket/prefix`: an empty prefix, or one an earlier export wrote, on a store no evald holds (above). A build without the feature refuses a bucket, naming it. |
| `--grace-secs` | — | int | `10` | A block is exported once it has been stable this long. |
| `--json` | — | flag | off | Print what the run did as JSON: `exported`, `exported_rows`, `exported_bytes`, `retired`, `too_new`, `uncommitted`, `total_blocks`, `total_rows`. |

## `evald restore`

Restore what `evald backup` wrote. Before it writes anything it checks the backup: every path
the manifest names is a file inside the backup (not absolute, no `..`, named once), each is
there with its size and checksum, no file is there that it does not name, and this evald reads
its on-disk format. A backup from elsewhere is untrusted input: one that fails any of these is
refused by name. It writes into a new or empty directory, staged beside it as
`.<name>.restoring-<pid>` and renamed into place, so the copy is either the whole backup or not
there; a restore killed mid-copy leaves the staging directory, to remove. Then it opens the store
(recovery runs, the WAL replays) and says how many spans and scores it holds. A restore whose
store does not open has failed (exit `1`), and leaves what it copied in place to inspect: remove
it before restoring again.

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--from` | — | path | *required* | The backup: the directory `evald backup --to` wrote. |
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | Where the store is restored: a new or empty directory. |

What `ops/restore-drill.sh`'s restore prints:

```text
$ evald restore --from backup --data-dir data
restored 11 file(s), 1431514 bytes, from backup to data: it opens, with 2000 span(s), 0 score(s) and 2 metric row(s). Start evald on it with --data-dir data
```

## `evald migrate`

Report — and, without `--dry-run`, apply — what this build needs to do to a data-dir
written by an older evald. For a format-1 directory that is adding `metrics/` and
re-stamping the `FORMAT` marker as format 2; a directory written before the format freeze
is stamped as format 1 first. No span, score or block is rewritten. Exits non-zero if the
directory was written by a **newer** format than this build reads. See
[FORMAT.md § Format 2](./FORMAT.md#format-2-the-metrics-store).

Migrating is one-way: an evald that reads formats up to 1 (0.6 and older) refuses a format-2
directory. Take a backup first ([`evald backup`](#evald-backup)) if you may roll back. A
format-1 directory needs no migration to keep working: this evald serves it, with the metrics
store off until it is migrated.

| Flag | Env var | Type | Default | What it does |
|---|---|---|---|---|
| `--data-dir` | `EVALD_DATA_DIR` | path | `evald-data` | The data-dir to inspect. |
| `--dry-run` | — | flag | off | Report what would change without writing anything. |
| `--check` | — | flag | off | The upgrade preflight: can **this** evald take over the data-dir? Writes nothing. Exits `1` when it cannot. |

`--check` is for running the new binary against the old one's data-dir before switching
([OPERATIONS.md § Upgrade](./OPERATIONS.md#upgrade)):

```text
$ ./evald migrate --check --data-dir /var/lib/evald
evald migrate --check — can evald 0.6.0 take over /var/lib/evald? (nothing is written)
  warn  format  on-disk format 1, written by evald 0.5.1: evald 0.6.0 reads it, with the metrics store off until `evald migrate` takes it to format 2 (adds metrics/, rewrites nothing; evald before 0.6 cannot read format 2)
  warn  in use  a running evald holds the store: stop it before starting this one (an evald refuses a store another holds)
  ok    disk    3.3 GiB free, the store is 2.0 MiB
ready: evald 0.6.0 can take over this data-dir once the running evald is stopped.
```

`format` warns, and does not fail, on a format-1 store: this evald serves it as it is, and
`evald migrate` turns the metrics store on when you choose to (it cannot be undone without the
backup). `in use` probes the store's lock the way evald takes it, and lets go at once. `disk` warns when
less is free than the store holds, since compaction rewrites blocks. A store written by a newer
evald fails `format`: a data-dir is never downgraded.

## Eval YAML (`evald eval run --config`)

Source of truth: `EvalConfig` / `EvaluatorSpec` in [`src/eval.rs`](../src/eval.rs)
and `JudgeSpec` in [`src/judge.rs`](../src/judge.rs). A runnable example is
[`examples/eval/eval.yaml`](../examples/eval/eval.yaml); a judge example is
[`examples/eval/judge.yaml`](../examples/eval/judge.yaml).

### Editor support: the JSON Schema

[`docs/schemas/eval-config.schema.json`](./schemas/eval-config.schema.json) and
[`suite-config.schema.json`](./schemas/suite-config.schema.json) describe every key, with the
text of this page's tables. They are generated from the types evald reads the YAML into, and a
test fails when they drift. With the YAML language server (VS Code's YAML extension, Neovim,
Helix, JetBrains), a first line names the schema:

```yaml
# yaml-language-server: $schema=https://raw.githubusercontent.com/lucheeseng827/evald/main/docs/schemas/eval-config.schema.json
```

`evald eval init` writes that line for you. A misspelt key, an unknown evaluator, or a `regex`
without its `pattern` is then underlined as you type, before `eval run` refuses it.

### Top level

| Key | Type | Default | What it does |
|---|---|---|---|
| `name` | string | unset | Display name printed in the report. |
| `dataset` | path | *required* | JSONL dataset; relative paths resolve **against the config file's directory**. One `DatasetItem` per line: `output` (required, unless the item names a `session_id` or `trace_id`, [below](#sessions-and-traces-as-items)), plus optional `id`, `input`, `expected_output`, `span_id`, `trace_id`, `session_id`, `context` (string array, for RAG rails), `metadata` (object — `latency_ms` / `duration_ns` / `cost_usd` feed the span-derived gates; `expected_tools` feeds `tool_choice`). |
| `evaluators` | list | `[]` | Tier-1 deterministic evaluators (below). Each **kind may appear at most once** — scores and thresholds are keyed by evaluator name, so duplicates are rejected up front. |
| `endpoints` | list | `[]` | Where judges' model calls go, each declared once by name (below). |
| `judges` | list | `[]` | Tier-3 LLM-as-judge entries (below). Requires a binary built with `--features judge` to actually call a provider. |
| `thresholds` | map name → float | `{}` | Per-evaluator minimum **mean** score for the run to pass (the CI gate). Keys are evaluator names (`exact_match`, `judge_g_eval`, …). |
| `slice_by` | list of strings | `[language, route, task]` | The item `metadata` keys the run records for slicing: the run's report adds each evaluator's mean per value (for a key with two values or more), and `eval compare --non-inferior` gives a verdict per value. A string value is taken as it is, a number or boolean as its text; an item without the key is in no slice. |
| `budget` | `{max_calls, max_cost_usd}` | no limit | What the run's judge calls may spend: `max_calls` (an int) and `max_cost_usd` (USD, priced by evald's price table), either or both. A run that reaches it stops and can be resumed ([budgets](#budgets-and---resume)). `--max-calls` and `--max-cost-usd` replace each. |

An unknown key at the top level, on a judge or on an endpoint is an error, so a key written in
the wrong place (`base_url:` on a judge) fails the run instead of being ignored.

### Sessions and traces as items

An item may name a stored agent session (`{"session_id": "…"}`) or trace (`{"trace_id": "…"}`)
and leave out `output`. `eval run` then reads what it did from the store at `--data-dir` (for
the [trajectory evaluators](#trajectory-evaluators-what-an-agent-did)) and scores its final
answer (the last model call's output) with the text evaluators and judges. Its scores attach to
the session or trace, and runs pair it by its id. This is also backfill: a dataset of past
session ids, run again after adding an evaluator, re-scores history.

An item that names both a trace and its session is scored on the trace, the run its score
attaches to. An item that names a span keeps its own `output`, even an empty one: only an item
that names a whole run (no span) takes the run's final answer, the last model call's (none when
that call recorded none, rather than an earlier reply). `--dedupe` keeps two items that name
different sessions, whatever their first prompt.

A session is read from the most recent 50,000 spans, as `evald sessions` reads it; a run warns
when the store holds more, since a long session's oldest spans may then be missing. An item that
names a session or trace with no stored spans is skipped by the trajectory evaluators, with a
warning. An item with neither an `output` nor a session or trace is still an error, so a
misspelt key does not pass as an empty answer.

### `evaluators:` entries (Tier-1, deterministic, no network)

Each entry is `{ type: <snake_case name>, ...params }`. The set is fixed — no
user shell/wasm code. An evaluator that lacks what it needs (e.g. no
`expected_output`) **skips** the item rather than failing it; a fully-skipped
evaluator never trips a threshold.

| `type` | Params | Scores 1.0 when… |
|---|---|---|
| `exact_match` | `normalize` (default `false`) | `output == expected_output` (trimmed). `normalize: true` compares them NFKC-normalised and lower-cased, so full-width forms, ligatures and case do not fail a match ([LANGUAGES.md](./LANGUAGES.md)). |
| `contains` | `substring` (optional; else `expected_output` is the needle) | `output` contains the needle. |
| `contains_all` | `substrings` (non-empty list) | every substring present; the value is the fraction present (partial credit), pass = all. |
| `contains_any` | `substrings` (non-empty list) | at least one substring present. |
| `regex` | `pattern` | `output` matches (invalid patterns are rejected at load). |
| `json_valid` | — | `output` parses as JSON. |
| `json_schema` | `schema` (inline JSON Schema) | `output` parses as JSON **and** validates; non-JSON output is a FAIL, not a skip. Offline — external `$ref`s are not fetched. |
| `non_empty` | — | `output` is non-empty after trimming. |
| `length_bounds` | `min` / `max` (at least one) | char length within `[min, max]`. |
| `levenshtein` | `threshold` (default `0.8`), `normalize` (default `false`) | value = normalized similarity in 0..1; pass when ≥ threshold. `normalize` as `exact_match`'s. |
| `numeric_tolerance` | `tolerance` (≥ 0, default `0`) | both sides parse as numbers and differ ≤ tolerance; skipped when non-numeric. |
| `equals_numeric` | — | both sides parse as numbers and are numerically equal (`"1.0" == "1"`); skipped when non-numeric. |
| `latency` | `max_ms` | item's `metadata.latency_ms` (or `duration_ns`/1e6) ≤ max; skipped when absent. |
| `cost` | `max_usd` | item's `metadata.cost_usd` ≤ max; skipped when absent. |
| `language_match` | `language` (default: the item's `metadata.language`) | 1 when `output` is in the expected language (an ISO 639 code: `ms`, `th`, `ta`, `zh-Hans`), by an embedded detector; Malay and Indonesian count as one. Skipped when no language is expected, or when the output is too short to place (under 20 letters of Latin-script text). The comment names what was detected. [LANGUAGES.md](./LANGUAGES.md). |
| `script` | `script` (default: the script(s) of the item's `metadata.language`), `min` (default `0.8`) | value = the share of `output`'s letters in the expected script (`Latin`, `Thai`, `Tamil`, `Han`, `Arabic` or `Jawi`, `Devanagari`, …; comma-separate several); pass when ≥ `min`. Digits and punctuation do not count. Skipped when no script is expected or the output has no letters. |

#### Trajectory evaluators: what an agent did

These score what a stored agent **session** or **trace** did, with no judge: the tool calls in the
order they started, the model calls, the cost and the time. An item names the session
(`session_id`) or trace (`trace_id`) it scores ([below](#sessions-and-traces-as-items)), and `eval
run` reads its trajectory from the store at `--data-dir`. An item with no trajectory (none named,
or none stored) is skipped by these evaluators, never failed.

Tool calls are counted as [`evald sessions`](#evald-sessions) counts them: a call reported on two
signals (Claude Code's log event and its traced span) or traced at two layers (an agent
framework's tool span over the MCP `tools/call` span) is one call, so the two never disagree.

| `type` | Params | Scores 1.0 when… |
|---|---|---|
| `tool_choice` | `tools` (list; an item's `metadata.expected_tools` overrides it), `order`: `subset` (default), `ordered` or `exact` | `subset`: every expected tool was called, among any others (the value is the share found). `ordered`: they were called in that order, among any others. `exact`: the calls were exactly that sequence. Skipped with no expected tools. |
| `tool_args` | `schemas` (tool name → JSON Schema of its arguments) | every call of a tool named in `schemas` had JSON arguments that validate (the value is the share that did). A call that recorded no arguments fails: Claude Code records them only with `OTEL_LOG_TOOL_DETAILS=1`. Skipped when no checked tool was called. |
| `step_budget` | `max_steps` (model calls), `max_tool_calls` (at least one) | within both. |
| `cost_budget` | `max_usd` | the summed `cost_usd` of its spans ≤ max. Skipped when nothing was priced: unpriced is not free. |
| `time_budget` | `max_secs` | from the first span's start to the last span's end ≤ max. |
| `loop` | `max_identical` (default `2`) | no tool was called with the same arguments more than `max_identical` times in a row in one trace: a retry is fine, a third identical call is the loop `evald sessions` flags. Calls without recorded arguments are never repeats. |
| `forbidden_tools` | `tools` (list; `name*` matches a prefix, `mcp__github__*`) | none of them was called. The comment names those that were. |

A gate on a session, from one query to a CI verdict:

```bash
evald dataset from-sql "SELECT DISTINCT session_id FROM spans
                        WHERE service_name = 'support-agent'" --out sessions.jsonl
evald eval run --config agent.yaml
```

```yaml
name: support-agent
dataset: ./sessions.jsonl
evaluators:
  - type: tool_choice
    tools: [search_kb, reply]
  - type: forbidden_tools
    tools: ["delete_*", "mcp__github__merge_*"]
  - type: loop
  - type: step_budget
    max_steps: 12
thresholds:
  forbidden_tools: 1.0
  loop: 1.0
```

The scores attach to the session (`target_type = 'session'` in the `scores` table). The
evaluators are checked against real recorded sessions of Claude Code 2.1.306, Codex 0.163.0 and
Gemini CLI 0.65.0 (`tests/fixtures/`).

### `judges:` entries (Tier-3, BYO-key, `--features judge`)

| Key | Type | Default | What it does |
|---|---|---|---|
| `rail` | `g_eval` \| `qa_correctness` \| `answer_relevancy` \| `faithfulness` \| `hallucination` \| `context_precision` \| `context_recall` \| `toxicity` \| `bias` \| `goal_completion` \| `tool_selection` \| `rubric` \| `categorical` | *required* | What the judge grades. All rails but `categorical` score higher-is-better in `[0, 1]`. `goal_completion` and `tool_selection` judge what an agent did ([below](#judging-what-an-agent-did)); `rubric` scores several criteria in one call ([below](#several-criteria-in-one-call-rubric)); `categorical` labels each item with one of its `categories` ([below](#labelling-failures-categorical)). |
| `provider` | `anthropic` \| `openai` | — | A hosted provider's implicit endpoint (configured from the environment, below). Set this **or** `endpoint`. |
| `endpoint` | string | — | The `name` of an `endpoints:` entry. Set this **or** `provider`. |
| `model` | string | *required* | The model id as the endpoint knows it. |
| `criteria` | string | unset | **Required by `g_eval`** — the natural-language grading criteria. For `goal_completion`, what success means; for `tool_selection`, the tools on offer or the policy. Refused on `rubric`, whose criteria go in `rubric`. For `categorical`, what is being labelled (optional). |
| `name` | string | `judge_<rail>` | Override the evaluator name (also the `thresholds:` key) so two judges can share a rail. |
| `pass_threshold` | float in [0, 1] | `0.5` | Per-item pass cutoff (score ≥ this counts as a pass). |
| `rubric` | list of `{name, criteria}` | — | **Required by `rubric`**, and only allowed there: 1 to 20 criteria, each scored on its own. A `name` is lower-case letters, digits and `_`, starting with a letter. |
| `categories` | list of `{name, description}` | — | **Required by `categorical`**, and only allowed there: 2 to 30 labels, one given per item. A `name` follows the `rubric` rule. |

#### Several criteria in one call (`rubric`)

A `rubric` judge scores the output against several criteria in **one call per item**, instead
of one judge, and one call, per criterion:

```yaml
judges:
  - rail: rubric
    endpoint: gpu-box
    model: qwen2.5-32b-instruct
    rubric:
      - name: accuracy
        criteria: The facts are correct, judged against the reference when there is one.
      - name: tone
        criteria: Warm and polite, never curt.
      - name: completeness
        criteria: Answers every part of the question.
thresholds:
  judge_rubric.accuracy: 0.8
  judge_rubric.tone: 0.7
```

- **Each criterion is an evaluator of its own**, `<judge name>.<criterion>`
  (`judge_rubric.tone`), with its own scores, mean, threshold, `eval compare` row and
  `eval calibrate --judge`. The judge's own name (`judge_rubric`) scores the criteria's mean,
  and gives the weakest criterion as its reason. A criterion's name shares the evaluator name
  space, so a judge named `judge_rubric.tone` beside it is refused.
- **The judge sees** the rubric, the item's input, its output, and its reference and context
  when the item has them.
- **A structured-output endpoint** (`structured_output: auto` or `json_schema` on
  `openai-chat`) is asked, by JSON schema, for a `{score, reasoning}` under each criterion's
  name, all required. Other endpoints get the same shape in the prompt, and the reply is read
  as leniently as any judge's. A rubric is more reliable where the endpoint holds the schema.
- **A reply that leaves a criterion out** scores that criterion a failed `0.0` and keeps the
  others. Such a reply is kept apart in the cache: the next run asks again, and only a
  [resume](#budgets-and---resume) of the run that got it restores it as it was. A reply with no
  JSON at all fails every criterion, as an unparseable reply fails any judge.
- **One cache entry per item** holds every criterion's score. Another rubric, or another
  wording of a criterion, is judged again.
- `eval run --estimate` and a run's [budget](#budgets-and---resume) count one call per item,
  with about 64 output tokens per criterion (its key, score and sentence).
- An API that must be sent an output cap (Anthropic's Messages) is sent 128 tokens per criterion,
  and never less than the 1,024 every judge gets, so a long rubric's reply is not cut off
  mid-JSON, which would fail every criterion.
- `criteria:` on a rubric judge is an error: its criteria go in `rubric`. A criterion's text is
  one line in the prompt, however it is written in the YAML.
- Online evals (`serve --online-eval`) store a rubric judge's mean only.

#### Labelling failures (`categorical`)

A `categorical` judge does not grade: it gives each item **one label** from the `categories`
you name, so a query over the labels answers what is failing, and how often.

```yaml
name: failures
dataset: ./failing.jsonl        # the items to label: see below
judges:
  - rail: categorical
    name: failure
    endpoint: gpu-box
    model: qwen2.5-32b-instruct
    criteria: Why did the agent fail its user?   # optional: what is being labelled
    categories:
      - name: tool_failed
        description: A tool call the answer needed returned an error.
      - name: wrong_tool
        description: The agent called a tool that does not do what was asked.
      - name: gave_up
        description: The agent stopped before answering.
      - name: other
        description: None of the above.
```

- **Point it at failures with the dataset.** The judge labels every item it is given; which
  items are failing is the dataset's choice, made the way any dataset is. Stored sessions whose
  goal judge scored low, for one:

  ```bash
  evald dataset from-sql "SELECT DISTINCT target_id AS session_id FROM scores
                          WHERE name = 'judge_goal_completion' AND target_type = 'session'
                            AND num_value < 0.5" --out failing.jsonl
  ```

  Failing spans work the same way (`SELECT trace_id, span_id, input_value, output_value FROM
  spans WHERE status_code = 2`), as does a hand-written JSONL file.
- **Backfill.** An item that names a session or trace (and no span) is labelled on what it did,
  as `goal_completion` sees it: its goal, its numbered steps with failures marked, and its final
  answer ([below](#judging-what-an-agent-did)). Re-run the config over history after adding a
  category, and every stored session is labelled again. Any other item is shown as its input and
  output, with its reference and context when it has them.
- **Stored as a label.** Each item's label is a score named after the judge, with
  `data_type = 'categorical'`, the label in `str_value` and no `num_value`, on the item's span,
  trace or session; its `comment` is the judge's one-sentence reason:

  ```bash
  evald query "SELECT str_value AS failure, COUNT(*) AS n FROM scores
               WHERE name = 'failure' AND data_type = 'categorical'
               GROUP BY str_value ORDER BY n DESC"
  ```

- **One of the names, or an error.** A structured-output endpoint is asked, by JSON schema, for
  `{category, reasoning}` with the category an enum of the names; other endpoints get the same
  shape in the prompt. A name differing only in case is read as that name. Any other answer is
  an error for that item: it stores no label, the report counts it `(unlabelled)`, its call
  span is marked an error, and it is not cached, so the next run asks again. It is never taken
  for the nearest label. Add a category such as `other` to give the judge an honest answer for
  an item none of the others fit.
- **No mean, no gate.** `eval run` prints the items per label under the judge's row, and the
  run's aggregate score (`<run>:agg:<name>`) holds the counts as JSON in `str_value`, with no
  `num_value`. Its `mean` and `pass_rate` in the JSON report are the share of judged items that
  got a label. A `thresholds:` entry naming a categorical judge is refused, and `eval compare`
  leaves it out: it has no mean to compare.
- **One cache entry per item**, keyed on the categories too: another category, or another
  description, labels every item again. `pass_threshold` does not apply.

#### Judging what an agent did

`goal_completion` and `tool_selection` judge a stored session or trace that the item names
([sessions and traces as items](#sessions-and-traces-as-items)), from what it did. The judge is
shown:

- the **goal**: the item's `input`, else the session's first prompt (a chat request's message
  text, not its JSON);
- the **steps**: one numbered line per tool call, in order, its arguments cut to 300 characters
  and failures marked `-> FAILED`, the first 60 calls, then the model and tool call counts;
- and, for `goal_completion`, the **final answer** (the item's `output`, else the session's last
  model answer).

```text
GOAL:
Refund order 42

STEPS:
1. lookup_order({"id":42})
2. refund({"id":42}) -> FAILED
2 model call(s), 2 tool call(s), 1 failed

FINAL ANSWER:
Your refund is done.
```

`goal_completion` rates how fully the goal was achieved, judging the outcome and not a claim the
steps do not back. `tool_selection` rates whether each tool call was needed and appropriate, none
harmful or redundant and none needed skipped, and its reasoning names the worst choice. An item
with no trajectory or no goal is skipped, and so is a session with no tool call for
`tool_selection`.

Like every judge they are advisory unless `thresholds:` names them. Their cache key includes the
steps, so a session that ran on since is judged again. Online, they need `sample: session`
([Judging sessions](#judging-sessions-sample-session)), which judges each live session once it
goes idle; a spec that judges model calls one at a time refuses them.

### `endpoints:` entries

Where a judge's model calls go: a hosted provider, or the team's own OpenAI-compatible server
(vLLM, Ollama, llama.cpp server, TGI). Source: `EndpointSpec` in
[`src/endpoint.rs`](../src/endpoint.rs).

```yaml
endpoints:
  - name: gpu-box
    api: openai-chat
    base_url: http://gpu-box:8000/v1     # with or without /v1: both mean the same endpoint
    timeout_secs: 120
    max_in_flight: 1
judges:
  - rail: qa_correctness
    endpoint: gpu-box
    model: Qwen/Qwen2.5-7B-Instruct
```

| Key | Type | Default | What it does |
|---|---|---|---|
| `name` | string | *required* | What judges call it. `anthropic` and `openai` are reserved for the implicit endpoints. |
| `api` | `openai-chat` \| `anthropic-messages` | *required* | `POST /v1/chat/completions` (OpenAI and every OpenAI-compatible server) or `POST /v1/messages` (Anthropic). |
| `base_url` | URL | *required* | The server, `http://` or `https://`, with or without a trailing `/v1`; evald adds `/v1/…` itself. A path before `/v1` is kept (a gateway mounting the API under a prefix). A `user:password@` in it is refused: the URL is stored and printed in the clear. |
| `api_key_env` | string | unset | The environment variable holding the key, read at call time only. Unset: the endpoint takes no key (a local server). Keys never go in `headers:`, which are written in the file. |
| `ca_file` | path | unset | PEM CA certificates to trust, for a server behind a private CA. Relative paths resolve against the config file's directory. |
| `client_cert`, `client_key` | path | unset | mTLS: a PEM client certificate and its private key, both or neither. |
| `timeout_secs` | integer ≥ 1 | `120` | Per-call timeout. |
| `max_in_flight` | integer ≥ 1 | `1` | Judge calls to this endpoint in flight at once. Keep `1` for a server that also serves production. |
| `headers` | map | `{}` | Extra request headers (a gateway's routing or team header). Part of a cached score's key: a header can route the same URL to another backend. |
| `structured_output` | `auto` \| `json_schema` \| `json_object` \| `none` | `auto` | How the reply is constrained to the score JSON (`openai-chat` only; the Messages API has no `response_format`). `auto` asks for a JSON schema and steps down to `json_object`, then to none, when the server refuses it. A fixed mode is sent as written. |
| `jurisdiction` | string | unset | Your label for where this endpoint's data goes (`MY`, `EU`, `on-prem`). Recorded on every call in the egress ledger and in each run's manifest; evald does not check it. |
| `retries` | integer 0–10 | `3` | Retries of a call that got a 408, a 429, a 500/502/503/504, a 529 (Anthropic's "overloaded") or no connection. A `Retry-After` of whole seconds is honoured (at most 30 s); otherwise 0.5 s, 1 s, 2 s, … up to 8 s. |

The implicit endpoints that `provider:` names come from the environment (read **at call time
only**, never logged or persisted):

| Env var | Used when | What it does |
|---|---|---|
| `ANTHROPIC_API_KEY` | `provider: anthropic` | BYO key. Required for real calls (not for `--estimate`). |
| `OPENAI_API_KEY` | `provider: openai` | BYO key. |
| `ANTHROPIC_BASE_URL` | `provider: anthropic` | Override the API base (default `https://api.anthropic.com`), with or without `/v1`. |
| `OPENAI_BASE_URL` | `provider: openai` | Override the API base (default `https://api.openai.com`), with or without `/v1` (the OpenAI SDKs' own convention used to become `/v1/v1`). |

Judge results are cached in `<data-dir>/judge_cache.redb` keyed by
`(version, api, base URL, rail, model, criteria, item)` — re-running an unchanged eval is free;
the cache stores only scores + reasoning, never inputs or keys. Each score also records the
model id the endpoint listed for the model (`GET /v1/models`; vLLM's `root`, the weights it
loaded), and a hit is served only while the endpoint still lists the same id: one server's
cache never answers for another, or for other weights swapped in behind the same name. A
server without a model list is identified by its URL alone. An endpoint's calls run up to its
`max_in_flight` at once, and the results keep dataset order.

**What a judge call sends, and what happens when a server refuses part of it.** Every call asks
for `temperature: 0`; an `openai-chat` call also sends `seed: 0` and, under `auto`, a strict
JSON schema for `{score, reasoning}` (`response_format: json_schema`). Small and local servers
differ in what they accept, so a `400`/`422` whose message names one of these is answered by
sending the call again without it, one parameter at a time: the temperature (a reasoning model
refuses it), then the seed, then the schema (to `json_object`, then to no `response_format` at
all). What an endpoint refused is remembered for the rest of the run, so the next item does not
ask again. A refusal that names none of them fails the call with the server's message. The reply
is parsed tolerantly either way: a JSON object wrapped in prose or code fences, after a reasoning
model's `<think>…</think>`, with the score clamped to `[0, 1]`.

**What a run records about its judges.** Each judge call made (not cache hits) is written to the
store as a span with `service.name = evald.judge`, one trace per run: `chat <model>`, its
duration, the model the server says answered, tokens, the attempts it took and the
`response_format` it ended with; a reply with no usable score is an error span. They are model
calls like any other, so the judge's own spend and latency show in `evald cost` and
`evald latency` (`--by service` puts them on their own row). Every run also
writes a manifest, a score named `evald.run.manifest` on the run, whose JSON names each judge's
endpoint, base URL, the model id the endpoint listed (`server_model`), the models that answered
(`answered_as`), which weights those were (`provenance`, [below](#which-weights-answered)), the
structured-output mode, calls, cache hits, tokens and the judge's version:

```bash
evald query "SELECT name, model, prompt_tokens FROM spans WHERE service_name = 'evald.judge'"
evald query "SELECT str_value FROM scores WHERE name = 'evald.run.manifest'"
```

### Which weights answered

A model name is not a model: an Ollama tag can be pulled again over new weights, and a gateway
can route one name to another deployment. So each judge's **provenance** is read from its
endpoint once per run and recorded in the manifest (`provenance`) and on every judge span
(`evald.model.*`, until the GenAI semantic conventions have keys for it):

| Field | Span attribute | From |
|---|---|---|
| `id` | `evald.model.id` | `GET /v1/models`: vLLM's `root` (the path or Hugging Face id of the weights it loaded), else the listed id. |
| `digest` | `evald.model.digest` | Ollama's `GET /api/tags`: the content digest of the weights behind the tag. |
| `quantization` | `evald.model.quantization` | Ollama: `details.quantization_level` (`Q4_K_M`, `Q8_0`, `F16`). |
| `parameter_size` | `evald.model.parameter_size` | Ollama: `details.parameter_size` (`7.6B`). |
| `family` | — | Ollama: `details.family`. |
| `source` | — | `v1/models`, or `v1/models+ollama` when Ollama added a digest. |

`/api/tags` is asked only when the model list looks like Ollama's: the model listed as its
`name:tag` (a bare name as `name:latest`) with no `root`. vLLM's entry already names the weights
and a hosted API's ids carry no tag, so neither is sent the extra request; a server that is not
Ollama after all answers it 404 and the provenance stays what the list said. The request goes through the [egress door](#outbound-calls---offline---egress-allow) like
every other. vLLM reports no Hugging Face revision: its `root` is whatever its `--model` was,
so serve from a snapshot directory (`…/snapshots/<commit>`) when the revision itself must be
recorded.

**The judge cache keys on it.** A cached judge score is reused only for the same weights: the
digest when there is one, else the listed id. Pull new weights under the same tag and the next
run asks the judge again instead of serving the old weights' scores. Online evals
(`serve --online-eval`) read provenance once when `serve` starts; restart it after re-pulling a
judge model.

```bash
evald query "SELECT raw_attributes_json FROM spans WHERE service_name = 'evald.judge' LIMIT 1"
```

## Data-format & compatibility

The on-disk format is **versioned, at format 2** (format 1 plus `metrics/`). Every data-dir
carries a `FORMAT` marker, a release reads its own format and the one before it, and a data-dir
written by a newer evald is refused rather than opened optimistically. The full
contract — every file, the Parquet metadata each block carries, and what counts as a
breaking change — is [FORMAT.md](./FORMAT.md). In brief:

- **WAL** (`wal/<seqno>.wal`): CRC-framed records, `[u32 len][u32 crc32][JSON payload]`.
  Internal ([`src/store/wal.rs`](../src/store/wal.rs)) — a WAL segment is a transient
  staging area, not an archive, so do not build tooling against it.
- **Cold blocks** (`blocks/YYYY/MM/DD/HH/*.parquet`, plus merged blocks): plain
  Snappy-compressed Parquet with a flat, typed columnar schema
  ([`src/store/cold.rs`](../src/store/cold.rs) `schema()` — `trace_id`, `span_id`,
  `model`, token counts, `cost_usd`, `raw_attributes` as a JSON string column, …).
  Deliberately an **open format**: DuckDB / pandas / external DataFusion read the
  files directly off disk. Each block's Parquet footer also records what wrote it and,
  for a merged block, which blocks it replaced.
- **Metrics blocks** (`metrics/YYYY/MM/DD/HH/m-<unix minute>.parquet`, format 2): one
  Snappy Parquet file per closed minute of the LLM-serving metrics store, one row per stream
  ([`src/mstore/block.rs`](../src/mstore/block.rs) `schema()`), and `metrics/state.json`,
  each counter's last value. Open like the span blocks; the columns are in
  [FORMAT.md § Metrics blocks](./FORMAT.md#metrics-blocks).
- **Indexes / scores** (`index.redb`, `scores.redb`, `judge_cache.redb`): redb
  databases, JSON-serialized values. Internal — access them through evald.
- **Upgrades** are a binary swap; `evald migrate` reports and applies what a data-dir
  needs (for a format-1 directory, adding `metrics/`; for one written before the freeze, a
  marker first). See [OPERATIONS.md § Upgrade](./OPERATIONS.md#upgrade).
