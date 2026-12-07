//! OTLP/HTTP receiver + query/score/SQL API + embedded SPA — PoC build steps 1–8.
//!
//! The HTTP surface of evald:
//!
//! - `POST /v1/traces` — OTLP ingest. Accepts protobuf (`application/x-protobuf`,
//!   gzip-aware) and OTLP-JSON (`application/json`), decodes into the same
//!   opentelemetry-proto types (the JSON path bridges the int64-as-string gap via
//!   [`coerce_otlp_json_ints`]), runs one [`crate::normalize`] pass, then **durably
//!   appends** to the [`Store`]. The reply mirrors the request format; on overload the
//!   bounded ingest channel sheds with `429 + Retry-After` (never a silent drop).
//! - `POST /v1/logs` — OTLP logs ingest, same formats and replies as traces. Recognised records
//!   (evaluation results, mapped coding-agent events) become spans and scores; the rest are
//!   counted and dropped unless `--logs all` ([`crate::logs`]).
//! - `GET /v1/spans` — read recent spans back, optionally filtered by `trace_id`.
//! - `GET /v1/traces/{trace_id}` — all spans of one trace, in arrival order.
//! - `POST /v1/scores` / `GET /v1/scores[/{id}]` — the universal [`Score`] object
//!   (eval / human / API), targeting a span/trace/session/run.
//! - `POST /v1/span_annotations` — Phoenix-compatible `{ "data": [ … ] }` envelope,
//!   mapped onto span-targeted scores (with optional `identifier` upsert).
//! - `POST /v1/sql` — read-only DataFusion SQL over the cold Parquet blocks + the score
//!   store ([`crate::sql`]); returns `{ columns, rows, row_count, truncated }`.
//! - everything else — the embedded SPA ([`crate::ui`]), served as the router fallback
//!   so it never shadows a `/v1/*` route.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Path as AxPath, Query, Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use opentelemetry_proto::tonic::collector::logs::v1::{
    ExportLogsServiceRequest, ExportLogsServiceResponse,
};
use opentelemetry_proto::tonic::collector::metrics::v1::{
    ExportMetricsPartialSuccess, ExportMetricsServiceRequest, ExportMetricsServiceResponse,
};
use opentelemetry_proto::tonic::collector::trace::v1::{
    ExportTraceServiceRequest, ExportTraceServiceResponse,
};
use prost::Message;
use serde_json::Value as Json2;
use std::net::SocketAddr;
use tower_http::decompression::RequestDecompressionLayer;

use crate::{
    auth::Auth, normalize, DataType, NormalizedSpan, Score, ScoreSource, ScoreTarget, Store,
    StoreConfig, StoreError, UsageMissingReason,
};

/// Cap a single OTLP batch body. OTLP batches are bounded by the SDK's
/// `max_export_batch_size`; 16 MiB is generous headroom while still bounding memory.
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Default cap on `GET /v1/spans` results.
const DEFAULT_SPAN_LIMIT: usize = 100;
const MAX_SPAN_LIMIT: usize = 10_000;

/// Default / max rows returned by `POST /v1/sql` (the result is capped, not the scan).
const DEFAULT_SQL_LIMIT: usize = 1_000;
const MAX_SQL_LIMIT: usize = 100_000;

/// Upper bound on the store-wide scan behind `GET /v1/sessions/{id}`. The first-cut session
/// rollup scans the most-recent spans and filters by `session_id` (there is no session→span
/// index yet); this bounds that scan so a huge store can't make one request unbounded. When
/// the scan hits this cap the rollup is flagged `truncated` (it may omit older session spans).
const SESSION_SCAN_CAP: usize = crate::sessions::SCAN_CAP;

const CT_PROTOBUF: &str = "application/x-protobuf";
const CT_JSON: &str = "application/json";

/// Build the receiver + query router over a [`Store`], with **no** authentication (the
/// default local posture). Separated from [`serve`] so tests can drive it via
/// `tower::ServiceExt::oneshot` without binding a socket.
pub fn router(store: Store) -> Router {
    build_router(store, MAX_BODY_BYTES, Auth::disabled())
}

/// Like [`router`], but gated by a bearer-token [`Auth`] — when the gate is armed, every
/// request (OTLP ingest, `/v1/*`, and the SPA) must present a valid `Authorization: Bearer
/// <token>` or get a `401`. `serve` uses this; a [`disabled`](Auth::disabled) gate makes it
/// identical to [`router`].
pub fn router_with_auth(store: Store, auth: Auth) -> Router {
    build_router(store, MAX_BODY_BYTES, auth)
}

/// Assemble the router with a configurable request-body limit (tests use a small one) and an
/// optional bearer-token gate.
fn build_router(store: Store, body_limit: usize, auth: Auth) -> Router {
    let router = Router::new()
        .route("/v1/traces", post(export_traces))
        .route("/v1/logs", post(export_logs))
        .route("/v1/metrics", post(export_metrics))
        .route("/v1/spans", get(get_spans))
        .route("/v1/traces/{trace_id}", get(get_trace))
        .route("/v1/traces/{trace_id}/scores", get(get_trace_rollup))
        .route("/v1/sessions", get(list_sessions))
        .route("/v1/sessions/{session_id}", get(get_session))
        .route("/v1/scores", post(post_scores).get(get_scores))
        .route("/v1/scores/{id}", get(get_score_by_id))
        .route("/v1/span_annotations", post(post_span_annotations))
        .route("/v1/review/queue", post(post_review_queue))
        .route("/v1/review/labels", post(post_review_labels))
        .route("/v1/datasets", get(list_datasets))
        .route("/v1/eval/runs", get(list_eval_runs))
        .route("/v1/eval/compare", get(eval_compare))
        .route("/v1/queries", get(list_queries))
        .route(
            "/v1/queries/{name}",
            axum::routing::put(put_query).delete(delete_query),
        )
        .route("/v1/datasets/{name}/items", post(post_dataset_items))
        .route("/v1/sql", post(post_sql))
        .route("/v1/stats", get(get_stats))
        .route("/v1/meta", get(get_meta))
        .route("/v1/blobs/{key}", get(get_blob))
        // The MCP server (Streamable HTTP): a coding agent's questions about this store.
        .route(
            "/mcp",
            post(post_mcp).get(mcp_no_stream).delete(mcp_no_stream),
        )
        // Inside the auth gate on purpose: a scrape exposes ingest rates, backlog depth and
        // shed counts. In the default posture (loopback, no gate) it is freely readable;
        // once an operator arms the gate — i.e. exposes this node — the scraper presents a
        // token like every other client. Prometheus supports that natively
        // (`authorization:` / `bearer_token_file:` in scrape_configs).
        .route("/metrics", get(get_metrics))
        // Everything not matched above is the embedded SPA (served by rust-embed, with an
        // index.html fallback for client-side routes). Kept as the fallback so it never
        // shadows a `/v1/*` API route.
        .fallback(crate::ui::static_handler)
        // Layer order matters: the last `.layer()` is the OUTERMOST (runs first). We want
        // decompression outermost so it inflates the body BEFORE `DefaultBodyLimit` (inner)
        // measures it — so the cap applies to the DECOMPRESSED size, stopping a small gzip
        // from inflating into unbounded memory. (Adding the limit first / decompression last.)
        .layer(DefaultBodyLimit::max(body_limit))
        // Transparently inflate `Content-Encoding: gzip` request bodies (OTLP exporters
        // gzip by default) before the handler — and before the body limit — sees them.
        .layer(RequestDecompressionLayer::new())
        // Cross-site writes are refused before a body is inflated or decoded. Inside the gate,
        // so a request that carried a valid token is known to have done so.
        .layer(axum::middleware::from_fn(refuse_cross_site_writes));
    // The bearer-token gate is the OUTERMOST layer (added last → runs first): an
    // unauthenticated request is rejected before we spend any work decompressing or decoding
    // its body, so the gate also blunts a decompression bomb from an anonymous client. The
    // layer is only added when the gate is armed, so the disabled path is byte-for-byte the
    // pre-auth router (zero added overhead, and every existing test exercises it unchanged).
    let router = if auth.is_enabled() {
        router.layer(axum::middleware::from_fn_with_state(auth, require_bearer))
    } else {
        router
    };
    // Outermost of all: an OTLP export's error reply, whoever produced it (the gate, the body
    // limit, the decompressor, a handler), is shaped the way the OTLP/HTTP spec says.
    let router = router.layer(axum::middleware::from_fn(otlp_error_envelope));
    // MERGED AFTER the gate, so the probes are never behind it. `Router::layer` wraps only
    // the routes already present, so anything merged afterwards is unlayered — which is what
    // a probe needs: a kubelet sends no Authorization header, and a liveness probe that 401s
    // is a crash loop. Neither endpoint reveals anything a port scan would not (`ok` /
    // `ready`, or a 503), so there is nothing here to gate.
    router.merge(probe_routes()).with_state(store)
}

/// `/healthz` + `/readyz` — the two Kubernetes probe endpoints, split by what an orchestrator
/// should DO about each.
///
/// - **`/healthz` (liveness)** answers "is this process still a working server?" It is
///   deliberately trivial: if axum routed the request, the runtime is alive and the accept
///   loop is turning. It must never consult the store — a liveness probe that fails on a
///   slow disk or a wedged compactor tells the kubelet to kill and restart a process that
///   still holds a perfectly good WAL, which turns a degradation into an outage and, with
///   `--data-dir` on a slow volume, into a restart loop.
/// - **`/readyz` (readiness)** answers "should traffic be sent here?" and consults exactly
///   one condition — [`Store::writer_is_alive`]. See that method for why shedding is
///   deliberately NOT a readiness failure.
fn probe_routes() -> Router<Store> {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
}

/// Auth middleware: when the gate is armed, require a valid `Authorization: Bearer <token>`
/// on every request, else `401` with a `WWW-Authenticate: Bearer` challenge. Only installed
/// when [`Auth::is_enabled`], so it never runs (nor allocates) in the default no-auth mode.
async fn require_bearer(State(auth): State<Auth>, mut req: Request, next: Next) -> Response {
    let header = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    if auth.check(header) {
        req.extensions_mut().insert(Authenticated);
        next.run(req).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            "evald: unauthorized — set Authorization: Bearer <token>\n",
        )
            .into_response()
    }
}

/// Open the store and serve the OTLP/HTTP receiver + query API — and, when `grpc_addr` is
/// `Some`, the OTLP/gRPC receiver on that address — until Ctrl-C. Both listeners share one
/// [`Store`] (so one ingest core, one durability path), one graceful-shutdown signal, and one
/// bearer-token [`Auth`] gate (a [`disabled`](Auth::disabled) gate leaves both listeners
/// open, the default local posture). With `online_eval`, a sample of the model calls ingested
/// is judged in the background ([`crate::online`]).
/// What `serve` watches besides ingest: the online judge and the monitors, each off unless its
/// file is given.
#[derive(Debug, Default, Clone)]
pub struct Watch {
    /// `--online-eval`: judge a sample of what is ingested.
    pub online_eval: Option<PathBuf>,
    /// `--monitors`: SQL rules with a threshold ([`crate::monitor`]).
    pub monitors: Option<PathBuf>,
    /// `--export-to`: the cold tier exported on a schedule ([`crate::export::attach`]).
    pub export: Option<crate::export::Job>,
}

pub async fn serve(
    addr: SocketAddr,
    grpc_addr: Option<SocketAddr>,
    data_dir: PathBuf,
    config: StoreConfig,
    auth: Auth,
    mcp: crate::mcp::Grant,
    watch: Watch,
) -> anyhow::Result<()> {
    let store = Store::open(&data_dir, config)
        .map_err(|e| anyhow::anyhow!("failed to open store at {}: {e}", data_dir.display()))?;
    if let Some(spec) = &watch.online_eval {
        crate::online::attach(&store, spec, &data_dir)?;
    }
    if let Some(rules) = &watch.monitors {
        crate::monitor::attach(&store, rules, &data_dir).await?;
    }
    if let Some(job) = watch.export {
        crate::export::attach(&store, &data_dir, job);
    }

    let listener = tokio::net::TcpListener::bind(addr).await?;
    let local = listener.local_addr()?;
    // First-run banner: the exact reachable URLs (the recurring "which URL / port do I hit?"
    // self-host pain, e.g. Opik #1607) + where data lives, so onboarding isn't a scavenger hunt.
    let abs_data = data_dir
        .canonicalize()
        .unwrap_or_else(|_| data_dir.to_path_buf());
    tracing::info!("evald ready:");
    tracing::info!("  UI       http://{local}/");
    tracing::info!(
        "  ingest   POST http://{local}/v1/traces  (OTEL_EXPORTER_OTLP_ENDPOINT=http://{local})"
    );
    if let Some(gaddr) = grpc_addr {
        tracing::info!(
            "  ingest   gRPC {gaddr}  (OTEL_EXPORTER_OTLP_ENDPOINT=http://{gaddr}, protocol=grpc)"
        );
    }
    tracing::info!(
        "  query    GET  http://{local}/v1/spans  ·  GET http://{local}/v1/traces/{{trace_id}}"
    );
    tracing::info!(
        "  mcp      POST http://{local}/mcp  ({})  (claude mcp add --transport http evald http://{local}/mcp)",
        mcp.access.describe()
    );
    tracing::info!(
        "  data     {}  (mount as a volume to persist across restarts)",
        abs_data.display()
    );
    // Loud warning when the data dir is on ephemeral storage — spans won't survive a restart, the
    // "self-hosted, then lost my data" onboarding pain. Never fails startup; just flags it.
    if is_ephemeral_path(&abs_data) {
        tracing::warn!(
            data_dir = %abs_data.display(),
            "data dir looks EPHEMERAL — spans will NOT survive a restart; mount a persistent volume"
        );
    }
    // Auth posture — the last piece of the "is this safe to expose?" story. Logs whether the
    // bearer gate is armed, and shouts if any listener is bound off-loopback with no gate.
    log_auth_posture(local, grpc_addr, &auth);

    // One shutdown signal fans out to every listener: a Ctrl-C flips the watch, and each
    // server's graceful-shutdown future wakes on it and drains.
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown_signal().await;
        let _ = shutdown_tx.send(true);
    });
    let on_shutdown = |mut rx: tokio::sync::watch::Receiver<bool>| async move {
        let _ = rx.changed().await;
    };

    let http = axum::serve(
        listener,
        router_with_auth(store.clone(), auth.clone()).layer(axum::Extension(mcp)),
    )
    .with_graceful_shutdown(on_shutdown(shutdown_rx.clone()));

    let drain = store.clone();
    match grpc_addr {
        Some(gaddr) => {
            let grpc = crate::grpc::serve(gaddr, store, auth, on_shutdown(shutdown_rx.clone()));
            tokio::try_join!(async { http.await.map_err(anyhow::Error::from) }, grpc)?;
        }
        None => http.await?,
    }
    // The listeners have drained: no point can arrive now. Close every open metrics minute,
    // so a clean stop loses none of what was acknowledged (a crash loses up to ~75 s). A minute
    // that cannot be written is acknowledged data lost, so the stop is not a clean one.
    if let Some(metrics) = drain.metrics_store().cloned() {
        match tokio::task::spawn_blocking(move || metrics.close_all()).await {
            Ok(Ok(r)) => tracing::info!(
                minutes = r.minutes_closed,
                blocks = r.blocks_written,
                "metrics store closed its open minutes"
            ),
            Ok(Err(e)) => anyhow::bail!(
                "the metrics store could not write all of its open minutes on the way out \
                 (each one it could not write is lost): {e}"
            ),
            Err(e) => anyhow::bail!("the metrics store's last close panicked: {e}"),
        }
    }
    Ok(())
}

/// Log the authentication posture at startup: whether the bearer gate is armed, and — the
/// important safety net — a loud warning when a listener is bound off-loopback with no gate,
/// which is exactly the "exposed evald with no auth" footgun `SECURITY.md` warns about.
fn log_auth_posture(http: SocketAddr, grpc: Option<SocketAddr>, auth: &Auth) {
    let off_loopback = |a: SocketAddr| !a.ip().is_loopback();
    let exposed = off_loopback(http) || grpc.is_some_and(off_loopback);
    if auth.is_enabled() {
        tracing::info!(
            tokens = auth.token_count(),
            "auth: bearer-token gate ARMED — every request needs Authorization: Bearer <token>"
        );
        if exposed {
            // Bearer over plaintext is only as private as the transport — remind, don't block.
            tracing::info!(
                "auth: a listener is bound off-loopback; terminate TLS at a reverse proxy \
                 (or edgeguard) if the network is untrusted — evald itself does no TLS"
            );
        }
    } else if exposed {
        tracing::warn!(
            http = %http,
            grpc = grpc.map(|g| g.to_string()).unwrap_or_default(),
            "auth: NO authentication and a listener is bound OFF-LOOPBACK — anyone who can \
             reach the port can read/write all spans, scores, and run SQL. Set --auth-token / \
             EVALD_AUTH_TOKEN (or --auth-token-file), or put an authenticating reverse proxy \
             in front. See SECURITY.md."
        );
    } else {
        tracing::info!("auth: none (loopback-only) — the default local posture");
    }
}

/// Heuristic: does `dir` live under a classic ephemeral location (a container tmpfs / scratch),
/// warranting a "your data won't survive a restart" warning? Component-based prefix match against
/// known-ephemeral roots — conservative, so it flags only the obvious cases (`/tmp`, `/var/tmp`,
/// `/dev/shm`, `/run`) and never a real data directory like `/var/lib/evald`.
pub(crate) fn is_ephemeral_path(dir: &std::path::Path) -> bool {
    const EPHEMERAL_ROOTS: &[&str] = &["/tmp", "/var/tmp", "/dev/shm", "/run"];
    EPHEMERAL_ROOTS.iter().any(|root| dir.starts_with(root))
}

#[cfg(test)]
mod onboarding_tests {
    use super::is_ephemeral_path;
    use std::path::Path;

    #[test]
    fn ephemeral_paths_are_flagged_but_real_data_dirs_are_not() {
        assert!(is_ephemeral_path(Path::new("/tmp/evald-data")));
        assert!(is_ephemeral_path(Path::new("/var/tmp/x")));
        assert!(is_ephemeral_path(Path::new("/dev/shm/x")));
        assert!(is_ephemeral_path(Path::new("/run/evald")));
        assert!(!is_ephemeral_path(Path::new("/var/lib/evald")));
        assert!(!is_ephemeral_path(Path::new("/home/user/evald-data")));
        // Component-based prefix: `/tmpfoo` is NOT under `/tmp`, so it isn't flagged.
        assert!(!is_ephemeral_path(Path::new("/tmpfoo")));
    }
}

/// Resolve on Ctrl-C (SIGINT) or, on Unix, SIGTERM, triggering the graceful shutdown of every
/// listener. SIGTERM is what `docker stop`, a Kubernetes pod deletion and systemd send; without
/// it the process ran until the SIGKILL that follows, so nothing drained (the WAL kept every
/// acknowledged span durable regardless, but in-flight requests were cut off).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(err) => {
                tracing::warn!(%err, "could not listen for SIGTERM; only Ctrl-C will drain");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("shutdown signal received — draining");
}

/// `POST /v1/traces` — decode (protobuf or JSON), normalize, durably store.
async fn export_traces(State(store): State<Store>, headers: HeaderMap, body: Bytes) -> Response {
    let is_json = is_json_request(&headers);
    let request = match decode_body::<ExportTraceServiceRequest>(is_json, &body) {
        Ok(req) => req,
        Err(rejected) => return rejected,
    };

    let spans = normalize::normalize_request(&request);
    let count = spans.len();
    log_ingest(request.resource_spans.len(), &spans);
    // `gen_ai.evaluation.result` span events become scores; empty (and free) for the common request.
    let eval_scores = crate::evalevent::extract(&request);

    // Redact, then offload oversized payloads, then the durable append, then the scores: one
    // core for both signals and both doors (`Store::ingest_batch` says why in that order).
    match store.ingest_batch(spans, &eval_scores).await {
        Ok(_) => success_response::<ExportTraceServiceResponse>(is_json),
        Err(err) => store_error_response(err, count),
    }
}

/// `POST /v1/logs` — decode (protobuf or JSON), map the recognised records to spans and scores
/// ([`crate::logs`]), durably store. Replies like `/v1/traces`. A record evald does not keep is
/// still acknowledged: dropping it is the policy, not a failure the exporter should retry.
async fn export_logs(State(store): State<Store>, headers: HeaderMap, body: Bytes) -> Response {
    let is_json = is_json_request(&headers);
    let request = match decode_body::<ExportLogsServiceRequest>(is_json, &body) {
        Ok(req) => req,
        Err(rejected) => return rejected,
    };

    let batch = crate::logs::normalize_logs(&request, store.logs_policy());
    let count = batch.spans.len();
    tracing::info!(
        records = batch.records,
        spans = count,
        scores = batch.scores.len(),
        "ingesting OTLP/HTTP logs"
    );
    match store.ingest_batch(batch.spans, &batch.scores).await {
        Ok(_) => success_response::<ExportLogsServiceResponse>(is_json),
        Err(err) => store_error_response(err, count),
    }
}

/// `POST /v1/metrics` — OTLP/HTTP metrics (protobuf or JSON) into the metrics store
/// ([`crate::mstore`]). A point dropped by policy (its name is not on the allowlist, or it is a
/// staleness marker) is acknowledged; a point refused for a reason the exporter should hear
/// (a cap, late, malformed) is counted in `partial_success`. When the store is off — not
/// asked for, or the directory is still format 1 — the reply says why, as OTLP UNIMPLEMENTED.
async fn export_metrics(State(store): State<Store>, headers: HeaderMap, body: Bytes) -> Response {
    let is_json = is_json_request(&headers);
    let Some(metrics) = store.metrics_store() else {
        let why = store
            .metrics_off_reason()
            .unwrap_or("the metrics store is off in this evald");
        return (StatusCode::NOT_FOUND, format!("evald: {why}\n")).into_response();
    };
    if let Some(err) = store.disk_floor_error() {
        return store_error_response(err, 0);
    }
    let request = match decode_body::<ExportMetricsServiceRequest>(is_json, &body) {
        Ok(req) => req,
        Err(rejected) => return rejected,
    };
    let report = metrics.ingest(&request, crate::mstore::now_unix_nano());
    tracing::info!(
        accepted = report.count(crate::mstore::Outcome::Accepted),
        not_allowed = report.count(crate::mstore::Outcome::NotAllowed),
        rejected = report.rejected(),
        "ingesting OTLP/HTTP metrics"
    );
    metrics_response(is_json, &report)
}

/// The reply to a metrics export: full success, or `partial_success` naming what was refused.
fn metrics_response(is_json: bool, report: &crate::mstore::IngestReport) -> Response {
    if report.rejected() == 0 {
        return success_response::<ExportMetricsServiceResponse>(is_json);
    }
    let reply = ExportMetricsServiceResponse {
        partial_success: Some(ExportMetricsPartialSuccess {
            rejected_data_points: report.rejected() as i64,
            error_message: report.rejection_message(),
        }),
    };
    if is_json {
        match serde_json::to_vec(&reply) {
            Ok(body) => ([(header::CONTENT_TYPE, CT_JSON)], body).into_response(),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("evald: {e}\n")).into_response(),
        }
    } else {
        ([(header::CONTENT_TYPE, CT_PROTOBUF)], reply.encode_to_vec()).into_response()
    }
}

/// The paths an OTLP/HTTP exporter posts to: their errors are OTLP-shaped, whatever produced
/// them (a refusal, the auth gate, or a store that is off).
const OTLP_PATHS: [&str; 3] = ["/v1/traces", "/v1/logs", "/v1/metrics"];

/// `google.rpc.Status`: the body OTLP/HTTP prescribes for every 4xx and 5xx reply.
#[derive(Clone, PartialEq, prost::Message)]
pub struct RpcStatus {
    /// A `google.rpc.Code`. The spec does not have clients act on it; it is for the record.
    #[prost(int32, tag = "1")]
    pub code: i32,
    /// A developer-facing message: what evald said.
    #[prost(string, tag = "2")]
    pub message: String,
}

/// The `google.rpc.Code` closest to an HTTP status.
fn rpc_code(status: StatusCode) -> i32 {
    match status.as_u16() {
        400 | 413 | 415 => 3, // INVALID_ARGUMENT
        401 => 16,            // UNAUTHENTICATED
        403 => 7,             // PERMISSION_DENIED
        404 | 405 => 12,      // UNIMPLEMENTED: this endpoint does not take that
        429 => 8,             // RESOURCE_EXHAUSTED
        500 => 13,            // INTERNAL
        502..=504 => 14,      // UNAVAILABLE
        _ => 2,               // UNKNOWN
    }
}

/// OTLP/HTTP: "The response body for all HTTP 4xx and HTTP 5xx responses MUST be a
/// Protobuf-encoded Status message", and "the server MUST use the same Content-Type in the
/// response as it received in the request" (protobuf, or its JSON mapping). A reply in another
/// format breaks the strict exporters (Java, .NET, PHP) that decode it. Every error on an OTLP
/// path is rewritten here, keeping its status code and headers (`Retry-After`, `WWW-Authenticate`)
/// and carrying its text as the Status message.
async fn otlp_error_envelope(req: Request, next: axum::middleware::Next) -> Response {
    let otlp = OTLP_PATHS.contains(&req.uri().path());
    let is_json = is_json_request(req.headers());
    let resp = next.run(req).await;
    let status = resp.status();
    if !otlp || !(status.is_client_error() || status.is_server_error()) {
        return resp;
    }
    let (mut parts, body) = resp.into_parts();
    let message = axum::body::to_bytes(body, 64 * 1024)
        .await
        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        .unwrap_or_default();
    let message = if message.is_empty() {
        status.canonical_reason().unwrap_or("error").to_string()
    } else {
        message
    };
    let reply = RpcStatus {
        code: rpc_code(status),
        message,
    };
    let (content_type, bytes) = if is_json {
        let json = serde_json::json!({ "code": reply.code, "message": reply.message });
        (CT_JSON, serde_json::to_vec(&json).unwrap_or_default())
    } else {
        (CT_PROTOBUF, reply.encode_to_vec())
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static(content_type),
    );
    Response::from_parts(parts, axum::body::Body::from(bytes))
}

fn is_json_request(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.contains("json"))
}

/// Decode an OTLP export body (protobuf, or OTLP-JSON when `is_json`), or the `400` to reply.
#[allow(clippy::result_large_err)] // the Err is the reply itself, returned at once
fn decode_body<T>(is_json: bool, body: &[u8]) -> Result<T, Response>
where
    T: Message + Default + serde::de::DeserializeOwned,
{
    if is_json {
        decode_otlp_json_as::<T>(body).map_err(|err| {
            tracing::warn!(%err, bytes = body.len(), "rejected: OTLP-JSON decode failed");
            (
                StatusCode::BAD_REQUEST,
                format!("evald: could not decode OTLP-JSON: {err}\n"),
            )
                .into_response()
        })
    } else {
        T::decode(body).map_err(|err| {
            tracing::warn!(%err, bytes = body.len(), "rejected: OTLP protobuf decode failed");
            (
                StatusCode::BAD_REQUEST,
                format!("evald: could not decode OTLP protobuf: {err}\n"),
            )
                .into_response()
        })
    }
}

/// The reply to a store refusal, the same for every ingest route. `count` is the span count,
/// for the log line.
fn store_error_response(err: StoreError, count: usize) -> Response {
    match err {
        StoreError::Backpressure => {
            tracing::warn!(count, "shedding: ingest channel full");
            (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, "1")],
                "evald: overloaded, retry shortly\n",
            )
                .into_response()
        }
        err @ StoreError::DiskFull { .. } => {
            // 503 + Retry-After, not 429: OTLP treats both as retryable, but 429 means
            // "you are sending too fast" and this is not the client's fault or within its
            // power to fix. 503 keeps the exporter retrying — so when an operator frees
            // space or retention runs, the backlog lands instead of having been dropped.
            // Retry-After is generous: a full disk does not clear in a second.
            tracing::error!(%err, count, "refusing ingest: disk floor breached");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::RETRY_AFTER, "30")],
                "evald: out of disk headroom, retry later\n",
            )
                .into_response()
        }
        err => {
            tracing::error!(%err, count, "store write failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "evald: store unavailable\n",
            )
                .into_response()
        }
    }
}

/// `GET /v1/spans?trace_id=&limit=` — recent spans, most-recent-first.
#[derive(serde::Deserialize)]
struct SpansQuery {
    trace_id: Option<String>,
    limit: Option<usize>,
}

/// A span as returned by the read APIs: the normalized span plus a computed
/// `usage_missing` diagnostic. The diagnostic is derived (not stored), so it is identical
/// for hot- and cold-tier spans and adds no Parquet column. Absent (via
/// `skip_serializing_if`) for non-LLM spans and LLM spans that DO carry usage, so the
/// wire shape is unchanged for the common case and only the flagged spans grow a key.
#[derive(serde::Serialize)]
struct SpanView {
    #[serde(flatten)]
    span: NormalizedSpan,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage_missing: Option<UsageMissingReason>,
    /// Set only on the full-trace read: this span's `parent_span_id` references a span that
    /// is NOT present in the trace — broken nesting, the usual signature of a dropped or
    /// sampled-out intermediate span (the recurring "my trace tree has holes / orphaned
    /// spans" pain). Absent on `/v1/spans` (a paged read where a missing parent may simply
    /// be on another page) and absent for well-formed spans, so the wire shape is unchanged
    /// for the healthy case.
    #[serde(skip_serializing_if = "Option::is_none")]
    orphan_parent: Option<bool>,
}

impl From<NormalizedSpan> for SpanView {
    fn from(span: NormalizedSpan) -> Self {
        let usage_missing = span.usage_missing();
        SpanView {
            span,
            usage_missing,
            orphan_parent: None,
        }
    }
}

fn views(spans: Vec<NormalizedSpan>) -> Vec<SpanView> {
    spans.into_iter().map(SpanView::from).collect()
}

/// Build span views WITH full-trace context so the broken-nesting diagnostic can be
/// computed: a span whose `parent_span_id` points at a span absent from `spans` is flagged
/// `orphan_parent`. Only sound when `spans` is a COMPLETE trace (the `/v1/traces/{id}`
/// read); on a partial/paged read a dangling parent could just be elsewhere, so `views()`
/// is used there instead.
fn views_in_trace(spans: Vec<NormalizedSpan>) -> Vec<SpanView> {
    let present: HashSet<String> = spans.iter().map(|s| s.span_id.clone()).collect();
    spans
        .into_iter()
        .map(|s| {
            let orphan = s
                .parent_span_id
                .as_deref()
                .is_some_and(|p| !present.contains(p));
            let mut view = SpanView::from(s);
            if orphan {
                view.orphan_parent = Some(true);
            }
            view
        })
        .collect()
}

/// Run a blocking `Store` read (`query`/`trace`/`trace_rollup`, any of which can hit
/// `cold::read_block`, direct Parquet I/O) on the blocking pool instead of inline on the async
/// handler's Tokio worker, so a cold-tier scan can't monopolize that worker. A panicked blocking
/// task is mapped to an `io::Error` so callers can still funnel it through the existing
/// `query_error` path.
async fn query_blocking<T, F>(f: F) -> std::io::Result<T>
where
    F: FnOnce() -> std::io::Result<T> + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(result) => result,
        Err(join_err) => Err(std::io::Error::other(join_err)),
    }
}

/// Handle `GET /v1/spans` — recent spans (optionally filtered by `trace_id`).
async fn get_spans(State(store): State<Store>, Query(q): Query<SpansQuery>) -> Response {
    let limit = q
        .limit
        .unwrap_or(DEFAULT_SPAN_LIMIT)
        .clamp(1, MAX_SPAN_LIMIT);
    let trace_id = q.trace_id.clone();
    match query_blocking(move || store.query(trace_id.as_deref(), limit)).await {
        Ok(spans) => Json(views(spans)).into_response(),
        Err(err) => query_error(err),
    }
}

/// `GET /v1/traces/{trace_id}` — all spans of one trace, in arrival order.
async fn get_trace(State(store): State<Store>, AxPath(trace_id): AxPath<String>) -> Response {
    match query_blocking(move || store.trace(&trace_id)).await {
        Ok(spans) if spans.is_empty() => {
            (StatusCode::NOT_FOUND, "evald: no spans for that trace_id\n").into_response()
        }
        // Full-trace context is available here, so flag broken parent nesting (orphaned
        // spans) — the one diagnostic that needs the complete span set to compute.
        Ok(spans) => Json(views_in_trace(spans)).into_response(),
        Err(err) => query_error(err),
    }
}

/// `GET /v1/sessions?limit=` — the most recently active sessions, rolled up as
/// [`get_session`] rolls up one. What `evald sessions` prints, for a store a running server
/// holds (the CLI cannot open it then: the store's lock is exclusive).
#[derive(serde::Deserialize)]
struct SessionsQuery {
    limit: Option<usize>,
}

async fn list_sessions(State(store): State<Store>, Query(q): Query<SessionsQuery>) -> Response {
    let limit = q.limit.unwrap_or(20).min(1000);
    let scanned = match query_blocking(move || store.query(None, SESSION_SCAN_CAP)).await {
        Ok(spans) => spans,
        Err(err) => return query_error(err),
    };
    let truncated = scanned.len() >= SESSION_SCAN_CAP;
    let mut rows = crate::sessions::rollups(&scanned, truncated);
    rows.truncate(limit);
    Json(rows).into_response()
}

/// `GET /v1/sessions/{session_id}` — one session rolled up: spans, traces, cost, tokens, wall
/// time, LLM and tool calls and their failures, models and tools ([`crate::sessions`]).
async fn get_session(State(store): State<Store>, AxPath(session_id): AxPath<String>) -> Response {
    let scanned = match query_blocking(move || store.query(None, SESSION_SCAN_CAP)).await {
        Ok(spans) => spans,
        Err(err) => return query_error(err),
    };
    let truncated = scanned.len() >= SESSION_SCAN_CAP;
    match crate::sessions::rollup(&scanned, &session_id, truncated) {
        Some(r) => Json(r).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            "evald: no spans for that session_id\n",
        )
            .into_response(),
    }
}

/// `GET /v1/stats` — ingest-pipeline load: hot-tier backlog, channel depth, cumulative
/// sheds, and whether ingest is currently shedding. The signal an operator needs to see the
/// store approaching its shed threshold before it starts returning 429s.
async fn get_stats(State(store): State<Store>) -> Response {
    Json(store.ingest_stats()).into_response()
}

/// `GET /v1/traces/{trace_id}/scores` — the trace's scores, measured or rolled up from its
/// spans.
///
/// This is the answer to "what did this trace score", which for a multi-span agent trace
/// `GET /v1/scores?trace_id=…` cannot give: that endpoint returns only scores stated about
/// the trace itself, so a trace whose every span is scored reads as unscored. Each entry
/// says whether it was `measured` or derived, and a derived one carries the function, the
/// contributor count and the span ids behind it. A name nothing carries is simply absent —
/// never a fabricated `0`. See [`crate::rollup`] for the full semantics.
async fn get_trace_rollup(
    State(store): State<Store>,
    AxPath(trace_id): AxPath<String>,
) -> Response {
    // On the blocking pool for the same reason `/v1/traces/{id}` is, only more so: this
    // reads the whole trace — cold Parquet blocks included — AND walks the score table,
    // then rolls up. Inline on a Tokio worker, one rollup over a trace whose spans have
    // aged into cold storage stalls every other request that worker is driving.
    match query_blocking(move || store.trace_rollup(&trace_id)).await {
        Ok(scores) => Json(scores).into_response(),
        Err(err) => query_error(err),
    }
}

/// `GET /metrics` — the Prometheus scrape surface (text exposition format 0.0.4).
async fn get_metrics(State(store): State<Store>) -> Response {
    (
        [(header::CONTENT_TYPE, crate::metrics::CONTENT_TYPE)],
        crate::metrics::render(&store),
    )
        .into_response()
}

/// `GET /healthz` — liveness. Always `200` while the process serves requests.
async fn healthz() -> Response {
    (StatusCode::OK, "ok\n").into_response()
}

/// `GET /readyz` — readiness. `200 ready` normally; `503` once the writer task is gone, at
/// which point no span can be made durable and this node should stop receiving traffic.
async fn readyz(State(store): State<Store>) -> Response {
    if store.writer_is_alive() {
        (StatusCode::OK, "ready\n").into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "evald: not ready — the store writer is not running\n",
        )
            .into_response()
    }
}

/// `GET /v1/meta` — the edition/capability handshake the embedded console reads once at
/// boot to decide which surfaces to render. The OSS node is a single local store: no fleet,
/// no tenants. `judge` reflects whether this build can make an outbound LLM-judge call (the
/// `judge` cargo feature) so the console can label BYO-key vs offline. The EE `fleet_query`
/// node serves the SAME console bytes but answers this route with `edition:"ee", fleet:true`,
/// which is how one embedded SPA lights up the Fleet · EE nav group only where it applies.
async fn get_meta() -> Response {
    Json(serde_json::json!({
        "edition": "oss",
        "fleet": false,
        "judge": cfg!(feature = "judge"),
        "version": env!("CARGO_PKG_VERSION"),
        // The price table deriving `cost_usd` right now (`--price-table` lays a file over the
        // built-in baseline). Per span, nothing records it; per block, `evald.price_tables` does.
        "price_table": crate::price::current().version.clone(),
        // The semantic-conventions release the span mapping is written against.
        "semconv": crate::normalize::SEMCONV_VERSION,
    }))
    .into_response()
}

/// `GET /v1/blobs/{key}` — fetch an offloaded payload by the key in an `evald-blob:<key>`
/// reference. Returns the raw bytes (`application/octet-stream`), or `404` for an unknown /
/// malformed key. Bytes are opaque on purpose — the offload treats a payload as a blob, not
/// tokenizable text — so the caller renders/decodes as it sees fit.
/// `POST /mcp`: one MCP message (or a batch) in, its reply out as JSON (the Streamable HTTP
/// transport without the optional event stream; [`crate::mcp`]). A notification is `202` with no
/// body. A browser page on another origin is refused (`403`), so a site you visit cannot drive a
/// local evald through your browser (DNS rebinding); a client that sends no `Origin`, as agents
/// and CLIs do not, is not affected.
async fn post_mcp(
    State(store): State<Store>,
    grant: Option<axum::Extension<crate::mcp::Grant>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(origin) = headers.get(header::ORIGIN) {
        if !mcp_origin_allowed(origin.to_str().unwrap_or("")) {
            return (
                StatusCode::FORBIDDEN,
                "evald: MCP requests from another origin are refused\n",
            )
                .into_response();
        }
    }
    let grant = grant.map(|g| g.0).unwrap_or_default();
    let msg: Json2 = match serde_json::from_slice(&body) {
        Ok(m) => m,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(crate::mcp::parse_error(&e.to_string())),
            )
                .into_response()
        }
    };
    match crate::mcp::handle(&store, &grant, msg).await {
        Some(reply) => axum::Json(reply).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

/// `GET` / `DELETE /mcp`: this server keeps no stream and no session to open or close.
async fn mcp_no_stream() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "POST")],
        "evald: POST MCP messages to /mcp; there is no event stream or session\n",
    )
        .into_response()
}

/// An `Origin` may drive `/mcp` only when it is a loopback address. Matching it against the
/// request's `Host` would prove nothing: under DNS rebinding the page's own name resolves to
/// this server, and the browser sends that name as both (`Origin: http://evil.example:4318`,
/// `Host: evil.example:4318`). No page evald serves calls `/mcp`.
fn mcp_origin_allowed(origin: &str) -> bool {
    let Some(rest) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    let hostname = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => authority.split(':').next().unwrap_or(""),
    };
    matches!(hostname, "localhost" | "127.0.0.1" | "::1")
}

async fn get_blob(State(store): State<Store>, AxPath(key): AxPath<String>) -> Response {
    match store.get_blob(&key) {
        Ok(Some(bytes)) => {
            ([(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response()
        }
        Ok(None) => (StatusCode::NOT_FOUND, "evald: no such blob\n").into_response(),
        Err(err) => query_error(err),
    }
}

/// Map a store read error to a `500` response (logging the cause).
fn query_error(err: std::io::Error) -> Response {
    tracing::error!(%err, "query failed reading the store");
    (StatusCode::INTERNAL_SERVER_ERROR, "evald: query failed\n").into_response()
}

// --- scores (PoC step 5) ---------------------------------------------------------

/// Body of `POST /v1/scores` — a single score or an array. evald-native shape.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum ScoresBody {
    One(Box<ScoreInput>),
    Many(Vec<ScoreInput>),
}

/// One evald-native score as posted. Exactly one target id (span preferred) is required,
/// plus a value (`value` as number/string/bool, or explicit `num_value`/`str_value`).
#[derive(serde::Deserialize)]
struct ScoreInput {
    id: Option<String>,
    trace_id: Option<String>,
    span_id: Option<String>,
    session_id: Option<String>,
    run_id: Option<String>,
    name: String,
    value: Option<serde_json::Value>,
    num_value: Option<f64>,
    str_value: Option<String>,
    data_type: Option<DataType>,
    source: Option<ScoreSource>,
    comment: Option<String>,
    config_id: Option<String>,
    /// Who gave a human label ([`Score::reviewer`]).
    reviewer: Option<String>,
    ts_unix_nano: Option<u64>,
}

/// `POST /v1/scores` — upsert one or many scores. Returns the stored ids and a `join`
/// summary of how their targets matched stored spans/traces; `?strict=true` rejects a batch
/// that references a provably-missing span/trace instead of storing an orphaned score.
async fn post_scores(
    State(store): State<Store>,
    Query(q): Query<StrictQuery>,
    body: Bytes,
) -> Response {
    let parsed: ScoresBody = match serde_json::from_slice(&body) {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("evald: invalid score body: {e}\n"),
            )
                .into_response()
        }
    };
    let inputs = match parsed {
        ScoresBody::One(s) => vec![*s],
        ScoresBody::Many(v) => v,
    };

    let mut scores = Vec::with_capacity(inputs.len());
    let mut hints: Vec<Option<String>> = Vec::with_capacity(inputs.len());
    for input in inputs {
        let hint = input.trace_id.clone();
        match resolve_score(input, ScoreSource::Api) {
            Ok(s) => {
                scores.push(s);
                hints.push(hint);
            }
            Err(msg) => {
                return (StatusCode::BAD_REQUEST, format!("evald: {msg}\n")).into_response()
            }
        }
    }

    let items: Vec<(ScoreTarget, Option<String>)> = scores
        .iter()
        .zip(hints)
        .map(|(s, hint)| (s.target.clone(), hint))
        .collect();
    let (_statuses, summary) = validate_targets(&store, &items);
    let join = summary.to_json(scores.len());
    if q.strict && summary.unmatched > 0 {
        tracing::warn!(
            unmatched = summary.unmatched,
            "rejecting scores: dangling targets"
        );
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({ "error": "dangling score target(s)", "join": join })),
        )
            .into_response();
    }
    if summary.unmatched > 0 {
        tracing::warn!(
            unmatched = summary.unmatched,
            "stored scores with dangling targets"
        );
    }

    let ids: Vec<&str> = scores.iter().map(|s| s.id.as_str()).collect();
    match store.put_scores(&scores) {
        Ok(()) => (
            StatusCode::CREATED,
            Json(serde_json::json!({ "ids": ids, "join": join })),
        )
            .into_response(),
        Err(err) => {
            tracing::error!(%err, "failed to store scores");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "evald: could not store scores\n",
            )
                .into_response()
        }
    }
}

/// `GET /v1/scores?span_id=&trace_id=&session_id=&run_id=&limit=` — scores for a target,
/// or recent scores across all targets when no target is given.
#[derive(serde::Deserialize)]
struct ScoresQuery {
    trace_id: Option<String>,
    span_id: Option<String>,
    session_id: Option<String>,
    run_id: Option<String>,
    limit: Option<usize>,
}

/// Handle `GET /v1/scores` — scores for a target, or recent scores when none is given.
async fn get_scores(State(store): State<Store>, Query(q): Query<ScoresQuery>) -> Response {
    let target = target_from_parts(
        q.span_id.as_deref(),
        q.trace_id.as_deref(),
        q.session_id.as_deref(),
        q.run_id.as_deref(),
    );
    let result = match target {
        Some(t) => store.scores_for_target(&t),
        None => store.list_scores(
            q.limit
                .unwrap_or(DEFAULT_SPAN_LIMIT)
                .clamp(1, MAX_SPAN_LIMIT),
        ),
    };
    match result {
        Ok(scores) => Json(scores).into_response(),
        Err(err) => query_error(err),
    }
}

/// `GET /v1/scores/{id}` — a single score, or 404.
async fn get_score_by_id(State(store): State<Store>, AxPath(id): AxPath<String>) -> Response {
    match store.get_score(&id) {
        Ok(Some(score)) => Json(score).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "evald: no score with that id\n").into_response(),
        Err(err) => query_error(err),
    }
}

// --- SQL query (PoC step 8) ------------------------------------------------------

/// Body of `POST /v1/sql` — a read-only SQL query (`spans` ∪ `scores` tables) + a row cap.
#[derive(serde::Deserialize)]
struct SqlBody {
    sql: String,
    limit: Option<usize>,
}

/// `POST /v1/sql` — run DataFusion SQL over the cold Parquet blocks + the score store and
/// return `{ columns, rows, row_count, truncated }`. A non-read statement or a planning
/// error is a `400` with the message (so the SPA's SQL console can show it).
///
/// Posture: read-only (the [`crate::sql`] guard rejects writes / `EXPLAIN ANALYZE`), but
/// like the rest of the API it has **no authentication** and `evald serve` binds
/// **loopback** by default (`127.0.0.1:4318`). Treat it as untrusted-input-on-a-trusted-
/// network — fine for the laptop / locked-down-CI threat model; put it behind a proxy with
/// authz, and consider the full-scan cost, before exposing `:4318` on a shared network.
async fn post_sql(State(store): State<Store>, body: Bytes) -> Response {
    let req: SqlBody = match serde_json::from_slice(&body) {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("evald: invalid SQL request body (expected {{\"sql\":\"…\"}}): {e}\n"),
            )
                .into_response()
        }
    };
    let limit = req
        .limit
        .unwrap_or(DEFAULT_SQL_LIMIT)
        .clamp(1, MAX_SQL_LIMIT);
    match crate::sql::query(&store, &req.sql, limit).await {
        Ok(resp) => Json(resp).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, format!("evald: SQL error: {e}\n")).into_response(),
    }
}

/// Set on a request the bearer gate let through: it carried a valid token.
#[derive(Debug, Clone, Copy)]
struct Authenticated;

/// Middleware: a browser write (any method but `GET` / `HEAD` / `OPTIONS`) from a page on another
/// site is refused with `403` ([`browser_write_allowed`]), on every route. With the bearer
/// gate off, a page you visit could otherwise make your browser post spans, scores, labels or
/// SQL to a local evald: a `text/plain` POST needs no CORS preflight. evald answers no CORS, so
/// no client that works across origins today is turned away.
async fn refuse_cross_site_writes(req: Request, next: Next) -> Response {
    if matches!(
        *req.method(),
        axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
    ) {
        return next.run(req).await;
    }
    let authenticated = req.extensions().get::<Authenticated>().is_some();
    if !browser_write_allowed(req.headers(), authenticated) {
        return cross_site_refused();
    }
    next.run(req).await
}

/// Whether a browser may make this write.
/// - A request that passed the bearer gate: a page on another site cannot hold the token, and
///   cannot send `Authorization` across origins without a preflight evald does not answer.
/// - Otherwise: no `Origin` (a CLI, curl, an agent); a loopback `Origin`; or the page evald
///   serves, whose `Origin` is the `Host` asked for, when that host is a loopback name or an
///   IP address. A matching DNS name is not enough without the gate: under DNS rebinding an
///   attacker's name resolves to this server and the browser sends it as both.
fn browser_write_allowed(headers: &HeaderMap, authenticated: bool) -> bool {
    if authenticated {
        return true;
    }
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let origin = origin.to_str().unwrap_or("");
    if mcp_origin_allowed(origin) {
        return true;
    }
    let authority = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .map(|rest| rest.split('/').next().unwrap_or(""));
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    let (Some(a), Some(h)) = (authority, host) else {
        return false;
    };
    if a.is_empty() || !a.eq_ignore_ascii_case(h) {
        return false;
    }
    let name = match h.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => h.rsplit_once(':').map_or(h, |(n, _)| n),
    };
    crate::egress::is_loopback_host(name) || name.parse::<std::net::IpAddr>().is_ok()
}

fn cross_site_refused() -> Response {
    (
        StatusCode::FORBIDDEN,
        "evald: a write from a page on another site is refused\n",
    )
        .into_response()
}

/// `POST /v1/review/queue` — the queue `evald review` labels: a [`crate::review::Spec`] in, a
/// [`crate::review::Queue`] out, as the reviewer named in it sees it.
async fn post_review_queue(State(store): State<Store>, body: Bytes) -> Response {
    let spec: crate::review::Spec = match serde_json::from_slice(&body) {
        Ok(s) => s,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("evald: invalid review queue body: {e}\n"),
            )
                .into_response()
        }
    };
    match crate::review::queue(&store, &spec).await {
        Ok(q) => Json(q).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            format!("evald: review queue: {e:#}\n"),
        )
            .into_response(),
    }
}

#[derive(serde::Deserialize)]
struct EvalRunsQuery {
    limit: Option<usize>,
}

/// `GET /v1/eval/runs` — the eval runs in this data directory, newest first: each one's
/// manifest (name, dataset, item count and hash) and evaluator means. `?limit=`, 50 by default,
/// at most 500.
async fn list_eval_runs(State(store): State<Store>, Query(q): Query<EvalRunsQuery>) -> Response {
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    match crate::eval::list_runs(&store, limit).await {
        Ok(runs) => Json(runs).into_response(),
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "listing eval runs failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "evald: listing eval runs failed\n",
            )
                .into_response()
        }
    }
}

#[derive(serde::Deserialize)]
struct EvalCompareQuery {
    a: Option<String>,
    b: Option<String>,
    alpha: Option<f64>,
    tolerance: Option<f64>,
    significance: Option<bool>,
}

/// `GET /v1/eval/compare?a=<run>&b=<run>` — run B against run A: the document
/// `eval compare --json` writes, and under `items` each evaluator's items both runs scored,
/// worst change first, with the span, trace or session each one is.
///
/// `b` defaults to the newest run, and `a` to the run before it of the same eval (as
/// `eval compare previous` finds it). The verdict, `passed`, is
/// `eval compare --fail-on-regression --significance` at `alpha` (0.05) and `tolerance` (0);
/// `significance=false` gates on any drop past the tolerance instead.
async fn eval_compare(State(store): State<Store>, Query(q): Query<EvalCompareQuery>) -> Response {
    let bad = |why: String| (StatusCode::BAD_REQUEST, format!("evald: {why}\n")).into_response();
    let missing = |why: String| (StatusCode::NOT_FOUND, format!("evald: {why}\n")).into_response();
    let failed = |e: anyhow::Error| {
        tracing::error!(error = %format!("{e:#}"), "comparing eval runs failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "evald: comparing the runs failed\n",
        )
            .into_response()
    };
    let alpha = q.alpha.unwrap_or(0.05);
    if !(alpha > 0.0 && alpha < 1.0) {
        return bad(format!("alpha is between 0 and 1, not {alpha}"));
    }
    let tolerance = q.tolerance.unwrap_or(0.0);
    if !(tolerance.is_finite() && tolerance >= 0.0) {
        return bad(format!("tolerance is 0 or more, not {tolerance}"));
    }
    let given = |r: Option<String>| r.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let b = match given(q.b) {
        Some(b) => b,
        None => match crate::eval::list_runs(&store, 1).await {
            Ok(runs) => match runs.into_iter().next() {
                Some(r) => r.run_id,
                None => return missing("no eval runs in this data directory yet".into()),
            },
            Err(e) => return failed(e),
        },
    };
    let a = match given(q.a) {
        Some(a) => a,
        None => match crate::eval::previous_run(&store, &b).await {
            Ok(Some(a)) => a,
            Ok(None) => {
                return missing(format!(
                    "run {b} is the first run of its eval here: name run A"
                ))
            }
            Err(e) => return missing(format!("{e}")),
        },
    };
    for run in [&a, &b] {
        match crate::eval::is_scored(&store, run) {
            Ok(true) => {}
            Ok(false) => return missing(crate::eval::unscored_reason(&store, run)),
            Err(e) => return failed(e),
        }
    }
    let opts = crate::eval::CompareOpts {
        fail_on_regression: true,
        tolerance,
        significance: q.significance.unwrap_or(true),
        alpha,
        non_inferior_margin: None,
        reprice: false,
        same_dataset: false,
    };
    let report = match crate::eval::compare_runs(&store, &a, &b, alpha) {
        Ok(r) => r,
        Err(e) => return failed(e),
    };
    let items = match crate::eval::item_pairs(&store, &a, &b).await {
        Ok(i) => i,
        Err(e) => return failed(e),
    };
    let passed = crate::eval::passes(&report, &opts);
    let mut doc = crate::report::compare(&report, &opts, passed);
    doc["items"] = items
        .into_iter()
        .map(|(name, paired)| {
            let v = match paired {
                Ok(p) => serde_json::to_value(p).unwrap_or_default(),
                Err(why) => serde_json::json!({ "error": why }),
            };
            (name, v)
        })
        .collect::<serde_json::Map<_, _>>()
        .into();
    Json(doc).into_response()
}

/// `GET /v1/datasets` — the datasets under `<data_dir>/datasets/`, by name, with the item count
/// and hash from each one's manifest.
async fn list_datasets(State(store): State<Store>) -> Response {
    let dir = store.data_dir().to_path_buf();
    match tokio::task::spawn_blocking(move || crate::dataset::list_named(&dir)).await {
        Ok(Ok(list)) => Json(list).into_response(),
        Ok(Err(e)) => {
            tracing::error!(error = %format!("{e:#}"), "listing datasets failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "evald: listing the datasets failed\n",
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "listing datasets panicked");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// `GET /v1/queries` — the saved queries ([`crate::queries`]), by name, each with its SQL.
async fn list_queries(State(store): State<Store>) -> Response {
    let dir = store.data_dir().to_path_buf();
    match tokio::task::spawn_blocking(move || crate::queries::list(&dir)).await {
        Ok(Ok(list)) => Json(list).into_response(),
        Ok(Err(e)) => {
            tracing::error!(error = %format!("{e:#}"), "listing saved queries failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "evald: listing the saved queries failed\n",
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "listing saved queries panicked");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

#[derive(serde::Deserialize)]
struct QueryBody {
    sql: String,
}

/// `PUT /v1/queries/{name}` — save `{"sql": "…"}` as `name`, replacing a query of that name. A
/// query must be one read-only statement, as `POST /v1/sql` requires: `201` when the name is
/// new, `200` when it replaced one, `400` for a name or a query that is not one.
async fn put_query(
    State(store): State<Store>,
    AxPath(name): AxPath<String>,
    body: Bytes,
) -> Response {
    let req: QueryBody = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("evald: invalid query body: {e}\n"),
            )
                .into_response()
        }
    };
    let dir = store.data_dir().to_path_buf();
    match tokio::task::spawn_blocking(move || crate::queries::save(&dir, &name, &req.sql)).await {
        Ok(Ok((saved_as, created))) => {
            let status = if created {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            // The name it is saved and listed under, which leads back to its file.
            (status, Json(serde_json::json!({ "name": saved_as }))).into_response()
        }
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, format!("evald: {e}\n")).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "saving a query panicked");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// `DELETE /v1/queries/{name}` — `204`, or `404` when there is no such query.
async fn delete_query(State(store): State<Store>, AxPath(name): AxPath<String>) -> Response {
    let dir = store.data_dir().to_path_buf();
    match tokio::task::spawn_blocking(move || crate::queries::remove(&dir, &name)).await {
        Ok(Ok(true)) => StatusCode::NO_CONTENT.into_response(),
        Ok(Ok(false)) => (StatusCode::NOT_FOUND, "evald: no such saved query\n").into_response(),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, format!("evald: {e}\n")).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "deleting a query panicked");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// The most items one `POST /v1/datasets/{name}/items` adds.
const DATASET_POST_MAX: usize = 10_000;

#[derive(serde::Deserialize)]
struct DatasetItemsBody {
    items: Vec<crate::eval::DatasetItem>,
    /// Leave out an item already in the dataset (default `true`): for a session, the session.
    #[serde(default = "dedupe_default")]
    dedupe: bool,
}

fn dedupe_default() -> bool {
    true
}

/// What a write recorded about its items: how many, and the first few they name.
fn items_detail(items: &[crate::eval::DatasetItem]) -> String {
    let named: Vec<&str> = items
        .iter()
        .filter_map(|i| {
            i.session_id
                .as_deref()
                .or(i.trace_id.as_deref())
                .or(i.span_id.as_deref())
        })
        .take(5)
        .collect();
    let more = items.len().saturating_sub(named.len());
    match (named.is_empty(), more) {
        (true, _) => format!("{} item(s) over HTTP", items.len()),
        (false, 0) => format!("{} item(s) over HTTP: {}", items.len(), named.join(", ")),
        (false, more) => format!(
            "{} item(s) over HTTP: {} and {more} more",
            items.len(),
            named.join(", ")
        ),
    }
}

/// `POST /v1/datasets/{name}/items` — add items to `<data_dir>/datasets/<name>.jsonl` (made if
/// it is not there) and refresh its manifest, recording the request as a source of kind `ui`.
/// The console's Sessions view adds sessions this way: `{"items":[{"session_id":"…"}]}`. The
/// same write as `evald dataset from-sql --append` and MCP `add_to_dataset`.
async fn post_dataset_items(
    State(store): State<Store>,
    AxPath(name): AxPath<String>,
    body: Bytes,
) -> Response {
    let bad = |why: String| (StatusCode::BAD_REQUEST, format!("evald: {why}\n")).into_response();
    if let Err(e) = crate::dataset::named_path(store.data_dir(), &name) {
        return bad(format!("{e}"));
    }
    let req: DatasetItemsBody = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return bad(format!("invalid dataset items body: {e}")),
    };
    if req.items.is_empty() {
        return bad("no items to add".into());
    }
    if req.items.len() > DATASET_POST_MAX {
        return bad(format!(
            "{} items: at most {DATASET_POST_MAX} in one request",
            req.items.len()
        ));
    }
    let source = crate::dataset::version::Source::now("ui", items_detail(&req.items));
    // The name as given: `add_named` resolves it once, and the reply names the file it wrote.
    match crate::dataset::add_named(
        store.data_dir(),
        &name,
        req.items,
        crate::dataset::version::WriteMode::Append,
        req.dedupe,
        source,
    )
    .await
    {
        Ok((path, r)) => (
            StatusCode::CREATED,
            Json(serde_json::json!({
                "dataset": crate::dataset::name_of(&path),
                "path": format!(
                    "{}/{}",
                    crate::dataset::DIR,
                    path.file_name().and_then(|n| n.to_str()).unwrap_or_default()
                ),
                "added": r.added,
                "duplicates": r.duplicates,
                "total": r.total,
                "hash": r.hash,
            })),
        )
            .into_response(),
        Err(e) => {
            tracing::error!(dataset = %name, error = %format!("{e:#}"), "adding to a dataset failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "evald: adding to the dataset failed\n",
            )
                .into_response()
        }
    }
}

/// `POST /v1/review/labels` — one reviewer's labels on one target, checked against the
/// rubric they answer, stored as human scores. `201 {"ids": [...]}`.
async fn post_review_labels(State(store): State<Store>, body: Bytes) -> Response {
    let req: crate::review::LabelRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("evald: invalid review label body: {e}\n"),
            )
                .into_response()
        }
    };
    let scores = match req.scores(now_unix_nano()) {
        Ok(s) => s,
        Err(why) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("evald: review label: {why}\n"),
            )
                .into_response()
        }
    };
    if let Err(e) = store.put_scores(&scores) {
        tracing::error!(error = %e, "storing review labels failed");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "evald: storing the labels failed\n",
        )
            .into_response();
    }
    let ids: Vec<String> = scores.into_iter().map(|s| s.id).collect();
    (StatusCode::CREATED, Json(serde_json::json!({ "ids": ids }))).into_response()
}

/// Phoenix-compatible span-annotation envelope: `{ "data": [ { ... } ] }`.
#[derive(serde::Deserialize)]
struct SpanAnnotationsBody {
    data: Vec<SpanAnnotation>,
}

#[derive(serde::Deserialize)]
struct SpanAnnotation {
    span_id: String,
    name: String,
    annotator_kind: Option<String>, // HUMAN | LLM | CODE
    result: Option<AnnotationResult>,
    /// Optional dedup/upsert key (Phoenix semantics).
    identifier: Option<String>,
    /// Phoenix's free-form metadata. Only `reviewer` is read: it becomes the label's
    /// [`Score::reviewer`].
    metadata: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(serde::Deserialize)]
struct AnnotationResult {
    label: Option<String>,
    score: Option<f64>,
    explanation: Option<String>,
}

/// `POST /v1/span_annotations` — Phoenix-compatible. Maps each annotation onto a [`Score`]
/// targeting its span and returns `{ "data": [ { "id": ... } ] }`.
async fn post_span_annotations(
    State(store): State<Store>,
    Query(q): Query<StrictQuery>,
    body: Bytes,
) -> Response {
    let parsed: SpanAnnotationsBody = match serde_json::from_slice(&body) {
        Ok(b) => b,
        Err(e) => {
            // Phoenix (FastAPI) answers a malformed payload with 422 + a `{"detail":[...]}`
            // body, not 400 + text. Mirror that shape so a Phoenix client's error handling
            // (which reads `detail`) works unchanged against evald.
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({
                    "detail": [{
                        "loc": ["body"],
                        "msg": format!("invalid span_annotations body (expected {{\"data\":[...]}}): {e}"),
                        "type": "value_error",
                    }]
                })),
            )
                .into_response();
        }
    };

    let now = now_unix_nano();
    let mut scores = Vec::with_capacity(parsed.data.len());
    for a in parsed.data {
        let r = a.result.unwrap_or(AnnotationResult {
            label: None,
            score: None,
            explanation: None,
        });
        // Upsert by a stable id when an identifier is supplied; else a fresh uuid.
        let id = match &a.identifier {
            Some(ident) if !ident.is_empty() => format!("{}:{}:{}", a.span_id, a.name, ident),
            _ => uuid::Uuid::new_v4().to_string(),
        };
        let data_type = if r.score.is_some() {
            DataType::Numeric
        } else if r.label.is_some() {
            DataType::Categorical
        } else {
            DataType::Text
        };
        let source = match a.annotator_kind.as_deref() {
            Some("HUMAN") => ScoreSource::Human,
            _ => ScoreSource::Eval, // LLM / CODE / unspecified
        };
        let reviewer = a
            .metadata
            .as_ref()
            .and_then(|m| m.get("reviewer"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(str::to_string);
        scores.push(Score {
            reviewer,
            id,
            target: ScoreTarget::Span(a.span_id),
            name: a.name,
            num_value: r.score,
            str_value: r.label,
            data_type,
            source,
            comment: r.explanation,
            config_id: None,
            agg_stats: None,
            ts_unix_nano: now,
        });
    }

    // Validate each annotation's span against the store. Annotations carry only a span id
    // (no trace hint), so this is authoritative for hot-tier spans and Unverified otherwise.
    let items: Vec<(ScoreTarget, Option<String>)> =
        scores.iter().map(|s| (s.target.clone(), None)).collect();
    let (_statuses, summary) = validate_targets(&store, &items);
    let join = summary.to_json(scores.len());
    if q.strict && summary.unmatched > 0 {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "detail": [{
                    "loc": ["body", "data"],
                    "msg": format!("{} annotation(s) reference a span not found in the store", summary.unmatched),
                    "type": "value_error",
                }],
                "join": join,
            })),
        )
            .into_response();
    }
    if summary.unmatched > 0 {
        tracing::warn!(
            unmatched = summary.unmatched,
            "stored annotations with dangling spans"
        );
    }

    let ids: Vec<serde_json::Value> = scores
        .iter()
        .map(|s| serde_json::json!({ "id": s.id }))
        .collect();
    match store.put_scores(&scores) {
        Ok(()) => Json(serde_json::json!({ "data": ids, "join": join })).into_response(),
        Err(err) => {
            tracing::error!(%err, "failed to store span annotations");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "evald: could not store annotations\n",
            )
                .into_response()
        }
    }
}

// --- span-join validation (top-20 QW #4) -----------------------------------------
//
// A score/annotation references a span/trace by id. When the id is wrong or the span was
// never ingested, the write still succeeds and the eval/annotation is quietly orphaned —
// the confirmed Phoenix footgun where an id-mismatch is only surfaced with `sync=True`.
// Here every write validates its targets against the store and returns a `join` summary;
// `?strict=true` rejects a batch that references a *provably* missing span/trace.

/// `?strict=true` toggles reject-on-dangling for the score/annotation write paths.
#[derive(serde::Deserialize)]
struct StrictQuery {
    #[serde(default)]
    strict: bool,
}

/// How one score's target matched against stored spans/traces.
#[derive(Clone, Copy, PartialEq, Eq)]
enum JoinStatus {
    /// The referenced span/trace exists.
    Matched,
    /// Provably absent — the trace has no spans, or the span id is not in its (known) trace.
    Unmatched,
    /// Could not be confirmed cheaply (span id given without a trace_id, so only the hot
    /// tier was checked). Never blocks, even in strict mode — absence isn't proven.
    Unverified,
    /// Not span-joinable (a session/run target, or a store read error).
    NotApplicable,
}

/// Tallies of a batch's [`JoinStatus`]es, rendered into the response `join` field.
#[derive(Default)]
struct JoinSummary {
    matched: usize,
    unmatched: usize,
    unverified: usize,
    not_applicable: usize,
}

impl JoinSummary {
    fn record(&mut self, s: JoinStatus) {
        match s {
            JoinStatus::Matched => self.matched += 1,
            JoinStatus::Unmatched => self.unmatched += 1,
            JoinStatus::Unverified => self.unverified += 1,
            JoinStatus::NotApplicable => self.not_applicable += 1,
        }
    }

    fn to_json(&self, checked: usize) -> serde_json::Value {
        let mut warnings = Vec::new();
        if self.unmatched > 0 {
            warnings.push(format!(
                "{} of {} scores reference a span/trace not found in the store \
                 (likely a wrong or not-yet-ingested id)",
                self.unmatched, checked
            ));
        }
        if self.unverified > 0 {
            warnings.push(format!(
                "{} of {} scores target a span id that could not be confirmed \
                 (pass trace_id for an authoritative check)",
                self.unverified, checked
            ));
        }
        serde_json::json!({
            "checked": checked,
            "matched": self.matched,
            "unmatched": self.unmatched,
            "unverified": self.unverified,
            "warnings": warnings,
        })
    }
}

/// Validate each `(target, trace_hint)` against the store, deduping trace reads. `trace_hint`
/// is the `trace_id` posted alongside a span score (absent for Phoenix span-annotations, which
/// carry only a span id). Returns the per-item statuses and their tally.
fn validate_targets(
    store: &Store,
    items: &[(ScoreTarget, Option<String>)],
) -> (Vec<JoinStatus>, JoinSummary) {
    // Fetch each referenced trace at most once. `None` = the read failed (→ Unverified).
    let mut wanted: HashSet<String> = HashSet::new();
    for (target, hint) in items {
        match target {
            ScoreTarget::Trace(id) => {
                wanted.insert(id.clone());
            }
            ScoreTarget::Span(_) => {
                if let Some(h) = hint {
                    wanted.insert(h.clone());
                }
            }
            _ => {}
        }
    }
    let mut trace_spans: HashMap<String, Option<HashSet<String>>> = HashMap::new();
    for tid in wanted {
        let entry = match store.trace(&tid) {
            Ok(spans) => Some(spans.into_iter().map(|s| s.span_id).collect()),
            Err(err) => {
                tracing::warn!(%err, trace_id = %tid, "join-check: trace read failed");
                None
            }
        };
        trace_spans.insert(tid, entry);
    }
    // Hot-tier span ids, for span targets posted without a trace_id (best-effort).
    let hot_ids: HashSet<String> = store.hot_spans().into_iter().map(|s| s.span_id).collect();

    let mut summary = JoinSummary::default();
    let statuses = items
        .iter()
        .map(|(target, hint)| {
            let status = match target {
                ScoreTarget::Trace(id) => match trace_spans.get(id) {
                    Some(Some(set)) if set.is_empty() => JoinStatus::Unmatched,
                    Some(Some(_)) => JoinStatus::Matched,
                    _ => JoinStatus::Unverified,
                },
                ScoreTarget::Span(sid) => match hint.as_deref().and_then(|h| trace_spans.get(h)) {
                    Some(Some(set)) => {
                        if set.contains(sid) {
                            JoinStatus::Matched
                        } else {
                            JoinStatus::Unmatched
                        }
                    }
                    Some(None) => JoinStatus::Unverified,
                    None => {
                        if hot_ids.contains(sid) {
                            JoinStatus::Matched
                        } else {
                            JoinStatus::Unverified
                        }
                    }
                },
                _ => JoinStatus::NotApplicable,
            };
            summary.record(status);
            status
        })
        .collect();
    (statuses, summary)
}

/// Resolve a posted [`ScoreInput`] into a [`Score`], filling in id/ts/value/type.
fn resolve_score(input: ScoreInput, default_source: ScoreSource) -> Result<Score, String> {
    let target = target_from_parts(
        input.span_id.as_deref(),
        input.trace_id.as_deref(),
        input.session_id.as_deref(),
        input.run_id.as_deref(),
    )
    .ok_or("a score needs one of span_id / trace_id / session_id / run_id")?;

    // Resolve the value: explicit num_value/str_value win, else interpret `value`.
    let (mut num_value, mut str_value, mut inferred_type) =
        (input.num_value, input.str_value, None);
    if num_value.is_none() && str_value.is_none() {
        match input.value {
            Some(serde_json::Value::Number(n)) => {
                num_value = n.as_f64();
                inferred_type = Some(DataType::Numeric);
            }
            Some(serde_json::Value::Bool(b)) => {
                num_value = Some(if b { 1.0 } else { 0.0 });
                inferred_type = Some(DataType::Boolean);
            }
            Some(serde_json::Value::String(s)) => {
                str_value = Some(s);
                inferred_type = Some(DataType::Categorical);
            }
            _ => {}
        }
    }
    if num_value.is_none() && str_value.is_none() {
        return Err("a score needs a value (number/string/bool, or num_value/str_value)".into());
    }

    let reviewer = input
        .reviewer
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty());
    Ok(Score {
        reviewer,
        id: input.id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        target,
        name: input.name,
        num_value,
        str_value,
        data_type: input.data_type.or(inferred_type).unwrap_or_default(),
        source: input.source.unwrap_or(default_source),
        comment: input.comment,
        config_id: input.config_id,
        agg_stats: None,
        ts_unix_nano: input.ts_unix_nano.unwrap_or_else(now_unix_nano),
    })
}

/// Build a [`ScoreTarget`] from the first present id, most-specific (span) first.
fn target_from_parts(
    span_id: Option<&str>,
    trace_id: Option<&str>,
    session_id: Option<&str>,
    run_id: Option<&str>,
) -> Option<ScoreTarget> {
    let non_empty = |s: Option<&str>| s.filter(|v| !v.is_empty()).map(|v| v.to_string());
    if let Some(id) = non_empty(span_id) {
        Some(ScoreTarget::Span(id))
    } else if let Some(id) = non_empty(trace_id) {
        Some(ScoreTarget::Trace(id))
    } else if let Some(id) = non_empty(session_id) {
        Some(ScoreTarget::Session(id))
    } else {
        non_empty(run_id).map(ScoreTarget::Run)
    }
}

/// Current wall-clock time as Unix nanoseconds (0 if the clock predates the epoch).
fn now_unix_nano() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

/// Decode an OTLP-JSON body into the proto request, bridging the int64-as-string gap.
/// `pub` so the fleet ingest gateway (`evald_fleet::fleet::gateway`) can reuse it
/// instead of re-implementing the OTLP-JSON int coercion.
pub fn decode_otlp_json(body: &[u8]) -> Result<ExportTraceServiceRequest, serde_json::Error> {
    decode_otlp_json_as(body)
}

/// [`decode_otlp_json`] for any OTLP export request (traces, logs).
pub fn decode_otlp_json_as<T: serde::de::DeserializeOwned>(
    body: &[u8],
) -> Result<T, serde_json::Error> {
    let mut value: Json2 = serde_json::from_slice(body)?;
    coerce_otlp_json_ints(&mut value);
    drop_empty_any_values(&mut value);
    serde_json::from_value(value)
}

/// An `AnyValue` with no value set is legal OTLP, and Node's OTLP/HTTP-JSON exporters send one
/// for every attribute left `undefined` (Gemini CLI 0.65.0: `{"key":"mcp_server_name",
/// "value":{}}`, on most records). The generated deserializer rejects an empty `AnyValue`, which
/// refused such an export whole. Read it as protobuf does, as no value: a `KeyValue`'s `value`
/// is dropped, and so is an empty element of an array or key-value list.
pub fn drop_empty_any_values(value: &mut Json2) {
    let empty = |v: &Json2| v.as_object().is_some_and(|o| o.is_empty());
    match value {
        Json2::Object(map) => {
            if map.contains_key("key") && map.get("value").is_some_and(empty) {
                map.remove("value");
            }
            for (key, val) in map.iter_mut() {
                if key == "values" {
                    if let Json2::Array(items) = val {
                        items.retain(|i| !empty(i));
                    }
                }
                drop_empty_any_values(val);
            }
        }
        Json2::Array(items) => {
            for item in items {
                drop_empty_any_values(item);
            }
        }
        _ => {}
    }
}

/// OTLP-JSON encodes int64 fields as strings (protobuf JSON mapping), but the
/// generated `AnyValue.intValue` / metric `asInt` deserializers expect a number.
/// Recursively rewrite `{"intValue":"123"}` → `{"intValue":123}` so the library can
/// parse a conformant payload. Numbers already in numeric form are left untouched, so
/// both spellings are accepted.
pub fn coerce_otlp_json_ints(value: &mut Json2) {
    match value {
        Json2::Object(map) => {
            for (key, val) in map.iter_mut() {
                if key == "intValue" || key == "asInt" {
                    if let Json2::String(s) = val {
                        if let Ok(n) = s.parse::<i64>() {
                            *val = Json2::from(n);
                        }
                    }
                }
                coerce_otlp_json_ints(val);
            }
        }
        Json2::Array(items) => {
            for item in items {
                coerce_otlp_json_ints(item);
            }
        }
        _ => {}
    }
}

/// A spec-shaped success reply in the same format as the request. An empty
/// `ExportTraceServiceResponse` (no `partial_success`) means full success.
/// The full-success reply to an export, in the request's own format. An empty
/// `partial_success` means every item was accepted.
fn success_response<R: Message + Default + serde::Serialize>(is_json: bool) -> Response {
    let reply = R::default();
    if is_json {
        // The JSON mapping of an empty reply is `{}`: an unset field is omitted, not `null`
        // (serde would write `{"partialSuccess":null}`).
        ([(header::CONTENT_TYPE, CT_JSON)], &b"{}"[..]).into_response()
    } else {
        ([(header::CONTENT_TYPE, CT_PROTOBUF)], reply.encode_to_vec()).into_response()
    }
}

/// Log a per-request summary of what was ingested at `info`, and a per-span line at `debug`.
///
/// The request summary is one line per `POST /v1/traces` — cheap at any ingest rate, and
/// what a default `evald serve` shows.
///
/// The per-span line is **`debug`**, so it is OFF under the default filter (`info`, see
/// [`crate::init_tracing`]). Formatting its ~14 fields and ANSI-colouring them measured
/// ~38,000 instructions per span — about a third of the whole ingest hot path — which
/// every default server paid whether or not anyone was reading it. The fields are
/// unchanged for whoever turns it back on:
///
/// ```text
/// RUST_LOG=evald=debug evald serve
/// ```
///
/// The level is tested ONCE per request, not once per span. `Level::DEBUG <=
/// LevelFilter::current()` is the `debug!` macro's own first gate, so hoisting it out of
/// the loop is that same check and nothing more; it is conservative in the right
/// direction, since no callsite can be enabled at a level the subscriber's max excludes.
fn log_ingest(resource_spans: usize, spans: &[NormalizedSpan]) {
    tracing::info!(
        resource_spans,
        spans = spans.len(),
        "ingesting OTLP/HTTP traces"
    );
    if tracing::Level::DEBUG > tracing::level_filters::LevelFilter::current() {
        return;
    }
    for sp in spans {
        tracing::debug!(
            dialect = ?sp.dialect,
            trace_id = %sp.trace_id,
            span_id = %sp.span_id,
            name = %sp.name,
            oi_kind = sp.oi_kind.as_deref().unwrap_or("-"),
            model = sp.model.as_deref().unwrap_or("-"),
            provider = sp.provider.as_deref().unwrap_or("-"),
            prompt_tokens = sp.tokens.prompt.unwrap_or(0),
            completion_tokens = sp.tokens.completion.unwrap_or(0),
            total_tokens = sp.tokens.total.unwrap_or(0),
            cost_usd = sp.cost_usd.unwrap_or(0.0),
            duration_ns = sp.duration_ns(),
            attrs = sp.raw_attributes.len(),
            "span"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use opentelemetry_proto::tonic::common::v1::{any_value::Value as AnyVal, AnyValue, KeyValue};
    use opentelemetry_proto::tonic::resource::v1::Resource;
    use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};
    use tower::ServiceExt; // oneshot

    fn str_kv(key: &str, val: &str) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue {
                value: Some(AnyVal::StringValue(val.to_string())),
            }),
            ..Default::default()
        }
    }

    fn int_kv(key: &str, val: i64) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue {
                value: Some(AnyVal::IntValue(val)),
            }),
            ..Default::default()
        }
    }

    fn dbl_kv(key: &str, val: f64) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue {
                value: Some(AnyVal::DoubleValue(val)),
            }),
            ..Default::default()
        }
    }

    fn sample_request() -> ExportTraceServiceRequest {
        let span = Span {
            trace_id: vec![0x11; 16],
            span_id: vec![0x22; 8],
            name: "openai.chat".to_string(),
            kind: 3,
            start_time_unix_nano: 1_000,
            end_time_unix_nano: 4_500,
            attributes: vec![
                str_kv("openinference.span.kind", "LLM"),
                str_kv("gen_ai.request.model", "claude-opus-4-8"),
            ],
            ..Default::default()
        };
        ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                resource: Some(Resource {
                    attributes: vec![str_kv("service.name", "checkout")],
                    ..Default::default()
                }),
                scope_spans: vec![ScopeSpans {
                    spans: vec![span],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
    }

    /// A realistic OTLP-JSON payload as an SDK/collector would emit it: hex ids,
    /// string timestamps, and int64 token counts encoded as STRINGS.
    const OTLP_JSON: &str = r#"{
      "resourceSpans": [{
        "resource": { "attributes": [
          { "key": "service.name", "value": { "stringValue": "demo" } }
        ]},
        "scopeSpans": [{
          "scope": { "name": "openinference", "version": "0.1.0" },
          "spans": [{
            "traceId": "0123456789abcdef0123456789abcdef",
            "spanId": "0123456789abcdef",
            "name": "chat",
            "kind": 3,
            "startTimeUnixNano": "1700000000000000000",
            "endTimeUnixNano": "1700000000500000000",
            "attributes": [
              { "key": "openinference.span.kind", "value": { "stringValue": "LLM" } },
              { "key": "gen_ai.request.model", "value": { "stringValue": "gpt-4o" } },
              { "key": "gen_ai.usage.input_tokens", "value": { "intValue": "123" } },
              { "key": "gen_ai.usage.output_tokens", "value": { "intValue": "45" } }
            ]
          }]
        }]
      }]
    }"#;

    fn test_store() -> (Store, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), StoreConfig::default()).unwrap();
        (store, dir)
    }

    async fn body_bytes(resp: Response) -> Bytes {
        axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("collect body")
    }

    /// Below the disk floor, ingest must be refused BEFORE the blob offload writes.
    ///
    /// Regression: the handler offloaded oversized payloads and only then called `append`,
    /// whose guard answered `DiskFull`. So a request arriving on a full volume first wrote
    /// a blob file to that volume — the last thing it needed — and then refused the span
    /// that was the blob's only reference, leaving a file nothing points at and nothing
    /// collects. Under an OTLP exporter's retry loop the guardrail becomes the thing
    /// filling the disk.
    ///
    /// Asserted through the ROUTER, not `Store::reject_if_disk_full` directly: the defect
    /// was the handler's ORDERING, and a test of the primitive would pass with the two
    /// calls still the wrong way round.
    ///
    /// `disk_min_free_bytes: u64::MAX` puts any real filesystem below the floor, so the
    /// guardrail is exercised without contriving a full disk.
    #[tokio::test]
    async fn disk_blocked_ingest_writes_no_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            dir.path(),
            StoreConfig {
                disk_min_free_bytes: u64::MAX,
                disk_check_interval: Some(std::time::Duration::from_millis(20)),
                compact_interval: None,
                // Low enough that the payload below is unambiguously oversized.
                blob_offload_bytes: 64,
                ..StoreConfig::default()
            },
        )
        .unwrap();

        for _ in 0..200 {
            if store.ingest_stats().disk_blocked {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            store.ingest_stats().disk_blocked,
            "the guardrail never sampled and blocked"
        );

        let mut req = sample_request();
        let big = "x".repeat(8192);
        req.resource_spans[0].scope_spans[0].spans[0]
            .attributes
            .push(str_kv("input.value", &big));

        let resp = router(store.clone())
            .oneshot(post_traces(CT_PROTOBUF, req.encode_to_vec()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);

        // The point of the test: nothing was written on the way to that refusal.
        let blobs = dir.path().join("blobs");
        let written = std::fs::read_dir(&blobs)
            .map(|d| d.flatten().count())
            .unwrap_or(0);
        assert_eq!(
            written, 0,
            "a refused ingest must leave no blob files behind"
        );
        assert_eq!(store.ingest_stats().spans_ingested, 0);

        // ...and the payload really was big enough to offload, so the assertion above is
        // about the ordering rather than about a fixture that never qualified.
        let mut spans = crate::normalize::normalize_request(&req);
        store.prepare_for_storage(&mut spans);
        assert!(
            spans[0]
                .input_value
                .as_deref()
                .is_some_and(|v| v.starts_with("evald-blob:")),
            "fixture must exceed blob_offload_bytes, or this test proves nothing"
        );
    }

    fn post_traces(content_type: &str, body: impl Into<Body>) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri("/v1/traces")
            .header(header::CONTENT_TYPE, content_type)
            .body(body.into())
            .unwrap()
    }

    #[test]
    fn protobuf_decode_roundtrips() {
        let req = sample_request();
        let bytes = req.encode_to_vec();
        let decoded = ExportTraceServiceRequest::decode(bytes.as_slice()).expect("decode");
        assert_eq!(decoded, req);
    }

    /// Node's OTLP/HTTP-JSON exporters (Gemini CLI) send `"value": {}` for an attribute left
    /// `undefined`; the export used to be refused whole.
    #[test]
    fn an_empty_any_value_is_read_as_no_value() {
        let body = br#"{"resourceLogs":[{"resource":{"attributes":[]},"scopeLogs":[{"logRecords":[
            {"timeUnixNano":"1","attributes":[
                {"key":"event.name","value":{"stringValue":"gemini_cli.tool_call"}},
                {"key":"mcp_server_name","value":{}},
                {"key":"finish_reasons","value":{"arrayValue":{"values":[{},{"stringValue":"stop"}]}}}
            ]}]}]}]}"#;
        let req: opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest =
            decode_otlp_json_as(body).expect("an empty AnyValue decodes");
        let attrs = &req.resource_logs[0].scope_logs[0].log_records[0].attributes;
        assert_eq!(attrs.len(), 3, "the attribute is kept, with no value");
        assert!(attrs[1].value.is_none());
        let Some(AnyValue {
            value: Some(AnyVal::ArrayValue(a)),
        }) = &attrs[2].value
        else {
            panic!("array kept: {:?}", attrs[2]);
        };
        assert_eq!(a.values.len(), 1, "the empty element dropped");
    }

    #[test]
    fn otlp_json_decodes_and_normalizes() {
        let req = decode_otlp_json(OTLP_JSON.as_bytes()).expect("decode OTLP-JSON");
        let spans = normalize::normalize_request(&req);
        assert_eq!(spans.len(), 1);
        let s = &spans[0];
        assert_eq!(s.trace_id, "0123456789abcdef0123456789abcdef");
        assert_eq!(s.span_id, "0123456789abcdef");
        assert_eq!(s.start_unix_nano, 1_700_000_000_000_000_000);
        assert_eq!(s.duration_ns(), 500_000_000);
        assert_eq!(s.tokens.prompt, Some(123));
        assert_eq!(s.tokens.completion, Some(45));
        assert_eq!(s.tokens.total, Some(168));
        assert_eq!(s.model.as_deref(), Some("gpt-4o"));
        assert_eq!(s.oi_kind.as_deref(), Some("LLM"));
        assert_eq!(s.service_name.as_deref(), Some("demo"));
        assert_eq!(s.scope_name.as_deref(), Some("openinference"));
    }

    /// Run `f` under a scoped subscriber filtered by `filter` and return everything it
    /// wrote. Scoped (not global), so it composes with the rest of the suite.
    fn capture_logs(filter: &str, f: impl FnOnce()) -> String {
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct Buf(Arc<Mutex<Vec<u8>>>);

        impl std::io::Write for Buf {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().expect("log buffer").extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
            type Writer = Buf;
            fn make_writer(&'a self) -> Buf {
                self.clone()
            }
        }

        let buf = Buf(Arc::new(Mutex::new(Vec::new())));
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
            .with_writer(buf.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, f);
        let captured = buf.0.lock().expect("log buffer").clone();
        String::from_utf8_lossy(&captured).into_owned()
    }

    /// The default server logs one line per REQUEST, not one per span.
    ///
    /// The per-span line is ~14 formatted fields and measured about a third of the ingest
    /// hot path (~38k instructions/span), so it sits at `debug` where a default
    /// `evald serve` never pays for it. This pins both halves of that contract: silent at
    /// `info`, and fully restored — same fields — by the documented `RUST_LOG=evald=debug`.
    /// A regression here is invisible in throughput tests but shows up in every benchmark.
    #[test]
    fn per_span_log_line_is_debug_only() {
        let spans = normalize::normalize_request(&sample_request());
        assert_eq!(spans.len(), 1, "sample_request carries exactly one span");

        let at_info = capture_logs("info", || log_ingest(1, &spans));
        assert!(
            at_info.contains("ingesting OTLP/HTTP traces"),
            "the per-request summary must stay at info; got:\n{at_info}"
        );
        assert!(
            !at_info.contains("cost_usd"),
            "no per-span line may be emitted at the default filter; got:\n{at_info}"
        );
        assert_eq!(
            at_info.lines().count(),
            1,
            "a request must cost exactly one line at info; got:\n{at_info}"
        );

        // The documented opt-in, verbatim from docs/OPERATIONS.md.
        let at_debug = capture_logs("evald=debug", || log_ingest(1, &spans));
        assert!(at_debug.contains("ingesting OTLP/HTTP traces"));
        for field in [
            "dialect",
            "trace_id",
            "span_id",
            "oi_kind",
            "model",
            "provider",
            "prompt_tokens",
            "completion_tokens",
            "total_tokens",
            "cost_usd",
            "duration_ns",
            "attrs",
        ] {
            assert!(
                at_debug.contains(field),
                "RUST_LOG=evald=debug must restore the `{field}` field; got:\n{at_debug}"
            );
        }
    }

    #[test]
    fn coerce_handles_string_and_numeric_int_values() {
        let mut v: Json2 = serde_json::from_str(
            r#"{"a":{"intValue":"7"},"b":{"intValue":9},"c":[{"intValue":"11"}]}"#,
        )
        .unwrap();
        coerce_otlp_json_ints(&mut v);
        assert_eq!(v["a"]["intValue"], Json2::from(7));
        assert_eq!(v["b"]["intValue"], Json2::from(9));
        assert_eq!(v["c"][0]["intValue"], Json2::from(11));
    }

    #[tokio::test]
    async fn post_protobuf_returns_otlp_success() {
        let (store, _dir) = test_store();
        let resp = router(store)
            .oneshot(post_traces(CT_PROTOBUF, sample_request().encode_to_vec()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            CT_PROTOBUF
        );
        let bytes = body_bytes(resp).await;
        let reply = ExportTraceServiceResponse::decode(bytes.as_ref()).expect("decode reply");
        assert!(reply.partial_success.is_none());
    }

    #[tokio::test]
    async fn post_otlp_json_returns_success() {
        let (store, _dir) = test_store();
        let resp = router(store)
            .oneshot(post_traces(CT_JSON, OTLP_JSON))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(header::CONTENT_TYPE).unwrap(), CT_JSON);
    }

    // A full Phoenix-shaped span-annotation payload: the LLM/CODE/HUMAN annotator kind, the
    // result{label,score,explanation}, optional metadata (its `reviewer` becomes the score's
    // reviewer; the rest is ignored), and the identifier upsert key. Locks the Phoenix REST
    // contract.
    const PHOENIX_ANNOTATION: &str = r#"{"data":[{
        "span_id":"0123456789abcdef",
        "name":"correctness",
        "annotator_kind":"HUMAN",
        "result":{"label":"correct","score":1.0,"explanation":"looks right"},
        "metadata":{"reviewer":"alice"},
        "identifier":"rev-1"
    }]}"#;

    #[tokio::test]
    async fn span_annotations_phoenix_envelope_roundtrips_and_upserts() {
        let (store, _dir) = test_store();

        let resp = router(store.clone())
            .oneshot(post_json("/v1/span_annotations", PHOENIX_ANNOTATION))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        // Response shape is exactly Phoenix's: {"data":[{"id":"..."}]}.
        let v: serde_json::Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(
            v["data"][0]["id"].as_str(),
            Some("0123456789abcdef:correctness:rev-1") // identifier-derived upsert key
        );

        // It landed as a span-targeted Score with the result mapped through.
        let scores = store
            .scores_for_target(&ScoreTarget::Span("0123456789abcdef".into()))
            .unwrap();
        assert_eq!(scores.len(), 1);
        let s = &scores[0];
        assert_eq!(s.name, "correctness");
        assert_eq!(s.num_value, Some(1.0));
        assert_eq!(s.str_value.as_deref(), Some("correct"));
        assert_eq!(s.comment.as_deref(), Some("looks right"));
        assert!(matches!(s.source, ScoreSource::Human));
        assert_eq!(
            s.reviewer.as_deref(),
            Some("alice"),
            "metadata.reviewer is kept"
        );

        // Re-posting the same identifier upserts (Phoenix semantics) — no duplicate row.
        let resp2 = router(store.clone())
            .oneshot(post_json("/v1/span_annotations", PHOENIX_ANNOTATION))
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        assert_eq!(
            store
                .scores_for_target(&ScoreTarget::Span("0123456789abcdef".into()))
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn span_annotations_malformed_body_is_422_with_detail() {
        let (store, _dir) = test_store();
        let resp = router(store)
            .oneshot(post_json("/v1/span_annotations", "{ not json"))
            .await
            .unwrap();
        // Phoenix/FastAPI validation-error contract: 422 + {"detail":[{...}]}.
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let v: serde_json::Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert!(v["detail"][0]["msg"].is_string(), "detail.msg missing: {v}");
    }

    #[tokio::test]
    async fn post_garbage_protobuf_is_bad_request() {
        let (store, _dir) = test_store();
        let resp = router(store)
            .oneshot(post_traces(CT_PROTOBUF, vec![0xff, 0xff, 0xff, 0xff]))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn post_garbage_json_is_bad_request() {
        let (store, _dir) = test_store();
        let resp = router(store)
            .oneshot(post_traces(CT_JSON, "{ not json"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn ingest_then_query_roundtrip() {
        let (store, _dir) = test_store();
        let app = router(store);

        let resp = app
            .clone()
            .oneshot(post_traces(CT_PROTOBUF, sample_request().encode_to_vec()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let get = Request::builder()
            .method("GET")
            .uri("/v1/spans")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(get).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = body_bytes(resp).await;
        let spans: Vec<NormalizedSpan> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].trace_id, "11".repeat(16));
        assert_eq!(spans[0].oi_kind.as_deref(), Some("LLM"));
        assert_eq!(spans[0].model.as_deref(), Some("claude-opus-4-8"));

        // The sample LLM span carries no token usage, so the read API flags it with the
        // `usage_missing` diagnostic instead of silently reporting 0 tokens.
        let raw: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(raw[0]["usage_missing"], serde_json::json!("no-usage-field"));
    }

    /// The two 0.3.0 halves together: a cost DERIVED at ingest (price table) must be what the
    /// `/metrics` cost counter accumulates, and a span nobody can price must show up as "without
    /// cost" instead of silently adding $0. Neither half's own tests can see this join.
    #[tokio::test]
    async fn a_cost_derived_at_ingest_is_what_the_cost_counter_accumulates() {
        const BODY: &str = r#"{"resourceSpans": [{"scopeSpans": [{"spans": [
          {"traceId": "0123456789abcdef0123456789abcdef", "spanId": "00000000000000a1", "name": "a",
           "startTimeUnixNano": "1700000000000000000", "endTimeUnixNano": "1700000000500000000",
           "attributes": [
             {"key": "gen_ai.request.model", "value": {"stringValue": "gpt-4o"}},
             {"key": "gen_ai.usage.input_tokens", "value": {"intValue": "1000"}},
             {"key": "gen_ai.usage.output_tokens", "value": {"intValue": "200"}}]},
          {"traceId": "0123456789abcdef0123456789abcdef", "spanId": "00000000000000c3", "name": "c",
           "startTimeUnixNano": "1700000000000000000", "endTimeUnixNano": "1700000000500000000",
           "attributes": [
             {"key": "gen_ai.request.model", "value": {"stringValue": "not-a-real-model-9000"}},
             {"key": "gen_ai.usage.input_tokens", "value": {"intValue": "50"}},
             {"key": "gen_ai.usage.output_tokens", "value": {"intValue": "5"}}]}
        ]}]}]}"#;
        let (store, _dir) = test_store();
        let resp = router(store.clone())
            .oneshot(post_traces(CT_JSON, BODY.as_bytes().to_vec()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let base = crate::price::PriceTable::baseline();
        let (_, price) = base.lookup("gpt-4o").expect("baseline prices gpt-4o");
        let tokens = crate::model::Tokens {
            prompt: Some(1000),
            completion: Some(200),
            ..Default::default()
        };
        let expect = crate::price::price_tokens(price, &tokens, crate::price::Basis::default());
        assert!(expect > 0.0);

        let mut out = String::new();
        store
            .usage()
            .expect("usage metrics are on by default")
            .render(&mut out);
        let sum = |name: &str| -> f64 {
            out.lines()
                .filter(|l| l.starts_with(name) && !l.starts_with('#'))
                .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
                .sum()
        };
        assert!(
            (sum("evald_llm_cost_usd_total") - expect).abs() < 1e-12,
            "the counter must equal the derived cost {expect}: {out}"
        );
        assert_eq!(sum("evald_llm_spans_without_cost_total"), 1.0, "{out}");
        assert_eq!(sum("evald_llm_requests_total"), 2.0, "{out}");
    }

    /// The whole path: OTLP-JSON in over HTTP -> normalize -> price -> store -> read back. Three
    /// spans: one with a model and tokens but no cost (priced at ingest), one whose app reported
    /// its own cost (kept untouched), and one with a model nobody has a price for (left empty).
    #[tokio::test]
    async fn cost_is_derived_at_ingest_only_where_the_span_had_none() {
        const BODY: &str = r#"{"resourceSpans": [{"scopeSpans": [{"spans": [
          {"traceId": "0123456789abcdef0123456789abcdef", "spanId": "00000000000000a1", "name": "a",
           "startTimeUnixNano": "1700000000000000000", "endTimeUnixNano": "1700000000500000000",
           "attributes": [
             {"key": "gen_ai.request.model", "value": {"stringValue": "gpt-4o"}},
             {"key": "gen_ai.usage.input_tokens", "value": {"intValue": "123"}},
             {"key": "gen_ai.usage.output_tokens", "value": {"intValue": "45"}}]},
          {"traceId": "0123456789abcdef0123456789abcdef", "spanId": "00000000000000b2", "name": "b",
           "startTimeUnixNano": "1700000000000000000", "endTimeUnixNano": "1700000000500000000",
           "attributes": [
             {"key": "gen_ai.request.model", "value": {"stringValue": "gpt-4o"}},
             {"key": "gen_ai.usage.input_tokens", "value": {"intValue": "123"}},
             {"key": "gen_ai.usage.output_tokens", "value": {"intValue": "45"}},
             {"key": "llm.cost.total", "value": {"doubleValue": 0.42}}]},
          {"traceId": "0123456789abcdef0123456789abcdef", "spanId": "00000000000000c3", "name": "c",
           "startTimeUnixNano": "1700000000000000000", "endTimeUnixNano": "1700000000500000000",
           "attributes": [
             {"key": "gen_ai.request.model", "value": {"stringValue": "not-a-real-model-9000"}},
             {"key": "gen_ai.usage.input_tokens", "value": {"intValue": "123"}},
             {"key": "gen_ai.usage.output_tokens", "value": {"intValue": "45"}}]}
        ]}]}]}"#;
        let (store, _dir) = test_store();
        let app = router(store);
        let resp = app
            .clone()
            .oneshot(post_traces(CT_JSON, BODY.as_bytes().to_vec()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/spans")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let spans: Vec<serde_json::Value> =
            serde_json::from_slice(&body_bytes(resp).await).unwrap();
        let by = |id: &str| spans.iter().find(|s| s["span_id"] == id).expect(id).clone();

        // a: priced from the table, with the derivation stamped.
        let (a, base) = (by("00000000000000a1"), crate::price::PriceTable::baseline());
        let (_, price) = base.lookup("gpt-4o").expect("baseline prices gpt-4o");
        let tokens = crate::model::Tokens {
            prompt: Some(123),
            completion: Some(45),
            ..Default::default()
        };
        let expect = crate::price::price_tokens(price, &tokens, crate::price::Basis::default());
        assert!(expect > 0.0);
        assert!(
            (a["cost_usd"].as_f64().unwrap() - expect).abs() < 1e-12,
            "{a}"
        );
        assert!(
            !a["raw_attributes"]
                .as_object()
                .unwrap()
                .keys()
                .any(|k| k.starts_with("evald.")),
            "nothing is stamped per span; the version is block metadata and /v1/meta: {a}"
        );

        // b: the app's own cost is kept and nothing is stamped.
        let b = by("00000000000000b2");
        assert_eq!(b["cost_usd"].as_f64(), Some(0.42));
        assert!(
            b["raw_attributes"].get("evald.cost.source").is_none(),
            "{b}"
        );

        // c: an unknown model stays empty (never $0).
        let c = by("00000000000000c3");
        assert!(c["cost_usd"].is_null(), "{c}");
        assert!(
            c["raw_attributes"].get("evald.cost.source").is_none(),
            "{c}"
        );
    }

    #[tokio::test]
    async fn meta_names_the_price_table_in_use() {
        let (store, _dir) = test_store();
        let resp = router(store)
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/meta")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let meta: serde_json::Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(meta["price_table"], crate::price::current().version);
    }

    #[tokio::test]
    async fn spans_with_usage_omit_the_diagnostic_key() {
        // A span that DOES report tokens must not grow a `usage_missing` key — the wire
        // shape stays unchanged for the healthy common case.
        let (store, _dir) = test_store();
        let app = router(store);
        app.clone()
            .oneshot(post_traces(CT_JSON, OTLP_JSON.as_bytes().to_vec()))
            .await
            .unwrap();
        let resp = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/spans")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let raw: Vec<serde_json::Value> = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(raw.len(), 1);
        assert!(
            raw[0].get("usage_missing").is_none(),
            "span with usage should have no diagnostic: {}",
            raw[0]
        );
    }

    #[tokio::test]
    async fn get_trace_filters_and_404s() {
        let (store, _dir) = test_store();
        let app = router(store);
        app.clone()
            .oneshot(post_traces(CT_PROTOBUF, sample_request().encode_to_vec()))
            .await
            .unwrap();

        let tid = "11".repeat(16);
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/v1/traces/{tid}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let spans: Vec<NormalizedSpan> = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(spans.len(), 1);

        let resp = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/traces/deadbeef")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// A trace with a valid parent chain plus one span whose parent is not in the trace
    /// (a dropped/sampled intermediate) — only the dangling span is flagged `orphan_parent`,
    /// and only on the full-trace read.
    #[tokio::test]
    async fn get_trace_flags_broken_nesting() {
        let tid = vec![0x33; 16];
        let root = Span {
            trace_id: tid.clone(),
            span_id: vec![0xa1; 8],
            name: "root".to_string(),
            start_time_unix_nano: 1_000,
            end_time_unix_nano: 9_000,
            ..Default::default()
        };
        // Valid child — parent IS the root, so it must NOT be flagged.
        let child = Span {
            trace_id: tid.clone(),
            span_id: vec![0xb2; 8],
            parent_span_id: vec![0xa1; 8],
            name: "child".to_string(),
            start_time_unix_nano: 2_000,
            end_time_unix_nano: 3_000,
            ..Default::default()
        };
        // Orphan — parent 0xc3.. is absent from the trace, so it MUST be flagged.
        let orphan = Span {
            trace_id: tid.clone(),
            span_id: vec![0xd4; 8],
            parent_span_id: vec![0xc3; 8],
            name: "orphan".to_string(),
            start_time_unix_nano: 4_000,
            end_time_unix_nano: 5_000,
            ..Default::default()
        };
        let req = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![root, child, orphan],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let (store, _dir) = test_store();
        let app = router(store);
        app.clone()
            .oneshot(post_traces(CT_PROTOBUF, req.encode_to_vec()))
            .await
            .unwrap();

        let hex_tid = "33".repeat(16);
        let resp = app
            .oneshot(get(&format!("/v1/traces/{hex_tid}")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let spans: Vec<serde_json::Value> =
            serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(spans.len(), 3);

        let by_name = |name: &str| {
            spans
                .iter()
                .find(|s| s["name"] == name)
                .unwrap_or_else(|| panic!("missing span {name}"))
        };
        assert!(
            by_name("root").get("orphan_parent").is_none(),
            "root span has no parent, must not be flagged"
        );
        assert!(
            by_name("child").get("orphan_parent").is_none(),
            "child's parent is present, must not be flagged"
        );
        assert_eq!(
            by_name("orphan")["orphan_parent"],
            serde_json::Value::Bool(true),
            "span with a missing parent must be flagged"
        );
    }

    /// The full-trace diagnostic is context-dependent: the SAME span served from the paged
    /// `/v1/spans` read (no full-trace context) must NOT be flagged, since a missing parent
    /// there may simply be on another page / in cold storage.
    #[tokio::test]
    async fn get_spans_does_not_flag_orphan_parent() {
        let orphan = Span {
            trace_id: vec![0x44; 16],
            span_id: vec![0xd4; 8],
            parent_span_id: vec![0xc3; 8],
            name: "orphan".to_string(),
            start_time_unix_nano: 4_000,
            end_time_unix_nano: 5_000,
            ..Default::default()
        };
        let req = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![orphan],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        let (store, _dir) = test_store();
        let app = router(store);
        app.clone()
            .oneshot(post_traces(CT_PROTOBUF, req.encode_to_vec()))
            .await
            .unwrap();

        let resp = app.oneshot(get("/v1/spans")).await.unwrap();
        let spans: Vec<serde_json::Value> =
            serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(spans.len(), 1);
        assert!(
            spans[0].get("orphan_parent").is_none(),
            "the paged span read must not run the full-trace diagnostic"
        );
    }

    /// A session rollup sums cost + tokens + span/trace counts over every span carrying the
    /// session id, across multiple traces, and ignores spans from other sessions.
    #[tokio::test]
    async fn session_rollup_aggregates_across_traces() {
        fn llm_span(trace: u8, span: u8, session: &str, cost: f64, prompt: i64, comp: i64) -> Span {
            Span {
                trace_id: vec![trace; 16],
                span_id: vec![span; 8],
                name: "chat".to_string(),
                start_time_unix_nano: 1_000 * (span as u64),
                end_time_unix_nano: 1_000 * (span as u64) + 500,
                attributes: vec![
                    str_kv("openinference.span.kind", "LLM"),
                    str_kv("session.id", session),
                    dbl_kv("llm.cost.total", cost),
                    int_kv("llm.token_count.prompt", prompt),
                    int_kv("llm.token_count.completion", comp),
                ],
                ..Default::default()
            }
        }
        // Two spans of session "sess-9" in two different traces, plus one span of another
        // session that must be excluded from the rollup.
        let req = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![
                        llm_span(0x01, 0x11, "sess-9", 0.001, 100, 50),
                        llm_span(0x02, 0x22, "sess-9", 0.002, 200, 60),
                        llm_span(0x03, 0x33, "other", 9.999, 999, 999),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        let (store, _dir) = test_store();
        let app = router(store);
        app.clone()
            .oneshot(post_traces(CT_PROTOBUF, req.encode_to_vec()))
            .await
            .unwrap();

        let resp = app
            .clone()
            .oneshot(get("/v1/sessions/sess-9"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let roll = json_body(resp).await;
        assert_eq!(roll["session_id"], "sess-9");
        assert_eq!(roll["span_count"], 2);
        assert_eq!(roll["trace_count"], 2);
        // 0.001 + 0.002, tolerant of float representation.
        assert!(
            (roll["cost_usd"].as_f64().unwrap() - 0.003).abs() < 1e-9,
            "cost rollup: {}",
            roll["cost_usd"]
        );
        assert_eq!(roll["tokens"]["prompt"], 300);
        assert_eq!(roll["tokens"]["completion"], 110);
        assert_eq!(roll["start_unix_nano"], 1_000 * 0x11);
        assert_eq!(roll["end_unix_nano"], 1_000 * 0x22 + 500);
        assert_eq!(roll["truncated"], false);

        // Unknown session → 404.
        let resp = app.oneshot(get("/v1/sessions/nope")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn stats_endpoint_reports_hot_backlog() {
        let (store, _dir) = test_store();
        let app = router(store);
        // One span ingested → backlog of 1, healthy (not shedding, no rejections).
        app.clone()
            .oneshot(post_traces(CT_JSON, OTLP_JSON.as_bytes().to_vec()))
            .await
            .unwrap();

        let resp = app.oneshot(get("/v1/stats")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let stats = json_body(resp).await;
        assert_eq!(stats["hot_spans"], 1);
        assert_eq!(stats["shedding"], false);
        assert_eq!(stats["rejections"], 0);
        assert!(stats["channel_capacity"].as_u64().unwrap() >= 1);
    }

    #[tokio::test]
    async fn oversized_payload_is_offloaded_and_fetchable() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            dir.path(),
            StoreConfig {
                blob_offload_bytes: 1_024, // small cap so a modest test payload trips it
                ..StoreConfig::default()
            },
        )
        .unwrap();
        let app = router(store);

        let big = "R".repeat(5_000);
        let span = Span {
            trace_id: vec![0x55; 16],
            span_id: vec![0x66; 8],
            name: "chat".to_string(),
            attributes: vec![
                str_kv("openinference.span.kind", "LLM"),
                str_kv("input.value", &big),
            ],
            ..Default::default()
        };
        let req = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![span],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        app.clone()
            .oneshot(post_traces(CT_PROTOBUF, req.encode_to_vec()))
            .await
            .unwrap();

        // Read back: input_value is a compact reference, not the 5k payload — and the raw
        // `input.value` attribute was offloaded too, so the Parquet raw column stays lean.
        let resp = app.clone().oneshot(get("/v1/spans")).await.unwrap();
        let spans: Vec<serde_json::Value> =
            serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(spans.len(), 1);
        let reference = spans[0]["input_value"].as_str().unwrap().to_string();
        assert!(reference.starts_with("evald-blob:"), "got {reference}");
        assert_eq!(
            spans[0]["raw_attributes"]["evald.blob.input"]["bytes"],
            5_000
        );
        let raw_input = spans[0]["raw_attributes"]["input.value"].as_str().unwrap();
        assert!(
            raw_input.starts_with("evald-blob:"),
            "raw input.value must be offloaded too, got {raw_input}"
        );

        // Fetch the blob → the original bytes come back verbatim.
        let key = reference.strip_prefix("evald-blob:").unwrap();
        let resp = app
            .clone()
            .oneshot(get(&format!("/v1/blobs/{key}")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = body_bytes(resp).await;
        assert_eq!(bytes.len(), 5_000);
        assert_eq!(&bytes[..], big.as_bytes());

        // Unknown blob → 404.
        let resp = app.oneshot(get("/v1/blobs/deadbeef")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    // --- scores ------------------------------------------------------------------

    fn post_json(uri: &str, body: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, CT_JSON)
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    fn get(uri: &str) -> Request<Body> {
        Request::builder()
            .method("GET")
            .uri(uri)
            .body(Body::empty())
            .unwrap()
    }

    async fn json_body(resp: Response) -> serde_json::Value {
        serde_json::from_slice(&body_bytes(resp).await).unwrap()
    }

    #[tokio::test]
    async fn post_score_then_query_by_span() {
        let (store, _dir) = test_store();
        let app = router(store);
        let resp = app
            .clone()
            .oneshot(post_json(
                "/v1/scores",
                r#"{"span_id":"aa","name":"exact_match","value":1,"source":"eval"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let created = json_body(resp).await;
        assert_eq!(created["ids"].as_array().unwrap().len(), 1);

        let resp = app.oneshot(get("/v1/scores?span_id=aa")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let scores = json_body(resp).await;
        assert_eq!(scores[0]["name"], "exact_match");
        assert_eq!(scores[0]["num_value"], 1.0);
        assert_eq!(scores[0]["target_type"], "span");
        assert_eq!(scores[0]["target_id"], "aa");
        assert_eq!(scores[0]["data_type"], "numeric"); // inferred from a numeric value
        assert_eq!(scores[0]["source"], "eval");
    }

    #[tokio::test]
    async fn queries_are_saved_listed_replaced_and_deleted() {
        let (store, dir) = test_store();
        let app = router(store);
        let send = |app: Router, method: &str, uri: &str, body: &str| {
            let req = Request::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, CT_JSON)
                .body(Body::from(body.to_string()))
                .unwrap();
            async move { app.oneshot(req).await.unwrap() }
        };
        let put = r#"{"sql":"SELECT model, COUNT(*) AS n FROM spans GROUP BY model"}"#;
        let resp = send(app.clone(), "PUT", "/v1/queries/by-model", put).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert_eq!(json_body(resp).await["name"], "by-model");
        let resp = send(
            app.clone(),
            "PUT",
            "/v1/queries/by-model.sql",
            r#"{"sql":"SELECT 1"}"#,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK, "replaced");

        let resp = app.clone().oneshot(get("/v1/queries")).await.unwrap();
        let listed = json_body(resp).await;
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["name"], "by-model");
        assert_eq!(listed[0]["sql"], "SELECT 1\n");
        assert!(dir.path().join("queries/by-model.sql").is_file());

        // One `.sql` is dropped, once: the reply names the query as it is saved and listed.
        let resp = send(
            app.clone(),
            "PUT",
            "/v1/queries/report.sql.sql",
            r#"{"sql":"SELECT 2"}"#,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert_eq!(json_body(resp).await["name"], "report.sql.sql");
        assert!(dir.path().join("queries/report.sql.sql").is_file());
        let resp = send(app.clone(), "DELETE", "/v1/queries/report.sql.sql", "").await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert!(!dir.path().join("queries/report.sql.sql").exists());

        // A write, a second statement, a name that leaves the directory: refused, nothing saved.
        for (uri, body) in [
            ("/v1/queries/drop", r#"{"sql":"DELETE FROM spans"}"#),
            ("/v1/queries/two", r#"{"sql":"SELECT 1; SELECT 2"}"#),
            ("/v1/queries/..%2Fescape", r#"{"sql":"SELECT 1"}"#),
            ("/v1/queries/ok", "not json"),
        ] {
            let resp = send(app.clone(), "PUT", uri, body).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri} {body}");
        }
        assert!(!dir.path().join("escape.sql").exists());
        assert!(!dir.path().join("queries/drop.sql").exists());

        let resp = send(app.clone(), "DELETE", "/v1/queries/by-model", "").await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        let resp = send(app.clone(), "DELETE", "/v1/queries/by-model", "").await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn the_eval_routes_list_runs_and_compare_them_item_by_item() {
        // No runs yet: an empty list, and nothing to compare.
        let (store, _empty) = test_store();
        let app = router(store);
        let resp = app.clone().oneshot(get("/v1/eval/runs")).await.unwrap();
        assert_eq!(json_body(resp).await, serde_json::json!([]));
        let resp = app.oneshot(get("/v1/eval/compare")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // Two runs of one eval; the second gets the span item wrong.
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("store");
        let dataset = dir.path().join("d.jsonl");
        let config = dir.path().join("e.yaml");
        std::fs::write(
            &config,
            "name: support\ndataset: ./d.jsonl\nevaluators:\n  - type: exact_match\n",
        )
        .unwrap();
        let mut ids = Vec::new();
        for (n, output) in ["yes", "nope"].into_iter().enumerate() {
            std::fs::write(
                &dataset,
                format!(
                    "{{\"span_id\":\"00000000000000a1\",\"output\":\"{output}\",\"expected_output\":\"yes\"}}\n\
                     {{\"session_id\":\"sess-1\",\"output\":\"x\",\"expected_output\":\"x\"}}\n"
                ),
            )
            .unwrap();
            let json = dir.path().join(format!("run{n}.json"));
            let reports = crate::report::Outputs {
                json: Some(&json),
                markdown: None,
                stdout: false,
            };
            crate::eval::run_command_reports(&config, &data_dir, None, reports, false)
                .await
                .unwrap();
            let doc: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&json).unwrap()).unwrap();
            ids.push(doc["run_id"].as_str().unwrap().to_string());
        }
        let (first, second) = (&ids[0], &ids[1]);
        let store = Store::open(&data_dir, StoreConfig::default()).unwrap();
        let app = router(store);
        let ask = |uri: String| {
            let app = app.clone();
            async move { app.oneshot(get(&uri)).await.unwrap() }
        };

        let runs = json_body(ask("/v1/eval/runs".into()).await).await;
        assert_eq!(runs[0]["run_id"], second.as_str(), "newest first");
        assert_eq!(runs[0]["name"], "support");
        assert_eq!(runs[0]["means"]["exact_match"], 0.5);
        assert_eq!(runs[1]["means"]["exact_match"], 1.0);

        // By default: the newest run against the one before it, as `eval compare --json` says,
        // with each item's change and what it is.
        let resp = ask("/v1/eval/compare".into()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let doc = json_body(resp).await;
        assert_eq!(doc["kind"], "eval_compare");
        assert_eq!(
            (&doc["run_a"], &doc["run_b"]),
            (&serde_json::json!(first), &serde_json::json!(second))
        );
        assert_eq!(doc["evaluators"][0]["name"], "exact_match");
        assert_eq!(doc["evaluators"][0]["delta"], -0.5);
        assert_eq!(doc["evaluators"][0]["regressed"], true);
        let pairs = &doc["items"]["exact_match"]["pairs"];
        assert_eq!(pairs[0]["key"], "00000000000000a1");
        assert_eq!(pairs[0]["delta"], -1.0);
        assert_eq!(
            pairs[0]["target"],
            serde_json::json!({"type": "span", "id": "00000000000000a1"})
        );
        assert_eq!(pairs[1]["target"]["type"], "session");
        // Only an output changed, not the test cases: the runs are comparable.
        assert!(doc["dataset_change"].is_null(), "{}", doc["dataset_change"]);

        // Any drop fails the gate without the significance test; runs named either way round.
        let doc = json_body(
            ask(format!(
                "/v1/eval/compare?a={first}&b={second}&significance=false"
            ))
            .await,
        )
        .await;
        assert_eq!(doc["passed"], false);
        let doc = json_body(
            ask(format!(
                "/v1/eval/compare?a={second}&b={first}&significance=false"
            ))
            .await,
        )
        .await;
        assert_eq!(doc["passed"], true);
        assert_eq!(doc["items"]["exact_match"]["pairs"][1]["delta"], 1.0);

        // An unknown run, a first run with no run A, and bad gate settings are refused.
        let resp = ask(format!("/v1/eval/compare?a={first}&b=ghost")).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert!(String::from_utf8(body_bytes(resp).await.to_vec())
            .unwrap()
            .contains("unknown run id"));
        let resp = ask(format!("/v1/eval/compare?b={first}")).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        for q in ["alpha=2", "alpha=0", "tolerance=-1"] {
            let resp = ask(format!("/v1/eval/compare?{q}")).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{q}");
        }
    }

    #[tokio::test]
    async fn sessions_are_added_to_a_named_dataset_and_listed() {
        let (store, dir) = test_store();
        let app = router(store);
        let list = |app: Router| async move {
            let resp = app.oneshot(get("/v1/datasets")).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            json_body(resp).await
        };
        assert_eq!(list(app.clone()).await, serde_json::json!([]));

        let add = |app: Router, name: &str, body: &str| {
            let req = post_json(&format!("/v1/datasets/{name}/items"), body);
            async move { app.oneshot(req).await.unwrap() }
        };
        let resp = add(
            app.clone(),
            "picked",
            r#"{"items":[{"session_id":"s1"},{"session_id":"s2"}]}"#,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let r = json_body(resp).await;
        assert_eq!(
            (r["added"].as_u64(), r["total"].as_u64()),
            (Some(2), Some(2))
        );
        assert_eq!(r["path"], "datasets/picked.jsonl");

        // The same session again is left out; a new one is added after the first two.
        let resp = add(
            app.clone(),
            "picked.jsonl",
            r#"{"items":[{"session_id":"s2"},{"session_id":"s3"}]}"#,
        )
        .await;
        let r = json_body(resp).await;
        assert_eq!(
            (
                r["added"].as_u64(),
                r["duplicates"].as_u64(),
                r["total"].as_u64()
            ),
            (Some(1), Some(1), Some(3))
        );
        let text = std::fs::read_to_string(dir.path().join("datasets/picked.jsonl")).unwrap();
        let ids: Vec<String> = text
            .lines()
            .map(|l| {
                serde_json::from_str::<serde_json::Value>(l).unwrap()["session_id"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(ids, ["s1", "s2", "s3"]);
        let manifest =
            crate::dataset::version::Manifest::read(&dir.path().join("datasets/picked.jsonl"))
                .unwrap()
                .unwrap();
        assert_eq!(manifest.sources.len(), 2);
        assert_eq!(manifest.sources[0].kind, "ui");
        assert!(
            manifest.sources[1].detail.contains("s2, s3"),
            "{:?}",
            manifest.sources
        );

        let listed = list(app.clone()).await;
        assert_eq!(listed[0]["name"], "picked");
        assert_eq!(listed[0]["items"], 3);
        assert_eq!(listed[0]["hash"], r["hash"]);

        // One `.jsonl` is dropped from a name, once: `picked.jsonl.jsonl` is its own dataset,
        // not `picked`, and it is listed under a name that leads back to it.
        let resp = add(
            app.clone(),
            "picked.jsonl.jsonl",
            r#"{"items":[{"session_id":"s9"}]}"#,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let r = json_body(resp).await;
        assert_eq!(r["path"], "datasets/picked.jsonl.jsonl");
        assert_eq!(r["dataset"], "picked.jsonl.jsonl");
        assert_eq!(r["total"], 1);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("datasets/picked.jsonl"))
                .unwrap()
                .lines()
                .count(),
            3
        );
        let names: Vec<serde_json::Value> = list(app.clone())
            .await
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["name"].clone())
            .collect();
        assert_eq!(names, ["picked", "picked.jsonl.jsonl"]);
        let resp = add(
            app.clone(),
            "picked.jsonl.jsonl",
            r#"{"items":[{"session_id":"s10"}]}"#,
        )
        .await;
        assert_eq!(json_body(resp).await["total"], 2);

        // A name that would leave the directory, an empty or an unreadable body: refused.
        for (name, body) in [
            ("..%2Fescape", r#"{"items":[{"session_id":"s"}]}"#),
            (".hidden", r#"{"items":[{"session_id":"s"}]}"#),
            ("ok", r#"{"items":[]}"#),
            ("ok", r#"{"items":[{"input":"no output, no provenance"}]}"#),
            ("ok", "not json"),
        ] {
            let resp = add(app.clone(), name, body).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{name} {body}");
        }
        assert!(!dir.path().join("escape.jsonl").exists());
        assert!(!dir.path().join("datasets/ok.jsonl").exists());
    }

    #[tokio::test]
    async fn the_review_routes_queue_and_label_as_the_cli_does() {
        let (store, _dir) = test_store();
        let mut span = crate::store::test_span(&format!("{:032x}", 1), "00000000000000aa", 1_000);
        span.name = "answer".into();
        span.output_value = Some("4".into());
        store.append(vec![span]).await.unwrap();
        let app = router(store);

        let spec = r#"{"sql":"SELECT span_id FROM spans","rubric":["correct=pass","helpful=1..5"],
                       "reviewer":"dana"}"#;
        let resp = app
            .clone()
            .oneshot(post_json("/v1/review/queue", spec))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let q = json_body(resp).await;
        assert_eq!(q["queued"], 1);
        assert_eq!(q["items"][0]["target_type"], "span");
        assert_eq!(q["items"][0]["target_id"], "00000000000000aa");
        assert_eq!(q["items"][0]["output"], "4");
        assert_eq!(q["rubric"][1]["scale"]["kind"], "range");

        let label = r#"{"target_type":"span","target_id":"00000000000000aa","reviewer":"dana",
                        "rubric":["correct=pass","helpful=1..5"],"values":{"correct":1,"helpful":5}}"#;
        let resp = app
            .clone()
            .oneshot(post_json("/v1/review/labels", label))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert_eq!(json_body(resp).await["ids"].as_array().unwrap().len(), 2);
        // Labelled in full: the queue no longer holds it for dana.
        let resp = app
            .clone()
            .oneshot(post_json("/v1/review/queue", spec))
            .await
            .unwrap();
        let q = json_body(resp).await;
        assert_eq!(
            (q["done"].as_u64(), q["items"].as_array().unwrap().len()),
            (Some(1), 0)
        );

        let off_scale = label.replace(r#""helpful":5"#, r#""helpful":7"#);
        let resp = app
            .clone()
            .oneshot(post_json("/v1/review/labels", &off_scale))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let resp = app
            .oneshot(post_json(
                "/v1/review/queue",
                r#"{"rubric":["a=9..1"],"reviewer":"dana"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_page_on_another_site_cannot_label_through_the_browser() {
        // Both review routes, each with the body it takes and the status it answers when allowed.
        let routes = [
            (
                "/v1/review/labels",
                r#"{"target_type":"span","target_id":"aa","reviewer":"x",
                    "rubric":["correct=pass"],"values":{"correct":1}}"#,
                StatusCode::CREATED,
            ),
            (
                "/v1/review/queue",
                r#"{"sql":"SELECT span_id FROM spans","rubric":["correct=pass"],"reviewer":"x"}"#,
                StatusCode::OK,
            ),
        ];
        let req = |uri: &str, body: &str, origin: Option<&str>, host: &str, token: Option<&str>| {
            let mut r = Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::HOST, host)
                .header(header::CONTENT_TYPE, "text/plain");
            if let Some(o) = origin {
                r = r.header(header::ORIGIN, o);
            }
            if let Some(t) = token {
                r = r.header(header::AUTHORIZATION, format!("Bearer {t}"));
            }
            r.body(Body::from(body.to_string())).unwrap()
        };
        let (store, _dir) = test_store();
        let app = router(store);
        let (store, _gdir) = test_store();
        let gated = auth_router(store);
        for (uri, body, ok) in routes {
            for (origin, host, allowed) in [
                // Another site.
                (Some("https://evil.example"), "127.0.0.1:4318", false),
                // DNS rebinding: the attacker's name, resolved to this server, is sent as both.
                (Some("http://evil.example:4318"), "evil.example:4318", false),
                // The console, opened at an address or on this machine.
                (Some("http://10.0.0.5:4318"), "10.0.0.5:4318", true),
                (Some("http://[::1]:4318"), "[::1]:4318", true),
                (Some("http://127.0.0.1:5173"), "127.0.0.1:4318", true),
                // No Origin: curl, a script, an agent.
                (None, "127.0.0.1:4318", true),
            ] {
                let want = if allowed { ok } else { StatusCode::FORBIDDEN };
                let resp = app
                    .clone()
                    .oneshot(req(uri, body, origin, host, None))
                    .await
                    .unwrap();
                assert_eq!(resp.status(), want, "{uri}: {origin:?} on {host}");
            }
            // Behind the gate, the token is the proof (a header-injecting proxy adds it for the
            // console): with it a page by name passes, without it nothing does.
            let named = (Some("https://evald.corp"), "evald.corp");
            let resp = gated
                .clone()
                .oneshot(req(uri, body, named.0, named.1, Some(TEST_TOKEN)))
                .await
                .unwrap();
            assert_eq!(resp.status(), ok, "{uri} behind the gate, with a token");
            let resp = gated
                .clone()
                .oneshot(req(uri, body, named.0, named.1, None))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{uri} without one");
        }
    }

    #[tokio::test]
    async fn no_route_takes_a_write_from_a_page_on_another_site() {
        // Every write route, each with a body a script could send it.
        let routes = [
            ("/v1/traces", r#"{"resourceSpans":[]}"#),
            ("/v1/logs", r#"{"resourceLogs":[]}"#),
            ("/v1/scores", r#"{"span_id":"aa","name":"n","value":1}"#),
            ("/v1/span_annotations", r#"{"data":[]}"#),
            ("/v1/sql", r#"{"sql":"SELECT 1"}"#),
            (
                "/v1/review/queue",
                r#"{"sql":"SELECT span_id FROM spans","rubric":["c=pass"],"reviewer":"x"}"#,
            ),
            (
                "/v1/review/labels",
                r#"{"target_type":"span","target_id":"aa","reviewer":"x","rubric":["c=pass"],"values":{"c":1}}"#,
            ),
            (
                "/v1/datasets/cross/items",
                r#"{"items":[{"session_id":"s1"}]}"#,
            ),
            ("/mcp", MCP_INIT),
        ];
        let post = |uri: &str, body: &str, origin: Option<&str>, host: &str, token: bool| {
            // text/plain: the type a page on another site can send without a preflight.
            let mut r = Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::HOST, host)
                .header(header::CONTENT_TYPE, "text/plain");
            if let Some(o) = origin {
                r = r.header(header::ORIGIN, o);
            }
            if token {
                r = r.header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"));
            }
            r.body(Body::from(body.to_string())).unwrap()
        };
        let (store, dir) = test_store();
        let app = router(store);
        let (store, _gdir) = test_store();
        let gated = auth_router(store);
        for (uri, body) in routes {
            for (origin, host) in [
                (Some("https://evil.example"), "127.0.0.1:4318"),
                (Some("http://evil.example:4318"), "evil.example:4318"), // DNS rebinding
            ] {
                let resp = app
                    .clone()
                    .oneshot(post(uri, body, origin, host, false))
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{uri}: {origin:?}");
            }
            // Refused before the handler: nothing was written (the dataset is made below, by
            // the allowed requests).
            if uri.starts_with("/v1/datasets/") {
                assert!(
                    !dir.path().join("datasets/cross.jsonl").exists(),
                    "{uri} wrote a dataset from another site"
                );
            }
            // A script (no Origin) and a page on this machine reach the handler, whatever it
            // then answers.
            for origin in [None, Some("http://localhost:3000")] {
                let resp = app
                    .clone()
                    .oneshot(post(uri, body, origin, "127.0.0.1:4318", false))
                    .await
                    .unwrap();
                assert_ne!(resp.status(), StatusCode::FORBIDDEN, "{uri}: {origin:?}");
            }
            // Behind the gate a valid token is the proof (`/mcp` keeps its own loopback rule).
            if uri != "/mcp" {
                let resp = gated
                    .clone()
                    .oneshot(post(
                        uri,
                        body,
                        Some("https://evald.corp"),
                        "evald.corp",
                        true,
                    ))
                    .await
                    .unwrap();
                let st = resp.status();
                assert!(
                    st != StatusCode::FORBIDDEN && st != StatusCode::UNAUTHORIZED,
                    "{uri}: {st}"
                );
            }
        }
        // A read is not a write: a page elsewhere cannot read the answer without CORS anyway.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/v1/stats")
                    .header(header::ORIGIN, "https://evil.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_posted_human_label_keeps_its_reviewer() {
        let (store, _dir) = test_store();
        let app = router(store);
        let resp = app
            .clone()
            .oneshot(post_json(
                "/v1/scores",
                r#"{"span_id":"ab","name":"correct","value":1,"source":"human","reviewer":" bob "}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let resp = app.oneshot(get("/v1/scores?span_id=ab")).await.unwrap();
        let scores = json_body(resp).await;
        assert_eq!(scores[0]["reviewer"], "bob", "trimmed and kept");
        assert_eq!(scores[0]["source"], "human");
    }

    #[tokio::test]
    async fn post_scores_array_and_categorical_value() {
        let (store, _dir) = test_store();
        let app = router(store);
        let resp = app
            .clone()
            .oneshot(post_json(
                "/v1/scores",
                r#"[{"trace_id":"tt","name":"helpfulness","value":"good"},
                    {"span_id":"sp","name":"latency","value":1234}]"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert_eq!(json_body(resp).await["ids"].as_array().unwrap().len(), 2);

        let resp = app.oneshot(get("/v1/scores?trace_id=tt")).await.unwrap();
        let scores = json_body(resp).await;
        assert_eq!(scores[0]["str_value"], "good");
        assert_eq!(scores[0]["data_type"], "categorical"); // inferred from a string value
    }

    #[tokio::test]
    async fn score_targeting_an_ingested_span_reports_matched() {
        let (store, _dir) = test_store();
        let app = router(store);
        // Ingest trace 11..×16 with span 22..×8 (from `sample_request`).
        app.clone()
            .oneshot(post_traces(CT_PROTOBUF, sample_request().encode_to_vec()))
            .await
            .unwrap();
        let tid = "11".repeat(16);
        let sid = "22".repeat(8);
        let body = format!(r#"{{"trace_id":"{tid}","span_id":"{sid}","name":"q","value":1}}"#);
        let resp = app.oneshot(post_json("/v1/scores", &body)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let j = json_body(resp).await;
        assert_eq!(j["join"]["matched"], 1);
        assert_eq!(j["join"]["unmatched"], 0);
    }

    #[tokio::test]
    async fn strict_mode_rejects_a_dangling_span_reference() {
        let (store, _dir) = test_store();
        let app = router(store);
        app.clone()
            .oneshot(post_traces(CT_PROTOBUF, sample_request().encode_to_vec()))
            .await
            .unwrap();
        let tid = "11".repeat(16);
        // A span id that is NOT in that (existing) trace → provably Unmatched.
        let body =
            format!(r#"{{"trace_id":"{tid}","span_id":"deadbeefdeadbeef","name":"q","value":1}}"#);
        let resp = app
            .clone()
            .oneshot(post_json("/v1/scores?strict=true", &body))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let j = json_body(resp).await;
        assert_eq!(j["join"]["unmatched"], 1);

        // Without strict, the same write is stored but the dangling reference is surfaced.
        let resp = app.oneshot(post_json("/v1/scores", &body)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let j = json_body(resp).await;
        assert_eq!(j["join"]["unmatched"], 1);
        assert!(!j["join"]["warnings"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn span_only_score_without_trace_hint_is_unverified_not_unmatched() {
        // A span id alone (no trace_id, no ingest) can't be proven absent, so it is reported
        // as unverified — and strict mode must NOT reject it (absence is not proven).
        let (store, _dir) = test_store();
        let app = router(store);
        let resp = app
            .oneshot(post_json(
                "/v1/scores?strict=true",
                r#"{"span_id":"ff","name":"q","value":1}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let j = json_body(resp).await;
        assert_eq!(j["join"]["unverified"], 1);
        assert_eq!(j["join"]["unmatched"], 0);
    }

    #[tokio::test]
    async fn post_score_without_target_or_value_is_400() {
        let (store, _dir) = test_store();
        let app = router(store);
        let no_target = app
            .clone()
            .oneshot(post_json("/v1/scores", r#"{"name":"x","value":1}"#))
            .await
            .unwrap();
        assert_eq!(no_target.status(), StatusCode::BAD_REQUEST);
        let no_value = app
            .oneshot(post_json("/v1/scores", r#"{"span_id":"aa","name":"x"}"#))
            .await
            .unwrap();
        assert_eq!(no_value.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn span_annotations_phoenix_envelope_maps_to_scores() {
        let (store, _dir) = test_store();
        let app = router(store);
        let body = r#"{"data":[{
            "span_id":"abc","name":"correctness","annotator_kind":"HUMAN",
            "result":{"label":"correct","score":0.9,"explanation":"looks right"},
            "identifier":"run-1"
        }]}"#;
        let resp = app
            .clone()
            .oneshot(post_json("/v1/span_annotations", body))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let out = json_body(resp).await;
        let id = out["data"][0]["id"].as_str().unwrap().to_string();
        assert_eq!(id, "abc:correctness:run-1"); // upsert id derived from identifier

        // The annotation is retrievable as a score on the span.
        let resp = app
            .clone()
            .oneshot(get("/v1/scores?span_id=abc"))
            .await
            .unwrap();
        let scores = json_body(resp).await;
        assert_eq!(scores[0]["name"], "correctness");
        assert_eq!(scores[0]["num_value"], 0.9);
        assert_eq!(scores[0]["str_value"], "correct");
        assert_eq!(scores[0]["comment"], "looks right");
        assert_eq!(scores[0]["source"], "human");

        // GET /v1/scores/{id}
        let resp = app
            .clone()
            .oneshot(get(&format!("/v1/scores/{id}")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(json_body(resp).await["id"], id);

        // Re-POST with the same identifier upserts (no duplicate).
        app.clone()
            .oneshot(post_json("/v1/span_annotations", body))
            .await
            .unwrap();
        let resp = app.oneshot(get("/v1/scores?span_id=abc")).await.unwrap();
        assert_eq!(json_body(resp).await.as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn get_unknown_score_is_404() {
        let (store, _dir) = test_store();
        let resp = router(store).oneshot(get("/v1/scores/nope")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn body_limit_caps_decompressed_size_not_compressed() {
        use flate2::{write::GzEncoder, Compression};
        use std::io::Write as _;

        // A tiny gzip that inflates well past the limit — the classic decompression bomb.
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&vec![0u8; 8192]).unwrap(); // 8 KiB decompressed
        let gz = enc.finish().unwrap();
        assert!(
            gz.len() < 1024,
            "gzip of zeros is tiny ({} bytes)",
            gz.len()
        );

        let (store, _dir) = test_store();
        let app = build_router(store, 1024, Auth::disabled()); // 1 KiB decompressed cap
        let req = Request::builder()
            .method("POST")
            .uri("/v1/traces")
            .header(header::CONTENT_TYPE, CT_PROTOBUF)
            .header(header::CONTENT_ENCODING, "gzip")
            .body(Body::from(gz))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        // 413 means the cap was enforced on the INFLATED body. (With the limit outside
        // decompression it would cap the tiny compressed body, let the bomb through, and
        // fail later at protobuf decode with 400.)
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    // --- bearer-token auth gate ------------------------------------------------------

    const TEST_TOKEN: &str = "test-token-0123456789";

    /// A GET with an optional `Authorization: Bearer <token>` header.
    fn get_bearer(uri: &str, token: Option<&str>) -> Request<Body> {
        let mut b = Request::builder().method("GET").uri(uri);
        if let Some(t) = token {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        b.body(Body::empty()).unwrap()
    }

    fn auth_router(store: Store) -> Router {
        router_with_auth(store, Auth::from_tokens([TEST_TOKEN]).unwrap())
    }

    // --- OTLP logs door: POST /v1/logs --------------------------------------------

    fn post_logs(content_type: &str, body: impl Into<Body>) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri("/v1/logs")
            .header(header::CONTENT_TYPE, content_type)
            .body(body.into())
            .unwrap()
    }

    fn eval_log_request() -> ExportLogsServiceRequest {
        use opentelemetry_proto::tonic::logs::v1::LogRecord;
        crate::logs::tests::request(
            "my.evals",
            "app",
            vec![LogRecord {
                event_name: crate::evalevent::EVENT_NAME.into(),
                time_unix_nano: 1_700_000_000_000_000_000,
                trace_id: vec![0x11; 16],
                span_id: vec![0x22; 8],
                attributes: vec![
                    str_kv("gen_ai.evaluation.name", "faithfulness"),
                    dbl_kv("gen_ai.evaluation.score.value", 0.5),
                ],
                ..Default::default()
            }],
        )
    }

    /// One unrecognised record in OTLP-JSON, int64s spelled as strings as the mapping requires.
    const LOGS_JSON: &str = r#"{"resourceLogs":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"app"}}]},"scopeLogs":[{"scope":{"name":"app.logger"},"logRecords":[{"timeUnixNano":"1700000000000000000","severityText":"INFO","body":{"stringValue":"hello"},"attributes":[{"key":"n","value":{"intValue":"3"}}]}]}]}]}"#;

    #[tokio::test]
    async fn logs_protobuf_export_stores_the_evaluation_and_replies_in_kind() {
        let (store, _dir) = test_store();
        let resp = router(store.clone())
            .oneshot(post_logs(CT_PROTOBUF, eval_log_request().encode_to_vec()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            CT_PROTOBUF
        );
        let reply = ExportLogsServiceResponse::decode(body_bytes(resp).await.as_ref())
            .expect("a logs reply");
        assert!(reply.partial_success.is_none());

        let scores = store
            .scores_for_target(&ScoreTarget::Span("22".repeat(8)))
            .unwrap();
        assert_eq!(scores.len(), 1);
        assert_eq!(scores[0].name, "faithfulness");
        assert_eq!(scores[0].num_value, Some(0.5));
        assert_eq!(store.span_count().unwrap(), 0, "a score, not a span");
    }

    #[tokio::test]
    async fn logs_json_is_acknowledged_and_an_unrecognised_record_is_not_stored() {
        let (store, _dir) = test_store();
        let resp = router(store.clone())
            .oneshot(post_logs(CT_JSON, LOGS_JSON))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "dropping is policy, not a failure"
        );
        assert_eq!(resp.headers().get(header::CONTENT_TYPE).unwrap(), CT_JSON);
        assert_eq!(store.span_count().unwrap(), 0);
    }

    #[tokio::test]
    async fn logs_all_keeps_an_unrecognised_record_as_a_span() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            dir.path(),
            StoreConfig {
                logs: crate::logs::LogsPolicy::All,
                compact_interval: None,
                ..StoreConfig::default()
            },
        )
        .unwrap();
        let resp = router(store.clone())
            .oneshot(post_logs(CT_JSON, LOGS_JSON))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = router(store).oneshot(get("/v1/spans")).await.unwrap();
        let spans: Vec<serde_json::Value> =
            serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0]["name"], "hello");
        assert_eq!(spans[0]["service_name"], "app");
        assert_eq!(spans[0]["raw_attributes"]["n"], 3);
        assert_eq!(spans[0]["raw_attributes"]["log.severity_text"], "INFO");
    }

    #[tokio::test]
    async fn logs_undecodable_bodies_are_400() {
        let (store, _dir) = test_store();
        for (ct, body) in [(CT_PROTOBUF, &b"\xff\xff\xff"[..]), (CT_JSON, &b"{"[..])] {
            let resp = router(store.clone())
                .oneshot(post_logs(ct, body.to_vec()))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{ct}");
        }
    }

    #[tokio::test]
    async fn logs_door_is_behind_the_auth_gate() {
        let (store, _dir) = test_store();
        let resp = auth_router(store.clone())
            .oneshot(post_logs(CT_PROTOBUF, eval_log_request().encode_to_vec()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(store
            .scores_for_target(&ScoreTarget::Span("22".repeat(8)))
            .unwrap()
            .is_empty());
    }

    // --- Claude Code over both signals: one call, one span ------------------------

    /// The sum of a `/metrics` counter family's samples (every label set).
    async fn metric_sum(store: &Store, name: &str) -> f64 {
        let resp = router(store.clone())
            .oneshot(get("/metrics"))
            .await
            .unwrap();
        let text = String::from_utf8(body_bytes(resp).await.to_vec()).unwrap();
        text.lines()
            .filter(|l| l.starts_with(name) && !l.starts_with('#'))
            .filter(|l| l[name.len()..].starts_with(['{', ' ']))
            .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
            .sum()
    }

    /// Claude Code with tracing on describes every API call as an event AND a span. Sent in
    /// either order, each call must be stored once and counted once, and the call only the span
    /// describes (the permission classifier's) must still arrive.
    #[tokio::test]
    async fn claude_code_calls_sent_on_both_signals_are_stored_and_counted_once() {
        use crate::claude_code::tests::{TRACED_LOGS, TRACED_SPANS};
        for logs_first in [true, false] {
            let (store, _dir) = test_store();
            let mut sends = vec![("/v1/logs", TRACED_LOGS), ("/v1/traces", TRACED_SPANS)];
            if !logs_first {
                sends.reverse();
            }
            for (uri, body) in sends {
                let resp = router(store.clone())
                    .oneshot(post_json(uri, body))
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK, "{uri}");
            }
            let spans = store.query(None, 1000).unwrap();
            let llm: Vec<_> = spans
                .iter()
                .filter(|s| s.name == "claude_code.llm_request")
                .collect();
            let distinct: HashSet<&str> = llm
                .iter()
                .map(|s| s.raw_attributes["request_id"].as_str().unwrap())
                .collect();
            assert_eq!(
                distinct.len(),
                3,
                "two calls on both signals, one span-only"
            );
            assert_eq!(
                llm.len(),
                3,
                "each call stored once (logs first: {logs_first})"
            );
            assert_eq!(
                metric_sum(&store, "evald_llm_requests_total").await,
                3.0,
                "and counted once (logs first: {logs_first})"
            );
            // Two LLM copies either way; with the span first the tool event is dropped too.
            assert_eq!(
                store.duplicate_calls_dropped(),
                if logs_first { 2 } else { 3 }
            );
            // The tool call: with the span first its event copy is dropped; with the event
            // first both are kept (the span cannot be dropped), which the docs state.
            let tools = spans
                .iter()
                .filter(|s| s.name == "claude_code.tool")
                .count();
            assert_eq!(tools, if logs_first { 2 } else { 1 });
        }
    }

    /// Re-sending the same events (an exporter retry after a lost reply) stores nothing new.
    #[tokio::test]
    async fn claude_code_events_resent_are_not_counted_again() {
        use crate::claude_code::tests::EVENTS_ONLY;
        let (store, _dir) = test_store();
        for _ in 0..2 {
            let resp = router(store.clone())
                .oneshot(post_json("/v1/logs", EVENTS_ONLY))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }
        assert_eq!(metric_sum(&store, "evald_llm_requests_total").await, 2.0);
        let cost = metric_sum(&store, "evald_llm_cost_usd_total").await;
        assert!((cost - (0.00238249 + 0.00047599)).abs() < 1e-9, "{cost}");
    }

    #[tokio::test]
    async fn sessions_list_reads_what_evald_sessions_prints_from_a_live_store() {
        use crate::claude_code::tests::EVENTS_ONLY;
        let (store, _dir) = test_store();
        let resp = router(store.clone())
            .oneshot(post_json("/v1/logs", EVENTS_ONLY))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = router(store.clone())
            .oneshot(get("/v1/sessions?limit=5"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let rows: Vec<serde_json::Value> = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["llm_calls"], 2);
        assert_eq!(rows[0]["tool_calls"], 2);
        let id = rows[0]["session_id"].as_str().unwrap().to_string();
        // The one-session read agrees with the list.
        let one = json_body(
            router(store)
                .oneshot(get(&format!("/v1/sessions/{id}")))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(one, rows[0]);
    }

    // --- observability surface: /metrics, /healthz, /readyz -----------------------

    // --- score rollup --------------------------------------------------------------

    /// The gap this closes: a multi-span agent trace whose spans are scored used to report
    /// NOTHING at the trace level, because `/v1/scores?trace_id=` only returns scores stated
    /// about the trace itself. Both are exercised here so the difference is explicit.
    #[tokio::test]
    async fn trace_rollup_answers_what_per_target_scores_cannot() {
        let (store, _dir) = test_store();

        // root → {retrieve, synthesize → {llm1, llm2}} — an ordinary agent shape.
        let mut spans = Vec::new();
        for (id, parent) in [
            ("aa", None),
            ("bb", Some("aa")),
            ("cc", Some("aa")),
            ("dd", Some("cc")),
        ] {
            let mut sp = crate::store::test_span("tt", id, 1_700_000_000_000_000_000);
            sp.parent_span_id = parent.map(str::to_string);
            spans.push(sp);
        }
        store.append(spans).await.unwrap();

        let score = |span_id: &str, v: f64| crate::model::Score {
            reviewer: None,
            id: format!("s-{span_id}"),
            target: crate::ScoreTarget::Span(span_id.to_string()),
            name: "faithfulness".into(),
            num_value: Some(v),
            str_value: None,
            data_type: crate::model::DataType::Numeric,
            source: crate::model::ScoreSource::Eval,
            comment: None,
            config_id: None,
            agg_stats: None,
            ts_unix_nano: 1,
        };
        store
            .put_scores(&[score("bb", 0.4), score("dd", 0.6)])
            .unwrap();

        let app = router(store.clone());

        // The old question: scores stated ABOUT the trace. Still legitimately empty.
        let resp = app
            .clone()
            .oneshot(get_bearer("/v1/scores?trace_id=tt", None))
            .await
            .unwrap();
        assert_eq!(body_bytes(resp).await.as_ref(), b"[]");

        // The new question: what did the trace score?
        let resp = app
            .oneshot(get_bearer("/v1/traces/tt/scores", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let rolled: serde_json::Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(rolled.as_array().unwrap().len(), 1, "{rolled}");
        let r = &rolled[0];
        assert_eq!(r["name"], "faithfulness");
        assert!((r["value"].as_f64().unwrap() - 0.5).abs() < 1e-9, "{r}");
        // A derived value must never be mistakable for a measured one.
        assert_eq!(r["measured"], false);
        assert_eq!(r["function"], "mean");
        assert_eq!(r["n"], 2);
    }

    /// A trace with no scores returns an empty list — not a fabricated zero that would read
    /// as total failure on a dashboard or fail a gate.
    #[tokio::test]
    async fn trace_rollup_of_an_unscored_trace_is_empty_not_zero() {
        let (store, _dir) = test_store();
        store
            .append(vec![crate::store::test_span("tt", "aa", 1)])
            .await
            .unwrap();
        let resp = router(store)
            .oneshot(get_bearer("/v1/traces/tt/scores", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_bytes(resp).await.as_ref(), b"[]");
    }

    // --- PII redaction -------------------------------------------------------------

    /// An OTLP span whose prompt, completion and a custom attribute all carry PII.
    const OTLP_JSON_WITH_PII: &str = r#"{
      "resourceSpans": [{
        "scopeSpans": [{
          "spans": [{
            "traceId": "0123456789abcdef0123456789abcdef",
            "spanId": "0123456789abcdef",
            "name": "chat",
            "kind": 3,
            "startTimeUnixNano": "1700000000000000000",
            "endTimeUnixNano": "1700000000500000000",
            "attributes": [
              { "key": "input.value", "value": { "stringValue": "email ada@example.com about card 4242424242424242" } },
              { "key": "output.value", "value": { "stringValue": "sent to ada@example.com" } },
              { "key": "custom.note", "value": { "stringValue": "ssn 123-45-6789, order 1234567812345678" } }
            ]
          }]
        }]
      }]
    }"#;

    /// Content: what the store ends up holding after a redacting ingest.
    #[tokio::test]
    async fn redaction_rewrites_prompts_completions_and_attributes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            dir.path(),
            StoreConfig {
                redactor: crate::redact::Redactor::build(&["all".into()], &[], "redact").unwrap(),
                ..StoreConfig::default()
            },
        )
        .unwrap();

        let resp = router(store.clone())
            .oneshot(post_traces(CT_JSON, OTLP_JSON_WITH_PII))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let rendered = serde_json::to_string(&store.query(None, 10).unwrap()).unwrap();
        for expected in ["REDACTED:email", "REDACTED:credit_card", "REDACTED:ssn"] {
            assert!(
                rendered.contains(expected),
                "missing {expected}: {rendered}"
            );
        }
        for secret in ["ada@example.com", "4242424242424242", "123-45-6789"] {
            assert!(!rendered.contains(secret), "{secret} survived: {rendered}");
        }
        // The Luhn gate protects the non-card 16-digit order number sitting right next to
        // the SSN in the same attribute — the single most important false-positive case.
        assert!(
            rendered.contains("1234567812345678"),
            "a non-Luhn order number must survive: {rendered}"
        );
        // And the scrape reports what was rewritten, per rule.
        //
        // email is 4, not 2, for one email in the prompt and one in the completion:
        // `normalize` promotes `input.value`/`output.value` into their own fields AND
        // preserves them losslessly in `raw_attributes` (the "every attribute is queryable"
        // guarantee), so both copies exist and BOTH must be scrubbed. Counting occurrences
        // in the stored representation rather than distinct source values is what makes the
        // two copies visible — the alternative would be a metric that reads as if one of
        // them had been missed.
        let body = crate::metrics::render(&store);
        assert!(
            body.contains(r#"evald_redactions_total{rule="email"} 4"#),
            "{body}"
        );
        assert!(
            body.contains(r#"evald_redactions_total{rule="credit_card"} 2"#),
            "{body}"
        );
        assert!(
            body.contains(r#"evald_redactions_total{rule="ssn"} 1"#),
            "{body}"
        );
        // A rule that is armed but never fires still publishes its series, so `rate()` has a
        // zero baseline to work from instead of the series appearing only after a first hit.
        assert!(
            body.contains(r#"evald_redactions_total{rule="phone"} 0"#),
            "{body}"
        );
    }

    /// The claim redaction actually has to make: a detected value never reaches disk — not
    /// the WAL, not a blob, not a Parquet block.
    ///
    /// Asserting the read-back API is redacted is necessary but far from sufficient: that
    /// would also pass if the raw prompt sat in the WAL and were masked on the way out. So
    /// this walks every byte of the data-dir and asserts the raw values are nowhere in it.
    /// It is the difference between redaction and a display filter.
    ///
    /// `blob_offload_bytes: 8` forces every payload out to the blob tier as well, so the
    /// walk covers WAL + blobs + Parquet rather than just the first two.
    #[tokio::test]
    async fn redacted_values_never_reach_any_on_disk_tier() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            dir.path(),
            StoreConfig {
                redactor: crate::redact::Redactor::build(&["all".into()], &[], "redact").unwrap(),
                blob_offload_bytes: 8,
                ..StoreConfig::default()
            },
        )
        .unwrap();

        let resp = router(store.clone())
            .oneshot(post_traces(CT_JSON, OTLP_JSON_WITH_PII))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        store.seal_now().await.unwrap();
        store.compact_now().await.unwrap();

        let mut scanned = 0usize;
        let mut stack = vec![dir.path().to_path_buf()];
        while let Some(path) = stack.pop() {
            for entry in std::fs::read_dir(&path).unwrap().flatten() {
                let p = entry.path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                let bytes = std::fs::read(&p).unwrap();
                scanned += 1;
                for secret in ["ada@example.com", "4242424242424242", "123-45-6789"] {
                    assert!(
                        !bytes.windows(secret.len()).any(|w| w == secret.as_bytes()),
                        "{secret:?} survived into {}",
                        p.display()
                    );
                }
            }
        }
        assert!(scanned > 0, "the walk must actually have read files");
    }

    /// With no policy configured, ingest is byte-for-byte what it was — and `/metrics`
    /// publishes no redaction family at all rather than a row of zeros.
    #[tokio::test]
    async fn redaction_off_leaves_payloads_and_metrics_untouched() {
        let (store, _dir) = test_store();
        let resp = router(store.clone())
            .oneshot(post_traces(CT_JSON, OTLP_JSON_WITH_PII))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let rendered = serde_json::to_string(&store.query(None, 10).unwrap()).unwrap();
        assert!(
            rendered.contains("ada@example.com"),
            "default must not rewrite"
        );
        assert!(!crate::metrics::render(&store).contains("evald_redactions_total"));
    }

    #[tokio::test]
    async fn a_shed_export_keeps_its_retry_after_inside_the_otlp_envelope() {
        // Any refusal on an OTLP path, whoever produced it: here a stand-in for the 429 a full
        // ingest channel answers.
        let app = Router::new()
            .route(
                "/v1/traces",
                post(|| async {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [(header::RETRY_AFTER, "1")],
                        "evald: overloaded, retry shortly\n",
                    )
                }),
            )
            .layer(axum::middleware::from_fn(otlp_error_envelope));
        let resp = app
            .clone()
            .oneshot(post_traces(CT_PROTOBUF, Vec::<u8>::new()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(resp.headers().get(header::RETRY_AFTER).unwrap(), "1");
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            CT_PROTOBUF
        );
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let status = RpcStatus::decode(body).unwrap();
        assert_eq!(status.code, 8, "RESOURCE_EXHAUSTED");
        assert_eq!(status.message, "evald: overloaded, retry shortly");

        let resp = app.oneshot(post_traces(CT_JSON, "{}")).await.unwrap();
        assert_eq!(resp.headers().get(header::CONTENT_TYPE).unwrap(), CT_JSON);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            (v["code"].as_i64(), v["message"].as_str()),
            (Some(8), Some("evald: overloaded, retry shortly"))
        );
    }

    /// A disk-floor refusal must be distinguishable from a backlog shed, on the wire.
    ///
    /// Both are retryable to an OTLP exporter, but they mean different things and need
    /// different operator responses: `429` says the client is outrunning fsync and should
    /// slow down; `503` says the node is out of disk headroom, which no amount of client
    /// backoff fixes. Collapsing them would make the two indistinguishable in an exporter's
    /// metrics, which is where an operator looks first.
    ///
    /// A floor of `u64::MAX` puts any real filesystem below it, so the path is exercised
    /// without contriving a full disk.
    #[tokio::test]
    async fn disk_floor_refuses_ingest_with_503_and_retry_after() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            dir.path(),
            StoreConfig {
                disk_min_free_bytes: u64::MAX,
                disk_check_interval: Some(std::time::Duration::from_millis(20)),
                compact_interval: None,
                ..StoreConfig::default()
            },
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !store.ingest_stats().disk_blocked {
            assert!(
                std::time::Instant::now() < deadline,
                "guardrail never sampled"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let resp = router(store.clone())
            .oneshot(post_traces(CT_JSON, OTLP_JSON))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            resp.headers().get(header::RETRY_AFTER).unwrap(),
            "30",
            "a full disk does not clear in the 1s a backlog shed advertises"
        );
        assert_eq!(
            store.ingest_stats().spans_ingested,
            0,
            "a refused batch must not be counted as durable"
        );

        // And the scrape says which of the two is happening.
        let body = crate::metrics::render(&store);
        assert!(body.contains("evald_disk_blocked 1"), "{body}");
        assert!(body.contains("evald_spans_disk_blocked_total 1"), "{body}");
    }

    /// With the guardrail disabled, `/metrics` must omit the free-space gauge rather than
    /// publish `0` — a `0` reads as "disk full" to every alert built over the series, which
    /// is exactly the false page a guardrail must not cause.
    #[tokio::test]
    async fn metrics_omits_disk_free_when_the_guardrail_is_off() {
        let (store, _dir) = test_store();
        let body = crate::metrics::render(&store);
        assert!(
            !body.contains("evald_disk_free_bytes"),
            "an unsampled probe must publish no gauge at all:\n{body}"
        );
        // The blocked gauge is still published — it is a real, known-false state.
        assert!(body.contains("evald_disk_blocked 0"), "{body}");
    }

    /// The load-bearing property of the probe wiring: `/healthz` and `/readyz` are merged
    /// AFTER the auth layer, so they answer WITHOUT a token even when the gate is armed.
    ///
    /// This is the difference between a working deployment and a crash loop — a kubelet
    /// sends no Authorization header, so a liveness probe behind the gate would 401, and
    /// Kubernetes would kill a perfectly healthy node on a timer, forever. It rests on
    /// axum's rule that `Router::layer` wraps only the routes already added, which is
    /// exactly the kind of framework behaviour that should be pinned by a test rather than
    /// assumed from a doc comment.
    #[tokio::test]
    async fn probes_answer_without_a_token_even_when_the_auth_gate_is_armed() {
        let (store, _dir) = test_store();
        let app = auth_router(store);

        for path in ["/healthz", "/readyz"] {
            let resp = app.clone().oneshot(get_bearer(path, None)).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::OK,
                "{path} must be reachable by an unauthenticated probe"
            );
        }

        // Control: a normal route on the SAME router still requires the token, so the test
        // above is proving an exemption rather than a gate that was never armed.
        let resp = app.oneshot(get_bearer("/v1/spans", None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    /// `/metrics`, unlike the probes, IS inside the gate: a scrape exposes ingest rates and
    /// backlog depth, and Prometheus can present a bearer token.
    #[tokio::test]
    async fn metrics_is_behind_the_auth_gate_when_armed() {
        let (store, _dir) = test_store();
        let app = auth_router(store);

        let resp = app
            .clone()
            .oneshot(get_bearer("/metrics", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let resp = app
            .oneshot(get_bearer("/metrics", Some(TEST_TOKEN)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn metrics_renders_a_parseable_exposition_body() {
        let (store, _dir) = test_store();
        let app = router(store);

        let resp = app.oneshot(get_bearer("/metrics", None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        // The Content-Type is not cosmetic: a scraper content-negotiates on it.
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            crate::metrics::CONTENT_TYPE
        );
        let body = String::from_utf8(body_bytes(resp).await.to_vec()).unwrap();

        // Every series carries its HELP and TYPE, and the version rides build_info.
        for expected in [
            "# TYPE evald_spans_ingested_total counter",
            "# TYPE evald_hot_spans gauge",
            "# TYPE evald_compaction_failures_total counter",
            "# TYPE evald_wal_bytes gauge",
            "evald_build_info{version=\"",
        ] {
            assert!(body.contains(expected), "missing {expected:?} in:\n{body}");
        }

        // Structural check: a scraper rejects the whole body over one malformed line, so
        // assert every non-comment line is `name[{labels}] <value>` with a parseable value.
        for line in body
            .lines()
            .filter(|l| !l.starts_with('#') && !l.is_empty())
        {
            let (_, value) = line
                .rsplit_once(' ')
                .unwrap_or_else(|| panic!("no value: {line}"));
            assert!(
                value.parse::<f64>().is_ok() || matches!(value, "+Inf" | "-Inf" | "NaN"),
                "unparseable value in line: {line}"
            );
        }
    }

    /// The ingest counter must track the DURABILITY boundary, not requests received — it is
    /// incremented at the fsync that commits the group, so a scrape reports spans that
    /// would survive a kill -9.
    #[tokio::test]
    async fn spans_ingested_counts_durably_acked_spans() {
        let (store, _dir) = test_store();
        assert_eq!(store.ingest_stats().spans_ingested, 0);

        let app = router(store.clone());
        let resp = app.oneshot(post_traces(CT_JSON, OTLP_JSON)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let after = store.ingest_stats().spans_ingested;
        assert!(after > 0, "ingesting a span must move the counter");
        assert!(
            crate::metrics::render(&store).contains(&format!("evald_spans_ingested_total {after}")),
            "the scrape must report the same count the store holds"
        );
    }

    /// Readiness reflects the writer, and a healthy node under backpressure stays READY —
    /// shedding is the documented contract (429 + Retry-After), not a reason to pull the
    /// node out of rotation exactly when it needs to apply backpressure.
    #[tokio::test]
    async fn readyz_is_ok_while_shedding() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            dir.path(),
            StoreConfig {
                // A bound of 1 span puts the store into shedding almost immediately.
                max_hot_spans: 1,
                compact_interval: None,
                ..StoreConfig::default()
            },
        )
        .unwrap();
        let app = router(store.clone());

        // Drive it past the bound; some of these are expected to shed (429), which is fine.
        for _ in 0..4 {
            let _ = app
                .clone()
                .oneshot(post_traces(CT_JSON, OTLP_JSON))
                .await
                .unwrap();
        }
        assert!(
            store.ingest_stats().shedding,
            "precondition: store is shedding"
        );
        assert!(store.writer_is_alive());

        let resp = app.oneshot(get_bearer("/readyz", None)).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "a shedding node is applying backpressure, not failing — it must stay ready"
        );
    }

    #[tokio::test]
    async fn auth_gate_rejects_missing_and_wrong_tokens_with_401() {
        let (store, _dir) = test_store();
        let app = auth_router(store);

        // No Authorization header → 401 + a Bearer challenge.
        let resp = app
            .clone()
            .oneshot(get_bearer("/v1/spans", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers().get(header::WWW_AUTHENTICATE).unwrap(),
            "Bearer"
        );

        // Wrong token → 401.
        let resp = app
            .clone()
            .oneshot(get_bearer("/v1/spans", Some("wrong-token-0123456789")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Correct token → the request is served (200).
        let resp = app
            .oneshot(get_bearer("/v1/spans", Some(TEST_TOKEN)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn auth_gate_guards_ingest_writes() {
        let (store, _dir) = test_store();
        let app = auth_router(store);

        // Unauthenticated ingest is blocked BEFORE the body is decoded — 401, not 200.
        let resp = app
            .clone()
            .oneshot(post_traces(CT_PROTOBUF, sample_request().encode_to_vec()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // With a valid token the same ingest succeeds.
        let mut req = post_traces(CT_PROTOBUF, sample_request().encode_to_vec());
        req.headers_mut().insert(
            header::AUTHORIZATION,
            format!("Bearer {TEST_TOKEN}").parse().unwrap(),
        );
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn auth_gate_also_guards_the_spa_fallback() {
        // Nothing is reachable without a token when the gate is armed — including the
        // embedded SPA served by the router fallback.
        let (store, _dir) = test_store();
        let app = auth_router(store);
        let resp = app.oneshot(get_bearer("/", None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn disabled_auth_serves_without_a_token() {
        // The default (no-auth) router is unchanged: no Authorization header, still 200.
        let (store, _dir) = test_store();
        let resp = router(store)
            .oneshot(get_bearer("/v1/spans", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    // --- MCP: POST /mcp ---------------------------------------------------------------

    fn post_mcp_req(body: &str, origin: Option<&str>, token: Option<&str>) -> Request<Body> {
        let mut b = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(header::HOST, "127.0.0.1:4318")
            .header(header::CONTENT_TYPE, CT_JSON)
            .header(header::ACCEPT, "application/json, text/event-stream");
        if let Some(o) = origin {
            b = b.header(header::ORIGIN, o);
        }
        if let Some(t) = token {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        b.body(Body::from(body.to_string())).unwrap()
    }

    const MCP_INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;

    #[tokio::test]
    async fn mcp_answers_a_request_and_accepts_a_notification() {
        let (store, _dir) = test_store();
        let app = router(store);
        let resp = app
            .clone()
            .oneshot(post_mcp_req(MCP_INIT, None, None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Json2 = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["result"]["serverInfo"]["name"], "evald");

        let note = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let resp = app
            .clone()
            .oneshot(post_mcp_req(note, None, None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);

        let resp = app
            .clone()
            .oneshot(post_mcp_req("{not json", None, None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let resp = app.oneshot(get_bearer("/mcp", None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn mcp_refuses_another_origin_and_sits_behind_the_gate() {
        let (store, _dir) = test_store();
        let app = router(store);
        for (origin, ok) in [
            ("http://localhost:5173", true),
            ("http://127.0.0.1:4318", true),
            ("http://[::1]:4318", true),
            ("https://evil.example", false),
            ("http://127.0.0.1.evil.example", false),
            ("null", false),
        ] {
            let resp = app
                .clone()
                .oneshot(post_mcp_req(MCP_INIT, Some(origin), None))
                .await
                .unwrap();
            let want = if ok {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            };
            assert_eq!(resp.status(), want, "{origin}");
        }
        // DNS rebinding: the attacker's name resolves to this server, so the browser sends it as
        // both Origin and Host. Agreeing with Host proves nothing; it is refused.
        let (store, _dir) = test_store();
        let mut rebound = post_mcp_req(MCP_INIT, Some("http://evil.example:4318"), None);
        rebound.headers_mut().insert(
            header::HOST,
            header::HeaderValue::from_static("evil.example:4318"),
        );
        let resp = router(store).oneshot(rebound).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        let (store, _dir) = test_store();
        let gated = auth_router(store);
        let resp = gated
            .clone()
            .oneshot(post_mcp_req(MCP_INIT, None, None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let resp = gated
            .oneshot(post_mcp_req(MCP_INIT, None, Some(TEST_TOKEN)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn mcp_writes_only_when_serve_allows_them() {
        let call = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"add_score","arguments":{"target_type":"trace","target_id":"t1","name":"ok","value":1}}}"#;
        let (store, _dir) = test_store();
        let resp = router(store)
            .oneshot(post_mcp_req(call, None, None))
            .await
            .unwrap();
        let body: Json2 = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(body["error"].is_object(), "read-only by default: {body}");

        let (store, _dir) = test_store();
        let app = router(store.clone()).layer(axum::Extension(crate::mcp::Grant::from(
            crate::mcp::Access::READ_ONLY.grant(crate::mcp::Scope::Scores),
        )));
        let resp = app.oneshot(post_mcp_req(call, None, None)).await.unwrap();
        let body: Json2 = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["result"]["isError"], false, "{body}");
        assert_eq!(
            store
                .scores_for_target(&crate::ScoreTarget::Trace("t1".into()))
                .unwrap()
                .len(),
            1
        );
    }

    // --- gen_ai.evaluation.result span events become scores (every ingest door) -----------

    /// One span carrying two events: a good `Relevance` evaluation and a malformed one (no
    /// evaluation name). The malformed one must not fail the request or the span.
    const EVAL_EVENT_JSON: &str = r#"{ "resourceSpans": [{ "scopeSpans": [{ "spans": [{
        "traceId": "0123456789abcdef0123456789abcdef", "spanId": "0123456789abcdef",
        "name": "chat", "kind": 3,
        "startTimeUnixNano": "1700000000000000000", "endTimeUnixNano": "1700000000500000000",
        "events": [
          { "timeUnixNano": "1700000000400000000", "name": "gen_ai.evaluation.result",
            "attributes": [
              { "key": "gen_ai.evaluation.name", "value": { "stringValue": "Relevance" } },
              { "key": "gen_ai.evaluation.score.value", "value": { "doubleValue": 0.75 } },
              { "key": "gen_ai.evaluation.score.label", "value": { "stringValue": "relevant" } } ] },
          { "timeUnixNano": "1700000000410000000", "name": "gen_ai.evaluation.result",
            "attributes": [
              { "key": "gen_ai.evaluation.score.value", "value": { "doubleValue": 1.0 } } ] }
        ]
    }]}]}]}"#;

    fn span_scores(store: &Store, span_hex: &str) -> Vec<crate::model::Score> {
        store
            .scores_for_target(&ScoreTarget::Span(span_hex.to_string()))
            .unwrap()
    }

    #[tokio::test]
    async fn eval_events_over_otlp_json_become_scores_and_a_retry_is_idempotent() {
        let (store, _dir) = test_store();
        for _ in 0..2 {
            // The second POST is an exporter retry of the same batch.
            let resp = router(store.clone())
                .oneshot(post_traces(CT_JSON, EVAL_EVENT_JSON))
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::OK,
                "a malformed event must not fail the span"
            );
        }
        let scores = span_scores(&store, "0123456789abcdef");
        assert_eq!(
            scores.len(),
            1,
            "retry must overwrite, not duplicate: {scores:?}"
        );
        assert_eq!(scores[0].name, "Relevance");
        assert_eq!(scores[0].num_value, Some(0.75));
        assert_eq!(scores[0].str_value.as_deref(), Some("relevant"));
        assert_eq!(scores[0].ts_unix_nano, 1_700_000_000_400_000_000);
        // The spans themselves were stored both times.
        assert_eq!(store.ingest_stats().spans_ingested, 2);
    }

    #[tokio::test]
    async fn eval_events_over_otlp_protobuf_become_scores() {
        use opentelemetry_proto::tonic::trace::v1::span::Event;
        let (store, _dir) = test_store();
        let mut req = sample_request();
        req.resource_spans[0].scope_spans[0].spans[0].events = vec![Event {
            time_unix_nano: 2_000,
            name: "gen_ai.evaluation.result".into(),
            attributes: vec![
                str_kv("gen_ai.evaluation.name", "Faithfulness"),
                dbl_kv("gen_ai.evaluation.score.value", 0.5),
            ],
            ..Default::default()
        }];
        let resp = router(store.clone())
            .oneshot(post_traces(CT_PROTOBUF, req.encode_to_vec()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let scores = span_scores(&store, &"22".repeat(8));
        assert_eq!(scores.len(), 1);
        assert_eq!(scores[0].name, "Faithfulness");
        assert_eq!(scores[0].num_value, Some(0.5));
    }

    #[tokio::test]
    async fn a_request_without_events_stores_no_scores() {
        let (store, _dir) = test_store();
        let resp = router(store.clone())
            .oneshot(post_traces(CT_PROTOBUF, sample_request().encode_to_vec()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(store.list_scores(10).unwrap().is_empty());
    }

    // ---- the metrics door (`POST /v1/metrics`) ----

    fn metrics_store_in(dir: &std::path::Path) -> Store {
        Store::open(
            dir,
            StoreConfig {
                compact_interval: None,
                metrics: Some(crate::mstore::MetricsConfig::default()),
                ..StoreConfig::default()
            },
        )
        .unwrap()
    }

    /// One allowed gauge and one off the allowlist, stamped `time_ns`.
    fn metrics_json(time_ns: u64) -> String {
        format!(
            r#"{{"resourceMetrics":[{{"resource":{{"attributes":[{{"key":"service.name","value":{{"stringValue":"vllm"}}}}]}},
              "scopeMetrics":[{{"metrics":[
                {{"name":"vllm:num_requests_running","gauge":{{"dataPoints":[{{"timeUnixNano":"{time_ns}","asDouble":3}}]}}}},
                {{"name":"process_resident_memory_bytes","gauge":{{"dataPoints":[{{"timeUnixNano":"{time_ns}","asDouble":1}}]}}}}
              ]}}]}}]}}"#
        )
    }

    #[tokio::test]
    async fn the_metrics_door_takes_otlp_json_and_protobuf_into_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = metrics_store_in(dir.path());
        // One timestamp for both exports: two would straddle a minute a second after it turns.
        let t = crate::mstore::now_unix_nano() - 1_000_000_000;
        let resp = router(store.clone())
            .oneshot(post_json("/v1/metrics", &metrics_json(t)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            &body_bytes(resp).await[..],
            b"{}",
            "a policy drop is still full success"
        );

        let pb: ExportMetricsServiceRequest =
            decode_body(true, metrics_json(t).as_bytes()).unwrap();
        let resp = router(store.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/metrics")
                    .header(header::CONTENT_TYPE, CT_PROTOBUF)
                    .body(Body::from(pb.encode_to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let reply = ExportMetricsServiceResponse::decode(body_bytes(resp).await).unwrap();
        assert_eq!(reply.partial_success, None);

        let m = store.metrics_store().expect("the store is on");
        let closed = m.close_all().unwrap();
        assert_eq!(
            (closed.blocks_written, closed.rows_written),
            (1, 1),
            "one stream, one minute"
        );

        let resp = router(store).oneshot(get("/metrics")).await.unwrap();
        let text = String::from_utf8(body_bytes(resp).await.to_vec()).unwrap();
        assert!(
            text.contains(r#"evald_metric_points_total{outcome="accepted"} 2"#),
            "{text}"
        );
        assert!(
            text.contains(r#"evald_metric_points_total{outcome="not_allowed"} 2"#),
            "{text}"
        );
        assert!(
            text.contains("evald_metric_blocks_written_total 1"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_refused_point_comes_back_as_partial_success_in_either_encoding() {
        let dir = tempfile::tempdir().unwrap();
        let store = metrics_store_in(dir.path());
        let future = crate::mstore::now_unix_nano() + 30 * 60 * 1_000_000_000;
        let resp = router(store.clone())
            .oneshot(post_json("/v1/metrics", &metrics_json(future)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Json2 = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        let partial = &body["partialSuccess"];
        assert_eq!(partial["rejectedDataPoints"].as_i64(), Some(1), "{body}");
        assert!(
            partial["errorMessage"]
                .as_str()
                .unwrap()
                .contains("1 future"),
            "{body}"
        );

        let pb: ExportMetricsServiceRequest =
            decode_body(true, metrics_json(future).as_bytes()).unwrap();
        let resp = router(store)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/metrics")
                    .header(header::CONTENT_TYPE, CT_PROTOBUF)
                    .body(Body::from(pb.encode_to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let reply = ExportMetricsServiceResponse::decode(body_bytes(resp).await).unwrap();
        assert_eq!(
            reply.partial_success.map(|p| p.rejected_data_points),
            Some(1)
        );
    }

    #[tokio::test]
    async fn the_metrics_door_says_why_when_the_store_is_off() {
        // Not asked for: one-shot commands and embedded users.
        let (store, _dir) = test_store();
        let resp = router(store)
            .oneshot(post_json("/v1/metrics", "{}"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body: Json2 = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(body["code"], 12, "OTLP UNIMPLEMENTED: {body}");
        assert!(
            body["message"]
                .as_str()
                .unwrap()
                .contains("metrics store is off"),
            "{body}"
        );

        // Asked for, on a directory still at format 1: run `evald migrate`.
        let dir = tempfile::tempdir().unwrap();
        crate::store::format::stamp_format(dir.path(), 1, None).unwrap();
        let store = metrics_store_in(dir.path());
        assert!(store.metrics_store().is_none());
        assert!(
            !dir.path().join("metrics").exists(),
            "opening never migrates"
        );
        let resp = router(store)
            .oneshot(post_json("/v1/metrics", "{}"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body: Json2 = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert!(
            body["message"].as_str().unwrap().contains("evald migrate"),
            "{body}"
        );
    }
}
