//! What one-minute metric rollups cost on disk: the measurements behind the metrics-store
//! spike in `METRICS_STORE_DECISION.md`.
//!
//! The 0.7 plan proposes storing LLM-serving metrics (vLLM, TGI, llama.cpp, NVIDIA DCGM, the
//! GenAI semantic conventions) as one-minute rollups in Parquet, beside the spans. Before any of
//! it is built, the spike must answer three questions:
//! - how many series one server sends;
//! - how many bytes a day of them costs;
//! - what the durability rule ("ACK at the minute's buffer; a crash loses at most the open
//!   minute") costs in files.
//!
//! [`profiles`] holds each source's series inventory, read from its source at the versions
//! named there. This file measures the cost of those inventories.
//!
//! The schema written here is the proposal, not shipped code: one row per OTLP stream per
//! minute, with the stream's identity (name, unit, kind, labels as JSON, and the resource's
//! service, host, model and GPU) and its values:
//! - a gauge's last, min and max;
//! - a sum's increase over the minute;
//! - a histogram's count, sum and bucket counts.
//!
//! The writer settings are the store's own: Snappy, and 65,536-row row groups.
//!
//! Run the measurements:
//!
//! ```bash
//! cargo test --release --test metrics_rollup_bounds -- --ignored --nocapture --test-threads 1
//! ```
//!
//! The one **assertion** (not ignored, runs in CI) is the storage budget the decision record
//! sets: a day of one vLLM server on an 8-GPU node, with that node's DCGM exporter, merged into a
//! day block, stays under it.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arrow_array::builder::{Float64Builder, ListBuilder, StringBuilder, UInt64Builder};
use arrow_array::{ArrayRef, Int64Array, RecordBatch};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::properties::WriterProperties;

/// The store's row-group size (`src/store/merge.rs`).
const ROW_GROUP_ROWS: usize = 65_536;
const MINUTES_PER_DAY: i64 = 1_440;
/// Observations drawn per histogram row; a busier minute is scaled up from these.
const SAMPLED_OBSERVATIONS: u64 = 256;

/// The kind of an OTLP metric stream, as the rollup keeps it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// A sampled value: kept as the minute's last, min and max.
    Gauge,
    /// A monotonic counter: kept as its increase over the minute.
    Sum,
    /// An explicit-bucket histogram: kept as the minute's count, sum and per-bucket counts.
    /// TGI's one Summary is kept the same way, with no bounds: its quantiles do not roll up.
    Histogram,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Gauge => "gauge",
            Kind::Sum => "sum",
            Kind::Histogram => "histogram",
        }
    }
}

/// How a family's values move, so the generated day compresses the way a real one would: a
/// constant compresses to nothing and white noise to nothing useful, and neither is a server.
#[derive(Clone, Copy, Debug)]
enum Shape {
    /// A gauge that holds still (configuration, capacity, a state flag).
    Steady(f64),
    /// A gauge that follows the day's load between `lo` and `hi`.
    Walk { lo: f64, hi: f64, integer: bool },
    /// A counter's, or a histogram's, per-minute increase at peak load. Zero stays zero.
    Rate(f64),
}

/// One metric family from one source: every stream of it shares a name, unit, kind and shape.
#[derive(Clone, Debug)]
struct Family {
    name: &'static str,
    unit: &'static str,
    kind: Kind,
    shape: Shape,
    /// The histogram's explicit bounds (empty otherwise). The bucket count is one more.
    bounds: Vec<f64>,
    /// The label sets of the family on one server, as JSON objects without the braces of the
    /// source's common labels: one stream per entry.
    streams: Vec<String>,
}

/// A source: what one server, or one GPU node's exporter, sends.
#[derive(Clone, Debug)]
struct Profile {
    name: &'static str,
    service: &'static str,
    /// Labels every stream carries, as JSON members (`"k":"v",…`).
    common: String,
    families: Vec<Family>,
    /// The resource's model, lifted out of the labels.
    model: Option<&'static str>,
    /// Whether the stream's labels name a GPU (`"gpu":"N"`), lifted into its own column.
    per_gpu: bool,
}

impl Profile {
    fn streams(&self) -> usize {
        self.families.iter().map(|f| f.streams.len()).sum()
    }
    fn prometheus_series(&self) -> usize {
        self.families
            .iter()
            .map(|f| match f.kind {
                // Each bucket, +Inf, _sum and _count; a Summary (no bounds) counts its
                // quantiles as TGI exposes them.
                Kind::Histogram if f.bounds.is_empty() => f.streams.len() * 9,
                Kind::Histogram => f.streams.len() * (f.bounds.len() + 3),
                _ => f.streams.len(),
            })
            .sum()
    }
    fn histogram_streams(&self) -> usize {
        self.families
            .iter()
            .filter(|f| f.kind == Kind::Histogram)
            .map(|f| f.streams.len())
            .sum()
    }
}

/// The series inventories, read from source (`METRICS_STORE_DECISION.md` §2 has the files and
/// line numbers). One model, default flags, data-parallel size 1.
mod profiles {
    use super::{Family, Kind, Profile, Shape};

    fn fam(
        name: &'static str,
        unit: &'static str,
        kind: Kind,
        shape: Shape,
        bounds: Vec<f64>,
        streams: &[&str],
    ) -> Family {
        Family {
            name,
            unit,
            kind,
            shape,
            bounds,
            streams: streams.iter().map(|s| s.to_string()).collect(),
        }
    }
    fn one(name: &'static str, unit: &'static str, kind: Kind, shape: Shape) -> Family {
        fam(name, unit, kind, shape, Vec::new(), &[""])
    }
    fn hist(name: &'static str, unit: &'static str, rate: f64, bounds: &[f64]) -> Family {
        fam(
            name,
            unit,
            Kind::Histogram,
            Shape::Rate(rate),
            bounds.to_vec(),
            &[""],
        )
    }
    fn walk(lo: f64, hi: f64) -> Shape {
        Shape::Walk {
            lo,
            hi,
            integer: false,
        }
    }
    fn walk_int(lo: f64, hi: f64) -> Shape {
        Shape::Walk {
            lo,
            hi,
            integer: true,
        }
    }

    /// vLLM's `buckets.py` at v0.32.0.
    const REQUEST_LATENCY: [f64; 21] = [
        0.3, 0.5, 0.8, 1.0, 1.5, 2.0, 2.5, 5.0, 10.0, 15.0, 20.0, 30.0, 40.0, 50.0, 60.0, 120.0,
        240.0, 480.0, 960.0, 1920.0, 7680.0,
    ];
    const TIME_TO_FIRST_TOKEN: [f64; 22] = [
        0.001, 0.005, 0.01, 0.02, 0.04, 0.06, 0.08, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
        20.0, 40.0, 80.0, 160.0, 640.0, 2560.0,
    ];
    const INTER_TOKEN_LATENCY: [f64; 19] = [
        0.01, 0.025, 0.05, 0.075, 0.1, 0.15, 0.2, 0.3, 0.4, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
        20.0, 40.0, 80.0,
    ];
    const ITERATION_TOKENS: [f64; 13] = [
        1.0, 8.0, 16.0, 32.0, 64.0, 128.0, 256.0, 512.0, 1024.0, 2048.0, 4096.0, 8192.0, 16384.0,
    ];
    const PARAMS_N: [f64; 5] = [1.0, 2.0, 5.0, 10.0, 20.0];
    const NUM_PREEMPTIONS: [f64; 7] = [1.0, 2.0, 3.0, 4.0, 5.0, 10.0, 20.0];

    /// `build_1_2_5_buckets(max_model_len)`: 1, 2, 5, 10, … up to the context length.
    fn request_tokens(max_model_len: f64) -> Vec<f64> {
        let mut out = Vec::new();
        let mut e = 1.0;
        loop {
            for m in [1.0, 2.0, 5.0] {
                let v = m * e;
                if v > max_model_len {
                    return out;
                }
                out.push(v);
            }
            e *= 10.0;
        }
    }

    /// One vLLM v0.32.0 server, one model at `max_model_len` 32768 (`B_rt` = 14): its 39
    /// default families as 53 OTLP streams, 345 Prometheus series. The process, GC and HTTP
    /// series on the same `/metrics` are not `vllm:*`, so the allowlist refuses them.
    pub fn vllm() -> Profile {
        let rt = request_tokens(32768.0);
        assert_eq!(rt.len(), 14);
        // At peak: ~280 requests a minute, ~700 prompt and ~210 generated tokens each.
        let req = 280.0;
        let families = vec![
            one(
                "vllm:num_requests_running",
                "",
                Kind::Gauge,
                walk_int(0.0, 64.0),
            ),
            one(
                "vllm:num_requests_waiting",
                "",
                Kind::Gauge,
                walk_int(0.0, 12.0),
            ),
            fam(
                "vllm:num_requests_waiting_by_reason",
                "",
                Kind::Gauge,
                walk_int(0.0, 12.0),
                vec![],
                &[r#""reason":"capacity""#, r#""reason":"deferred""#],
            ),
            fam(
                "vllm:engine_sleep_state",
                "",
                Kind::Gauge,
                Shape::Steady(0.0),
                vec![],
                &[
                    r#""sleep_state":"awake""#,
                    r#""sleep_state":"weights_offloaded""#,
                    r#""sleep_state":"discard_all""#,
                ],
            ),
            one(
                "vllm:kv_cache_usage_perc",
                "",
                Kind::Gauge,
                walk(0.05, 0.95),
            ),
            // An info gauge: its labels are the ~36 CacheConfig attributes.
            fam(
                "vllm:cache_config_info",
                "",
                Kind::Gauge,
                Shape::Steady(1.0),
                vec![],
                &[
                    r#""block_size":"16","cache_dtype":"auto","calculate_kv_scales":"False","cpu_offload_gb":"0","enable_prefix_caching":"True","gpu_memory_utilization":"0.9","is_attention_free":"False","kv_sharing_fast_prefill":"False","mamba_block_size":"None","mamba_cache_dtype":"auto","mamba_page_size_padded":"None","mamba_ssm_cache_dtype":"auto","num_cpu_blocks":"None","num_gpu_blocks":"29829","num_gpu_blocks_override":"None","prefix_caching_hash_algo":"sha256","sliding_window":"None","swap_space":"4","swap_space_bytes":"4294967296","kv_offloading_size":"None","kv_offloading_backend":"None","cache_blocks_per_layer":"None","enable_kv_cache_events":"False","kv_events_publisher":"null","kv_events_topic":"","num_kv_heads":"4","head_size":"128","num_layers":"28","dtype":"bfloat16","mm_cache_gb":"4","mm_cache_type":"lru","mm_shm_cache_max_object_size_mb":"128","sliding_window_pattern":"None","cache_layout":"NHD","kv_cache_memory_bytes":"None","enable_hybrid_kv_cache":"True""#,
                ],
            ),
            one(
                "vllm:prefix_cache_queries_total",
                "",
                Kind::Sum,
                Shape::Rate(req * 700.0),
            ),
            one(
                "vllm:prefix_cache_hits_total",
                "",
                Kind::Sum,
                Shape::Rate(req * 420.0),
            ),
            one(
                "vllm:external_prefix_cache_queries_total",
                "",
                Kind::Sum,
                Shape::Rate(0.0),
            ),
            one(
                "vllm:external_prefix_cache_hits_total",
                "",
                Kind::Sum,
                Shape::Rate(0.0),
            ),
            one(
                "vllm:mm_cache_queries_total",
                "",
                Kind::Sum,
                Shape::Rate(0.0),
            ),
            one("vllm:mm_cache_hits_total", "", Kind::Sum, Shape::Rate(0.0)),
            one(
                "vllm:num_preemptions_total",
                "",
                Kind::Sum,
                Shape::Rate(1.0),
            ),
            one(
                "vllm:prompt_tokens_total",
                "",
                Kind::Sum,
                Shape::Rate(req * 700.0),
            ),
            fam(
                "vllm:prompt_tokens_by_source_total",
                "",
                Kind::Sum,
                Shape::Rate(req * 280.0),
                vec![],
                &[
                    r#""source":"local_compute""#,
                    r#""source":"local_cache_hit""#,
                    r#""source":"external_kv_transfer""#,
                ],
            ),
            one(
                "vllm:prompt_tokens_cached_total",
                "",
                Kind::Sum,
                Shape::Rate(req * 420.0),
            ),
            fam(
                "vllm:prompt_tokens_cached_by_source_total",
                "",
                Kind::Sum,
                Shape::Rate(req * 84.0),
                vec![],
                &[
                    r#""source":"device""#,
                    r#""source":"host""#,
                    r#""source":"p2p""#,
                    r#""source":"disk""#,
                    r#""source":"external_unspecified""#,
                ],
            ),
            one(
                "vllm:generation_tokens_total",
                "",
                Kind::Sum,
                Shape::Rate(req * 210.0),
            ),
            fam(
                "vllm:request_success_total",
                "",
                Kind::Sum,
                Shape::Rate(req / 5.0),
                vec![],
                &[
                    r#""finished_reason":"stop""#,
                    r#""finished_reason":"length""#,
                    r#""finished_reason":"abort""#,
                    r#""finished_reason":"error""#,
                    r#""finished_reason":"repetition""#,
                ],
            ),
            fam(
                "vllm:admission_rejections_total",
                "",
                Kind::Sum,
                Shape::Rate(0.0),
                vec![],
                &[
                    r#""reason":"max_num_queued_reqs""#,
                    r#""reason":"max_num_queued_tokens""#,
                ],
            ),
            // The MFU counters are registered by default, but fed only with
            // `--enable-mfu-metrics`: by default they stay at zero.
            one(
                "vllm:estimated_flops_per_gpu_total",
                "",
                Kind::Sum,
                Shape::Rate(0.0),
            ),
            one(
                "vllm:estimated_read_bytes_per_gpu_total",
                "",
                Kind::Sum,
                Shape::Rate(0.0),
            ),
            one(
                "vllm:estimated_write_bytes_per_gpu_total",
                "",
                Kind::Sum,
                Shape::Rate(0.0),
            ),
            hist("vllm:request_prompt_tokens", "", req, &rt),
            hist("vllm:request_generation_tokens", "", req, &rt),
            hist(
                "vllm:iteration_tokens_total",
                "",
                3_000.0,
                &ITERATION_TOKENS,
            ),
            hist("vllm:request_max_num_generation_tokens", "", req, &rt),
            hist("vllm:request_params_n", "", req, &PARAMS_N),
            hist("vllm:request_params_max_tokens", "", req, &rt),
            hist(
                "vllm:time_to_first_token_seconds",
                "s",
                req,
                &TIME_TO_FIRST_TOKEN,
            ),
            hist(
                "vllm:inter_token_latency_seconds",
                "s",
                req * 210.0,
                &INTER_TOKEN_LATENCY,
            ),
            hist(
                "vllm:request_time_per_output_token_seconds",
                "s",
                req,
                &INTER_TOKEN_LATENCY,
            ),
            hist(
                "vllm:e2e_request_latency_seconds",
                "s",
                req,
                &REQUEST_LATENCY,
            ),
            hist(
                "vllm:request_queue_time_seconds",
                "s",
                req,
                &REQUEST_LATENCY,
            ),
            hist(
                "vllm:request_inference_time_seconds",
                "s",
                req,
                &REQUEST_LATENCY,
            ),
            hist(
                "vllm:request_prefill_time_seconds",
                "s",
                req,
                &REQUEST_LATENCY,
            ),
            hist(
                "vllm:request_decode_time_seconds",
                "s",
                req,
                &REQUEST_LATENCY,
            ),
            hist("vllm:request_num_preemptions", "", req, &NUM_PREEMPTIONS),
            hist("vllm:request_prefill_kv_computed_tokens", "", req, &rt),
        ];
        Profile {
            name: "vLLM v0.32.0, one model",
            service: "vllm",
            common: r#""engine":"0","model_name":"Qwen2.5-7B-Instruct""#.into(),
            families,
            model: Some("Qwen2.5-7B-Instruct"),
            per_gpu: false,
        }
    }

    /// dcgm-exporter 4.9.0's `default-counters.csv` on an 8-GPU node, with the Helm chart's
    /// Kubernetes labels: 22 gauges and 4 counters per GPU, 208 streams and series.
    pub fn dcgm(gpus: usize) -> Profile {
        let per_gpu = |name: &'static str, unit: &'static str, kind: Kind, shape: Shape| {
            let streams: Vec<String> = (0..gpus)
                .map(|g| {
                    format!(
                        r#""gpu":"{g}","UUID":"GPU-{g:08x}-5a1e-0b5c-9f3e-{g:012x}","pci_bus_id":"00000000:{:02X}:00.0","device":"nvidia{g}","modelName":"NVIDIA H100 80GB HBM3","pod":"vllm-qwen-0","namespace":"inference","container":"vllm""#,
                        0x18 + g * 0x10
                    )
                })
                .collect();
            Family {
                name,
                unit,
                kind,
                shape,
                bounds: Vec::new(),
                streams,
            }
        };
        let families = vec![
            per_gpu(
                "DCGM_FI_DEV_SM_CLOCK_HERTZ",
                "Hz",
                Kind::Gauge,
                Shape::Walk {
                    lo: 1.2e9,
                    hi: 1.98e9,
                    integer: true,
                },
            ),
            per_gpu(
                "DCGM_FI_DEV_MEMORY_CLOCK_HERTZ",
                "Hz",
                Kind::Gauge,
                Shape::Steady(2.619e9),
            ),
            per_gpu(
                "DCGM_FI_DEV_MEMORY_TEMP_CELSIUS",
                "Cel",
                Kind::Gauge,
                walk_int(32.0, 71.0),
            ),
            per_gpu(
                "DCGM_FI_DEV_GPU_TEMP_CELSIUS",
                "Cel",
                Kind::Gauge,
                walk_int(30.0, 68.0),
            ),
            per_gpu(
                "DCGM_FI_DEV_BOARD_POWER_WATTS",
                "W",
                Kind::Gauge,
                walk(70.0, 690.0),
            ),
            per_gpu(
                "DCGM_FI_DEV_GPU_ENERGY_JOULES_TOTAL",
                "J",
                Kind::Sum,
                Shape::Rate(41_000.0),
            ),
            per_gpu(
                "DCGM_FI_DEV_PCIE_REPLAY_TOTAL",
                "",
                Kind::Sum,
                Shape::Rate(0.0),
            ),
            per_gpu(
                "DCGM_FI_DEV_GPU_UTIL_RATIO",
                "1",
                Kind::Gauge,
                walk(0.0, 1.0),
            ),
            per_gpu(
                "DCGM_FI_DEV_MEMORY_UTIL_RATIO",
                "1",
                Kind::Gauge,
                walk(0.0, 0.8),
            ),
            per_gpu(
                "DCGM_FI_DEV_ENC_UTIL_RATIO",
                "1",
                Kind::Gauge,
                Shape::Steady(0.0),
            ),
            per_gpu(
                "DCGM_FI_DEV_DEC_UTIL_RATIO",
                "1",
                Kind::Gauge,
                Shape::Steady(0.0),
            ),
            per_gpu("DCGM_FI_DEV_XID_ERROR", "", Kind::Gauge, Shape::Steady(0.0)),
            per_gpu(
                "DCGM_FI_DEV_FB_CAPACITY_BYTES",
                "By",
                Kind::Gauge,
                Shape::Steady(85_520_809_984.0),
            ),
            per_gpu(
                "DCGM_FI_DEV_FB_FREE_BYTES",
                "By",
                Kind::Gauge,
                Shape::Steady(6_442_450_944.0),
            ),
            per_gpu(
                "DCGM_FI_DEV_FB_USED_BYTES",
                "By",
                Kind::Gauge,
                Shape::Steady(78_543_028_224.0),
            ),
            per_gpu(
                "DCGM_FI_DEV_FB_RESERVED_BYTES",
                "By",
                Kind::Gauge,
                Shape::Steady(535_330_816.0),
            ),
            per_gpu(
                "DCGM_FI_DEV_NVLINK_THROUGHPUT_BYTES_PER_SECOND",
                "By/s",
                Kind::Gauge,
                walk(0.0, 2.0e11),
            ),
            per_gpu(
                "DCGM_FI_DEV_VGPU_LICENSE_STATUS",
                "",
                Kind::Gauge,
                Shape::Steady(0.0),
            ),
            per_gpu(
                "DCGM_FI_DEV_ROW_REMAP_UNCORRECTABLE_TOTAL",
                "",
                Kind::Sum,
                Shape::Rate(0.0),
            ),
            per_gpu(
                "DCGM_FI_DEV_ROW_REMAP_CORRECTABLE_TOTAL",
                "",
                Kind::Sum,
                Shape::Rate(0.0),
            ),
            per_gpu(
                "DCGM_FI_DEV_ROW_REMAP_FAILED",
                "",
                Kind::Gauge,
                Shape::Steady(0.0),
            ),
            per_gpu(
                "DCGM_FI_PROF_GR_ENGINE_UTIL_RATIO",
                "1",
                Kind::Gauge,
                walk(0.0, 1.0),
            ),
            per_gpu(
                "DCGM_FI_PROF_TENSOR_UTIL_RATIO",
                "1",
                Kind::Gauge,
                walk(0.0, 0.6),
            ),
            per_gpu(
                "DCGM_FI_PROF_DRAM_UTIL_RATIO",
                "1",
                Kind::Gauge,
                walk(0.0, 0.9),
            ),
            per_gpu(
                "DCGM_FI_PROF_PCIE_TX_BYTES",
                "By/s",
                Kind::Gauge,
                walk(1.0e6, 4.0e9),
            ),
            per_gpu(
                "DCGM_FI_PROF_PCIE_RX_BYTES",
                "By/s",
                Kind::Gauge,
                walk(1.0e6, 4.0e9),
            ),
        ];
        Profile {
            name: "dcgm-exporter 4.9.0, 8 GPUs",
            service: "dcgm-exporter",
            common: r#""hostname":"gpu-node-1","DCGM_FI_SYSTEM_DRIVER_VERSION":"580.95.05""#.into(),
            families,
            model: None,
            per_gpu: true,
        }
    }

    /// TGI v3.3.7's router (`backends/v3`) once every code path has run, its maximum: 18
    /// histogram streams, one of them 1,024 buckets (`tgi_batch_next_size`), one Summary, 4
    /// gauges and all 17 counter streams, the failure ones at zero. 40 streams, 1,898 series.
    pub fn tgi() -> Profile {
        let dur: Vec<f64> = (1..=35).map(|k| 0.0001 * 1.5f64.powi(k)).collect();
        let in100: Vec<f64> = (1..=100).map(|k| 40.95 * k as f64).collect();
        let tot100: Vec<f64> = (1..=100).map(|k| 40.96 * k as f64).collect();
        let batch1024: Vec<f64> = (1..=1024).map(|k| k as f64).collect();
        let method = [r#""method":"prefill""#, r#""method":"decode""#];
        let req = 280.0;
        let families = vec![
            one("tgi_request_count", "", Kind::Sum, Shape::Rate(req)),
            one("tgi_request_success", "", Kind::Sum, Shape::Rate(req)),
            fam(
                "tgi_request_failure",
                "",
                Kind::Sum,
                Shape::Rate(0.0),
                vec![],
                &[
                    r#""err":"validation""#,
                    r#""err":"incomplete""#,
                    r#""err":"overloaded""#,
                    r#""err":"template""#,
                    r#""err":"dropped""#,
                    r#""err":"generation""#,
                ],
            ),
            fam(
                "tgi_batch_inference_count",
                "",
                Kind::Sum,
                Shape::Rate(3_000.0),
                vec![],
                &method,
            ),
            fam(
                "tgi_batch_inference_success",
                "",
                Kind::Sum,
                Shape::Rate(3_000.0),
                vec![],
                &method,
            ),
            fam(
                "tgi_batch_inference_failure",
                "",
                Kind::Sum,
                Shape::Rate(0.0),
                vec![],
                &method,
            ),
            fam(
                "tgi_batch_concat",
                "",
                Kind::Sum,
                Shape::Rate(40.0),
                vec![],
                &[
                    r#""reason":"backpressure""#,
                    r#""reason":"chunking""#,
                    r#""reason":"wait_exceeded""#,
                ],
            ),
            one("tgi_queue_size", "", Kind::Gauge, walk_int(0.0, 12.0)),
            one(
                "tgi_batch_current_size",
                "",
                Kind::Gauge,
                walk_int(0.0, 64.0),
            ),
            one(
                "tgi_batch_current_max_tokens",
                "",
                Kind::Gauge,
                walk_int(0.0, 120_000.0),
            ),
            one(
                "tgi_batch_max_total_tokens",
                "",
                Kind::Gauge,
                Shape::Steady(262_144.0),
            ),
            hist("tgi_request_duration", "s", req, &dur),
            hist("tgi_request_validation_duration", "s", req, &dur),
            hist("tgi_request_queue_duration", "s", req, &dur),
            hist("tgi_request_inference_duration", "s", req, &dur),
            hist("tgi_request_mean_time_per_token_duration", "s", req, &dur),
            hist("tgi_request_input_length", "", req, &in100),
            hist("tgi_request_generated_tokens", "", req, &tot100),
            hist("tgi_request_max_new_tokens", "", req, &tot100),
            hist("tgi_batch_next_size", "", 3_000.0, &batch1024),
            fam(
                "tgi_batch_forward_duration",
                "s",
                Kind::Histogram,
                Shape::Rate(3_000.0),
                dur.clone(),
                &method,
            ),
            fam(
                "tgi_batch_decode_duration",
                "s",
                Kind::Histogram,
                Shape::Rate(3_000.0),
                dur.clone(),
                &method,
            ),
            fam(
                "tgi_batch_filter_duration",
                "s",
                Kind::Histogram,
                Shape::Rate(3_000.0),
                dur.clone(),
                &method,
            ),
            fam(
                "tgi_batch_inference_duration",
                "s",
                Kind::Histogram,
                Shape::Rate(3_000.0),
                dur.clone(),
                &method,
            ),
            fam(
                "tgi_batch_concat_duration",
                "s",
                Kind::Histogram,
                Shape::Rate(40.0),
                dur.clone(),
                &[r#""method":"decode""#],
            ),
            hist("tgi_request_skipped_tokens", "", req, &[]),
        ];
        Profile {
            name: "TGI v3.3.7",
            service: "tgi",
            common: String::new(),
            families,
            model: Some("Qwen2.5-7B-Instruct"),
            per_gpu: false,
        }
    }

    /// llama.cpp's server (`tools/server` at b94959a6) with `--metrics`: 10 counters and 5
    /// gauges, unlabelled.
    pub fn llamacpp() -> Profile {
        let families = vec![
            one(
                "llamacpp:prompt_tokens_total",
                "",
                Kind::Sum,
                Shape::Rate(12_000.0),
            ),
            one(
                "llamacpp:prompt_tokens_cached_total",
                "",
                Kind::Sum,
                Shape::Rate(6_000.0),
            ),
            one(
                "llamacpp:prompt_seconds_total",
                "",
                Kind::Sum,
                Shape::Rate(9.0),
            ),
            one(
                "llamacpp:tokens_predicted_total",
                "",
                Kind::Sum,
                Shape::Rate(4_000.0),
            ),
            one(
                "llamacpp:tokens_predicted_seconds_total",
                "",
                Kind::Sum,
                Shape::Rate(48.0),
            ),
            one(
                "llamacpp:n_decode_total",
                "",
                Kind::Sum,
                Shape::Rate(4_100.0),
            ),
            one("llamacpp:n_tokens_max", "", Kind::Sum, Shape::Rate(0.0)),
            one(
                "llamacpp:spec_decode_num_draft_tokens_total",
                "",
                Kind::Sum,
                Shape::Rate(0.0),
            ),
            one(
                "llamacpp:spec_decode_num_accepted_tokens_total",
                "",
                Kind::Sum,
                Shape::Rate(0.0),
            ),
            one(
                "llamacpp:spec_decode_num_drafts_total",
                "",
                Kind::Sum,
                Shape::Rate(0.0),
            ),
            one(
                "llamacpp:prompt_tokens_seconds",
                "",
                Kind::Gauge,
                walk(0.0, 1_400.0),
            ),
            one(
                "llamacpp:predicted_tokens_seconds",
                "",
                Kind::Gauge,
                walk(0.0, 85.0),
            ),
            one(
                "llamacpp:requests_processing",
                "",
                Kind::Gauge,
                walk_int(0.0, 4.0),
            ),
            one(
                "llamacpp:requests_deferred",
                "",
                Kind::Gauge,
                walk_int(0.0, 2.0),
            ),
            one(
                "llamacpp:n_busy_slots_per_decode",
                "",
                Kind::Gauge,
                walk(0.0, 4.0),
            ),
        ];
        Profile {
            name: "llama.cpp server b94959a6",
            service: "llama-server",
            common: String::new(),
            families,
            model: None,
            per_gpu: false,
        }
    }

    /// An application's GenAI client metrics (semconv v1.45.0's, deprecated there and moved
    /// to `semantic-conventions-genai`), for three models of one provider: duration and
    /// time-to-first-chunk per model, token usage per model and direction.
    pub fn genai_client() -> Profile {
        let dur = [
            0.01, 0.02, 0.04, 0.08, 0.16, 0.32, 0.64, 1.28, 2.56, 5.12, 10.24, 20.48, 40.96, 81.92,
        ];
        let tok = [
            1.0, 4.0, 16.0, 64.0, 256.0, 1024.0, 4096.0, 16384.0, 65536.0, 262144.0, 1048576.0,
            4194304.0, 16777216.0, 67108864.0,
        ];
        let models = [
            r#""gen_ai.operation.name":"chat","gen_ai.provider.name":"openai","gen_ai.request.model":"gpt-5-mini""#,
            r#""gen_ai.operation.name":"chat","gen_ai.provider.name":"openai","gen_ai.request.model":"gpt-5""#,
            r#""gen_ai.operation.name":"chat","gen_ai.provider.name":"openai","gen_ai.request.model":"gpt-5-nano""#,
        ];
        let usage: Vec<String> = models
            .iter()
            .flat_map(|m| {
                [
                    format!(r#"{m},"gen_ai.token.type":"input""#),
                    format!(r#"{m},"gen_ai.token.type":"output""#),
                ]
            })
            .collect();
        let usage: Vec<&str> = usage.iter().map(|s| s.as_str()).collect();
        let families = vec![
            fam(
                "gen_ai.client.operation.duration",
                "s",
                Kind::Histogram,
                Shape::Rate(60.0),
                dur.to_vec(),
                &models,
            ),
            fam(
                "gen_ai.client.operation.time_to_first_chunk",
                "s",
                Kind::Histogram,
                Shape::Rate(60.0),
                dur.to_vec(),
                &models,
            ),
            fam(
                "gen_ai.client.token.usage",
                "{token}",
                Kind::Histogram,
                Shape::Rate(60.0),
                tok.to_vec(),
                &usage,
            ),
        ];
        Profile {
            name: "GenAI client (semconv 1.45), 3 models",
            service: "rag-api",
            common: String::new(),
            families,
            model: None,
            per_gpu: false,
        }
    }
}

/// A small deterministic generator: the measurement must be reproducible to the byte.
struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    /// Uniform in [0, 1).
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// How a histogram's bounds are kept.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Bounds {
    /// On every row, as a list (what an OTLP point carries).
    List,
    /// On every row, as one JSON string: dictionary-encoded, since a series' bounds never change.
    Json,
}

/// The rollup schema the spike measures.
fn schema(bounds: Bounds) -> SchemaRef {
    let f64_list = DataType::List(Arc::new(Field::new("item", DataType::Float64, true)));
    let u64_list = DataType::List(Arc::new(Field::new("item", DataType::UInt64, true)));
    Arc::new(Schema::new(vec![
        Field::new("minute_unix", DataType::Int64, false),
        Field::new("name", DataType::Utf8, false),
        Field::new("unit", DataType::Utf8, false),
        Field::new("kind", DataType::Utf8, false),
        Field::new("labels", DataType::Utf8, false),
        Field::new("service", DataType::Utf8, false),
        Field::new("host", DataType::Utf8, false),
        Field::new("model", DataType::Utf8, true),
        Field::new("gpu", DataType::Utf8, true),
        Field::new("gauge_last", DataType::Float64, true),
        Field::new("gauge_min", DataType::Float64, true),
        Field::new("gauge_max", DataType::Float64, true),
        Field::new("sum_delta", DataType::Float64, true),
        Field::new("hist_count", DataType::UInt64, true),
        Field::new("hist_sum", DataType::Float64, true),
        match bounds {
            Bounds::List => Field::new("hist_bounds", f64_list, true),
            Bounds::Json => Field::new("hist_bounds", DataType::Utf8, true),
        },
        Field::new("hist_buckets", u64_list, true),
    ]))
}

/// One row: a stream's rollup for one minute.
struct Row {
    minute: i64,
    source: usize,
    family: usize,
    stream: usize,
    gauge: Option<(f64, f64, f64)>,
    delta: Option<f64>,
    hist: Option<(u64, f64, Vec<u64>)>,
}

/// A deployment: the sources it runs, each on a host.
struct Deployment {
    sources: Vec<(Profile, String)>,
}

impl Deployment {
    fn streams(&self) -> usize {
        self.sources.iter().map(|(p, _)| p.streams()).sum()
    }
}

/// A distinct, nonzero seed for each stream, so no two streams draw the same day: SplitMix64's
/// finaliser (a bijection) over the stream's coordinates, which are distinct for any source,
/// family and stream below 2^20 each. Xorshift's state must not be zero.
fn stream_seed(source: usize, family: usize, stream: usize) -> u64 {
    let mut z = ((source as u64) << 40) ^ ((family as u64) << 20) ^ (stream as u64);
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    if z == 0 {
        0x9E37_79B9_7F4A_7C15
    } else {
        z
    }
}

/// Every row of a day for one source, minute-major: the order a per-minute flush writes them.
fn day_rows(profile: &Profile, source: usize) -> Vec<Row> {
    let mut rngs: Vec<Vec<(f64, XorShift)>> = profile
        .families
        .iter()
        .enumerate()
        .map(|(fi, f)| {
            (0..f.streams.len())
                .map(|si| {
                    let level = match f.shape {
                        Shape::Steady(v) => v,
                        Shape::Walk { lo, hi, .. } => (lo + hi) / 2.0,
                        Shape::Rate(r) => r,
                    };
                    (level, XorShift(stream_seed(source, fi, si)))
                })
                .collect()
        })
        .collect();
    let mut rows = Vec::with_capacity(profile.streams() * MINUTES_PER_DAY as usize);
    for minute in 0..MINUTES_PER_DAY {
        // A diurnal load curve: quiet at night, busy in the afternoon.
        let load =
            0.15 + 0.85 * (0.5 - 0.5 * ((minute as f64) / 1440.0 * std::f64::consts::TAU).cos());
        for (fi, f) in profile.families.iter().enumerate() {
            for (si, (level, rng)) in rngs[fi].iter_mut().enumerate() {
                let mut row = Row {
                    minute,
                    source,
                    family: fi,
                    stream: si,
                    gauge: None,
                    delta: None,
                    hist: None,
                };
                match (f.kind, f.shape) {
                    (Kind::Gauge, Shape::Steady(_)) => row.gauge = Some((*level, *level, *level)),
                    (Kind::Gauge, Shape::Walk { lo, hi, integer }) => {
                        let span = hi - lo;
                        let target = lo + span * load;
                        let (mut min, mut max) = (f64::MAX, f64::MIN);
                        // Four 15-second scrapes a minute.
                        for _ in 0..4 {
                            *level += (target - *level) * 0.3 + span * 0.08 * (rng.unit() - 0.5);
                            *level = level.clamp(lo, hi);
                            if integer {
                                *level = level.round();
                            }
                            min = min.min(*level);
                            max = max.max(*level);
                        }
                        row.gauge = Some((*level, min, max));
                    }
                    (Kind::Sum, Shape::Rate(peak)) => {
                        row.delta = Some((peak * load * (0.85 + 0.3 * rng.unit())).round());
                    }
                    (Kind::Histogram, Shape::Rate(peak)) => {
                        let n = (peak * load * (0.85 + 0.3 * rng.unit())).round() as u64;
                        let buckets = f.bounds.len() + 1;
                        let mut counts = vec![0u64; buckets];
                        let mut sum = 0.0;
                        let draws = n.min(SAMPLED_OBSERVATIONS);
                        // Observations cluster in the lower-middle buckets, as latencies and
                        // token counts do, with a tail.
                        for _ in 0..draws {
                            let u = (rng.unit() + rng.unit() + rng.unit()) / 3.0;
                            let b = ((u * u * 1.6 * buckets as f64) as usize).min(buckets - 1);
                            counts[b] += 1;
                            sum +=
                                f.bounds.get(b).copied().unwrap_or_else(|| {
                                    f.bounds.last().copied().unwrap_or(1.0) * 1.5
                                });
                        }
                        if n > draws && draws > 0 {
                            let scale = n as f64 / draws as f64;
                            let mut total = 0;
                            for c in counts.iter_mut() {
                                *c = (*c as f64 * scale).floor() as u64;
                                total += *c;
                            }
                            let busiest = (0..buckets).max_by_key(|&i| counts[i]).unwrap_or(0);
                            counts[busiest] += n - total;
                            sum *= scale;
                        }
                        row.hist = Some((n, sum, counts));
                    }
                    (kind, shape) => panic!("{}: {kind:?} with {shape:?}", f.name),
                }
                rows.push(row);
            }
        }
    }
    rows
}

/// The rows as one record batch in the proposed schema.
fn batch(dep: &Deployment, rows: &[&Row], bounds: Bounds) -> RecordBatch {
    let base_minute = 29_400_000i64; // 2025-11-24, in minutes since the epoch
    let mut name = StringBuilder::new();
    let mut unit = StringBuilder::new();
    let mut kind = StringBuilder::new();
    let mut labels = StringBuilder::new();
    let mut service = StringBuilder::new();
    let mut host = StringBuilder::new();
    let mut model = StringBuilder::new();
    let mut gpu = StringBuilder::new();
    let mut g_last = Float64Builder::new();
    let mut g_min = Float64Builder::new();
    let mut g_max = Float64Builder::new();
    let mut delta = Float64Builder::new();
    let mut h_count = UInt64Builder::new();
    let mut h_sum = Float64Builder::new();
    let mut h_bounds_list = ListBuilder::new(Float64Builder::new());
    let mut h_bounds_json = StringBuilder::new();
    let mut h_buckets = ListBuilder::new(UInt64Builder::new());
    let mut minutes = Vec::with_capacity(rows.len());
    for r in rows {
        let (p, h) = &dep.sources[r.source];
        let f = &p.families[r.family];
        let own = &f.streams[r.stream];
        minutes.push((base_minute + r.minute) * 60);
        name.append_value(f.name);
        unit.append_value(f.unit);
        kind.append_value(if f.kind == Kind::Histogram && f.bounds.is_empty() {
            "summary"
        } else {
            f.kind.as_str()
        });
        let sep = if p.common.is_empty() || own.is_empty() {
            ""
        } else {
            ","
        };
        labels.append_value(format!("{{{}{sep}{own}}}", p.common));
        service.append_value(p.service);
        host.append_value(h);
        model.append_option(p.model);
        if p.per_gpu {
            gpu.append_value((r.stream % 8).to_string());
        } else {
            gpu.append_null();
        }
        match r.gauge {
            Some((l, lo, hi)) => {
                g_last.append_value(l);
                g_min.append_value(lo);
                g_max.append_value(hi);
            }
            None => {
                g_last.append_null();
                g_min.append_null();
                g_max.append_null();
            }
        }
        delta.append_option(r.delta);
        match &r.hist {
            // A Summary (no bounds) keeps its count and sum only: its quantiles do not roll up.
            Some((n, s, _)) if f.bounds.is_empty() => {
                h_count.append_value(*n);
                h_sum.append_value(*s);
                match bounds {
                    Bounds::List => h_bounds_list.append(false),
                    Bounds::Json => h_bounds_json.append_null(),
                }
                h_buckets.append(false);
            }
            Some((n, s, counts)) => {
                h_count.append_value(*n);
                h_sum.append_value(*s);
                match bounds {
                    Bounds::List => {
                        h_bounds_list.values().append_slice(&f.bounds);
                        h_bounds_list.append(true);
                    }
                    Bounds::Json => h_bounds_json
                        .append_value(serde_json::to_string(&f.bounds).expect("bounds")),
                }
                h_buckets.values().append_slice(counts);
                h_buckets.append(true);
            }
            None => {
                h_count.append_null();
                h_sum.append_null();
                match bounds {
                    Bounds::List => h_bounds_list.append(false),
                    Bounds::Json => h_bounds_json.append_null(),
                }
                h_buckets.append(false);
            }
        }
    }
    let columns: Vec<ArrayRef> = vec![
        Arc::new(Int64Array::from(minutes)),
        Arc::new(name.finish()),
        Arc::new(unit.finish()),
        Arc::new(kind.finish()),
        Arc::new(labels.finish()),
        Arc::new(service.finish()),
        Arc::new(host.finish()),
        Arc::new(model.finish()),
        Arc::new(gpu.finish()),
        Arc::new(g_last.finish()),
        Arc::new(g_min.finish()),
        Arc::new(g_max.finish()),
        Arc::new(delta.finish()),
        Arc::new(h_count.finish()),
        Arc::new(h_sum.finish()),
        match bounds {
            Bounds::List => Arc::new(h_bounds_list.finish()),
            Bounds::Json => Arc::new(h_bounds_json.finish()),
        },
        Arc::new(h_buckets.finish()),
    ];
    RecordBatch::try_new(schema(bounds), columns).expect("the rollup batch matches its schema")
}

fn writer_properties() -> WriterProperties {
    WriterProperties::builder()
        .set_compression(Compression::SNAPPY)
        .set_max_row_group_row_count(Some(ROW_GROUP_ROWS))
        .build()
}

/// Writes `batch` as one Parquet block at `path` the way a durable flush must: to a temporary
/// file, fsynced, renamed into place, then the directory fsynced. Returns its size in bytes.
fn write_block(path: &Path, batch: &RecordBatch) -> u64 {
    let tmp = path.with_extension("parquet.tmp");
    let file = fs::File::create(&tmp).expect("create block");
    let mut w =
        ArrowWriter::try_new(file, batch.schema(), Some(writer_properties())).expect("writer");
    w.write(batch).expect("write");
    w.close().expect("close");
    fs::File::open(&tmp)
        .and_then(|f| f.sync_all())
        .expect("fsync block");
    fs::rename(&tmp, path).expect("rename block");
    if let Some(dir) = path.parent() {
        fs::File::open(dir)
            .and_then(|d| d.sync_all())
            .expect("fsync directory");
    }
    fs::metadata(path).expect("stat").len()
}

/// What one way of laying out a day costs.
struct DayCost {
    bytes: u64,
    files: u64,
    /// The slowest single block's encode and durable write (temp file, fsync, rename, directory
    /// fsync): a per-minute flush must stay well inside its minute.
    slowest_write: Duration,
}

/// A day of `dep`, written in blocks of `block_minutes`, all sources in each block.
/// `series_major` sorts each block by series then minute, as a merge would; otherwise rows are
/// in arrival order (minute, then series).
fn day_cost(
    dir: &Path,
    dep: &Deployment,
    block_minutes: i64,
    series_major: bool,
    bounds: Bounds,
) -> DayCost {
    let all: Vec<Row> = dep
        .sources
        .iter()
        .enumerate()
        .flat_map(|(i, (p, _))| day_rows(p, i))
        .collect();
    let mut cost = DayCost {
        bytes: 0,
        files: 0,
        slowest_write: Duration::ZERO,
    };
    // Each block's rows, gathered in one pass over the day.
    let blocks = ((MINUTES_PER_DAY + block_minutes - 1) / block_minutes) as usize;
    let mut by_block: Vec<Vec<&Row>> = vec![Vec::new(); blocks];
    for r in &all {
        by_block[(r.minute / block_minutes) as usize].push(r);
    }
    for (i, mut block) in by_block.into_iter().enumerate() {
        let start = i as i64 * block_minutes;
        if series_major {
            block.sort_by_key(|r| (r.source, r.family, r.stream, r.minute));
        } else {
            block.sort_by_key(|r| (r.minute, r.source, r.family, r.stream));
        }
        let path = dir.join(format!("m{start:04}.parquet"));
        let t = Instant::now();
        let b = batch(dep, &block, bounds);
        cost.bytes += write_block(&path, &b);
        cost.slowest_write = cost.slowest_write.max(t.elapsed());
        fs::remove_file(&path).ok();
        cost.files += 1;
    }
    cost
}

fn deployment(sources: Vec<Profile>) -> Deployment {
    Deployment {
        sources: sources
            .into_iter()
            .map(|p| (p, "gpu-node-1".to_string()))
            .collect(),
    }
}

fn mib(bytes: u64) -> String {
    format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
}
fn kib(bytes: u64) -> String {
    format!("{:.1} KiB", bytes as f64 / 1024.0)
}

/// The day budget `METRICS_STORE_DECISION.md` sets for one vLLM server on an 8-GPU node with
/// its DCGM exporter, merged into a day block. Measured at 4.20 MiB; the rest is headroom for
/// label sets and value shapes this file does not model. 30 days of it is 180 MiB.
const DAY_BUDGET_BYTES: u64 = 6 * 1024 * 1024;

#[test]
fn a_vllm_server_and_its_gpu_node_fit_the_day_budget() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dep = deployment(vec![profiles::vllm(), profiles::dcgm(8)]);
    assert_eq!(
        dep.sources[0].0.streams(),
        53,
        "vLLM v0.32.0 sends 53 OTLP streams"
    );
    assert_eq!(
        dep.sources[0].0.prometheus_series(),
        345,
        "and 345 Prometheus series at max_model_len 32768"
    );
    assert_eq!(
        dep.sources[1].0.streams(),
        208,
        "dcgm-exporter 4.9.0 sends 26 per GPU"
    );
    let day = day_cost(dir.path(), &dep, MINUTES_PER_DAY, true, Bounds::Json);
    assert!(
        day.bytes < DAY_BUDGET_BYTES,
        "a day of vLLM + 8-GPU DCGM rollups is {} merged, over the {} budget",
        mib(day.bytes),
        mib(DAY_BUDGET_BYTES)
    );
}

/// S7.3 on the store as built, not the proposal: the same day, written by the metrics store's
/// own block writer and collapsed by its own day merge, fits the budget. Each hour is written as
/// one block, sorted series-major as the hour merge sorts it, and the day merge then streams the
/// 24 hours into the day block as it does in a running store. The resource and scope are what
/// the Collector's Prometheus receiver sends.
#[test]
fn a_vllm_server_and_its_gpu_node_fit_the_day_budget_as_the_store_writes_it() {
    use evald::mstore::block::{Row as StoreRow, StreamMeta};
    use evald::mstore::fold::Agg;

    let dir = tempfile::tempdir().expect("tempdir");
    let metrics = dir.path().join("metrics");
    let dep = deployment(vec![profiles::vllm(), profiles::dcgm(8)]);
    // 2025-11-24T00:00Z: a UTC day's first minute, so the 1,440 minutes are one day.
    let day_start: i64 = 29_399_040;
    let scope =
        "github.com/open-telemetry/opentelemetry-collector-contrib/receiver/prometheusreceiver";
    let metas: Vec<Vec<Vec<Arc<StreamMeta>>>> = dep
        .sources
        .iter()
        .map(|(p, host)| {
            let port = if p.per_gpu { "9400" } else { "8000" };
            let resource = format!(
                r#"{{"server.address":"{host}","server.port":"{port}","service.instance.id":"{host}:{port}","service.name":"{}","url.scheme":"http"}}"#,
                p.service
            );
            p.families
                .iter()
                .map(|f| {
                    f.streams
                        .iter()
                        .enumerate()
                        .map(|(si, own)| {
                            let sep = if p.common.is_empty() || own.is_empty() { "" } else { "," };
                            Arc::new(StreamMeta {
                                name: f.name.to_string(),
                                unit: f.unit.to_string(),
                                labels: format!("{{{}{sep}{own}}}", p.common),
                                resource: resource.clone(),
                                scope: scope.to_string(),
                                service: Some(p.service.to_string()),
                                host: Some(host.clone()),
                                model: p.model.map(str::to_string),
                                gpu: p.per_gpu.then(|| (si % 8).to_string()),
                            })
                        })
                        .collect()
                })
                .collect()
        })
        .collect();
    let mut hours: Vec<Vec<StoreRow>> = (0..24).map(|_| Vec::new()).collect();
    let mut rows = 0usize;
    for (source, (p, _)) in dep.sources.iter().enumerate() {
        for r in day_rows(p, source) {
            let f = &p.families[r.family];
            let agg = match (r.gauge, r.delta, r.hist) {
                (Some((last, min, max)), _, _) => Agg::Gauge {
                    last,
                    last_ns: 0,
                    min,
                    max,
                },
                (_, Some(delta), _) => Agg::Sum { delta },
                (_, _, Some((count, sum, _))) if f.bounds.is_empty() => Agg::Summary { count, sum },
                (_, _, Some((count, sum, buckets))) => Agg::Histogram {
                    count,
                    sum,
                    bounds: f.bounds.clone(),
                    buckets,
                },
                _ => unreachable!("every row has a value"),
            };
            hours[(r.minute / 60) as usize].push(StoreRow {
                minute: day_start + r.minute,
                meta: metas[source][r.family][r.stream].clone(),
                agg,
            });
            rows += 1;
        }
    }
    assert_eq!(rows, 375_840, "261 streams a minute for a day");
    for (h, mut hour) in hours.into_iter().enumerate() {
        evald::mstore::block::write_block(&metrics, day_start + h as i64 * 60, &mut hour)
            .expect("an hour's block");
    }
    let merged = evald::mstore::merge::merge_frozen(&metrics, day_start + MINUTES_PER_DAY)
        .expect("the day merge");
    assert_eq!((merged.merges, merged.blocks_in, merged.failed), (1, 24, 0));
    let day = &merged.outputs[0];
    assert_eq!(
        evald::mstore::merge::read_footer(day).unwrap().rows,
        rows as u64
    );
    let bytes = fs::metadata(day).unwrap().len();
    println!(
        "a day of vLLM + 8-GPU DCGM, as the store writes it: {}",
        mib(bytes)
    );
    assert!(
        bytes < DAY_BUDGET_BYTES,
        "a day of vLLM + 8-GPU DCGM as the store writes it is {} merged, over the {} budget",
        mib(bytes),
        mib(DAY_BUDGET_BYTES)
    );
}

#[test]
fn every_profile_counts_what_its_source_sends_and_every_stream_draws_its_own_day() {
    let tgi = profiles::tgi();
    assert_eq!(
        tgi.streams(),
        40,
        "TGI v3.3.7 at its maximum: 23 + all 17 counter streams"
    );
    assert_eq!(tgi.prometheus_series(), 1_898);
    assert_eq!(profiles::llamacpp().streams(), 15);
    // Distinct streams must not share a generated day, or the bytes measure repetition.
    let mut seeds = std::collections::HashSet::new();
    for (source, p) in [profiles::vllm(), profiles::dcgm(8), tgi]
        .iter()
        .enumerate()
    {
        for (fi, f) in p.families.iter().enumerate() {
            for si in 0..f.streams.len() {
                assert!(
                    seeds.insert(stream_seed(source, fi, si)),
                    "{} stream {si}",
                    f.name
                );
            }
        }
    }
}

#[test]
#[ignore = "measurement, not an assertion: run with --release --nocapture"]
fn measure_rollup_cost() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cases: Vec<(&str, Deployment)> = vec![
        ("vLLM, one model", deployment(vec![profiles::vllm()])),
        ("DCGM, 8 GPUs", deployment(vec![profiles::dcgm(8)])),
        (
            "vLLM + DCGM 8 GPUs",
            deployment(vec![profiles::vllm(), profiles::dcgm(8)]),
        ),
        ("TGI", deployment(vec![profiles::tgi()])),
        ("llama.cpp", deployment(vec![profiles::llamacpp()])),
        (
            "GenAI client, 3 models",
            deployment(vec![profiles::genai_client()]),
        ),
    ];
    println!("\n## Inventories\n");
    println!("| Source | OTLP streams (rows/min) | Histogram streams | Prometheus series |");
    println!("|---|---|---|---|");
    for p in [
        profiles::vllm(),
        profiles::dcgm(8),
        profiles::tgi(),
        profiles::llamacpp(),
        profiles::genai_client(),
    ] {
        println!(
            "| {} | {} | {} | {} |",
            p.name,
            p.streams(),
            p.histogram_streams(),
            p.prometheus_series()
        );
    }
    println!("\n## A day on disk (Snappy, the store's row groups)\n");
    println!("| Deployment | Rows/day | Per-minute files (1,440) | Slowest minute write | Hour blocks (24) | Day block, arrival order | Day block, series-major | Day block, bounds as a list | Bytes/row (day, series-major) | 30 days |");
    println!("|---|---|---|---|---|---|---|---|---|---|");
    for (label, dep) in &cases {
        let rows = dep.streams() as u64 * MINUTES_PER_DAY as u64;
        let minute = day_cost(dir.path(), dep, 1, false, Bounds::Json);
        let hour = day_cost(dir.path(), dep, 60, true, Bounds::Json);
        let day_arrival = day_cost(dir.path(), dep, MINUTES_PER_DAY, false, Bounds::Json);
        let day = day_cost(dir.path(), dep, MINUTES_PER_DAY, true, Bounds::Json);
        let day_list = day_cost(dir.path(), dep, MINUTES_PER_DAY, true, Bounds::List);
        println!(
            "| {label} | {rows} | {} | {:.1} ms | {} | {} | {} | {} | {:.1} | {} |",
            mib(minute.bytes),
            minute.slowest_write.as_secs_f64() * 1e3,
            mib(hour.bytes),
            mib(day_arrival.bytes),
            mib(day.bytes),
            mib(day_list.bytes),
            day.bytes as f64 / rows as f64,
            mib(day.bytes * 30),
        );
        assert_eq!(minute.files, 1_440);
        assert_eq!(hour.files, 24);
    }
    // What a per-minute file costs before it holds anything: the footer and column chunk
    // headers, which a per-minute flush pays 1,440 times a day.
    let empty_dep = deployment(vec![profiles::llamacpp()]);
    let one_row: Vec<Row> = day_rows(&empty_dep.sources[0].0, 0)
        .into_iter()
        .take(1)
        .collect();
    let refs: Vec<&Row> = one_row.iter().collect();
    let path = dir.path().join("one.parquet");
    let one = write_block(&path, &batch(&empty_dep, &refs, Bounds::Json));
    println!(
        "\nA one-row block: {} (the fixed cost of a file in this schema).",
        kib(one)
    );
}

/// Writes a day of `dep` as one series-major day block at `path` and returns its size.
fn write_day(path: &Path, dep: &Deployment, day: i64) -> u64 {
    let mut all: Vec<Row> = dep
        .sources
        .iter()
        .enumerate()
        .flat_map(|(i, (p, _))| day_rows(p, i))
        .collect();
    for r in all.iter_mut() {
        r.minute += day * MINUTES_PER_DAY;
    }
    let mut block: Vec<&Row> = all.iter().collect();
    block.sort_by_key(|r| (r.source, r.family, r.stream, r.minute));
    write_block(path, &batch(dep, &block, Bounds::Json))
}

/// The join the plan's first success criterion asks for (S7.1), over the proposed schema: p95
/// latency of the model calls in each minute, beside the server's KV-cache use in that minute.
/// Measures that DataFusion plans it over a day block and how long it takes, and how long a
/// 30-day scan of the metrics alone takes.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement, not an assertion: run with --release --nocapture"]
async fn measure_the_server_state_join() {
    use arrow_array::{Float64Array, StringArray, UInt64Array};
    use datafusion::datasource::MemTable;
    use datafusion::prelude::{ParquetReadOptions, SessionContext};

    let dir = tempfile::tempdir().expect("tempdir");
    let dep = deployment(vec![profiles::vllm(), profiles::dcgm(8)]);
    let days = 30;
    fs::create_dir_all(dir.path().join("metrics")).expect("mkdir");
    let mut bytes = 0;
    for d in 0..days {
        bytes += write_day(
            &dir.path().join(format!("metrics/day-{d:02}.parquet")),
            &dep,
            d,
        );
    }

    // One day of model-call spans, as many as vLLM's histograms counted: latency tracks load.
    let base_ns = 29_400_000u64 * 60 * 1_000_000_000;
    let mut rng = XorShift(0x5EED);
    let (mut start, mut dur, mut model) = (Vec::new(), Vec::new(), Vec::new());
    for minute in 0..MINUTES_PER_DAY as u64 {
        let load =
            0.15 + 0.85 * (0.5 - 0.5 * ((minute as f64) / 1440.0 * std::f64::consts::TAU).cos());
        let n = (280.0 * load) as u64;
        for i in 0..n {
            start.push(base_ns + minute * 60_000_000_000 + i * (60_000_000_000 / n.max(1)));
            dur.push(400.0 + 2_600.0 * load * rng.unit() + 200.0 * rng.unit());
            model.push("Qwen2.5-7B-Instruct");
        }
    }
    let spans_n = start.len();
    let spans = RecordBatch::try_from_iter(vec![
        (
            "start_unix_nano",
            Arc::new(UInt64Array::from(start)) as ArrayRef,
        ),
        ("duration_ms", Arc::new(Float64Array::from(dur)) as ArrayRef),
        ("model", Arc::new(StringArray::from(model)) as ArrayRef),
    ])
    .expect("spans batch");

    let ctx = SessionContext::new();
    let table = MemTable::try_new(spans.schema(), vec![vec![spans]]).expect("memtable");
    ctx.register_table("spans", Arc::new(table))
        .expect("register spans");
    ctx.register_parquet(
        "metrics_day",
        dir.path().join("metrics/day-00.parquet").to_str().unwrap(),
        ParquetReadOptions::default(),
    )
    .await
    .expect("register a day");
    ctx.register_parquet(
        "metrics",
        dir.path().join("metrics").to_str().unwrap(),
        ParquetReadOptions::default(),
    )
    .await
    .expect("register 30 days");

    let join = "
        WITH lat AS (
          SELECT CAST(start_unix_nano / 60000000000 AS BIGINT) * 60 AS minute_unix,
                 approx_percentile_cont(0.95) WITHIN GROUP (ORDER BY duration_ms) AS p95_ms,
                 count(*) AS calls
          FROM spans GROUP BY 1),
        kv AS (
          SELECT minute_unix, gauge_max AS kv_cache_max, model
          FROM metrics_day WHERE name = 'vllm:kv_cache_usage_perc')
        SELECT lat.minute_unix, p95_ms, calls, kv_cache_max
        FROM lat JOIN kv ON kv.minute_unix = lat.minute_unix
        ORDER BY lat.minute_unix";
    let t = Instant::now();
    let rows: usize = ctx
        .sql(join)
        .await
        .expect("plan the join")
        .collect()
        .await
        .expect("run the join")
        .iter()
        .map(|b| b.num_rows())
        .sum();
    let join_time = t.elapsed();
    assert_eq!(
        rows, MINUTES_PER_DAY as usize,
        "one row per minute of the day"
    );

    let month = "
        SELECT date_trunc('hour', to_timestamp(minute_unix)) AS hour,
               avg(gauge_last) AS gpu_util, max(gauge_max) AS gpu_util_max
        FROM metrics WHERE name = 'DCGM_FI_DEV_GPU_UTIL_RATIO'
        GROUP BY 1 ORDER BY 1";
    let t = Instant::now();
    let hours: usize = ctx
        .sql(month)
        .await
        .expect("plan the scan")
        .collect()
        .await
        .expect("run the scan")
        .iter()
        .map(|b| b.num_rows())
        .sum();
    let month_time = t.elapsed();
    assert_eq!(hours, 24 * days as usize);

    println!("\n## The server-state join (S7.1)\n");
    println!("- {spans_n} spans in a day, joined with a day block of vLLM + DCGM rollups: {rows} rows in {:.1} ms.", join_time.as_secs_f64() * 1e3);
    println!(
        "- 30 day blocks ({}, {} rows): GPU utilisation by hour in {:.1} ms.",
        mib(bytes),
        dep.streams() as u64 * MINUTES_PER_DAY as u64 * days as u64,
        month_time.as_secs_f64() * 1e3
    );
}
