//! `evald export` (ROADMAP-0.6-1.0 §5.10): the cold tier as date-partitioned Parquet that a
//! warehouse reads, incrementally, with each span once across merges, beside a running evald.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Output;

use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};
use serde_json::Value;

use evald::{Store, StoreConfig};

const DAY: u64 = 86_400_000_000_000;
/// 2023-11-14 22:13:20 UTC: two days in the past, so the merge closes them.
const T0: u64 = 1_700_000_000_000_000_000;

fn open(dir: &Path) -> Store {
    Store::open(
        dir,
        StoreConfig {
            compact_interval: None,
            ..StoreConfig::default()
        },
    )
    .unwrap()
}

/// Spans `ids` starting at `start`, each a trace of its own.
fn spans(ids: std::ops::Range<u16>, start: u64) -> Vec<evald::model::NormalizedSpan> {
    let spans = ids
        .map(|i| {
            let id = i.to_be_bytes();
            Span {
                trace_id: [id.as_slice(); 8].concat(),
                span_id: [id.as_slice(); 4].concat(),
                name: "chat".into(),
                start_time_unix_nano: start + u64::from(i),
                end_time_unix_nano: start + u64::from(i) + 1_000,
                ..Default::default()
            }
        })
        .collect();
    evald::normalize::normalize_request(&ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans,
                ..Default::default()
            }],
            ..Default::default()
        }],
    })
}

/// Ingest and flush into blocks.
async fn flush(store: &Store, batch: Vec<evald::model::NormalizedSpan>) {
    store.ingest_batch(batch, &[]).await.unwrap();
    store.seal_now().await.unwrap();
    store.compact_now().await.unwrap();
}

async fn evald(args: Vec<String>) -> Output {
    tokio::task::spawn_blocking(move || {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_evald"));
        // No `EVALD_*` setting and no AWS credential from the test's own environment: a bucket
        // target must never reach a real one from here.
        for (k, _) in std::env::vars() {
            if k.starts_with("EVALD_") || k.starts_with("AWS_") {
                cmd.env_remove(k);
            }
        }
        cmd.args(args).output().unwrap()
    })
    .await
    .unwrap()
}

async fn export(data: &Path, to: &Path, grace: u64) -> Value {
    let out = evald(vec![
        "export".into(),
        "--data-dir".into(),
        data.display().to_string(),
        "--to".into(),
        format!("file://{}", to.display()),
        "--grace-secs".into(),
        grace.to_string(),
        "--json".into(),
    ])
    .await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// The export `serve --export-to` runs: in the process that holds the store, which reads the
/// store's index for what is committed.
fn export_in_process(store: &Store, data: &Path, to: &Path, grace: u64) -> Value {
    let committed = store.committed_block_paths().unwrap();
    let r = evald::export::export(
        data,
        &evald::export::Target::Dir(to.to_path_buf()),
        std::time::Duration::from_secs(grace),
        Some(&committed),
    )
    .unwrap();
    serde_json::to_value(r).unwrap()
}

/// A copy of `from` at `to`, files and directories.
fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), &dest).unwrap();
        }
    }
}

/// Every Parquet file under `dir`, by its path relative to `dir`.
fn parquet_under(dir: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "parquet") {
                out.insert(
                    path.strip_prefix(dir)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    out
}

/// Every Parquet file the target holds, by path under the target.
fn exported_files(to: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut dirs = vec![to.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for e in std::fs::read_dir(&dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                dirs.push(p);
            } else if p.extension().is_some_and(|x| x == "parquet") {
                out.push(p.strip_prefix(to).unwrap().to_path_buf());
            }
        }
    }
    out.sort();
    out
}

/// The spans the target holds: each file read as Parquet, with how many times each span is there.
fn exported_spans(to: &Path) -> (usize, BTreeSet<(String, String)>) {
    let mut rows = 0;
    let mut ids = BTreeSet::new();
    for f in exported_files(to) {
        for s in evald::store::cold::read_block(&to.join(f)).unwrap() {
            rows += 1;
            ids.insert((s.trace_id, s.span_id));
        }
    }
    (rows, ids)
}

#[tokio::test]
async fn the_cold_tier_lands_by_day_once_each_and_only_what_is_new() {
    let dir = tempfile::tempdir().unwrap();
    let (data, to) = (dir.path().join("data"), dir.path().join("archive"));
    {
        let store = open(&data);
        flush(&store, spans(0..20, T0)).await;
        flush(&store, spans(20..30, T0 + DAY)).await;
    }

    let r = export(&data, &to, 0).await;
    assert_eq!(r["exported_rows"], 30, "{r}");
    assert_eq!(r["total_rows"], 30);
    let days: BTreeSet<String> = exported_files(&to)
        .iter()
        .map(|p| {
            p.components()
                .nth(1)
                .unwrap()
                .as_os_str()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(
        days,
        BTreeSet::from(["dt=2023-11-14".into(), "dt=2023-11-15".into()]),
        "Hive partitions by the UTC day the spans started"
    );
    let (rows, ids) = exported_spans(&to);
    assert_eq!((rows, ids.len()), (30, 30));
    assert!(to.join("_evald_export.json").exists());

    // Read as a warehouse reads it: one table over `spans/`, partitioned by `dt`.
    let ctx = datafusion::prelude::SessionContext::new();
    ctx.register_parquet(
        "spans",
        to.join("spans").display().to_string(),
        datafusion::prelude::ParquetReadOptions::default().table_partition_cols(vec![(
            "dt".to_string(),
            datafusion::arrow::datatypes::DataType::Utf8,
        )]),
    )
    .await
    .unwrap();
    let batches = ctx
        .sql("SELECT dt, count(*) AS n FROM spans GROUP BY dt ORDER BY dt")
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    let text = datafusion::arrow::util::pretty::pretty_format_batches(&batches)
        .unwrap()
        .to_string();
    assert!(text.contains("| 2023-11-14 | 20 |"), "{text}");
    assert!(text.contains("| 2023-11-15 | 10 |"), "{text}");

    // Nothing new, nothing written.
    let r = export(&data, &to, 0).await;
    assert_eq!(
        (r["exported"].as_u64(), r["total_rows"].as_u64()),
        (Some(0), Some(30))
    );

    // Late spans for the first day: only their block is exported.
    {
        let store = open(&data);
        flush(&store, spans(30..35, T0 + 5)).await;
    }
    let r = export(&data, &to, 0).await;
    assert_eq!(
        (r["exported"].as_u64(), r["exported_rows"].as_u64()),
        (Some(1), Some(5))
    );
    assert_eq!(r["total_rows"], 35);
}

#[tokio::test]
async fn a_merge_replaces_its_inputs_in_the_target_so_no_span_is_there_twice() {
    let dir = tempfile::tempdir().unwrap();
    let (data, to) = (dir.path().join("data"), dir.path().join("archive"));
    let store = open(&data);
    // Three flushes into one hour, then exported: three blocks.
    flush(&store, spans(0..10, T0)).await;
    flush(&store, spans(10..20, T0 + 1_000_000)).await;
    flush(&store, spans(20..30, T0 + 2_000_000)).await;
    let r = export(&data, &to, 0).await;
    assert_eq!(
        (r["total_blocks"].as_u64(), r["total_rows"].as_u64()),
        (Some(3), Some(30))
    );
    let before = exported_files(&to);

    // The store merges them (its day is closed, so into a day block), and keeps the inputs for
    // its grace. `evald export`, beside it, cannot read its index, so it waits until the inputs
    // have left the store: only a committed merge's inputs ever do.
    let merged = store
        .merge_now(evald::store::MergeScope::Full, false)
        .await
        .unwrap();
    assert!(merged.merges >= 1, "{merged:?}");
    let cli = dir.path().join("archive-cli");
    copy_tree(&to, &cli);
    let r = export(&data, &cli, 0).await;
    assert_eq!(
        (
            r["exported"].as_u64(),
            r["retired"].as_u64(),
            r["uncommitted"].as_u64()
        ),
        (Some(0), Some(0), Some(1)),
        "{r}"
    );
    assert_eq!(exported_spans(&cli).0, 30);

    // `serve --export-to` reads the index: it ships the merge at once and retires the inputs.
    // They are out of the index while they wait out the merge's grace: replaced, not uncommitted.
    let r = export_in_process(&store, &data, &to, 0);
    assert_eq!(r["retired"], 3, "{r}");
    assert_eq!(r["uncommitted"], 0, "{r}");
    assert_eq!(r["total_rows"], 30);
    let after = exported_files(&to);
    assert!(
        before.iter().all(|f| !after.contains(f)),
        "the inputs are gone: {before:?} / {after:?}"
    );
    let (rows, ids) = exported_spans(&to);
    assert_eq!((rows, ids.len()), (30, 30), "each span once");

    // And the inputs, still in the store for the merge's grace, are not exported again.
    let r = export_in_process(&store, &data, &to, 0);
    assert_eq!(r["exported"], 0, "{r}");
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(to.join("_evald_export.json")).unwrap()).unwrap();
    let retired: Vec<String> = manifest["retired"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r.as_str().unwrap().to_string())
        .collect();
    assert_eq!(retired.len(), 3);

    // Even on a run whose grace leaves out the merged block, the inputs it replaced stay
    // retired: here they are two hours old and the merge is new.
    let two_hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
    for rel in &retired {
        std::fs::File::options()
            .write(true)
            .open(data.join(rel))
            .unwrap()
            .set_modified(two_hours_ago)
            .unwrap();
    }
    let r = export_in_process(&store, &data, &to, 3600);
    assert_eq!(
        r["exported"], 0,
        "the retired inputs are not exported again: {r}"
    );
    assert_eq!(exported_spans(&to).0, 30);

    // Once the grace is over the store unlinks the inputs, and `evald export` ships the merge
    // and retires them too.
    store
        .sweep_unindexed(std::time::Duration::ZERO)
        .await
        .unwrap();
    let r = export(&data, &cli, 0).await;
    assert_eq!(
        (
            r["exported"].as_u64(),
            r["retired"].as_u64(),
            r["uncommitted"].as_u64()
        ),
        (Some(1), Some(3), Some(0)),
        "{r}"
    );
    let (rows, ids) = exported_spans(&cli);
    assert_eq!((rows, ids.len()), (30, 30), "each span once");
    drop(store);
}

#[tokio::test]
async fn a_merge_before_the_first_export_ships_the_merge_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (data, to) = (dir.path().join("data"), dir.path().join("archive"));
    let store = open(&data);
    flush(&store, spans(0..10, T0)).await;
    flush(&store, spans(10..20, T0 + 1_000_000)).await;
    store
        .merge_now(evald::store::MergeScope::Full, false)
        .await
        .unwrap();
    // The inputs are still in the store, within the merge's grace. `serve --export-to` knows
    // the merge is committed: it ships the merge alone, and the inputs not once.
    let r = export_in_process(&store, &data, &to, 0);
    assert_eq!(
        (
            r["exported"].as_u64(),
            r["retired"].as_u64(),
            r["total_rows"].as_u64(),
            r["uncommitted"].as_u64()
        ),
        (Some(1), Some(0), Some(20), Some(0)),
        "{r}"
    );
    assert_eq!(exported_files(&to).len(), 1);

    // `evald export` cannot tell yet, so it ships the inputs and waits for the merge; once
    // their grace is over it ships the merge and retires them.
    let cli = dir.path().join("archive-cli");
    let r = export(&data, &cli, 0).await;
    assert_eq!(
        (r["exported"].as_u64(), r["uncommitted"].as_u64()),
        (Some(2), Some(1)),
        "{r}"
    );
    store
        .sweep_unindexed(std::time::Duration::ZERO)
        .await
        .unwrap();
    let r = export(&data, &cli, 0).await;
    assert_eq!(
        (
            r["exported"].as_u64(),
            r["retired"].as_u64(),
            r["total_rows"].as_u64()
        ),
        (Some(1), Some(2), Some(20)),
        "{r}"
    );
    assert_eq!(exported_files(&cli).len(), 1);
    drop(store);
}

/// A merge renamed into place but never committed to the index (a crash between the two, or a
/// failed commit) is not the store's: it never reads it, and removes it. An export that shipped
/// it would retire the blocks it replaced, and a later merge of a different set would bring the
/// same spans back under another name: twice in the target, for good.
#[tokio::test]
async fn a_merge_the_index_never_committed_is_never_exported() {
    let dir = tempfile::tempdir().unwrap();
    let (data, to) = (dir.path().join("data"), dir.path().join("archive"));
    {
        let store = open(&data);
        flush(&store, spans(0..10, T0)).await;
        flush(&store, spans(10..20, T0 + 1_000_000)).await;
        flush(&store, spans(20..30, T0 + 2_000_000)).await;
    }
    // The crash's state: the merge's output on disk, the index still naming its inputs. Made by
    // merging a copy of the store, whose output is byte for byte the one this store would write.
    let twin = dir.path().join("twin");
    copy_tree(&data, &twin);
    {
        let twin_store = open(&twin);
        twin_store
            .merge_now(evald::store::MergeScope::Full, false)
            .await
            .unwrap();
    }
    let orphans: Vec<String> = parquet_under(&twin)
        .difference(&parquet_under(&data))
        .cloned()
        .collect();
    assert_eq!(orphans.len(), 1, "{orphans:?}");
    let orphan = &orphans[0];
    let plant = |at: &Path| std::fs::copy(twin.join(orphan), at.join(orphan)).unwrap();
    plant(&data);

    // `evald export` with the store stopped (as after the crash): the blocks the orphan would
    // have replaced are still on disk, so it waits, and ships them instead.
    let r = export(&data, &to, 0).await;
    assert_eq!(
        (
            r["exported"].as_u64(),
            r["uncommitted"].as_u64(),
            r["retired"].as_u64()
        ),
        (Some(3), Some(1), Some(0)),
        "{r}"
    );
    assert!(!exported_files(&to)
        .iter()
        .any(|f| f.file_name() == std::path::Path::new(orphan).file_name()));

    // The store, started again, removes the orphan when it opens. One that appears while it
    // runs (a commit that failed) is not in its index: `serve --export-to` does not ship it.
    let store = open(&data);
    assert!(!data.join(orphan).exists(), "swept when the store opened");
    plant(&data);
    let r = export_in_process(&store, &data, &to, 0);
    assert_eq!(
        (r["exported"].as_u64(), r["uncommitted"].as_u64()),
        (Some(0), Some(1)),
        "{r}"
    );

    // A later merge of a different set (the same blocks and a fourth), committed while the orphan
    // is still on disk. Once the merge's grace is over the store unlinks its inputs, and here it
    // has done so before removing the orphan: every block the orphan replaced is gone, as is every
    // block the committed merge replaced. The two claim the same blocks, and `evald export`
    // cannot tell which one the index holds, so both wait.
    flush(&store, spans(30..40, T0 + 3_000_000)).await;
    let inputs: Vec<String> = parquet_under(&data)
        .into_iter()
        .filter(|p| p != orphan)
        .collect();
    assert_eq!(inputs.len(), 4, "{inputs:?}");
    store
        .merge_now(evald::store::MergeScope::Full, false)
        .await
        .unwrap();
    for rel in &inputs {
        std::fs::remove_file(data.join(rel)).unwrap();
    }
    assert!(data.join(orphan).exists());
    let r = export(&data, &to, 0).await;
    assert_eq!(
        (
            r["exported"].as_u64(),
            r["uncommitted"].as_u64(),
            r["retired"].as_u64()
        ),
        (Some(0), Some(2), Some(0)),
        "{r}"
    );
    assert_eq!(exported_spans(&to).0, 30);

    // The store removes the orphan, and the committed merge alone claims those blocks: shipped,
    // and every block it replaced retired. Each span is in the target once. Had the orphan
    // shipped, its 30 spans would be there beside the merge's 40.
    store
        .sweep_unindexed(std::time::Duration::ZERO)
        .await
        .unwrap();
    assert!(!data.join(orphan).exists());
    let r = export(&data, &to, 0).await;
    assert_eq!(
        (r["exported"].as_u64(), r["retired"].as_u64()),
        (Some(1), Some(3)),
        "{r}"
    );
    let (rows, ids) = exported_spans(&to);
    assert_eq!((rows, ids.len()), (40, 40), "each span once");
    drop(store);
}

#[tokio::test]
async fn a_block_younger_than_the_grace_waits_and_what_export_refuses() {
    let dir = tempfile::tempdir().unwrap();
    let (data, to) = (dir.path().join("data"), dir.path().join("archive"));
    {
        let store = open(&data);
        flush(&store, spans(0..5, T0)).await;
    }
    let r = export(&data, &to, 3600).await;
    assert_eq!(
        (r["exported"].as_u64(), r["too_new"].as_u64()),
        (Some(0), Some(1))
    );

    let refuse = |to: String| {
        let data = data.clone();
        async move {
            let out = evald(vec![
                "export".into(),
                "--data-dir".into(),
                data.display().to_string(),
                "--to".into(),
                to,
            ])
            .await;
            assert!(!out.status.success());
            String::from_utf8_lossy(&out.stderr).into_owned()
        }
    };
    let s3 = refuse("s3://bucket/evald".into()).await;
    if cfg!(feature = "objstore") {
        // The build has the client (tests/export_objstore.rs); with no credentials in the
        // environment, the run names what it needs before it sends anything.
        assert!(s3.contains("is not set"), "{s3}");
    } else {
        assert!(s3.contains("`objstore` feature"), "{s3}");
    }
    assert!(refuse("file://relative/path".into())
        .await
        .contains("absolute path"));
    // A directory that holds something else: not written over.
    let busy = dir.path().join("busy");
    std::fs::create_dir_all(&busy).unwrap();
    std::fs::write(busy.join("notes.txt"), b"x").unwrap();
    assert!(refuse(format!("file://{}", busy.display()))
        .await
        .contains("holds files and no _evald_export.json"));

    // A manifest that lists a block outside the target (edited, or not export's): export
    // deletes a merge's inputs at the path it gives, so it is refused and nothing is touched.
    let edited = dir.path().join("edited");
    assert_eq!(
        export(&data, &edited, 0).await["exported"].as_u64(),
        Some(1)
    );
    let victim = dir.path().join("victim");
    std::fs::write(&victim, b"not the export's").unwrap();
    let manifest_path = edited.join("_evald_export.json");
    let mut m: Value = serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
    for e in m["blocks"].as_object_mut().unwrap().values_mut() {
        e["path"] = Value::String("../victim".into());
    }
    std::fs::write(&manifest_path, m.to_string()).unwrap();
    let err = refuse(format!("file://{}", edited.display())).await;
    assert!(err.contains("not where evald export puts it"), "{err}");
    assert_eq!(std::fs::read(&victim).unwrap(), b"not the export's");

    // An export inside the store would be read back as its blocks.
    let inside = data.join("blocks").join("export");
    let err = refuse(format!("file://{}", inside.display())).await;
    assert!(err.contains("is inside --data-dir"), "{err}");
    assert!(!inside.exists(), "nothing left in the store");
}

/// Every `.parquet` under the store's `blocks/`, by its path relative to the store.
fn store_blocks(data: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut dirs = vec![data.join("blocks")];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "parquet") {
                let rel = path.strip_prefix(data).unwrap().to_string_lossy();
                out.push(rel.replace('\\', "/"));
            }
        }
    }
    out.sort();
    out
}

/// A merge of a merge retires every block it replaced, though no export saw the intermediate
/// merge: the store's merged blocks carry their ancestry.
#[tokio::test]
async fn a_merge_of_a_merge_retires_every_block_it_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let (data, to) = (dir.path().join("data"), dir.path().join("archive"));
    let store = open(&data);
    flush(&store, spans(0..10, T0)).await;
    flush(&store, spans(10..20, T0 + 1_000_000)).await;
    flush(&store, spans(20..30, T0 + 2_000_000)).await;
    let inputs = store_blocks(&data);
    assert_eq!(inputs.len(), 3);
    assert_eq!(export(&data, &to, 0).await["total_blocks"], 3);

    // A+B+C → M, then a late block D, then M+D → N, with no export between.
    store
        .merge_now(evald::store::MergeScope::Full, false)
        .await
        .unwrap();
    let after_first: BTreeSet<String> = store_blocks(&data).into_iter().collect();
    flush(&store, spans(30..40, T0 + 3_000_000)).await;
    store
        .merge_now(evald::store::MergeScope::Full, false)
        .await
        .unwrap();
    // N: the merged block with the highest seqno, written by the second merge.
    let n = store_blocks(&data)
        .into_iter()
        .filter(|rel| !after_first.contains(rel))
        .filter_map(|rel| {
            let (prov, _) = evald::store::cold::read_provenance(&data.join(&rel)).ok()?;
            (prov.kind == evald::store::cold::BlockKind::Merged).then_some((
                prov.seqno_hi,
                rel,
                prov,
            ))
        })
        .max_by_key(|(hi, _, _)| *hi)
        .unwrap();
    let (_, n_rel, n_prov) = n;
    for input in &inputs {
        assert!(
            n_prov.merged_from.contains(input),
            "N names {input}: {n_prov:?}"
        );
    }

    // Past the store's grace, M and every input are gone: only N tells the export what
    // it replaced.
    for rel in store_blocks(&data) {
        if rel != n_rel {
            std::fs::remove_file(data.join(&rel)).unwrap();
        }
    }
    let r = export(&data, &to, 0).await;
    assert_eq!(r["retired"], 3, "A, B and C leave the target: {r}");
    assert_eq!(
        (r["total_blocks"].as_u64(), r["total_rows"].as_u64()),
        (Some(1), Some(40)),
        "{r}"
    );
    let (rows, ids) = exported_spans(&to);
    assert_eq!((rows, ids.len()), (40, 40), "each span once");
    drop(store);
}

/// One run at a time on a target; a target with no manifest holds nothing; deletes a run owed
/// are made by the next; and nothing is written or deleted through a symbolic link.
#[tokio::test]
async fn a_target_is_the_export_s_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (data, to) = (dir.path().join("data"), dir.path().join("archive"));
    {
        let store = open(&data);
        flush(&store, spans(0..5, T0)).await;
    }
    let run = |to: PathBuf| {
        let data = data.clone();
        async move {
            evald(vec![
                "export".into(),
                "--data-dir".into(),
                data.display().to_string(),
                "--to".into(),
                format!("file://{}", to.display()),
                "--grace-secs".into(),
                "0".into(),
            ])
            .await
        }
    };
    assert_eq!(export(&data, &to, 0).await["exported"], 1);

    // Another run holds the target.
    let held = std::fs::File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(to.join("_evald_export.lock"))
        .unwrap();
    held.try_lock().unwrap();
    let out = run(to.clone()).await;
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("another evald export is writing to"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    drop(held);
    assert!(run(to.clone()).await.status.success());

    // A directory with no manifest, even one that looks like an export's, is not written to.
    let squat = dir.path().join("squat");
    let foreign = squat.join("spans/dt=2023-11-14/foreign.parquet");
    std::fs::create_dir_all(foreign.parent().unwrap()).unwrap();
    std::fs::write(&foreign, b"not the export's").unwrap();
    let out = run(squat.clone()).await;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("holds files and no _evald_export.json"));
    assert_eq!(std::fs::read(&foreign).unwrap(), b"not the export's");

    // A delete a run committed and did not make is made by the next run.
    let stale = to.join("spans/dt=2023-11-14/stale.parquet");
    std::fs::write(&stale, b"replaced by a merge").unwrap();
    let manifest_path = to.join("_evald_export.json");
    let edit = |f: &dyn Fn(&mut Value)| {
        let mut m: Value = serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
        f(&mut m);
        std::fs::write(&manifest_path, m.to_string()).unwrap();
    };
    edit(&|m| m["pending_deletes"] = serde_json::json!(["spans/dt=2023-11-14/stale.parquet"]));
    assert!(run(to.clone()).await.status.success());
    assert!(!stale.exists(), "the owed delete is made");
    let m: Value = serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
    assert_eq!(m["pending_deletes"], serde_json::json!([]));
    // One outside the target is not a delete export owes.
    let victim = dir.path().join("victim");
    std::fs::write(&victim, b"not the export's").unwrap();
    edit(&|m| m["pending_deletes"] = serde_json::json!(["../victim"]));
    let out = run(to.clone()).await;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not a path evald export writes"));
    assert_eq!(std::fs::read(&victim).unwrap(), b"not the export's");
    edit(&|m| m["pending_deletes"] = serde_json::json!([]));

    // `spans/` linked elsewhere: a new block is not written through it.
    #[cfg(unix)]
    {
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::rename(to.join("spans"), dir.path().join("spans-moved")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, to.join("spans")).unwrap();
        {
            let store = open(&data);
            flush(&store, spans(5..8, T0 + DAY)).await;
        }
        let out = run(to.clone()).await;
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("is a symbolic link"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            std::fs::read_dir(&elsewhere).unwrap().count(),
            0,
            "nothing written there"
        );
    }
}

/// A gauge from one vLLM server in each of `minutes` (unix minutes), each closed into its block.
fn metric_minutes(data: &Path, minutes: &[u64]) -> evald::mstore::MetricsStore {
    use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
    use opentelemetry_proto::tonic::common::v1::{any_value, AnyValue, KeyValue};
    use opentelemetry_proto::tonic::metrics::v1::{
        metric, number_data_point, Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics,
    };
    use opentelemetry_proto::tonic::resource::v1::Resource;
    const M: u64 = 60_000_000_000;
    const S: u64 = 1_000_000_000;
    let ms = evald::mstore::MetricsStore::open(
        data,
        evald::mstore::MetricsConfig {
            retention: None,
            ..evald::mstore::MetricsConfig::default()
        },
    )
    .unwrap();
    for &m in minutes {
        let at = m * M + 10 * S;
        let request = ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                resource: Some(Resource {
                    attributes: vec![KeyValue {
                        key: "service.name".into(),
                        value: Some(AnyValue {
                            value: Some(any_value::Value::StringValue("vllm".into())),
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                scope_metrics: vec![ScopeMetrics {
                    metrics: vec![Metric {
                        name: "vllm:num_requests_running".into(),
                        data: Some(metric::Data::Gauge(Gauge {
                            data_points: vec![NumberDataPoint {
                                time_unix_nano: at,
                                value: Some(number_data_point::Value::AsDouble(m as f64)),
                                ..Default::default()
                            }],
                        })),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        let r = ms.ingest(&request, at + S);
        assert_eq!(r.rejected(), 0, "{r:?}");
        ms.close_due((m + 1) * M + 15 * S).unwrap();
    }
    ms
}

#[tokio::test]
async fn the_metrics_store_s_blocks_land_by_day_and_a_merge_replaces_them_in_the_target() {
    let dir = tempfile::tempdir().unwrap();
    let (data, to) = (dir.path().join("data"), dir.path().join("archive"));
    let store = open(&data);
    flush(&store, spans(0..5, T0)).await;
    // 2023-11-14 22:13, 22:14 and 22:15: three minutes of hour 22, each its own block.
    let minute = T0 / 60_000_000_000;
    let ms = metric_minutes(&data, &[minute, minute + 1, minute + 2]);

    let r = export(&data, &to, 0).await;
    assert_eq!(
        (r["total_blocks"].as_u64(), r["total_rows"].as_u64()),
        (Some(1), Some(5)),
        "the spans' counts are the spans' alone: {r}"
    );
    assert_eq!(
        (
            r["metrics"]["exported"].as_u64(),
            r["metrics"]["total_rows"].as_u64()
        ),
        (Some(3), Some(3)),
        "{r}"
    );
    let metric_files = |to: &Path| -> Vec<PathBuf> {
        exported_files(to)
            .into_iter()
            .filter(|p| p.starts_with("metrics"))
            .collect()
    };
    let minutes: Vec<PathBuf> = (0..3)
        .map(|i| PathBuf::from(format!("metrics/dt=2023-11-14/m-{}.parquet", minute + i)))
        .collect();
    assert_eq!(metric_files(&to), minutes);

    // Hour 22 can gain no more minutes at 23:00:15: it merges, and keeps its inputs for the
    // grace. The next export ships the hour block and retires the minutes from the target.
    let hour_closed = (minute / 60 + 1) * 60 * 60_000_000_000 + 15_000_000_000;
    let m = ms.maintain(hour_closed).unwrap();
    assert_eq!((m.merged.merges, m.merged.blocks_in), (1, 3), "{m:?}");
    let r = export(&data, &to, 0).await;
    assert_eq!(
        (
            r["metrics"]["exported"].as_u64(),
            r["metrics"]["retired"].as_u64(),
            r["metrics"]["total_blocks"].as_u64(),
            r["metrics"]["total_rows"].as_u64(),
        ),
        (Some(1), Some(3), Some(1), Some(3)),
        "{r}"
    );
    assert_eq!(r["exported"], 0, "no span block changed: {r}");
    let hour_block = PathBuf::from(format!("metrics/dt=2023-11-14/h-{}.parquet", minute / 60));
    assert_eq!(metric_files(&to), std::slice::from_ref(&hour_block));
    let rows = evald::mstore::merge::read_footer(&to.join(&hour_block))
        .unwrap()
        .rows;
    assert_eq!(rows, 3, "each minute's row once");

    // The minutes, still in the store for the merge's grace, are not exported again.
    let r = export(&data, &to, 0).await;
    assert_eq!(r["metrics"]["exported"], 0, "{r}");
    assert_eq!(metric_files(&to), [hour_block]);
    drop(store);
}

#[tokio::test]
async fn a_minute_shipped_before_its_hour_merged_is_retired_when_the_day_lands() {
    let dir = tempfile::tempdir().unwrap();
    let (data, to) = (dir.path().join("data"), dir.path().join("archive"));
    let store = open(&data);
    // 22:13 and 22:14 in hour 22, 23:05 in hour 23 of 2023-11-14: shipped as minute blocks.
    let minute = T0 / 60_000_000_000;
    let ms = metric_minutes(&data, &[minute, minute + 1, minute + 52]);
    let r = export(&data, &to, 0).await;
    assert_eq!(r["metrics"]["total_blocks"], 3, "{r}");

    // Hour 22 merges, and its minutes go after the grace, with no export in between: the
    // target never sees the hour block.
    const M: u64 = 60_000_000_000;
    let hour_end = (minute / 60 + 1) * 60;
    let m = ms.maintain(hour_end * M + 15_000_000_000).unwrap();
    assert_eq!(m.merged.merges, 1);
    let removed = evald::mstore::merge::remove_replaced(
        &data.join("metrics"),
        std::time::Duration::ZERO,
        std::time::SystemTime::now() + std::time::Duration::from_secs(1),
        m.frozen_before,
    )
    .unwrap();
    assert_eq!(removed.blocks, 2);

    // The day ends: its block replaces the hour block and 23:05, and names the hour's minutes
    // too. Both go after the grace, again before any export: the day block's own list is all
    // the export has. It ships the day block and retires all three minutes it had shipped.
    let day_end = (minute / 1440 + 1) * 1440;
    let d = ms.maintain(day_end * M + 15_000_000_000).unwrap();
    assert_eq!(d.merged.merges, 1, "{d:?}");
    let removed = evald::mstore::merge::remove_replaced(
        &data.join("metrics"),
        std::time::Duration::ZERO,
        std::time::SystemTime::now() + std::time::Duration::from_secs(1),
        d.frozen_before,
    )
    .unwrap();
    assert_eq!((removed.blocks, removed.live), (2, 1));
    let r = export(&data, &to, 0).await;
    assert_eq!(
        (
            r["metrics"]["retired"].as_u64(),
            r["metrics"]["total_blocks"].as_u64(),
            r["metrics"]["total_rows"].as_u64()
        ),
        (Some(3), Some(1), Some(3)),
        "{r}"
    );
    drop(store);
}
