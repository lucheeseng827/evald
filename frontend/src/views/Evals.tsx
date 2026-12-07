// Evals: the eval runs in this data directory, one run against another as `eval compare`
// reports it, and each item's change with its span, trace or session one click away
// (ROADMAP 5.11: GET /v1/eval/runs, GET /v1/eval/compare).
import { useEffect, useMemo, useState } from "react";
import { useApi } from "../hooks";
import {
  api, fmtAgo, postSql, shortId, sqlString,
  type CompareDoc, type CompareRow, type ItemPair, type ItemTarget, type RunListed, type Score, type SessionRollup,
} from "../api";
import { Badge, Card, DataTable, EmptyState, Faint, Loading, Mono, Tag } from "../components";
import { SessionDetail } from "./Sessions";
import { TraceDetail } from "./Traces";

// Aggregates stored `source=eval` numeric scores by evaluator name. Shared by the
// Overview tile and the Evals view — the console reads scores, the CLI runs evals.
export function EvalSummary({ scores }: { scores: Score[] }) {
  const evals = scores.filter((x) => x.source === "eval" && x.num_value != null);
  if (!evals.length) {
    return (
      <EmptyState title="No eval scores yet">
        Run <Mono>evald eval run --suite &lt;path&gt;</Mono> to populate deterministic Tier-1 + judge scores.
        They land as source <Mono>eval</Mono> and aggregate here.
      </EmptyState>
    );
  }
  const byName = new Map<string, number[]>();
  for (const e of evals) {
    const arr = byName.get(e.name) || [];
    arr.push(e.num_value as number);
    byName.set(e.name, arr);
  }
  const rows = [...byName.entries()].map(([name, vals]) => ({ name, n: vals.length, mean: vals.reduce((a, b) => a + b, 0) / vals.length }));
  return (
    <DataTable rows={rows} rowKey={(r) => r.name}
      columns={[
        { header: "Evaluator", width: "1.4fr", cell: (r) => <Mono>{r.name}</Mono> },
        { header: "n", width: "0.4fr", align: "right", cell: (r) => <Mono>{r.n}</Mono> },
        { header: "Mean", width: "0.6fr", align: "right", cell: (r) => <Badge tone={r.mean >= 0.8 ? "good" : r.mean >= 0.5 ? "warn" : "danger"}>{r.mean.toFixed(2)}</Badge> },
      ]} />
  );
}

/** The most runs the list asks for. */
const RUN_LIMIT = 100;

const num = (v?: number | null, d = 3) => (v == null ? "—" : v.toFixed(d));
const signed = (v?: number | null, d = 3) => (v == null ? "—" : (v > 0 ? "+" : "") + v.toFixed(d));
const runLabel = (r: RunListed | undefined, id: string) => (r ? `${r.name || "unnamed"} · ${shortId(r.run_id)}` : shortId(id));

/** The run before `b` of the same eval, as `eval compare previous` finds it. */
function previousOf(runs: RunListed[], b: RunListed): RunListed | undefined {
  return runs.find((r) => r.run_id !== b.run_id && r.ts_unix_nano < b.ts_unix_nano && (r.name ?? null) === (b.name ?? null));
}

/** How one evaluator moved: worse or better when the interval excludes no change. */
function moved(r: CompareRow): { tone: "danger" | "good" | "warn" | "default"; label: string } {
  if (r.delta == null) return { tone: "default", label: r.a == null ? "new" : "gone" };
  if (r.ci_low != null && r.ci_high != null) {
    if (r.ci_high < 0) return { tone: "danger", label: "worse" };
    if (r.ci_low > 0) return { tone: "good", label: "better" };
    return r.delta < 0 ? { tone: "warn", label: "lower, within noise" } : { tone: "default", label: "within noise" };
  }
  if (r.delta < 0) return { tone: "warn", label: "lower (untested)" };
  if (r.delta > 0) return { tone: "default", label: "higher (untested)" };
  return { tone: "default", label: "same" };
}

export function Evals() {
  const runs = useApi<RunListed[]>(`/v1/eval/runs?limit=${RUN_LIMIT}`);
  const [a, setA] = useState<string | null>(null);
  const [b, setB] = useState<string | null>(null);

  // Start on the newest run against the one before it of the same eval.
  useEffect(() => {
    const list = runs.data ?? [];
    if (!list.length || b) return;
    setB(list[0].run_id);
    setA((previousOf(list, list[0]) ?? list[1])?.run_id ?? null);
  }, [runs.data, b]);

  if (runs.error) return <EmptyState title="Eval runs could not be read">{runs.error.message}</EmptyState>;
  if (runs.loading && !runs.data) return <Loading />;
  const list = runs.data ?? [];
  if (!list.length) {
    return (
      <EmptyState title="No eval runs yet">
        Run <Mono>evald eval run --config eval.yaml</Mono> against this data directory. Each run lands here with its
        evaluators' means, and any two can be compared item by item.
      </EmptyState>
    );
  }
  const byId = new Map(list.map((r) => [r.run_id, r]));
  const evaluators = [...new Set(list.flatMap((r) => Object.keys(r.means)))].sort();

  return (
    <div className="stack">
      <Card flush title={`Runs · newest first${list.length >= RUN_LIMIT ? ` · the last ${RUN_LIMIT}` : ""}`}>
        <DataTable rows={list} rowKey={(r) => r.run_id}
          columns={[
            {
              header: "A", width: "32px", cell: (r) => (
                <input type="radio" name="evald-run-a" aria-label={"Compare from run " + r.run_id}
                  checked={a === r.run_id} onChange={() => setA(r.run_id)} />
              ),
            },
            {
              header: "B", width: "32px", cell: (r) => (
                <input type="radio" name="evald-run-b" aria-label={"Compare to run " + r.run_id}
                  checked={b === r.run_id} onChange={() => setB(r.run_id)} />
              ),
            },
            { header: "Run", width: "1.3fr", cell: (r) => <span><span style={{ color: "var(--eg-fg)" }}>{r.name || <Faint>unnamed</Faint>}</span> <Mono>{shortId(r.run_id)}</Mono></span> },
            { header: "When", width: "0.7fr", cell: (r) => <Faint>{fmtAgo(r.ts_unix_nano)}</Faint> },
            { header: "Items", width: "0.4fr", align: "right", cell: (r) => <Mono>{r.items ?? "—"}</Mono> },
            { header: "Dataset", width: "0.8fr", cell: (r) => <Mono>{r.dataset_hash ? r.dataset_hash.replace(/^sha256:/, "").slice(0, 10) : "—"}</Mono> },
            {
              header: "Means", width: "2fr", cell: (r) => Object.keys(r.means).length ? (
                <span className="mono" style={{ fontSize: 12 }}>
                  {evaluators.filter((e) => e in r.means).map((e) => `${e} ${r.means[e].toFixed(2)}`).join(" · ")}
                </span>
              ) : <Faint>not scored (stopped?)</Faint>,
            },
          ]} />
      </Card>
      <RunPicker a={a} b={b} runs={list} limited={list.length >= RUN_LIMIT}
        onPick={(na, nb) => { setA(na); setB(nb); }} />
      {a && b && a !== b
        ? <Compare a={byId.get(a)} b={byId.get(b)} aId={a} bId={b} />
        : <div className="hint">Pick run A and a different run B to compare them.</div>}
    </div>
  );
}

/** Any two runs by id: the list shows the newest, and a run older than those is named here. */
function RunPicker({ a, b, runs, limited, onPick }: {
  a: string | null; b: string | null; runs: RunListed[]; limited: boolean;
  onPick: (a: string, b: string) => void;
}) {
  const [draftA, setDraftA] = useState(a ?? "");
  const [draftB, setDraftB] = useState(b ?? "");
  useEffect(() => { setDraftA(a ?? ""); }, [a]);
  useEffect(() => { setDraftB(b ?? ""); }, [b]);
  const ready = draftA.trim() && draftB.trim() && draftA.trim() !== draftB.trim();
  const pick = () => { if (ready) onPick(draftA.trim(), draftB.trim()); };
  return (
    <form className="row" style={{ gap: 8, flexWrap: "wrap", fontSize: 13 }}
      onSubmit={(e) => { e.preventDefault(); pick(); }}>
      <span className="faint">Compare run</span>
      <input className="input mono" style={{ width: 300 }} list="evald-run-ids" aria-label="Run B's id"
        autoComplete="off" spellCheck={false} value={draftB} onChange={(e) => setDraftB(e.target.value)} />
      <span className="faint">against run</span>
      <input className="input mono" style={{ width: 300 }} list="evald-run-ids" aria-label="Run A's id"
        autoComplete="off" spellCheck={false} value={draftA} onChange={(e) => setDraftA(e.target.value)} />
      <datalist id="evald-run-ids">{runs.map((r) => <option key={r.run_id} value={r.run_id}>{r.name ?? ""}</option>)}</datalist>
      <button type="submit" className="btn sm" disabled={!ready}>Compare</button>
      {limited && <Faint>Only the newest {RUN_LIMIT} are listed; name an older run by its id.</Faint>}
    </form>
  );
}

/** Run B against run A: the `eval compare` table, then each evaluator's items. */
function Compare({ a, b, aId, bId }: { a?: RunListed; b?: RunListed; aId: string; bId: string }) {
  const path = `/v1/eval/compare?a=${encodeURIComponent(aId)}&b=${encodeURIComponent(bId)}`;
  const cmp = useApi<CompareDoc>(path);
  const [evaluator, setEvaluator] = useState<string | null>(null);
  const [changedOnly, setChangedOnly] = useState(true);
  const [open, setOpen] = useState<ItemPair | null>(null);
  // A response for the runs picked before is not this comparison.
  const doc = cmp.data && cmp.data.run_a === aId && cmp.data.run_b === bId ? cmp.data : null;

  const names = useMemo(() => Object.keys(doc?.items ?? {}).sort(), [doc]);
  const current = evaluator && names.includes(evaluator) ? evaluator : names[0] ?? null;
  useEffect(() => { setOpen(null); }, [aId, bId, current]);

  if (cmp.error) return <EmptyState title="These runs could not be compared">{cmp.error.message}</EmptyState>;
  if (!doc) return <Loading label="comparing…" />;
  const items = current ? doc.items[current] : undefined;
  const pairs = items && "pairs" in items ? items.pairs.filter((p) => !changedOnly || p.delta !== 0) : [];

  return (
    <>
      <Card title={<span>{runLabel(b, bId)} <Faint>against</Faint> {runLabel(a, aId)}</span>}
        action={doc.passed ? <Badge tone="good">no significant regression</Badge> : <Badge tone="danger">regressed</Badge>}>
        {doc.dataset_change && (
          <div className="payload" style={{ color: "var(--eg-warn)", marginBottom: 10 }}>
            The runs scored different test cases ({doc.dataset_change.items_a ?? "?"} and {doc.dataset_change.items_b ?? "?"} items):
            a change mixes the system's and the data's.
          </div>
        )}
        {doc.judge_changes.length > 0 && (
          <div className="payload" style={{ marginBottom: 10 }}>
            {doc.judge_changes.map((j, i) => (
              <div key={i}>judge <Mono>{j.judge}</Mono>: {j.what} {j.a ?? "—"} → {j.b ?? "—"}</div>
            ))}
          </div>
        )}
        <DataTable rows={doc.evaluators} rowKey={(r) => r.name}
          onRowClick={(r) => setEvaluator(r.name)} selKey={(r) => r.name === current}
          columns={[
            {
              header: "Evaluator", width: "1.4fr", cell: (r) => (
                // A button, so an evaluator's items open from the keyboard as well as by its row.
                <button type="button" className="link-btn mono" aria-pressed={r.name === current}
                  aria-label={"Show the items of " + r.name}
                  onClick={(e) => { e.stopPropagation(); setEvaluator(r.name); }}>{r.name}</button>
              ),
            },
            { header: "A", width: "0.5fr", align: "right", cell: (r) => <Mono>{num(r.a)}</Mono> },
            { header: "B", width: "0.5fr", align: "right", cell: (r) => <Mono>{num(r.b)}</Mono> },
            {
              header: "Δ", width: "0.6fr", align: "right", cell: (r) => (
                <Mono><span style={{ color: r.delta != null && r.delta < 0 ? "var(--eg-danger)" : undefined }}>{signed(r.delta)}</span></Mono>
              ),
            },
            { header: "p", width: "0.5fr", align: "right", cell: (r) => <Mono>{num(r.p_value)}</Mono> },
            {
              header: `${Math.round((1 - doc.alpha) * 100)}% CI`, width: "1fr", align: "right", cell: (r) => (
                <Mono>{r.ci_low == null || r.ci_high == null ? "—" : `${signed(r.ci_low)} … ${signed(r.ci_high)}`}</Mono>
              ),
            },
            { header: "", width: "1fr", cell: (r) => { const m = moved(r); return <Badge tone={m.tone}>{m.label}</Badge>; } },
          ]} />
      </Card>

      <Card flush title={current ? <span>Items · <Mono>{current}</Mono></span> : "Items"}
        action={
          <label className="row" style={{ gap: 6, fontSize: 13 }}>
            <input type="checkbox" checked={changedOnly} onChange={(e) => setChangedOnly(e.target.checked)} />
            changed only
          </label>
        }>
        {!items && <div style={{ padding: "12px 16px" }}><Faint>Neither run recorded per-item values.</Faint></div>}
        {items && "error" in items && (
          <div style={{ padding: "12px 16px" }}><Faint>These items cannot be paired: {items.error}.</Faint></div>
        )}
        {items && "pairs" in items && (
          <>
            <div className="hint" style={{ padding: "10px 16px 0" }}>
              {items.pairs.length} item(s) in both runs, worst change first
              {items.only_a > 0 && ` · ${items.only_a} only in A`}
              {items.only_b > 0 && ` · ${items.only_b} only in B`}
              {changedOnly && ` · ${pairs.length} changed`}
            </div>
            {pairs.length ? (
              <DataTable rows={pairs} rowKey={(p) => p.key}
                onRowClick={(p) => setOpen(open?.key === p.key ? null : p)} selKey={(p) => p.key === open?.key}
                columns={[
                  {
                    header: "Item", width: "2fr", cell: (p) => (
                      <div className="row" style={{ gap: 6, flexWrap: "nowrap", minWidth: 0 }}>
                        {p.target && <Tag>{p.target.type}</Tag>}
                        <button type="button" className="link-btn mono" title={p.key}
                          aria-expanded={p.key === open?.key} aria-label={"Open item " + p.key}
                          onClick={(e) => { e.stopPropagation(); setOpen(open?.key === p.key ? null : p); }}
                          style={{ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>{p.key}</button>
                      </div>
                    ),
                  },
                  { header: "A", width: "0.5fr", align: "right", cell: (p) => <Mono>{num(p.a)}</Mono> },
                  { header: "B", width: "0.5fr", align: "right", cell: (p) => <Mono>{num(p.b)}</Mono> },
                  {
                    header: "Δ", width: "0.6fr", align: "right", cell: (p) => (
                      <Mono><span style={{ color: p.delta < 0 ? "var(--eg-danger)" : p.delta > 0 ? "var(--eg-good)" : undefined }}>{signed(p.delta)}</span></Mono>
                    ),
                  },
                ]} />
            ) : <div style={{ padding: "12px 16px" }}><Faint>No item changed.</Faint></div>}
          </>
        )}
      </Card>

      {open && <ItemDetail item={open} />}
    </>
  );
}

/** What an item is: its trace (a span opens its trace with it picked), or its session's turns. */
function ItemDetail({ item }: { item: ItemPair }) {
  if (!item.target) {
    return (
      <Card title="Item">
        <Mono>{item.key}</Mono> <Faint>is known by its own id, not a span, trace or session, so there is nothing to open.</Faint>
      </Card>
    );
  }
  return <TargetDetail target={item.target} />;
}

function TargetDetail({ target }: { target: ItemTarget }) {
  const [trace, setTrace] = useState<string | null>(null);
  const [session, setSession] = useState<SessionRollup | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    setTrace(null);
    setSession(null);
    setError(null);
    const fail = (e: unknown) => { if (!cancelled) setError((e as Error).message); };
    if (target.type === "trace") {
      setTrace(target.id);
    } else if (target.type === "span") {
      postSql("SELECT trace_id FROM spans WHERE span_id = " + sqlString(target.id) + " LIMIT 1", 1)
        .then((r) => {
          if (cancelled) return;
          if (r.rows.length) setTrace(String(r.rows[0].trace_id));
          else setError("this span is not in the store (retention may have dropped it)");
        })
        .catch(fail);
    } else {
      api<SessionRollup>("/v1/sessions/" + encodeURIComponent(target.id))
        .then((s) => { if (!cancelled) setSession(s); })
        .catch(fail);
    }
    return () => { cancelled = true; };
  }, [target.type, target.id]);

  if (error) {
    return (
      <Card title={`${target.type} ${shortId(target.id)}`}>
        <div className="payload" style={{ color: "var(--eg-danger)" }}>{error}</div>
      </Card>
    );
  }
  if (session) return <SessionDetail session={session} />;
  if (trace) return <TraceDetail traceId={trace} spanId={target.type === "span" ? target.id : undefined} />;
  return <Loading />;
}
