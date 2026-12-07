// Sessions: agent sessions rolled up, with the trajectory columns `evald sessions` prints
// (ROADMAP 5.11): turns, steps per turn, tool calls and their failures, repeated calls and a
// suspected loop. A session's traces are one click away, and picked sessions go into a dataset
// as items `eval run` scores whole (POST /v1/datasets/{name}/items, the write `evald dataset`
// and MCP `add_to_dataset` make).
import { useEffect, useMemo, useState } from "react";
import {
  addToDataset, fmtAgo, fmtDur, fmtNum, postSql, shortId, sqlString,
  type DatasetAdded, type DatasetListed, type SessionRollup,
} from "../api";
import { Badge, Card, DataTable, EmptyState, Faint, Loading, Mono } from "../components";
import { useApi } from "../hooks";
import { TraceDetail } from "./Traces";

const KEY = "evald.sessions.";
function load(k: string, fallback: string): string {
  try { return localStorage.getItem(KEY + k) ?? fallback; } catch { return fallback; }
}
function keep(k: string, v: string) {
  try { localStorage.setItem(KEY + k, v); } catch { /* private window: not remembered */ }
}

/** The most sessions the list asks for (`GET /v1/sessions?limit=`). */
const LIMIT = 200;
/** The most turns a session's detail lists. */
const TRACE_LIMIT = 1000;

interface TraceRow { trace_id: string; start: number; end: number; spans: number; tokens: number | null }

const pct = (v?: number) => (v == null ? "—" : `${Math.round(v * 100)}%`);
const usd = (v?: number) => (v == null ? "—" : "$" + v.toFixed(4));

export function Sessions() {
  const sessions = useApi<SessionRollup[]>(`/v1/sessions?limit=${LIMIT}`);
  const datasets = useApi<DatasetListed[]>("/v1/datasets");
  const [filter, setFilter] = useState("");
  const [loopsOnly, setLoopsOnly] = useState(false);
  const [picked, setPicked] = useState<Set<string>>(new Set());
  const [open, setOpen] = useState<string | null>(null);
  const [dataset, setDataset] = useState(() => load("dataset", "sessions"));
  const [added, setAdded] = useState<DatasetAdded | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const rows = useMemo(() => {
    const terms = filter.toLowerCase().split(/\s+/).filter(Boolean);
    return (sessions.data ?? []).filter((s) => {
      if (loopsOnly && !s.loop_suspected) return false;
      const hay = [s.session_id, ...s.models, ...(s.agents ?? []), ...Object.keys(s.tools)].join(" ").toLowerCase();
      return terms.every((t) => hay.includes(t));
    });
  }, [sessions.data, filter, loopsOnly]);

  const toggle = (id: string) => setPicked((p) => {
    const next = new Set(p);
    if (next.has(id)) next.delete(id); else next.add(id);
    return next;
  });
  const allShown = rows.length > 0 && rows.every((r) => picked.has(r.session_id));
  const toggleAll = () => setPicked((p) => {
    const next = new Set(p);
    for (const r of rows) { if (allShown) next.delete(r.session_id); else next.add(r.session_id); }
    return next;
  });

  async function add() {
    setError(null);
    setAdded(null);
    setBusy(true);
    keep("dataset", dataset);
    const sent = [...picked];
    try {
      const r = await addToDataset(dataset.trim(), sent.map((session_id) => ({ session_id })));
      setAdded(r);
      // Only what was sent: a session picked while the request ran stays picked.
      setPicked((p) => {
        const next = new Set(p);
        for (const id of sent) next.delete(id);
        return next;
      });
      datasets.reload();
    } catch (e) {
      setError((e as Error).message);
    } finally {
      setBusy(false);
    }
  }

  if (sessions.error) return <EmptyState title="Sessions could not be read">{sessions.error.message}</EmptyState>;
  if (sessions.loading && !sessions.data) return <Loading />;
  if (!sessions.data?.length) {
    return (
      <EmptyState title="No sessions yet">
        A session is the spans that share a <Mono>session.id</Mono>: an agent's turns, a chat's messages.
      </EmptyState>
    );
  }
  const truncated = sessions.data.some((s) => s.truncated);
  // Gone from a reloaded list: nothing is shown, rather than a detail of nothing.
  const openSession = open ? sessions.data.find((s) => s.session_id === open) : undefined;

  return (
    <div className="stack">
      <Card flush>
        <div className="row" style={{ padding: "12px 16px", gap: 10, flexWrap: "wrap" }}>
          <input className="input mono" type="search" placeholder="Filter sessions…  id · model · agent · tool"
            style={{ flex: "1 1 260px" }} autoComplete="off" spellCheck={false}
            value={filter} onChange={(e) => setFilter(e.target.value)} />
          <label className="row" style={{ gap: 6, fontSize: 13 }}>
            <input type="checkbox" checked={loopsOnly} onChange={(e) => setLoopsOnly(e.target.checked)} />
            loops only
          </label>
          <span className="spacer" />
          <span className="faint" style={{ fontSize: 12 }}>{picked.size} picked</span>
          <input className="input mono" style={{ width: 180 }} list="evald-datasets" placeholder="dataset name"
            aria-label="Dataset to add the picked sessions to"
            value={dataset} onChange={(e) => setDataset(e.target.value)} />
          <datalist id="evald-datasets">
            {(datasets.data ?? []).map((d) => <option key={d.name} value={d.name} />)}
          </datalist>
          <button className="btn primary sm" disabled={busy || picked.size === 0 || !dataset.trim()} onClick={add}>
            Add {picked.size || ""} to dataset
          </button>
        </div>
        {(added || error) && (
          <div style={{ padding: "0 16px 12px", fontSize: 13 }}>
            {error && <span style={{ color: "var(--eg-danger)" }}>{error}</span>}
            {added && (
              <span>
                Added {added.added} to <Mono>{added.path}</Mono>
                {added.duplicates > 0 && <>, {added.duplicates} already there</>}: {added.total} item(s),
                hash <Mono>{added.hash.replace(/^sha256:/, "").slice(0, 12)}</Mono>. <Faint>Score them with <Mono>evald eval run</Mono>.</Faint>
              </span>
            )}
          </div>
        )}
      </Card>

      <div className="hint">
        {rows.length} of {sessions.data.length} session(s){truncated ? " · the store scan hit its cap: older spans may be missing" : ""}
      </div>
      <Card flush>
        <DataTable rows={rows} rowKey={(r) => r.session_id}
          onRowClick={(r) => setOpen(r.session_id === open ? null : r.session_id)} selKey={(r) => r.session_id === open}
          columns={[
            {
              header: <input type="checkbox" aria-label="Pick every session shown" checked={allShown} onChange={toggleAll} />,
              width: "28px",
              cell: (r) => (
                <input type="checkbox" aria-label={"Pick session " + r.session_id} checked={picked.has(r.session_id)}
                  onClick={(e) => e.stopPropagation()} onChange={() => toggle(r.session_id)} />
              ),
            },
            {
              header: "Session", width: "1.3fr", cell: (r) => (
                <div className="row" style={{ gap: 6, flexWrap: "nowrap", minWidth: 0 }}>
                  {/* A button, so a session opens from the keyboard as well as by clicking its row. */}
                  <button type="button" className="link-btn mono" title={r.session_id}
                    aria-expanded={r.session_id === open} aria-label={"Open session " + r.session_id}
                    onClick={(e) => { e.stopPropagation(); setOpen(r.session_id === open ? null : r.session_id); }}
                    style={{ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>{r.session_id}</button>
                  {r.loop_suspected && <Badge tone="danger">loop</Badge>}
                </div>
              ),
            },
            { header: "Active", width: "0.8fr", cell: (r) => <Faint>{fmtAgo(r.end_unix_nano)}</Faint> },
            { header: "Turns", width: "0.5fr", align: "right", cell: (r) => <Mono>{fmtNum(r.trace_count)}</Mono> },
            { header: "Steps/turn", width: "0.6fr", align: "right", cell: (r) => <Mono>{r.steps_per_trace.toFixed(1)}</Mono> },
            {
              header: "LLM calls", width: "0.7fr", align: "right", cell: (r) => (
                <Mono>{fmtNum(r.llm_calls)}{r.llm_errors > 0 && <span style={{ color: "var(--eg-danger)" }}> · {r.llm_errors} err</span>}</Mono>
              ),
            },
            {
              header: "Tool calls", width: "0.8fr", align: "right", cell: (r) => (
                <Mono>{fmtNum(r.tool_calls)}{r.tool_calls > 0 && <span className="faint"> · {pct(r.tool_error_rate)} err</span>}</Mono>
              ),
            },
            {
              header: "Repeats", width: "0.6fr", align: "right", cell: (r) => (
                <Mono>{r.repeated_tool_calls > 0 ? `${r.repeated_tool_calls} (run ${r.longest_repeat_run})` : "—"}</Mono>
              ),
            },
            { header: "Cost", width: "0.6fr", align: "right", cell: (r) => <Mono>{usd(r.cost_usd)}</Mono> },
            { header: "Models", width: "1.2fr", cell: (r) => <Faint>{r.models.join(", ") || "—"}</Faint> },
          ]} />
      </Card>

      {openSession && <SessionDetail session={openSession} />}
    </div>
  );
}

/** A session's traces, in order (POST /v1/sql), and the one clicked as its span tree: for this
 * view, and a view that links to a session (Evals). */
export function SessionDetail({ session }: { session: SessionRollup }) {
  const [traces, setTraces] = useState<TraceRow[] | null>(null);
  const [cut, setCut] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [traceId, setTraceId] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    setTraces(null);
    setCut(false);
    setError(null);
    setTraceId(null);
    postSql(
      "SELECT trace_id, MIN(start_unix_nano) AS start, MAX(end_unix_nano) AS \"end\", COUNT(*) AS spans, " +
      "SUM(total_tokens) AS tokens FROM spans WHERE session_id = " + sqlString(session.session_id) +
      " GROUP BY trace_id ORDER BY start",
      TRACE_LIMIT,
    )
      .then((r) => {
        if (cancelled) return;
        const rows = r.rows.map((row) => ({
          trace_id: String(row.trace_id), start: Number(row.start), end: Number(row.end),
          spans: Number(row.spans), tokens: row.tokens == null ? null : Number(row.tokens),
        }));
        setTraces(rows);
        setCut(r.truncated);
        if (rows.length) setTraceId(rows[0].trace_id);
      })
      .catch((e) => { if (!cancelled) setError((e as Error).message); });
    return () => { cancelled = true; };
  }, [session.session_id]);

  const tools = Object.entries(session.tools).sort((a, b) => b[1] - a[1]);
  return (
    <div className="grid split-list" style={{ alignItems: "start" }}>
      <Card title="Session">
        <div className="mono" style={{ fontSize: 11, color: "var(--eg-faint)", margin: "-4px 0 12px", wordBreak: "break-all" }}>{session.session_id}</div>
        <div className="kv"><span className="k">wall time</span><span className="v">{fmtDur(session.start_unix_nano, session.end_unix_nano)}</span></div>
        <div className="kv"><span className="k">spans</span><span className="v">{fmtNum(session.span_count)}</span></div>
        {session.tokens?.total != null && <div className="kv"><span className="k">tokens</span><span className="v">{fmtNum(session.tokens.total)}</span></div>}
        {(session.agents ?? []).length > 0 && <div className="kv"><span className="k">agents</span><span className="v">{session.agents!.join(", ")}</span></div>}
        {tools.length > 0 && <div className="kv"><span className="k">tools</span><span className="v">{tools.map(([t, n]) => `${t} ×${n}`).join(", ")}</span></div>}
        <div className="sub-label" style={{ marginTop: 14 }}>Traces</div>
        {error && <div className="payload" style={{ color: "var(--eg-danger)" }}>{error}</div>}
        {!traces && !error && <Loading />}
        {cut && <div className="hint" style={{ margin: "0 0 8px" }}>the first {TRACE_LIMIT} turns are listed; the SQL console reads the rest</div>}
        {traces?.map((t, i) => (
          <button key={t.trace_id} className={"nav-item" + (t.trace_id === traceId ? " active" : "")}
            style={{ flexDirection: "column", alignItems: "stretch", gap: 3, padding: "8px 10px" }} onClick={() => setTraceId(t.trace_id)}>
            <div className="mono" style={{ color: "var(--eg-fg)" }}>turn {i + 1} · {shortId(t.trace_id)}</div>
            <div className="mono" style={{ fontSize: 11, color: "var(--eg-faint)" }}>
              {[fmtNum(t.spans) + " spans", t.tokens != null ? fmtNum(t.tokens) + " tok" : "", fmtDur(t.start, t.end)].filter(Boolean).join(" · ")}
            </div>
          </button>
        ))}
      </Card>
      {traceId ? <TraceDetail traceId={traceId} /> : <Loading label="select a trace" />}
    </div>
  );
}
