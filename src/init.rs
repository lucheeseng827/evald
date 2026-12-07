//! `evald eval init`: a starting eval config and dataset from stored traces (ROADMAP-0.6-1.0
//! §5.1), so the first regression test is one command away from the traces that showed the bug.
//!
//! It writes `dataset.jsonl` (with its manifest, through [`crate::dataset::version::write`]) and
//! `eval.yaml` beside it, and refuses to overwrite either. The config names the published JSON
//! Schema on its first line, so an editor validates and completes it from there; it starts with
//! evaluators that need nothing the data does not have, and lists the rest as comments.

use std::path::{Path, PathBuf};

use crate::dataset::version::{self, WriteMode};
use crate::eval::DatasetItem;

/// The config file and dataset `init` writes, in `--dir`.
pub const CONFIG_FILE: &str = "eval.yaml";
pub const DATASET_FILE: &str = "dataset.jsonl";

/// Where the eval config's JSON Schema is published (`docs/schemas/eval-config.schema.json`).
pub const SCHEMA_URL: &str =
    "https://raw.githubusercontent.com/lucheeseng827/evald/main/docs/schemas/eval-config.schema.json";

/// Which stored traces the dataset is made from.
pub enum Source {
    Sql {
        sql: String,
        map: crate::dataset::FieldMap,
        limit: usize,
    },
    Spans(crate::dataset::FromSpansFilter),
}

/// A YAML string literal (double-quoted, escaped as JSON, which YAML reads the same).
fn quoted(s: &str) -> String {
    serde_json::Value::String(s.to_string()).to_string()
}

/// The starting `eval.yaml` for `items`: `non_empty` gated at 1.0 (every answer must say
/// something), and, when some items carry an `expected_output`, `exact_match` and
/// `levenshtein` reported without a threshold (the line to hold is the user's call).
pub fn config_yaml(name: &str, items: &[DatasetItem], from: &str) -> String {
    let with_expected = items.iter().filter(|i| i.expected_output.is_some()).count();
    let mut y = format!(
        "# yaml-language-server: $schema={SCHEMA_URL}\n\
         # Scaffolded by `evald eval init` from {from}: {} item(s) in ./{DATASET_FILE}.\n\
         # Every key is described in the schema above and in docs/CONFIG.md.\n\
         name: {}\n\
         dataset: ./{DATASET_FILE}\n\
         evaluators:\n  \
         - type: non_empty            # the model answered at all\n",
        items.len(),
        quoted(name),
    );
    if with_expected > 0 {
        y.push_str(&format!(
            "  # {with_expected} item(s) carry an expected_output:\n  \
             - type: exact_match\n    normalize: true\n  \
             - type: levenshtein\n    threshold: 0.8\n"
        ));
    } else {
        y.push_str(
            "  # Add an expected_output to the items you know the answer to, then:\n  \
             # - type: exact_match\n",
        );
    }
    y.push_str(
        "  # Others: contains, contains_any, contains_all, regex, json_valid, json_schema,\n  \
         # length_bounds, latency, cost, language_match, script_share.\n\
         thresholds:\n  \
         non_empty: 1.0\n\
         # A judge for what no rule can check (build with --features judge):\n\
         # endpoints:\n\
         #   - name: local\n\
         #     api: openai-chat\n\
         #     base_url: http://localhost:8000\n\
         # judges:\n\
         #   - rail: qa_correctness\n\
         #     endpoint: local\n\
         #     model: Qwen2.5-7B-Instruct\n",
    );
    y
}

/// What [`init`] wrote.
pub struct Scaffold {
    pub config: PathBuf,
    pub dataset: PathBuf,
    pub items: usize,
}

/// Select the items, then write the dataset and the config into `dir`. Nothing is written when
/// either file exists or no item could be made.
pub async fn init(
    store: &crate::Store,
    dir: &Path,
    name: &str,
    source: Source,
    dedupe: bool,
) -> anyhow::Result<Scaffold> {
    let (config, dataset) = (dir.join(CONFIG_FILE), dir.join(DATASET_FILE));
    for p in [&config, &dataset] {
        anyhow::ensure!(
            !p.exists(),
            "{} already exists: init writes a new eval; pick another --dir",
            p.display()
        );
    }
    let (items, from, provenance) = match source {
        Source::Sql { sql, map, limit } => {
            let (items, _) = crate::dataset::from_sql(store, &sql, &map, limit).await?;
            let src = version::Source::now("sql", sql.trim());
            (items, "a SQL query".to_string(), src)
        }
        Source::Spans(filter) => {
            let items = crate::dataset::spans_items(store, &filter)?;
            let src = filter.source();
            (items, "stored spans".to_string(), src)
        }
    };
    anyhow::ensure!(
        !items.is_empty(),
        "no item to scaffold: nothing selected had an output and a trace or span id"
    );
    std::fs::create_dir_all(dir).map_err(|e| anyhow::anyhow!("creating {}: {e}", dir.display()))?;
    let report = version::write(&dataset, &items, WriteMode::Create, dedupe, provenance)?;
    let written = crate::eval::load_dataset(&dataset)?;
    std::fs::write(&config, config_yaml(name, &written, &from))
        .map_err(|e| anyhow::anyhow!("writing {}: {e}", config.display()))?;
    Ok(Scaffold {
        config,
        dataset,
        items: report.total,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(expected: Option<&str>) -> DatasetItem {
        serde_json::from_value(serde_json::json!({
            "span_id": "s", "input": "q", "output": "a", "expected_output": expected,
        }))
        .unwrap()
    }

    #[test]
    fn the_scaffold_is_a_config_evald_loads() {
        for items in [vec![item(None)], vec![item(Some("a")), item(None)]] {
            let y = config_yaml("from \"prod\": failures", &items, "a SQL query");
            assert!(y.starts_with(&format!("# yaml-language-server: $schema={SCHEMA_URL}\n")));
            let cfg: crate::eval::EvalConfig = serde_yaml::from_str(&y).unwrap();
            assert_eq!(cfg.name.as_deref(), Some("from \"prod\": failures"));
            assert_eq!(cfg.thresholds.get("non_empty"), Some(&1.0));
            let names: Vec<String> = cfg
                .evaluators
                .iter()
                .map(|e| e.name().to_string())
                .collect();
            if items.iter().any(|i| i.expected_output.is_some()) {
                assert_eq!(names, ["non_empty", "exact_match", "levenshtein"]);
                assert!(y.contains("1 item(s) carry an expected_output"));
            } else {
                assert_eq!(names, ["non_empty"]);
            }
        }
    }
}
