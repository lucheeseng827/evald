# What 1.0 freezes

evald 1.0 is gated on evald's own surface being frozen and the semantic conventions it reads
being pinned (decision D7). It is not gated on the OpenTelemetry GenAI conventions leaving
Development, which has no public date. This page is the freeze review: each surface a user,
script or pipeline depends on, what about it is promised, and the test that fails when the
promise is broken.

| Surface | Promise from 1.0 | Held by |
|---|---|---|
| CLI commands, flags, positional arguments, `EVALD_*` variables | None removed or renamed within 1.x. New ones are added only on purpose. | `tests/surface.rs`, against `tests/fixtures/surface/cli.txt` (generated from the binary's `--help`). |
| Exit codes | `0` success, `1` a gate failed, `2` evald could not run. `SIGTERM` drains and exits `0`. | `tests/cli_contract.rs` |
| HTTP routes | Every route in `tests/fixtures/surface/http.txt` answers. | `tests/surface.rs` |
| OTLP/HTTP ingest | The OTLP/HTTP spec. Protobuf and JSON in, gzip or not. The reply is in the request's own Content-Type. Every 4xx/5xx is a `google.rpc.Status` in that encoding. A refusal to store is retryable, with `Retry-After`. | `tests/otlp_conformance.rs` ([API.md § OTLP conformance](./API.md#otlp-conformance)) |
| Any attribute is queryable | Every attribute a span carried can be read in SQL by the key it was sent with: `attr(raw_attributes_json, 'key')`, from the hot tier and from cold Parquet alike. | `tests/any_attribute.rs` ([API.md](./API.md#any-attribute-is-queryable)) |
| SQL tables | The columns of every table in `tests/fixtures/surface/sql.txt` (`spans`, `scores`, `span_links` and `metrics`) stay, with their names. | `tests/surface.rs` |
| Semantic conventions | The GenAI mapping is written against semconv `1.38.0` (`SEMCONV_VERSION`, also in `GET /v1/meta`). Earlier keys are still read. A newer release's span still normalizes, keeping what the mapping does not know. Raising the pin is a reviewed change. | The `normalize` tests ([INSTRUMENTATION.md § Semantic conventions](./INSTRUMENTATION.md#semantic-conventions)) |
| CI reports | `--report-json` writes `evald.report/v1`. Within v1, fields are only added; a removed, renamed or retyped field is v2. JUnit XML: one case per evaluator. A comparison with nothing to compare with writes `{"passed": true, "skipped": …}`. `--report-markdown` renders the same document for people. Its layout may change, but it always opens with `<!-- evald-report -->`. `pr-comment.sh` finds its own comment by that first line, or by `<!-- evald-report:<key> -->` with a comment key, together with the comment's author. | `docs/schemas/report-v1.schema.json`, validated in the `eval` tests |
| On-disk format | Format 2: format 1 plus the metrics store's `metrics/` (0.6). A release reads its own format and the one before it, and `evald migrate` moves a data-dir from one to the next. A newer data-dir is refused, never opened. A data-dir is never downgraded. | `tests/format_freeze.rs`, which reads a committed directory of each format (`format-v1/`, `format-v2/`), and `evald migrate --check` ([FORMAT.md](./FORMAT.md)) |
| Metrics intake | OTLP metrics (`POST /v1/metrics`, and gRPC) into the metrics store. It takes every name the default patterns in `tests/fixtures/surface/metrics.txt` match (`vllm:*`, `tgi_*`, `llamacpp:*`, `DCGM_FI_*`, `gen_ai.*`), and `--metrics-allow` adds patterns; a name none matches is refused and counted, never stored. A metric is stored under its name as sent, its rollups in the SQL `metrics` table. | `tests/surface.rs` against `metrics.txt`, the `mstore` tests, and `tests/metrics_store.rs` |
| Serving metrics read | `latency --server-state` and `cost gpu-rate --measured` read the names in `metrics.txt`, as vLLM v0.32.0, TGI v3.3.7, llama.cpp `b94959a6` and dcgm-exporter 4.9.0 name them ([METRICS_STORE_DECISION.md §2](../METRICS_STORE_DECISION.md)). Where a server renamed a metric after the version recorded here, both names are read: today that is DCGM's 4.9 `…_RATIO` names, read beside the ones before 4.9. A name renamed before it is not read: vLLM's `vllm:gpu_cache_usage_perc`, before `vllm:kv_cache_usage_perc`, is not, so a vLLM older than the pin reports no KV cache. No `gen_ai.*` metric is read by its meaning, so none is pinned: the GenAI metrics moved to `semantic-conventions-genai`, which has no release yet, and semconv v1.45.0 deprecates them in the core conventions. They are stored as sent, so `gen_ai.client.token.usage` and its per-direction replacements both land and are queryable. When evald first reads one, it is pinned to a release, as the span mapping is. | `tests/surface.rs` against `metrics.txt`; `tests/server_state.rs` (`every_name_recorded_as_read_is_read`, one case per name in the lists `metrics.txt` records) and `tests/gpu_rate_measured.rs` |
| Export layout | `evald export` and `serve --export-to` write `spans/dt=YYYY-MM-DD/*.parquet` and `metrics/dt=YYYY-MM-DD/*.parquet`, partitioned on `dt` Hive-style, with the columns of the SQL `spans` and `metrics` tables. Each row is in the target once: a merge replaces the blocks it merged. The target's `_evald_export.json` is `evald.export/v1`; within v1 its fields are only added, so a release carries on from a target an earlier one wrote. | `tests/export.rs`, and the `export` tests (`a_v1_manifest_without_its_defaulted_field_still_reads`) ([OPERATIONS.md § Export to a warehouse](./OPERATIONS.md#export-to-a-warehouse)) |
| Eval YAML | The keys in [CONFIG.md § Eval YAML](./CONFIG.md#eval-yaml-evald-eval-run---config). An unknown key is an error, so nothing is ever ignored silently. The published JSON Schemas describe exactly those keys. | `deny_unknown_fields`, the config tests, and `config_schema` (the schemas in `docs/schemas/` are generated from the config types and checked against them) |
| Dataset manifests | `<name>.manifest.json`, `manifest_version: 1`. Within 1, fields are only added. An item's hash, the dataset hash and the test cases' hash are computed as [CONFIG.md § Dataset versions](./CONFIG.md#dataset-versions) says, so a hash recorded by one release matches the next. | The `dataset::version` tests |
| Monitor webhooks | The body is Alertmanager's webhook payload, `"version": "4"`. `X-Evald-Signature` is `t=<unix seconds>,v1=<hex>`, the HMAC-SHA256 of `<t>.<body>`; `X-Evald-Delivery` is the same on every retry; `X-Evald-Event` is `firing` or `resolved`. The monitors file's keys are [MONITORS.md § A rule](./MONITORS.md#a-rule)'s, and an unknown key is an error. | The `monitor` tests, and `tests/monitors.rs` (the real server, checked as a receiver checks it) |

## What is not frozen

- **Printed output** (tables, summary lines, log lines) is for people, and changes. A pipeline
  reads `--report-json`, `--junit`, `evald query`'s JSON, or the HTTP API.
- **Metric names on `/metrics`** are documented in [API.md](./API.md#get-metrics) and kept
  stable in practice. They are not part of this freeze until a 1.x release says so.
- **Internals**: the Rust library API (`evald::*`), the WAL and block layout beyond the format
  promise, and the console's own routes.

## Changing a frozen surface

An addition is a reviewed change. Run `EVALD_REGEN_SURFACE=1 cargo test --test
surface`, then read the diff of `tests/fixtures/surface/` in the pull request. A removal or a
rename waits for a major version, and is deprecated first, as below.

## Deprecation

**evald's own surface** (every row above) is deprecated before it is removed, and removed only
in a major version:

1. **The new spelling arrives beside the old.** A flag, variable, command, route, column or
   field that is renamed or replaced keeps working, unchanged, for the rest of its major
   version.
2. **It says so where it is used.** The old spelling prints a warning to stderr naming the new
   one (never to stdout, which a pipeline may read), and `--help` marks it deprecated. A report
   or manifest field keeps being written beside its replacement.
3. **The release notes list it** under *Deprecated*, and the list below names it until the
   major version that removes it.
4. **Removing it is a major version**, and that release's notes name every removal.

Deprecated now: **nothing**. Before 1.0, the CLI, HTTP, SQL and metrics
fixtures, the `EVALD_*` variables, the report, config, dataset and export schemas, and every
release's notes were checked for anything evald had deprecated of its own. Nothing was, so
nothing is removed before 1.0.

**What the semantic conventions deprecate is read, not removed.** A key the conventions
deprecated stays readable for all of 1.x. A deployed SDK keeps emitting it long after a newer
release renames it, and the OpenTelemetry GenAI instrumentations emit these by default
(`OTEL_SEMCONV_STABILITY_OPT_IN` unset). The test
`the_two_shapes_semconv_stability_opt_in_switches_between_normalize_alike` holds that both shapes
normalize alike. Read today:

| Deprecated key | Its replacement |
|---|---|
| `gen_ai.system` | `gen_ai.provider.name` |
| `gen_ai.usage.prompt_tokens`, `gen_ai.usage.completion_tokens` | `gen_ai.usage.input_tokens`, `gen_ai.usage.output_tokens` |
| `gen_ai.prompt` and `gen_ai.completion`, and their indexed `.{i}.role` / `.{i}.content` form | `gen_ai.input.messages`, `gen_ai.output.messages` |

**A serving metric a server renames**, once evald moves to the server release that renames
it, is read under its new name beside the old one, for the same reason: a fleet upgrades its
servers one at a time. Moving that version is a reviewed change that adds the new name to
`metrics.txt`.
