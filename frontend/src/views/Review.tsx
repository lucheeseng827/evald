// Review: label a queue by hand, keyboard first (ROADMAP 5.5). The same path as
// `evald review`: POST /v1/review/queue builds the queue, POST /v1/review/labels stores one
// item's labels as human scores carrying the reviewer, which `eval calibrate` reads.
import { useCallback, useEffect, useState } from "react";
import { reviewLabel, reviewQueue, shortId, type ReviewItem, type ReviewQueue, type RubricItem } from "../api";
import { Badge, Card, EmptyState, Mono } from "../components";

const KEY = "evald.review.";
function load(k: string, fallback: string): string {
  try { return localStorage.getItem(KEY + k) ?? fallback; } catch { return fallback; }
}
function keep(k: string, v: string) {
  try { localStorage.setItem(KEY + k, v); } catch { /* private window: not remembered */ }
}

function choices(r: RubricItem): { value: number; label: string; key: string }[] {
  if (r.scale.kind === "pass") return [{ value: 1, label: "pass", key: "p" }, { value: 0, label: "fail", key: "f" }];
  const out = [];
  for (let v = r.scale.min; v <= r.scale.max; v++) out.push({ value: v, label: String(v), key: String(v) });
  return out;
}

export function Review() {
  const [reviewer, setReviewer] = useState(() => load("reviewer", ""));
  const [rubric, setRubric] = useState(() => load("rubric", "correct=pass"));
  const [sql, setSql] = useState(() => load("sql", ""));
  const [sample, setSample] = useState(() => load("sample", "50"));
  const [queue, setQueue] = useState<ReviewQueue | null>(null);
  const [pos, setPos] = useState(0);
  const [field, setField] = useState(0);
  const [values, setValues] = useState<Record<string, number>>({});
  const [comment, setComment] = useState("");
  const [labelled, setLabelled] = useState(0);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [editing, setEditing] = useState(true);

  const item: ReviewItem | undefined = queue?.items[pos];

  const open = useCallback((q: ReviewQueue, at: number) => {
    setPos(at);
    setField(0);
    setValues({ ...(q.items[at]?.labels ?? {}) });
    setComment("");
  }, []);

  async function start() {
    setError(null);
    setBusy(true);
    keep("reviewer", reviewer); keep("rubric", rubric); keep("sql", sql); keep("sample", sample);
    try {
      const n = parseInt(sample, 10);
      const q = await reviewQueue({
        sql: sql.trim() || undefined,
        sample: Number.isFinite(n) && n > 0 ? n : undefined,
        rubric: [rubric],
        reviewer,
      });
      setQueue(q);
      setLabelled(0);
      setEditing(false);
      open(q, 0);
    } catch (e) {
      setError((e as Error).message);
    } finally {
      setBusy(false);
    }
  }

  const save = useCallback(async () => {
    if (!queue || !item || busy) return;
    if (!queue.rubric.every((r) => values[r.name] !== undefined)) {
      setError("Answer every score before saving (or s to skip the item).");
      return;
    }
    setError(null);
    setBusy(true);
    try {
      await reviewLabel({
        target_type: item.target_type, target_id: item.target_id, reviewer: queue.reviewer,
        rubric: queue.rubric.map((r) => r.spec), values, comment: comment.trim() || undefined,
      });
      item.labels = { ...values };
      setLabelled((n) => n + 1);
      open(queue, pos + 1);
    } catch (e) {
      setError((e as Error).message);
    } finally {
      setBusy(false);
    }
  }, [queue, item, values, comment, pos, busy, open]);

  // Keys work anywhere but in a text field: p/f or a digit answers the focused score and
  // moves on, ↓ and ↑ move between scores, Enter saves, s or → skips, ← goes back. Tab is left
  // to the browser, and Enter or Space on a focused button presses it. Nothing moves while a
  // save is in flight, so its completion cannot land on another item's draft.
  useEffect(() => {
    if (!queue || !item) return;
    const onKey = (e: KeyboardEvent) => {
      const t = e.target as HTMLElement | null;
      if (t && (t.tagName === "INPUT" || t.tagName === "TEXTAREA")) {
        if (e.key === "Escape") t.blur();
        return;
      }
      if (e.metaKey || e.ctrlKey || e.altKey || e.key === "Tab") return;
      if (t?.tagName === "BUTTON" && (e.key === "Enter" || e.key === " ")) return;
      if (busy) {
        e.preventDefault();
        return;
      }
      const r = queue.rubric[field];
      const pick = r && choices(r).find((c) => c.key === e.key.toLowerCase());
      if (pick) {
        e.preventDefault();
        setValues((v) => ({ ...v, [r.name]: pick.value }));
        setField((f) => Math.min(f + 1, queue.rubric.length - 1));
      } else if (e.key === "ArrowDown" || e.key === "ArrowUp") {
        e.preventDefault();
        const back = e.key === "ArrowUp";
        setField((f) => (back ? Math.max(f - 1, 0) : Math.min(f + 1, queue.rubric.length - 1)));
      } else if (e.key === "Enter") {
        e.preventDefault();
        void save();
      } else if (e.key === "s" || e.key === "ArrowRight") {
        e.preventDefault();
        open(queue, pos + 1);
      } else if (e.key === "ArrowLeft" && pos > 0) {
        e.preventDefault();
        open(queue, pos - 1);
      } else if (e.key === "c") {
        e.preventDefault();
        document.getElementById("review-comment")?.focus();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [queue, item, field, pos, save, open, busy]);

  const summary = queue && (
    <Card title={<span>Queue <Mono>{queue.rubric.map((r) => r.spec).join(", ")}</Mono></span>}
      action={<button className="btn sm" onClick={() => setEditing(true)}>Edit</button>}>
      <div className="hint">
        As {queue.reviewer} · {queue.queued} of {queue.population} targets{sql.trim() ? " from the query" : " (every trace)"}
      </div>
    </Card>
  );

  const form = (
    <Card title="Queue" action={<button className="btn primary sm" disabled={busy || !reviewer.trim()} onClick={start}>{queue ? "Rebuild" : "Start"}</button>}>
      <div className="stack">
        <div className="row">
          <input className="input" placeholder="Reviewer (your name)" value={reviewer} onChange={(e) => setReviewer(e.target.value)} />
          <input className="input mono" placeholder="Rubric: correct=pass, helpful=1..5" value={rubric} onChange={(e) => setRubric(e.target.value)} />
          <input className="input mono" style={{ maxWidth: 110 }} placeholder="Sample" value={sample} onChange={(e) => setSample(e.target.value)} />
        </div>
        <textarea className="textarea mono" spellCheck={false} rows={3}
          placeholder="Targets (optional): a query whose rows name a span_id, trace_id or session_id. Default: every trace."
          value={sql} onChange={(e) => setSql(e.target.value)} />
        <div className="hint">A sample is the same for every reviewer, in the same order, so their agreement can be measured.</div>
      </div>
    </Card>
  );
  const setup = editing || !queue ? form : summary;

  if (!queue) {
    return <>{setup}{error && <div className="payload" style={{ color: "var(--eg-danger)" }}>{error}</div>}</>;
  }

  if (!item) {
    return (
      <>
        {setup}
        <EmptyState title={labelled ? `Queue done: ${labelled} labelled as ${queue.reviewer}` : "Nothing left to label"}>
          {queue.done} of {queue.queued} in this queue carry {queue.reviewer}'s labels. Measure a judge against them with{" "}
          <Mono>evald eval calibrate --judge &lt;name&gt; --human {queue.rubric[0]?.name}</Mono>.
        </EmptyState>
      </>
    );
  }

  return (
    <>
      {setup}
      <div className="hint">
        {pos + 1} of {queue.items.length} to label as {queue.reviewer} · {queue.done + labelled} of {queue.queued} done ·
        keys: p/f or a digit · ↑↓ · Enter saves · s skips · ← back · c note
      </div>
      <Card title={<span>{item.target_type} <Mono>{shortId(item.target_id)}</Mono></span>}
        action={<span className="row">
          {item.name && <Badge>{item.name}</Badge>}
          {item.model && <Badge>{item.model}</Badge>}
          {item.spans > 1 && <Badge>{item.spans} spans</Badge>}
          {item.errors > 0 && <Badge tone="danger">{item.errors} errors</Badge>}
          {!item.found && <Badge tone="warn">not in the store</Badge>}
        </span>}>
        <div className="stack">
          <div className="sub-label">Input</div>
          <div className="payload">{item.input ?? "—"}</div>
          <div className="sub-label">Output</div>
          <div className="payload">{item.output ?? "—"}</div>
        </div>
      </Card>
      <Card title="Labels" action={<button className="btn primary sm" disabled={busy} onClick={() => void save()}>Save · Enter</button>}>
        <div className="stack">
          {queue.rubric.map((r, i) => (
            <div key={r.name} className="row" onClick={() => setField(i)}
              style={{ padding: "4px 8px", borderRadius: 6, outline: i === field ? "1px solid var(--eg-brand)" : "none" }}>
              <Mono>{r.name}</Mono>
              <span className="spacer" />
              {choices(r).map((c) => (
                <button key={c.key} disabled={busy} className={`btn sm${values[r.name] === c.value ? " primary" : ""}`}
                  onClick={() => { setValues((v) => ({ ...v, [r.name]: c.value })); setField(i); }}>
                  {c.label}
                </button>
              ))}
            </div>
          ))}
          <input id="review-comment" className="input" placeholder="Note (optional) — c to focus, Esc to leave"
            value={comment} onChange={(e) => setComment(e.target.value)}
            onKeyDown={(e) => { if (e.key === "Enter") { e.preventDefault(); void save(); } }} />
          {error && <div className="payload" style={{ color: "var(--eg-danger)" }}>{error}</div>}
        </div>
      </Card>
    </>
  );
}
