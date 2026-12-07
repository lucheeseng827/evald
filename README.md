<img src="docs/images/evald-logo.svg" alt="" width="72">

# evald

**evald — an OTel-native trace + eval store in one static binary.** Point your
OpenInference/OTel exporter at `localhost:4318`, see your traces, run evals from a
JSONL dataset, get scores keyed to the exact span. No database, no Python runtime,
no container required — a single static musl binary that runs on your laptop or
inside a locked-down CI runner.

[![License: Apache-2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)
[![Release](https://img.shields.io/github/v/release/lucheeseng827/evald?sort=semver)](https://github.com/lucheeseng827/evald/releases)
[![crates.io](https://img.shields.io/crates/v/evald)](https://crates.io/crates/evald)
[![Docker pulls](https://img.shields.io/docker/pulls/mancube/evald)](https://hub.docker.com/r/mancube/evald)
[![Image size](https://img.shields.io/docker/image-size/mancube/evald?sort=semver&label=image)](https://hub.docker.com/r/mancube/evald)
[![Platforms](https://img.shields.io/badge/platform-linux%2Famd64%20%7C%20arm64-informational)](https://hub.docker.com/r/mancube/evald)

**Status: released.** The current release is **0.6.1**. Each tagged release publishes:
- static binaries for Linux (musl, `x86_64` and `aarch64`), macOS (`x86_64` and `aarch64`) and
  Windows (`x86_64`), with a signed `SHA256SUMS`, an SPDX SBOM and an air-gap bundle, on the
  [GitHub release](https://github.com/lucheeseng827/evald/releases);
- multi-arch images (`linux/amd64`, `linux/arm64`): `mancube/evald`, and the console on its
  own, `mancube/evald-console`;
- the `evald` crate on crates.io;
- a Homebrew formula (`brew tap lucheeseng827/evald https://github.com/lucheeseng827/evald`).

> `evald serve` runs an OTLP/HTTP receiver on
> `:4318` that accepts `POST /v1/traces` in **both** protobuf (gzip-aware) and
> **OTLP-JSON**, **normalizes** each span into one model unifying the OpenInference and
> `gen_ai.*` conventions, and **durably stores** it through a real two-tier engine: a
> fsynced write-ahead log (the ACK boundary) → a background compactor that flushes sealed
> segments to **time-partitioned Parquet** (Snappy), with a **redb** `trace_id`→block
> index + a compaction **watermark**, then truncates the WAL. The hot→cold commit protocol
> is crash-safe — verified with a real `kill -9` *during compaction*: spans come back from
> cold Parquet + WAL replay with no loss and no double-count. The Parquet blocks are plain
> columnar files you can query in DuckDB/pandas. **Scores** are durable too: the universal
> Score object (eval / human / API, targeting a span/trace/session/run) is stored in redb,
> with `POST`/`GET /v1/scores`, `GET /v1/scores/{id}`, and a **Phoenix-compatible**
> `POST /v1/span_annotations`. Read traces back with `GET /v1/spans` and
> `GET /v1/traces/{trace_id}` (hot ∪ cold, deduped); overload sheds with `429 + Retry-After`.
> The **offline eval runner** is live too: `evald eval run` scores a
> JSONL dataset with deterministic Tier-1 evaluators (exact_match, contains, contains_all,
> contains_any, regex, json_valid, non_empty, length_bounds, levenshtein,
> numeric_tolerance), persists per-item + aggregate Scores, and **exits non-zero on a
> threshold regression** (a CI gate). And `evald eval compare <runA> <runB>` reads those
> persisted aggregates back and **diffs two runs by evaluator** — with `--fail-on-regression
> [--tolerance]` it's a second CI gate that fails the build when a run gets worse, and with
> **`--significance`** that gate is **statistically honest**: a drop fails the build only when
> a dependency-free t-test shows the `(1 − α)` confidence interval excludes zero — so sampling
> noise on a small dataset doesn't flag a phantom regression. When both runs scored the same
> items (matched by item `id`) the test is **paired** on the per-item differences, which sees a
> real change that an unpaired test calls noise; otherwise it is Welch's, and the output says
> which and why. The MVP pieces are all in:
> **DataFusion SQL over the Parquet blocks** (`POST /v1/sql` + `evald query`, with `spans` ∪
> `scores` tables so the OTel-native join is one query away), and the **embedded SPA**
> (rust-embed — trace list → trace tree → scores, plus a SQL console; bundled into the binary,
> works air-gapped) served at `/`. See [`PLAN.md`](./PLAN.md) §4 and the
> [Architecture](#architecture) diagrams. Last updated 2026-09-24.

## See it in action

The embedded console (served at `/`, bundled into the binary) — one edition-aware SPA:
the OSS node shows the **Local node · OSS** surfaces below; an EE fleet node lights up an
extra **Fleet · EE** group. The images are evald 0.6.0 over a seeded demo store (three support-agent
sessions, a RAG app, a ticket classifier across Anthropic, OpenAI, Gemini and a local model, with
eval scores and human labels), taken by [`scripts/console-shots`](./scripts/console-shots/README.md),
which retakes them the same way.

| Overview — spans, traces and scores at a glance, the ingest pipeline, eval scores by evaluator, cost by model, recent scores | Cost — tokens and spend per model, priced from the built-in table; also grouped by provider / service / user |
|---|---|
| [![evald console overview](./docs/assets/console-overview.png)](./docs/assets/console-overview.png) | [![evald console cost](./docs/assets/console-cost.png)](./docs/assets/console-cost.png) |

| Traces — trace list → span tree → span detail: `gen_ai.*` attributes, tokens and cost, scores on the span, the prompt and the reply | Sessions — agent sessions with trajectory columns (turns, steps, tool errors, repeated calls, a suspected loop), one opened to its turns |
|---|---|
| [![evald console traces](./docs/assets/console-traces.png)](./docs/assets/console-traces.png) | [![evald console sessions](./docs/assets/console-sessions.png)](./docs/assets/console-sessions.png) |

| SQL console — read-only DataFusion over `spans` ∪ `scores`, saved queries, a join run | Scores — every score in one store, from evals, human review and the API |
|---|---|
| [![evald SQL console](./docs/assets/console-sql.png)](./docs/assets/console-sql.png) | [![evald console scores](./docs/assets/console-scores.png)](./docs/assets/console-scores.png) |

*Evals* (runs compared as `eval compare` does), *Review* (label a queue by hand, keyboard first,
for `eval calibrate`) and account *Settings* round out the OSS group; **Tenants · Members ·
Billing · Audit · Fleet · Judge keys** appear on an EE fleet node. See
[docs/INSTRUMENTATION.md](./docs/INSTRUMENTATION.md) to point your own app at it.

## What it is

evald is one process / one binary that combines two things that today only exist
separately:

1. an **OTLP/OpenInference trace store** with embedded, restart-durable storage that
   absorbs high-write OTLP span bursts, and
2. a **built-in offline eval-regression runner** — datasets, deterministic scorers,
   `eval run` / `eval compare` with CI exit codes, run-vs-run diffing.

The focus is the **offline dataset/experiment eval-regression loop with CI exit codes
in a zero-runtime static binary**, aimed at air-gapped / regulated / CI environments
where a Python runtime or a container is disqualifying.

## Performance

Measured on one box: with the
group-commit writer evald ingests **56k spans/s at 32 connections (95k with 100-span
batches), fsynced-before-ACK, on 1.8 cores with an 8.5 MB idle RSS**. Accepted spans
are durable (the WAL append is the ACK boundary); beyond ingest+flush throughput evald
applies backpressure and sheds with `429/503 + Retry-After` rather than dropping
silently.

## Install

One static binary with no runtime dependencies. Pick one:

```bash
# Linux / macOS: downloads the release archive for your machine, refuses it unless its checksum is
# in the release's SHA256SUMS (and, when cosign is installed, unless that file is signed by evald's
# release workflow), and installs to ~/.local/bin. No root. It says so when ~/.local/bin is not
# on your PATH (on a fresh Ubuntu or macOS it is not).
curl -fsSL https://raw.githubusercontent.com/lucheeseng827/evald/main/install.sh | sh

# Homebrew (macOS, Linux). This repository is its own tap.
brew tap lucheeseng827/evald https://github.com/lucheeseng827/evald && brew install evald

cargo binstall evald     # the prebuilt release binary, via cargo-binstall
cargo install evald      # from source, via crates.io

# Docker: serves OTLP/HTTP + UI on 4318 and OTLP/gRPC on 4317, the store in a named volume.
docker run -d -p 127.0.0.1:4318:4318 -p 127.0.0.1:4317:4317 -v evald-data:/data mancube/evald
```

- **Windows:** `evald-x86_64-pc-windows-msvc.zip` from the [releases](https://github.com/lucheeseng827/evald/releases).
- **A pinned version:** `… | sh -s -- --version v0.6.1`, or `--dir /usr/local/bin` for another location.
- **Air-gapped or behind a mirror:** copy a release's files (`evald-<target>.tar.gz`, `SHA256SUMS`,
  `SHA256SUMS.sig`, `SHA256SUMS.pem`) to an internal store, then
  `EVALD_DOWNLOAD_BASE=<directory or URL> sh install.sh`.
- **Verify by hand:** [`docs/OPERATIONS.md` § Verify what you pulled](./docs/OPERATIONS.md#verify-what-you-pulled).
- **As a service:** [`compose.yaml`](./compose.yaml) (evald + console) or the systemd unit
  [`ops/evald.service`](./ops/evald.service).

### Point a coding agent at it

<!-- clean-machine:begin -->
```bash
curl -fsSL https://raw.githubusercontent.com/lucheeseng827/evald/main/install.sh | sh && export PATH="$HOME/.local/bin:$PATH"
evald serve &                          # loopback :4318 (HTTP) and :4317 (gRPC)
eval "$(evald connect claude-code)"    # Claude Code's events: every model call, tool call, cost
claude                                 # use it as usual, then:
curl -s localhost:4318/v1/sessions     # each session's calls, tool calls, failures and cost
```
<!-- clean-machine:end -->

From a machine with nothing on it, that is three commands before the agent runs. CI runs these
lines as written on a bare `ubuntu` container on every change, with a real Claude Code, through
to the session they record ([`scripts/clean-machine.py`](./scripts/clean-machine.py) lists the
two stand-ins: this tree's build as the release, and a stub model provider). The `export` puts
`~/.local/bin` on this shell's PATH; add it to your shell's profile to keep it.

`evald connect codex` (an `[otel]` table for `~/.codex/config.toml`) and
`evald connect gemini-cli` do the same for Codex CLI and Gemini CLI. Each mapping is tested
against a session captured from that tool's real CLI
([INSTRUMENTATION.md § Coding agents](./docs/INSTRUMENTATION.md#coding-agents)).

(`evald sessions` prints the same as a table, over a store no server holds: the store's lock is
exclusive, so stop the server or point it at another `--data-dir`.)

`evald connect otel-app` and `evald connect collector` print the same for any OpenTelemetry app
or an OTel Collector fan-out ([`docs/INSTRUMENTATION.md`](./docs/INSTRUMENTATION.md#coding-agents)).
Seven agent frameworks have a tested recipe in [`examples/recipes/`](./examples/recipes/README.md):
LangGraph, the OpenAI Agents SDK, Pydantic AI, CrewAI, the LiteLLM proxy, the Vercel AI SDK and
the Claude Agent SDK.

### Let the agent ask evald

```bash
evald connect --mcp claude-code     # or codex, gemini-cli, cursor
```

This registers evald's MCP server with the tool and installs four short skills: curating a
dataset, writing an evaluator, reading a comparison and calibrating a judge
([`docs/CONFIG.md`](./docs/CONFIG.md#evald-connect---mcp-tool)).

`evald serve` is also an MCP server: the agent can query your own traces, sessions, costs and
eval runs ("which session cost the most today?", "why did run B regress?"). Read-only unless
you grant write scopes, one per tool: `serve --mcp-allow-writes=datasets,scores,monitors,evals`
lets it curate a dataset, label, backtest a monitor and run an eval, and every write it makes or
is refused is audited. The answers come from the local store and stay on the machine; `run_eval`
calls a judge only with the `judge-calls` scope
([`docs/API.md`](./docs/API.md#write-tools-and-their-scopes)).

## Getting started

The target UX (✅ = works today at PoC step 8; the rest land per [`PLAN.md`](./PLAN.md) §4):

```bash
# 1. run the store (single binary, no dependencies)
evald serve                       # ✅ OTLP/HTTP receiver on :4318 + durable store + query/SQL API + UI

# 2. repoint any OpenInference/OTel SDK — one env var
export OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318
#    ... run your LLM app; spans are normalized + durably stored (✅ today) ...
#    full walkthrough (auto-instrument Anthropic/OpenAI/LangChain, manual spans,
#    the attributes evald reads) → docs/INSTRUMENTATION.md

# 3. read traces back                               (✅ today)
curl localhost:4318/v1/spans                 # recent spans (?trace_id=&limit=)
curl localhost:4318/v1/traces/<trace_id>     # one trace, in arrival order
open  http://localhost:4318/                 # ✅ the embedded UI — trace list → tree → scores

# 4. attach a score to a span/trace                 (✅ today)
curl localhost:4318/v1/scores -d '{"span_id":"<id>","name":"exact_match","value":1}'
curl 'localhost:4318/v1/scores?span_id=<id>'           # scores on a span
#   Phoenix clients can POST to /v1/span_annotations ({"data":[...]}) instead.
#   An OTel GenAI evaluator can also emit a `gen_ai.evaluation.result` span event: evald stores it as
#   a score (docs/INSTRUMENTATION.md), and `evald scores export --format gen_ai-event` reads them back.

# 5. run an offline eval and gate CI on it                            (✅ today)
evald eval run --config eval.yaml       # ✅ exit-nonzero if a threshold regresses
evald eval compare run_a run_b          # ✅ diff two runs' aggregates by evaluator
evald eval compare run_a run_b --fail-on-regression --tolerance 0.02
#                                       # ✅ exit-nonzero if a run regressed > tolerance
evald eval compare run_a run_b --fail-on-regression --significance --alpha 0.05
#   ✅ statistically honest gate: a drop fails CI only when a t-test shows it's beyond
#      sampling noise (the 95% CI on the delta excludes 0) — small-dataset noise won't flag.
#      Paired (plus a bootstrap CI) when both runs scored the same item ids, else Welch's.
evald eval run --config eval.yaml --junit report.xml
#   ✅ --junit (also on `eval compare` and `suite run`) writes a JUnit XML report that CI test tabs
#      render — written even when the gate fails; the exit code is unchanged (docs/CONFIG.md).

# 5b. (optional) Tier-3 LLM-as-judge — BYO-key, OFF by default, results cached.
cargo build --features judge          # the network backend is feature-gated
export ANTHROPIC_API_KEY=sk-ant-...                 # (or OPENAI_API_KEY) — read at call time only
evald eval run --config examples/eval/judge.yaml --data-dir /tmp/evald --estimate   # preview $ first
evald eval run --config examples/eval/judge.yaml --data-dir /tmp/evald              # then run
#   rails: g_eval · qa_correctness · answer_relevancy · faithfulness · hallucination ·
#          context_precision · context_recall · toxicity · bias.
#   --estimate previews token+cost offline (no key, no call). Judge means flow through the same
#   threshold gate + significance as Tier-1; re-runs are free (cached in judge_cache.redb).
#   Or judge on your own server (vLLM, Ollama, llama.cpp, TGI): an `endpoints:` entry in the
#   config, no key. Check it can judge first:
evald judge probe --base-url http://localhost:11434/v1 --model qwen2.5:7b
#   Which open-weight judge to try, and how to check it on your own labels: docs/JUDGES.md.
#   evald beside Ollama or vLLM in one command: ops/stacks/. One node on Kubernetes: ops/helm/evald.

# 5c. calibrate a judge against your own human labels — measure trust (✅ today, OFFLINE, no key)
evald review --reviewer you --rubric correct=pass --sample 50 --data-dir /tmp/evald  # label by hand
evald eval calibrate --judge judge_g_eval --human correct --data-dir /tmp/evald
#   pairs each judge score with the HUMAN annotation on the same span (span_id IS the join key)
#   and reports bias (judge−human), MAE/RMSE, Pearson, a confidence interval on the bias, and the
#   bias-correcting affine map  human ≈ intercept + slope·judge.  --fail-on-divergence makes it a
#   CI gate against judge drift.

# 6. query the store with SQL (DataFusion over the Parquet blocks ∪ scores)   (✅ today)
curl localhost:4318/v1/sql -d '{"sql":"SELECT model, COUNT(*) n, SUM(total_tokens) tok FROM spans GROUP BY model ORDER BY tok DESC"}'
evald query "SELECT s.model, AVG(sc.num_value) FROM spans s \
             JOIN scores sc ON sc.target_id = s.span_id GROUP BY s.model"
#   the OTel-native join — span_id IS the key — in one line, no ETL.

# 7. attribute token spend                                                    (✅ today)
evald cost --by model        # spans · tokens · cost_usd per model (also: user|session|service|provider|version|prompt_version|attr:<key>)
#   untagged spans are surfaced as (untagged) so partial tagging is visible. cost_usd is the
#   span's own `llm.cost.*` if it had one, else evald prices it from the model + token counts
#   (a built-in price table; `--price-table` adds/overrides models). A model with no price shows
#   as (no price), never $0. `evald cost --price-table t.json` re-prices from stored tokens.

# 8. latency, exactly                                                         (✅ today)
evald latency --by model     # nearest-rank p50/p95/p99 + time-to-first-token where spans carry it
#   and the same usage — cost, tokens, latency histogram, rolling eval scores — is on /metrics
#   (labelled by provider, model, service only), ready for the Prometheus you already run.
```

**Run an eval now** — there's a ready-made dataset + config under
[`examples/eval/`](./examples/eval):

```bash
evald eval run --config ./examples/eval/eval.yaml --data-dir /tmp/evald
#   prints a per-evaluator report (mean / pass_rate / threshold / pass|FAIL),
#   persists the scores, and exits 0 (all thresholds met). Bump exact_match's
#   threshold to 0.90 in the config to watch the CI gate fail with exit code 1.
#   Note the printed `run_id:` — that's what `eval compare` diffs.

# Then diff two runs by evaluator (each `eval run` prints a fresh run_id):
evald eval compare <run_id_a> <run_id_b> --data-dir /tmp/evald
#   prints  evaluator | run_a | run_b | delta | change  per evaluator.
#   Add --fail-on-regression [--tolerance 0.02] to exit non-zero when run B
#   dropped more than the tolerance below run A — a second, run-vs-run CI gate.
```

**Try it now (no SDK, no app):** `evald demo` writes a store with a Claude Code session, a small
RAG app's traces (one failed call) and eval scores, all from the last half hour:

```bash
evald demo --data-dir /tmp/evald-demo                    # writes it, prints what to try next
evald serve --data-dir /tmp/evald-demo                   # then open http://127.0.0.1:4318/
curl -s localhost:4318/v1/sessions                       # the three sessions, rolled up
# kill -9 the server and start it again: everything is still there (fsynced before each ACK).
```

**Gate CI on it:** `uses: lucheeseng827/evald@v0.6.1` with `config: evals/eval.yaml` installs a pinned
evald, runs the eval, writes the JUnit report and the job summary, and fails the job when the gate
does ([`docs/CONFIG.md` § The GitHub Action](./docs/CONFIG.md#the-github-action)).

`evald doctor` checks a setup before you start it: the data dir, free disk, the ports, a
listener exposed without auth, the price table's age.

## Exposing evald on a network (auth)

By default `evald serve` binds **loopback** (`127.0.0.1:4318`) and runs with **no
authentication** — it is a local / single-tenant tool, and the threat model is
untrusted *input* on a *trusted* network (your laptop, a locked-down CI runner). Do
not put that default on a shared or public network unguarded.

For network exposure, evald ships an **optional bearer-token gate** (off by default).
Arm it and every request must carry `Authorization: Bearer <token>` — over HTTP
(OTLP ingest, the whole `/v1/*` API, and the SPA; a missing/wrong token is `401`)
and over OTLP/gRPC (the `authorization` metadata; a missing/wrong token is gRPC
`UNAUTHENTICATED`):

```bash
# Preferred — tokens in a file readable only by the evald user (one per line,
# `#` comments): keeps the secret out of the process list and shell history.
printf '%s\n' "$(openssl rand -hex 24)" > /etc/evald/tokens && chmod 600 /etc/evald/tokens
evald serve --otlp-http 0.0.0.0:4318 --auth-token-file /etc/evald/tokens
#   rotate:  add a new line, reload clients, then remove the old one.
#   env:     EVALD_AUTH_TOKEN=tok1,tok2 evald serve …   (comma-separated list)
#   flag:    evald serve --auth-token "<token>"         (trusted single-user host only —
#                                                         argv is visible in `ps`)

# clients attach the token as a header:
curl http://HOST:4318/v1/spans -H "Authorization: Bearer $EVALD_TOKEN"
export OTEL_EXPORTER_OTLP_HEADERS="Authorization=Bearer $EVALD_TOKEN"   # OTLP SDKs
```

Prefer `--auth-token-file` (or `EVALD_AUTH_TOKEN`) on shared hosts: a token passed
as `--auth-token` on the command line is visible in the process list (`ps`,
`/proc/<pid>/cmdline`) to other local users, so the flag form is only appropriate on
a trusted single-user host. Tokens are ≥16 printable-ASCII chars (rejected at boot
otherwise), matched by SHA-256 digest, and never logged; multiple tokens support
rotation and per-client revocation. Binding off-loopback with no token logs a loud
startup warning.

This is a **shared-secret gate, not TLS and not per-user identity.** If the network
between clients and evald is untrusted, terminate TLS at a reverse proxy — nginx,
Caddy, or an mTLS mesh in front of any app, zero code changes — even with the token
gate on. For per-tenant identity / OIDC, use the separately-licensed `ee`
fleet layer. Full details: [OPERATIONS.md § Security posture](./docs/OPERATIONS.md#security-posture)
and [SECURITY.md](./SECURITY.md).

## Architecture

### High-level view

evald is **one process / one static binary** with no external services. An OTLP
receiver (HTTP `:4318` in MVP; gRPC `:4317` in Beta) decodes + normalizes each span and
hands it to a **single in-process writer task**. That writer appends to a **durable WAL
— the ACK boundary** (fsync *before* the client ACK), then inserts into an in-memory
**hot tier**. A **background compactor** flushes sealed WAL segments to
**time-partitioned Parquet** (the cold tier) under a crash-safe commit protocol, indexed
by **redb** (`trace_id`→block + a compaction watermark). **DataFusion** (pure-Rust, no
C++ → clean static musl) runs SQL over the cold Parquet blocks unioned with the hot
tier; the **axum** API, the embedded **SPA**, and the offline **eval runner** sit on top.
The eval runner and analytical queries run **off the ingest hot path**, so a scan never
contends with the OTLP firehose.

[![evald system context](docs/images/architecture-system-context.png)](docs/images/architecture-system-context.png)

<sub>Redrawn from the Mermaid source below. The drawing folds the bounded mpsc into the
receiver that applies its backpressure, merges the compactor with the cold tier it
produces, merges the two redb tables into one store, and merges the API, SPA and eval
runner into one read-surface node. Source:
[`docs/images/architecture-system-context.html`](docs/images/architecture-system-context.html).
The same topology as Mermaid, for diffing and for editing the drawing from:</sub>

```mermaid
flowchart TD
    sdk["LLM app + OpenInference / OTel exporter<br/>OTEL_EXPORTER_OTLP_ENDPOINT=:4318"]

    subgraph evald["evald — single static binary (no external services)"]
      direction TB
      recv["Receiver · axum :4318<br/>decode protobuf / OTLP-JSON / gzip<br/>→ normalize → NormalizedSpan"]
      chan["bounded mpsc<br/>backpressure → 429/503 + Retry-After"]
      writer["single writer task"]
      wal[("WAL — the ACK boundary<br/>append + fsync, then ACK")]
      hot["hot tier — recent spans (in memory)"]
      comp["background compactor<br/>hot→cold commit protocol §1.3"]
      cold[("cold tier<br/>blocks/YYYY/MM/DD/HH/*.parquet (Snappy)")]
      idx[("redb — trace_id→block + watermark")]
      scoredb[("redb — universal Score store")]
      df["DataFusion — SQL over Parquet ∪ hot (deduped)"]
      api["API + SQL · axum<br/>/v1/traces /v1/spans /v1/scores /v1/sql"]
      spa["embedded SPA · rust-embed<br/>trace list → tree → scores · SQL console"]
      evalr["eval runner — offline regression loop (off hot path)"]
    end

    sdk -->|"POST /v1/traces"| recv --> chan --> writer --> wal --> hot
    hot --> comp --> cold
    comp --> idx
    cold --> df
    hot --> df
    scoredb --> df
    df --> api --> spa
    scoredb --> api
    evalr --> scoredb
    cold -. "plain Parquet — also DuckDB / pandas / external DataFusion" .-> ext["external readers"]
```

### Event / call flow

**Ingest** — the WAL append is the ACK boundary, so client latency is decoupled from
compaction; on overload evald sheds explicitly rather than dropping silently:

```mermaid
sequenceDiagram
    autonumber
    participant SDK as OTel SDK
    participant API as Receiver :4318
    participant W as Writer task
    participant WAL as WAL (fsync)
    participant Hot as Hot tier
    SDK->>API: POST /v1/traces (protobuf / JSON / gzip)
    API->>API: decode → normalize → NormalizedSpan[]
    API->>W: enqueue on bounded mpsc
    alt channel full (overload)
        API-->>SDK: 429 + Retry-After (shed — never a silent drop)
    else accepted
        W->>WAL: append batch + fsync
        WAL-->>W: durable
        W->>Hot: insert (off the ACK path)
        W-->>API: ACK
        API-->>SDK: 200 OTLP success
    end
```

**Query** — `POST /v1/sql` (and `evald query`, and the SPA's SQL console) register
`spans` (hot ∪ cold, deduped by `(trace_id, span_id)`) and `scores`, then run DataFusion:

```mermaid
sequenceDiagram
    autonumber
    participant U as Browser / curl / CI
    participant API as axum
    participant DF as DataFusion
    participant Cold as Parquet blocks
    participant Hot as Hot tier
    participant Sc as Scores (redb)
    U->>API: POST /v1/sql { sql, limit }
    API->>DF: register spans view (hot ∪ cold) + scores
    DF->>Cold: scan blocks (predicate / projection pushdown)
    DF->>Hot: read un-compacted spans
    DF->>Sc: read scores
    DF-->>API: result record batches
    API-->>U: { columns, rows, row_count, truncated }
```

### Infrastructure / deployment

No database, no container, no runtime to provision — copy one binary next to one
local `--data-dir`. The same artifact runs on a laptop, inside a locked-down CI runner,
or on an air-gapped host; the cold blocks are plain Parquet that external tools can read
directly off disk:

```mermaid
flowchart LR
    app["LLM app + OTel SDK"]
    dev["browser → SPA<br/>curl / CI → /v1/*"]

    subgraph host["one host — laptop · CI runner · air-gapped box"]
      bin["evald<br/>single static musl binary<br/>:4318 OTLP/HTTP + API + SPA"]
      subgraph data["--data-dir (local disk, the only state)"]
        direction TB
        d1["wal/ — segments"]
        d2["blocks/ — time-partitioned Parquet"]
        d3["index.redb — trace_id→block + watermark"]
        d4["scores.redb — universal Score store"]
      end
      bin --- data
    end

    app -->|":4318 OTLP/HTTP"| bin
    dev -->|"HTTP"| bin
    ext["DuckDB · pandas · external DataFusion"] -. "read blocks/*.parquet directly" .-> d2
```

Durability guarantee, stated honestly: **accepted spans are durable; under load
beyond ingest+flush throughput evald applies backpressure and sheds with explicit
`429/503 + Retry-After` — it never silently drops.** It is not a no-loss-under-
arbitrary-load system. See [`PLAN.md`](./PLAN.md) for the hot→cold commit protocol, the
crate stack, and the data model.

## Docs

- [`PLAN.md`](./PLAN.md) — phased build plan (PoC → MVP → Beta → GA), architecture,
  data model, crate stack. *(public)*
- [`docs/CONFIG.md`](./docs/CONFIG.md) — every knob: `serve`/`eval`/`query`/`cost` CLI
  flags + `EVALD_*` env fallbacks, the eval YAML (evaluators, judges, thresholds),
  fixed limits, on-disk format/compat notes. *(public)*
- [`docs/INSTRUMENTATION.md`](./docs/INSTRUMENTATION.md) — connect your LLM app: point
  any OpenTelemetry / OpenInference exporter at `:4318`, the attributes evald reads
  (GenAI + OpenInference dialects, tokens, cost), and how to attach scores. *(public)*
- [`docs/API.md`](./docs/API.md) — every HTTP endpoint with request/response examples
  and error codes (429 shed, 413 cap, the read-only SQL guard). *(public)*
- [`docs/OPERATIONS.md`](./docs/OPERATIONS.md) — ops runbook: the `--data-dir` state +
  crash-recovery semantics, backup/restore, upgrade, monitoring, symptom-first
  troubleshooting, security posture. *(public)*
- [`docs/MONITORS.md`](./docs/MONITORS.md) — alerts without Prometheus: SQL rules with a
  threshold, a backtest over stored history (`evald monitor test`), and a signed
  Alertmanager-format webhook that fires once per breach. *(public)*

## License

Apache-2.0.
