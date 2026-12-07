//! Curate an eval dataset from captured spans (top-20 #20) — the production→eval loop.
//!
//! `evald dataset from-spans` selects stored spans and writes a JSONL dataset that
//! [`crate::eval::load_dataset`] can replay: each span with a captured `output.value` becomes one
//! row (`input` from `input.value`, `output` = the captured production output to score,
//! `span_id`/`trace_id` for provenance, plus a `metadata` object). This is what closes the loop
//! between the trace store and the offline eval-regression runner — "this trace looks bad → add it
//! to a dataset → gate future builds on it" — which every eval-lane competitor ships and evald
//! otherwise lacked (its runner could only read hand-authored JSONL).

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use serde::Serialize;
use serde_json::json;

use crate::eval::DatasetItem;
use crate::{NormalizedSpan, Store};

pub mod version;

/// Which spans to curate.
pub struct FromSpansFilter {
    /// Only spans of this trace (else all recent spans).
    pub trace_id: Option<String>,
    /// Only spans of this model.
    pub model: Option<String>,
    /// Max spans to scan (most-recent-first).
    pub limit: usize,
    /// Label each row's `metadata.language` with the language its prompt is in
    /// ([`crate::lang`]), so runs on it report and compare by language.
    pub detect_language: bool,
}

/// One dataset row, serialized to match [`crate::eval::DatasetItem`] on read-back. `output` is
/// required by the eval runner (it is the text evaluators score), so a span without a captured
/// output can't form a row.
#[derive(Serialize)]
struct DatasetRow {
    #[serde(skip_serializing_if = "Option::is_none")]
    input: Option<String>,
    output: String,
    span_id: Option<String>,
    trace_id: Option<String>,
    metadata: serde_json::Value,
}

/// Turn spans into JSONL. Pure (no IO) so it is directly testable. Returns
/// `(jsonl, rows_written, skipped_no_output)`. A span is skipped (counted) when it matches the model
/// filter but has no non-empty `output.value`; a span filtered out by model is not counted as skipped.
pub fn rows_from_spans(
    spans: &[NormalizedSpan],
    model_filter: Option<&str>,
    detect_language: bool,
) -> (String, usize, usize) {
    let mut jsonl = String::new();
    let mut written = 0usize;
    let mut skipped = 0usize;
    for s in spans {
        if let Some(m) = model_filter {
            if s.model.as_deref() != Some(m) {
                continue;
            }
        }
        let output = match &s.output_value {
            Some(o) if !o.is_empty() => o.clone(),
            _ => {
                skipped += 1;
                continue;
            }
        };
        let mut metadata = json!({
            "model": s.model,
            "provider": s.provider,
            "service_name": s.service_name,
            "session_id": s.session_id,
            "start_unix_nano": s.start_unix_nano,
        });
        if detect_language {
            // The question's language is the one the answer should be in; with no prompt
            // recorded, the answer's own. Too little text to tell leaves it unlabelled.
            let text = s
                .input_value
                .as_deref()
                .map(crate::lang::prompt_text)
                .unwrap_or_else(|| output.clone());
            if let Some(d) = crate::lang::detect(&text).filter(|d| d.reliable) {
                metadata["language"] = d.code.into();
            }
        }
        let row = DatasetRow {
            input: s.input_value.clone(),
            output,
            span_id: Some(s.span_id.clone()),
            trace_id: Some(s.trace_id.clone()),
            metadata,
        };
        if let Ok(line) = serde_json::to_string(&row) {
            jsonl.push_str(&line);
            jsonl.push('\n');
            written += 1;
        }
    }
    (jsonl, written, skipped)
}

/// Query the store and write a JSONL dataset to `out` (or stdout when `None`). Returns
/// `(rows_written, skipped_no_output)`. A file goes through [`version::write`], so it gets a
/// manifest: started over by default (as this command always did), or added to with `append`.
pub fn from_spans(
    store: &Store,
    filter: &FromSpansFilter,
    out: Option<&Path>,
    append: bool,
    dedupe: bool,
) -> anyhow::Result<(usize, usize)> {
    let (jsonl, written, skipped) = spans_jsonl(store, filter)?;
    match out {
        Some(path) => {
            let items = parse_jsonl(&jsonl)?;
            let mode = if append {
                version::WriteMode::Append
            } else {
                version::WriteMode::Replace
            };
            let report = version::write(path, &items, mode, dedupe, filter.source())?;
            Ok((report.added, skipped + report.duplicates))
        }
        None => {
            let (jsonl, duplicates) = if dedupe {
                let mut seen = std::collections::BTreeSet::new();
                let mut kept = String::new();
                let mut duplicates = 0;
                for item in parse_jsonl(&jsonl)? {
                    if seen.insert(version::dedupe_hash(&item)) {
                        kept.push_str(&serde_json::to_string(&item)?);
                        kept.push('\n');
                    } else {
                        duplicates += 1;
                    }
                }
                (kept, duplicates)
            } else {
                (jsonl, 0)
            };
            let mut stdout = std::io::stdout();
            stdout.write_all(jsonl.as_bytes())?;
            stdout.flush().ok();
            Ok((written - duplicates, skipped + duplicates))
        }
    }
}

/// The spans `filter` selects, as JSONL rows: `(jsonl, rows, skipped_no_output)`.
fn spans_jsonl(store: &Store, filter: &FromSpansFilter) -> anyhow::Result<(String, usize, usize)> {
    let mut spans = store.query(filter.trace_id.as_deref(), filter.limit)?;
    // Blob offload is an internal storage optimization (bloated fields get replaced with an
    // `evald-blob:<key>` reference on write) — resolve it back to real content here, before
    // `rows_from_spans`, so the dataset holds the text evaluators actually score, not opaque
    // blob ids that happen to look like input/output.
    for s in &mut spans {
        resolve_blob_ref(store, &mut s.input_value);
        resolve_blob_ref(store, &mut s.output_value);
    }
    Ok(rows_from_spans(
        &spans,
        filter.model.as_deref(),
        filter.detect_language,
    ))
}

fn parse_jsonl(jsonl: &str) -> anyhow::Result<Vec<DatasetItem>> {
    Ok(jsonl
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<Vec<DatasetItem>, _>>()?)
}

/// The items `filter` selects, for `eval init --from-spans`.
pub fn spans_items(store: &Store, filter: &FromSpansFilter) -> anyhow::Result<Vec<DatasetItem>> {
    parse_jsonl(&spans_jsonl(store, filter)?.0)
}

impl FromSpansFilter {
    /// The filter as a manifest records it.
    pub fn source(&self) -> version::Source {
        let mut parts = Vec::new();
        if let Some(t) = &self.trace_id {
            parts.push(format!("trace_id={t}"));
        }
        if let Some(m) = &self.model {
            parts.push(format!("model={m}"));
        }
        parts.push(format!("limit={}", self.limit));
        version::Source::now("spans", parts.join(" "))
    }
}

/// Which result column fills which dataset field, for `dataset from-sql`.
///
/// A field not named in `--map` takes the first column of its default names that the query
/// returned: `id`; `input`/`input_value`; `output`/`output_value`; `expected`/`expected_output`;
/// `context`; `trace_id`; `span_id`. `metadata.<key>=<column>` puts a column under a key of the
/// item's `metadata`. Every other column the query returned goes into `metadata` under its own
/// name, so what a query selects is what an item carries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FieldMap {
    /// `field=column`, as given.
    explicit: BTreeMap<String, String>,
}

/// The fields `--map` can fill, with the column names each takes by default.
const FIELDS: &[(&str, &[&str])] = &[
    ("id", &["id"]),
    ("input", &["input", "input_value"]),
    ("output", &["output", "output_value"]),
    ("expected_output", &["expected", "expected_output"]),
    ("context", &["context"]),
    ("trace_id", &["trace_id"]),
    ("span_id", &["span_id"]),
    ("session_id", &["session_id"]),
];

impl FieldMap {
    /// Parse `--map` entries: `field=column`, where `field` is one of `id`, `input`, `output`,
    /// `expected` (or `expected_output`), `context`, `trace_id`, `span_id`, or `metadata.<key>`.
    pub fn parse(entries: &[String]) -> anyhow::Result<FieldMap> {
        let mut explicit = BTreeMap::new();
        for e in entries.iter().map(|e| e.trim()).filter(|e| !e.is_empty()) {
            let (field, column) = e
                .split_once('=')
                .map(|(f, c)| (f.trim(), c.trim()))
                .filter(|(f, c)| !f.is_empty() && !c.is_empty())
                .ok_or_else(|| anyhow::anyhow!("--map {e:?}: expected field=column"))?;
            let field = if field == "expected" {
                "expected_output"
            } else {
                field
            };
            let known = FIELDS.iter().any(|(f, _)| *f == field)
                || field
                    .strip_prefix("metadata.")
                    .is_some_and(|k| !k.is_empty());
            anyhow::ensure!(
                known,
                "--map {e:?}: unknown field {field:?} (id, input, output, expected, context, \
                 trace_id, span_id, or metadata.<key>)"
            );
            anyhow::ensure!(
                explicit
                    .insert(field.to_string(), column.to_string())
                    .is_none(),
                "--map names {field:?} twice"
            );
        }
        Ok(FieldMap { explicit })
    }

    /// Each field's column in a result with these `columns`, and the columns left for
    /// `metadata`. A column named in `--map` that the query did not return is an error, and so
    /// is a result with no output column or no provenance (`trace_id` or `span_id`).
    fn resolve(&self, columns: &[String]) -> anyhow::Result<Resolved> {
        let has = |c: &str| columns.iter().any(|x| x == c);
        let mut field_col = BTreeMap::new();
        for (field, column) in &self.explicit {
            anyhow::ensure!(
                has(column),
                "--map {field}={column}: the query returned no column {column:?} (it returned: {})",
                columns.join(", ")
            );
            field_col.insert(field.clone(), column.clone());
        }
        let mapped: Vec<String> = field_col.values().cloned().collect();
        for (field, defaults) in FIELDS {
            if field_col.contains_key(*field) {
                continue;
            }
            if let Some(c) = defaults
                .iter()
                .find(|c| has(c) && !mapped.iter().any(|m| m == *c))
            {
                field_col.insert(field.to_string(), c.to_string());
            }
        }
        // No output column: each row names a session or trace whose run is scored as it is
        // stored (`crate::trajectory`), so the item carries no output of its own.
        let trajectory_items = !field_col.contains_key("output");
        anyhow::ensure!(
            !trajectory_items
                || field_col.contains_key("session_id")
                || field_col.contains_key("trace_id"),
            "the query returned no output column: select one as `output` (or `output_value`), or \
             --map output=<column>; or select `session_id` (or `trace_id`) alone to score stored \
             sessions (it returned: {})",
            columns.join(", ")
        );
        anyhow::ensure!(
            ["trace_id", "span_id", "session_id"]
                .iter()
                .any(|f| field_col.contains_key(*f)),
            "every item carries its provenance: select `trace_id`, `span_id` or `session_id`, or \
             --map trace_id=<column> (it returned: {})",
            columns.join(", ")
        );
        let used: Vec<&String> = field_col.values().collect();
        let rest = columns
            .iter()
            .filter(|c| !used.contains(c))
            .cloned()
            .collect();
        Ok(Resolved {
            field_col,
            rest,
            trajectory_items,
        })
    }
}

struct Resolved {
    field_col: BTreeMap<String, String>,
    /// Columns no field took: they go into `metadata` under their own names.
    rest: Vec<String>,
    /// No output column: the items name sessions or traces to score as stored.
    trajectory_items: bool,
}

/// A result cell as text: a string as it is, a number or boolean as written, an array or
/// object as JSON, null as nothing.
fn text(v: Option<&serde_json::Value>) -> Option<String> {
    match v? {
        serde_json::Value::Null => None,
        serde_json::Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

/// A `context` cell: an array of passages, a string holding a JSON array of them, or one passage.
fn passages(v: Option<&serde_json::Value>) -> Option<Vec<String>> {
    match v? {
        serde_json::Value::Null => None,
        serde_json::Value::Array(a) => Some(a.iter().filter_map(|p| text(Some(p))).collect()),
        serde_json::Value::String(s) => match serde_json::from_str::<Vec<String>>(s) {
            Ok(list) => Some(list),
            Err(_) => Some(vec![s.clone()]),
        },
        other => Some(vec![other.to_string()]),
    }
}

/// What [`items_from_rows`] left out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Skipped {
    /// Rows whose output was null or empty.
    pub no_output: usize,
    /// Rows whose `trace_id` and `span_id` were both null.
    pub no_provenance: usize,
}

/// Turn query rows into dataset items. Pure but for `resolve`, which turns an
/// `evald-blob:<key>` reference into the text it stands for (or `None`). A row with no output
/// or no provenance is skipped and counted.
pub fn items_from_rows(
    rows: &[serde_json::Value],
    columns: &[String],
    map: &FieldMap,
    resolve: &dyn Fn(&str) -> Option<String>,
) -> anyhow::Result<(Vec<DatasetItem>, Skipped)> {
    let r = map.resolve(columns)?;
    let get = |row: &serde_json::Value, field: &str| -> Option<String> {
        let col = r.field_col.get(field)?;
        let v = text(row.get(col))?;
        if v.starts_with(crate::blob::BLOB_REF_PREFIX) {
            resolve(&v)
        } else {
            Some(v)
        }
    };
    let mut items = Vec::new();
    let mut skipped = Skipped::default();
    for row in rows {
        // An empty id is no id: it attaches no score and pairs no item (`DatasetItem::key`).
        let id = |field| get(row, field).filter(|v: &String| !v.is_empty());
        let (trace_id, span_id, session_id) = (id("trace_id"), id("span_id"), id("session_id"));
        let output = if r.trajectory_items {
            if session_id.is_none() && trace_id.is_none() {
                skipped.no_provenance += 1;
                continue;
            }
            String::new()
        } else {
            let Some(output) = get(row, "output").filter(|o| !o.is_empty()) else {
                skipped.no_output += 1;
                continue;
            };
            if trace_id.is_none() && span_id.is_none() && session_id.is_none() {
                skipped.no_provenance += 1;
                continue;
            }
            output
        };
        let mut metadata = serde_json::Map::new();
        for (field, col) in &r.field_col {
            if let Some(key) = field.strip_prefix("metadata.") {
                if let Some(v) = row.get(col).filter(|v| !v.is_null()) {
                    metadata.insert(key.to_string(), v.clone());
                }
            }
        }
        for col in &r.rest {
            if let Some(v) = row.get(col).filter(|v| !v.is_null()) {
                metadata.entry(col.clone()).or_insert_with(|| v.clone());
            }
        }
        items.push(DatasetItem {
            session_id,
            trajectory: None,
            id: get(row, "id"),
            input: get(row, "input"),
            output,
            expected_output: get(row, "expected_output"),
            span_id,
            trace_id,
            context: r.field_col.get("context").and_then(|c| match row.get(c) {
                // An offloaded cell is the text it stands for, then read as passages.
                Some(serde_json::Value::String(s))
                    if s.starts_with(crate::blob::BLOB_REF_PREFIX) =>
                {
                    resolve(s).and_then(|text| passages(Some(&serde_json::Value::String(text))))
                }
                cell => passages(cell),
            }),
            metadata: (!metadata.is_empty()).then_some(serde_json::Value::Object(metadata)),
        });
    }
    Ok((items, skipped))
}

/// Run `sql` (read-only) over the store and map its rows into dataset items. A result larger
/// than `limit` rows is an error, not a dataset cut short without a word.
pub async fn from_sql(
    store: &Store,
    sql: &str,
    map: &FieldMap,
    limit: usize,
) -> anyhow::Result<(Vec<DatasetItem>, Skipped)> {
    let result = crate::sql::query(store, sql, limit).await?;
    anyhow::ensure!(
        !result.truncated,
        "the query returned more than {limit} rows: raise --limit, or narrow the query"
    );
    let resolve = |r: &str| {
        let mut field = Some(r.to_string());
        resolve_blob_ref(store, &mut field);
        field
    };
    items_from_rows(&result.rows, &result.columns, map, &resolve)
}

/// The datasets a server writes: `<data_dir>/datasets/`.
pub const DIR: &str = "datasets";

/// Where the dataset `name` lives under `data_dir`: `<data_dir>/datasets/<name>.jsonl`. A name is
/// letters, digits, `.`, `_` and `-`, not starting with a dot, so the file stays in that
/// directory; a trailing `.jsonl` is dropped.
pub fn named_path(data_dir: &Path, name: &str) -> anyhow::Result<std::path::PathBuf> {
    let name = name.trim();
    let name = name.strip_suffix(".jsonl").unwrap_or(name);
    anyhow::ensure!(
        is_plain_name(name),
        "a dataset name is letters, digits, '.', '_' or '-' (not starting with '.'), not {name:?}"
    );
    Ok(data_dir.join(DIR).join(format!("{name}.jsonl")))
}

/// A name a file under the data directory may take from a request: 1-128 of letters, digits,
/// `.`, `_` and `-`, not starting with a dot. No separator and no `..`, so it stays where it is
/// put.
pub fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Add `items` to the dataset `name` under `data_dir` ([`version::write`]), one write at a time
/// in this process. A write reads the dataset and writes it whole, so two at once (an agent's
/// parallel MCP calls, a click in the console beside them) would lose one's items.
pub async fn add_named(
    data_dir: &Path,
    name: &str,
    items: Vec<DatasetItem>,
    mode: version::WriteMode,
    dedupe: bool,
    source: version::Source,
) -> anyhow::Result<(std::path::PathBuf, version::WriteReport)> {
    // Held by the blocking write itself, not by this future: a caller that goes away (a client
    // disconnects) drops the future, but the write runs on, and the next one must still wait for
    // it, since each rewrites the whole file from what it read.
    static WRITES: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    let path = named_path(data_dir, name)?;
    let target = path.clone();
    let report = tokio::task::spawn_blocking(move || {
        let _one = WRITES
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        version::write(&target, &items, mode, dedupe, source)
    })
    .await??;
    Ok((path, report))
}

/// The name that [`named_path`] maps back to `path`: its stem, or its whole file name when the
/// stem itself ends in `.jsonl` (`golden.jsonl.jsonl`), since one `.jsonl` is dropped from a name.
pub fn name_of(path: &Path) -> String {
    let file = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    match file.strip_suffix(".jsonl") {
        Some(stem) if !stem.ends_with(".jsonl") => stem.to_string(),
        _ => file.to_string(),
    }
}

/// One dataset under `<data_dir>/datasets/`, as `GET /v1/datasets` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Listed {
    pub name: String,
    /// From the manifest; absent for a dataset written by hand without one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
}

/// The datasets under `<data_dir>/datasets/`, by name. A manifest that does not parse is listed
/// without its counts rather than failing the list.
pub fn list_named(data_dir: &Path) -> anyhow::Result<Vec<Listed>> {
    let dir = data_dir.join(DIR);
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(anyhow::anyhow!("reading {}: {e}", dir.display())),
    };
    let mut out = Vec::new();
    for entry in entries {
        // An entry that cannot be read is left out, as a manifest that cannot be is: one bad
        // file does not hide the rest.
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if !path.extension().is_some_and(|e| e == "jsonl") {
            continue;
        }
        // Listed under a name that leads back to this file, so picking it adds to this dataset.
        let name = name_of(&path);
        if named_path(data_dir, &name).ok().as_deref() != Some(path.as_path()) || !path.is_file() {
            continue;
        }
        let manifest = version::Manifest::read(&path).ok().flatten();
        out.push(Listed {
            name,
            items: manifest.as_ref().map(|m| m.items),
            hash: manifest.map(|m| m.hash),
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// If `field` holds an `evald-blob:<key>` reference (see [`crate::blob::BLOB_REF_PREFIX`]),
/// replace it in place with the resolved blob content. An unresolvable reference (blob deleted
/// by retention, store error, non-UTF-8 bytes) clears the field rather than leaving the raw
/// reference — `rows_from_spans` then treats it as absent (skipped for `output`, omitted for
/// `input`) instead of silently emitting an opaque id as if it were real span content.
fn resolve_blob_ref(store: &Store, field: &mut Option<String>) {
    let Some(v) = field.as_deref() else { return };
    if !v.starts_with(crate::blob::BLOB_REF_PREFIX) {
        return;
    }
    *field = store
        .get_blob(v)
        .ok()
        .flatten()
        .and_then(|bytes| String::from_utf8(bytes).ok());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Dialect, Tokens};
    use std::collections::BTreeMap;

    fn span(
        span_id: &str,
        model: Option<&str>,
        input: Option<&str>,
        output: Option<&str>,
    ) -> NormalizedSpan {
        NormalizedSpan {
            dialect: Dialect::OpenInference,
            trace_id: "aa".repeat(16),
            span_id: span_id.to_string(),
            parent_span_id: None,
            name: "llm.call".into(),
            otel_kind: 3,
            oi_kind: Some("LLM".into()),
            start_unix_nano: 100,
            end_unix_nano: 200,
            status_code: 0,
            status_message: None,
            model: model.map(str::to_string),
            provider: Some("openai".into()),
            tokens: Tokens::default(),
            cost_usd: None,
            input_value: input.map(str::to_string),
            output_value: output.map(str::to_string),
            session_id: None,
            user_id: None,
            service_name: Some("svc".into()),
            scope_name: None,
            scope_version: None,
            raw_attributes: BTreeMap::new(),
        }
    }

    fn cols(names: &[&str]) -> Vec<String> {
        names.iter().map(|c| c.to_string()).collect()
    }

    fn no_blobs(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn from_sql_maps_columns_by_name_and_keeps_the_rest_as_metadata() {
        let rows = vec![
            json!({"trace_id": "t1", "span_id": "s1", "input_value": "q1", "output_value": "a1",
                   "model": "gpt-4o", "status_code": 2, "user_id": null}),
            json!({"trace_id": "t2", "span_id": "s2", "input_value": "q2", "output_value": null,
                   "model": "gpt-4o", "status_code": 0, "user_id": "u"}),
            json!({"trace_id": null, "span_id": null, "input_value": "q3", "output_value": "a3",
                   "model": "gpt-4o", "status_code": 0, "user_id": "u"}),
        ];
        let columns = cols(&[
            "trace_id",
            "span_id",
            "input_value",
            "output_value",
            "model",
            "status_code",
            "user_id",
        ]);
        let (items, skipped) =
            items_from_rows(&rows, &columns, &FieldMap::default(), &no_blobs).unwrap();
        assert_eq!(
            skipped,
            Skipped {
                no_output: 1,
                no_provenance: 1
            }
        );
        assert_eq!(items.len(), 1);
        let it = &items[0];
        assert_eq!(
            (it.input.as_deref(), it.output.as_str()),
            (Some("q1"), "a1")
        );
        assert_eq!(
            (it.trace_id.as_deref(), it.span_id.as_deref()),
            (Some("t1"), Some("s1"))
        );
        // The unmapped columns, nulls left out.
        assert_eq!(
            it.metadata,
            Some(json!({"model": "gpt-4o", "status_code": 2}))
        );
    }

    #[test]
    fn from_sql_map_names_fields_renames_metadata_and_parses_context() {
        let rows = vec![json!({
            "tid": "t", "q": "question", "a": "answer", "gold": "right",
            "ctx": "[\"p1\",\"p2\"]", "m": "gpt", "key": "case-7",
        })];
        let columns = cols(&["tid", "q", "a", "gold", "ctx", "m", "key"]);
        let map = FieldMap::parse(&[
            "trace_id=tid".into(),
            "input=q".into(),
            "output=a".into(),
            "expected=gold".into(),
            "context=ctx".into(),
            "metadata.model=m".into(),
            "id=key".into(),
        ])
        .unwrap();
        let (items, _) = items_from_rows(&rows, &columns, &map, &no_blobs).unwrap();
        let it = &items[0];
        assert_eq!(it.id.as_deref(), Some("case-7"));
        assert_eq!(it.expected_output.as_deref(), Some("right"));
        assert_eq!(it.context, Some(vec!["p1".to_string(), "p2".to_string()]));
        assert_eq!(it.metadata, Some(json!({"model": "gpt"})));
        assert_eq!(it.span_id, None);
    }

    #[test]
    fn from_sql_refuses_a_query_it_cannot_make_items_of() {
        let err = |map: &[&str], columns: &[&str]| {
            let map: Vec<String> = map.iter().map(|m| m.to_string()).collect();
            let map = match FieldMap::parse(&map) {
                Ok(m) => m,
                Err(e) => return e.to_string(),
            };
            items_from_rows(&[], &cols(columns), &map, &no_blobs)
                .unwrap_err()
                .to_string()
        };
        // A span with no output column (a trace or session alone would be scored as stored).
        assert!(err(&[], &["span_id", "input"]).contains("no output column"));
        assert!(err(&[], &["output", "model"]).contains("provenance"));
        assert!(err(&["output=nope"], &["trace_id", "a"]).contains("no column \"nope\""));
        assert!(err(&["answer=a"], &["trace_id", "a"]).contains("unknown field"));
        assert!(err(&["output"], &["trace_id", "a"]).contains("field=column"));
        assert!(err(&["output=a", "output=b"], &["trace_id", "a", "b"]).contains("twice"));
    }

    #[test]
    fn from_sql_counts_an_empty_id_as_no_provenance() {
        let rows = vec![
            json!({"trace_id": "", "span_id": "", "output": "a"}),
            json!({"trace_id": "", "span_id": "s", "output": "b"}),
        ];
        let (items, skipped) = items_from_rows(
            &rows,
            &cols(&["trace_id", "span_id", "output"]),
            &FieldMap::default(),
            &no_blobs,
        )
        .unwrap();
        assert_eq!(skipped.no_provenance, 1);
        assert_eq!(items.len(), 1);
        assert_eq!(
            (items[0].trace_id.as_deref(), items[0].span_id.as_deref()),
            (None, Some("s"))
        );
    }

    #[test]
    fn from_sql_resolves_an_offloaded_context() {
        let rows = vec![json!({"span_id": "s", "output": "o", "context": "evald-blob:c"})];
        let resolve = |r: &str| (r == "evald-blob:c").then(|| "[\"p1\",\"p2\"]".to_string());
        let (items, _) = items_from_rows(
            &rows,
            &cols(&["span_id", "output", "context"]),
            &FieldMap::default(),
            &resolve,
        )
        .unwrap();
        assert_eq!(
            items[0].context,
            Some(vec!["p1".to_string(), "p2".to_string()])
        );
        let (items, _) = items_from_rows(
            &rows,
            &cols(&["span_id", "output", "context"]),
            &FieldMap::default(),
            &no_blobs,
        )
        .unwrap();
        assert_eq!(
            items[0].context, None,
            "not the blob id passed off as a passage"
        );
    }

    #[test]
    fn a_query_with_no_output_column_makes_items_that_name_sessions() {
        let rows = vec![
            json!({"session_id": "s1", "service_name": "bot"}),
            json!({"session_id": null, "service_name": "bot"}),
        ];
        let (items, skipped) = items_from_rows(
            &rows,
            &cols(&["session_id", "service_name"]),
            &FieldMap::default(),
            &no_blobs,
        )
        .unwrap();
        assert_eq!(skipped.no_provenance, 1);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].session_id.as_deref(), Some("s1"));
        assert_eq!(items[0].output, "");
        assert_eq!(items[0].key(), Some("s1"));
        // Written and read back, it is an item without an output, which a session item may be.
        let line = serde_json::to_string(&items[0]).unwrap();
        let back: DatasetItem = serde_json::from_str(&line).unwrap();
        assert_eq!(back.session_id.as_deref(), Some("s1"));
        // With neither an output column nor a session or trace, there is nothing to score.
        let err = items_from_rows(
            &[],
            &cols(&["span_id", "model"]),
            &FieldMap::default(),
            &no_blobs,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("no output column"), "{err}");
    }

    #[test]
    fn from_sql_resolves_blob_references() {
        let rows = vec![json!({"span_id": "s", "output": "evald-blob:k1"})];
        let resolve = |r: &str| (r == "evald-blob:k1").then(|| "the long answer".to_string());
        let (items, _) = items_from_rows(
            &rows,
            &cols(&["span_id", "output"]),
            &FieldMap::default(),
            &resolve,
        )
        .unwrap();
        assert_eq!(items[0].output, "the long answer");
        // An unresolvable reference is no output, not an opaque id passed off as one.
        let (items, skipped) = items_from_rows(
            &rows,
            &cols(&["span_id", "output"]),
            &FieldMap::default(),
            &no_blobs,
        )
        .unwrap();
        assert!(items.is_empty());
        assert_eq!(skipped.no_output, 1);
    }

    #[test]
    fn rows_are_written_only_for_spans_with_output() {
        let spans = vec![
            span("01", Some("gpt-4o"), Some("hi?"), Some("hello!")),
            span("02", Some("gpt-4o"), Some("no output here"), None), // skipped
            span("03", Some("gpt-4o"), Some("empty"), Some("")),      // skipped (empty)
        ];
        let (jsonl, written, skipped) = rows_from_spans(&spans, None, false);
        assert_eq!(written, 1);
        assert_eq!(skipped, 2);
        // The one row is valid JSONL with the eval-runner fields.
        let v: serde_json::Value = serde_json::from_str(jsonl.trim()).unwrap();
        assert_eq!(v["input"], "hi?");
        assert_eq!(v["output"], "hello!");
        assert_eq!(v["span_id"], "01");
        assert_eq!(v["metadata"]["model"], "gpt-4o");
    }

    #[test]
    fn model_filter_excludes_other_models_without_counting_them_skipped() {
        let spans = vec![
            span("01", Some("gpt-4o"), Some("a"), Some("A")),
            span("02", Some("claude"), Some("b"), Some("B")),
            span("03", Some("gpt-4o"), Some("c"), None), // matches filter, no output → skipped
        ];
        let (jsonl, written, skipped) = rows_from_spans(&spans, Some("gpt-4o"), false);
        assert_eq!(written, 1); // only 01 (claude filtered out, 03 has no output)
        assert_eq!(skipped, 1); // 03; the claude span is filtered, not "skipped"
        assert!(jsonl.contains("\"span_id\":\"01\""));
        assert!(!jsonl.contains("claude"));
    }

    #[test]
    fn detect_language_labels_each_row_by_its_prompt() {
        let spans = vec![
            span(
                "01",
                Some("m"),
                Some(
                    r#"[{"role":"user","content":"Boleh saya tahu waktu operasi klinik ini pada hari Sabtu?"}]"#,
                ),
                Some("Klinik dibuka dari pukul sembilan pagi."),
            ),
            span(
                "02",
                Some("m"),
                Some("คลินิกเปิดทำการวันเสาร์กี่โมงถึงกี่โมงครับ"),
                Some("Nine to five."),
            ),
            span("03", Some("m"), Some("ok"), Some("ok")),
        ];
        let (jsonl, _, _) = rows_from_spans(&spans, None, true);
        let rows: Vec<serde_json::Value> = jsonl
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows[0]["metadata"]["language"], "ms");
        // The prompt's language, not the answer's (which is the thing to check).
        assert_eq!(rows[1]["metadata"]["language"], "th");
        assert!(
            rows[2]["metadata"].get("language").is_none(),
            "too little to tell"
        );
        let (plain, _, _) = rows_from_spans(&spans, None, false);
        assert!(!plain.contains("\"language\""));
    }

    #[test]
    fn produced_jsonl_round_trips_through_the_eval_loader() {
        // The whole point: what we write must load back as eval DatasetItems.
        let spans = vec![
            span("01", Some("gpt-4o"), Some("q1"), Some("a1")),
            span("02", Some("gpt-4o"), Some("q2"), Some("a2")),
        ];
        let (jsonl, written, _) = rows_from_spans(&spans, None, false);
        assert_eq!(written, 2);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ds.jsonl");
        std::fs::write(&path, jsonl).unwrap();
        let items = crate::eval::load_dataset(&path).expect("dataset must load in the eval runner");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].output, "a1");
        assert_eq!(items[0].input.as_deref(), Some("q1"));
        assert_eq!(items[0].span_id.as_deref(), Some("01"));
    }

    #[tokio::test]
    async fn from_spans_resolves_offloaded_blob_refs_not_the_raw_reference() {
        // Regression: `Store::offload_payloads` rewrites an oversized input/output_value to an
        // `evald-blob:<key>` reference before the span is appended. `from_spans` must resolve
        // that back to the real text — otherwise the dataset holds an opaque blob id instead of
        // the content evaluators are supposed to score.
        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(
            dir.path(),
            crate::store::StoreConfig {
                channel_capacity: 16,
                seal_threshold_spans: 100_000,
                compact_interval: None,
                max_hot_spans: 0,
                blob_offload_bytes: 16, // tiny cap so a short string still offloads
                // Guardrail off: its production default samples the HOST's free space, and
                // a unit test must not start depending on how full the build machine is.
                disk_check_interval: None,
                disk_min_free_bytes: 0,
                disk_warn_free_bytes: 0,
                retention: None,
                redactor: None,
                ..Default::default()
            },
        )
        .unwrap();

        let long_output = "x".repeat(64);
        let mut spans = vec![span("01", Some("gpt-4o"), Some("q"), Some(&long_output))];
        let offloaded = store.offload_payloads(&mut spans);
        assert_eq!(
            offloaded, 1,
            "the oversized output_value must have been offloaded"
        );
        assert!(
            spans[0]
                .output_value
                .as_deref()
                .unwrap()
                .starts_with(crate::blob::BLOB_REF_PREFIX),
            "offload must leave a blob reference on the span: {:?}",
            spans[0].output_value
        );

        for s in &mut spans {
            resolve_blob_ref(&store, &mut s.input_value);
            resolve_blob_ref(&store, &mut s.output_value);
        }
        assert_eq!(
            spans[0].output_value.as_deref(),
            Some(long_output.as_str()),
            "resolve_blob_ref must restore the real content, not leave the blob reference"
        );
    }

    /// A caller that goes away mid-write (a client disconnecting drops the request's future)
    /// does not let the next write in before its own is done: each write rewrites the whole
    /// file from what it read, so both sets of items must end up in it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_caller_that_goes_away_still_holds_off_the_next_write() {
        let dir = tempfile::tempdir().unwrap();
        let item = |id: String| -> crate::eval::DatasetItem {
            serde_json::from_value(serde_json::json!({ "session_id": id })).unwrap()
        };
        let many: Vec<_> = (0..20_000).map(|i| item(format!("many-{i}"))).collect();
        let first = add_named(
            dir.path(),
            "race",
            many,
            version::WriteMode::Append,
            true,
            version::Source::now("test", "many"),
        );
        // Dropped once its write has been handed to the blocking pool, long before it is done.
        let _ = tokio::time::timeout(std::time::Duration::from_millis(1), first).await;
        let (path, _) = add_named(
            dir.path(),
            "race",
            vec![item("late".into())],
            version::WriteMode::Append,
            true,
            version::Source::now("test", "late"),
        )
        .await
        .unwrap();
        // The first write runs on without its caller; wait for it, not for a fixed time.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let lines = loop {
            let n = std::fs::read_to_string(&path).map_or(0, |t| t.lines().count());
            if n == 20_001 || std::time::Instant::now() > deadline {
                break n;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        };
        assert_eq!(lines, 20_001, "a write was lost");
    }
}
