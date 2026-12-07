//! `evald backup` and `evald restore`: the cold backup docs/OPERATIONS.md § Backup & restore
//! describes, as two commands that check what they copy (`ROADMAP-0.6-1.0.md` 5.10).
//!
//! **A backup** is a copy of the whole data directory (the WAL, the blocks, the blobs and every
//! redb file are one consistent unit) plus a manifest, `evald-backup.json`, that names each file
//! with its size and SHA-256. It is taken cold: the command holds every redb file of the store
//! locked while it copies, so it refuses a store a running evald holds, and no evald can start
//! on the store until the copy is done. A running store is backed up by a volume snapshot.
//! The manifest is written last, so a backup without one is incomplete.
//!
//! **A restore** checks the backup before it writes anything: every path the manifest names is a
//! file inside the backup (a backup from elsewhere is untrusted input: an absolute path or `..`
//! would read and write outside it), each is there with its size and checksum, no file is there
//! that it does not name, and this evald reads its on-disk format. It refuses a target that holds anything. It copies into a sibling
//! directory, then renames it into place, so a target is either the whole backup or untouched.
//! Then it opens the store, which runs recovery as `serve` would (the WAL replays), and reports
//! the spans and scores it holds: a restore that cannot be opened has failed.
//!
//! `ops/restore-drill.sh` drills both on every push: nothing acknowledged before the backup is
//! lost.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The manifest's file name, at the backup's root.
pub const MANIFEST: &str = "evald-backup.json";
/// What the manifest says it is.
pub const KIND: &str = "evald.backup/v1";

/// One file of a backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Relative to the data directory, with `/` separators.
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
}

/// `evald-backup.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub kind: String,
    /// The evald that took it.
    pub evald_version: String,
    /// The store's on-disk format, from its `FORMAT` marker (`None` for a store from before it).
    pub format: Option<u32>,
    pub created_unix_secs: u64,
    pub files: Vec<Entry>,
}

impl Manifest {
    pub fn bytes(&self) -> u64 {
        self.files.iter().map(|f| f.bytes).sum()
    }
}

/// What a restore found in the store it put back.
#[derive(Debug, Clone, Serialize)]
pub struct Restored {
    pub files: usize,
    pub bytes: u64,
    pub spans: u64,
    pub scores: u64,
    /// Rows of the metrics store's closed minutes (format 2); 0 for a format-1 store.
    pub metric_rows: u64,
}

/// Take a cold backup of `data_dir` into `to`, which must not exist or be empty.
pub fn backup(data_dir: &Path, to: &Path) -> anyhow::Result<Manifest> {
    use crate::store::format::{inspect, FormatState};
    let format = match inspect(data_dir)
        .map_err(|e| anyhow::anyhow!("reading {}: {e}", data_dir.display()))?
    {
        FormatState::Fresh => anyhow::bail!(
            "{} holds no evald store: nothing to back up",
            data_dir.display()
        ),
        FormatState::Legacy => None,
        FormatState::Marked(m) => Some(m.format),
    };
    ensure_empty(to, "--to")?;
    // Held until the copy is done: a running evald holds these, so this refuses it, and an
    // evald started meanwhile cannot open the store.
    let locks = lock_store(data_dir)?;

    let created = !to.exists();
    fs::create_dir_all(to)?;
    // A backup inside the store would become part of it, and of every backup after it.
    if fs::canonicalize(to)?.starts_with(fs::canonicalize(data_dir)?) {
        if created {
            let _ = fs::remove_dir(to);
        }
        anyhow::bail!(
            "--to {} is inside --data-dir {}: back up to a directory outside the store",
            to.display(),
            data_dir.display()
        );
    }
    let mut files = Vec::new();
    for rel in walk(data_dir)? {
        let dest = to.join(&rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        // A redb file is read through the handle that locks it: on Windows the lock is
        // mandatory, and a second handle could not read the file while it is held.
        let (bytes, sha256) = match locks.get(&rel) {
            Some(locked) => {
                let mut src = locked;
                src.seek(SeekFrom::Start(0))?;
                copy_hashed(src, &dest)?
            }
            None => copy_hashed(File::open(data_dir.join(&rel))?, &dest)?,
        };
        files.push(Entry {
            path: slash(&rel),
            bytes,
            sha256,
        });
    }
    let manifest = Manifest {
        kind: KIND.into(),
        evald_version: env!("CARGO_PKG_VERSION").into(),
        format,
        created_unix_secs: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        files,
    };
    // Last, and atomically: a backup with a manifest is a whole one.
    let tmp = to.join(format!("{MANIFEST}.tmp"));
    {
        let mut f = File::create(&tmp)?;
        f.write_all(serde_json::to_string_pretty(&manifest)?.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, to.join(MANIFEST))?;
    fsync_dir(to)?;
    Ok(manifest)
}

/// Check the backup at `from`, writing nothing: its manifest, every file it names (size and
/// checksum), no file it does not name, and an on-disk format this evald reads.
pub fn verify(from: &Path) -> anyhow::Result<Manifest> {
    let path = from.join(MANIFEST);
    let manifest: Manifest = serde_json::from_slice(&fs::read(&path).map_err(|e| {
        anyhow::anyhow!(
            "{} has no {MANIFEST} ({e}): not an evald backup, or one that did not finish",
            from.display()
        )
    })?)
    .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    anyhow::ensure!(
        manifest.kind == KIND,
        "{} is a {:?}, not an {KIND}",
        path.display(),
        manifest.kind
    );
    // Each path is joined to the backup and to the target: one that is absolute or climbs out
    // (`..`) would read and write outside them. Refused before anything is read.
    let mut named = std::collections::BTreeSet::new();
    let mut unsafe_paths = Vec::new();
    for f in &manifest.files {
        if !inside(&f.path) {
            unsafe_paths.push(format!("{:?}: not a path inside the backup", f.path));
        } else if f.path == MANIFEST || !named.insert(f.path.as_str()) {
            unsafe_paths.push(format!("{:?}: named twice", f.path));
        }
    }
    if !unsafe_paths.is_empty() {
        anyhow::bail!(
            "the manifest of the backup at {} names files outside it, so it is not restored:\n  {}",
            from.display(),
            unsafe_paths.join("\n  ")
        );
    }
    let mut problems = Vec::new();
    for f in &manifest.files {
        let p = from.join(&f.path);
        match hash_file(&p) {
            Ok((bytes, sha)) if bytes == f.bytes && sha == f.sha256 => {}
            Ok((bytes, _)) if bytes != f.bytes => problems.push(format!(
                "{}: {bytes} bytes, the manifest says {}",
                f.path, f.bytes
            )),
            Ok(_) => problems.push(format!("{}: its checksum does not match", f.path)),
            Err(e) => problems.push(format!("{}: {e}", f.path)),
        }
    }
    for rel in walk(from)? {
        let rel = slash(&rel);
        if rel != MANIFEST && !named.contains(rel.as_str()) {
            problems.push(format!("{rel}: not in the manifest"));
        }
    }
    if !problems.is_empty() {
        anyhow::bail!(
            "the backup at {} does not match its manifest, so it is not restored:\n  {}",
            from.display(),
            problems.join("\n  ")
        );
    }
    if let Some(format) = manifest.format {
        anyhow::ensure!(
            format <= crate::store::format::FORMAT_VERSION,
            "the backup is on-disk format {format}, written by evald {}; this evald reads \
             formats up to {}. Restore it with that evald or a newer one",
            manifest.evald_version,
            crate::store::format::FORMAT_VERSION
        );
    }
    Ok(manifest)
}

/// Restore the backup at `from` into `data_dir`, which must not exist or be empty, and open it.
pub async fn restore(from: &Path, data_dir: &Path) -> anyhow::Result<Restored> {
    let manifest = verify(from)?;
    ensure_empty(data_dir, "--data-dir")?;
    let parent = data_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let name = data_dir
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("--data-dir {} names no directory", data_dir.display()))?;
    let staging = parent.join(format!(
        ".{}.restoring-{}",
        name.to_string_lossy(),
        std::process::id()
    ));
    if staging.exists() {
        fs::remove_dir_all(&staging)?;
    }
    let copied = (|| -> anyhow::Result<()> {
        for f in &manifest.files {
            let dest = staging.join(&f.path);
            if let Some(dir) = dest.parent() {
                fs::create_dir_all(dir)?;
            }
            // Checked again as it is copied: the file is what the manifest says, now.
            let (_, sha) = copy_hashed(File::open(from.join(&f.path))?, &dest)?;
            anyhow::ensure!(sha == f.sha256, "{} changed while it was restored", f.path);
        }
        fsync_dir(&staging)?;
        if data_dir.exists() {
            fs::remove_dir(data_dir)?; // empty, as checked
        }
        fs::rename(&staging, data_dir)?;
        Ok(fsync_dir(parent)?)
    })();
    if let Err(e) = copied {
        let _ = fs::remove_dir_all(&staging);
        return Err(e);
    }

    // Open it as `serve` would: recovery runs, and a store that cannot be opened is not restored.
    let store = crate::Store::open(
        data_dir,
        crate::StoreConfig {
            compact_interval: None,
            ..crate::StoreConfig::default()
        },
    )
    .map_err(|e| {
        anyhow::anyhow!(
            "the restored store at {} does not open: {e}",
            data_dir.display()
        )
    })?;
    let count = |sql: &'static str| {
        let store = &store;
        async move {
            Ok::<u64, anyhow::Error>(
                crate::sql::query(store, sql, 1)
                    .await?
                    .rows
                    .first()
                    .and_then(|r| r.get("n"))
                    .and_then(|n| n.as_u64())
                    .unwrap_or(0),
            )
        }
    };
    let spans = count("SELECT count(*) AS n FROM spans").await?;
    let scores = count("SELECT count(*) AS n FROM scores").await?;
    let metric_rows = count("SELECT count(*) AS n FROM metrics").await?;
    Ok(Restored {
        files: manifest.files.len(),
        bytes: manifest.bytes(),
        spans,
        scores,
        metric_rows,
    })
}

/// `dir` must not exist, or be an empty directory.
fn ensure_empty(dir: &Path, flag: &str) -> anyhow::Result<()> {
    match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(anyhow::anyhow!("{flag} {}: {e}", dir.display())),
        Ok(mut entries) => {
            anyhow::ensure!(
                entries.next().is_none(),
                "{flag} {} is not empty: give a new directory, nothing is written over",
                dir.display()
            );
            Ok(())
        }
    }
}

/// An exclusive lock on every redb file at the store's top level, held while the guard lives,
/// by its path relative to the store. A running evald holds `index.redb` from before its first
/// WAL write (`Store::open` opens the index first).
fn lock_store(data_dir: &Path) -> anyhow::Result<BTreeMap<PathBuf, File>> {
    let mut held = BTreeMap::new();
    for entry in fs::read_dir(data_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "redb") {
            let f = File::open(&path)?;
            match f.try_lock() {
                Ok(()) => {
                    held.insert(PathBuf::from(entry.file_name()), f);
                }
                Err(fs::TryLockError::WouldBlock) => anyhow::bail!(
                    "a running evald holds the store at {} ({}): stop it for a cold backup, or \
                     snapshot its volume (docs/OPERATIONS.md § Backup & restore)",
                    data_dir.display(),
                    path.file_name().unwrap_or_default().to_string_lossy()
                ),
                Err(fs::TryLockError::Error(e)) => {
                    anyhow::bail!("could not lock {}: {e}", path.display())
                }
            }
        }
    }
    Ok(held)
}

/// Every file under `root`, relative and sorted. A crashed write's `*.tmp` is not part of the
/// store (it is swept on open), and a symlink is refused: a backup copies the store, not what a
/// link points at.
fn walk(root: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut dirs = vec![PathBuf::new()];
    while let Some(rel) = dirs.pop() {
        for entry in fs::read_dir(root.join(&rel))? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let child = rel.join(entry.file_name());
            if kind.is_symlink() {
                anyhow::bail!(
                    "{} is a symbolic link: a backup copies the store's own files",
                    root.join(&child).display()
                );
            } else if kind.is_dir() {
                dirs.push(child);
            } else if !child.to_string_lossy().ends_with(".tmp") {
                out.push(child);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Whether a manifest path names a file inside the backup: relative, and only plain names (no
/// root, drive prefix, `.` or `..`).
fn inside(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

fn slash(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Copy `src` to `to`, fsynced, returning its size and SHA-256.
fn copy_hashed(mut src: impl Read, to: &Path) -> io::Result<(u64, String)> {
    let mut dst = File::create(to)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut bytes = 0u64;
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        dst.write_all(&buf[..n])?;
        bytes += n as u64;
    }
    dst.sync_all()?;
    Ok((bytes, hex::encode(hasher.finalize())))
}

fn hash_file(path: &Path) -> io::Result<(u64, String)> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut bytes = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        bytes += n as u64;
    }
    Ok((bytes, hex::encode(hasher.finalize())))
}

#[cfg(unix)]
fn fsync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
fn fsync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_backup_walks_the_store_s_own_files_sorted_and_skips_a_crashed_write() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("blocks/2026/11/15/09")).unwrap();
        fs::write(dir.path().join("FORMAT"), b"1").unwrap();
        fs::write(dir.path().join("blocks/2026/11/15/09/a.parquet"), b"x").unwrap();
        fs::write(dir.path().join("blocks/2026/11/15/09/b.parquet.tmp"), b"x").unwrap();
        let files: Vec<String> = walk(dir.path()).unwrap().iter().map(|p| slash(p)).collect();
        assert_eq!(files, vec!["FORMAT", "blocks/2026/11/15/09/a.parquet"]);
    }

    #[test]
    fn a_manifest_path_must_name_a_file_inside_the_backup() {
        for ok in [
            "FORMAT",
            "wal/00000000000000000004.wal",
            "blocks/2026/11/15/09/a.parquet",
        ] {
            assert!(inside(ok), "{ok}");
        }
        for bad in ["", "/etc/passwd", "../x", "wal/../../x", "./FORMAT", "/"] {
            assert!(!inside(bad), "{bad}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_in_the_store_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("FORMAT"), b"1").unwrap();
        std::os::unix::fs::symlink("/etc/hostname", dir.path().join("elsewhere")).unwrap();
        let err = walk(dir.path()).unwrap_err().to_string();
        assert!(err.contains("is a symbolic link"), "{err}");
    }
}
