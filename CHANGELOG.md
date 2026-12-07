# Changelog

All notable changes to evald are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); the project aims to
follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.6.1] - 2026-12-07

A fix release for Windows: 0.6.0 could not open a fresh data-dir there. Nothing changes on Linux
or macOS, and the on-disk format is unchanged.

### Fixed
- **On Windows, `evald serve` starts on a fresh data-dir, and writes metrics blocks and blobs.**
  0.6.0 refused with `failed to open store at <dir>: Access is denied. (os error 5)`: it flushed
  the new `FORMAT` marker to disk through a read-only handle, which Windows does not allow (only
  a handle opened for writing can be flushed there). The metrics store's blocks and merges were
  flushed the same way, and the blob store fsynced its directory, which Windows cannot open as a
  file, so an offloaded payload stayed inline. Each is now flushed through a handle opened for
  writing, and the directory fsync, as elsewhere in evald, runs on Unix only. Linux and macOS
  behave as before.

## [0.6.0] - 2026-12-07

0.6 is the loop from a production failure back to a test: datasets cut from what failed, agent
sessions judged on what they did, failures labelled by kind, PR feedback from CI, monitors, a
review queue, and a coding agent that can curate all of it over MCP. It also ships the first part
of the 0.7 plan, the LLM-serving metrics store (`POST /v1/metrics`, `latency --server-state`,
`cost gpu-rate --measured`), which brings **on-disk format 2**.

**Upgrading.** 0.6.0 serves a 0.5 data-dir as it is (format 1), with the metrics store off. To
turn the metrics store on, take a backup and run `evald migrate`, once you no longer need to roll
back: 0.5 cannot open a format-2 data-dir ([OPERATIONS.md](./docs/OPERATIONS.md#upgrade)).
`evald migrate --check` says beforehand whether this binary can take the data-dir over.

### Changed
- **The built-in price table is refreshed** to LiteLLM `9ab2a1fc` (2026-12-06): 4,791 models,
  995 added, 145 repriced and 2 dropped upstream since 0.5.1's table. A model upstream dropped
  is no longer priced unless an operator's `--price-table` names it.

### Added
- **The `categorical` judge rail: what is failing, and how often** (ROADMAP-0.6 item 5.7,
  step 1) ([CONFIG.md](./docs/CONFIG.md#labelling-failures-categorical)).
  - `rail: categorical` with `categories:`, 2 to 30 `{name, description}`, gives each item one
    label. `criteria:`, if set, says what is being labelled.
  - **Stored as a label.** Each item's label is a score with `data_type = 'categorical'`, the
    name in `str_value` and the judge's reason in `comment`, on the item's span, trace or
    session. `GROUP BY str_value` counts the failures by kind.
  - **Backfill.** An item that names a stored session or trace is labelled on its goal, its
    steps and its final answer, as `goal_completion` sees it. Which items are failing is the
    dataset's choice: `dataset from-sql` over low scores or errored spans.
  - **One of the names, or an error.** A structured-output endpoint is asked for the name by a
    JSON schema enum. Any other answer stores no label, counts as `(unlabelled)` in the report,
    marks its call span an error and is not cached. It is never read as the nearest label.
  - **No mean, no gate.** The run's aggregate counts the labels (JSON in `str_value`, no
    `num_value`), so `eval compare` leaves it out. A threshold on a categorical judge is
    refused. The JSON report's evaluator entry gains `labels`, for this rail only,
    and the Markdown report (the PR comment) shows the labels and their counts in place of a
    mean.
  - Online evals store the label too, on the span or the session.
- **The 1.0 freeze review covers 0.7, and the deprecation policy is written** (ROADMAP-0.8
  item 5.2).
  - **`docs/STABILITY.md`** now holds four more surfaces:
    - the on-disk format, now format 2 (it still said 1);
    - metrics intake: the default name patterns, refusals counted, names stored as sent;
    - the serving metrics `latency --server-state` and `cost gpu-rate --measured` read, pinned
      to the vLLM, TGI, llama.cpp and dcgm-exporter versions they were read from;
    - the export layout: `spans/` and `metrics/` by `dt`, and the `evald.export/v1` manifest.
  - **`tests/fixtures/surface/metrics.txt`**, recorded by `tests/surface.rs`, freezes those
    patterns and names. Dropping a name a server still sends now fails the build.
  - **No `gen_ai.*` metric is read by meaning, so none is pinned.** The GenAI metrics have no
    release (`semantic-conventions-genai`), and they are stored as sent.
  - **The deprecation policy.** evald's own surface keeps its old spelling beside the new one,
    warns on stderr, is listed in the release notes, and is removed only in a major version.
  - **Nothing is deprecated, so nothing is removed before 1.0.** No evald surface had been
    deprecated: the CLI, HTTP, SQL and metrics fixtures, the variables, the schemas and every
    release's notes were checked.
  - **The semconv keys the conventions deprecated are read for all of 1.x.** That covers
    `gen_ai.system`, the `*_prompt_tokens` names, and the plain and indexed prompt and
    completion: the OTel GenAI instrumentations still emit them by default.
  - **An export manifest that omits a defaulted field still reads**, as one written before a
    field is added must, and a test holds it.
  - **Every serving metric name recorded as read is read**: a test sends each one alone and
    checks the minute's row, so a reader that stopped using a name fails, not only the fixture.
    DCGM's older `DCGM_FI_PROF_GR_ENGINE_ACTIVE` and llama.cpp's two names had no test.
- **The LLM-serving metrics store, and on-disk format 2** (ROADMAP-0.7 item 4.1, part 1)
  ([API.md](./docs/API.md#post-v1metrics), [FORMAT.md](./docs/FORMAT.md#format-2-the-metrics-store)).
  - `POST /v1/metrics` and the gRPC `MetricsService` take OTLP metrics: what vLLM, TGI and
    llama.cpp servers and the DCGM GPU exporter publish, scraped by a Collector, and the OTel
    GenAI SDK metrics. Only allowlisted names are kept (`vllm:*`, `tgi_*`, `llamacpp:*`,
    `DCGM_FI_*`, `gen_ai.*`, and `serve --metrics-allow`); the rest are acknowledged and
    dropped.
  - Each stream becomes one row per minute: a gauge's last value, minimum and maximum; a
    counter's increase, from the cumulative totals it is sent as, with restarts counted from
    zero; a histogram's increase in count, sum and each bucket; a summary's count and sum. A
    minute closes 15 s after it ends into a Parquet block under `metrics/`, after a checkpoint
    of each counter's last value, so a restart picks every counter up where it was.
  - Acknowledged at the buffer, not a WAL: a crash loses the minutes still open (about
    75 seconds of samples) and never counts an increase twice; a cumulative counter's next point carries
    their increase. A clean stop writes them, and exits non-zero if it could not. A resent
    point changes nothing, delta points included.
  - Bounded: `--metrics-max-streams` (default 1000 a source a day) and `--metrics-max-sources`
    (256 a day). Points refused for a cap, for being late, ahead of the clock, malformed or of an
    unsupported type come back in OTLP `partial_success`; every point is counted in
    `evald_metric_points_total{outcome}`, and the writes in `evald_metric_*` on `/metrics`.
  - **On-disk format 2** is format 1 plus `metrics/`. A format-1 data-dir is served as it is,
    with the metrics store off, and the metrics doors say to run `evald migrate`, which adds
    `metrics/`, re-stamps the marker and rewrites nothing. 0.5 cannot open a format-2 data-dir,
    so migrate after a backup, once rollback is behind you. A data-dir with no marker is now
    stamped as format 1, not the current format.
  - Merging, `--metrics-retention` and export came in part 2b; `latency --server-state` and the
    Collector's metrics pipeline in part 3a; and `cost gpu-rate --measured` in part 3b, below.
- **Latency beside the servers' state, and the Collector that feeds it** (ROADMAP-0.7
  item 4.1, part 3a) ([API.md](./docs/API.md#latency-beside-the-servers-state),
  [INFERENCE-SERVERS.md](./docs/INFERENCE-SERVERS.md#server-state)).
  - `evald latency --server-state [--since 24h]` puts each minute's LLM calls by model, slowest
    p95 first, beside the peak in that minute of:
    - the KV cache (`vllm:kv_cache_usage_perc`);
    - requests running and waiting (vLLM's, TGI's and llama.cpp's gauges);
    - GPU busy: the busiest GPU's graphics-engine share, under DCGM's 4.9 and older names, or
      for a GPU that reports none, its utilisation.

    A server that labels no model (TGI, llama.cpp) stands in for a model only in a minute when
    no labelled server reports it. `--json` adds them as `server_state`. API.md gives the SQL join of p95 and KV cache by
    minute, and a test runs it word for word.
  - `ops/stacks/vllm` scrapes vLLM's and the GPUs' metrics into evald:
    - the Collector's contrib distribution, with a `prometheus` receiver and a `filter` that
      keeps only `vllm:*` and `DCGM_FI_*`;
    - dcgm-exporter 4.9.0 on the GPUs.

    The smoke stack adds a CPU stand-in for the exporter. `ops/stacks/smoke.py vllm-cpu` now
    checks that both servers' series reach evald, none is refused, and the calls join the KV
    cache by minute.
  - The 0.7 plan's success criteria, as tests:
    - S7.1: `tests/server_state.rs`, Collector-shaped vLLM, TGI and DCGM metrics through the
      store to `--server-state` and the documented join.
    - S7.3: the day budget, now asserted on the store as built. A day of one vLLM server and an
      8-GPU node's exporter, written by the store's block writer and collapsed by its day merge,
      is 4.16 MiB against the 6 MiB budget.
    - S7.4: `tests/metrics_round_trip.rs`, a format-1 store through `evald migrate`, `backup`,
      `restore` and `export` with its metrics.
- **The GPU bill by model, from measured busy time** (ROADMAP-0.7 item 4.1, part 3b)
  ([CONFIG.md](./docs/CONFIG.md#measured-busy-time)).
  - `evald cost gpu-rate --measured` splits what the GPUs cost over a window across the models
    named, by how busy DCGM says the GPUs were, rather than by their tokens. It prints each
    model's busy GPU-hours, share, cost and its own per-token rate, then a `--price-table`
    overlay with an entry for each.
  - Each GPU's busy share in a minute is its graphics engine's, else its utilisation. A minute's
    busy time goes to the models by their calls' time in flight in it, clipped to the minute.
    Calls of a model not named, such as a hosted API's, take no share. Idle time, and busy time
    with none of the models' calls in flight, are spread the same way, so the costs sum to the
    bill.
  - It says so when much of the busy time had no named model's calls in flight, when DCGM
    reports a different number of GPUs from `--gpus`, and when it reports less than 90 % of the
    window.
  - S7.2, the 0.7 plan's last success criterion, as a test: `tests/gpu_rate_measured.rs`. Two
    nodes' exporters (4.9 and older) and two models' calls, beside a hosted model's: the costs
    sum to the bill, split by the measured busy time.
- **The metrics store, merged, kept for a window, and exported** (ROADMAP-0.7 item 4.1,
  part 2b) ([FORMAT.md](./docs/FORMAT.md#metrics-blocks)).
  - A past hour's minute blocks merge into one hour block (`h-<unix hour>.parquet`), and a past
    day's blocks into one day block (`d-<unix day>.parquet`), checked every minute. A period
    merges once it can gain no more blocks: its last minute has closed and its close time has
    passed. A store then holds about a block per past day rather than 1,440, and a row is
    rewritten at most twice.
  - The metrics store has no index, so a merged block names everything it replaced in its footer
    (`evald.merged_from`: its inputs and theirs, as span merges do), and a block it names is not
    read. The merge is
    written whole before anything is removed, and its inputs stay for at least
    `--cold-merge-grace-secs`, so a query reads each row once at every moment, a crash included.
    A day merge opens its inputs one at a time, so a day never merged by hour (up to 1,440
    minute blocks) merges under an ordinary descriptor limit.
  - `serve --metrics-retention` (default `30d`, `off` keeps everything) removes blocks whose
    minutes all predate the window. Unlike span `--retention`, it is on by default, as the 0.7
    plan set it.
  - `evald export` and `serve --export-to` write the metrics blocks to `metrics/dt=YYYY-MM-DD/`,
    beside `spans/`, and retire the blocks a merge replaced from the target. `--json` keeps the
    span blocks' counts at the top level and adds the metrics blocks' under `"metrics"`.
  - `/metrics` adds `evald_metric_merges_total`, `evald_metric_merged_blocks_total`,
    `evald_metric_blocks_removed_total{reason}`, `evald_metric_bytes_removed_total{reason}`,
    `evald_metric_maintenance_failures_total` and the gauge `evald_metric_blocks`.
  - The format-2 fixture gains the hour block that merges its two minutes, beside them as a
    merge's grace leaves them. The rest of the fixture is byte for byte as recorded. Format 2 is
    not yet released, so this extends its definition without a bump.
- **The metrics store, read and kept** (ROADMAP-0.7 item 4.1, part 2a)
  ([API.md](./docs/API.md#spans-beside-the-servers-state)).
  - SQL `metrics`: one row per stream per closed minute, read from the store's blocks, in
    `POST /v1/sql`, `evald query`, monitors and MCP alike. It joins `spans` on the minute
    (`CAST(start_unix_nano / 60000000000 AS BIGINT) * 60 = minute_unix`) and the model, so each
    minute's calls sit beside the server's state in it. Empty on a format-1 data-dir.
  - `evald backup` and `evald restore` carry the metrics store, its checkpoint included, and
    restore reports the metric rows it put back. The restore drill posts a minute of vLLM
    metrics before the backup and fails unless every row comes back.
  - `tests/fixtures/format-v2/` is a committed format-2 data-dir: the span store of the
    format-1 recording, plus two closed minutes of a gauge, a counter and a histogram and the
    checkpoint. `tests/format_freeze.rs` reads it on every run, and a counter resumes from its
    recorded checkpoint. Recording a fixture now writes the current format's, beside the older
    ones, never over them.
- **The console's run-compare view** (ROADMAP item 5.11, part 3)
  ([API.md](./docs/API.md#eval-runs)).
  - The Evals view lists the eval runs in the data directory, with each evaluator's mean, and
    compares any two as `eval compare` does: means, the change, its p-value and interval, and
    the verdict. It starts on the newest run against the one before it of the same eval.
  - Under it, each evaluator's items both runs scored, worst change first. An item opens to its
    trace (a span with the span picked), or to its session's turns.
  - `GET /v1/eval/runs` and `GET /v1/eval/compare`: the latter is `eval compare --json`'s
    document, with each evaluator's paired items and what each item is.
- **Saved SQL queries** (ROADMAP item 5.11, part 2)
  ([CONFIG.md](./docs/CONFIG.md#evald-queries)).
  - `<data-dir>/queries/<name>.sql`: one read-only statement each, plain text, saved only if
    `POST /v1/sql` would run it.
  - `evald query --save NAME` saves what it ran, `evald query --saved NAME` runs one, and
    `evald queries` lists them or `--delete`s one, beside a running `serve`.
  - The console's SQL view lists them, opens one into the editor, saves under a name and
    deletes, through `GET /v1/queries`, `PUT` and `DELETE /v1/queries/{name}`.
- **The console's Sessions view, and datasets over HTTP** (ROADMAP item 5.11, part 1)
  ([API.md](./docs/API.md#datasets)).
  - Agent sessions with the trajectory columns `evald sessions` prints: turns, steps per turn,
    LLM and tool calls and their errors, repeated calls, a suspected loop, cost and models.
    Filter, or show loops only.
  - A session's traces in order, and each one's span tree, one click away.
  - Pick sessions and add them to a dataset under `<data_dir>/datasets/`: the same write as
    `evald dataset from-sql --append` and MCP `add_to_dataset`, recorded in the manifest as a
    source of kind `ui`.
  - `GET /v1/datasets` and `POST /v1/datasets/{name}/items`: refused from a page on another
    site, as every write is.
- **`evald export` to a bucket, and `serve --export-to`** (ROADMAP item 5.10, part 3)
  ([OPERATIONS.md](./docs/OPERATIONS.md#straight-to-a-bucket)).
  - `s3://bucket/prefix` (S3, or an S3-compatible store through `AWS_ENDPOINT_URL`) and
    `gs://bucket/prefix` (GCS, with an HMAC key), in builds with the new `objstore` feature: the
    same layout and manifest as `file://`.
  - Requests are signed with AWS Signature Version 4 (for GCS, its HMAC form) on `sha2` and
    `hmac`, with no SDK, and go through the egress door: `--offline` and `--egress-allow` apply,
    and every request is recorded in the egress ledger as purpose `export`.
  - `serve --export-to URL --export-every SECS` runs the export on a schedule from inside the
    server, which holds the store the ledger is in; `file://` works there too. A bucket's
    missing or malformed credentials stop `serve` at startup. `evald export --to s3://…` runs on
    a store no evald holds, and names `--export-to` when one does.
  - One run at a time on a bucket, without a lock: the manifest is written on a precondition
    (S3 `If-None-Match` and `If-Match`, GCS `x-goog-if-generation-match`).
  - A throttled or briefly unwell store gets the request again: the manifest's GET, the LIST,
    a block's PUT and a DELETE are sent up to 3 times on 429, 500, 502, 503, 504, a dropped
    connection or a timeout, after the store's `Retry-After` (at most 10 s) or 1 s and then 2 s.
    Each try is in the egress ledger. The manifest's PUT is never sent twice.
- **`evald export`: the cold tier for a warehouse** (ROADMAP item 5.10, part 2)
  ([OPERATIONS.md](./docs/OPERATIONS.md#export-to-a-warehouse)).
  - Every committed block, as it is, under `spans/dt=YYYY-MM-DD/`: the Hive layout BigQuery,
    Athena, Snowflake, DuckDB and Spark read with `dt` as a partition column.
  - Incremental (a manifest of what is exported), beside a running evald (it reads only the
    block files), and each span once: a merge's block is written and the blocks it replaced
    are deleted from the target, a delete recorded before it is made.
  - The target is the export's alone: one run at a time (a lock at the target), and a directory
    with other files, a manifest edited to name paths export does not write, or a symbolic link
    inside it is refused, so nothing is written or deleted outside the target.
  - `evald.merged_from` on a merge of merged blocks now lists every block it replaces, not only
    its direct inputs ([FORMAT.md](./docs/FORMAT.md)), so the export and the fleet uploader
    retire them all.
  - `file://` targets (buckets: part 3, above).
- **`evald backup` and `evald restore`** (ROADMAP item 5.10, part 1)
  ([OPERATIONS.md](./docs/OPERATIONS.md#backup--restore)).
  - `evald backup --to DIR` takes a cold backup: every file of the data-dir with a SHA-256
    manifest (`evald-backup.json`, written last). It refuses a store a running evald holds and
    holds the store while it copies.
  - `evald restore --from DIR` checks every file against the manifest before it writes anything
    (a lost WAL segment or a changed block is refused by name, and so is a manifest naming a
    path outside the backup), writes only into a new or empty data-dir, and opens what it put
    back, reporting its spans and scores.
  - `ops/restore-drill.sh` now drills the two commands, including the refusal while serving.
- **OpenCode's own traces, read and tested; Cursor and Kiro checked** (ROADMAP item 5.9,
  part 4) ([INSTRUMENTATION.md](./docs/INSTRUMENTATION.md#opencode)).
  - `tests/opencode.rs` checks evald's reading of an OpenCode 2.3 session turn, built from its
    source: each model call priced once, its tool call, its session.
  - Fixed: OpenCode's `LLM.stream` span, the provider stream inside each call, was counted as a
    second model call with its usage missing. It is now set aside as a copy of the call, and
    `evald latency` times the call by it: the attempt's span also runs the turn's tools.
    `evald.timing` (`model` on the timed span, `turn` on the call's) says which span is timed.
  - Cursor (metrics and logs, server-side) and Kiro (daily metrics, and since 16 November 2026
    real-time log events) send no traces; the docs say what they send and what evald does
    with it.
- **n8n's own traces, read and tested** (ROADMAP item 5.9, part 3)
  ([INSTRUMENTATION.md](./docs/INSTRUMENTATION.md#n8n)).
  - A recipe: the `N8N_OTEL_*` variables that send n8n's traces to evald (n8n >= 2.19.0).
  - `tests/n8n.rs` checks evald's reading of a workflow (chat-model nodes priced once, the AI
    Agent node's summed usage set aside, tool nodes, the resume's span link) and of an agent of
    the Agents feature. The spans are built from n8n's tracer source at 2.47, not recorded.
  - Three fix-ups on n8n's spans: an agent's tool catalog in `gen_ai.prompt` is not taken for
    its input; `query_memory` is a retriever; and the model and tool calls under an agent are in
    its thread's session.
- **Versions from spans: cost and quality per release** (ROADMAP item 5.9, part 2)
  ([INSTRUMENTATION.md](./docs/INSTRUMENTATION.md#versions-cost-and-quality-per-release)).
  - Ingest keeps the resource's `service.version` on each span (traces and logs), unless the span
    has its own. Every other resource attribute is still dropped. Spans ingested before this
    release have none: nothing backfills it, so they are `(untagged)`.
  - `evald cost --by version | prompt_version | attr:<key>` splits spend by the app's version,
    the prompt's (`gen_ai.prompt.version`, else `llm.prompt_template.version`) or any attribute.
  - `evald eval compare --by version 1.4.0 1.5.0` compares the scores stored on each version's
    production spans, traces and sessions (online evals, human labels, the API; not eval runs'),
    with Welch's test per evaluator. The gates and reports work as for two runs. MCP's
    `compare_runs` and `cost_report` take the same.
- **OTel span links, stored and queryable** (ROADMAP item 5.9, part 1)
  ([API.md](./docs/API.md#span-links)).
  - Before, evald dropped a span's links. Now they are kept with the span as the attribute
    `evald.links` (hex ids, in order, with each link's attributes), up to 128 a span; the rest
    are counted in `evald.links.dropped`. The on-disk format is unchanged.
  - The SQL view `span_links` has one row per link: the span, the span it links to, and the
    link's attributes. It joins a workflow resumed after a wait (n8n), a sub-agent or a queued
    job to its cause, from the hot tier and cold Parquet alike.
- **Service-tier pricing: batch, flex, priority** (ROADMAP item 5.8, part 3)
  ([INSTRUMENTATION.md](./docs/INSTRUMENTATION.md#service-tiers-batch-flex-priority)).
  - A span is priced at the rates of the tier it ran on, read from the OpenAI conventions'
    `service_tier` attributes (the response's before the request's).
  - The built-in price table keeps LiteLLM's `…_flex`, `…_priority` and `…_batches` rates
    (749 models), regenerated from the same upstream commit, so no standard price changed.
  - `evald cost --price-table` re-prices by the same rule.
- **A `rubric` judge rail: several criteria in one call** (ROADMAP item 5.8, part 2)
  ([CONFIG.md](./docs/CONFIG.md#several-criteria-in-one-call-rubric)).
  - A `rubric:` list of `{name, criteria}` (1 to 20) is scored in one call per item, not one
    judge and one call per criterion.
  - Each criterion is an evaluator of its own, `<judge name>.<criterion>`, with its own
    threshold, `eval compare` row and `eval calibrate`. The judge's name scores their mean.
  - A structured-output endpoint is asked by JSON schema for a `{score, reasoning}` per
    criterion, all required; other endpoints get the shape in the prompt.
  - A reply missing a criterion fails that criterion alone, and the next run asks again (a
    resume of the run restores it as it was). One cache entry per item holds every criterion.
  - An API that must be sent an output cap (Anthropic's Messages) gets 128 tokens a criterion,
    never less than its 1,024, so a long rubric's reply is not cut off mid-JSON; budgets count
    64 output tokens a criterion.
- **Per-run judge budgets, and `eval run --resume`** (ROADMAP item 5.8, part 1)
  ([CONFIG.md](./docs/CONFIG.md#budgets-and---resume)).
  - **`budget: {max_calls, max_cost_usd}`** in the eval YAML, or `--max-calls` and
    `--max-cost-usd`, cap a run's judge calls. Each call holds its estimated cost before it is
    sent, and its price from the reported tokens once it returns, so no call is sent that the
    estimate says would pass the cap.
  - Costs come from evald's price table, so a run's spend matches its `evald.judge` spans in
    `evald cost`. A cost cap on a model with no price is refused before any call. `eval run
    --price-table` adds prices.
  - **A run its budget stops, or a failed judge call ends,** exits `2` without storing its scores.
    It keeps its calls (judge spans and the egress ledger) and the judge cache's scores. A
    stop record, `evald.run.stop`, holds why it stopped, what it spent, and which items each
    judge scored.
  - **`eval run --resume <run_id>`** continues it under the same id. What was scored is
    restored, and only the rest is called. An answer is served from the cache while it is still
    the run's own (the stop record keeps a fingerprint of each), and a reply that held no score
    is restored as its failed `0.0`. The run keeps the budget it stopped under, counting on from
    what it spent; a flag raises a limit. A `--no-cache` run resumes as one.
  - A resume is refused for a finished run, a replay, another eval, or a dataset whose items
    or order changed.
  - The finished run's manifest gains `budget`, `spent` and `stops`. `eval compare` on a
    stopped run says how to resume it.
  - `eval run --estimate` says whether the run fits its budget.
- **`evald connect --mcp <claude-code|codex|gemini-cli|cursor>`** (ROADMAP item 5.6,
  part 2): one command sets a coding agent up to use evald
  ([CONFIG.md](./docs/CONFIG.md#evald-connect---mcp-tool)). It registers evald's MCP server
  through the tool's own command (`claude mcp add`, `codex mcp add`, `gemini mcp add`; Cursor's
  `.cursor/mcp.json`), and installs the skill pack: four short guides for curating a dataset,
  writing an evaluator, reading a comparison and calibrating a judge (`SKILL.md` files in
  `.claude/skills/` or `.agents/skills/`, Cursor rules in `.cursor/rules/`). `--token-env`
  sends the bearer token from a variable, `--dry-run` changes nothing. Checked against Claude
  Code 2.1.325, Codex 0.169.0 and Gemini CLI 0.68.0; Cursor's is not checked live.
- **`--json` on the report commands** (ROADMAP item 5.6, part 3): `evald cost`,
  `evald latency`, `evald eval compare` and `evald egress report` print JSON instead of a table,
  so agents and scripts stop parsing tables (`evald sessions` and `evald monitor test` had it).
  `eval compare --json` prints the `evald.report/v1` document `--report-json` writes, keeps its
  exit code, and sends why a gate failed to stderr. In `evald cost`, a cost no span had is
  `null`, never `0`, and the total covers every span whatever `--limit` shows.
- **Scoped MCP writes** (ROADMAP item 5.6, part 1): a coding agent can curate a
  dataset, label, backtest a monitor and run an eval through MCP. Writes stay off by default,
  and each write tool sits behind its own scope
  ([API.md § Write tools and their scopes](./docs/API.md#write-tools-and-their-scopes)).
  - **`--mcp-allow-writes=<scopes>`** (`serve`) and **`--allow-writes=<scopes>`** (`evald mcp`)
    take a comma-separated list: `datasets`, `scores`, `monitors`, `evals`, `judge-calls`. The
    flag given bare, or `EVALD_MCP_ALLOW_WRITES=true`, still grants `add_score` alone.
  - **`add_to_dataset`** (`datasets`) adds the rows of a query, or given items, to
    `<data_dir>/datasets/<name>.jsonl` through the same versioned write as
    `evald dataset from-sql`, with dedupe and a manifest source of kind `mcp`.
  - **`monitor_test`** (`monitors`) backtests monitor rules over the store's history, as
    `evald monitor test` does, at most 5,000 windows across all the rules.
  - **`run_eval`** (`evals`) runs an eval config and stores the run, returning its id, means and
    whether it passed. Its judges make **no call** unless `judge-calls` is granted: each item is
    answered from the judge cache, and an item the cache does not hold fails the run. It reads
    its config and dataset only from under the eval root: the data directory, or
    `serve --mcp-eval-root` / `evald mcp --eval-root`.
  - **A write without its scope is refused and audited.** The tool is not listed, a call to it
    gets JSON-RPC `-32602` naming the scope, and every call to a write tool, refused or not, is
    an `evald.mcp` span (tool, scope, outcome, arguments, error) and a log line. The span is
    written once the call has ended, best-effort, and passes through `--redact`.
  - The judge cache is shared within a process, so `run_eval` on `serve` reads it while online
    eval holds it. A monitor backtest makes its query context again every 20 s, so a long one
    is safe on a store whose compactor runs.
- **A thin review queue** (ROADMAP item 5.5): human labels go from a queue to
  `eval calibrate` with no export step ([CONFIG.md § evald review](./docs/CONFIG.md#evald-review)).
  - **`evald review`** labels a queue in the terminal as one reviewer. The queue is the rows of
    a read-only query (each names a `span_id`, `trace_id` or `session_id`; default every
    trace), or a `--sample` of them that is the same for every reviewer. The rubric is
    `name=pass` or `name=MIN..MAX`. Answers are one line each (`p`, `f`, a number, an optional
    note), so they can be piped in. `--json` prints the queue.
  - **The console's Review view** labels the same queue, keyboard first, through
    `POST /v1/review/queue` and `POST /v1/review/labels` ([API.md § Review](./docs/API.md#review)).
  - **A label is a human score with a reviewer**, stored under
    `review:<target>:<name>:<reviewer>`, so relabelling replaces it. A range label is stored as
    the fraction of its range, so it compares with a judge's 0-1 score, and `str_value` keeps
    what was typed.
  - **Scores carry an optional `reviewer`**: a new last column of the `scores` table and of the
    score export schema (nullable, so an older export still reads), a field of
    `POST /v1/scores`, and a Phoenix annotation's `metadata.reviewer`.
  - **`eval calibrate` with several reviewers** keeps each reviewer's newest label on a target
    and pairs the judge with their mean. With two or more reviewers it reports how well they
    agree, over the targets they all labelled: Cohen's kappa for two, Fleiss' for more. Labels
    with no reviewer behave as before.
- **Monitors you can test** (ROADMAP item 5.4): alerts for teams with no Prometheus
  ([docs/MONITORS.md](./docs/MONITORS.md)).
  - **`serve --monitors rules.yaml`** evaluates SQL rules over `spans` and `scores` on their
    schedules. A rule returns one row per group, with a numeric `value`, and has a threshold
    (`above` / `below`), a `window`, an `every` and a `cooldown`. The query reads its window
    through `{start}` and `{end}`; a rule without them is refused. `examples/monitors.yaml`
    covers cost per session, judge pass rate, p95 latency, error rate and unpriced calls.
  - **Once per breach.** A group fires when it crosses the threshold and resolves when it comes
    back. A breach inside the cooldown waits for it.
  - **State survives a restart.** Each rule's state and the notifications not yet delivered are
    in `monitors.redb`, written in one transaction per evaluation. A restart neither fires an
    ongoing breach again nor forgets a notification.
  - **The webhook** carries Alertmanager's webhook body (version 4), signed with HMAC-SHA256
    (`X-Evald-Signature: t=<secs>,v1=<hex>` over `<t>.<body>`). A failed delivery is retried with
    backoff under the same `X-Evald-Delivery` id, for up to 24 hours. Deliveries to one webhook
    keep their order: one waiting to be retried holds back the rest, so an alert never resolves
    at the receiver before it fired. Delivery runs on its own schedule beside the evaluations,
    so a slow receiver never delays a rule.
  - **A webhook is `https://`**, or plain `http://` to a receiver on the same machine. Anything
    else needs `allow_insecure: true`, because the alert and its headers would cross the network
    in the clear. A webhook on this machine never goes through `HTTP(S)_PROXY` or `ALL_PROXY`,
    which would carry it off the machine.
  - **A truncated evaluation resolves nothing it did not read.** A query that returns more than
    10,000 groups keeps the unread ones' firing state, rather than reporting them as recovered.
  - **Delivery goes through the egress door** (`--egress-allow`, `--offline`) and into its
    ledger (purpose `monitor`). A webhook the door refuses stops `serve` at startup, and so does
    an unset or short secret.
  - **`evald monitor test rules.yaml --since 30d`** replays the rules over stored history with
    the same decisions, and sends nothing. For each rule it prints when it would have fired, the
    peak, and when it resolved. A rule that never fired shows the values it saw. A query that
    matched nothing in every window says so. `--step` gives a coarser replay; `--json` prints
    every breach.
  - **History is in the store.** Each fire and resolve is a span of service `evald.monitor`, one
    trace per breach.
  - **The `webhook` feature** carries the HTTP client, off by default as `judge` is. The
    default build evaluates, records and logs, and refuses a rule that names a webhook. The
    judge's egress-checked client moved to `egress::client`, so both features go through one
    door. `scripts/check-no-network.sh --selftest` now proves that the `webhook` build is
    flagged too.
  - `sql::context` and `sql::run` split `sql::query`, so a backtest registers the store once
    for all its windows.
- **The dataset loop** (ROADMAP item 5.1): from a production failure to a regression
  test with no hand-written JSONL.
  - **`evald dataset from-sql "<query>"`** writes the rows of any read-only SQL over `spans` and
    `scores` as dataset items. Columns fill fields by name (`input_value`, `output_value`,
    `expected`, `id`, `context`, `trace_id`, `span_id`) or by `--map field=column`; every other
    column goes into the item's `metadata`. Every item carries its trace and/or span id; a query
    without one is refused. `--append`, `--replace` and `--dedupe` (by input and expected output);
    an existing dataset is never overwritten by accident.
  - **Dataset versions without a database.** Beside `name.jsonl`, `name.manifest.json` records
    the dataset's hash, each item's key and content hash, and the queries that added items.
    `evald dataset diff a b` lists the items added, removed and changed (exit 1 when they
    differ); `evald dataset manifest [--check]` writes or checks it.
  - **Runs record what they were scored on.** A run's manifest holds the dataset hash and the
    test cases' hash (key, input, expected output, context). `eval compare` warns when two runs
    were scored on different test cases, and `--same-dataset` fails the gate on it; the JSON
    report carries it as `dataset_change`. `eval run` warns when a dataset's manifest no longer
    matches its items.
  - **`evald eval init --from-sql/--from-spans`** writes a starting `eval.yaml` and dataset from
    stored traces, refusing to overwrite either.
  - **JSON Schemas for the eval and suite YAML** (`docs/schemas/eval-config.schema.json`,
    `suite-config.schema.json`), generated from the config types and checked against them, so
    editors validate and complete a config. `eval init` names the schema on the config's first
    line.
  - `dataset from-spans` gains `--append` and `--dedupe`, and writes a manifest with `--out`.
- **Trajectory evaluators** (ROADMAP item 5.2): gate an agent session on what it did, with
  no judge.
  - `tool_choice` (the expected tools called: `subset`, `ordered` or `exact`; per item from
    `metadata.expected_tools`), `tool_args` (each call's arguments against a JSON Schema per
    tool), `step_budget`, `cost_budget`, `time_budget`, `loop` (the `evald sessions` loop signal
    as a gate) and `forbidden_tools` (`name*` matches a prefix).
  - Tool calls are counted as `evald sessions` counts them (one call per call id, nested copies
    merged), so the two never disagree.
  - Known answers on real recorded sessions of Claude Code 2.1.306, Codex 0.163.0 and Gemini CLI
    0.65.0.
- **Judge rails for agents** (ROADMAP item 5.2): `goal_completion` (did the session
  achieve its goal, from its steps and final answer) and `tool_selection` (were its tool choices
  sound; the reasoning names the worst one). The judge is shown the goal (the item's `input`, else
  the session's first prompt), the numbered tool calls with failures marked (bounded: 60 calls,
  300 characters of arguments each) and the final answer. Advisory unless a threshold names
  them; their cache key includes the steps, so a session that ran on is judged again (other
  rails' cache keys are unchanged). In online eval they need `sample: session`.
- **PR feedback from CI** (ROADMAP item 5.3).
  - `--report-markdown <path>` on `eval run` and `eval compare`: the `evald.report/v1` document
    rendered as Markdown (deltas, confidence intervals, tests, non-inferiority verdicts, judge
    and test-case changes, thresholds and slices), for a comment or a job summary. It is drawn
    from the JSON document, so the comment and the exit code cannot disagree.
  - `eval compare previous <run>`: compare with the newest earlier run of the same eval in the
    data directory, which a CI job that caches it compares against with no run id to carry. The
    first run of an eval has nothing to compare with, and that exits `0`. Every report asked for
    says so, so a baseline that went missing (an evicted cache) never reads as a comparison that
    passed:
    - `{"passed": true, "skipped": …}` in `--report-json`;
    - "⚠️ skipped, nothing to compare with" in `--report-markdown`;
    - one skipped case in `--junit`.
  - The GitHub Action gains `compare`, `compare-args` and `comment` (opt-in, with
    `github-token`): one pull-request comment, edited in place on every re-run, holding the
    comparison, the run and a link to the CI run. The comment is the only call to the GitHub
    API, runs after the eval, and never changes the verdict. New outputs: `run-id`,
    `report-json`, `report-markdown`.
  - **Whose comment it is.** A comment is edited only if its first line is the marker *and* the
    token's own identity wrote it, so nobody else's comment is ever adopted or overwritten.
    - On GitHub the identity is `github-actions[bot]` for the workflow token, `GET /user` for a
      personal token, or the `comment-author` input.
    - On GitLab it is `GET /user` for the token, or `EVALD_COMMENT_AUTHOR`.
  - `comment-key` (`EVALD_COMMENT_KEY` on GitLab) gives each evald job in a workflow its own
    comment. The marker is then `<!-- evald-report:<key> -->`.
  - The comment stays under 64,000 bytes, below GitHub's 65,536-character limit. When the
    comparison and the run together would not fit, the comment keeps the comparison and points
    to the run's report in the job summary or artifacts.
  - The Markdown report is cut only at a line, never inside a character. A code fence or
    `<details>` the cut leaves open is closed. Error text and raw output sit in a fence longer
    than any run of backticks in them, so they cannot render as Markdown.
  - A GitLab CI template (`ops/gitlab/evald.gitlab-ci.yml`): `.evald` for merge requests and
    `.evald-baseline` for the default branch, a JUnit test report, and one merge-request note.
    - The baseline cache is `unprotect: true`. Without it, merge requests from unprotected
      branches never see what the protected default branch wrote: GitLab keeps their caches
      apart by default.
    - The default branch writes the baseline fresh on every run and never reads it
      (`policy: push`). Its run is the only one in the cache, so a run planted there by a branch
      pipeline (any Developer can write an unprotected cache) is never carried forward, and lasts
      at most until the next default-branch pipeline.
    - The cache and artifact paths follow `EVALD_DATA_DIR` and `EVALD_JUNIT`.
    - The comparison's reports are kept as artifacts.
    - `EVALD_SCRIPTS` is required, so the helper scripts that run with the job's token are
      always pinned to a release tag.
  - A comparison that was asked for but cannot run is "could not run" (exit 2), not a pass. That
    covers a runner without `jq`, or a report with no run id. A requested gate is never skipped
    quietly; a first build with no baseline is reported as skipped, as above.
  - `ops/evald-ci.sh` (the run step both templates share) and `ops/pr-comment.sh` (the comment),
    each tested against the real binary or a fake forge; on the public repository they sit at the
    root, next to `action.yml`.
- **Online session evals: `--online-eval` with `sample: session`** (ROADMAP item 5.2).
  The unit is an agent session instead of a model call: each session is judged **once**, after no
  span of it has arrived for `idle_secs` (default 300), on what `eval run` reads of a session item
  (its goal, its tool calls, its final answer), with the score on the session. Errored sessions
  and costly ones (`always:`, over their model calls) are always judged, the rest at
  `sample_rate` by a hash of the session id. Ingest only notes each session's activity, once its
  batch is stored; the judge's worker closes idle sessions on a timer, and a judge whose score on
  a session is already stored does not judge it again (after a restart, say). Bounded, since
  session ids come from clients: 100,000 sessions followed at once
  (`evald_online_eval_open_sessions`; a new session past that is shed and counted), session ids
  up to 256 bytes, and 500,000 trace ids across open sessions. Example:
  `examples/eval/online-sessions.yaml`.
- **Sessions and traces as dataset items.** An item may name a `session_id` (or `trace_id`)
  and leave out `output`; `eval run` reads what it did from the store and scores its final
  answer. Its scores attach to the session (`target_type = 'session'`). A dataset of past
  sessions, run again, backfills a new evaluator over history. `dataset from-sql` makes such
  items from a query that returns `session_id` (or `trace_id`) and no output column:
  `SELECT DISTINCT session_id FROM spans WHERE …`. An item with neither an output nor a session
  or trace is still refused. An item naming a trace and its session is scored on the trace; an
  item naming a span keeps its own output, even an empty one; `--dedupe` compares session items
  by session.

### Security
- **A page on another site cannot write through your browser.** With the bearer gate off (the
  default), a page you visited could make your browser post spans, scores, labels or SQL to a
  local evald, as a `text/plain` POST needs no CORS preflight. Every write route now refuses a
  browser write from another site with `403`, DNS rebinding included: allowed are clients
  with no `Origin` (SDKs, curl, agents), loopback origins, and the console at `localhost` or
  an IP address. With the gate armed, a valid token is the proof. evald answers no CORS, so no
  client that worked across origins is turned away ([API.md](./docs/API.md#evald-http-api-reference)).

### Fixed
- **`evald export` never ships a merge the store did not commit** (ROADMAP-0.7 item 4.3).
  - **The bug.** A merge writes its block, then commits it to the store's index. A crash between
    the two, or a failed commit, left a block the store never reads and later removes. Export
    shipped it and retired the blocks it replaced. A later merge of a different set then brought
    the same spans back under another name: twice in the target, for good.
  - **The fix.** `serve --export-to`, to a directory or a bucket, now ships only the span blocks
    in the store's index.
  - **`evald export`** runs beside a `serve` that holds the index, so it cannot read it. It now
    takes a merge as committed once the blocks it replaced have left the store, and no other
    merge on disk claims one of them. A fresh merge therefore ships after
    `--cold-merge-grace-secs`, and until then its inputs are exported.
  - **`--json` counts a merge still waiting** as `uncommitted`.
- **A local export target is walked without following a symbolic link, from start to end of the
  write** (ROADMAP-0.7 item 4.3).
  - **Before:** each path was checked for links and then used by path, which left a window to
    swap one in.
  - **Now, on Linux and macOS,** the target is held open for the run. Every write, read and
    delete walks it one directory at a time from that descriptor with `O_NOFOLLOW`, so a link
    put in place mid-run, even at the target itself, is not followed.
  - **A link where a block's file goes** is replaced by the write, and removed by a delete, never
    followed.
  - **A write now also fsyncs its directory.** Windows keeps the check before each use.
- **`cost gpu-rate --measured` counts the window's edges and tokens exactly** (from the review of
  #1962).
  - The window's first and last minutes count for the part of them inside it, in busy time, each
    GPU's hours and coverage. Before, they counted whole.
  - The tokens are those of calls that start inside the window. A call stamped after its end, by
    a client clock running ahead, no longer lowers the rate.
  - The report's per-GPU field `minutes` is now `reported_gpu_hours`, in hours, since a GPU can
    now report part of a minute. `--measured` is new in this release, so no released version had
    the old field.
- **A span answered under a name the price table does not know is priced by the model it asked
  for.** A self-hosted server that answers under its weights' name left its spans unpriced,
  while a judge budget priced the same calls by the model asked for, so a run's `spent` and its
  `evald.judge` spans' cost disagreed. Ingest, `evald cost --price-table` and the budget now
  price by the model that answered, else the one asked for (`gen_ai.request.model`).
- **A flex, batch or priority request was priced at the standard rate**, off by about half or
  double: the price table dropped the tier rates and nothing read a span's tier.
- **`eval run --estimate` prices by evald's price table.** It used a hardcoded table that
  priced every Opus model at $15/$75 per million tokens, three times what the price table has
  for current Opus models, and knew no model newer than its substrings. Each call is now
  priced on its own, as a long-context tier applies per request.
- **`evald egress report` knows a webhook build can call out.** A build with the `webhook`
  feature and not `judge` has an HTTP client (for monitor alerts), but the report said it had
  none. `--json`'s `http_client` says so too, and its rows now stop at the window's end as well
  as starting at its beginning.
- **The example monitors count spans with no service name.** `examples/monitors.yaml` and
  docs/MONITORS.md left evald's own spans out with `service_name NOT LIKE 'evald.%'`, which is
  NULL for a span sent without a service name, so such spans were dropped too. A cost rule over
  an app that never set `service.name` saw nothing and never fired. They now use
  `COALESCE(service_name, '') NOT LIKE 'evald.%'`.

## [0.5.1] - 2026-11-15

The rest of the review fixes that 0.5.0's fold of the 0.6 work dropped (the judge ones came back
in 0.5.0), each with its test.

### Changed

- **The built-in price table is refreshed** to LiteLLM `fd6c0020` (2026-11-14): 3,798 models,
  6 added and 2 repriced since 0.5.0's table. None were dropped upstream.

### Fixed

- **`eval compare` no longer reads rounding noise as a variance.** A judge that moves every
  score by the same 0.1 leaves differences that agree only to about 1e-17. The paired t-test read
  that as a spread and reported t ≈ 1e16. The non-inferiority gate read it as a bound of
  certainty: inferior, or with a wide margin non-inferior. Differences equal up to a 1e-9
  relative tolerance now count as no spread. A constant non-zero shift gives no test, as an
  exact one always did.
- **The bootstrap interval is symmetric.** It cut one fewer resample off the top than off the
  bottom.
- **`evald latency`'s server table.** A parent span that ends before it starts no longer becomes
  a `client − server` figure of about 1.8e19 ns (its unsigned duration wrapped). The call's server
  phases still count.
- **Online eval.** Two judges under one name are refused at start: each would pay for a call and
  overwrite the other's score. A span waiting for its endpoint's permit now checks the daily
  budget and a pause when it gets the permit, not before the wait, so a wait no longer carries a
  call past either.
- **Helm chart.** The ServiceMonitor no longer selects the headless Service too, which scraped
  every pod twice. `serviceMonitor.tokenKey` names the auth Secret's key the scraper sends (empty:
  `auth.key`), for an existing Secret whose `auth.key` holds several tokens. `validate.sh --kind`
  waits for the StatefulSet to recreate the pod before waiting for it to be ready.
- **A `base_url` with `user:password@` that fails another check first** (`ftp://user:pass@host`)
  is no longer quoted in that error. An error names the value only when it holds no `@`.
- **`ops/stacks/smoke.py`** takes the stack down when `compose up` fails halfway.
- **`scripts/gen_price_baseline.py --clone`** refuses a shallow clone too shallow to hold the
  table's last change, instead of dating the table by the clone's boundary commit.
- **Docs.** `INFERENCE-SERVERS.md` names where an unparented vLLM call is reported (`(untagged)`
  in `cost` and `latency`, `(unknown)` in the server table). It adds the second caveat of the
  parent rule: an app that propagates `traceparent` but sends its spans elsewhere leaves vLLM's
  span set aside with nothing counted. `CONFIG.md` lists vLLM's time-to-first-token attribute and
  states the probe's exit rule exactly: any reply without a score fails it.

## [0.5.0] - 2026-11-13

Two themes ship together: "your
models" (a team's own inference server is a first-class thing evald observes and a first-class
judge) and "sovereign by proof" (what evald sends where, which weights answered, and whether a
model can replace another, each something a reviewer can check). The second was planned as 0.6.0
(roadmap items 6.1–6.7) and was folded in. 0.4.0 shipped first, cut from its own
commit.

### Added
- **Judge endpoints as configuration.** An eval YAML can declare `endpoints:` (name, `api:
  openai-chat | anthropic-messages`, `base_url`, an optional `api_key_env`, `ca_file`,
  `client_cert` + `client_key` for mTLS, `timeout_secs`, `max_in_flight`, `headers`) and a judge
  names one with `endpoint:`. A local vLLM, Ollama or llama.cpp server needs no key and no dummy
  `OPENAI_API_KEY`. `provider: anthropic | openai` still works: it is the implicit endpoint of
  that name, configured from `*_BASE_URL` / `*_API_KEY` as before. An endpoint's calls run up to
  its `max_in_flight` at once (default 1), and the results keep dataset order. The first call
  that fails ends the run; the items still queued are not called. A `base_url` holding
  `user:password@` is refused (it is stored and printed in the clear; the key goes in
  `api_key_env`), and a 3xx is not followed: it fails the call, naming the fix.
- **Judges that work on small local models.** A judge call asks for `temperature: 0`, a fixed
  `seed` and, on `openai-chat`, a strict JSON schema for the score (`structured_output: auto`,
  per endpoint). A server that refuses one of these with a 400/422 naming it gets the call again
  without it, one at a time (temperature, seed, then the schema down to `json_object`, then
  none), and what it refused is remembered for that model for the run (another model on the same
  server keeps its own). A 408, 429, 500/502/503/504 or Anthropic's 529 is retried (`retries:`,
  default 3), honouring `Retry-After`. A reasoning model's `<think>…</think>` preamble no longer
  hides the score.
- **`evald judge probe`.** Lists an endpoint's models, sends the same grading question three
  times and reports: reachable, the id the model is listed as, whether replies held a score,
  which structured-output mode the server took, whether identical calls scored the same, latency
  and reported usage. `--config eval.yaml` probes every endpoint the config's judges call;
  `--base-url … --model …` probes one server. Exits 1 when the endpoint cannot judge.
  `evald doctor --judge-config eval.yaml` runs the same probe as doctor checks.
- **A run records its judges.** Each judge call is written to the store as a span under
  `service.name = evald.judge` (one trace per run: model, the model that answered, tokens,
  attempts, structured-output mode; an unparsed reply is an error span), so the judge's own
  spend shows in `evald cost` (`--by service` separates it), and every run writes
  a manifest score, `evald.run.manifest`, naming each judge's endpoint, base URL, the model id
  the server listed, the models that answered and the judge's version.
- **`eval compare` pairs runs that scored the same items.** Every run now records each scored
  item's value under its key (`id`, else `span_id`, else `trace_id`) as an `evald.run.items`
  score on the run. When both runs scored exactly the same items, the significance test is a
  paired t-test on the per-item differences, with a seeded percentile bootstrap interval beside
  it; otherwise it is Welch's as before, and the output says which test ran and why the runs
  could not be paired. On 40 items where five flipped from pass to fail, the paired test finds
  the drop (p = 0.023) that Welch's calls noise (p = 0.27). The JUnit report and the MCP
  `compare_runs` tool name the test too.
- **`eval calibrate` reports pass/fail agreement and repeat stability.** Cohen's kappa for the
  judge's verdicts against the human's at `--pass-threshold` (default 0.5), and, with
  `--runs a,b,c`, the same judge's stability over repeat runs: the share of items whose verdict
  held, Fleiss' kappa over the verdicts, per-item spread and the least stable items.
  `eval run --no-cache` makes such a repeat run (judge every item again, no cache hits).
- **Online sampled evals: `evald serve --online-eval spec.yaml`** (`--features judge`). Judges a
  sample of the live model calls the server ingests, with the eval config's judges and
  endpoints, and writes ordinary scores on their spans (`config_id = 'online'`). Ingest never
  waits on the judge: spans are picked at ingest and offered to a bounded queue once durable,
  and a full queue sheds with a counter. Off by default; each judge must name an explicit
  endpoint; one call in flight per endpoint by default; a required `daily_token_cap`; every
  errored call and every call over `always.cost_usd_over` judged, the rest at `sample_rate`
  (decided by a hash of the span id). When production calls go to the judge's own server
  evald says so (`evald_online_eval_colocated`), and `pause:` stops judging while their p95 is
  over a threshold. The judge's calls are stored as `evald.judge` spans. `/metrics` gains the
  `evald_online_eval_*` series.
- **vLLM's own request spans, correlated with the app's.** vLLM's `llm_request` span (kind
  `SERVER`, `--otlp-traces-endpoint`, OTLP/gRPC or OTLP/HTTP) is marked `evald.server = "vllm"`.
  When the app propagates `traceparent`, it is a child of the app's model-call span: its usage is
  set aside as a copy (`evald.usage = "copy"`), so the call's tokens count once, and its timings
  stay. `evald latency` adds where the time went, by the app's model: p50/p95 of vLLM's queue,
  prefill, decode and end-to-end time, and of the app's duration minus the server's. Without a
  parent the server span is the call, and its `gen_ai.latency.time_to_first_token` is read as the
  time to first token. `docs/INFERENCE-SERVERS.md` says what vLLM, TGI, llama.cpp and Ollama
  emit, read from each one's source, and a Grafana board puts evald's series beside vLLM's.
- **`evald cost gpu-rate` and `evald cost --reprice-as`.** `gpu-rate --gpu-hour-usd 2.40 --gpus 2
  --model X --since 7d [--output-ratio 4]` spreads what the GPUs cost over the window across the
  tokens the model's calls used in it and prints the `--price-table` overlay entry to paste:
  a self-hosted model's rate from its own traffic rather than a guess. It warns when the calls
  span under 90 % of the window. `--reprice-as <hosted model> [--model X]` prices each model
  call's own token counts at the hosted model's list price, beside the cost stored for it.
- **Reference stacks: `ops/stacks/ollama` and `ops/stacks/vllm`.** One `docker compose up` each:
  evald with Ollama, or evald with vLLM, an OpenTelemetry Collector, Prometheus and Grafana (the
  board provisioned). Both build evald with the judge backend so `eval run`, `judge probe` and
  online evals can judge on the served model; no model is chosen or pulled for you.
  `ops/stacks/smoke.py` smoke-tests each (the vLLM stack with a CPU stand-in emitting vLLM's
  span and metric shapes); CI runs both on release tags.
- **A single-node Helm chart: `ops/helm/evald`.** One pod, its store on a PersistentVolume,
  probes, the auth tokens from a Secret as a file, an optional ServiceMonitor. It refuses a
  second replica and an exposed Service without auth. `ops/helm/validate.sh` asserts 18 renders
  and refusals; CI installs it on kind and checks a span survives the pod being replaced.
- **`docker build --build-arg FEATURES=judge`** builds an image with the judge backend.
- **`docs/JUDGES.md`: open-weight judges.** Which models to try (Atla Selene Mini, Prometheus 2,
  Qwen2.5 and Llama 3.1 Instruct), their licences as their cards state them and their base
  models' licences, how to serve each on the reference stacks, and how to calibrate one on your
  own labels before trusting it (agreement, kappa, repeat stability). No weights are shipped
  and no default judge is chosen. The page's configs are loaded by a test.
- **One egress door, a ledger, `--offline` and `evald egress report`.** Two global flags limit
  what the judge build may call: `--offline` (no client is built, nothing is resolved) and
  `--egress-allow <host|IP|CIDR>` (only these; a host is admitted by name or resolved address and
  the client pinned to it; no redirects, and `HTTP(S)_PROXY` / `ALL_PROXY` are ignored, since a
  proxy is a host the list does not name). Every request sent and every one refused is recorded as
  an `evald.egress` span (endpoint, host, address, bytes each way, status, model, purpose, run,
  and the endpoint's new `jurisdiction:` label), including the calls of a run that failed.
  `evald egress report --since 30d` lists them by destination. Tested from outside: a listener on
  127.0.0.2 counts TCP accepts and sees none under `--egress-allow 127.0.0.1` (and does see them
  without it), not even when it is named as the proxy in `HTTP_PROXY`; `--offline` reaches
  neither, and the ledger's count equals the requests served.
  A cached eval reruns under `--offline` with no connection.
- **Which weights answered: model provenance.** Each judge's weights are read from its endpoint
  once per run: vLLM's `root` from `/v1/models`, and on Ollama (whose list only echoes the name)
  the tag's digest, quantisation and parameter size from `/api/tags`. They are recorded in the run
  manifest (`provenance`) and on every judge span as `evald.model.id`, `.digest`,
  `.quantization` and `.parameter_size`, and `judge probe` prints them on its `model` line. The
  judge cache keys on the digest when there is one, so the same tag pulled over new weights is
  judged again rather than served the old weights' scores. `eval compare` reads both runs'
  manifests and warns, judge by judge, when the weights, quantisation, model name, base URL or
  judge version differ, because judge drift otherwise reads as a regression; MCP `compare_runs`
  returns the same list as `judge_changes`.
- **The migration gate: `evald replay` and `eval compare --non-inferior --margin`.** `evald
  replay --config c.yaml --endpoint B --model M` sends the dataset's prompts to B (temperature 0,
  a fixed seed, no system message or response format, through the egress door as purpose
  `replay`) and scores the answers with the config's evaluators and judges as a run of its own.
  Each call is an `evald.replay` model-call span carrying the prompt and the answer, the run's
  per-item scores go on those spans, and the manifest records the replay (endpoint, model,
  provenance, tokens, cost, latency p50/p95). `eval compare --non-inferior --margin δ` gives a
  one-sided paired non-inferiority verdict per evaluator (`non-inferior`, `inferior`,
  `inconclusive`; only the first passes) and per slice of item metadata (`slice_by:`, default
  `language`, `route`, `task`), and sets the two replays' cost and latency side by side;
  `--price-table` reprices both from their recorded tokens. The margin is required, never
  defaulted. Known-answer tests on constructed data, including a small dataset the paired
  t-test calls noise and non-inferiority calls inconclusive. JUnit gets one case per evaluator;
  MCP `compare_runs` takes a `margin`. Walk-through: `docs/MIGRATING.md`.
- **Multilingual evaluation.** Two deterministic evaluators: `language_match` (the answer is in
  the item's `metadata.language`, by an embedded detector, whatlang, MIT, no model files) and
  `script` (the share of its letters in the expected script; `Jawi` for Malay in Arabic script).
  `exact_match` and `levenshtein` take `normalize: true` (NFKC and lower-case). Malay and
  Indonesian are one language (`ms`, the ISO macrolanguage): no detector measured tells them
  apart (lingua's own report: 28% on Malay sentences), and Latin-script text under 20 letters is
  not placed, both from measurements in `docs/LANGUAGES.md`. Every run reports each evaluator by
  language (`slice_by:`), `dataset from-spans --detect-language` labels rows by their prompt's
  language, and `evald cost language-tax` gives tokens per character of each model's answers by
  language, with the ratio to the same model's English. A guide to judging in other languages
  (an English or a translated rubric, calibrated per language) and to building per-language sets
  from your own traffic: `docs/LANGUAGES.md`.
- **The air-gap bundle, offline verification and `evald migrate --check`.** Each release attaches
  `evald-airgap-<version>-<target>.tar`: the binary, the image as a `docker|podman load` archive,
  the chart, the price table, SBOM and provenance, a Sigstore trusted root, `verify.sh` and a
  README, under one `SHA256SUMS` signed keyless into a Sigstore bundle. Measured first (§9): a
  keyless bundle plus a trusted root verifies with no network interface at all, and the
  detached `.sig` + `.pem` pair cannot (cosign 2.4 and 3.0 both reach for the network), so
  releases now also publish `SHA256SUMS.sigstore.json`, and `install.sh` prefers it (offline
  with `EVALD_TRUSTED_ROOT`). `verify.sh` (POSIX `sh`) refuses a missing, altered or added file,
  then checks the signature, keyless or an importer's own `--key`. `evald migrate --check` is
  the upgrade preflight: the store's format, whether a running evald holds it (redb's own lock,
  probed and released), free space; it writes nothing and exits 1 when this evald cannot take
  over. CI proves it with the network gone (`ops/airgap/offline-check.sh`): verify, refuse an
  altered copy, verify a keyless bundle, install, load and run the image, render the chart, and
  upgrade a data-dir written by evald 0.2.0.
- **1.0 hardening: the surface is frozen and the conventions pinned (D7).** `docs/STABILITY.md`
  is the freeze review: each surface a script or pipeline depends on, what 1.0 promises about
  it, and the test that fails when the promise breaks.
  - *OTLP/HTTP conformance* (`tests/otlp_conformance.rs`): protobuf and JSON, gzip or not, the
    reply in the request's own Content-Type, every 4xx/5xx a `google.rpc.Status` in that
    encoding (a bad body 400, auth 401, the disk floor's 503 and a shed 429 keeping
    `Retry-After`, and `/v1/metrics`, which evald does not serve, a 404 Status rather than a
    plain-text page).
  - *Any attribute is queryable*: `attr(raw_attributes_json, 'key')` reads any attribute a span
    was sent with, by its own key and whatever its type, from the hot tier and from cold
    Parquet alike (`tests/any_attribute.rs`).
  - *A pinned semconv*: the GenAI mapping is written against semantic conventions `1.38.0`,
    reported as `semconv` in `GET /v1/meta`. Tests cover both shapes
    `OTEL_SEMCONV_STABILITY_OPT_IN` switches between, a span carrying both (counted once), and a
    span from a newer release (still normalized, unknown keys kept).
  - *A versioned CI report*: `eval run --report-json` and `eval compare --report-json` write
    `evald.report/v1`, with its JSON Schema at `docs/schemas/report-v1.schema.json`. A command
    that could not run still writes one, `{"passed": false, "error": …}`.
  - *The CLI, HTTP and SQL surface* is recorded under `tests/fixtures/surface/` and checked by
    `tests/surface.rs`: a command, flag, `EVALD_*` variable, route or column that disappears
    fails the build, and a new one is recorded on purpose.

### Changed
- **The judge cache is per server.** Its key names the endpoint (API, base URL and headers, since
  a gateway's routing header sends one URL to different backends) instead of the provider, and each cached score records the model id the endpoint listed for the model
  (`GET /v1/models`; vLLM's `root`). A hit is served only while the endpoint still lists the same
  id, so one server's cache never answers for another, or for other weights behind the same
  name. The key changed, so the cache starts empty once after upgrading.
- **An unknown key in an eval config is an error**, at the top level, on a judge and on an
  endpoint. A `base_url:` written on a judge used to be ignored silently, and the judge then
  called the default provider.
- **OTLP error and success bodies follow the spec.** An error on `/v1/traces`, `/v1/logs` or
  `/v1/metrics` was a plain-text body; it is now a `google.rpc.Status` (protobuf, or its JSON
  mapping for a JSON request), with the same status code and headers. The JSON success reply is
  `{}` (was `{"partialSuccess":null}`). Strict exporters (Java, .NET, PHP) decode both.
- **Ingest throughput is unchanged from 0.4.0** (the bar: within 5 %). Interleaved A/B against
  0.4.0's commit, 8 rounds, release builds with the shipped profile, 4 CPUs in a musl container
  on WSL2, data on disk (`bench/ab.sh`, `docs/BENCH-AB-GUIDE.md`): traces at 32 connections ×
  100 spans/request 32,761 → 32,826 spans/s (+0.2 %, B ≥ A in 2/8 rounds); at 32 × 10,
  21,504 → 24,190 (+12.5 %, 6/8; that cell ranged 19k–28k on both binaries, so read it as
  unchanged). Logs (one Claude Code `api_request` event per record): 10,832 → 10,700 records/s
  at 32 × 10 (−1.2 %, 3/8) and 10,547 → 10,729 at 32 × 100 (+1.7 %, 7/8). These absolute
  numbers are this machine's and are not comparable with 0.4.0's entry.
- **Online evals write their results in group commits.** The worker stored each judged span
  with a write and an fsync of its own, which competed with ingest for the disk whenever
  results came faster than one write takes (a judge answering from its cache, a fast local
  model): with `serve --online-eval` at `sample_rate: 0.02`, trace ingest at 32 × 100 was
  9.9 % slower than with it off (0/8 rounds as fast). Results waiting together are now one
  write; a lone result is still written at once, and outcomes are counted as before. Same
  measurement, online eval on: 23,857 → 26,760 spans/s (+12.2 %, 7/8); with the fix, on vs off
  is −1.8 % (2/8). The ingest-side pick itself costs nothing measurable (`sample_rate: 0` vs
  off: −0.7 %, 3/8).
- **The built-in price table is refreshed** to LiteLLM `dc65705e` (2026-11-13): 3,792 models,
  619 added and 97 repriced since 0.4.0's table. 47 models that upstream dropped are no longer
  priced, unless an operator's `--price-table` names them.

## [0.4.0] - 2026-10-28

"Plugs in": evald receives what the AI tools a developer already runs emit (Claude Code, Codex,
Gemini CLI, the agent frameworks) with no code change. Cut from its own commit (#1594, plus the
price-table refresh and S4.1 from #1644); 0.5.0 follows from `main`.

### Added
- **A clean machine to a coding agent's first session, checked in CI.**
  `scripts/clean-machine.py` runs the README's quick start line by line, as written, on a bare
  `ubuntu:24.04` with no Rust and no clone, only curl and CA certificates. `install.sh` installs a
  static build through its checksum check, then `evald serve` and `evald connect claude-code`
  run, then a real Claude Code whose model calls go to the recipes' stub provider. The check
  requires the session that run records: a model call, its model, tokens and cost. It refuses a
  quick start that takes more than three commands before the agent. The mirror's CI runs it after
  its static musl build, on every change; the run in the container takes about 10 s.
- **Codex CLI and Gemini CLI, mapped** (`ROADMAP-0.4-0.6.md` 4.2; Claude Code's came first).
  Each tool's events become the sessions Claude Code's do: one LLM span per model call (model,
  tokens, priced), one TOOL span per tool call (an error status when it failed or was refused),
  a trace per turn under a `*.user_prompt` marker, and MCP tools named `mcp__<server>__<tool>`
  whichever tool called them. Written against what Codex 0.163.0 and Gemini CLI 0.65.0 send:
  a real session of each, captured against the recipes' stub provider and a stub MCP server
  (`scripts/capture-coding-agent.sh`, no key, no network), committed under
  `tests/fixtures/{codex,gemini-cli}/`. Then checked live: each CLI configured from
  `evald connect`, into a real `evald serve`, over gRPC and HTTP. What each tool sends that
  matters:
  - **Codex**: its usage arrives on the stream's `response.completed` record, outside any span
    and usually in a later export than its request; evald remembers each conversation's last
    request (bounded, per node) to give the call its start. Its tokens are OpenAI's (cached
    tokens inside the input). A command that exits non-zero is `success = true` to Codex;
    evald says `exit code N` when the output preview shows it. Every `tool_result` carries the
    call's arguments in full and up to 2 KiB of its output by default.
  - **Gemini CLI**: every call is a trace of its own, so evald places by turn. The thinking
    tokens come on top of the output and are priced once. `logPrompts` defaults to true, and
    every record carries the command line (`gemini -p "..."`'s prompt) as a resource attribute,
    which evald does not keep. Its spans are always sent, with its 31 KB system prompt each.
  - Both tools' own spans are kept but never counted, and stay out of the session rollup: a
    call and a turn count once with every signal on.
- **`evald connect codex`** (an `[otel]` table for `~/.codex/config.toml`: events over gRPC or
  HTTP, `log_user_prompt = false`, `tool_result = { max_bytes = 0 }` to keep tool output out:
  privacy first, at the cost of a failed command's exit code, which is in that output;
  `ROADMAP-0.4-0.6.md` D11)
  and **`evald connect gemini-cli`** (variables or a `settings.json` block: `logPrompts` off,
  and `OTEL_TRACES_SAMPLER=always_off`, since its spans repeat the events at 48 KB a call).
- **`scripts/capture-coding-agent.sh codex|gemini-cli <dir>`**: the capture, repeatable for a
  new version. `scripts/otlp-fixture.py` learned the tools' ids, chunked and gzip bodies, and
  `--path`, `--keep-spans` and `--max-string`.
- **OTLP logs in: `POST /v1/logs` and the gRPC `LogsService`.** Logs are how coding agents send
  their per-request facts, and the transport the GenAI conventions give
  `gen_ai.evaluation.result`. evald is not a log store: a recognised record becomes an
  ordinary span or score (format 1 is unchanged), and every other record is acknowledged,
  counted and dropped. `--logs all` keeps those too, as zero-duration spans; `--logs off`
  keeps nothing. `evald_log_records_total{outcome}` accounts for every record.
  - `gen_ai.evaluation.result` log records become scores, mapped as the span event is, on
    the span (or trace) the record's trace context names.
  - The traces and logs doors, HTTP and gRPC, now share one ingest core
    (`Store::ingest_batch`), so the four paths cannot drift apart.
- **Claude Code, mapped from what it actually sends.** Its events become spans:
  `api_request` an LLM span with model, tokens, Claude Code's own cost, duration and time to
  first token; `tool_result` and rejected `tool_decision` TOOL spans; `user_prompt` a turn
  marker. Each turn is one trace. The mapping is tested against telemetry captured from
  Claude Code 2.1.306 (`tests/fixtures/claude-code/`), and checked live: real Claude Code
  sending events over gRPC and spans over HTTP/protobuf into `evald serve`.
  - **Its spans now carry tokens.** Claude Code names them `input_tokens`,
    `output_tokens`, `cache_read_tokens` and `cache_creation_tokens`, not
    `gen_ai.usage.*`, so a `claude_code.llm_request` span previously arrived with no
    tokens and no cost.
  - **A traced tool's execution span no longer reads as a second tool call.** It carries
    the call's `gen_ai.tool.call.id`, which made evald classify it TOOL.
  - **One call, one span, with both signals on.** The event and the span describing one API
    call get the same span id, derived from Claude Code's `request_id`, and the second to
    arrive is dropped at ingest. Cost, tokens and `/metrics` count each call once
    (`evald_duplicate_calls_dropped_total`). A tool call can still appear twice when its
    event arrives before its span (a tool span has children, so it is never dropped);
    `docs/INSTRUMENTATION.md` says how to tell the copies apart.
- **`evald sessions`, and a richer `GET /v1/sessions/{id}`.** A session now reads as what
  an agent did: LLM calls and their errors, distinct tool calls and their failures (a tool
  reported on two signals counts once), cost, tokens, wall time, and the models and tools it
  used. The existing fields are unchanged.
- **`evald connect <tool>`.** It prints the exact configuration that points `claude-code`, any
  OpenTelemetry `otel-app` or an OTel `collector` fan-out at this evald, for gRPC or HTTP, with
  or without traces, as shell exports or a Claude Code `settings.json` block. It never prints
  a token.
- **A GitHub Action.** `uses: lucheeseng827/evald@<tag>` installs a pinned evald with the verified
  installer, runs `eval run` or `suite run` with a JUnit report, puts the output in the job
  summary, and fails the job exactly when evald's gate does (outputs: `exit-code`, `junit`).
  Inputs reach the shell only through `env`, never interpolated into the script.
- **`evald demo` and `evald doctor`.**
  - `demo` writes a fresh store to look at before any app sends anything: a Claude Code
    session, a small RAG app's traces with one failed call, and eval scores, all from the last
    half hour. Seeing a trace no longer needs a git clone and a Rust toolchain
    (`cargo run --example`). It refuses a directory that already holds data.
  - `doctor` checks what `serve` would start with and prints a fix for each problem: the data
    dir, persistence, free disk, the ports, a listener exposed without auth, the price
    table's age, outbound calls. It connects nowhere and opens no store, and exits `1` when a
    check fails.
- **`install.sh`.** `curl -fsSL …/install.sh | sh` downloads the release archive for the
  machine. It refuses to install unless the archive's checksum is listed in the release's
  `SHA256SUMS`, and, when `cosign` is installed, unless that file was signed by evald's release
  workflow. Then it installs to `~/.local/bin` without root. `--version` pins a release,
  `--dir` picks the location, and `EVALD_DOWNLOAD_BASE` points it at an internal mirror or a
  local directory for air-gapped hosts. Checked against the real v0.3.0 release, signature
  included, and against a tampered archive, an unlisted one, a missing `SHA256SUMS` and a
  signature for another file: each is refused with nothing installed.
- **An install section in the README, and `GET /v1/sessions`.** The README had no install
  section. It now covers the script, Homebrew, cargo-binstall, crates.io, Docker, Windows and
  mirrors, then the three commands from nothing to a coding agent's sessions. Those sessions
  are read from a running server with `GET /v1/sessions`, the list `evald sessions --json`
  prints; the CLI cannot open a store a server holds.
- **CI checks every relative link in the published docs.** `scripts/check-doc-links.py` runs
  over the staged mirror cut (`evald-ee-guard.yml`) and in the mirror's CI. It found five links
  to a document the mirror does not publish.
- **`compose.yaml` and `ops/evald.service`.** Compose runs evald and the console with the
  store on a named volume and the ports on `127.0.0.1`. The systemd unit runs under its own
  dynamic user with nothing writable but `/var/lib/evald`, and takes settings and the token
  from `/etc/evald/evald.env`.
- **Signed images.** The evald and console images are cosign-signed by digest (keyless, the
  workflow's identity) and the evald image carries an attested SPDX SBOM, as the archives
  already did. Every release is tagged both `0.4.0` and `v0.4.0`.
- **`scripts/otlp-fixture.py`.** A minimal OTLP/HTTP sink that saves what a tool sends, and a
  scrubber that replaces every account, person, machine, session and request identifier with
  a stable placeholder before a capture becomes a fixture. This is how the Claude Code
  fixtures were made, and how the next dialect's will be.
- **CI checks that the default build cannot make an outbound call.**
  `scripts/check-no-network.sh` fails if the resolved dependency graph of the default
  feature set gains an HTTP-client library or a TLS stack, or if `src/` constructs an
  outbound connection (std/tokio sockets, a tonic `Channel`, a hyper client). Its
  `--selftest` runs the same check on the opt-in `judge` build and requires it to be
  flagged, so the check is known to fail when it should. One thing is present and stated
  rather than hidden: tonic's plaintext gRPC client code is compiled in (opentelemetry-proto
  turns it on), and nothing in evald constructs it.

- **Tested recipes for seven agent frameworks** (`examples/recipes/`): LangGraph, the
  OpenAI Agents SDK, Pydantic AI, CrewAI, the LiteLLM proxy, the Vercel AI SDK 7 and the
  Claude Agent SDK. Each is a small agent with one tool and the few lines that send its
  telemetry to evald. CI runs every one against a stub OpenAI- and Anthropic-compatible
  provider (no key, no network) and checks evald's reading of what arrived: model, tokens and
  cost on the model calls, the tool call under `gen_ai.tool.name`, and no usage on any other
  span. Writing them found three of the fixes below, and a LiteLLM release pulled from PyPI
  the hour it was pinned.
- **Agent, tool and MCP attributes, read one way.** A tool or agent span that names its
  tool, call or agent only by an alias (OpenInference's `tool.name` / `tool_call.id` /
  `agent.name`, the Vercel AI SDK's `ai.toolCall.*`, Claude Code's `tool_name`) also gets the
  `gen_ai.*` key at ingest; the alias stays. An MCP `tools/call` span (`mcp.method.name`) is a
  tool call. `src/agent.rs` has the spellings.
- **Trajectory metrics, judge-free.** The session rollup (`GET /v1/sessions/{id}`,
  `evald sessions`) adds `agents`, `steps_per_trace` (model calls per trace),
  `tool_error_rate`, and repeat detection: `repeated_tool_calls`, `longest_repeat_run` and
  `loop_suspected` (three identical tool calls in a row, same tool and arguments, in one
  trace). Only calls that carry their arguments can repeat, so a tool that reports none never
  raises a false alarm. A call traced at two layers (a framework's tool span and the MCP span
  inside it) counts once. `evald sessions` prints `steps` and `loop` columns.
  `/metrics` adds `evald_tool_calls_total` and `evald_tool_call_errors_total` by tool and
  service (64 tool names, 512 pairs, then `other`). Whether a session *succeeded* stays
  yours to define; join it to the session id in SQL.
- **evald is an MCP server.** `POST /mcp` on `evald serve` (Streamable HTTP, JSON responses)
  and `evald mcp --data-dir` on stdio answer a coding agent's questions about your own store:
  `sql`, `get_trace`, `list_sessions`, `get_session`, `cost_report`, `latency_report`,
  `compare_runs`, `failing_items`. Read-only unless `serve --mcp-allow-writes` /
  `mcp --allow-writes`, which adds `add_score`. `/mcp` sits behind the bearer gate and refuses
  a browser `Origin` from another site. Long strings are cut at 2,000 characters so one trace
  cannot fill the agent's context. Checked with the official MCP Python SDK over both
  transports and with Claude Code (`claude mcp add --transport http evald
  http://127.0.0.1:4318/mcp` connects). The server is the obvious place for it: the store's
  lock is exclusive, so a stdio server could not read the store a running `serve` holds.
- **The load generator sends logs.** `bench/loadgen --signal logs` posts Claude Code
  `api_request` events to `/v1/logs`, one model call per record, and `bench/ab.sh` takes
  `SIGNAL=logs`.

### Changed
- **The built-in price table is LiteLLM's of 2026-10-21** (`159b5b2f`; it was `2b7fe878` of
  2026-09-21). It adds 384 models, among them Claude Opus 5.5, Sonnet 5.5 and Haiku 5.5
  (`claude-opus-5-5`, `claude-sonnet-5-5`, `claude-haiku-5-5`, and their Bedrock, Vertex and
  Azure names), and reprices 75: Claude Sonnet 4.5 no longer has an above-200k-tokens tier, and
  Bedrock's Mistral Large 2402 is half price. It drops 687 models LiteLLM retired, such as Claude
  3 Haiku and Sonnet on Bedrock, and o1-preview and GPT-3.5 Turbo 0125 on Azure. A dropped model's
  spans are no longer priced unless they carry their own cost or `--price-table` names the model;
  costs already stored are unchanged. `scripts/gen_price_baseline.py --clone <dir>` refreshes the
  table from a git clone when the GitHub API is out of reach, and `RELEASING.md` now has the
  refresh as a release step.
- **A log record's event name is its `event.name` attribute first**, then the OTLP `event_name`
  field. Rust's `opentelemetry-appender-tracing` puts a `tracing` callsite in the field (Codex
  sends `event otel/src/events/session_telemetry.rs:1132`); an emitter that sets both to a
  real name sets them alike.
- **Ingest throughput is unchanged from 0.3.0** (the 0.4.0 bar: within 5 %). Interleaved A/B,
  8 rounds, release builds with the shipped profile from one lockfile, 4 vCPU, data on disk
  (`bench/ab.sh`, `docs/BENCH-AB-GUIDE.md`): traces at 32 connections × 10 spans/request
  46,149 → 46,628 spans/s (+1.0 %, B ≥ A in 4/8 rounds); at 32 × 100, 24,206 → 23,451 spans/s
  (−3.1 %, 3/8; that cell ranged 17k–31k on both binaries, fsync-bound on that disk). Logs,
  new in this release, measured the same way (one Claude Code `api_request` event per record,
  each becoming one model-call span): 23,800 records/s at 32 × 10 (22.7k–26.0k) and
  30,500 at 32 × 100 (28.4k–32.5k), no request refused.
- **`docker run mancube/evald` serves.** With no command the image now runs `serve` on both
  ports (4318 HTTP and UI, 4317 gRPC, both exposed) into a `/data` volume owned by the image's
  user, so a fresh named volume works without `--user`. The defaults are `EVALD_*` variables,
  not flags, so `version`, `eval run …` and an explicit `serve …` work as before. It used to
  print the version and exit. Smoke-tested in the release job: it serves, `docker stop`
  drains to exit 0, and a restart on the same volume keeps the data.
- **Exit code `2` when evald cannot run.** An invalid flag, a missing or malformed config or
  dataset, or a store that will not open now exits `2`, and a failed gate still exits `1`.
  Both used to be `1`, so CI could not tell a regression from a typo. Scripts that test for a
  non-zero exit are unaffected. The contract is tested through the binary
  (`tests/cli_contract.rs`) and listed in `docs/CONFIG.md` § Exit codes.

- **`gen_ai.operation.name` decides more kinds.** `invoke_workflow`, `plan`, the Vercel AI
  SDK's `agent_step` and the memory operations are chains, and `retrieval` and
  `search_memory` retrievers; any other operation is a model call only when it carries model
  call attributes (`gen_ai.request.*`, `.response.*`, `.usage.*`). Every operation evald did
  not list used to be typed LLM, so each AI SDK step counted as a model call with no model.
- **An agent, chain or tool span is never an LLM span**, whatever model it names. The usage
  series on `/metrics` and `evald latency` counted an agent span that named its model as a
  model call, with the whole run's wall time.

### Fixed
- **A judge base URL ending in `/v1` became `/v1/v1`.** `OPENAI_BASE_URL=http://host:8000/v1`
  (the OpenAI SDKs' own convention) was sent to `http://host:8000/v1/v1/chat/completions`. A
  trailing `/v1` or `/` on `OPENAI_BASE_URL` and `ANTHROPIC_BASE_URL` is now dropped.
- **The README's quick start stopped at its second command on a clean machine.** The installer
  puts evald in `~/.local/bin`, which a fresh Ubuntu or macOS does not have on PATH, so
  `evald serve` was `command not found`; the installer said so, which meant a fourth command to
  type. The install line now puts `~/.local/bin` on the PATH of the shell it runs in. Found by
  the clean-machine check above.
- **gzip-compressed OTLP/gRPC was refused.** Node's OTLP/gRPC exporters compress every
  message, and the gRPC door answered each `UNIMPLEMENTED: Content is compressed with gzip`:
  Gemini CLI, on its default protocol, delivered nothing. Both gRPC services accept gzip now
  (the decode cap applies to the inflated message); a test drives the real server over HTTP/2
  as such an exporter does.
- **An empty attribute value refused an OTLP/JSON export whole.** Node's OTLP/HTTP-JSON
  exporters send `"value": {}` for an attribute left undefined, which the generated decoder
  rejects; Gemini CLI does it on most records. An empty value now reads as no value, as it
  does in protobuf.
- **An in-process agent's total was counted as spend, twice.** The GenAI conventions let an
  `invoke_agent` span report the usage of the whole invocation; the Vercel AI SDK 7 does, and
  evald priced it, so `evald cost`, the session cost and `evald_llm_cost_usd_total` counted
  every such run twice. An AGENT or CHAIN span that is not a `CLIENT` span now keeps that
  usage only in its raw attributes (`evald.usage = "aggregate"`); its model calls are priced
  as before. A `CLIENT` agent span, a call to a remote agent whose model calls leave no spans
  here, keeps its usage and is priced. Spans stored by an earlier release keep the cost they
  were given.
- **A request the console could not answer got the console.** Any `POST`, and any path under
  `/v1/` that is not an endpoint, was answered `200 text/html` with the app shell, so an OTLP
  exporter sending a signal evald does not take (`POST /v1/metrics`, the default in many
  SDKs) read its data as accepted. The fallback now serves only `GET` / `HEAD` outside
  `/v1/`; the rest is `404 evald: no such endpoint: <METHOD> <path>`. The EE console had the
  same fallback and the same fix.
- **Claude Code's MCP tools were all called `mcp_tool`.** With `OTEL_LOG_TOOL_DETAILS=1`
  Claude Code names the server and tool in `tool_parameters`; evald now names the call as
  Claude Code does, `mcp__<server>__<tool>`, and reads its arguments from `tool_input`.
- **Doc drift.**
  - Five links in the published docs pointed at a benchmark document the mirror does not
    publish.
  - `docs/INSTRUMENTATION.md` said the OSS node has no auth.
  - `docs/CONFIG.md`'s `serve` table lacked `--otlp-grpc` and `--blob-offload-bytes`.
  - `docs/OPERATIONS.md` named the release archives wrongly.
  - `.ossync.yaml` still stamped `v0.1.0`.
- **An empty `EVALD_*` variable crashed the command.** Compose, Kubernetes and systemd templates
  pass unset optional settings as `${VAR:-}`. `EVALD_RETENTION=` stopped `serve` with "invalid
  retention window", a restart loop in a container. An `EVALD_*` variable set to the empty
  string now counts as unset, as `EVALD_AUTH_TOKEN` already did.
- **The documented image tags did not exist.** Releases pushed `mancube/evald:v0.3.0`, while
  `docs/DOCKERHUB.md` said to pull `:0.3.0`. Both spellings are now pushed.
- **The console guide's compose example lost its data.** It mounted `/data` but never pointed
  the store at it. `compose.yaml` replaces it.
- **`evald serve` ignored `SIGTERM`.** Only Ctrl-C drained, so `docker stop`, a Kubernetes
  pod deletion and systemd all ended the server with the `SIGKILL` that follows: nothing
  acknowledged was lost (the WAL is the acknowledgement boundary), but in-flight requests were
  cut off. `SIGTERM` now drains and exits `0`, as Ctrl-C does.
- **`clippy -D warnings` and `cargo fmt --check` failed on the pinned toolchain.** A tuple
  type in the usage series' label memo (`clippy::type_complexity`), and one unformatted
  assertion in `src/redact.rs`. Both ran red in the mirror's CI.
- **SQL counted a span sent twice twice.** A client's resend, or an exporter retrying a
  request evald had already taken, put two copies of a span in the store. The REST reads
  showed one, but the `spans` view behind `POST /v1/sql`, `evald cost` and
  `evald latency` dropped only a cold copy of a hot span, so two copies in the hot tier
  or in one block counted twice, and doubled cost and call counts. Now:
  - the hot tier is read with one copy of each span, the first to arrive, as the REST
    reads keep it;
  - a flush writes one copy of each span its WAL segment holds;
  - a merge keeps one copy across its inputs, so copies flushed from two segments
    become one when their blocks merge.

  Until that merge, copies in two blocks still count twice; `docs/API.md` says when.
  Deduping across blocks at query time would hold every cold key in memory and keep a
  filter on `start_unix_nano` from reaching the Parquet scan.
- **The Docker Hub quick start could not write its store.** The image runs as uid
  65532, which owns nothing on a developer's machine or a CI runner: `serve` and
  `eval run` stopped with `Permission denied (os error 13)`, and a bind-mounted
  `evald-data` that did not exist yet was created by Docker as root. `docs/DOCKERHUB.md`
  now creates the directory and runs as its owner (`--user "$(id -u):$(id -g)"`), and
  drops the `chmod 777` advice. The release runs that `eval run`, as written, against
  the built image before it pushes.

## [0.3.0] - 2026-09-22

### Added
- **Cost is now derived from the model and token counts** instead of being empty for most
  spans. `gen_ai.*` has no cost attribute and most instrumentors do not set `llm.cost.*`, so
  `cost_usd` was `NULL` for nearly everything and `evald cost` showed tokens only. Now a
  price table (a trimmed copy of the LiteLLM `model_prices_and_context_window.json`, compiled
  into the binary, `<commit>@<date>` versioned) prices every span that has a model and token
  counts and **no cost of its own**; a cost the instrumentor reported is never overwritten.
  `--price-table <file>` (on `serve` and `cost`) lays your file over it (fine-tunes,
  corrections), is re-read when it changes, and makes no network call: refresh it yourself.

  - **Stored with the span, no format change, nothing extra per span.** `cost_usd` is the
    existing column and the only thing a priced span gains. A derived cost is told from a
    reported one at read time — a reported cost always comes with the attribute it was read
    from (`llm.cost.total` / `gen_ai.usage.cost`), which `raw_attributes` keeps — so no stamp
    is written: a per-span `evald.cost.source=derived@<version>` was tried and cost ~50 bytes
    and two allocations per priced span through the WAL, the log line and the hot tier, most of
    the measured ingest cost of pricing (`docs/BENCH-AB-GUIDE.md` §6). The table version lives
    once per block instead (`evald.price_tables` in the Parquet footer: the table in force when
    the block was flushed, the union for a merge) and on `GET /v1/meta` (`price_table`).
    `evald.cost.basis` is still stored, only when the counts were read the non-default way.
    `tests/format_freeze.rs` passes unmodified.
  - **Corrected at query time, never by rewriting.** `evald cost --price-table t.json`
    recomputes the report from the stored token counts (spans whose cost was reported keep
    it).
  - **A model with no price is `(no price)`, not `$0`.**
  - **Cached and reasoning tokens are priced exactly once.** Sources disagree on whether the
    input count *includes* cached tokens (the OpenTelemetry conventions and OpenAI: yes;
    Anthropic's own API and Bedrock Converse: no). evald decides from the span's numbers
    (the reported total, or a cache count larger than the whole prompt) rather than from a
    list of SDKs; `docs/INSTRUMENTATION.md` has the per-source table with the evidence and a
    confidence for each row, including the ones that could not be verified. Tiered
    (long-context) prices, cache read/write rates and a separate reasoning rate are applied.
  - **The hot path stays cheap:** one table handle per request, one hash lookup per span, and
    plain arithmetic; name normalisation only runs when the exact model id is not in the
    table. A derived cost is rounded to 1e-12 USD: a count is an integer and a rate carries a
    few significant digits, so the product is a short decimal, and the digits binary floating
    point adds beyond it would otherwise be stored, logged and summed for every priced span.
  - Also reads the current OpenTelemetry spellings `gen_ai.usage.cache_write.input_tokens`
    and `gen_ai.usage.reasoning.output_tokens` (the older names still work).
  - A table older than 90 days logs a warning.

- **LLM usage on `/metrics`, and `evald latency`.** Until now `/metrics` described evald itself; it
  now also carries what the LLM calls it has accepted cost: `evald_llm_requests_total`,
  `evald_llm_request_errors_total`, `evald_llm_cost_usd_total` (with
  `evald_llm_spans_without_cost_total`, so a partial cost is visible rather than silent),
  input / output / cache-read / cache-write / reasoning token counters, a
  `gen_ai_client_operation_duration_seconds` histogram, a
  `gen_ai_client_operation_time_to_first_chunk_seconds` histogram for spans that carry a
  time to first token, and `evald_eval_score_mean{evaluator}` (a rolling mean of the last 1024
  scores). Labels are `gen_ai_provider_name`, `gen_ai_request_model` and `service_name` only, never
  user or session; each is capped and folds into `other` past the cap (`--metrics-model-cap`,
  default 100; `evald_usage_labels_folded_total` says when), with a hard ceiling of 2048 label
  tuples, so the series count is bounded whatever the traffic. The histogram bounds are the
  OpenTelemetry GenAI advisory boundaries, extended to 327.68 s for reasoning models.

  They are recorded at the commit fsync, one lock per batch and no per-span allocation, for
  accepted spans only: recovering the WAL at startup does not re-count. Counters are since
  process start and **approximate under exporter retries** (a re-sent batch is counted twice);
  `POST /v1/sql` over the store is exact. `--no-usage-metrics` turns them off; example
  Prometheus alert rules are in `docs/OPERATIONS.md`.

  `evald latency [--by model|provider|service]` prints **exact nearest-rank** p50 / p95 / p99
  over LLM spans (the value at rank `ceil(p·n)`: always a span that happened, never an
  interpolation), and, where spans carry one, the time to first token — read only from span
  attributes (`gen_ai.response.time_to_first_chunk`, `ai.response.msToFirstChunk`,
  `ai.stream.msToFirstChunk`, `time_to_first_token_ms`), shown as `unknown` otherwise and never
  estimated. The equivalent SQL is documented and tested. Nothing new is stored: the on-disk
  format is unchanged.
- **`gen_ai.evaluation.result` in and out.** The OpenTelemetry GenAI evaluation-result event, as
  a span event in an OTLP traces export, is now stored as a score targeting the span it is
  attached to (`gen_ai.evaluation.name` → `name`, `.score.value` → `num_value`, `.score.label`
  → `str_value`, `.explanation` → `comment`), on the HTTP protobuf, OTLP-JSON and OTLP/gRPC
  receivers alike. The score id is a hash of trace, span, evaluation name and event time, so an
  exporter retry overwrites instead of duplicating. A malformed event (no evaluation name, or no
  value, label or `error.type`) is dropped and counted in `evald_eval_events_malformed_total`
  without failing the spans in the same request; strings are length-capped. A span with no
  events costs one emptiness check. `evald scores export --format gen_ai-event` writes stored
  scores back out as one event object per line. No stored column changed, and the format-freeze
  test passes untouched. The event is at *Development* stability upstream; this build follows
  semantic-conventions-genai at commit `cc07f72` (2026-09-21, semconv v1.44.0). **Not
  ingested:** the same event sent as an OTLP *log record* (evald has no logs endpoint), and
  `gen_ai.response.id`, which is not stored.
- **`--junit <path>` on `eval run`, `eval compare` and `suite run`.** A JUnit XML report that
  CI test tabs render natively: one test case per evaluator (`eval run`), per evaluator delta
  (`eval compare`, failing exactly when the gate does, with the delta and, under
  `--significance`, the p-value and confidence interval in the message) or per suite case plus a
  final `suite pass rate` case (`suite run`). It is written when the gate fails, and when the
  command errors (as a single `<error>` case), and it never changes the exit code; if it cannot
  be written after a successful run the command fails, so a job that asked for a report does not
  pass without one. Text from models and judges is escaped and any character XML 1.0 forbids is
  replaced, so the file always parses. Per-case `time` is `0.000` (evaluators are not timed one
  by one); the suite carries the command's wall-clock time. A machine-readable JSON output for
  these commands is not added here.
- **The on-disk format is frozen, versioned and documented** — `docs/FORMAT.md`, and
  `evald migrate`. Every data-dir now carries a `FORMAT` marker naming the format version,
  the evald that created it, and when. The policy it states:

  - A release reads its own format **and the one before it**, so an upgrade is a binary
    swap and never an export-and-re-import.
  - A data-dir written by a **newer** evald is refused, naming both versions, rather than
    opened optimistically — an older binary that ignores what it does not recognise is how
    a store ends up readable only by the thing that corrupted it.
  - A data-dir written **before** the freeze is stamped in place. No block is rewritten and
    nothing moves; the layout was already format 1, only the statement of it was missing.
    `evald migrate --dry-run` reports it first.

  The promise is enforced rather than asserted: `tests/format_freeze.rs` reads a
  **committed** format-1 data-dir — WAL segment, flush block, merged block, both redb
  files — on every CI run, so a change that breaks compatibility fails the build instead of
  a user's upgrade. Blocks also carry their own provenance in Parquet key-value metadata
  (`evald.format`, `evald.block_kind`, `evald.seqno_lo/hi`, `evald.merged_from`,
  `evald.writer`), so anything holding just a file knows what it is.

- **Cold-to-cold compaction** (`--cold-merge-*`, `evald compact`) — cold blocks now merge
  into fewer, larger ones instead of accumulating forever.

  Every sealed WAL segment became a Parquet block and nothing ever merged them, so the
  block count only grew — and with it the set of files a query has to open, until scans
  died with `Too many open files`. The soak gate hit exactly that at ~18,600 blocks
  (`docs/SOAK.md`). Now an hour partition's blocks merge once enough **of a similar size**
  have accumulated (default 16), and a fully-past UTC day collapses once nothing has been
  written into it for an hour. Merging only within a size class is what keeps write
  amplification logarithmic rather than quadratic; a merged block is capped at 1,000,000
  spans so retention, which drops blocks whole, stays granular.

  A merge commits exactly like a flush — write, fsync, rename, then **one** redb
  transaction swapping inputs for output — and its inputs are unlinked only after a grace
  window, so a query that listed them moments earlier is never pulled out from under. A
  crash at any point leaves either the old blocks or the new one indexed, never both.

  The grace is measured from retirement, not from when a block happened to be written: the
  sweep reads mtime, and each input is stamped with the current time immediately *before*
  the commit that unreferences it. That ordering is what makes the window airtight — a
  failed stamp returns before the commit, so nothing is retired and nothing can be swept
  early, and a crash there leaves the inputs still indexed, where the sweep never looks.
  Stamping afterwards would leave an instant in which an input is unreferenced but still
  carries its original mtime, and the next sweep would delete it with no grace at all.

  Measured: a 600-block store collapses to 2 blocks, 4.4 MiB to 0.1 MiB.

- **A query holds at most 64 cold blocks open**, whatever the block count. The scan
  registers one file per block and opened them concurrently, so descriptors tracked the
  store's size. Measured: a scan of 2,000 blocks peaked over 1,000 descriptors and failed
  under `ulimit -n 256`; it now peaks at exactly 64 and runs under `ulimit -n 96`.
  `tests/fd_ceiling.rs` pins both this and the block-count bound, reproducing the original
  `EMFILE` when either is removed.

- **New observability for the cold tier**: `evald_cold_blocks` (gauge),
  `evald_cold_merges_total`, `evald_cold_blocks_merged_total` and
  `evald_cold_merge_failures_total`, plus the same fields on `GET /v1/stats`. A block count
  climbing while merges stay flat is the shape of the failure above, now visible before it
  bites.

- **Score rollup — what a *trace* scores when its spans are scored**
  (`GET /v1/traces/{trace_id}/scores`, `--rollup name=fn`). Closes the model gap `PLAN.md`
  carried as an open Beta blocker: a Score attaches to a span, but an agentic task emits a
  multi-span trace with no single canonical span to hang the answer on, so "the trace's
  faithfulness" was **undefined** — and `/v1/scores?trace_id=` returned nothing at all for a
  trace whose every span was scored.

  The semantics, stated in full in `PLAN.md` §2.4:

  - **Writing is unchanged; the question is asked at read time.** Nothing is promoted on
    write, so no stored score changes meaning and there is nothing to migrate. A score
    attached later is picked up with no rebuild.
  - **Measured beats derived.** A score on the trace itself is authoritative and is never
    overridden by a computed one.
  - **A derived value says so**, carrying `measured: false`, the function, the contributor
    count and the contributing span ids. A rolled-up number is an inference, not a
    measurement; rendering it identically to a measured one would undercut the same posture
    that motivates the Welch's-t gate and judge calibration.
  - **Absent stays absent.** A name nothing carries yields no score — never `0`, never a
    fabricated pass.
  - **A scored span is authoritative for its subtree.** For
    `root → {retrieve, synthesize → {llm_1, llm_2}}`, averaging a score on `synthesize`
    alongside its children's double-counts the same work, so the walk takes the shallowest
    carrier of each name per branch — per name, so one trace can roll `faithfulness` from
    one depth and `toxicity` from another.
  - **The function is per score name and declared**, never inferred: `mean` (default,
    numeric), `all` (default, boolean), `min`, `max`, `sum`, `any`. One global function
    cannot be right for every metric — cost wants `sum`, a pass/fail wants `all`, and a CI
    gate usually wants `min`. Categorical and free-text scores are skipped rather than
    averaged. The choice is made from the carriers' **common** type, not the last one the
    walk happened to see, and `data_type` travels with the result — so `all` over a
    pass/fail stays a boolean when it is written back rather than flattening into a
    number that no longer says whether `0` meant "a step failed" or "the mean was zero".
  - **Spans in a parent cycle still count.** Malformed instrumentation (or a replayed span
    id) can leave every span in a component pointing at another as its parent, so the
    component has no root and a root-first walk never reaches it. Those components get a
    deterministic entry point instead of silently contributing nothing — an absent score
    and a dropped one read identically and mean opposite things.

  The `RunItem` attach point is settled with it: item↔**trace**, never item↔span, so the
  1:1 assumption in the offline-eval spine holds. Online eval is no longer blocked on this.
- **PII redaction on the ingest path** (`serve --redact email,credit_card,…` or `--redact all`)
  — strips sensitive values from prompts, completions and span attributes (recursing through
  nested JSON) **before anything is written**. Classes: `email`, `credit_card`, `ssn`,
  `phone`, `ip`, `api_key`, `jwt`, plus `--redact-custom name=regex`. `--redact-action`
  selects `redact` (`[REDACTED:email]`), `hash` (`[email:9f2a…]` — unrecoverable but stable,
  so equal values stay groupable) or `drop`. Off by default.

  The disk floor is enforced ahead of both: the blob offload writes, so checking only at the
  append would let a refused ingest leave orphaned blob files on an already-full volume.

  The guarantee is placement: redaction runs **before the WAL append and before the blob
  offload**, and the WAL is the ACK boundary — so a detected value never touches disk in any
  tier, not the WAL, not a blob, not a Parquet block. A test walks every byte of the data-dir
  after an ingest and asserts the raw values are absent, because asserting only that the read
  path is masked would also pass for a display filter. The corollary is that it is
  **irreversible**, which is why it is opt-in.

  A `--redact-custom` pattern may contain capture groups of its own
  (`ticket=(ABC|DEF)-[0-9]+`); rules are resolved by their recorded group number, so one
  rule's internal groups cannot shift the rules declared after it — which would otherwise
  make a later rule stop matching entirely, or attribute its hits to another rule's label
  and Luhn gate.

  Detectors prefer a missed match to a false one, because a redactor that mangles ordinary
  text gets turned off: **credit cards are Luhn-checked** (so `card 4242424242424242` is
  redacted and the `ref 1234567812345678` beside it is not), API keys match published vendor
  shapes rather than "long random string", and `ip` is documented as the one irreducibly
  false-positive-prone class. Custom regexes compile at startup, so a bad pattern fails the
  process instead of silently never matching under load.

  Not scanned, deliberately: `user_id`, `session_id`, `service_name` and the span name —
  identifiers the caller chose, usually already opaque, and rewriting them would silently
  break `evald cost --by user|session`. Attribute keys are left alone too, since queries are
  written against them.

  New series `evald_redactions_total{rule}` counts what was rewritten per rule. It counts
  occurrences in the stored representation: `normalize` promotes `input.value` into
  `input_value` while also preserving it in `raw_attributes`, so one email in a prompt is
  rewritten — and counted — in both copies.

  Both ingest front doors (HTTP and gRPC) now call one `Store::prepare_for_storage` step
  rather than the redact and offload stages separately, so neither can grow a path that
  skips one.
- **Automatic retention + disk guardrails** — `evald serve --retention 30d` runs the block
  sweep on a timer (`--retention-interval-secs`, default hourly). **Unset, nothing is ever
  deleted**: evald does not remove a user's data by default. A block is dropped only when
  every span in it predates the window, index entry first then `unlink`, so reclamation
  stays `O(unlink)` and a crash mid-sweep leaves an orphan the next open collects.

  The guardrail is the safety valve for when retention is not enough — or when something
  else fills the volume. Below `--disk-warn-free` (default 1GiB) it logs; below
  `--disk-min-free` (default 256MiB) it refuses ingest with `503 + Retry-After: 30`,
  cleanly, *before* a write hits `ENOSPC` part-way through a WAL segment or a Parquet
  flush. That is a known failure class in embedded trace stores: an ingest pipeline that
  runs until `ENOSPC` hits mid-write, jamming the store rather than shedding cleanly.

  Deliberate choices worth knowing: it is `503`, not the `429` a backlog shed returns —
  both are retryable to an OTLP exporter, but `429` means "you are sending too fast" and a
  full disk is neither the client's fault nor fixable by backing off, so the two stay
  distinguishable in exporter metrics. Free space is space available to an **unprivileged**
  process (`statvfs` `f_bavail`), so the root reserve is not counted as usable. Sampling is
  on a timer, not per request, so an append pays one relaxed atomic read. And the guardrail
  **fails open**: if free space cannot be read it never blocks ingest and says so once —
  refusing writes because the disk could not be *measured* would invent an outage.

  New series: `evald_disk_free_bytes` (omitted entirely when unsampled — a `0` would read
  as "disk full" to every alert), `evald_disk_blocked`, `evald_spans_disk_blocked_total`,
  and `evald_retention_{sweeps,blocks_dropped,bytes_reclaimed}_total`. `/v1/stats` carries
  the same fields.

  This adds `libc` as a direct dependency for `statvfs` — **no new crate in the build**
  (DataFusion already pulls it), and the crate's only `unsafe`, in one documented function.
  `rustix` would have been safe but reaches the tree solely through `tempfile`, a
  *dev*-dependency, so taking it would have added a crate to the shipped binary.
- **Prometheus metrics + Kubernetes probes** — `GET /metrics` (text exposition format
  0.0.4), `GET /healthz` (liveness) and `GET /readyz` (readiness). Ten series cover the
  ingest pipeline: spans durably ACK'd, spans shed, hot-tier backlog and its bound, whether
  ingest is shedding, channel depth, compaction passes completed/failed, and WAL bytes.
  `evald_spans_ingested_total` is counted at the fsync that commits a group, so it tracks
  the durability boundary rather than requests received. Hand-rolled against the exposition
  format — no metrics crate, so the default build stays pure-Rust and air-gapped.

  The probes are **exempt from the bearer-token gate** (a kubelet sends no `Authorization`
  header, and a liveness probe that 401s is a crash loop); `/metrics` stays behind it, since
  a scrape exposes ingest rates and backlog depth. `/healthz` deliberately does not consult
  the store — failing liveness on a slow disk would have the kubelet kill a process that
  still holds a good WAL. `/readyz` consults exactly one condition, whether the writer task
  is alive; **shedding is not a readiness failure**, because `429 + Retry-After` is the
  documented backpressure contract and a loaded node should keep applying it rather than
  leave rotation. Whole-store counts (total spans, total scores) are deliberately absent:
  both need a full scan, and paying for one every 15 seconds would make the monitoring
  endpoint the outage.

  `GET /v1/stats` gains the same three new counters (`spans_ingested`, `compactions`,
  `compaction_failures`) so the JSON and the scrape stay one source of truth.
- **Legacy indexed `gen_ai` message normalization** — spans instrumented with the
  deprecated *indexed* shape (`gen_ai.prompt.{i}.role` / `gen_ai.prompt.{i}.content`
  and `gen_ai.completion.{i}.*`), still emitted by widely deployed instrumentation such
  as Traceloop OpenLLMetry, now have their input/output reconstructed into the same
  messages array the modern `gen_ai.input.messages` / bare `gen_ai.prompt` forms carry.
  Previously these spans' prompts and completions were dropped from `input_value` /
  `output_value` (surviving only as scattered raw attributes) — so they were invisible
  to the read APIs, the console, cost/eval curation, and SQL. The non-indexed keys still
  take precedence, so existing spans are unchanged.

- **Soak-test gate — the GA storage blocker (`tests/soak.rs`).** `PLAN.md` §6 named one gate
  before GA: sustained ingest + kill-9 crash recovery + compaction under load, with
  fsync-correctness verification. This is it, and CI runs it on every push.

  `tests/crash_recovery.rs` already killed the server once and proved no ACK'd span was lost.
  That catches a store that is wrong immediately; it does not catch the failures that only
  appear after several crashes — a recovery that loses a little each time, a compaction that
  stops committing once it has been interrupted (leaving an unbounded WAL behind a store that
  still answers every query correctly), or a hot/cold dedup that double-counts only after both
  tiers have been rebuilt from a torn state. Each is invisible at one cycle and obvious at ten.

  Each cycle drives concurrent ingest, waits for compaction to commit new Parquet blocks
  **while that load is running**, SIGKILLs mid-flight, and reopens the store in a fresh
  process. Four properties are asserted after every cycle:

  1. **No ACK'd span is ever lost** — every id that was handed a `200` is still in the store
     at the end, checked by **identity**. The obvious form, recovered rows ≥ ACKs, is not
     sufficient: recovery legitimately returns a few surplus rows (spans fsynced just before a
     kill whose `200` never got home), so a lost ACK'd row can hide behind one of them and the
     count still clears — the gate reporting success with an fsync-durable span missing. The
     count form still runs per cycle as a fast check on gross loss; the identity check runs
     once at the end, where it is equally strong because nothing ever re-adds a span. This is
     the fsync-correctness verification.
  2. **No span is double-counted** — `COUNT(*) == COUNT(DISTINCT span_id)`.
  3. **Recovery never goes backwards** — rows after cycle *k* ≥ rows after cycle *k-1*.
  4. **Compaction keeps working under load** — every cycle must commit a Parquet block that
     did not exist when that cycle began. Deliberately per-cycle: a store that quietly stops
     compacting after its first unclean shutdown passes 1–3 indefinitely.

  That surplus is measured, not hypothetical — every run shows a handful of rows — which is
  precisely why property 1 had to become an identity check rather than a comparison of totals.

  Verified to fail, not just to pass. All four properties were induced and caught; three
  through real mechanisms (a destroyed WAL, genuine duplicate span ids over the wire,
  compaction switched off). Property 3 is a wiring proof and is labelled as one. Duration,
  cycles and worker count come from `EVALD_SOAK_SECS` / `EVALD_SOAK_CYCLES` /
  `EVALD_SOAK_WORKERS`; the assertions do not change with the clock. Ignored by default so
  `cargo test` stays fast. Method, knobs, measured result and the failure proofs are in
  `docs/SOAK.md`, which is published to the mirror — a self-hoster can run the same
  verification rather than take the durability claim on trust.

  **The gate found a defect on its first full-length run, which is the point of it.** At CI
  duration it passes. At GA duration `evald query` dies with `EMFILE` — `Too many open files`
  — while planning a count, nine cycles and ~18,600 committed blocks in. No durability
  property failed: every completed cycle reported no loss, no double-count and no regression.
  The cold tier never merges blocks, and the SQL path registers one listing URL per block, so
  the open-file working set grows with every block ever committed; the ceiling is the process
  file-descriptor limit, measured at 716 blocks under `ulimit -n 512` against ~18,600 under
  20,000. An apparent throughput decline across those cycles turned out to be
  confounded by the harness's own block-directory polling and is not quoted as a result. The data stays intact — this is read availability, not durability — but
  nothing bounds the block count. Recorded in `docs/SOAK.md` rather than smoothed over; the
  fix is not in this change.

  `EVALD_SOAK_SEAL` exists because of it: long runs raise the seal threshold so the four
  durability properties stay measurable instead of every long run stopping on that ceiling.

  The rig `tests/crash_recovery.rs` had grown (server spawn with the whole `EVALD_*` namespace
  stripped, hand-rolled localhost POST, kill-9, read-back through `evald query` with a
  deadlock timeout) moved to `tests/common/mod.rs` and is now shared by both tests rather than
  duplicated.

- **The hot-tier engine question is closed** — `HOT_TIER_DECISION.md`. `PLAN.md` §6 called
  a young LSM on the crash-durable write path the single biggest storage risk and gated the
  choice on data; the answer is **no LSM**, and the data is now in the repository.

  The hot tier is a read cache over spans the write-ahead log has already made durable. Its
  size is one compaction interval of ingest, capped by `--max-hot-spans`, which sheds rather
  than grows. Measured at that cap (`tests/hot_tier_bounds.rs`, release, 1 KiB spans):
  1.9 KiB resident per span, 4.5 s to replay a million spans on restart, 40 ms for a trace
  lookup across them, all linear in span count. The three things an LSM would buy — spill to
  disk, bounded recovery, indexed reads over the un-compacted set — are each negligible at a
  realistic window, and would cost a second on-disk format three weeks after the first was
  frozen, plus compaction stalls back on the ACK path.

  `docs/CONFIG.md` now documents `--max-hot-spans` (it was undocumented) with the sizing
  arithmetic the measurement produced. That arithmetic is what moved the default: the
  previous bound of one million spans is roughly **1.8 GiB** in spans alone at 1 KiB
  payloads, past the limit the project's own manifests set, so the default is now 300,000
  (see *Changed*, below). Size a container limit against the whole-process table there
  rather than against the tier alone — below it the kernel arrives first, with an OOM kill
  instead of the backpressure the bound exists to provide.

### Changed
- **The per-span ingest log line moved from `info` to `debug`** — a default `evald serve`
  now logs **one line per request**, not one per span. This is a visible behaviour change:
  anything that read those lines needs `RUST_LOG=evald=debug` (or
  `RUST_LOG=evald::ingest=debug` for just the ingest detail). The fields are unchanged —
  dialect, trace/span id, name, `oi_kind`, model, provider, token counts, `cost_usd`,
  duration, attribute count.

  It was not a logging preference, it was a third of the ingest hot path. A callgrind
  profile of `evald serve` ingesting 3,000 spans over OTLP/HTTP (compaction off) measured
  **~113,000 instructions per span at the default filter and ~75,000 with `RUST_LOG=warn`**:
  formatting and ANSI-colouring those ~14 fields cost **~38,000 instructions per span**,
  with `Event::dispatch` inclusive at ~28% of all instructions. Every default server paid
  that on every span, at whatever rate spans arrived, whether or not anyone was reading
  stderr — and since `bench/run.sh` sets no `RUST_LOG`, the published throughput numbers
  paid it too.

  The per-request `info` summary (`resource_spans`, `spans`) stays exactly where it was, so
  the default server still shows that ingest is happening. The level is now tested once per
  request rather than once per span — the `debug!` macro's own first gate, hoisted out of
  the loop — so a filtered-out per-span line costs nothing per span.

  Measured end to end on a 4-vCPU VM (8 connections, two rounds, one release binary): the
  new default and `RUST_LOG=warn` are within 0.5% of each other at ~33.5 µs of server CPU
  per span, while restoring the per-span line costs **38.3 µs — +14% CPU and −7%
  throughput**. That box is bound by fsync rather than CPU, so it is a floor.

  `docs/OPERATIONS.md` § Logs and `docs/CONFIG.md` § Logging document the default and the
  opt-in; `docs/BENCHMARKS.md` and `bench/README.md` now state which filter a benchmark
  number assumes. The evald rows in `docs/BENCHMARKS.md` predate this change and were
  measured with the per-span line on, so they understate a default server; they are marked
  as such rather than restated from different hardware.

- **`--max-hot-spans` now defaults to 300,000, down from 1,000,000.** This is a behaviour
  change on upgrade: a store that sustains more than roughly 60,000 spans/s at the default
  5 s compaction interval will start shedding (`429 + Retry-After`) where it previously did
  not. Set `--max-hot-spans` explicitly to keep the old bound.

  The old default could not do its job. The bound exists so that a lagging compactor sheds
  ingest instead of exhausting memory, but at the measured ~1.9 KiB resident per 1 KiB span
  (`HOT_TIER_DECISION.md` §3) one million un-compacted spans is about **1.8 GiB** in spans
  alone — past the 1 GiB limit the project's own k3s and Helm manifests set for a node,
  whose comment claimed it "covers the hot tier riding an ingest burst". The OOM killer
  arrived before the bound could shed, which is exactly the failure the bound is there to
  prevent.

  The new default is sized by measuring the **whole process** at a full cycle — tier filled,
  a bounded read, compaction, a cold merge, a SQL aggregate — not the tier alone, since
  those transients land together on a busy node. At 300,000 the peak is ~852 MiB including a
  serve process's own ~114 MiB, or 83% of that 1 GiB limit, leaving ~172 MiB for a heavier
  query. 350,000 reaches 92% and 500,000 exceeds the limit outright;
  `HOT_TIER_DECISION.md` §4 and `docs/CONFIG.md` carry the table and the arithmetic for
  sizing the bound and the memory limit from each other.

  Headroom over normal operation: six sealed segments at the default seal threshold, and
  about six times the steady-state window of the measured fleet deployment.

### Fixed
- **A bounded SQL query no longer materialises the whole result.** `POST /v1/sql` and
  `evald query` both pass a row cap, but the cap was applied *after* `collect()` had already
  built every row the plan produced — so `SELECT * FROM spans` with a limit of 1 assembled
  the entire store in Arrow memory to return one row, then dropped it. The cap is now a
  `Limit` in the plan, so the executor stops pulling batches instead. It fetches one row past
  the cap, which is what keeps `truncated` answerable without paying for the rest. `EXPLAIN`
  is exempt: it has to be the root of its own plan, and its output is a handful of lines.

  This is the same collect-then-truncate as the hot-tier read below, one layer up; the
  bounded-read claim was only half true while the SQL path still did it.

- **A bounded read no longer copies the whole hot tier.** `Store::query` collected every
  matching span and truncated afterwards, so `GET /v1/spans?limit=100` against a full hot
  tier allocated a second copy of it — 1.6 GiB, to return 100 rows — and then dropped it.
  It now keeps a bounded selection of the newest rows as it scans, cloning only survivors,
  and a hot span that loses cannot let its cold twin through (identity still beats rank).
  Measured at a million un-compacted spans: **1.26 s against 3.27 s**, with the extra copy
  gone. Unbounded reads (`GET /v1/traces/{id}`, counting the store) keep collecting and
  sorting, which is faster when there is nothing to bound.

- **The read path's dedup set is a quarter of the size.** A read keys every resident span so
  a cold block cannot re-emit one the hot tier already has. That key was a pair of cloned
  `String`s — 48 bytes in the table and two heap allocations per span, about 0.3 KiB all in.
  The ids evald stores are a 16-byte trace id and an 8-byte span id written as lowercase hex,
  so the key is now those 24 bytes decoded back, held inline: **~0.07 KiB per resident span**,
  measured, with no heap in the canonical case.

  It is exact, not hashed. A fixed-width hash would be smaller still and would put a silent
  wrong answer — a span missing from a result — on the read path, which is the one failure
  this store refuses to have and the one no test could reliably catch. An id that is not
  canonical hex keeps its exact text instead, as a pair rather than a joined string, so no
  separator can make two different identities compare equal.

  Two smaller wins came with it: the set is sized up front for an unfiltered read, so it
  never holds an old and a new table at once while doubling; and the cold phase no longer
  clones the hot set to stay retry-safe, which was a second copy of the largest structure on
  the path, allocated on every read.

- **The open-time sweep no longer logs one line per file.** It reports a single summary
  instead. On a store that merges, every merge input is unreferenced between its commit and
  the grace-window reclaim, so a process that exits inside that window left thousands of
  files for the next open to collect — which produced thousands of startup WARN lines, and
  could block `evald query` outright when its stderr went to a pipe the caller did not
  drain until exit.

## [0.2.0] - 2026-07-13

A redesigned console and a cleaner OSS/EE boundary.

### Added
- **New console** — the embedded UI is rebuilt as a Vite + React + TypeScript app,
  data-driven from a view registry: Overview, Traces (trace list → span tree → span
  detail with `gen_ai.*` attributes + token usage), Evals, Scores, a SQL console, and
  Cost (token/spend attribution grouped by model / provider / service / user). Still
  compiled to a static bundle and embedded in the binary — no Node at Rust build time,
  works air-gapped.
- **Standalone frontend image** (`mancube/evald-console`) — nginx serving the console
  with an SPA fallback and a `/v1` reverse proxy (`EVALD_API_URL`), for serving the UI
  apart from the store. See `docs/DOCKERHUB-CONSOLE.md`.
- **`docs/INSTRUMENTATION.md`** — how to point an LLM app at evald over OTLP
  (auto-instrumentation quickstarts, the attributes evald reads, attaching scores).
- **`GET /v1/meta`** — an edition/version handshake the console reads at boot.

### Changed
- **OSS/EE console split** — the OSS crate's embedded bundle now contains only the
  local-node surfaces; the Fleet surfaces live in the private `ee/` tree and are served
  by the fleet-query node from its own bundle. A build-time test guards the boundary so
  no Fleet view can re-enter the OSS bundle.

## [0.1.0] - 2026-07-13

First public release — an embedded OTel-native trace + eval store as a single static
binary: no container, no database, no Python runtime.

### Added — evaluators, judge & reporting
- **Full Tier-1 evaluator set** — closes the MVP "full set" gate. Adds four deterministic,
  zero-cost scorers to the eval config's `evaluators:`: `equals_numeric` (numbers equal
  regardless of textual form — `"1.0" == "1"`), `json_schema` (validate `output` against an
  inline JSON Schema; non-JSON fails, a schema gate must not wave garbage through), and the
  span-derived `latency` (`max_ms`) and `cost` (`max_usd`) gates, which read
  `latency_ms`/`duration_ns` and `cost_usd` from a dataset item's `metadata` (the span
  attributes materialized into the JSONL row). A missing field **skips** the item (never a
  fabricated pass/fail). `json_schema` uses the `jsonschema` crate with
  `default-features = false`, dropping its HTTP/file `$ref` resolvers — inline schemas only, so
  the default build stays fully offline (no `reqwest`/`hyper`). All four flow through the same
  aggregation, threshold gate, and `eval compare` significance path as the existing scorers.
- **Judge calibration + bias correction** (`evald eval calibrate --judge <name>`) — measure how
  far an LLM-as-judge drifts from human ground truth, **offline** against your own labels. Pairs
  each judge score with the human annotation on the **same span/trace** (evald is OTel-native, so
  the span id IS the join key — no extra bookkeeping) and reports the signed **bias**
  (`judge − human`), **MAE**/**RMSE**, **Pearson** correlation, a `(1 − α)` **confidence interval
  on the bias** (paired-difference Student's-t, reusing the dependency-free `stats` module), and —
  for bias correction — the affine map `human ≈ intercept + slope · judge` that realigns the
  judge's scale to the human's. A `RECALIBRATE` verdict fires when per-item disagreement (MAE) or a
  statistically-significant bias exceeds `--threshold`; `--fail-on-divergence` turns that into a CI
  gate against judge drift. Fully offline (no network, no key, no feature) and deterministic.
- **Tier-3 LLM-as-judge** (`judges:` in the eval config) — model-graded evaluation for criteria a
  deterministic check can't cover. Declarative,
  BYO-key, with built-in rails: `g_eval` (criteria grading), `qa_correctness` (reference-based),
  `answer_relevancy` (reference-free), `faithfulness` / `hallucination` and RAGAS
  `context_precision` / `context_recall` (RAG, over a per-item `context`), and safety rails
  `toxicity` / `bias` (1.0 = safe/unbiased). `evald eval run --estimate` previews the judge token
  usage + cost for a config **without** calling any provider (offline, no feature needed; skips
  already-cached items; indicative price table). Judge scores flow through the **same**
  aggregation, threshold gate, and `eval
  compare` significance path as the Tier-1 scorers, and are cached locally
  (`<data-dir>/judge_cache.redb`) so re-running an unchanged eval costs zero tokens.
  **Off by default**: the HTTP backend (Anthropic / OpenAI) is behind the `judge` cargo feature,
  so the default build pulls no `reqwest` and makes no outbound call; the key is read from
  `ANTHROPIC_API_KEY` / `OPENAI_API_KEY` at call time only — never logged, persisted, or hashed
  into a cache key — and a `*_BASE_URL` env var points at an internal gateway. Model replies are
  parsed defensively (located JSON, score clamped to `[0,1]`). Example: `examples/eval/judge.yaml`.
- **`evald cost`** — token & cost attribution report. Groups the already-normalized
  per-span `cost_usd` + token counts by `--by model|user|session|service|provider`
  straight over the `spans` table (no new storage), surfacing `(untagged)` spans so
  partial tagging is visible. `cost_usd` shows when a span carried an `llm.cost.*`
  attribute; token totals are always available.

### Changed
- **`POST /v1/span_annotations` now returns Phoenix's `422 {"detail":[…]}`** on a
  malformed body (was `400` + text), matching the Phoenix/FastAPI validation-error
  contract so a Phoenix client's error handling works unchanged. Verified against the
  Phoenix OpenAPI spec: the `{"data":[…]}` envelope, the `LLM`/`CODE`/`HUMAN`
  `annotator_kind`, `result{label,score,explanation}`, `identifier` upsert, and the
  `{"data":[{"id":…}]}` success shape all match; the Phoenix REST contract defines **no**
  auth scheme, consistent with evald's unauthenticated OSS core.

### Fixed
- **Code-review hardening (PR #432).** A batch of correctness/robustness fixes from review:
  - **Significance test no longer manufactures certainty.** `welch_t_test` returned `t = ±∞`,
    `p = 0` for two constant-but-different samples (e.g. `2/2` vs `0/2`); it now reports that case
    untestable (`None`) so the gate falls back to the raw-delta check instead of claiming proof.
  - **`evald cost` totals are honest.** The `TOTAL` row is now a true unbounded aggregate over
    every span (was the sum of only the `--limit`-truncated rows), the breakdown notes when groups
    are hidden by `--limit`, and a bucket with mixed known/unknown `cost_usd` is flagged partial
    (`*`) instead of silently understating spend. Grouping is on the raw column (label applied in
    the projection), so a value literally named `(untagged)` no longer merges into the NULL bucket.
  - **Judges fail closed.** A malformed judge reply now scores the item `0.0` (failed) instead of
    skipping it, so an all-unparseable judge can't pass the threshold gate as "scored nothing";
    `JudgeSpec::validate` rejects an out-of-range `pass_threshold` or a `g_eval` judge with empty
    `criteria` up front (at every entry point, including the public `score_items`); and the cache
    canon is length-prefixed (delimiter-injection-safe).
  - **EE control plane.** Billing aggregates meters by unit before applying the free allowance
    (split meters can't dodge the bill); role-based authorization matches every error variant (fail
    closed); `VerifiedPrincipal` fields are private with a `pub(crate)` constructor so the tenant
    boundary is enforced, not conventional.
  - **OSS sync + release.** The mirror push protects `Formula/` (release-owned) from `rsync
    --delete`, a manual publish is gated to `main` (the gate reads `github.ref_*` via `env`, not
    inline `${{…}}`, to avoid shell template-injection on a crafted ref name), the release
    build/publish use `--locked`, and `.dockerignore` excludes `.env`/`secrets`/`local`.
  - **Crash test** now SIGKILLs during *active* ingest (a background sender stays in flight) and
    runs the recovery query under a timeout with captured stderr.
- **SQL/`evald query` now sees compacted (cold) spans.** The `cold_spans` table was a
  `ListingTable` over a directory/glob of the time-partitioned tree
  (`blocks/YYYY/MM/DD/HH/*.parquet`); DataFusion's directory listing didn't match the
  nested files, so every span that had been flushed to a Parquet block silently
  disappeared from `POST /v1/sql` and `evald query` (the in-memory hot tier still showed,
  masking it at small scale). The cold table is now registered from the **explicit
  committed block paths the redb index records** — never a raw dir scan — which also
  excludes orphan blocks from a crashed flush, matching the REST read path. Surfaced by
  the new kill-9 integration test (below). The REST `/v1/spans` path was unaffected.

### Added — packaging, CI & release hygiene
- **Real `kill -9` crash-recovery integration test** (`tests/crash_recovery.rs`): spawns
  the actual `evald serve` binary, ingests over OTLP until spans are durably ACK'd, waits
  for a compaction to commit cold Parquet, ingests more (left in the hot tier/WAL), then
  SIGKILLs the process mid-flight and verifies on restart that every ACK'd span returns
  exactly once — no loss, no double-count. Uses only the std lib + serde_json (no
  HTTP-client dependency).
- Release-gating files for the first public OSS mirror: `LICENSE` (Apache-2.0),
  `NOTICE` (third-party attribution), `SECURITY.md`, `CONTRIBUTING.md`,
  `CODE_OF_CONDUCT.md`, and this changelog.
- **CI/packaging pipeline** for the public mirror: a `release` workflow (tag-driven)
  that builds static-musl (x86_64/aarch64) + macOS + Windows binaries, publishes a
  GitHub release with `SHA256SUMS`, publishes the crate to crates.io, bumps the
  Homebrew formula, and pushes a multi-arch distroless image; plus a `ci` workflow
  (fmt/clippy/test + static-musl build). `Dockerfile` (from-source) +
  `Dockerfile.release` (prebuilt binaries) + `.dockerignore`, `RELEASING.md`,
  `docs/DOCKERHUB.md`, and `cargo-binstall` metadata. Distribution channels:
  `cargo binstall evald`, `cargo install evald`, `brew install evald`,
  `docker run mancube/evald`.
- Five more deterministic Tier-1 evaluators (zero-cost, no network, no user code),
  rounding out the offline scorer set: `non_empty`, `contains_all` (partial-credit
  over a keyword list), `contains_any`, `length_bounds` (char-count min/max), and
  `numeric_tolerance` (absolute tolerance over numeric outputs; non-numeric inputs
  are skipped, not failed).
- **Statistical significance for `eval compare`** — `--significance [--alpha 0.05]` gates
  CI on a regression only when it is more than sampling noise. The aggregate Score now
  carries per-run sufficient statistics (n, pass_count, mean, variance); compare runs a
  dependency-free **Welch's two-sample t-test** and reports the p-value, the `(1 − α)`
  confidence interval on the delta, and a `signif`/`noise` verdict. The significance gate
  forgives a drop only when the test proves it is within noise; an untestable regression
  (a run predating the stats field, or n < 2) still gates. The default `--fail-on-regression`
  behavior (raw delta vs `--tolerance`) is unchanged. New `stats` module: regularized
  incomplete beta + Student's-t CDF/quantile, no `statrs`/`nalgebra` dependency. The new
  `Score.agg_stats` field is `Option` + serde-default, so the on-disk format stays
  backward/forward compatible.

### Added — core engine (store, ingest, query, eval, SPA)
- **OTLP/HTTP receiver** on `:4318` (`POST /v1/traces`) accepting protobuf
  (gzip-aware) and **OTLP-JSON**, decoded via `opentelemetry-proto` wire types.
- **Span normalization** unifying the OpenInference (`openinference.span.kind`)
  and OTel `gen_ai.*` conventions into one model: dialect auto-detect,
  model/provider, tokens mapped both directions (incl. cache-creation →
  cache_write), cost (price table fallback), I/O capture, lossless
  `raw_attributes`.
- **Durable two-tier store**: a fsynced write-ahead log as the ACK boundary → a
  background compactor flushing sealed segments to **time-partitioned Parquet**
  (Snappy), with a redb `trace_id`→block index + a compaction watermark. The
  hot→cold commit protocol is crash-safe (verified with `kill -9` during
  compaction). Overload sheds with `429 + Retry-After` — never a silent drop.
- **Read API**: `GET /v1/spans` (`?trace_id=&limit=`) and
  `GET /v1/traces/{trace_id}`, unioning hot ∪ cold and deduping by
  `(trace_id, span_id)`.
- **DataFusion SQL** over the Parquet blocks ∪ hot tier ∪ scores
  (`POST /v1/sql` + `evald query`); read statements only.
- **Universal Score store** (redb): `POST`/`GET /v1/scores`,
  `GET /v1/scores/{id}`, and a Phoenix-compatible `POST /v1/span_annotations`
  (`{"data":[…]}` envelope).
- **Offline eval-regression runner** — the core of evald: `evald eval run` scores a JSONL
  dataset with deterministic Tier-1 evaluators (`exact_match`, `contains`,
  `regex`, `json_valid`, `levenshtein`), persists per-item + aggregate Scores, and
  **exits non-zero on a threshold regression** (a CI gate).
- **`evald eval compare <runA> <runB>`** — diffs two runs' aggregates by
  evaluator; `--fail-on-regression [--tolerance]` is a second CI gate.
- **Embedded SPA** (rust-embed): trace list → span tree → scores + a SQL console,
  served at `/`, works air-gapped.

> Pre-1.0: on-disk formats and the HTTP/CLI API may change between minor versions
> until the GA format-freeze (see `PLAN.md`).
