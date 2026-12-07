//! evald — single-binary CLI entrypoint.
//!
//! Status: PoC, build steps 1–8. `serve` runs the OTLP/HTTP receiver + durable store
//! (WAL + compaction to Parquet) + query/SQL API + embedded SPA; `eval run` scores a JSONL
//! dataset and gates CI on thresholds, `eval compare` diffs two runs' aggregate scores with
//! a regression gate, and `query` runs DataFusion SQL over the cold blocks. The shape
//! mirrors the planned UX: headless-first, CI-friendly exit codes.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use clap::{ArgAction, Parser, Subcommand};
use evald::StoreConfig;

/// evald — embedded OTel-native trace + eval store for LLM apps (single binary).
#[derive(Parser)]
#[command(
    name = "evald",
    version,
    about = "Embedded OTel-native trace + eval store for LLM apps (single binary)."
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
    /// Make no outbound connection at all: a judge that would call out fails, naming this flag.
    /// (The default build has no HTTP client, so it makes none anyway.)
    #[arg(long, global = true, env = "EVALD_OFFLINE")]
    offline: bool,
    /// Only these hosts may be called: a host name, an IP address or a CIDR (repeatable, or
    /// comma-separated). A host is checked by name or by the addresses it resolves to, and the
    /// connection is pinned to the address that passed.
    #[arg(
        long = "egress-allow",
        global = true,
        value_delimiter = ',',
        env = "EVALD_EGRESS_ALLOW"
    )]
    egress_allow: Vec<String>,
}

// `Serve` carries every server flag and so dwarfs the one-shot variants. Boxing it is the
// usual fix and is not available here: clap's derive needs the variant's fields inline to
// build the argument parser. The cost the lint exists to prevent — many values of an
// oversized enum — cannot arise: exactly one `Cmd` is parsed per process, matched once, and
// dropped.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Cmd {
    /// Run the store: OTLP/HTTP receiver + query API (+ eval API + embedded UI, later).
    Serve {
        /// Address for the OTLP/HTTP receiver (`POST /v1/traces`). Defaults to the
        /// loopback OTLP/HTTP port so it never listens on the network unasked.
        #[arg(long, default_value = "127.0.0.1:4318", env = "EVALD_OTLP_HTTP_ADDR")]
        otlp_http: String,
        /// Address for the OTLP/gRPC receiver (:4317). Empty disables gRPC ingest (HTTP only).
        /// Defaults to the loopback OTLP/gRPC port so it never listens on the network unasked.
        #[arg(long, default_value = "127.0.0.1:4317", env = "EVALD_OTLP_GRPC_ADDR")]
        otlp_grpc: String,
        /// Directory for durable storage (write-ahead log + Parquet blocks + index).
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
        /// Seal the active WAL segment after this many spans (then it compacts to Parquet).
        #[arg(long, default_value_t = 50_000, env = "EVALD_SEAL_THRESHOLD")]
        seal_threshold: usize,
        /// Background compaction interval, in seconds (0 disables background compaction).
        #[arg(long, default_value_t = 5, env = "EVALD_COMPACT_INTERVAL_SECS")]
        compact_interval_secs: u64,
        /// Cold-to-cold compaction: merge an hour's Parquet blocks once it holds this many.
        /// Every sealed segment becomes a block, so without merging the block count only
        /// grows — and a full scan's open-file working set with it, until queries fail with
        /// `Too many open files`. `0` turns merging off (`evald compact` still merges on
        /// demand). See `docs/FORMAT.md`.
        #[arg(long, default_value_t = 16, env = "EVALD_COLD_MERGE_THRESHOLD")]
        cold_merge_threshold: usize,
        /// A merged block never exceeds this many spans; a partition with more becomes
        /// several blocks. Keeps retention (which drops blocks whole) and merge memory
        /// granular.
        #[arg(long, default_value_t = 1_000_000, env = "EVALD_COLD_MERGE_MAX_SPANS")]
        cold_merge_max_spans: usize,
        /// Also collapse each fully-past UTC day into day blocks, so a low-volume store's
        /// block count grows per day rather than per hour. `--cold-merge-days false` keeps
        /// merging inside the hour partitions.
        #[arg(long, default_value_t = true, action = ArgAction::Set, env = "EVALD_COLD_MERGE_DAYS")]
        cold_merge_days: bool,
        /// A closed day is only collapsed once nothing has been written into it for this
        /// many seconds, so a backfill (or a client with a skewed clock) does not have the
        /// day rewritten on every tick. `0` collapses it on the first tick after midnight.
        #[arg(long, default_value_t = 3600, env = "EVALD_COLD_MERGE_DAY_QUIET_SECS")]
        cold_merge_day_quiet_secs: u64,
        /// How many seconds a merge input stays on disk after it leaves the index, so a
        /// query that listed it moments before the merge can still read it. Raise it above
        /// your slowest query if a long scan ever races a merge. The metrics store's hour and
        /// day merges keep their inputs as long.
        #[arg(long, default_value_t = 60, env = "EVALD_COLD_MERGE_GRACE_SECS")]
        cold_merge_grace_secs: u64,
        /// Durable-backlog bound: shed ingest (429 + Retry-After) once this many un-compacted
        /// spans are resident in memory. Everything accepted is already durable in the WAL, so
        /// this bounds memory, not durability — it keeps a lagging compactor from OOMing the
        /// process. `0` disables the bound (unbounded hot tier).
        ///
        /// The default is ~560 MiB of spans at a 1 KiB payload; the whole process peaks
        /// around 852 MiB at that bound, which is what the shipped 1 GiB container limit is
        /// sized for. Size it against YOUR limit and payload — `docs/CONFIG.md` has the
        /// arithmetic.
        #[arg(long, default_value_t = 300_000, env = "EVALD_MAX_HOT_SPANS")]
        max_hot_spans: usize,
        /// Offload a span input/output payload larger than this many bytes to the blob store,
        /// leaving a compact `evald-blob:<key>` reference on the span (fetch via
        /// `GET /v1/blobs/{key}`). Keeps a megabyte RAG context or tool output out of the WAL /
        /// Parquet / query response. `0` disables offloading (payloads stay inline).
        #[arg(long, default_value_t = 256 * 1024, env = "EVALD_BLOB_OFFLOAD_BYTES")]
        blob_offload_bytes: usize,
        /// Require an `Authorization: Bearer <token>` on every request (HTTP + gRPC). Each
        /// occurrence is ONE whole token (commas allowed); repeat the flag for several accepted
        /// tokens (rotation / per-client revocation). The env var `EVALD_AUTH_TOKEN` is read as
        /// a comma-separated list and UNIONED with these (and with `--auth-token-file`). Tokens
        /// must be at least 16 printable-ASCII chars. With nothing configured, authentication is
        /// OFF — the default local posture (`serve` also binds loopback by default). Turn this
        /// on before exposing evald on a shared or public network. This is a shared-secret gate,
        /// not TLS — terminate TLS at a reverse proxy if the network is untrusted.
        #[arg(long = "auth-token")]
        auth_token: Vec<String>,
        /// A file of bearer tokens — one per line; blank lines and `#` comments ignored —
        /// unioned with any `--auth-token` values. Keeps secrets out of argv/env and lets you
        /// rotate by editing the file. See `--auth-token`.
        #[arg(long = "auth-token-file", env = "EVALD_AUTH_TOKEN_FILE")]
        auth_token_file: Option<PathBuf>,
        /// Automatically drop cold blocks whose spans ALL predate `now − <window>`, on a
        /// timer. Suffixes: `d`/`h`/`m`/`s`; a bare number is seconds. UNSET = no automatic
        /// deletion — evald never removes a user's data unless asked. `evald retention`
        /// remains available for a one-shot sweep (with `--dry-run`).
        #[arg(long, value_parser = parse_retention, env = "EVALD_RETENTION")]
        retention: Option<Duration>,
        /// How often the automatic retention sweep runs, in seconds.
        #[arg(long, default_value_t = 3600, env = "EVALD_RETENTION_INTERVAL_SECS")]
        retention_interval_secs: u64,
        /// Disk floor: refuse ingest (503 + Retry-After) while the data-dir filesystem has
        /// less than this free. Accepts `512MiB`, `2g`, or a bare byte count. `0` disables
        /// the floor. Defaults to 256MiB — running a volume to zero is how the store wedges
        /// mid-write, and this leaves room to finish an in-flight flush and investigate.
        #[arg(long, value_parser = evald::disk::parse_bytes, default_value = "256MiB", env = "EVALD_DISK_MIN_FREE")]
        disk_min_free: u64,
        /// Warn (log + `evald_disk_blocked` stays 0) once free space falls below this.
        /// `0` disables the warning. Should be comfortably above `--disk-min-free`.
        #[arg(long, value_parser = evald::disk::parse_bytes, default_value = "1GiB", env = "EVALD_DISK_WARN_FREE")]
        disk_warn_free: u64,
        /// How often free space is sampled, in seconds. `0` disables the disk guardrail
        /// entirely — no probe, no floor, pre-guardrail ingest behaviour.
        #[arg(long, default_value_t = 10, env = "EVALD_DISK_CHECK_INTERVAL_SECS")]
        disk_check_interval_secs: u64,
        /// Redact sensitive values from prompts, completions and span attributes BEFORE
        /// anything is written. Comma-separated classes, or `all`:
        /// `email`, `credit_card` (Luhn-checked), `ssn`, `phone`, `ip`, `api_key`, `jwt`.
        /// Repeatable. UNSET = no redaction (the default — this rewrite is irreversible,
        /// since the raw value never reaches disk, so it is always an explicit choice).
        #[arg(long = "redact", env = "EVALD_REDACT")]
        redact: Vec<String>,
        /// What to do with a detected value: `redact` → `[REDACTED:<class>]`; `hash` →
        /// `[<class>:<hash>]`, unrecoverable but stable, so equal values stay groupable;
        /// `drop` → removed entirely.
        #[arg(long, default_value = "redact", env = "EVALD_REDACT_ACTION")]
        redact_action: String,
        /// An extra redaction rule as `name=regex`, e.g. `employee_id=EMP-[0-9]{6}`.
        /// Repeatable. Compiled at startup, so a bad pattern fails the process rather than
        /// silently never matching once traffic is flowing.
        #[arg(long = "redact-custom")]
        redact_custom: Vec<String>,
        /// How a score name combines when `GET /v1/traces/{id}/scores` rolls span scores up
        /// into a trace-level value: `name=fn`, where fn is
        /// `mean` | `min` | `max` | `sum` | `all` | `any`. Repeatable, comma-separated.
        /// Defaults: `mean` for numeric scores, `all` for boolean. A CI gate usually wants
        /// `min` — one bad step in a ten-step agent should fail the trace, and a mean
        /// dilutes it. Read-time only: nothing is rewritten, and changing this changes the
        /// answer for traces already stored.
        #[arg(long = "rollup", env = "EVALD_ROLLUP")]
        rollup: Vec<String>,
        /// A model price table (the LiteLLM `model_prices_and_context_window.json` shape, or any
        /// subset of it) laid over the built-in one: it wins for every model it names. It prices
        /// spans that carry a model and token counts but no cost of their own, at ingest. The
        /// file is re-read when it changes; a bad edit keeps the previous table. No network
        /// access: keep the file fresh yourself.
        #[arg(long = "price-table", env = "EVALD_PRICE_TABLE")]
        price_table: Option<PathBuf>,
        /// Do not record the LLM usage series (cost, tokens, latency, rolling eval scores) on
        /// `/metrics`. On by default: they cost one lock per committed batch and a few hundred
        /// series at most. evald's own health series are unaffected.
        #[arg(long, env = "EVALD_NO_USAGE_METRICS")]
        no_usage_metrics: bool,
        /// Distinct model names carried as a label on the usage series before the rest are
        /// folded into `other` (counted by `evald_usage_labels_folded_total`). Bounds the
        /// series count, and so the scrape size and the scraper's memory.
        #[arg(long, default_value_t = 100, env = "EVALD_METRICS_MODEL_CAP")]
        metrics_model_cap: usize,
        /// What the OTLP logs door (`POST /v1/logs`, gRPC `LogsService`) keeps. `genai`: records
        /// evald recognises (evaluation results, coding-agent events) become spans and scores,
        /// the rest are counted and dropped. `all`: every other record is kept too, as a
        /// zero-duration span. `off`: every record is acknowledged and dropped.
        #[arg(long, default_value = "genai", value_parser = parse_logs_policy, env = "EVALD_LOGS")]
        logs: evald::logs::LogsPolicy,
        /// Metric names the metrics store takes (`POST /v1/metrics`, gRPC `MetricsService`) on
        /// top of the defaults (`vllm:*`, `tgi_*`, `llamacpp:*`, `DCGM_FI_*`, `gen_ai.*`),
        /// comma-separated; `*` matches any run of characters. Anything else is counted on
        /// `/metrics` and dropped.
        #[arg(long, value_delimiter = ',', env = "EVALD_METRICS_ALLOW")]
        metrics_allow: Vec<String>,
        /// Distinct metric streams (a name and its labels) one source may open in a UTC day;
        /// more are refused and counted. `0` turns the metrics store off.
        #[arg(long, default_value_t = 1000, env = "EVALD_METRICS_MAX_STREAMS")]
        metrics_max_streams: usize,
        /// Distinct sources (OTLP resources: a scraped server, an SDK process) the metrics store
        /// takes in a UTC day; a new one beyond this is refused and counted.
        #[arg(long, default_value_t = 256, env = "EVALD_METRICS_MAX_SOURCES")]
        metrics_max_sources: usize,
        /// Remove metric blocks whose minutes all predate `now − <window>`, on the metrics
        /// store's minute tick. Suffixes: `d`/`h`/`m`/`s`; `off` keeps them. Unlike span
        /// `--retention`, on unless given: the metrics are a bounded rollup of the servers'
        /// state, read beside recent spans.
        #[arg(
            long,
            default_value = "30d",
            value_parser = parse_metrics_retention,
            env = "EVALD_METRICS_RETENTION"
        )]
        metrics_retention: MetricsRetention,
        /// Let MCP clients on `POST /mcp` use the write tools of these scopes, comma-separated:
        /// `datasets` (add_to_dataset), `scores` (add_score), `monitors` (monitor_test),
        /// `evals` (run_eval) and `judge-calls` (run_eval may call its judges; without it they
        /// answer from the judge cache only). Given bare, `scores`. Off by default: a connected
        /// agent can only read. Every write call, refused or not, is audited as an `evald.mcp`
        /// span.
        #[arg(
            long,
            env = "EVALD_MCP_ALLOW_WRITES",
            value_name = "SCOPES",
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "scores",
            value_parser = parse_mcp_access
        )]
        mcp_allow_writes: Option<evald::mcp::Access>,
        /// The directory the MCP `run_eval` tool may read eval configs and their datasets from;
        /// a path outside it (a symlink out included) is refused before it is read. Default:
        /// `--data-dir`, where `add_to_dataset` writes.
        #[arg(long, env = "EVALD_MCP_EVAL_ROOT", value_name = "DIR")]
        mcp_eval_root: Option<PathBuf>,
        /// Judge a sample of the model calls this server ingests (or, with `sample: session`,
        /// of its agent sessions, each once it goes idle), from this spec (judges, their
        /// endpoints, sample rate, daily token cap). Off unless given; needs `--features
        /// judge`. Ingest never waits on the judge.
        #[arg(long, value_name = "SPEC", env = "EVALD_ONLINE_EVAL")]
        online_eval: Option<PathBuf>,
        /// Evaluate the SQL rules in this file on their schedules, and alert on a breach
        /// (docs/MONITORS.md). Backtest them first with `evald monitor test`. A rule that names
        /// a webhook needs `--features webhook`; without one, a breach is recorded and logged.
        #[arg(long, value_name = "RULES", env = "EVALD_MONITORS")]
        monitors: Option<PathBuf>,
        /// Export the cold tier on a schedule, as `evald export` does: to `file:///path`, or,
        /// with the `objstore` feature, `s3://bucket/prefix` or `gs://bucket/prefix`, whose
        /// requests go through the egress door and into its ledger. The first run is at start.
        #[arg(long, value_name = "URL", env = "EVALD_EXPORT_TO")]
        export_to: Option<String>,
        /// Seconds between two `--export-to` runs.
        #[arg(
            long,
            value_name = "SECS",
            default_value_t = 3_600,
            env = "EVALD_EXPORT_EVERY",
            value_parser = clap::value_parser!(u64).range(1..)
        )]
        export_every: u64,
        /// For `--export-to`: a block is exported once it has been stable this long.
        #[arg(
            long,
            value_name = "SECS",
            default_value_t = 10,
            env = "EVALD_EXPORT_GRACE_SECS"
        )]
        export_grace_secs: u64,
    },
    /// Eval runner subcommands (offline regression loop).
    Eval {
        #[command(subcommand)]
        action: EvalCmd,
    },
    /// LLM-as-judge endpoints: check one can serve as a judge before an eval relies on it.
    Judge {
        #[command(subcommand)]
        action: JudgeCmd,
    },
    /// Token-cost attribution report — group the per-span cost + tokens by a dimension.
    #[command(args_conflicts_with_subcommands = true)]
    Cost {
        #[command(subcommand)]
        action: Option<CostCmd>,
        /// Attribution dimension: model | user | session | service | provider, or a facet read
        /// from each span: version (the app's `service.version`) | prompt_version
        /// (`gen_ai.prompt.version`, else `llm.prompt_template.version`) | attr:<key> (any
        /// attribute).
        #[arg(long, default_value = "model")]
        by: String,
        /// Directory for durable storage (the spans to report over).
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
        /// Max attribution rows to print.
        #[arg(long, default_value_t = 100)]
        limit: usize,
        /// Re-price the report from the stored token counts under this table (laid over the
        /// built-in one) instead of showing the costs stored at ingest. Nothing is rewritten.
        #[arg(long = "price-table", env = "EVALD_PRICE_TABLE")]
        price_table: Option<PathBuf>,
        /// What these model calls would have cost at this hosted model's list price, from their
        /// own token counts, beside what they cost as stored (the price table's entry for it).
        #[arg(long, value_name = "MODEL")]
        reprice_as: Option<String>,
        /// With --reprice-as: only the calls of this model (repeatable; default every model call).
        #[arg(long = "model", value_name = "MODEL", requires = "reprice_as")]
        models: Vec<String>,
        /// Print JSON (the rows, and the total over every span) instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Send an eval config's dataset prompts to another endpoint and score the answers as a
    /// run of their own: the candidate run of a migration gate (`eval compare --non-inferior`).
    /// Each call goes through the egress door. Exits like `eval run`. Needs a `--features
    /// judge` build.
    Replay {
        /// The eval config: its dataset (items need an `id` and an `input`), evaluators, judges
        /// and thresholds.
        #[arg(long, default_value = "eval.yaml")]
        config: PathBuf,
        /// The endpoint to replay on: a name from the config's `endpoints:`, or openai /
        /// anthropic.
        #[arg(
            long,
            conflicts_with = "base_url",
            required_unless_present = "base_url"
        )]
        endpoint: Option<String>,
        /// Or a server given directly, with or without a trailing /v1.
        #[arg(long)]
        base_url: Option<String>,
        /// The API `--base-url` speaks.
        #[arg(long, default_value = "openai-chat", value_parser = ["openai-chat", "anthropic-messages"])]
        api: String,
        /// The variable holding `--base-url`'s key (none: keyless).
        #[arg(long, requires = "base_url")]
        api_key_env: Option<String>,
        /// The model to send the prompts to.
        #[arg(long)]
        model: String,
        /// Directory for durable storage (the candidate run is stored here).
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
        /// Also write the candidate dataset (each item with the replay's answer) here, as JSONL.
        #[arg(long, value_name = "PATH")]
        out: Option<PathBuf>,
        /// Judge every candidate item again instead of serving cached judge scores.
        #[arg(long)]
        no_cache: bool,
        /// A price table laid over the built-in one, to price the replay's calls (a self-hosted
        /// model at its GPU rate: `evald cost gpu-rate` prints the entry).
        #[arg(long = "price-table", env = "EVALD_PRICE_TABLE")]
        price_table: Option<PathBuf>,
    },
    /// What evald sent over the network: the egress ledger, by destination.
    Egress {
        #[command(subcommand)]
        action: EgressCmd,
    },
    /// Monitors: SQL rules with a threshold, which `serve --monitors` evaluates.
    Monitor {
        #[command(subcommand)]
        action: MonitorCmd,
    },
    /// Latency percentiles (exact nearest-rank p50/p95/p99) and time-to-first-token over LLM
    /// spans, grouped by a dimension.
    Latency {
        /// Grouping dimension: model | provider | service.
        #[arg(long, default_value = "model")]
        by: String,
        /// Directory for durable storage (the spans to report over).
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
        /// Max groups to print.
        #[arg(long, default_value_t = 100)]
        limit: usize,
        /// Print JSON (the groups' rows, and the inference server's breakdown) instead of a table.
        #[arg(long)]
        json: bool,
        /// Also put each minute's calls, slowest p95 first, beside the inference servers' and
        /// GPUs' state in that minute (KV cache, requests running and waiting, GPU busy) from
        /// the metrics store. Up to --limit minutes.
        #[arg(long)]
        server_state: bool,
        /// With --server-state, how far back to look (`24h`, `90m`, `7d`).
        #[arg(long, default_value = "24h", value_parser = parse_retention)]
        since: Duration,
    },
    /// Seed a fresh data dir with demo data (a Claude Code session, a small RAG app's
    /// traces, eval scores), so `serve` has something to show.
    Demo {
        /// Where to write the demo store. Must be absent or empty.
        #[arg(long, default_value = "evald-demo")]
        data_dir: PathBuf,
    },
    /// Check a setup before starting it: the data dir, free disk, the ports, exposure without
    /// auth, the price table's age. Exits 1 when a check fails.
    Doctor {
        /// The data dir `serve` would use.
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
        /// The HTTP address `serve` would bind.
        #[arg(long, default_value = "127.0.0.1:4318", env = "EVALD_OTLP_HTTP_ADDR")]
        otlp_http: String,
        /// The gRPC address `serve` would bind (empty: disabled).
        #[arg(long, default_value = "127.0.0.1:4317", env = "EVALD_OTLP_GRPC_ADDR")]
        otlp_grpc: String,
        /// The price table `serve` would lay over the built-in one.
        #[arg(long = "price-table", env = "EVALD_PRICE_TABLE")]
        price_table: Option<PathBuf>,
        /// An eval config whose judge endpoints to probe as well (a `--features judge` build).
        #[arg(long = "judge-config")]
        judge_config: Option<PathBuf>,
    },
    /// Print the configuration that points a tool at this evald: `claude-code`, `codex`,
    /// `gemini-cli`, `otel-app` (any OpenTelemetry-instrumented app) or `collector` (an OTel
    /// Collector fan-out). With `--mcp`, set a coding agent (`claude-code`, `codex`,
    /// `gemini-cli`, `cursor`) up to use evald: its MCP server and the skill pack.
    Connect {
        /// The tool: claude-code | codex | gemini-cli | otel-app | collector; with --mcp,
        /// claude-code | codex | gemini-cli | cursor.
        tool: String,
        /// The HTTP address evald serves on (as given to `serve --otlp-http`).
        #[arg(long, default_value = "127.0.0.1:4318", env = "EVALD_OTLP_HTTP_ADDR")]
        otlp_http: String,
        /// The gRPC address evald serves on (as given to `serve --otlp-grpc`; empty: off).
        #[arg(long, default_value = "127.0.0.1:4317", env = "EVALD_OTLP_GRPC_ADDR")]
        otlp_grpc: String,
        /// The host the tool reaches evald on, when it is not this machine.
        #[arg(long)]
        host: Option<String>,
        /// Send over HTTP/protobuf (:4318) instead of gRPC (:4317).
        #[arg(long)]
        http: bool,
        /// Also send the tool's spans (Claude Code: its beta span tree of each turn; Codex and
        /// Gemini CLI: the spans of the calls their events already report).
        #[arg(long)]
        traces: bool,
        /// Add the bearer header, read from this environment variable (the token itself is
        /// never printed).
        #[arg(long, value_name = "ENV_VAR")]
        token_env: Option<String>,
        /// Claude Code and Gemini CLI: print a settings.json block instead of shell exports.
        #[arg(long)]
        settings_json: bool,
        /// Instead of telemetry, set the tool up to use evald: register evald's MCP server with
        /// it and install the skill pack (claude-code, codex, gemini-cli or cursor).
        #[arg(long)]
        mcp: bool,
        /// With --mcp: the project to set up (where the tool's project config and skills go).
        #[arg(long, default_value = ".", requires = "mcp")]
        dir: PathBuf,
        /// With --mcp: say what would be run and written, and change nothing.
        #[arg(long, requires = "mcp")]
        dry_run: bool,
    },
    /// A Model Context Protocol server on stdio, so a coding agent can query this store:
    /// SQL, traces, sessions, cost and latency reports, eval-run comparisons. Read-only unless
    /// `--allow-writes`. For a store a running `evald serve` holds, use its `POST /mcp`.
    Mcp {
        /// Directory for durable storage (the store to answer from).
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
        /// Expose the write tools of these scopes, comma-separated: `datasets`, `scores`,
        /// `monitors`, `evals`, `judge-calls` (as `serve --mcp-allow-writes`). Given bare,
        /// `scores`.
        #[arg(
            long,
            value_name = "SCOPES",
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "scores",
            value_parser = parse_mcp_access
        )]
        allow_writes: Option<evald::mcp::Access>,
        /// The directory `run_eval` may read eval configs and their datasets from (as `serve
        /// --mcp-eval-root`). Default: `--data-dir`.
        #[arg(long, value_name = "DIR")]
        eval_root: Option<PathBuf>,
    },
    /// Agent sessions, most recently active first: duration, traces, LLM and tool calls and
    /// their failures, cost and models.
    Sessions {
        /// Directory for durable storage (the spans to report over).
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
        /// Max sessions to print.
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Print JSON (the `GET /v1/sessions/{id}` shape, one object per session) instead of
        /// a table.
        #[arg(long)]
        json: bool,
    },
    /// Label a queue of spans, traces or sessions by hand, as one reviewer. The labels are
    /// human scores that `eval calibrate` reads where they are (docs/CONFIG.md § evald review).
    Review {
        /// The targets: a read-only query whose rows name a span_id, trace_id or session_id.
        /// Default: every trace evald did not write itself.
        #[arg(long)]
        sql: Option<String>,
        /// Keep N of the targets, the same N for every reviewer, in the same order.
        #[arg(long)]
        sample: Option<usize>,
        /// A score to label: `name=pass` (pass/fail) or `name=MIN..MAX` (a whole number).
        /// Repeatable, or comma-separated.
        #[arg(long = "rubric", required = true)]
        rubric: Vec<String>,
        /// Who is labelling; each label carries the name.
        #[arg(long, env = "EVALD_REVIEWER")]
        reviewer: String,
        /// Include the items this reviewer has already labelled, to change their labels.
        #[arg(long)]
        all: bool,
        /// Print the queue as JSON instead of labelling it.
        #[arg(long)]
        json: bool,
        /// Directory for durable storage (stop `serve` first, or use a copy).
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
    },
    /// Export stored scores in another shape.
    Scores {
        #[command(subcommand)]
        action: ScoresCmd,
    },
    /// Curate an eval dataset from captured spans (the production→eval loop).
    Dataset {
        #[command(subcommand)]
        action: DatasetCmd,
    },
    /// Run a declarative eval SUITE (promptfoo-style): many eval cases, one suite pass-gate.
    Suite {
        #[command(subcommand)]
        action: SuiteCmd,
    },
    /// Run a read-only SQL query over the stored spans, scores and metrics (DataFusion).
    Query {
        /// The SQL to run. Tables: `spans` (hot ∪ cold, deduped), `scores`, `span_links` and
        /// `metrics` (the metrics store's closed minutes).
        #[arg(required_unless_present = "saved", conflicts_with = "saved")]
        sql: Option<String>,
        /// Directory for durable storage (the blocks + score store to query).
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
        /// Max rows to print.
        #[arg(long, default_value_t = 1_000)]
        limit: usize,
        /// Run the saved query of this name (`<data-dir>/queries/<name>.sql`) instead.
        #[arg(long, value_name = "NAME")]
        saved: Option<String>,
        /// Once the query has run, save it under this name, replacing one of that name. The
        /// console's SQL view lists it.
        #[arg(long, value_name = "NAME", conflicts_with = "saved")]
        save: Option<String>,
    },
    /// List the saved queries (`<data-dir>/queries/`), or delete one. Needs no lock on the
    /// store, so it runs beside `serve`. `evald query --save` and the console's SQL view save
    /// them; `evald query --saved` runs one.
    Queries {
        /// The data directory the queries are kept in.
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
        /// Delete the saved query of this name.
        #[arg(long, value_name = "NAME")]
        delete: Option<String>,
        /// Print the list as JSON, with each query's SQL.
        #[arg(long)]
        json: bool,
    },
    /// Reclaim disk by dropping whole time-partitioned Parquet blocks older than a retention
    /// window. Index entry + file are unlinked (`O(unlink)`, space-reclaiming — no row-by-row
    /// DELETE, no vacuum); the hot tier is never touched.
    Retention {
        /// Drop blocks whose spans ALL predate `now − <window>`. Suffixes: `d` days, `h` hours,
        /// `m` minutes, `s` seconds; a bare number is seconds. E.g. `30d`, `72h`, `90m`.
        #[arg(long, value_parser = parse_retention)]
        older_than: Duration,
        /// Directory for durable storage (the blocks to sweep).
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
        /// Preview only: report what WOULD be reclaimed without deleting anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Merge cold Parquet blocks (cold-to-cold compaction): collapse every hour partition
    /// holding more than one block, then every fully-past UTC day. Bounds the block count a
    /// query has to open, which is what keeps a long-lived store queryable. Safe to run
    /// while nothing else has the data-dir open; the server does the same work on its
    /// compaction tick.
    Compact {
        /// Directory for durable storage (the blocks to merge).
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
        /// Preview only: report what WOULD be merged without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// A merged block never exceeds this many spans.
        #[arg(long, default_value_t = 1_000_000, env = "EVALD_COLD_MERGE_MAX_SPANS")]
        max_spans: usize,
        /// Also collapse fully-past UTC days into day blocks.
        #[arg(long, default_value_t = true, action = ArgAction::Set, env = "EVALD_COLD_MERGE_DAYS")]
        days: bool,
    },
    /// Report (and, by default, apply) what this build needs to do to a data-dir written by
    /// an older evald: stamp the on-disk format marker. Exits non-zero if the directory was
    /// written by a NEWER format than this build understands — see `docs/FORMAT.md`.
    Migrate {
        /// Directory for durable storage to inspect.
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
        /// Report what would change without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// The upgrade preflight: can this evald take over the data-dir (its on-disk format,
        /// whether a running evald holds it, free space)? Writes nothing; exits 1 when it
        /// cannot. Run the new binary's `migrate --check` before switching to it.
        #[arg(long, conflicts_with = "dry_run")]
        check: bool,
    },
    /// Take a cold backup of the data directory: every file, with a SHA-256 manifest
    /// (`evald-backup.json`). Refuses a store a running evald holds (back that up with a volume
    /// snapshot), and holds the store while it copies.
    Backup {
        /// The store to back up.
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
        /// Where the backup is written: a new or empty directory.
        #[arg(long)]
        to: PathBuf,
    },
    /// Export the cold tier as date-partitioned Parquet (`spans/dt=YYYY-MM-DD/`) for a
    /// warehouse's external tables. Incremental: a manifest at the target records what is
    /// exported. Reads only the block files, so it runs beside a running evald.
    Export {
        /// The store to export.
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
        /// Where: `file:///path`, or, with the `objstore` feature, `s3://bucket/prefix` or
        /// `gs://bucket/prefix` (credentials from the environment). A bucket's requests are
        /// recorded in the store's egress ledger, so it is exported from a store no evald holds;
        /// beside a running server, use `serve --export-to`.
        #[arg(long)]
        to: String,
        /// A block is exported once it has been stable this long.
        #[arg(long, default_value_t = 10)]
        grace_secs: u64,
        /// Print what the run did as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Restore a backup `evald backup` took: checks every file against its manifest, writes into
    /// a new or empty data directory, then opens it (recovery runs) and says what it holds.
    Restore {
        /// The backup: the directory `evald backup --to` wrote.
        #[arg(long)]
        from: PathBuf,
        /// Where the store is restored: a new or empty directory.
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
    },
    /// Print the evald version.
    Version,
}

/// Parse `--mcp-allow-writes` / `--allow-writes` (a list of write scopes).
fn parse_mcp_access(s: &str) -> Result<evald::mcp::Access, String> {
    evald::mcp::Access::parse(s).map_err(|e| e.to_string())
}

/// Parse `--logs` (`genai` / `all` / `off`).
fn parse_logs_policy(s: &str) -> Result<evald::logs::LogsPolicy, String> {
    s.parse()
}

/// `--metrics-retention`: a window, or `off`.
#[derive(Debug, Clone, Copy)]
struct MetricsRetention(Option<Duration>);

/// Parse `--metrics-retention`: `off`, or a non-zero retention window.
fn parse_metrics_retention(s: &str) -> Result<MetricsRetention, String> {
    if s.trim().eq_ignore_ascii_case("off") {
        return Ok(MetricsRetention(None));
    }
    let window = parse_retention(s)?;
    if window.is_zero() {
        return Err(format!(
            "--metrics-retention {s:?} would remove every metric block as its minute closes; \
             give a window such as 30d, or `off` to keep them"
        ));
    }
    Ok(MetricsRetention(Some(window)))
}

/// Parse a retention window (`30d` / `72h` / `90m` / `3600s`, or a bare number = seconds) into a
/// [`Duration`]. Rejects empty / non-numeric / overflowing values with a clear message.
fn parse_retention(s: &str) -> Result<Duration, String> {
    let s = s.trim();
    let (num, unit_secs): (&str, u64) = match s.chars().last() {
        Some('d') => (&s[..s.len() - 1], 86_400),
        Some('h') => (&s[..s.len() - 1], 3_600),
        Some('m') => (&s[..s.len() - 1], 60),
        Some('s') => (&s[..s.len() - 1], 1),
        _ => (s, 1),
    };
    let value: u64 = num
        .trim()
        .parse()
        .map_err(|_| format!("invalid retention window {s:?} (use e.g. 30d, 72h, 90m, 3600s)"))?;
    value
        .checked_mul(unit_secs)
        .map(Duration::from_secs)
        .ok_or_else(|| format!("retention window {s:?} is too large"))
}

#[derive(Subcommand)]
enum SuiteCmd {
    /// Run a suite YAML (cases + suite-level pass gate); exits non-zero if the suite fails (CI gate).
    Run {
        /// Path to the suite config (cases[] + min_pass_rate / repeat / min_pass).
        #[arg(long, default_value = "suite.yaml")]
        config: PathBuf,
        /// Also write a JUnit XML report here (written even when the suite fails, so CI test
        /// tabs can show which case failed; the exit code is unchanged).
        #[arg(long, value_name = "PATH")]
        junit: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ScoresCmd {
    /// Print stored scores as `gen_ai.evaluation.result` events, one JSON object per line
    /// (oldest first). Only scores that belong to a span or trace are exported; run aggregates
    /// and session scores have no operation to attach an event to. Takes the data-dir lock, so
    /// it cannot run against a live `serve` on the same directory.
    Export {
        /// Output shape. Only `gen_ai-event` today.
        #[arg(long, default_value = "gen_ai-event")]
        format: String,
        /// Only scores with this name.
        #[arg(long)]
        name: Option<String>,
        /// Export at most this many (the newest).
        #[arg(long, default_value_t = 10_000)]
        limit: usize,
        /// Directory for durable storage (the scores are read from here).
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
    },
}

#[derive(Subcommand)]
enum DatasetCmd {
    /// Select stored spans into a JSONL dataset compatible with `eval run` (only spans that carry a
    /// captured `output.value` become rows; provenance span/trace ids + metadata are attached).
    FromSpans {
        /// Directory for durable storage (the spans to curate).
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
        /// Only curate spans of this trace (default: all recent spans).
        #[arg(long)]
        trace_id: Option<String>,
        /// Only curate spans of this model.
        #[arg(long)]
        model: Option<String>,
        /// Max spans to scan, most-recent-first.
        #[arg(long, default_value_t = 1_000)]
        limit: usize,
        /// Output JSONL path (writes to stdout when omitted).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Label each row's `metadata.language` with the language its prompt is in (an
        /// embedded detector; Malay and Indonesian are both `ms`), so runs report by language.
        #[arg(long)]
        detect_language: bool,
        /// Add to the dataset at --out instead of starting it over.
        #[arg(long, requires = "out")]
        append: bool,
        /// Leave out an item whose input and expected output the dataset already holds (an
        /// item naming a session: that session).
        #[arg(long)]
        dedupe: bool,
    },
    /// Write the rows of a read-only SQL query over `spans` and `scores` as dataset items, each
    /// with its trace and span ids. Columns map to fields by name (`input`/`input_value`,
    /// `output`/`output_value`, `expected`, `id`, `context`, `trace_id`, `span_id`) or by
    /// --map; every other column goes into the item's `metadata`. Writes a manifest beside the
    /// dataset (`<name>.manifest.json`) with each item's content hash and the query.
    FromSql {
        /// The query, e.g. "SELECT trace_id, span_id, input_value, output_value FROM spans
        /// WHERE model = 'gpt-4o' AND status_code = 2".
        sql: String,
        /// Directory for durable storage (the spans to query).
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
        /// field=column, comma-separated or repeated: id, input, output, expected, context,
        /// trace_id, span_id, or metadata.<key>.
        #[arg(long, value_delimiter = ',')]
        map: Vec<String>,
        /// The dataset to write (JSONL). It must not exist, unless --append or --replace.
        #[arg(long)]
        out: PathBuf,
        /// Add to the dataset at --out.
        #[arg(long, conflicts_with = "replace")]
        append: bool,
        /// Start the dataset at --out over.
        #[arg(long)]
        replace: bool,
        /// Leave out an item whose input and expected output the dataset already holds, or an
        /// earlier row of this query did (an item naming a session: that session).
        #[arg(long)]
        dedupe: bool,
        /// Most rows the query may return; more is an error, not a dataset cut short.
        #[arg(long, default_value_t = 10_000)]
        limit: usize,
    },
    /// What changed between two versions of a dataset: items added, removed and changed, by
    /// key (`id`, else `span_id`, else `trace_id`, else content). Exits 1 when they differ.
    Diff {
        /// The older version (JSONL).
        a: PathBuf,
        /// The newer version (JSONL).
        b: PathBuf,
        /// Print the diff as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Write (or refresh) the manifest beside a dataset: its hash and each item's key and
    /// content hash. Prints the dataset hash.
    Manifest {
        /// The dataset (JSONL).
        dataset: PathBuf,
        /// Change nothing; exit 1 when the manifest is missing or no longer matches the items
        /// (a dataset edited by hand).
        #[arg(long)]
        check: bool,
    },
}

#[derive(Subcommand)]
enum JudgeCmd {
    /// Probe an endpoint: reachable, the model listed, structured output, three identical judge
    /// calls (repeatable?), latency, usage reported. Exits 1 when an endpoint cannot judge.
    /// Needs a `--features judge` build.
    Probe {
        /// An eval config: probe each endpoint its judges call, with that judge's model.
        #[arg(long, conflicts_with = "base_url")]
        config: Option<PathBuf>,
        /// Only this endpoint (a name from the config's `endpoints:`, or anthropic / openai).
        #[arg(long, requires = "config")]
        endpoint: Option<String>,
        /// Or probe a server directly, with or without a trailing /v1.
        #[arg(long, requires = "model")]
        base_url: Option<String>,
        /// The API `--base-url` speaks.
        #[arg(long, default_value = "openai-chat", value_parser = ["openai-chat", "anthropic-messages"])]
        api: String,
        /// The model to probe `--base-url` with.
        #[arg(long)]
        model: Option<String>,
        /// The variable holding `--base-url`'s key (none: keyless).
        #[arg(long)]
        api_key_env: Option<String>,
    },
}

#[derive(Subcommand)]
enum EgressCmd {
    /// Every host evald called (and every call its egress door refused) in a window, with its
    /// address, the endpoint's jurisdiction label, purpose, calls and bytes each way.
    Report {
        /// The window, ending now: `30d`, `24h`, `90m`, or seconds.
        #[arg(long, default_value = "30d", value_parser = parse_retention)]
        since: Duration,
        /// Directory for durable storage (the ledger is part of the store).
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
        /// Print JSON (one row per destination) instead of a table.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum MonitorCmd {
    /// Replay a monitors file over stored history: when each rule would have fired, the values
    /// it saw, and whether its query matched anything at all. Nothing is sent.
    Test {
        /// The monitors file `serve --monitors` reads.
        rules: PathBuf,
        /// The history to replay, ending now: `30d`, `24h`, `90m`, or seconds.
        #[arg(long, default_value = "30d", value_parser = parse_retention)]
        since: Duration,
        /// Evaluate every STEP instead of each rule's `every` (a coarser replay of a long range).
        #[arg(long, value_parser = parse_retention)]
        step: Option<Duration>,
        /// Directory for durable storage.
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
        /// Print JSON: every episode of every rule.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum CostCmd {
    /// A per-token rate for a model you serve yourself: what its GPUs cost over a window, spread
    /// over the tokens your own traffic used in it (the stored model calls). Prints the
    /// price-table overlay entry to paste.
    GpuRate {
        /// What one GPU costs per hour, in USD (rented, or your amortised figure).
        #[arg(long)]
        gpu_hour_usd: f64,
        /// GPUs serving these models.
        #[arg(long, default_value_t = 1)]
        gpus: u32,
        /// The model(s) those GPUs serve, as the calls name them (repeatable).
        #[arg(long = "model", value_name = "MODEL", required = true)]
        models: Vec<String>,
        /// The window: `7d`, `24h`, `90m`, or seconds.
        #[arg(long, default_value = "7d", value_parser = parse_retention)]
        since: Duration,
        /// How many input tokens' worth of GPU time one output token costs (decode is slower
        /// than prefill per token). 1 gives one blended rate.
        #[arg(long, default_value_t = 1.0)]
        output_ratio: f64,
        /// Spread the bill over the models by the GPUs' measured busy time (DCGM's metrics, in
        /// the metrics store), not by their tokens: each model's cost, summing to the bill, and
        /// its own rate.
        #[arg(long)]
        measured: bool,
        /// Directory for durable storage (the model calls to count).
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
    },
    /// The language tax: tokens per character of model answers, by the language they are in
    /// and the model, from the stored calls. What each tokenizer charges for Malay, Thai or
    /// Tamil before you choose a model.
    LanguageTax {
        /// The window: `30d`, `24h`, `90m`, or seconds.
        #[arg(long, default_value = "30d", value_parser = parse_retention)]
        since: Duration,
        /// Only these models (repeatable; default every model call).
        #[arg(long = "model", value_name = "MODEL")]
        models: Vec<String>,
        /// The most recent answers to read.
        #[arg(long, default_value_t = 20_000)]
        limit: usize,
        /// Directory for durable storage (the model calls to read).
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
    },
}

#[derive(Subcommand)]
enum EvalCmd {
    /// Start an eval from stored traces: writes `dataset.jsonl` (with its manifest) and an
    /// `eval.yaml` that names the config's JSON Schema, into --dir. Refuses to overwrite either.
    #[command(group(clap::ArgGroup::new("from").required(true).args(["from_sql", "from_spans"])))]
    Init {
        /// The directory to write `eval.yaml` and `dataset.jsonl` into.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
        /// The eval's name (default: the directory's name).
        #[arg(long)]
        name: Option<String>,
        /// Make the dataset from this read-only SQL query, as `dataset from-sql` does.
        #[arg(long, value_name = "SQL")]
        from_sql: Option<String>,
        /// Make the dataset from stored spans with a captured output, as `dataset from-spans`.
        #[arg(long)]
        from_spans: bool,
        /// With --from-sql: field=column, as `dataset from-sql --map`.
        #[arg(long, value_delimiter = ',', requires = "from_sql")]
        map: Vec<String>,
        /// With --from-spans: only this trace's spans.
        #[arg(long, requires = "from_spans")]
        trace_id: Option<String>,
        /// With --from-spans: only this model's spans.
        #[arg(long, requires = "from_spans")]
        model: Option<String>,
        /// Most rows (--from-sql) or spans (--from-spans) to read.
        #[arg(long, default_value_t = 1_000)]
        limit: usize,
        /// Leave out an item whose input and expected output an earlier one already has.
        #[arg(long)]
        dedupe: bool,
        /// Directory for durable storage (the traces to start from).
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
    },
    /// Run an eval from a YAML config (exit-nonzero on a threshold regression — CI).
    Run {
        /// Path to the eval config (dataset + evaluators[] + thresholds).
        #[arg(long, default_value = "eval.yaml")]
        config: PathBuf,
        /// Directory for durable storage (scores are persisted here).
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
        /// Preview the judge token usage + cost for this config WITHOUT calling any provider
        /// (no scoring, no network) — then exit. Tier-1 scorers are zero-cost.
        #[arg(long)]
        estimate: bool,
        /// Also write a JUnit XML report here, one test case per evaluator (written even when a
        /// threshold fails or the run errors; the exit code is unchanged).
        #[arg(long, value_name = "PATH")]
        junit: Option<PathBuf>,
        /// Judge every item again instead of serving cached judge scores: a repeat run, for
        /// `eval calibrate --runs` to measure the judge's stability over.
        #[arg(long)]
        no_cache: bool,
        /// Also write the run as a versioned JSON report here (`evald.report/v1`,
        /// docs/schemas/report-v1.schema.json), for a pipeline to read. Written even when the
        /// run fails or errors; the exit code is unchanged.
        #[arg(long, value_name = "PATH")]
        report_json: Option<PathBuf>,
        /// Also write the same report as Markdown here: the body of a pull-request comment or a
        /// job summary. Written even when the run fails or errors; the exit code is unchanged.
        #[arg(long, value_name = "PATH")]
        report_markdown: Option<PathBuf>,
        /// The most judge calls this run may make (over the config's `budget.max_calls`). A run
        /// that reaches it stops, writes a stop record, and exits 2; --resume continues it.
        #[arg(long, value_name = "N")]
        max_calls: Option<u64>,
        /// The most this run's judge calls may cost, in USD, priced by evald's price table
        /// (over the config's `budget.max_cost_usd`). No call is sent whose estimate would pass
        /// it.
        #[arg(long, value_name = "USD")]
        max_cost_usd: Option<f64>,
        /// Continue this run, which its budget stopped or a failed judge call ended: the items
        /// it scored are restored, and only the rest are called. It keeps the budget it stopped
        /// under, counting on from what it spent; --max-calls and --max-cost-usd replace a
        /// limit (the config's `budget:` is read for a new run only).
        #[arg(long, value_name = "RUN_ID", conflicts_with_all = ["no_cache", "estimate"])]
        resume: Option<String>,
        /// A model price table laid over the built-in one (as `evald cost --price-table`): what
        /// the budget and --estimate price judge calls by.
        #[arg(long = "price-table", env = "EVALD_PRICE_TABLE", value_name = "PATH")]
        price_table: Option<PathBuf>,
    },
    /// Diff two runs' aggregate scores by evaluator (mean delta + regression gate).
    Compare {
        /// Baseline run id (run A), or `previous`: the newest run of the same eval stored
        /// before run B (what a CI job that keeps its data directory compares against). With
        /// `--by`, the facet's baseline value instead (`1.4.0`).
        run_a: String,
        /// Candidate run id (run B) — the diff is `B - A` per evaluator. With `--by`, the
        /// facet's candidate value (`1.5.0`).
        run_b: String,
        /// Compare production traffic instead of two eval runs: the scores stored on spans,
        /// traces and sessions (online evals, human labels, the API) whose facet is A against
        /// those whose facet is B. version (the app's `service.version`) | prompt_version |
        /// attr:<key>. Each evaluator is tested with Welch's test.
        #[arg(long, value_name = "FACET", conflicts_with_all = ["non_inferior", "same_dataset"])]
        by: Option<String>,
        /// Directory for durable storage (the runs' scores are read from here).
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
        /// Exit non-zero if any shared evaluator regressed beyond `--tolerance` (CI gate).
        #[arg(long)]
        fail_on_regression: bool,
        /// How far an evaluator may drop (B below A) before it counts as a regression.
        #[arg(long, default_value_t = 0.0, value_parser = parse_tolerance)]
        tolerance: f64,
        /// Gate only on *statistically significant* regressions (a paired t-test when both runs
        /// scored the same items, by item id, else Welch's): a drop beyond
        /// `--tolerance` fails the build only when the `(1 - --alpha)` confidence interval
        /// proves it is more than sampling noise. Without this, `--fail-on-regression` gates
        /// on the raw delta. Always prints the p-value + CI when the runs carry stats.
        #[arg(long)]
        significance: bool,
        /// Significance level for `--significance` and the reported CI (e.g. 0.05 → 95% CI).
        #[arg(long, default_value_t = 0.05, value_parser = parse_alpha)]
        alpha: f64,
        /// Also write a JUnit XML report here, one test case per evaluator delta (a case fails
        /// exactly when the gate fails; written even then, and the exit code is unchanged).
        #[arg(long, value_name = "PATH")]
        junit: Option<PathBuf>,
        /// Gate on non-inferiority: exit non-zero unless every shared evaluator is shown, by a
        /// one-sided paired test at `--alpha`, no worse in run B than in run A by more than
        /// `--margin`. An inconclusive result fails. Reported per slice too (item metadata).
        #[arg(long, requires = "margin")]
        non_inferior: bool,
        /// The largest drop (B below A, on the evaluator's own scale) you accept as "no worse".
        /// Required with --non-inferior, never defaulted: it is your decision, not evald's.
        #[arg(long, requires = "non_inferior", value_parser = parse_margin)]
        margin: Option<f64>,
        /// Price both runs' replays at this table's rates (over the built-in one), from their
        /// recorded tokens: a self-hosted model at its GPU rate.
        #[arg(long = "price-table", env = "EVALD_PRICE_TABLE")]
        price_table: Option<PathBuf>,
        /// Also write the comparison as a versioned JSON report here (`evald.report/v1`):
        /// every delta, test, verdict and gate. Written even when the gate fails or the
        /// comparison errors; the exit code is unchanged.
        #[arg(long, value_name = "PATH")]
        report_json: Option<PathBuf>,
        /// Also write the same report as Markdown here: the body of a pull-request comment or a
        /// job summary. Written even when the gate fails or the comparison errors.
        #[arg(long, value_name = "PATH")]
        report_markdown: Option<PathBuf>,
        /// Print the comparison as JSON (the `--report-json` document) instead of a table. The
        /// exit code is unchanged, and why a gate fails goes to stderr.
        #[arg(long)]
        json: bool,
        /// Fail when the runs were scored on different test cases (each item's key, input,
        /// expected output and context, as their manifests recorded them). Without it, a
        /// difference is a warning.
        #[arg(long)]
        same_dataset: bool,
    },
    /// Calibrate an LLM-as-judge against human annotations on the same spans (bias + agreement).
    Calibrate {
        /// Judge score name to calibrate (e.g. `judge_g_eval`) — paired with human annotations
        /// on the same span/trace.
        #[arg(long)]
        judge: String,
        /// Only pair against human annotations with this name (default: any human score).
        #[arg(long)]
        human: Option<String>,
        /// Directory for durable storage (the scores are read from here).
        #[arg(long, default_value = "evald-data", env = "EVALD_DATA_DIR")]
        data_dir: PathBuf,
        /// Significance level for the reported confidence interval on the bias (e.g. 0.05 → 95%).
        #[arg(long, default_value_t = 0.05, value_parser = parse_alpha)]
        alpha: f64,
        /// How far (in score units) the judge may drift from the human before it is flagged for
        /// recalibration (MAE, or a significant bias, beyond this).
        #[arg(long, default_value_t = 0.2, value_parser = parse_tolerance)]
        threshold: f64,
        /// Exit non-zero when the judge needs recalibration (CI gate against judge drift).
        #[arg(long)]
        fail_on_divergence: bool,
        /// The pass/fail line for the agreement (Cohen's kappa) and stability figures: a score
        /// at or above it passes, for the judge and the human alike.
        #[arg(long, default_value_t = 0.5, value_parser = parse_unit)]
        pass_threshold: f64,
        /// Repeat runs of this judge on the same items (`eval run --no-cache`), comma-separated:
        /// report how stable its scores and verdicts were across them.
        #[arg(long, value_delimiter = ',', num_args = 1..)]
        runs: Vec<String>,
    },
}

/// Parse a score in `[0, 1]`.
/// Open the store at `data_dir` embedded, with no background compactor, for a one-shot command.
fn open_store_for_read(data_dir: &std::path::Path) -> anyhow::Result<evald::Store> {
    evald::Store::open(
        data_dir,
        StoreConfig {
            compact_interval: None,
            ..StoreConfig::default()
        },
    )
    .map_err(|e| anyhow::anyhow!("opening store at {}: {e}", data_dir.display()))
}

fn parse_unit(s: &str) -> Result<f64, String> {
    let v: f64 = s.parse().map_err(|_| format!("`{s}` is not a number"))?;
    if !(0.0..=1.0).contains(&v) {
        return Err(format!("must be between 0 and 1 (got {s:?})"));
    }
    Ok(v)
}

/// Parse `--tolerance`, rejecting negative / non-finite values. A negative tolerance would
/// invert the regression check (`delta < -tolerance`) and flag small *improvements* as
/// regressions, so we fail fast with a clear message instead.
fn parse_tolerance(s: &str) -> Result<f64, String> {
    let v: f64 = s.parse().map_err(|_| format!("`{s}` is not a number"))?;
    if !v.is_finite() || v < 0.0 {
        return Err(format!(
            "--tolerance must be a finite value >= 0.0 (got {s:?})"
        ));
    }
    Ok(v)
}

/// Parse `--margin`, the non-inferiority margin: a positive, finite drop.
fn parse_margin(s: &str) -> Result<f64, String> {
    let v: f64 = s.parse().map_err(|_| format!("`{s}` is not a number"))?;
    if !v.is_finite() || v <= 0.0 {
        return Err(format!("--margin must be a finite value > 0 (got {s:?})"));
    }
    Ok(v)
}

/// Parse `--alpha`, the significance level. Must be strictly in (0, 1) — `0` or `1` would make
/// the confidence interval degenerate and the gate meaningless.
fn parse_alpha(s: &str) -> Result<f64, String> {
    let v: f64 = s.parse().map_err(|_| format!("`{s}` is not a number"))?;
    if !v.is_finite() || v <= 0.0 || v >= 1.0 {
        return Err(format!(
            "--alpha must be in the open interval (0, 1) (got {s:?})"
        ));
    }
    Ok(v)
}

/// Exit codes are part of the CLI's contract, because CI reads them: `0` success, `1` a gate
/// failed (a threshold missed, a regression, a failed suite: the commands that gate call
/// `std::process::exit(1)` themselves), `2` evald could not do what was asked (bad
/// configuration, an unreadable file, a store it cannot open). clap's own usage errors are
/// already `2`. Before 0.4.0 both of the last two were `1`, so a CI step could not tell a
/// regression from a typo.
fn main() -> std::process::ExitCode {
    unset_empty_evald_vars();
    // What `#[tokio::main]` builds, built here so the environment is settled first.
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("Error: could not start the async runtime: {e}");
            return std::process::ExitCode::from(2);
        }
    };
    match runtime.block_on(run()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            // The same rendering `fn main() -> anyhow::Result<()>` gave (the error chain, and a
            // backtrace when `RUST_BACKTRACE` asks for one).
            eprintln!("Error: {e:?}");
            std::process::ExitCode::from(2)
        }
    }
}

/// An `EVALD_*` variable set to the empty string counts as unset. Compose files, Kubernetes
/// manifests and systemd units routinely pass optional settings through as `${VAR:-}`, and clap
/// would otherwise parse `""` as the value: `EVALD_RETENTION=` stopped `serve` with "invalid
/// retention window", which in a container is a restart loop. `EVALD_AUTH_TOKEN` was already
/// read this way (empty ⇒ auth off).
///
/// Runs first in `main`, before the runtime exists, so no other thread can be reading the
/// environment while it changes.
fn unset_empty_evald_vars() {
    let empty: Vec<std::ffi::OsString> = std::env::vars_os()
        .filter(|(k, v)| k.to_string_lossy().starts_with("EVALD_") && v.is_empty())
        .map(|(k, _)| k)
        .collect();
    for k in empty {
        std::env::remove_var(k);
    }
}

async fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    evald::egress::configure(evald::egress::Policy::new(cli.offline, &cli.egress_allow)?);
    match cli.cmd {
        Cmd::Serve {
            otlp_http,
            otlp_grpc,
            data_dir,
            seal_threshold,
            compact_interval_secs,
            cold_merge_threshold,
            cold_merge_max_spans,
            cold_merge_days,
            cold_merge_day_quiet_secs,
            cold_merge_grace_secs,
            max_hot_spans,
            blob_offload_bytes,
            auth_token,
            auth_token_file,
            retention,
            retention_interval_secs,
            disk_min_free,
            disk_warn_free,
            disk_check_interval_secs,
            redact,
            redact_action,
            redact_custom,
            rollup,
            price_table,
            no_usage_metrics,
            metrics_model_cap,
            logs,
            metrics_allow,
            metrics_max_streams,
            metrics_max_sources,
            metrics_retention,
            mcp_allow_writes,
            mcp_eval_root,
            online_eval,
            monitors,
            export_to,
            export_every,
            export_grace_secs,
        } => {
            evald::init_tracing();
            // A bad target, or a bucket in a build without `objstore`, stops the server here
            // rather than at its first run.
            let export = export_to
                .map(|to| -> anyhow::Result<evald::export::Job> {
                    Ok(evald::export::Job {
                        target: evald::export::Target::parse(&to)?,
                        to,
                        every: std::time::Duration::from_secs(export_every),
                        grace: std::time::Duration::from_secs(export_grace_secs),
                    })
                })
                .transpose()?;
            // A bucket's credentials and endpoint too: a server that could never export says
            // so now, not in a log line at every interval.
            #[cfg(feature = "objstore")]
            if let Some(evald::export::Job {
                target: evald::export::Target::Remote(remote),
                ..
            }) = &export
            {
                evald::objstore::check(remote)?;
            }
            // `EVALD_AUTH_TOKEN` is read HERE, not via a clap `env` fallback, so it UNIONS with
            // any `--auth-token` flags and `--auth-token-file` (clap would instead let a single
            // `--auth-token` *replace* the env value, silently dropping it — breaking rotation —
            // and would turn an empty `EVALD_AUTH_TOKEN=` placeholder into a bogus token). It is
            // a comma-separated list; unset or empty contributes nothing.
            let mut auth_tokens = auth_token;
            if let Ok(env_tokens) = std::env::var("EVALD_AUTH_TOKEN") {
                auth_tokens.extend(env_tokens.split(',').map(str::to_string));
            }
            // Assemble the bearer-token gate before binding: a bad token config (too short,
            // non-ASCII, an unreadable file, or auth-requested-but-empty) fails here with a clear
            // message instead of after the listener is up. Nothing configured → auth disabled.
            let auth = evald::Auth::from_sources(&auth_tokens, auth_token_file.as_deref())
                .map_err(|e| anyhow::anyhow!("auth configuration error: {e}"))?;
            let addr: SocketAddr = otlp_http
                .parse()
                .map_err(|e| anyhow::anyhow!("invalid --otlp-http address {otlp_http:?}: {e}"))?;
            // Empty --otlp-grpc disables the gRPC listener (HTTP-only).
            let grpc_addr: Option<SocketAddr> = match otlp_grpc.trim() {
                "" => None,
                s => Some(
                    s.parse()
                        .map_err(|e| anyhow::anyhow!("invalid --otlp-grpc address {s:?}: {e}"))?,
                ),
            };
            // Compiled up front: a malformed class, action or custom regex must stop the
            // process here, not be discovered as "redaction silently did nothing" later.
            let redactor = evald::redact::Redactor::build(&redact, &redact_custom, &redact_action)
                .map_err(|e| anyhow::anyhow!("redaction config: {e}"))?;
            if let Some(r) = &redactor {
                tracing::info!(
                    rules = ?r.labels(),
                    "redaction ARMED — matched values are rewritten before the WAL, irreversibly"
                );
            }
            let rollup = evald::rollup::RollupConfig::parse(&rollup)
                .map_err(|e| anyhow::anyhow!("rollup config: {e}"))?;
            // A price table that does not parse stops the process here, like the other configs.
            evald::price::install(price_table.as_deref())
                .map_err(|e| anyhow::anyhow!("price table: {e:#}"))?;
            if let Some(w) = metrics_retention
                .0
                .filter(|w| *w < Duration::from_secs(3600))
            {
                tracing::warn!(
                    window_secs = w.as_secs(),
                    "--metrics-retention is under an hour: metric blocks are removed within that \
                     long of their minute closing. A bare number is seconds; for days, write e.g. 30d"
                );
            }
            let config = StoreConfig {
                seal_threshold_spans: seal_threshold,
                compact_interval: (compact_interval_secs > 0)
                    .then(|| Duration::from_secs(compact_interval_secs)),
                max_hot_spans,
                blob_offload_bytes,
                retention,
                retention_interval: Duration::from_secs(retention_interval_secs.max(1)),
                disk_min_free_bytes: disk_min_free,
                disk_warn_free_bytes: disk_warn_free,
                disk_check_interval: (disk_check_interval_secs > 0)
                    .then(|| Duration::from_secs(disk_check_interval_secs)),
                redactor,
                rollup,
                usage: evald::usage::UsageConfig {
                    enabled: !no_usage_metrics,
                    model_cap: metrics_model_cap,
                },
                logs,
                metrics: (metrics_max_streams > 0).then(|| evald::mstore::MetricsConfig {
                    allow: evald::mstore::Allowlist::new(&metrics_allow),
                    max_streams_per_source: metrics_max_streams,
                    max_sources: metrics_max_sources.max(1),
                    retention: metrics_retention.0,
                    merge_grace: Duration::from_secs(cold_merge_grace_secs),
                    ..evald::mstore::MetricsConfig::default()
                }),
                merge: evald::store::MergePolicy {
                    hour_threshold: cold_merge_threshold,
                    max_spans_per_block: cold_merge_max_spans,
                    day_merge: cold_merge_days,
                    day_quiet: Duration::from_secs(cold_merge_day_quiet_secs),
                    unlink_grace: Duration::from_secs(cold_merge_grace_secs),
                },
                ..StoreConfig::default()
            };
            // A floor at or above the warning makes the warning unreachable — the operator
            // would get the hard stop with no prior signal, which is the opposite of what
            // they configured. Refuse at startup rather than silently misbehave.
            //
            // Only while the guardrail is actually running, though: `--disk-check-interval-secs
            // 0` turns the probe off, and then neither threshold is ever read. Refusing to boot
            // over two inert numbers would invent an outage in exactly the configuration that
            // asked for no guardrail at all — a chart or unit file that sets the thresholds from
            // one template and disables the probe separately is a normal way to reach it. Say it
            // once, at WARN, so the misconfiguration is not silent if the probe is turned back on.
            if disk_warn_free != 0 && disk_min_free != 0 && disk_warn_free <= disk_min_free {
                if disk_check_interval_secs > 0 {
                    anyhow::bail!(
                        "--disk-warn-free ({}) must be greater than --disk-min-free ({}) — \
                         otherwise the warning can never fire before the floor",
                        evald::disk::human_bytes(disk_warn_free),
                        evald::disk::human_bytes(disk_min_free)
                    );
                }
                tracing::warn!(
                    warn_free = %evald::disk::human_bytes(disk_warn_free),
                    min_free = %evald::disk::human_bytes(disk_min_free),
                    "--disk-warn-free is not above --disk-min-free; harmless while \
                     --disk-check-interval-secs is 0, but the warning could never fire if the \
                     disk guardrail were enabled"
                );
            }
            let mcp = evald::mcp::Grant {
                access: mcp_allow_writes.unwrap_or_default(),
                eval_root: mcp_eval_root,
            };
            evald::ingest::serve(
                addr,
                grpc_addr,
                data_dir,
                config,
                auth,
                mcp,
                evald::ingest::Watch {
                    online_eval,
                    monitors,
                    export,
                },
            )
            .await?;
        }
        Cmd::Eval { action } => match action {
            EvalCmd::Run {
                config,
                data_dir,
                estimate,
                junit,
                no_cache,
                report_json,
                report_markdown,
                max_calls,
                max_cost_usd,
                resume,
                price_table,
            } => {
                evald::init_tracing();
                if price_table.is_some() {
                    evald::price::install(price_table.as_deref())?;
                }
                let budget = evald::budget::Budget {
                    max_calls,
                    max_cost_usd,
                };
                if estimate {
                    evald::eval::estimate_command(&config, &data_dir, budget)?;
                } else {
                    let passed = evald::eval::run_command_with(
                        &config,
                        &data_dir,
                        junit.as_deref(),
                        evald::report::Outputs {
                            json: report_json.as_deref(),
                            markdown: report_markdown.as_deref(),
                            stdout: false,
                        },
                        &evald::eval::RunOptions {
                            fresh: no_cache,
                            budget,
                            resume,
                        },
                    )
                    .await?;
                    if !passed {
                        // CI gate: a regressed threshold exits non-zero.
                        std::process::exit(1);
                    }
                }
            }
            EvalCmd::Init {
                dir,
                name,
                from_sql,
                from_spans: _,
                map,
                trace_id,
                model,
                limit,
                dedupe,
                data_dir,
            } => {
                evald::init_tracing();
                let source = match from_sql {
                    Some(sql) => evald::init::Source::Sql {
                        sql,
                        map: evald::dataset::FieldMap::parse(&map)?,
                        limit,
                    },
                    None => evald::init::Source::Spans(evald::dataset::FromSpansFilter {
                        trace_id,
                        model,
                        limit,
                        detect_language: false,
                    }),
                };
                // The directory's name: `evals/refunds` → `refunds` (made by init if new), and
                // `.` → the current directory's.
                let name = name.unwrap_or_else(|| {
                    std::fs::canonicalize(&dir)
                        .unwrap_or_else(|_| dir.clone())
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "eval".to_string())
                });
                let store = open_store_for_read(&data_dir)?;
                let s = evald::init::init(&store, &dir, &name, source, dedupe).await?;
                println!(
                    "wrote {} ({} item(s)) and {}
next: edit the evaluators, then `evald eval run \
                     --config {}`",
                    s.dataset.display(),
                    s.items,
                    s.config.display(),
                    s.config.display()
                );
            }
            EvalCmd::Compare {
                run_a,
                run_b,
                data_dir,
                fail_on_regression,
                tolerance,
                significance,
                alpha,
                junit,
                non_inferior,
                margin,
                price_table,
                report_json,
                report_markdown,
                same_dataset,
                json,
                by,
            } => {
                evald::init_tracing();
                evald::price::install(price_table.as_deref())
                    .map_err(|e| anyhow::anyhow!("price table: {e:#}"))?;
                let opts = evald::eval::CompareOpts {
                    fail_on_regression,
                    tolerance,
                    significance,
                    alpha,
                    non_inferior_margin: margin.filter(|_| non_inferior),
                    reprice: price_table.is_some(),
                    same_dataset,
                };
                let outputs = evald::report::Outputs {
                    json: report_json.as_deref(),
                    markdown: report_markdown.as_deref(),
                    stdout: json,
                };
                let passed = match by {
                    Some(by) => {
                        let facet = evald::facet::Facet::parse(&by)?.ok_or_else(|| {
                            anyhow::anyhow!(
                                "unknown --by {by:?} (expected one of: {})",
                                evald::facet::FACETS_HELP
                            )
                        })?;
                        evald::eval::compare_facet_reports(
                            &facet,
                            &run_a,
                            &run_b,
                            &data_dir,
                            opts,
                            junit.as_deref(),
                            outputs,
                        )
                        .await?
                    }
                    None => {
                        evald::eval::compare_command_reports(
                            &run_a,
                            &run_b,
                            &data_dir,
                            opts,
                            junit.as_deref(),
                            outputs,
                        )
                        .await?
                    }
                };
                if !passed {
                    // CI gate: a regressed evaluator (with --fail-on-regression), or one not
                    // shown non-inferior (with --non-inferior), exits non-zero.
                    std::process::exit(1);
                }
            }
            EvalCmd::Calibrate {
                judge,
                human,
                data_dir,
                alpha,
                threshold,
                fail_on_divergence,
                pass_threshold,
                runs,
            } => {
                evald::init_tracing();
                let passed = evald::calibrate::calibrate_command(
                    &judge,
                    human.as_deref(),
                    &data_dir,
                    alpha,
                    threshold,
                    fail_on_divergence,
                    pass_threshold,
                    &runs,
                )?;
                if !passed {
                    // CI gate: judge has drifted from the human ground truth (--fail-on-divergence).
                    std::process::exit(1);
                }
            }
        },
        Cmd::Replay {
            config,
            endpoint,
            base_url,
            api,
            api_key_env,
            model,
            data_dir,
            out,
            no_cache,
            price_table,
        } => {
            evald::init_tracing();
            evald::price::install(price_table.as_deref())
                .map_err(|e| anyhow::anyhow!("price table: {e:#}"))?;
            let target = match (endpoint, base_url) {
                (Some(name), _) => evald::eval::ReplayTarget::Named(name),
                (None, Some(base_url)) => evald::eval::ReplayTarget::Url {
                    base_url,
                    api,
                    api_key_env,
                },
                (None, None) => anyhow::bail!("give --endpoint <name>, or --base-url"),
            };
            let passed = evald::eval::replay_command(
                &config,
                &target,
                &model,
                &data_dir,
                no_cache,
                out.as_deref(),
            )
            .await?;
            if !passed {
                // Like `eval run`: a missed threshold exits non-zero.
                std::process::exit(1);
            }
        }
        Cmd::Egress {
            action:
                EgressCmd::Report {
                    since,
                    data_dir,
                    json,
                },
        } => {
            evald::init_tracing();
            evald::egress::report_command(&data_dir, since, json).await?;
        }
        Cmd::Monitor {
            action:
                MonitorCmd::Test {
                    rules,
                    since,
                    step,
                    data_dir,
                    json,
                },
        } => {
            evald::init_tracing();
            evald::monitor::test_command(&rules, &data_dir, since, step, json).await?;
        }
        Cmd::Cost {
            action:
                Some(CostCmd::GpuRate {
                    gpu_hour_usd,
                    gpus,
                    models,
                    since,
                    output_ratio,
                    measured,
                    data_dir,
                }),
            ..
        } => {
            evald::init_tracing();
            evald::cost::gpu_rate_command(
                &data_dir,
                &models,
                since,
                gpus,
                gpu_hour_usd,
                output_ratio,
                measured,
            )
            .await?;
        }
        Cmd::Cost {
            action:
                Some(CostCmd::LanguageTax {
                    since,
                    models,
                    limit,
                    data_dir,
                }),
            ..
        } => {
            evald::init_tracing();
            evald::cost::language_tax_command(&data_dir, since, &models, limit).await?;
        }
        Cmd::Cost {
            action: None,
            by,
            data_dir,
            limit,
            price_table,
            reprice_as,
            models,
            json,
        } => {
            evald::init_tracing();
            let dimension = evald::cost::Dimension::parse(&by)?;
            match reprice_as {
                Some(hosted) => {
                    evald::cost::reprice_as_command(
                        &dimension,
                        &data_dir,
                        limit,
                        price_table.as_deref(),
                        &hosted,
                        &models,
                        json,
                    )
                    .await?
                }
                None => {
                    evald::cost::cost_command(
                        &dimension,
                        &data_dir,
                        limit,
                        price_table.as_deref(),
                        json,
                    )
                    .await?
                }
            }
        }
        Cmd::Demo { data_dir } => {
            evald::init_tracing();
            let seeded = evald::demo::demo_command(&data_dir).await?;
            let d = data_dir.display();
            println!(
                "evald demo: wrote {} spans, {} scores and {} sessions to {d}\n\n\
                 Look at it:\n  \
                 evald serve --data-dir {d}        then open http://127.0.0.1:4318/\n  \
                 curl -s localhost:4318/v1/sessions\n\n\
                 Or, with no server running:\n  \
                 evald sessions --data-dir {d}\n  \
                 evald cost --by model --data-dir {d}\n  \
                 evald query \"SELECT name, model, cost_usd FROM spans WHERE model IS NOT NULL\" --data-dir {d}",
                seeded.spans, seeded.scores, seeded.sessions
            );
        }
        Cmd::Doctor {
            data_dir,
            otlp_http,
            otlp_grpc,
            price_table,
            judge_config,
        } => {
            // The same sources `serve` reads its tokens from (the flag is serve's own).
            let auth_configured = std::env::var("EVALD_AUTH_TOKEN")
                .is_ok_and(|v| !v.trim().is_empty())
                || std::env::var_os("EVALD_AUTH_TOKEN_FILE").is_some();
            let mut checks = evald::doctor::run_checks(&evald::doctor::Setup {
                data_dir: &data_dir,
                otlp_http: &otlp_http,
                otlp_grpc: &otlp_grpc,
                auth_configured,
                price_table: price_table.as_deref(),
            });
            if let Some(cfg) = &judge_config {
                for (ep, model) in evald::eval::judge_probe_targets(cfg, None)? {
                    match evald::judge::probe(&ep, &model).await {
                        Ok(report) => checks.extend(evald::doctor::probe_checks(&report)),
                        Err(e) => {
                            checks.push(evald::doctor::judge_unprobed(format!("{e:#}")));
                            break;
                        }
                    }
                }
            }
            if !evald::doctor::print(&checks) {
                std::process::exit(1);
            }
        }
        Cmd::Judge { action } => match action {
            JudgeCmd::Probe {
                config,
                endpoint,
                base_url,
                api,
                model,
                api_key_env,
            } => {
                let targets = match (config, base_url) {
                    (Some(cfg), None) => {
                        evald::eval::judge_probe_targets(&cfg, endpoint.as_deref())?
                    }
                    (None, Some(base_url)) => {
                        let spec: evald::endpoint::EndpointSpec =
                            serde_json::from_value(serde_json::json!({
                                "name": "probe",
                                "api": api,
                                "base_url": base_url,
                                "api_key_env": api_key_env,
                            }))?;
                        let model = model.unwrap_or_default();
                        vec![(spec.resolve(std::path::Path::new("."))?, model)]
                    }
                    _ => anyhow::bail!("give --config <eval.yaml>, or --base-url with --model"),
                };
                let mut usable = true;
                for (ep, model) in targets {
                    let report = evald::judge::probe(&ep, &model).await?;
                    evald::judge::print_probe(&report);
                    usable &= report.usable();
                }
                if !usable {
                    std::process::exit(1);
                }
            }
        },
        Cmd::Connect {
            tool,
            otlp_http,
            otlp_grpc,
            host,
            http,
            traces,
            token_env,
            settings_json,
            mcp,
            dir,
            dry_run,
        } => {
            let mut target = evald::connect::Target::from_addrs(&otlp_http, &otlp_grpc)?;
            if let Some(h) = host {
                target.host = h;
            }
            if mcp {
                return evald::connect_mcp::command(
                    &tool,
                    &target.mcp_url(),
                    token_env.as_deref(),
                    &dir,
                    dry_run,
                );
            }
            // `--http` can turn gRPC off; it cannot turn on a gRPC `serve` has off.
            target.grpc = target.grpc && !http;
            target.traces = traces;
            target.token_env = token_env;
            target.settings_json = settings_json;
            print!("{}", evald::connect::snippet(&tool, &target)?);
        }
        Cmd::Mcp {
            data_dir,
            allow_writes,
            eval_root,
        } => {
            // Logs to stderr; stdout is the protocol.
            evald::init_tracing();
            let grant = evald::mcp::Grant {
                access: allow_writes.unwrap_or_default(),
                eval_root,
            };
            evald::mcp::stdio_command(&data_dir, grant).await?;
        }
        Cmd::Review {
            sql,
            sample,
            rubric,
            reviewer,
            all,
            json,
            data_dir,
        } => {
            evald::init_tracing();
            let spec = evald::review::Spec {
                sql,
                sample,
                rubric,
                reviewer,
                all,
            };
            evald::review::review_command(&data_dir, &spec, json).await?;
        }
        Cmd::Sessions {
            data_dir,
            limit,
            json,
        } => {
            evald::init_tracing();
            evald::sessions::sessions_command(&data_dir, limit, json).await?;
        }
        Cmd::Latency {
            by,
            data_dir,
            limit,
            json,
            server_state,
            since,
        } => {
            evald::init_tracing();
            let dimension = evald::latency::Dimension::parse(&by)?;
            anyhow::ensure!(!since.is_zero(), "--since must be a positive window");
            let extras = evald::latency::Extras {
                server_state: server_state.then_some(since),
            };
            evald::latency::latency_command(dimension, &data_dir, limit, json, extras).await?;
        }
        Cmd::Suite { action } => match action {
            SuiteCmd::Run { config, junit } => {
                evald::init_tracing();
                let started = std::time::Instant::now();
                let result = evald::suite::run_suite(&config);
                let suite_name = config
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| config.display().to_string());
                evald::junit::write_after(
                    junit.as_deref(),
                    &result,
                    |o| evald::junit::from_suite(o, &suite_name),
                    &format!("evald suite {suite_name}"),
                    "evald.suite",
                    started.elapsed().as_secs_f64(),
                )?;
                let outcome = result?;
                for c in &outcome.cases {
                    let mark = if c.passed { "PASS" } else { "FAIL" };
                    println!(
                        "  [{mark}] {} ({}/{} runs passed)",
                        c.name, c.runs_passed, c.runs_total
                    );
                }
                println!(
                    "suite: {:.0}% of cases passed ({})",
                    outcome.pass_rate * 100.0,
                    if outcome.passed { "PASS" } else { "FAIL" }
                );
                if !outcome.passed {
                    std::process::exit(1);
                }
            }
        },
        Cmd::Scores { action } => match action {
            ScoresCmd::Export {
                format,
                name,
                limit,
                data_dir,
            } => {
                anyhow::ensure!(
                    format == "gen_ai-event",
                    "unknown --format {format:?} (expected: gen_ai-event)"
                );
                evald::init_tracing();
                let n = evald::evalevent::export_command(&data_dir, name.as_deref(), limit)?;
                eprintln!("evald scores export: wrote {n} event(s)");
            }
        },
        Cmd::Dataset { action } => match action {
            DatasetCmd::FromSpans {
                data_dir,
                trace_id,
                model,
                limit,
                out,
                detect_language,
                append,
                dedupe,
            } => {
                evald::init_tracing();
                let store = open_store_for_read(&data_dir)?;
                let (written, skipped) = evald::dataset::from_spans(
                    &store,
                    &evald::dataset::FromSpansFilter {
                        trace_id,
                        model,
                        limit,
                        detect_language,
                    },
                    out.as_deref(),
                    append,
                    dedupe,
                )?;
                let tail = if skipped > 0 {
                    format!("; skipped {skipped} span(s) with no captured output or already held")
                } else {
                    String::new()
                };
                eprintln!("evald dataset: wrote {written} row(s){tail}");
            }
            DatasetCmd::FromSql {
                sql,
                data_dir,
                map,
                out,
                append,
                replace,
                dedupe,
                limit,
            } => {
                use evald::dataset::version::{self, WriteMode};
                evald::init_tracing();
                let map = evald::dataset::FieldMap::parse(&map)?;
                let store = open_store_for_read(&data_dir)?;
                let (items, skipped) = evald::dataset::from_sql(&store, &sql, &map, limit).await?;
                let mode = match (append, replace) {
                    (true, _) => WriteMode::Append,
                    (_, true) => WriteMode::Replace,
                    _ => WriteMode::Create,
                };
                let report = version::write(
                    &out,
                    &items,
                    mode,
                    dedupe,
                    version::Source::now("sql", sql.trim()),
                )?;
                let mut tail = Vec::new();
                if report.duplicates > 0 {
                    tail.push(format!("{} already held", report.duplicates));
                }
                if skipped.no_output > 0 {
                    tail.push(format!("{} with no output", skipped.no_output));
                }
                if skipped.no_provenance > 0 {
                    tail.push(format!(
                        "{} with no trace or span id",
                        skipped.no_provenance
                    ));
                }
                let tail = if tail.is_empty() {
                    String::new()
                } else {
                    format!("; skipped {}", tail.join(", "))
                };
                eprintln!(
                    "evald dataset: added {} item(s) to {} ({} in all, {}){tail}",
                    report.added,
                    out.display(),
                    report.total,
                    report.hash
                );
            }
            DatasetCmd::Diff { a, b, json } => {
                let (xa, xb) = (
                    evald::eval::load_dataset(&a)?,
                    evald::eval::load_dataset(&b)?,
                );
                let d = evald::dataset::version::diff(&xa, &xb);
                if json {
                    println!("{}", serde_json::to_string_pretty(&d)?);
                } else {
                    evald::dataset::version::print_diff(&d, &a, &b);
                }
                if !d.is_empty() || d.hash_a != d.hash_b {
                    std::process::exit(1);
                }
            }
            DatasetCmd::Manifest { dataset, check } => {
                use evald::dataset::version;
                if check {
                    let items = evald::eval::load_dataset(&dataset)?;
                    match version::stale(&dataset, &items)? {
                        Some(false) => println!("{}", version::dataset_hash(&items)),
                        Some(true) => {
                            eprintln!(
                                "evald dataset manifest: {} no longer matches {} (run `evald \
                                 dataset manifest {}`)",
                                version::manifest_path(&dataset).display(),
                                dataset.display(),
                                dataset.display()
                            );
                            std::process::exit(1);
                        }
                        None => {
                            eprintln!(
                                "evald dataset manifest: {} has no manifest",
                                dataset.display()
                            );
                            std::process::exit(1);
                        }
                    }
                } else {
                    let (m, changed) = version::refresh(&dataset)?;
                    println!("{}", m.hash);
                    if changed {
                        eprintln!(
                            "evald dataset: wrote {} ({} item(s))",
                            version::manifest_path(&dataset).display(),
                            m.items
                        );
                    }
                }
            }
        },
        Cmd::Query {
            sql,
            data_dir,
            limit,
            saved,
            save,
        } => {
            evald::init_tracing();
            let sql = match (sql, saved) {
                (Some(sql), _) => sql,
                (None, Some(name)) => {
                    evald::queries::get(&data_dir, &name)?
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "no saved query {name:?} in {}: `evald queries` lists them",
                                data_dir.join(evald::queries::DIR).display()
                            )
                        })?
                        .sql
                }
                (None, None) => anyhow::bail!("give the SQL to run, or --saved NAME"),
            };
            // One-shot: open the store embedded (no background compactor) and query. The
            // SQL layer unions the hot tier with the cold blocks, so un-compacted spans are
            // included without a flush.
            let store = evald::Store::open(
                &data_dir,
                StoreConfig {
                    compact_interval: None,
                    ..StoreConfig::default()
                },
            )
            .map_err(|e| anyhow::anyhow!("opening store at {}: {e}", data_dir.display()))?;
            let result = evald::sql::query(&store, &sql, limit).await?;
            // Print as pretty JSON rows (stdout) so it pipes into jq / a CI step.
            println!("{}", serde_json::to_string_pretty(&result.rows)?);
            if let Some(name) = save {
                let (name, created) = evald::queries::save(&data_dir, &name, &sql)?;
                eprintln!(
                    "{} {name:?} in {}: `evald query --saved {name}` runs it",
                    if created {
                        "saved the query as"
                    } else {
                        "replaced the saved query"
                    },
                    data_dir.join(evald::queries::DIR).display()
                );
            }
            if result.truncated {
                eprintln!(
                    "(truncated to {} row(s); pass --limit to raise the cap)",
                    result.row_count
                );
            }
        }
        Cmd::Queries {
            data_dir,
            delete,
            json,
        } => {
            if let Some(name) = delete {
                anyhow::ensure!(
                    evald::queries::remove(&data_dir, &name)?,
                    "no saved query {name:?} in {}",
                    data_dir.join(evald::queries::DIR).display()
                );
                println!("deleted saved query {name:?}");
                return Ok(());
            }
            let list = evald::queries::list(&data_dir)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else if list.is_empty() {
                println!(
                    "no saved queries in {}: `evald query --save NAME` saves one",
                    data_dir.join(evald::queries::DIR).display()
                );
            } else {
                for q in &list {
                    let first = q.sql.lines().next().unwrap_or_default();
                    let more = if q.sql.trim_end().lines().count() > 1 {
                        " …"
                    } else {
                        ""
                    };
                    println!("{:<24} {first}{more}", q.name);
                }
            }
        }
        Cmd::Retention {
            older_than,
            data_dir,
            dry_run,
        } => {
            evald::init_tracing();
            // Same helper the background sweep uses, so a one-shot `evald retention` and
            // `serve --retention` can never compute different cutoffs from the same window.
            let cutoff = evald::store::retention_cutoff(older_than)
                .ok_or_else(|| anyhow::anyhow!("system clock is before the unix epoch"))?;
            // One-shot: open the store embedded with no background compactor, sweep, report.
            let store = evald::Store::open(
                &data_dir,
                StoreConfig {
                    compact_interval: None,
                    ..StoreConfig::default()
                },
            )
            .map_err(|e| anyhow::anyhow!("opening store at {}: {e}", data_dir.display()))?;
            let report = store
                .reclaim_before(cutoff, dry_run)
                .map_err(|e| anyhow::anyhow!("retention sweep failed: {e}"))?;
            let mib = report.bytes_reclaimed as f64 / (1024.0 * 1024.0);
            let verb = if dry_run { "would drop" } else { "dropped" };
            let oldest = report
                .oldest_kept_unix_nano
                .map(|t| format!("; oldest retained span-start {t} ns"))
                .unwrap_or_default();
            println!(
                "evald retention ({}): {verb} {} block(s), {:.2} MiB reclaimed; {} block(s) kept{}.",
                if dry_run { "dry-run" } else { "applied" },
                report.blocks_dropped,
                mib,
                report.blocks_kept,
                oldest,
            );
        }
        Cmd::Compact {
            data_dir,
            dry_run,
            max_spans,
            days,
        } => {
            evald::init_tracing();
            // One-shot: open the store embedded with no background compactor, merge, report.
            // `MergeScope::Full` ignores the serve-time hour threshold and the closed-day
            // quiet window — an operator running this asked for the merge now.
            let store = evald::Store::open(
                &data_dir,
                StoreConfig {
                    compact_interval: None,
                    merge: evald::store::MergePolicy {
                        max_spans_per_block: max_spans,
                        day_merge: days,
                        ..evald::store::MergePolicy::default()
                    },
                    ..StoreConfig::default()
                },
            )
            .map_err(|e| anyhow::anyhow!("opening store at {}: {e}", data_dir.display()))?;
            let before = store.cold_block_count()?;
            let report = store
                .merge_now(evald::store::MergeScope::Full, dry_run)
                .await
                .map_err(|e| anyhow::anyhow!("cold merge failed: {e}"))?;
            // Reclaim the inputs this run retired. They left the index in the merge's own
            // transaction, so this only unlinks files nothing references; the grace is zero
            // because a one-shot run holds the data-dir exclusively — no other process can
            // be part-way through a scan of them.
            let swept = if dry_run {
                0
            } else {
                store
                    .sweep_unindexed(Duration::ZERO)
                    .await
                    .map_err(|e| anyhow::anyhow!("reclaiming merged inputs failed: {e}"))?
            };
            let after = store.cold_block_count()?;
            let mib = |b: u64| b as f64 / (1024.0 * 1024.0);
            if dry_run {
                println!(
                    "evald compact (dry-run): would merge {} block(s) into {} ({} span(s), \
                     {:.2} MiB read); {before} block(s) on disk, unchanged.",
                    report.blocks_in,
                    report.blocks_out,
                    report.spans,
                    mib(report.bytes_in),
                );
                if days && report.merges > 0 {
                    // A preview cannot see the day phase consume blocks the hour phase has
                    // not actually written yet, so the real run collapses at least this far.
                    println!(
                        "  (a real run then collapses the merged hour blocks into day \
                         blocks, so the final count is lower still)"
                    );
                }
            } else {
                println!(
                    "evald compact: merged {} block(s) into {} ({} span(s), {:.2} MiB -> \
                     {:.2} MiB); blocks {before} -> {after}; {swept} input file(s) reclaimed.",
                    report.blocks_in,
                    report.blocks_out,
                    report.spans,
                    mib(report.bytes_in),
                    mib(report.bytes_out),
                );
            }
        }
        Cmd::Backup { data_dir, to } => {
            let m = evald::backup::backup(&data_dir, &to)?;
            println!(
                "backed up {} file(s), {} bytes, of {} to {} (manifest {})",
                m.files.len(),
                m.bytes(),
                data_dir.display(),
                to.display(),
                evald::backup::MANIFEST
            );
        }
        Cmd::Export {
            data_dir,
            to,
            grace_secs,
            json,
        } => {
            let target = evald::export::Target::parse(&to)?;
            let grace = std::time::Duration::from_secs(grace_secs);
            let r = match &target {
                // No store opened: it runs beside a `serve` that holds the index.
                evald::export::Target::Dir(_) => {
                    evald::export::export(&data_dir, &target, grace, None)?
                }
                #[cfg(feature = "objstore")]
                evald::export::Target::Remote(remote) => {
                    evald::objstore::export_command(&data_dir, remote, grace).await?
                }
                #[cfg(not(feature = "objstore"))]
                evald::export::Target::Remote(remote) => {
                    anyhow::bail!("{remote}: this build has no object-store client")
                }
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else {
                let s = &r.spans;
                println!(
                    "exported {} block(s), {} span(s), {} bytes to {to}; retired {} a merge \
                     replaced; {} too new for this run. The target holds {} block(s), {} span(s).",
                    s.exported,
                    s.exported_rows,
                    s.exported_bytes,
                    s.retired,
                    s.too_new,
                    s.total_blocks,
                    s.total_rows
                );
                let m = &r.metrics;
                if m.blocks_seen > 0 || m.total_blocks > 0 {
                    println!(
                        "metrics: exported {} block(s), {} row(s), {} bytes; retired {} a merge \
                         replaced; {} too new for this run. The target holds {} block(s), {} \
                         row(s).",
                        m.exported,
                        m.exported_rows,
                        m.exported_bytes,
                        m.retired,
                        m.too_new,
                        m.total_blocks,
                        m.total_rows
                    );
                }
            }
        }
        Cmd::Restore { from, data_dir } => {
            let r = evald::backup::restore(&from, &data_dir).await?;
            println!(
                "restored {} file(s), {} bytes, from {} to {}: it opens, with {} span(s), {} \
                 score(s) and {} metric row(s). Start evald on it with --data-dir {}",
                r.files,
                r.bytes,
                from.display(),
                data_dir.display(),
                r.spans,
                r.scores,
                r.metric_rows,
                data_dir.display()
            );
        }
        Cmd::Migrate {
            data_dir,
            check: true,
            ..
        } => {
            use evald::store::format::{preflight, CheckLevel};
            let checks = preflight(&data_dir);
            println!(
                "evald migrate --check — can evald {} take over {}? (nothing is written)",
                env!("CARGO_PKG_VERSION"),
                data_dir.display()
            );
            for c in &checks {
                let tag = match c.level {
                    CheckLevel::Ok => "ok",
                    CheckLevel::Warn => "warn",
                    CheckLevel::Fail => "fail",
                };
                println!("  {tag:<5} {:<7} {}", c.name, c.detail);
            }
            if checks.iter().any(|c| c.level == CheckLevel::Fail) {
                println!("not ready: this evald cannot take over the data-dir.");
                std::process::exit(1);
            }
            let held = checks
                .iter()
                .any(|c| c.name == "in use" && c.level == CheckLevel::Warn);
            println!(
                "ready: evald {} can take over this data-dir{}.",
                env!("CARGO_PKG_VERSION"),
                if held {
                    " once the running evald is stopped"
                } else {
                    ""
                }
            );
        }
        Cmd::Migrate {
            data_dir, dry_run, ..
        } => {
            evald::init_tracing();
            use evald::store::format::{self, FormatState};
            match format::inspect(&data_dir)
                .map_err(|e| anyhow::anyhow!("reading {}: {e}", data_dir.display()))?
            {
                FormatState::Marked(marker) if marker.format >= format::FORMAT_VERSION => {
                    // A newer format is an error, not a migration: this build cannot read it.
                    format::check_readable(&marker, &data_dir)?;
                    println!(
                        "evald migrate: {} is already at format {} (written by evald {}); nothing to do.",
                        data_dir.display(),
                        marker.format,
                        marker.evald_version,
                    );
                }
                FormatState::Marked(marker) if dry_run => {
                    format::check_readable(&marker, &data_dir)?;
                    println!(
                        "evald migrate (dry-run): {} is format {}; it WOULD be taken to format {}: \
                         metrics/ added for the metrics store, the marker re-stamped, nothing \
                         else rewritten. evald before 0.6 cannot read format {}.",
                        data_dir.display(),
                        marker.format,
                        format::FORMAT_VERSION,
                        format::FORMAT_VERSION,
                    );
                }
                FormatState::Marked(marker) => {
                    let to = format::migrate(&data_dir, &marker)?;
                    println!(
                        "evald migrate: took {} from format {} to format {}: metrics/ added, \
                         nothing else rewritten. A running evald serve turns the metrics store \
                         on at its next start.",
                        data_dir.display(),
                        marker.format,
                        to.format,
                    );
                }
                FormatState::Legacy if dry_run => {
                    println!(
                        "evald migrate (dry-run): {} predates the format marker; it WOULD be \
                         stamped as format {} and taken to format {} (metrics/ added). No data \
                         is rewritten.",
                        data_dir.display(),
                        format::LEGACY_FORMAT,
                        format::FORMAT_VERSION,
                    );
                }
                FormatState::Legacy => {
                    let v1 =
                        format::stamp_format(&data_dir, format::LEGACY_FORMAT, Some("legacy"))?;
                    let marker = format::migrate(&data_dir, &v1)?;
                    println!(
                        "evald migrate: stamped {} as format {} and took it to format {} \
                         (metrics/ added). No data was rewritten.",
                        data_dir.display(),
                        v1.format,
                        marker.format,
                    );
                }
                FormatState::Fresh if dry_run => {
                    println!(
                        "evald migrate (dry-run): {} is empty; it WOULD be stamped as format {} \
                         on first use.",
                        data_dir.display(),
                        format::FORMAT_VERSION,
                    );
                }
                FormatState::Fresh => {
                    let marker = format::stamp(&data_dir, None)?;
                    println!(
                        "evald migrate: {} was empty; stamped as format {}.",
                        data_dir.display(),
                        marker.format,
                    );
                }
            }
        }
        Cmd::Version => {
            println!("evald {}", evald::Version::current());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_retention_units() {
        assert_eq!(
            parse_retention("30d").unwrap(),
            Duration::from_secs(30 * 86_400)
        );
        assert_eq!(
            parse_retention("72h").unwrap(),
            Duration::from_secs(72 * 3_600)
        );
        assert_eq!(
            parse_retention("90m").unwrap(),
            Duration::from_secs(90 * 60)
        );
        assert_eq!(
            parse_retention("3600s").unwrap(),
            Duration::from_secs(3_600)
        );
        assert_eq!(parse_retention("45").unwrap(), Duration::from_secs(45)); // bare = seconds
        assert!(parse_retention("").is_err());
        assert!(parse_retention("banana").is_err());
        assert!(parse_retention("12x").is_err());
        assert_eq!(
            parse_metrics_retention("30d").unwrap().0,
            Some(Duration::from_secs(30 * 86_400))
        );
        assert_eq!(parse_metrics_retention("OFF").unwrap().0, None);
        assert!(parse_metrics_retention("0").is_err());
        assert!(parse_metrics_retention("never").is_err());
    }
}
