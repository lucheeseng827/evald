# evald — the metrics-store spike, and the decision taken on it

> `ROADMAP-0.7-0.8.md` §4.1 proposes an LLM-serving metrics store, and §8 starts it with a spike:
> *"series counts, bytes per day, and the join's usefulness. The spike result decides whether 4.1
> ships whole in 0.7 or splits across 0.7 and 0.8."* D9–D11 wait on it.
>
> **Status: spike done 2026-11-20, as a desk spike.** There was no GPU, so no real vLLM or DCGM ran.
> - **The series inventories** were read from each project's source at pinned versions (§2).
> - **The cost of storing and querying them** was measured on the proposed schema, with generated
>   values shaped like a server's day (§4, §5). Every number below is labelled *read* (from
>   source) or *measured* (by `tests/metrics_rollup_bounds.rs`).
>
> **Decided 2026-11-24: D9–D11 as §7 recommends** (LLM-serving and bounded; OTLP only; one-minute
> rollups with the ACK at the buffer, an allowlist and a stream cap), with the changes in §6. The
> no-WAL durability is provisional until the build measures and tests its full commit (§6.5). Like
> `HOT_TIER_DECISION.md`, this record can be published; it is not in `.ossync.yaml` yet.

---

## 0. The answer in brief

- **Series (read).** OTLP streams are what the store keeps one row per minute for; Prometheus
  series are what a scraper counts.

  | Source | OTLP streams | Prometheus series |
  |---|---|---|
  | One vLLM v0.32.0 server, one model | 53 | 345 |
  | dcgm-exporter 4.9.0 | 26 per GPU, 208 per 8-GPU node | same |
  | TGI v3.3.7, at its maximum | 40 | 1,898 (one histogram has 1,024 buckets) |
  | llama.cpp server | 15 | 15 |

- **Bytes (measured).** A day of one vLLM server on an 8-GPU node, with its DCGM exporter, is
  **4.20 MiB** merged into a day block. That is about 126 MiB for the default 30-day retention.
  - **The budget** is **6 MiB a day**, asserted in CI.
  - **Before merging,** the same day as 1,440 per-minute blocks is 17.21 MiB: each block has a
    fixed cost of 4.6 KiB.
- **Durability (measured).** Writing a closed minute as its own Parquet block, durably (a temporary
  file, fsynced, renamed into place, then the directory fsynced), takes **5–54 ms** at its slowest,
  depending on the deployment: under 0.1% of the minute. The rollup's checkpoint (§6.4) is not
  built, so it is not in that figure; it is one more small fsynced file. The "ACK at the minute's
  buffer" rule therefore needs no WAL for metrics, **provisionally**: until the build times the
  block and checkpoint together and tests recovery from a crash between the two writes (§6.5).
  It does need two things the plan does not say:
  - the rollup's per-stream state must survive a restart (§6.4);
  - a crash can lose the previous minute as well as the open one, while the previous one waits out
    its close delay (§6.5).
- **The join (measured).** A day of spans (231,122) joined with a day block, p95 latency against
  KV-cache use by minute, returns 1,440 rows in **33–35 ms**. Thirty days of vLLM and DCGM rollups
  (11.3 M rows) scanned by hour take **41–49 ms**.
- **Recommendation.** Take D9–D11 as proposed, with the seven changes in §6. 4.1 can ship whole in
  0.7: neither storage nor query cost argues for a split. Intake correctness and demand do argue
  for building it in order (§7).

## 1. What was measured, and what was not

| | How | Confidence |
|---|---|---|
| Which series each source sends | read from source at a pinned tag or commit (§2) | exact for vLLM and DCGM, whose series exist from startup; TGI's series appear as code paths run, and the profile takes all of them (its maximum) |
| What the Collector does to them | read from `prometheusreceiver` v0.163.0 and Prometheus v3.15.0 (§3) | read from code; no colon-name test exists in the receiver |
| Bytes per day | measured: the proposed schema, the store's writer settings, generated values (§4) | depends on how real values compress; the budget carries 43% headroom |
| Query cost of the join | measured: DataFusion 54 over a day block and 30 day blocks (§5) | release build, one machine |
| Whether anyone uses the join | not measured | the plan's §11 item 1: ask the people who run their own servers |
| Collector CPU, ingest throughput, a real node's values | not measured | §8 says how |

## 2. What each source sends (read)

All one model, default flags, data-parallel size 1.

**vLLM v0.32.0** ([`vllm/v1/metrics/loggers.py`](https://github.com/vllm-project/vllm/blob/v0.32.0/vllm/v1/metrics/loggers.py),
[`buckets.py`](https://github.com/vllm-project/vllm/blob/v0.32.0/vllm/v1/metrics/buckets.py),
commit `5df63a72`). There are 39 default families: 6 gauges, 17 counters and 16 histograms. As
OTLP streams that is 9 + 28 + 16 = **53**.
- **Labels:** every stream carries `model_name` and `engine` (`"0"` at DP=1).
- **Series:** **275 + 5·B_rt** Prometheus series, where B_rt is the request-token histograms' bucket
  count, which grows with `max_model_len` (14 at 32,768, so 345).
- **Bucket sets:**
  - request latency: 21;
  - TTFT: 22;
  - inter-token: 19;
  - iteration tokens: 13;
  - request tokens: the 1-2-5 series up to the context length.
- **Also on `/metrics`:** about 51 Python process, GC and HTTP-instrumentator series, which are not
  `vllm:*`.
- **No native OTLP metrics:** `--otlp-traces-endpoint` is the only OTLP option.
- **The MFU counters** (`vllm:estimated_*_per_gpu_total`) are registered even without
  `--enable-mfu-metrics`, and stay at zero.

**dcgm-exporter 4.9.0** ([`etc/default-counters.csv`](https://github.com/NVIDIA/dcgm-exporter/blob/4.9.0/etc/default-counters.csv)).
- **Fields:** 27 active rows, which are 22 gauges, 4 counters and one label row, so **26 per GPU**.
  - Five are DCP profiling fields: `DCGM_FI_PROF_GR_ENGINE_UTIL_RATIO`, `…TENSOR_UTIL_RATIO`,
    `…DRAM_UTIL_RATIO`, and PCIe TX and RX.
- **Names** are DCGM 4.7's unit-suffixed ones (`DCGM_FI_DEV_GPU_UTIL_RATIO`, not `…GPU_UTIL`).
- **Labels:**
  - `gpu`, `UUID`, `pci_bus_id`, `device`, `modelName`, lowercase `hostname`, and the driver
    version;
  - with the Helm chart's Kubernetes enrichment, also `pod`, `namespace` and `container`. A GPU
    shared by N pods gives N series.
- **Churn:** `DCGM_FI_DEV_XID_ERROR` carries `err_code` and `err_msg`, so it gains series as errors
  change.
- **No usable OTLP output.**

**TGI v3.3.7** ([`router/src/server.rs`](https://github.com/huggingface/text-generation-inference/blob/v3.3.7/router/src/server.rs),
in maintenance mode).
- **Streams:** 18 histograms and 1 summary, with 4 gauges and up to 17 counters.
- **Buckets:** the duration histograms have 35 buckets each. `tgi_batch_next_size` has **1,024**,
  so it alone is 1,027 of the ~1,890 series.
- **Series are created lazily**, and there is no `_created`.

**llama.cpp server** ([`tools/server/server-task.cpp`](https://github.com/ggml-org/llama.cpp/blob/b94959a64d011915d77a5381c7d4846dcda99530/tools/server/server-task.cpp)
at `b94959a6`).
- **15 series** (10 counters, 5 gauges), unlabelled, only with `--metrics`.
- **Two throughput gauges reset on every scrape,** so two scrapers interfere.

**GenAI semantic conventions.** Release v1.45.0 **deprecates every `gen_ai.*` metric**, because
v1.42.0 moved them to
[`semantic-conventions-genai`](https://github.com/open-telemetry/semantic-conventions-genai).
- That repository has **no release**, and every metric in it is `development`.
- It has already replaced `gen_ai.client.token.usage` with per-direction counters.
- **None of the four servers emits `gen_ai.*` metrics.** vLLM uses `gen_ai.*` only as span
  attributes.

## 3. What the Collector does to them (read)

The OpenTelemetry Collector's `prometheusreceiver` at
[v0.163.0](https://github.com/open-telemetry/opentelemetry-collector-contrib/tree/v0.163.0/receiver/prometheusreceiver):
- **Names arrive verbatim,** including the `vllm:` colon and the `_total` suffix.
  `trim_metric_suffixes` is a config option, off by default, and not a feature gate at this
  version.
- **Counters** become monotonic **cumulative** Sums. **Histograms** become cumulative
  explicit-bucket Histograms.
- **Start timestamps:**
  - vLLM is scraped as OpenMetrics, so its `_created` samples become each point's start time
    instead of separate series.
  - TGI, llama.cpp and dcgm-exporter points arrive with **no start time**, and the receiver has no
    adjuster for that.
- **Resource attributes:**
  - `service.name` from the job;
  - `service.instance.id` from the instance;
  - `server.address` and `server.port`;
  - `k8s.*` from Kubernetes service discovery.
- **Five extra series per target:** `up` and four `scrape_*`.

## 4. What a day costs on disk (measured)

The schema is one row per OTLP stream per minute:
- **identity:** `minute_unix`, `name`, `unit`, `kind`, `labels` (JSON), and the resource's
  `service`, `host`, `model` and `gpu`;
- **values:**
  - gauge last, min and max;
  - sum delta;
  - histogram count, sum, bounds and bucket counts.

Blocks are written Snappy-compressed, with the store's 65,536-row row groups.

| Deployment | Rows/day | 1,440 per-minute blocks | Slowest durable block write | 24 hour blocks | Day block, arrival order | Day block, series-major | Bytes/row | 30 days |
|---|---|---|---|---|---|---|---|---|
| vLLM, one model | 76,320 | 11.85 MiB | 53.9 ms | 1.11 MiB | 0.97 MiB | **0.85 MiB** | 11.7 | 26 MiB |
| DCGM, 8 GPUs | 299,520 | 12.13 MiB | 24.6 ms | 3.34 MiB | 3.37 MiB | **3.35 MiB** | 11.7 | 100 MiB |
| **vLLM + DCGM, 8 GPUs** | 375,840 | 17.21 MiB | 5.0 ms | 4.35 MiB | 4.39 MiB | **4.20 MiB** | 11.7 | **126 MiB** |
| TGI (at its maximum) | 57,600 | 19.38 MiB | 23.5 ms | 2.21 MiB | 2.06 MiB | **1.87 MiB** | 34.0 | 56 MiB |
| llama.cpp | 21,600 | 7.33 MiB | 5.2 ms | 0.27 MiB | 0.17 MiB | **0.16 MiB** | 7.7 | 5 MiB |
| GenAI client, 3 models | 17,280 | 8.37 MiB | 6.6 ms | 0.39 MiB | 0.31 MiB | **0.31 MiB** | 18.5 | 9 MiB |

- **A durable write is the slowest of the day's 1,440 per-minute block writes** (temporary
  file, fsync, rename, directory fsync), in one release run on a cloud VM's virtual disk. fsync
  dominates and varies, which is why a small deployment's slowest write can exceed a large one's.
  The bytes are deterministic: an earlier run's were identical where its inputs were.
- **A block's fixed cost is 4.6 KiB** (one row). That is what makes 1,440 per-minute blocks cost 4×
  the merged day. Merging removes it, so per-minute blocks are a transient, not a steady state.
- **Histogram bounds kept as one dictionary-encoded JSON string** cost less than a list on every row:
  TGI's day is 1.87 against 2.15 MiB, and vLLM's 0.85 against 0.87. Since a series' bounds never
  change, the string form is the recommendation.
- **Sorting a merged block series-major** (source, metric, labels, then minute) saves up to 12%
  over arrival order: 12% for vLLM and 9% for TGI, about nothing for DCGM. Sorting by metric name
  would also give row groups name statistics a query could prune on. That pruning was not measured
  here.
- **TGI's 1,024-bucket histogram costs bytes, not rows:** 41 bytes a row on average, and under 2 MiB
  a day for the whole server. No bucket cap is needed at these sizes.

## 5. The join (measured)

The plan's first success criterion (S7.1) is p95 latency by minute, beside KV-cache use in that
minute. Over the proposed schema:

```sql
WITH lat AS (
  SELECT CAST(start_unix_nano / 60000000000 AS BIGINT) * 60 AS minute_unix,
         approx_percentile_cont(0.95) WITHIN GROUP (ORDER BY duration_ms) AS p95_ms,
         count(*) AS calls
  FROM spans GROUP BY 1),
kv AS (
  SELECT minute_unix, gauge_max AS kv_cache_max FROM metrics
  WHERE name = 'vllm:kv_cache_usage_perc')
SELECT lat.minute_unix, p95_ms, calls, kv_cache_max
FROM lat JOIN kv ON kv.minute_unix = lat.minute_unix ORDER BY lat.minute_unix
```

- **A day:** 231,122 spans against a day block of vLLM and DCGM give **1,440 rows in 33–35 ms**.
- **30 days:** 126 MiB and 11.3 M rows give GPU utilisation by hour in **41–49 ms**.

Both are the range across three release runs.

Query cost does not constrain the design.

## 6. What the spike changes in the plan

1. **The DCGM allowlist entry is `DCGM_FI_*`, not `DCGM_FI_DEV_*`.**
   - The default counters in 4.9.0 include the `DCGM_FI_PROF_*` profiling fields. Tensor and
     graphics-engine activity are the honest measure of "GPU busy" for `cost gpu-rate --measured`.
   - The 4.9.0 names are also new: `…GPU_UTIL_RATIO`, not `…GPU_UTIL`. The read side takes both,
     because exporters older than 4.9.0 send the old names.
2. **`gen_ai.*` cannot be "version pinned".** The conventions have no release to pin, and no server
   emits them. Keep `gen_ai.*` on the allowlist by prefix, since application SDKs emit the client
   metrics, but build nothing on it: `latency --server-state` reads vLLM's, TGI's and llama.cpp's
   own names.
3. **Every source needs a Collector.** None of vLLM, TGI, llama.cpp or dcgm-exporter exports metrics
   over OTLP, so D10 (OTLP only) means a Collector with a `prometheus` receiver in front of each.
   - The vLLM reference stack's Collector (`ops/stacks/vllm/otel-collector.yaml`) has traces and
     logs pipelines only. It gains a metrics pipeline that scrapes vLLM and DCGM.
   - The same Collector can drop the ~51 Python and HTTP series on vLLM's `/metrics`. Otherwise
     the allowlist refuses them on every scrape, and the refusal counter is never zero.
4. **The rollup's state must survive a restart, or the loss bound in §6.5 is false.**
   - A cumulative counter's delta needs the stream's previous value. After a restart, the first
     minute of every counter and histogram has no delta unless that state was kept.
   - **Proposal:** with each closed minute's block, write a small checkpoint of each stream's last
     cumulative value, bucket counts and start time, and seed from it on start.
   - **Resets** are detected by a start time that changed (vLLM) or by a value that fell (TGI,
     llama.cpp, DCGM, which send no start time). A fall is taken as a restart from zero.
5. **Durability needs no metrics WAL, provisionally.** The build has to confirm it: time the
   block-and-checkpoint commit, and test recovery from a crash between the two writes. The build
   writes the checkpoint first, so the state to recover from is the checkpoint durable and the
   block not yet: that minute is lost and nothing is counted twice
   (`src/mstore/tests.rs`, `a_crash_between_the_checkpoint_and_the_block_…`). Until the commit is
   timed the conclusion is the spike's, not a measured one.
   - Close a minute about 15 seconds after it ends, which covers a 15-second scrape interval and
     the Collector's batching. Write it as its own durable block (5–54 ms) with its checkpoint,
     and let the span store's size-tiered merge collapse the blocks: 16 at a time, then the day.
   - The ACK stays at the minute's buffer, as D11 proposes. **The loss bound is therefore the open
     minute plus, during the first 15 seconds of a minute, the previous one**, which is still
     waiting out its close delay: **about 75 seconds** of acknowledged samples. That is the close
     delay plus the time the block and its checkpoint take to become durable, which has no hard
     deadline, so it is not a strict maximum. A gauge's next sample gives a current value again, but
     the lost minutes' samples and their last, min and max stay lost. For a counter it depends on
     which minutes were lost. The checkpoint holds each counter as it stood at the end of the last
     closed minute, so after a crash the first point is measured from there. **Open minutes**
     lost in the crash: that point carries their increase, in its own minute, so the count
     survives and only the split is gone. **A closed minute whose block was not written** (the
     crash came between its checkpoint and its block): the checkpoint is already past it, so its
     increase is lost from the stored rollups. The exporter's total still has it, but no later
     point re-adds it. Closing a minute sooner narrows the window and drops more late
     points; 15 seconds is the proposal.
6. **The series cap counts OTLP streams, per source, per UTC day.**
   - A stream is a name plus its attribute set within one resource.
   - Buckets cost bytes, not rows (§4), so Prometheus series are the wrong unit.
   - Counting distinct streams in the day catches churn: XID messages, rescheduled pods and LoRA
     adapter labels make new streams while the count at any one moment stays low.
   - **A default of 1,000 per source** is about 5× an 8-GPU DCGM node and about 19× a vLLM server.
7. **Summaries keep count and sum only.** TGI's `tgi_request_skipped_tokens` is the only one in
   these sources, and quantiles do not roll up across scrapes.

## 7. Recommendation for the decisions

| | Recommendation | From |
|---|---|---|
| **D9** scope | LLM-serving, bounded, as proposed | a server and its node are ~3 MiB a day; the allowlist is §6.1 and §6.2's |
| **D10** intake | OTLP only, as proposed | holds; ship the Collector config (§6.3) |
| **D11** storage and durability | one-minute rollups, ACK at the buffer, allowlist and cap, as proposed, with §6.4–§6.7 | §4, §5 |
| **Sizing** | ship 4.1 whole in 0.7 | no storage or query cost argues for a split |
| **Budget** (S7.3) | 6 MiB a day for a vLLM server on an 8-GPU node, merged | measured 4.20 MiB; asserted in CI |

**Build order, by risk.** The risk is in intake correctness, not in size.
1. OTLP intake with the allowlist, the cap and refusal counters.
2. The rollup with temporality, resets and the checkpoint, tested against recorded Collector output.
3. The `metrics/` blocks, format 2 and `evald migrate`.
4. The SQL table.
5. `latency --server-state`.
6. `cost gpu-rate --measured`.

Backup, restore, export and retention ride on step 3.

**What a desk spike cannot answer.** The plan's §11 item 1, whether users run their own vLLM, TGI or
llama.cpp and would use the join, is untouched by a desk spike. It is the only finding that could
still move 4.1 to 0.8.

## 8. What would reopen this

- **A real server's stream count** above twice the profile. Example causes: many models on one
  vLLM, or Kubernetes GPU sharing multiplying DCGM's streams.
- **Real values compressing much worse** than the generated ones. To check on a GPU node:
  1. Run `ops/stacks/vllm` with a `file` exporter on the Collector's metrics pipeline for a day.
  2. Replay that capture through the rollup once it exists, and compare against §4.
- **The Collector trimming names by default** in a later version (`trim_metric_suffixes`). The
  allowlist and the read side would then need both spellings.
- **The GenAI conventions releasing server metrics that vLLM emits.** The read side could then use
  them instead of vendor names.

## 9. Reproduce

The numbers in §4 and §5 were taken on:
- **CPU:** 4 vCPUs, Intel Xeon @ 2.10 GHz, in a cloud VM;
- **storage:** ext4 on a virtual disk (`/dev/vda`), which the temporary directories were on, so
  the fsyncs are real;
- **build:** rustc 1.98.1, release profile;
- **code:** this branch's `tests/metrics_rollup_bounds.rs`, measured two at a time with
  `--test-threads 1`.

```bash
# The assertion CI runs: the stream counts, and the day budget.
cargo test --test metrics_rollup_bounds
# The measurements in §4 and §5 (release matters: a debug build measures rustc).
cargo test --release --test metrics_rollup_bounds -- --ignored --nocapture --test-threads 1
```

The profiles in `tests/metrics_rollup_bounds.rs` carry each source's inventory, and §2 links its
source.
