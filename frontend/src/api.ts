// API client + wire types for the evald console. Every view binds to a real
// `/v1/*` endpoint through these helpers.

export interface Meta {
  edition: "oss" | "ee";
  fleet: boolean;
  judge: boolean;
  version: string;
}

export interface IngestStats {
  hot_spans: number;
  max_hot_spans: number;
  channel_capacity: number;
  rejections: number;
  shedding: boolean;
}

export interface Tokens {
  prompt?: number;
  completion?: number;
  total?: number;
  cache_read?: number;
  cache_write?: number;
  reasoning?: number;
}

export interface Span {
  trace_id: string;
  span_id: string;
  parent_span_id?: string | null;
  name: string;
  otel_kind: number;
  oi_kind?: string | null;
  start_unix_nano: number;
  end_unix_nano: number;
  status_code: number;
  model?: string | null;
  provider?: string | null;
  tokens: Tokens;
  cost_usd?: number | null;
  input_value?: string | null;
  output_value?: string | null;
  session_id?: string | null;
  user_id?: string | null;
  service_name?: string | null;
  raw_attributes?: Record<string, unknown>;
  orphan_parent?: boolean;
}

export type ScoreSource = "eval" | "human" | "api";
export interface Score {
  id: string;
  target_type: "span" | "trace" | "session" | "run";
  target_id: string;
  name: string;
  num_value?: number | null;
  str_value?: string | null;
  data_type: string;
  source: ScoreSource;
  ts_unix_nano: number;
}

export interface SqlResponse {
  columns: string[];
  rows: Record<string, unknown>[];
  truncated: boolean;
}

export interface ApiError extends Error {
  status?: number;
}

export async function api<T = unknown>(path: string, opts?: RequestInit): Promise<T> {
  const res = await fetch(path, { signal: AbortSignal.timeout(30_000), ...opts });
  if (!res.ok) {
    const text = await res.text().catch(() => "");
    const err: ApiError = new Error(text.trim() || `${res.status} ${res.statusText}`);
    err.status = res.status;
    throw err;
  }
  const ct = res.headers.get("content-type") || "";
  return (ct.includes("json") ? res.json() : res.text()) as Promise<T>;
}

export function postSql(sql: string, limit = 1000): Promise<SqlResponse> {
  return api<SqlResponse>("/v1/sql", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ sql, limit }),
  });
}

// ---- formatting ----------------------------------------------------------
const NANOS_PER_MS = 1e6;
export const fmtNum = (n: number | null | undefined): string =>
  n == null ? "—" : Number(n).toLocaleString("en-US");

/** A summed spend: cents, and "<$0.01" for a cheap model rather than a misleading $0.00. */
export function fmtUsd(v: number): string {
  if (v > 0 && v < 0.005) return "<$0.01";
  return "$" + v.toFixed(2);
}

export function fmtAgo(nanos: number | null | undefined): string {
  if (!nanos) return "—";
  const s = Math.max(0, Math.round((Date.now() - nanos / NANOS_PER_MS) / 1000));
  if (s < 60) return `${s}s ago`;
  const m = Math.round(s / 60);
  if (m < 60) return `${m}m ago`;
  const h = Math.round(m / 60);
  if (h < 24) return `${h}h ago`;
  return `${Math.round(h / 24)}d ago`;
}

export function fmtDur(startNano?: number, endNano?: number): string {
  if (!startNano || !endNano || endNano < startNano) return "—";
  const ms = (endNano - startNano) / NANOS_PER_MS;
  return ms < 1000 ? `${Math.round(ms)}ms` : `${(ms / 1000).toFixed(2)}s`;
}

export const shortId = (id?: string): string =>
  id && id.length > 10 ? `${id.slice(0, 4)}…${id.slice(-4)}` : id || "—";

export function fmtBytes(b?: number): string {
  if (!b) return "0";
  const u = ["B", "KiB", "MiB", "GiB", "TiB"];
  let i = 0, n = b;
  while (n >= 1024 && i < u.length - 1) { n /= 1024; i++; }
  return `${n.toFixed(n < 10 ? 1 : 0)} ${u[i]}`;
}

// ---- sessions (GET /v1/sessions) and datasets (/v1/datasets) -------------
/** One agent session rolled up, as `evald sessions` prints it (src/sessions.rs). */
export interface SessionRollup {
  session_id: string;
  span_count: number;
  trace_count: number;
  cost_usd?: number;
  tokens?: Tokens;
  start_unix_nano: number;
  end_unix_nano: number;
  llm_calls: number;
  llm_errors: number;
  tool_calls: number;
  tool_errors: number;
  models: string[];
  tools: Record<string, number>;
  agents?: string[];
  steps_per_trace: number;
  tool_error_rate?: number;
  repeated_tool_calls: number;
  longest_repeat_run: number;
  loop_suspected: boolean;
  scanned: number;
  truncated: boolean;
}

export interface DatasetListed { name: string; items?: number; hash?: string }
export interface DatasetAdded { dataset: string; path: string; added: number; duplicates: number; total: number; hash: string }

/** Add items to `<data_dir>/datasets/<name>.jsonl`: the same write as `evald dataset from-sql
 * --append` and MCP `add_to_dataset`. A session item is `{ session_id }`: `eval run` scores the
 * session as it ran. */
export function addToDataset(name: string, items: Record<string, unknown>[]): Promise<DatasetAdded> {
  return api<DatasetAdded>("/v1/datasets/" + encodeURIComponent(name) + "/items", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ items }),
  });
}

/** A saved query (`<data_dir>/queries/<name>.sql`): GET /v1/queries. */
export interface SavedQuery { name: string; sql: string; modified_unix_ms: number }

/** Save `sql` as `name`, replacing one of that name: the same file `evald query --save` writes. */
export function saveQuery(name: string, sql: string): Promise<{ name: string }> {
  return api<{ name: string }>("/v1/queries/" + encodeURIComponent(name), {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ sql }),
  });
}

export function deleteQuery(name: string): Promise<unknown> {
  return api("/v1/queries/" + encodeURIComponent(name), { method: "DELETE" });
}

/** A string as a SQL literal: quoted, its quotes doubled. */
export const sqlString = (s: string): string => "'" + s.replace(/'/g, "''") + "'";

// ---- eval runs (GET /v1/eval/runs, GET /v1/eval/compare) ----
export interface RunListed {
  run_id: string;
  name?: string | null;
  ts_unix_nano: number;
  items?: number | null;
  dataset?: string | null;
  dataset_hash?: string | null;
  /** Each evaluator's mean; empty for a run that stopped before it was scored. */
  means: Record<string, number>;
}
/** One row of `eval compare`: an evaluator in run A against run B. */
export interface CompareRow {
  name: string;
  a: number | null;
  b: number | null;
  delta: number | null;
  n_a?: number | null;
  n_b?: number | null;
  test?: string | null;
  p_value?: number | null;
  ci_low?: number | null;
  ci_high?: number | null;
  regressed: boolean;
}
export interface ItemTarget { type: "span" | "trace" | "session"; id: string }
export interface ItemPair { key: string; a: number; b: number; delta: number; target: ItemTarget | null }
export type EvaluatorItems = { pairs: ItemPair[]; only_a: number; only_b: number } | { error: string };
export interface JudgeChange { judge: string; what: string; a?: string | null; b?: string | null }
export interface DatasetChange {
  dataset_a?: string | null; dataset_b?: string | null;
  cases_a: string; cases_b: string;
  items_a?: number | null; items_b?: number | null;
}
/** `eval compare --json`'s document, with each evaluator's paired items. */
export interface CompareDoc {
  run_a: string;
  run_b: string;
  passed: boolean;
  alpha: number;
  evaluators: CompareRow[];
  judge_changes: JudgeChange[];
  dataset_change: DatasetChange | null;
  items: Record<string, EvaluatorItems>;
}

// ---- review queue (`evald review`, POST /v1/review/*) --------------------
export type ReviewScale = { kind: "pass" } | { kind: "range"; min: number; max: number };
export interface RubricItem { name: string; scale: ReviewScale; spec: string }
export interface ReviewItem {
  target_type: "span" | "trace" | "session";
  target_id: string;
  name?: string | null;
  model?: string | null;
  input?: string | null;
  output?: string | null;
  spans: number;
  errors: number;
  found: boolean;
  /** This reviewer's labels so far, as typed. */
  labels: Record<string, number>;
}
export interface ReviewQueue {
  reviewer: string;
  rubric: RubricItem[];
  items: ReviewItem[];
  population: number;
  queued: number;
  done: number;
}
export interface ReviewSpec { sql?: string; sample?: number; rubric: string[]; reviewer: string; all?: boolean }

export function reviewQueue(spec: ReviewSpec): Promise<ReviewQueue> {
  return api<ReviewQueue>("/v1/review/queue", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(spec),
  });
}

export function reviewLabel(body: {
  target_type: string; target_id: string; reviewer: string; rubric: string[];
  values: Record<string, number>; comment?: string;
}): Promise<{ ids: string[] }> {
  return api<{ ids: string[] }>("/v1/review/labels", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });
}
