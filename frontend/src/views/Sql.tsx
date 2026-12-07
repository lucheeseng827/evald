// SQL console: read-only DataFusion over the store, and the saved queries
// (`<data_dir>/queries/<name>.sql`, ROADMAP 5.11) that `evald query --save` and `--saved` share.
import { useRef, useState } from "react";
import { deleteQuery, fmtAgo, postSql, saveQuery, type SavedQuery, type SqlResponse } from "../api";
import { Card, DataTable, Faint, Loading, Mono } from "../components";
import { useApi } from "../hooks";

const EXAMPLES = [
  { label: "tokens by model", q: "SELECT model, COUNT(*) n, SUM(total_tokens) tok\nFROM spans GROUP BY model ORDER BY tok DESC" },
  { label: "denied evals", q: "SELECT s.name, s.model FROM spans s\nJOIN scores sc ON sc.target_id = s.span_id\nWHERE sc.name = 'exact_match' AND sc.num_value = 0" },
];
const DEFAULT_SQL =
  "SELECT s.model, AVG(sc.num_value) AS score, COUNT(*) AS n\nFROM spans s\nJOIN scores sc ON sc.target_id = s.span_id\nGROUP BY s.model\nORDER BY score DESC";

export function Sql() {
  const [sql, setSql] = useState(DEFAULT_SQL);
  const [result, setResult] = useState<SqlResponse | null>(null);
  const [error, setError] = useState<string | null>(null);
  const requestId = useRef(0);
  const saved = useApi<SavedQuery[]>("/v1/queries");
  const [name, setName] = useState("");
  const [note, setNote] = useState<{ ok: boolean; text: string } | null>(null);
  // One save at a time, from the button or Enter: a later save never lands before an earlier.
  const saving = useRef(false);
  const [busy, setBusy] = useState(false);

  async function run() {
    const id = ++requestId.current;
    setError(null);
    try {
      const next = await postSql(sql, 1000);
      if (id === requestId.current) setResult(next);
    } catch (e) {
      if (id === requestId.current) { setError((e as Error).message); setResult(null); }
    }
  }

  async function save() {
    if (saving.current) return;
    saving.current = true;
    setBusy(true);
    setNote(null);
    try {
      const r = await saveQuery(name.trim(), sql);
      setNote({ ok: true, text: `Saved as ${r.name}: evald query --saved ${r.name}` });
      setName(r.name);
      saved.reload();
    } catch (e) {
      setNote({ ok: false, text: (e as Error).message });
    } finally {
      saving.current = false;
      setBusy(false);
    }
  }

  async function remove(q: SavedQuery) {
    if (!window.confirm(`Delete the saved query "${q.name}"?`)) return;
    setNote(null);
    try {
      await deleteQuery(q.name);
      setNote({ ok: true, text: `Deleted ${q.name}.` });
      saved.reload();
    } catch (e) {
      setNote({ ok: false, text: (e as Error).message });
    }
  }

  const open = (q: SavedQuery) => { setSql(q.sql.trimEnd()); setName(q.name); setNote(null); };

  return (
    <>
      <Card flush>
        <div className="row" style={{ padding: "12px 16px", borderBottom: "1px solid var(--eg-border-soft)", flexWrap: "wrap", gap: 8 }}>
          <button className="btn primary sm" onClick={run}>Run</button>
          <span className="faint" style={{ fontSize: 12 }}>⌘/Ctrl + Enter</span>
          <span className="spacer" />
          {EXAMPLES.map((ex) => <button key={ex.label} className="btn sm mono" onClick={() => setSql(ex.q)}>{ex.label}</button>)}
          <input className="input mono" style={{ width: 180 }} placeholder="save as…" aria-label="Name to save the query as"
            autoComplete="off" spellCheck={false} value={name} onChange={(e) => setName(e.target.value)}
            onKeyDown={(e) => { if (e.key === "Enter" && name.trim()) save(); }} />
          <button className="btn sm" disabled={busy || !name.trim() || !sql.trim()} onClick={save}>Save</button>
        </div>
        <textarea className="textarea mono" spellCheck={false} style={{ border: "none", borderRadius: 0 }}
          value={sql} onChange={(e) => setSql(e.target.value)}
          onKeyDown={(e) => { if ((e.metaKey || e.ctrlKey) && e.key === "Enter") { e.preventDefault(); run(); } }} />
        {note && (
          <div style={{ padding: "8px 16px", fontSize: 13, borderTop: "1px solid var(--eg-border-soft)", color: note.ok ? undefined : "var(--eg-danger)" }}>
            {note.text}
          </div>
        )}
      </Card>
      <SavedList saved={saved.data} error={saved.error?.message ?? null} current={name} onOpen={open} onDelete={remove} />
      <div className="hint">{result ? `${result.rows.length} rows${result.truncated ? " · truncated" : ""}` : " "}</div>
      <Card flush><SqlResult result={result} error={error} /></Card>
    </>
  );
}

function SavedList({ saved, error, current, onOpen, onDelete }: {
  saved: SavedQuery[] | null;
  error: string | null;
  current: string;
  onOpen: (q: SavedQuery) => void;
  onDelete: (q: SavedQuery) => void;
}) {
  if (error) return <div className="hint" style={{ color: "var(--eg-danger)" }}>Saved queries: {error}</div>;
  if (!saved?.length) {
    return <div className="hint">No saved queries yet: name one above and Save, or <Mono>evald query --save NAME</Mono>.</div>;
  }
  return (
    <Card title="Saved queries" flush>
      {saved.map((q) => (
        <div key={q.name} className={"dt-row click" + (q.name === current ? " sel" : "")}
          style={{ gridTemplateColumns: "minmax(120px, 0.6fr) 2fr 0.5fr 70px" }} onClick={() => onOpen(q)}>
          <span className="cell">
            {/* A button, so a saved query opens from the keyboard as well as by clicking its row. */}
            <button type="button" className="link-btn mono" aria-label={"Open the saved query " + q.name}
              onClick={(e) => { e.stopPropagation(); onOpen(q); }}>{q.name}</button>
          </span>
          <span className="cell" style={{ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>
            <Faint>{q.sql.split("\n")[0]}</Faint>
          </span>
          <span className="cell r"><Faint>{fmtAgo(q.modified_unix_ms * 1e6)}</Faint></span>
          <span className="cell r">
            <button className="btn sm" aria-label={"Delete the saved query " + q.name}
              onClick={(e) => { e.stopPropagation(); onDelete(q); }}>Delete</button>
          </span>
        </div>
      ))}
    </Card>
  );
}

export function SqlResult({ result, error }: { result: SqlResponse | null; error: string | null }) {
  if (error) return <div className="payload" style={{ color: "var(--eg-danger)" }}>{error}</div>;
  if (!result) return <Loading label="Run a query." />;
  if (!result.rows.length) return <Loading label="0 rows" />;
  return (
    <DataTable rows={result.rows} rowKey={(_, i) => String(i)}
      columns={result.columns.map((c) => ({ header: c, cell: (row: Record<string, unknown>) => <Mono>{row[c] == null ? "—" : String(row[c])}</Mono> }))} />
  );
}
