//! Saved SQL queries (ROADMAP-0.6-1.0 §5.11): `<data_dir>/queries/<name>.sql`, plain text a
//! reviewer can read and git can diff.
//!
//! One path for every surface: `evald query --save` and `--saved`, `evald queries`, and the
//! console's SQL view through `GET`, `PUT` and `DELETE /v1/queries`. A query is saved only if
//! it is read-only ([`crate::sql::ensure_read_only`]), the same gate `POST /v1/sql` applies, so
//! a saved query is one the SQL surface would run. The files live beside the store, not in it:
//! listing, saving and deleting need no lock on it, and `evald backup` copies them with the rest
//! of the data directory.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::Serialize;

/// The directory under the data directory.
pub const DIR: &str = "queries";
/// The largest query a file holds.
pub const MAX_BYTES: usize = 64 * 1024;

/// One saved query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Saved {
    pub name: String,
    pub sql: String,
    /// When the file was last written, in unix milliseconds.
    pub modified_unix_ms: u64,
}

/// Where the query `name` lives: `<data_dir>/queries/<name>.sql`. A name is letters, digits,
/// `.`, `_` and `-`, not starting with a dot, so the file stays in that directory; one trailing
/// `.sql` is dropped, once (`report` and `report.sql` are one query, `report.sql.sql` another).
pub fn path(data_dir: &Path, name: &str) -> anyhow::Result<PathBuf> {
    let name = name.trim();
    let name = name.strip_suffix(".sql").unwrap_or(name);
    anyhow::ensure!(
        crate::dataset::is_plain_name(name),
        "a query name is letters, digits, '.', '_' or '-' (not starting with '.'), not {name:?}"
    );
    Ok(data_dir.join(DIR).join(format!("{name}.sql")))
}

/// The name that [`path`] maps back to `path`: its stem, or its whole file name when the stem
/// itself ends in `.sql` (`report.sql.sql`), since one `.sql` is dropped from a name.
pub fn name_of(path: &Path) -> String {
    let file = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    match file.strip_suffix(".sql") {
        Some(stem) if !stem.ends_with(".sql") => stem.to_string(),
        _ => file.to_string(),
    }
}

fn read(path: &Path, name: &str) -> anyhow::Result<Saved> {
    let sql = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;
    let modified_unix_ms = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    Ok(Saved {
        name: name.to_string(),
        sql,
        modified_unix_ms,
    })
}

/// Every saved query, by a name that leads back to its file: open or delete one by the name
/// listed, and it is that file. A file whose name is not a query name is left out.
pub fn list(data_dir: &Path) -> anyhow::Result<Vec<Saved>> {
    let dir = data_dir.join(DIR);
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(anyhow::anyhow!("reading {}: {e}", dir.display())),
    };
    let mut out = Vec::new();
    for entry in entries {
        let p = entry?.path();
        if !p.extension().is_some_and(|e| e == "sql") {
            continue;
        }
        let name = name_of(&p);
        if path(data_dir, &name).ok().as_deref() == Some(p.as_path()) && p.is_file() {
            out.push(read(&p, &name)?);
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// The saved query `name`, if there is one.
pub fn get(data_dir: &Path, name: &str) -> anyhow::Result<Option<Saved>> {
    let p = path(data_dir, name)?;
    if !p.is_file() {
        return Ok(None);
    }
    read(&p, &name_of(&p)).map(Some)
}

/// Save `sql` as `name`, replacing a query of that name. Refused unless it is one read-only
/// statement whose file (the text, ending in one newline) is at most [`MAX_BYTES`], so what is
/// read back can be saved again. The file is written whole or not at all. Returns the name it
/// is saved under (as [`list`] names it) and whether that name is new.
pub fn save(data_dir: &Path, name: &str, sql: &str) -> anyhow::Result<(String, bool)> {
    let p = path(data_dir, name)?;
    anyhow::ensure!(!sql.trim().is_empty(), "the query is empty");
    let mut text = sql.trim_end().to_string();
    text.push('\n');
    anyhow::ensure!(
        text.len() <= MAX_BYTES,
        "the query is {} bytes; a saved query is at most {MAX_BYTES}",
        text.len()
    );
    crate::sql::ensure_read_only(sql)?;
    let dir = data_dir.join(DIR);
    std::fs::create_dir_all(&dir)
        .map_err(|e| anyhow::anyhow!("creating {}: {e}", dir.display()))?;
    let created = !p.exists();
    // Through a temporary file of its own (two saves of one name at once each write theirs),
    // created exclusively, the way a dataset is written.
    crate::dataset::version::write_atomic(&p, text.as_bytes())?;
    Ok((name_of(&p), created))
}

/// Delete the saved query `name`. `false` when there was none.
pub fn remove(data_dir: &Path, name: &str) -> anyhow::Result<bool> {
    let p = path(data_dir, name)?;
    match std::fs::remove_file(&p) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(anyhow::anyhow!("deleting {}: {e}", p.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_query_is_saved_listed_read_replaced_and_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        assert!(list(d).unwrap().is_empty());
        assert!(
            save(
                d,
                "by-model",
                "SELECT model, COUNT(*) FROM spans GROUP BY model"
            )
            .unwrap()
            .1
        );
        assert_eq!(
            save(d, "errors.sql", "SELECT * FROM spans WHERE status_code = 2").unwrap(),
            ("errors".to_string(), true)
        );
        let names: Vec<String> = list(d).unwrap().into_iter().map(|q| q.name).collect();
        assert_eq!(names, ["by-model", "errors"]);
        assert_eq!(
            std::fs::read_to_string(d.join("queries/errors.sql")).unwrap(),
            "SELECT * FROM spans WHERE status_code = 2\n"
        );
        // Saving again under a name replaces it.
        assert!(!save(d, "errors", "SELECT 1").unwrap().1);
        assert_eq!(get(d, "errors").unwrap().unwrap().sql, "SELECT 1\n");
        assert!(remove(d, "errors").unwrap());
        assert!(!remove(d, "errors").unwrap());
        assert!(get(d, "errors").unwrap().is_none());
    }

    /// One `.sql` is dropped from a name, once: `report.sql.sql` is a query of its own, listed
    /// under that whole name, and opening or deleting it by that name reaches it, not `report`.
    #[test]
    fn a_listed_name_leads_back_to_its_own_file() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        assert_eq!(save(d, "report", "SELECT 1").unwrap().0, "report");
        assert_eq!(
            save(d, "report.sql.sql", "SELECT 2").unwrap().0,
            "report.sql.sql"
        );
        assert!(d.join("queries/report.sql").is_file());
        assert!(d.join("queries/report.sql.sql").is_file());
        let listed: Vec<(String, String)> = list(d)
            .unwrap()
            .into_iter()
            .map(|q| (q.name, q.sql))
            .collect();
        assert_eq!(
            listed,
            [
                ("report".to_string(), "SELECT 1\n".to_string()),
                ("report.sql.sql".to_string(), "SELECT 2\n".to_string())
            ]
        );
        for (name, sql) in &listed {
            assert_eq!(&get(d, name).unwrap().unwrap().sql, sql, "{name}");
        }
        assert!(remove(d, "report.sql.sql").unwrap());
        assert_eq!(get(d, "report").unwrap().unwrap().sql, "SELECT 1\n");
        assert!(get(d, "report.sql.sql").unwrap().is_none());
    }

    #[test]
    fn saves_of_one_name_at_once_each_land_whole() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_path_buf();
        let sqls: Vec<String> = (0..16)
            .map(|i| format!("SELECT {i} AS n, '{}' AS pad", "x".repeat(4096)))
            .collect();
        let handles: Vec<_> = sqls
            .iter()
            .cloned()
            .map(|sql| {
                let d = d.clone();
                std::thread::spawn(move || save(&d, "same", &sql))
            })
            .collect();
        for h in handles {
            h.join().unwrap().unwrap();
        }
        // One of them, whole, and no temporary file left behind.
        let got = get(&d, "same").unwrap().unwrap().sql;
        assert!(sqls.iter().any(|s| format!("{s}\n") == got), "{got:.40}");
        let left: Vec<_> = std::fs::read_dir(d.join(DIR))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, [std::ffi::OsString::from("same.sql")]);
    }

    #[test]
    fn only_a_read_query_under_a_plain_name_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        for (name, sql) in [
            ("../escape", "SELECT 1"),
            (".hidden", "SELECT 1"),
            ("a/b", "SELECT 1"),
            ("ok", ""),
            ("ok", "DELETE FROM spans"),
            ("ok", "SELECT 1; SELECT 2"),
            ("ok", "EXPLAIN ANALYZE SELECT 1"),
        ] {
            assert!(save(d, name, sql).is_err(), "{name:?} {sql:?}");
        }
        assert!(save(d, "ok", &format!("SELECT '{}'", "x".repeat(MAX_BYTES))).is_err());
        // At the limit: the file, its newline included, is at most MAX_BYTES, and what is read
        // back saves again.
        let fits = format!("SELECT '{}'", "x".repeat(MAX_BYTES - 10));
        assert_eq!(fits.len() + 1, MAX_BYTES);
        save(d, "edge", &fits).unwrap();
        let back = get(d, "edge").unwrap().unwrap().sql;
        assert_eq!(back.len(), MAX_BYTES);
        save(d, "edge", &back).unwrap();
        let over = format!("SELECT '{}'", "x".repeat(MAX_BYTES - 9));
        assert_eq!(over.len(), MAX_BYTES, "fits alone, not with its newline");
        assert!(save(d, "edge", &over).is_err());
        assert!(remove(d, "edge").unwrap());
        assert!(list(d).unwrap().is_empty());
        assert!(!d.join("escape.sql").exists());
    }
}
