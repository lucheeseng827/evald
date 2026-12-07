//! The published JSON Schemas of the eval and suite YAML (ROADMAP-0.6-1.0 §5.1):
//! `docs/schemas/eval-config.schema.json` and `docs/schemas/suite-config.schema.json`, so an
//! editor validates and completes a config as it is typed.
//!
//! They are generated from the types evald reads the YAML into ([`crate::eval::EvalConfig`],
//! [`crate::suite::SuiteConfig`]), so they cannot drift from what evald accepts: a field added to
//! a config type fails the test here until the schema is regenerated on purpose,
//! `EVALD_REGEN_SCHEMA=1 cargo test --lib config_schema`, and the diff reviewed.
//! The derive is test-only; the shipped binary carries no schema code.

use std::path::PathBuf;

/// Where an editor fetches the schemas from: the public repository's copies.
pub const BASE_URL: &str =
    "https://raw.githubusercontent.com/lucheeseng827/evald/main/docs/schemas";

fn schemas_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("docs/schemas")
}

/// A doc comment as an editor shows it: rustdoc's links to evald's own code dropped
/// (` ([`crate::lang`])`, `` [`X`] `` → `` `X` ``) and its hard-wrapped lines joined.
fn description(doc: &str) -> String {
    let mut out = String::new();
    let mut rest = doc;
    while let Some(i) = rest.find("[`") {
        let Some(j) = rest[i..].find("`]") else { break };
        let inner = &rest[i + 2..i + j];
        let before = &rest[..i];
        if inner.starts_with("crate::") {
            // A parenthetical pointer into the code says nothing to a config's reader.
            let (b, after) = match (
                before.strip_suffix(" ("),
                rest[i + j + 2..].strip_prefix(')'),
            ) {
                (Some(b), Some(a)) => (b, a),
                _ => (before, &rest[i + j + 2..]),
            };
            out.push_str(b);
            if b.len() == before.len() {
                let name = inner.rsplit("::").next().unwrap_or(inner);
                out.push_str(&format!("`{name}`"));
            }
            rest = after;
        } else {
            out.push_str(before);
            out.push_str(&format!("`{inner}`"));
            rest = &rest[i + j + 2..];
        }
    }
    out.push_str(rest);
    out.split("\n\n")
        .map(|p| p.split('\n').map(str::trim).collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn tidy(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                match v {
                    serde_json::Value::String(s) if k == "description" => *s = description(s),
                    _ => tidy(v),
                }
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(tidy),
        _ => {}
    }
}

/// The schema of `T`, titled and given its public `$id`, as committed.
fn generate<T: schemars::JsonSchema>(file: &str, title: &str) -> String {
    let mut schema = serde_json::to_value(schemars::schema_for!(T)).unwrap();
    tidy(&mut schema);
    let obj = schema.as_object_mut().unwrap();
    obj.insert("$id".into(), format!("{BASE_URL}/{file}").into());
    obj.insert("title".into(), title.into());
    let mut text = serde_json::to_string_pretty(&schema).unwrap();
    text.push('\n');
    text
}

fn check(file: &str, generated: &str) {
    let path = schemas_dir().join(file);
    if std::env::var_os("EVALD_REGEN_SCHEMA").is_some() {
        std::fs::write(&path, generated).unwrap();
        return;
    }
    let committed = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        committed == generated,
        "{} does not match the config types: regenerate it with \
         `EVALD_REGEN_SCHEMA=1 cargo test --lib config_schema` and review the diff",
        path.display()
    );
}

fn eval_schema() -> String {
    generate::<crate::eval::EvalConfig>("eval-config.schema.json", "evald eval config")
}

fn suite_schema() -> String {
    generate::<crate::suite::SuiteConfig>("suite-config.schema.json", "evald suite config")
}

#[test]
fn descriptions_read_as_prose_not_rustdoc() {
    assert_eq!(
        description("By a detector ([`crate::lang`]); Malay\nand Indonesian."),
        "By a detector; Malay and Indonesian."
    );
    assert_eq!(
        description("Compared (NFKC; [`crate::lang::normalize`])."),
        "Compared (NFKC; `normalize`)."
    );
    assert_eq!(
        description("See [`Rail`].\n\nNext."),
        "See `Rail`.\n\nNext."
    );
}

#[test]
fn the_published_schemas_match_the_config_types() {
    check("eval-config.schema.json", &eval_schema());
    check("suite-config.schema.json", &suite_schema());
}

fn validator(schema: &str) -> jsonschema::Validator {
    let schema: serde_json::Value = serde_json::from_str(schema).unwrap();
    jsonschema::validator_for(&schema).unwrap()
}

fn yaml(text: &str) -> serde_json::Value {
    serde_yaml::from_str(text).unwrap()
}

/// What evald accepts, the schema accepts; a key evald refuses, the schema refuses too.
#[test]
fn the_eval_schema_agrees_with_evald_on_example_configs() {
    let v = validator(&eval_schema());
    let mut checked = 0;
    for dir in ["examples/eval", "ops/stacks/ollama", "ops/stacks/vllm"] {
        let Ok(entries) = std::fs::read_dir(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(dir))
        else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("yaml" | "yml")
            ) {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            // Only the files that are eval configs (a suite, a compose file, a monitor are not).
            if serde_yaml::from_str::<crate::eval::EvalConfig>(&text).is_err() {
                continue;
            }
            let errors: Vec<String> = v.iter_errors(&yaml(&text)).map(|e| e.to_string()).collect();
            assert!(errors.is_empty(), "{}: {errors:?}", path.display());
            checked += 1;
        }
    }
    assert!(checked > 0, "no example eval configs found to check");

    let full = "name: x\ndataset: d.jsonl\nslice_by: [language]\n\
                endpoints:\n  - name: box\n    api: openai-chat\n    base_url: http://gpu:8000\n\
                judges:\n  - rail: qa_correctness\n    endpoint: box\n    model: m\n\
                evaluators:\n  - type: exact_match\n  - type: regex\n    pattern: '^ok'\n\
                thresholds:\n  exact_match: 0.9\n";
    assert!(serde_yaml::from_str::<crate::eval::EvalConfig>(full).is_ok());
    assert!(v.is_valid(&yaml(full)));
    for bad in [
        "dataset: d.jsonl\nevaluator: []\n", // a misspelt key
        "evaluators: []\n",                  // no dataset
        "dataset: d.jsonl\nevaluators:\n  - type: exact_matsh\n", // an unknown evaluator
        "dataset: d.jsonl\nevaluators:\n  - type: regex\n", // regex without its pattern
    ] {
        assert!(
            serde_yaml::from_str::<crate::eval::EvalConfig>(bad).is_err(),
            "evald should refuse {bad:?}"
        );
        assert!(!v.is_valid(&yaml(bad)), "the schema should refuse {bad:?}");
    }
}

/// What `eval init` writes, the schema accepts, and it names the schema's published URL.
#[test]
fn the_init_scaffold_validates_against_the_schema() {
    let v = validator(&eval_schema());
    let item = |expected: Option<&str>| -> crate::eval::DatasetItem {
        serde_json::from_value(serde_json::json!({
            "span_id": "s", "output": "a", "expected_output": expected,
        }))
        .unwrap()
    };
    for items in [vec![item(None)], vec![item(Some("a"))]] {
        let y = crate::init::config_yaml("x", &items, "stored spans");
        let errors: Vec<String> = v.iter_errors(&yaml(&y)).map(|e| e.to_string()).collect();
        assert!(errors.is_empty(), "{errors:?}\n{y}");
    }
    assert_eq!(
        crate::init::SCHEMA_URL,
        format!("{BASE_URL}/eval-config.schema.json")
    );
}

#[test]
fn the_suite_schema_agrees_with_evald() {
    let v = validator(&suite_schema());
    let good = "name: s\ncases:\n  - config: a.yaml\n  - name: b\n    config: b.yaml\nrepeat: 3\n";
    assert!(serde_yaml::from_str::<crate::suite::SuiteConfig>(good).is_ok());
    assert!(v.is_valid(&yaml(good)));
    let bad = "name: s\n";
    assert!(serde_yaml::from_str::<crate::suite::SuiteConfig>(bad).is_err());
    assert!(!v.is_valid(&yaml(bad)));
}
