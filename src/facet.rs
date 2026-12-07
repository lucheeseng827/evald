//! Facets: a value read from each span's attributes that a report groups by, with no SDK and no
//! registry (ROADMAP-0.6-1.0 §5.9). The app's version, the prompt's, or any attribute you name.
//!
//! `evald cost --by version` splits spend by the app's version, and
//! `evald eval compare --by version 1.4.0 1.5.0` compares the scores stored on each version's
//! production traffic. A git tag or a deploy sets `service.version` (the OTel resource attribute
//! the SDKs read from `OTEL_RESOURCE_ATTRIBUTES` or a `Resource` set in code), and evald keeps it on
//! each span at ingest ([`crate::normalize::RESOURCE_ATTRIBUTES_KEPT`]). Prompts stay in git, as
//! F7 decided: the version a span ran is just another attribute.

/// The attributes a prompt's version is read from, the first one a span has: the name the roadmap
/// gives it, then OpenInference's.
pub const PROMPT_VERSION_ATTRIBUTES: [&str; 2] =
    ["gen_ai.prompt.version", "llm.prompt_template.version"];

/// What a span's facet value is read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Facet {
    /// The app's version: `service.version`.
    Version,
    /// The prompt's version: the first of [`PROMPT_VERSION_ATTRIBUTES`].
    PromptVersion,
    /// Any attribute, by the key it was sent with: `attr:<key>`.
    Attr(String),
}

/// What `--by` takes beyond a report's own columns.
pub const FACETS_HELP: &str = "version, prompt_version, attr:<key>";

impl Facet {
    /// `version`, `prompt_version` (or `prompt-version`), or `attr:<key>`; `None` for anything
    /// else, so a report can try its own columns first. An empty key is an error.
    pub fn parse(s: &str) -> anyhow::Result<Option<Facet>> {
        if let Some(key) = s
            .get(..5)
            .filter(|p| p.eq_ignore_ascii_case("attr:"))
            .map(|_| &s[5..])
        {
            anyhow::ensure!(
                !key.is_empty(),
                "--by attr: needs a key, as in attr:app.release"
            );
            return Ok(Some(Facet::Attr(key.to_string())));
        }
        Ok(match s.to_ascii_lowercase().as_str() {
            "version" => Some(Facet::Version),
            "prompt_version" | "prompt-version" => Some(Facet::PromptVersion),
            _ => None,
        })
    }

    /// The SQL expression over `spans` that reads the facet: NULL on a span that has none.
    pub fn sql(&self) -> String {
        let attr = |key: &str| format!("attr(raw_attributes_json, '{}')", key.replace('\'', "''"));
        match self {
            Facet::Version => attr("service.version"),
            Facet::PromptVersion => format!(
                "COALESCE({})",
                PROMPT_VERSION_ATTRIBUTES
                    .iter()
                    .map(|k| attr(k))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Facet::Attr(key) => attr(key),
        }
    }

    /// How a report names it.
    pub fn label(&self) -> String {
        match self {
            Facet::Version => "version".into(),
            Facet::PromptVersion => "prompt_version".into(),
            Facet::Attr(key) => format!("attr:{key}"),
        }
    }
}

/// A string as a SQL literal.
pub(crate) fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_each_facet_and_leaves_the_rest_to_the_report() {
        assert_eq!(Facet::parse("version").unwrap(), Some(Facet::Version));
        assert_eq!(Facet::parse("VERSION").unwrap(), Some(Facet::Version));
        assert_eq!(
            Facet::parse("prompt-version").unwrap(),
            Some(Facet::PromptVersion)
        );
        assert_eq!(
            Facet::parse("attr:app.Release").unwrap(),
            Some(Facet::Attr("app.Release".into())),
            "the key keeps its case"
        );
        assert_eq!(
            Facet::parse("ATTR:app.Release").unwrap(),
            Some(Facet::Attr("app.Release".into())),
            "the prefix is case-insensitive, as the rest of --by is"
        );
        assert_eq!(Facet::parse("model").unwrap(), None);
        assert!(Facet::parse("attr:").is_err());
    }

    #[test]
    fn a_key_with_a_quote_is_quoted() {
        assert_eq!(
            Facet::Attr("it's".into()).sql(),
            "attr(raw_attributes_json, 'it''s')"
        );
        assert_eq!(
            Facet::PromptVersion.sql(),
            "COALESCE(attr(raw_attributes_json, 'gen_ai.prompt.version'), \
             attr(raw_attributes_json, 'llm.prompt_template.version'))"
        );
    }
}
