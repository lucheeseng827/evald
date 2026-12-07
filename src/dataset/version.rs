//! Dataset versions without a database (ROADMAP-0.6-1.0 §5.1, decision D6).
//!
//! A dataset stays a JSONL file, as `eval run` reads it. Beside it, `<name>.manifest.json`
//! records each item's key and content hash, the dataset's hash, and where its items came from.
//! The manifest is plain JSON so a pull request shows which items a change added, removed or
//! edited. Nothing here needs the store.
//!
//! - An **item's hash** is SHA-256 over its canonical JSON (keys sorted, no whitespace) as evald
//!   reads it ([`DatasetItem`]), so a field evald ignores, or a reformatted line, does not change it.
//! - The **dataset's hash** is SHA-256 over the item hashes, sorted: the same items in any order
//!   hash the same, because runs pair items by key, not by line.
//! - The **test cases' hash** is the same over each item's key, input, expected output and
//!   context only. Two runs of different systems score different outputs on the same cases; a
//!   run records this hash so `eval compare` can tell when the cases themselves differ.
//! - An item's **key** is the one runs pair it by ([`DatasetItem::key`]: `id`, else `span_id`,
//!   else `trace_id`), else its content hash.
//!
//! [`write`] is the one path that adds items to a dataset file, for `dataset from-sql` and
//! `from-spans` today, and for "add to dataset" in the UI and over MCP.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::eval::DatasetItem;

/// The JSON of `v` with every object's keys sorted and no whitespace: the same value always
/// gives the same bytes.
pub fn canonical(v: &serde_json::Value) -> String {
    fn walk(v: &serde_json::Value, out: &mut String) {
        match v {
            serde_json::Value::Object(map) => {
                let sorted: BTreeMap<&String, &serde_json::Value> = map.iter().collect();
                out.push('{');
                for (i, (k, v)) in sorted.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&serde_json::Value::String(k.clone()).to_string());
                    out.push(':');
                    walk(v, out);
                }
                out.push('}');
            }
            serde_json::Value::Array(items) => {
                out.push('[');
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    walk(v, out);
                }
                out.push(']');
            }
            other => out.push_str(&other.to_string()),
        }
    }
    let mut out = String::new();
    walk(v, &mut out);
    out
}

fn sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(7 + 64);
    hex.push_str("sha256:");
    for b in digest {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

/// The content hash of one item, as evald reads it.
pub fn item_hash(item: &DatasetItem) -> String {
    let v = serde_json::to_value(item).unwrap_or(serde_json::Value::Null);
    sha256(canonical(&v).as_bytes())
}

/// The hash `--dedupe` compares: the item's input and expected output, nothing else. Two
/// production calls that asked the same question and expect the same answer are one test case.
/// An item that names a session is that session (with its expected output): two sessions that
/// began with the same prompt are still two runs to score. An item with neither an input nor an
/// expected output (a trace scored as it ran) is its key.
pub fn dedupe_hash(item: &DatasetItem) -> String {
    let v = match item.session_id.as_deref().filter(|s| !s.is_empty()) {
        Some(session) => serde_json::json!({
            "session_id": session,
            "expected_output": item.expected_output,
        }),
        None if item.input.is_none() && item.expected_output.is_none() => {
            serde_json::json!({ "key": item.key() })
        }
        None => serde_json::json!({
            "input": item.input,
            "expected_output": item.expected_output,
        }),
    };
    sha256(canonical(&v).as_bytes())
}

/// The hash of a dataset: over its items' hashes, sorted (order does not matter; duplicates do).
pub fn dataset_hash(items: &[DatasetItem]) -> String {
    sorted_hash(items.iter().map(item_hash))
}

/// The hash of a dataset's items in their order. A resumed run checks it: it knows the items it
/// judged by their place in the dataset.
pub fn ordered_hash(items: &[DatasetItem]) -> String {
    let hashes: Vec<String> = items.iter().map(item_hash).collect();
    sha256(hashes.join("\n").as_bytes())
}

/// What makes an item the same test case: the key runs pair it by, its input, its expected
/// output and its context. Not its output (what a system answered) or its metadata.
pub fn case_hash(item: &DatasetItem) -> String {
    let v = serde_json::json!({
        "key": item.key(),
        "input": item.input,
        "expected_output": item.expected_output,
        "context": item.context,
    });
    sha256(canonical(&v).as_bytes())
}

/// The hash of a dataset's test cases ([`case_hash`]), in any order.
pub fn cases_hash(items: &[DatasetItem]) -> String {
    sorted_hash(items.iter().map(case_hash))
}

fn sorted_hash(hashes: impl Iterator<Item = String>) -> String {
    let mut hashes: Vec<String> = hashes.collect();
    hashes.sort();
    sha256(hashes.join("\n").as_bytes())
}

/// Each item's key, in order. An item with no `id`, `span_id` or `trace_id` is keyed by its
/// content hash. A key seen before gets `#2`, `#3`…, skipping any that an item names as its own
/// key, so every key names exactly one item.
pub fn keys(items: &[DatasetItem]) -> Vec<String> {
    let bases: Vec<String> = items
        .iter()
        .map(|item| {
            item.key()
                .map(str::to_string)
                .unwrap_or_else(|| item_hash(item))
        })
        .collect();
    let named: BTreeSet<&str> = bases.iter().map(String::as_str).collect();
    let mut used: BTreeSet<String> = BTreeSet::new();
    bases
        .iter()
        .map(|base| {
            if used.insert(base.clone()) {
                return base.clone();
            }
            (2..)
                .map(|n| format!("{base}#{n}"))
                .find(|k| !named.contains(k.as_str()) && used.insert(k.clone()))
                .expect("an unused suffix")
        })
        .collect()
}

/// `data.jsonl` → `data.manifest.json`, in the same directory.
pub fn manifest_path(dataset: &Path) -> PathBuf {
    dataset.with_extension("manifest.json")
}

/// One item in a [`Manifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub key: String,
    pub hash: String,
}

/// Where some of a dataset's items came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    /// `sql`, `spans`, `ui` or `mcp`.
    pub kind: String,
    /// The query, or the filter, that selected them.
    pub detail: String,
    /// How many items it added (after `--dedupe`).
    pub added: usize,
    pub at_unix_ms: u64,
    pub evald_version: String,
}

impl Source {
    pub fn now(kind: &str, detail: impl Into<String>) -> Source {
        let at_unix_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        Source {
            kind: kind.to_string(),
            detail: detail.into(),
            added: 0,
            at_unix_ms,
            evald_version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

/// `<name>.manifest.json`: the dataset's hash, each item's key and hash in file order, and the
/// curation steps that added items, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub manifest_version: u32,
    pub hash: String,
    /// [`cases_hash`]: what a run records, and `eval compare` checks.
    pub cases_hash: String,
    pub items: usize,
    pub entries: Vec<Entry>,
    #[serde(default)]
    pub sources: Vec<Source>,
}

impl Manifest {
    pub fn of(items: &[DatasetItem], sources: Vec<Source>) -> Manifest {
        let entries = keys(items)
            .into_iter()
            .zip(items)
            .map(|(key, item)| Entry {
                key,
                hash: item_hash(item),
            })
            .collect();
        Manifest {
            manifest_version: 1,
            hash: dataset_hash(items),
            cases_hash: cases_hash(items),
            items: items.len(),
            entries,
            sources,
        }
    }

    /// The manifest beside `dataset`, if there is one.
    pub fn read(dataset: &Path) -> anyhow::Result<Option<Manifest>> {
        let path = manifest_path(dataset);
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text)
                .map(Some)
                .map_err(|e| anyhow::anyhow!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(anyhow::anyhow!("reading {}: {e}", path.display())),
        }
    }

    fn write(&self, dataset: &Path) -> anyhow::Result<()> {
        let mut text = serde_json::to_string_pretty(self)?;
        text.push('\n');
        write_atomic(&manifest_path(dataset), text.as_bytes())
    }
}

/// Write `bytes` to `path` through a temporary file beside it, so a reader never sees half.
///
/// The temporary file has a name no one can guess and is created exclusively, so a file or
/// symlink planted at a predictable path in a shared directory is never written through. The
/// file it replaces keeps its mode (a private dataset stays private), and until then the
/// temporary file is owner-only; a new file gets the default mode, as a plain write gives it.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write as _;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mode = std::fs::metadata(path).ok().map(|m| m.permissions().mode());
        if mode.is_some() {
            opts.mode(0o600);
        }
        mode
    };
    let written = (|| {
        let mut file = opts.open(&tmp)?;
        file.write_all(bytes)?;
        #[cfg(unix)]
        if let Some(mode) = mode {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        Ok::<(), std::io::Error>(())
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        anyhow::bail!("writing {}: {e}", tmp.display());
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        anyhow::anyhow!("writing {}: {e}", path.display())
    })
}

/// What [`write`] does with a dataset file that already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteMode {
    /// Refuse: a curated dataset is not overwritten by accident.
    Create,
    /// Keep its lines as they are and add the new items after them.
    Append,
    /// Start it over with the new items.
    Replace,
}

/// What [`write`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteReport {
    pub added: usize,
    /// Items `--dedupe` left out: their input and expected output were already in the dataset.
    pub duplicates: usize,
    /// Items in the dataset after the write.
    pub total: usize,
    pub hash: String,
}

/// Add `items` to the dataset at `path` and refresh its manifest. The one path that adds to a
/// dataset: the CLI, the UI and MCP all come through here. Existing lines are kept byte for byte.
/// With `dedupe`, an item whose input and expected output are already in the dataset (or earlier
/// in `items`) is left out.
pub fn write(
    path: &Path,
    items: &[DatasetItem],
    mode: WriteMode,
    dedupe: bool,
    mut source: Source,
) -> anyhow::Result<WriteReport> {
    let exists = path.exists();
    if exists && mode == WriteMode::Create {
        anyhow::bail!(
            "{} already exists: --append to add to it, --replace to start it over",
            path.display()
        );
    }
    let (mut text, mut sources) = if exists && mode == WriteMode::Append {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;
        let sources = Manifest::read(path)?.map(|m| m.sources).unwrap_or_default();
        (text, sources)
    } else {
        (String::new(), Vec::new())
    };
    let mut seen: BTreeSet<String> = if dedupe {
        parse_lines(&text, path)?.iter().map(dedupe_hash).collect()
    } else {
        BTreeSet::new()
    };
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    let (mut added, mut duplicates) = (0, 0);
    for item in items {
        if dedupe && !seen.insert(dedupe_hash(item)) {
            duplicates += 1;
            continue;
        }
        text.push_str(&serde_json::to_string(item)?);
        text.push('\n');
        added += 1;
    }
    let all = parse_lines(&text, path)?;
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)
            .map_err(|e| anyhow::anyhow!("creating {}: {e}", dir.display()))?;
    }
    source.added = added;
    sources.push(source);
    let manifest = Manifest::of(&all, sources);
    write_atomic(path, text.as_bytes())?;
    manifest.write(path)?;
    Ok(WriteReport {
        added,
        duplicates,
        total: all.len(),
        hash: manifest.hash,
    })
}

/// Rewrite the manifest beside `dataset` from its items, keeping the recorded sources. Returns
/// the manifest and whether it changed.
pub fn refresh(dataset: &Path) -> anyhow::Result<(Manifest, bool)> {
    let items = crate::eval::load_dataset(dataset)?;
    let old = Manifest::read(dataset)?;
    let sources = old.as_ref().map(|m| m.sources.clone()).unwrap_or_default();
    let manifest = Manifest::of(&items, sources);
    let changed = old.as_ref() != Some(&manifest);
    if changed {
        manifest.write(dataset)?;
    }
    Ok((manifest, changed))
}

/// Whether the manifest beside `dataset` still describes its items: `None` when there is no
/// manifest, else `Some(stale)`.
pub fn stale(dataset: &Path, items: &[DatasetItem]) -> anyhow::Result<Option<bool>> {
    Ok(Manifest::read(dataset)?.map(|m| m.hash != dataset_hash(items) || m.items != items.len()))
}

fn parse_lines(text: &str, path: &Path) -> anyhow::Result<Vec<DatasetItem>> {
    text.lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(i, l)| {
            serde_json::from_str(l.trim())
                .map_err(|e| anyhow::anyhow!("dataset {} line {}: {e}", path.display(), i + 1))
        })
        .collect()
}

/// An item whose key is in both datasets but whose content is not the same.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Changed {
    pub key: String,
    /// The fields that differ: `input`, `output`, `expected_output`, `context`, `metadata`,
    /// `span_id`, `trace_id`.
    pub fields: Vec<&'static str>,
}

/// What `dataset diff a b` reports, by item key.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DatasetDiff {
    pub hash_a: String,
    pub hash_b: String,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<Changed>,
    pub unchanged: usize,
}

impl DatasetDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }
}

/// The items `b` added, removed and changed, relative to `a`, matched by key ([`keys`]).
pub fn diff(a: &[DatasetItem], b: &[DatasetItem]) -> DatasetDiff {
    let index = |items: &[DatasetItem]| -> BTreeMap<String, DatasetItem> {
        keys(items).into_iter().zip(items.iter().cloned()).collect()
    };
    let (ia, ib) = (index(a), index(b));
    let mut out = DatasetDiff {
        hash_a: dataset_hash(a),
        hash_b: dataset_hash(b),
        ..DatasetDiff::default()
    };
    for (key, x) in &ia {
        let Some(y) = ib.get(key) else {
            out.removed.push(key.clone());
            continue;
        };
        let mut fields = Vec::new();
        let mut differs = |name: &'static str, same: bool| {
            if !same {
                fields.push(name);
            }
        };
        differs("input", x.input == y.input);
        differs("output", x.output == y.output);
        differs("expected_output", x.expected_output == y.expected_output);
        differs("context", x.context == y.context);
        differs("metadata", x.metadata == y.metadata);
        differs("span_id", x.span_id == y.span_id);
        differs("trace_id", x.trace_id == y.trace_id);
        if fields.is_empty() {
            out.unchanged += 1;
        } else {
            out.changed.push(Changed {
                key: key.clone(),
                fields,
            });
        }
    }
    out.added = ib
        .keys()
        .filter(|k| !ia.contains_key(*k))
        .cloned()
        .collect();
    out
}

/// The diff as `dataset diff` prints it.
pub fn print_diff(d: &DatasetDiff, a: &Path, b: &Path) {
    println!("evald dataset diff {} {}", a.display(), b.display());
    for k in &d.added {
        println!("  + {k}");
    }
    for k in &d.removed {
        println!("  - {k}");
    }
    for c in &d.changed {
        println!("  ~ {}: {}", c.key, c.fields.join(", "));
    }
    println!(
        "{} added, {} removed, {} changed, {} unchanged",
        d.added.len(),
        d.removed.len(),
        d.changed.len(),
        d.unchanged
    );
    if d.is_empty() && d.hash_a != d.hash_b {
        // Same keys and fields, different hashes: only the order or duplicates differ.
        println!("(the same items, in a different order or count)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: Option<&str>, input: &str, output: &str, expected: Option<&str>) -> DatasetItem {
        serde_json::from_value(serde_json::json!({
            "id": id, "input": input, "output": output, "expected_output": expected,
        }))
        .unwrap()
    }

    #[test]
    fn canonical_json_sorts_keys_at_every_depth() {
        let a = serde_json::json!({"b": 1, "a": {"y": [1, {"d": 2, "c": 3}], "x": null}});
        assert_eq!(
            canonical(&a),
            r#"{"a":{"x":null,"y":[1,{"c":3,"d":2}]},"b":1}"#
        );
    }

    #[test]
    fn the_dataset_hash_ignores_order_and_formatting_but_not_content() {
        let x = item(Some("1"), "q1", "a1", None);
        let y = item(Some("2"), "q2", "a2", Some("e2"));
        assert_eq!(
            dataset_hash(&[x.clone(), y.clone()]),
            dataset_hash(&[y.clone(), x.clone()])
        );
        // A line written with its keys in another order and extra spaces reads the same.
        let reformatted: DatasetItem =
            serde_json::from_str(r#"{ "output":"a1",  "input":"q1", "id":"1" }"#).unwrap();
        assert_eq!(item_hash(&reformatted), item_hash(&x));
        let edited = item(Some("2"), "q2", "a2", Some("E2"));
        assert_ne!(
            dataset_hash(&[x.clone(), y.clone()]),
            dataset_hash(&[x.clone(), edited])
        );
        assert_ne!(
            dataset_hash(&[x.clone(), y.clone()]),
            dataset_hash(&[x.clone(), y.clone(), y]),
            "a duplicate is a different dataset"
        );
        assert!(dataset_hash(&[x]).starts_with("sha256:"));
    }

    #[test]
    fn the_cases_hash_ignores_outputs_and_metadata_but_not_the_cases() {
        let a = [item(Some("1"), "q1", "system A's answer", Some("e1"))];
        let mut b = [item(Some("1"), "q1", "system B's answer", Some("e1"))];
        b[0].metadata = Some(serde_json::json!({"model": "b"}));
        assert_ne!(dataset_hash(&a), dataset_hash(&b));
        assert_eq!(
            cases_hash(&a),
            cases_hash(&b),
            "another system, the same test cases"
        );
        for changed in [
            item(Some("1"), "q1 reworded", "x", Some("e1")),
            item(Some("1"), "q1", "x", Some("e1 fixed")),
            item(Some("2"), "q1", "x", Some("e1")),
        ] {
            assert_ne!(cases_hash(&a), cases_hash(&[changed]));
        }
    }

    #[test]
    fn dedupe_keeps_distinct_sessions_and_traces() {
        let session = |id: &str| -> DatasetItem {
            serde_json::from_value(serde_json::json!({"session_id": id})).unwrap()
        };
        let trace = |id: &str| -> DatasetItem {
            serde_json::from_value(serde_json::json!({"trace_id": id})).unwrap()
        };
        assert_ne!(dedupe_hash(&session("s1")), dedupe_hash(&session("s2")));
        assert_eq!(dedupe_hash(&session("s1")), dedupe_hash(&session("s1")));
        assert_ne!(dedupe_hash(&trace("t1")), dedupe_hash(&trace("t2")));
        // Two sessions that began with the same prompt are still two.
        let mut a = session("s1");
        let mut b = session("s2");
        a.input = Some("refund".into());
        b.input = Some("refund".into());
        assert_ne!(dedupe_hash(&a), dedupe_hash(&b));
        // Text items keep their key: the same question and answer, from two spans, are one.
        let x = item(Some("1"), "q", "a", Some("e"));
        let y = item(Some("2"), "q", "other", Some("e"));
        assert_eq!(dedupe_hash(&x), dedupe_hash(&y));
    }

    #[test]
    fn keys_fall_back_to_content_and_number_repeats() {
        let items = [
            item(Some("a"), "q", "o", None),
            item(None, "q", "o", None),
            item(Some("a"), "q2", "o2", None),
        ];
        let k = keys(&items);
        assert_eq!(k[0], "a");
        assert!(k[1].starts_with("sha256:"));
        assert_eq!(k[2], "a#2");
    }

    #[test]
    fn a_numbered_key_never_takes_an_id_an_item_already_has() {
        let items = [
            item(Some("a"), "q1", "o", None),
            item(Some("a"), "q2", "o", None),
            item(Some("a#2"), "q3", "o", None),
        ];
        let k = keys(&items);
        assert_eq!(k, ["a", "a#3", "a#2"]);
        // So an edit to the second "a" is seen, not lost under the third item's key.
        let mut edited = items.clone();
        edited[1].input = Some("q2 edited".into());
        let d = diff(&items, &edited);
        assert_eq!(
            d.changed,
            [Changed {
                key: "a#3".into(),
                fields: vec!["input"]
            }]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_rewrite_keeps_the_dataset_private_and_leaves_no_temporary_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.jsonl");
        let one = [item(Some("1"), "q", "a", None)];
        write(
            &path,
            &one,
            WriteMode::Create,
            false,
            Source::now("sql", "q"),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let two = [item(Some("2"), "q2", "a2", None)];
        write(
            &path,
            &two,
            WriteMode::Append,
            false,
            Source::now("sql", "q"),
        )
        .unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the appended dataset is as private as it was");
        let left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn diff_reports_added_removed_and_changed_fields() {
        let a = [
            item(Some("1"), "q1", "a1", None),
            item(Some("2"), "q2", "a2", Some("e2")),
            item(Some("3"), "q3", "a3", None),
        ];
        let b = [
            item(Some("1"), "q1", "a1", None),
            item(Some("2"), "q2 edited", "a2", Some("e2 edited")),
            item(Some("4"), "q4", "a4", None),
        ];
        let d = diff(&a, &b);
        assert_eq!(d.added, ["4"]);
        assert_eq!(d.removed, ["3"]);
        assert_eq!(
            d.changed,
            [Changed {
                key: "2".into(),
                fields: vec!["input", "expected_output"]
            }]
        );
        assert_eq!(d.unchanged, 1);
        assert_ne!(d.hash_a, d.hash_b);
        assert!(diff(&a, &a).is_empty());
    }

    #[test]
    fn write_appends_keeps_lines_dedupes_and_records_the_manifest() {
        let dir = tempfile::tempdir().unwrap();
        // A directory that does not exist yet is made.
        let path = dir.path().join("evals/new/d.jsonl");
        let first = [
            item(Some("1"), "q1", "a1", Some("e1")),
            item(Some("2"), "q2", "a2", None),
        ];
        let r = write(
            &path,
            &first,
            WriteMode::Create,
            true,
            Source::now("sql", "SELECT 1"),
        )
        .unwrap();
        assert_eq!((r.added, r.duplicates, r.total), (2, 0, 2));
        // A hand-written line with a field evald does not read stays byte for byte.
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("{\"id\":\"3\",\"output\":\"a3\",\"note\":\"kept\"}\n");
        std::fs::write(&path, &text).unwrap();

        // Create refuses an existing file.
        let err = write(
            &path,
            &first,
            WriteMode::Create,
            false,
            Source::now("sql", "x"),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("--append"), "{err}");

        // The same question again (different id and answer) is a duplicate under --dedupe.
        let more = [
            item(Some("9"), "q1", "other answer", Some("e1")),
            item(Some("4"), "q4", "a4", None),
            item(Some("5"), "q4", "a5", None),
        ];
        let r = write(
            &path,
            &more,
            WriteMode::Append,
            true,
            Source::now("ui", "trace aa"),
        )
        .unwrap();
        assert_eq!((r.added, r.duplicates, r.total), (1, 2, 4));
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(
            after.starts_with(&text),
            "existing lines are kept as they were"
        );
        assert!(after.contains("\"note\":\"kept\""));

        let m = Manifest::read(&path).unwrap().unwrap();
        let items = crate::eval::load_dataset(&path).unwrap();
        assert_eq!(m.hash, dataset_hash(&items));
        assert_eq!(m.hash, r.hash);
        assert_eq!(
            m.entries.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(),
            ["1", "2", "3", "4"]
        );
        assert_eq!(
            m.sources
                .iter()
                .map(|s| (s.kind.as_str(), s.added))
                .collect::<Vec<_>>(),
            [("sql", 2), ("ui", 1)]
        );
        assert_eq!(stale(&path, &items).unwrap(), Some(false));

        // Replace starts over, and forgets the old sources.
        let r = write(
            &path,
            &first[..1],
            WriteMode::Replace,
            false,
            Source::now("sql", "y"),
        )
        .unwrap();
        assert_eq!(r.total, 1);
        assert_eq!(Manifest::read(&path).unwrap().unwrap().sources.len(), 1);
    }

    #[test]
    fn refresh_and_stale_follow_hand_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.jsonl");
        write(
            &path,
            &[item(Some("1"), "q", "a", None)],
            WriteMode::Create,
            false,
            Source::now("sql", "q"),
        )
        .unwrap();
        std::fs::write(
            &path,
            "{\"id\":\"1\",\"input\":\"q\",\"output\":\"edited\"}\n",
        )
        .unwrap();
        let items = crate::eval::load_dataset(&path).unwrap();
        assert_eq!(stale(&path, &items).unwrap(), Some(true));
        let (m, changed) = refresh(&path).unwrap();
        assert!(changed);
        assert_eq!(m.sources.len(), 1, "the recorded sources survive a refresh");
        assert_eq!(stale(&path, &items).unwrap(), Some(false));
        assert!(!refresh(&path).unwrap().1);
        let none = dir.path().join("other.jsonl");
        assert_eq!(stale(&none, &items).unwrap(), None);
    }
}
