//! OpenCode's own OTLP traces, as evald reads them (ROADMAP-0.6-1.0 §5.9). The fixture is built
//! from OpenCode's tracing source, not recorded from a running OpenCode:
//! `tests/fixtures/opencode/2.3-source/README.md` says what it follows.
//!
//! One turn of a session: two model calls (`SessionStep.attempt`, each with the provider stream
//! `LLM.stream` inside it) and a tool call between them. The checks are evald's reading: each
//! call counted once, with its model, tokens and a price; the tool under `gen_ai.tool.name`; the
//! session; and OpenCode's release as the version.

use serde_json::json;

use evald::model::NormalizedSpan;

const FIXTURE: &str = include_str!("fixtures/opencode/2.3-source/session.traces.json");

fn spans() -> Vec<NormalizedSpan> {
    let req = evald::ingest::decode_otlp_json(FIXTURE.as_bytes()).expect("the fixture decodes");
    evald::normalize::normalize_request(&req)
}

fn named<'a>(spans: &'a [NormalizedSpan], name: &str) -> Vec<&'a NormalizedSpan> {
    spans.iter().filter(|s| s.name == name).collect()
}

#[test]
fn each_model_call_is_counted_once_with_its_usage_and_a_price() {
    let spans = spans();
    assert_eq!(spans.len(), 8);
    for s in &spans {
        assert_eq!(s.service_name.as_deref(), Some("opencode"));
        assert_eq!(s.session_id.as_deref(), Some("ses_01JD7Q"), "{}", s.name);
        assert_eq!(s.raw_attributes["service.version"], json!("2.3.0"));
    }

    // The attempt is the call: the model, the usage, a price.
    let attempts = named(&spans, "SessionStep.attempt");
    assert_eq!(attempts.len(), 2);
    for (call, (prompt, completion)) in attempts.iter().zip([(12_400, 96), (12_900, 310)]) {
        assert_eq!(call.oi_kind.as_deref(), Some("LLM"));
        assert_eq!(call.model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(
            (call.tokens.prompt, call.tokens.completion),
            (Some(prompt), Some(completion))
        );
        assert!(call.cost_usd.unwrap_or(0.0) > 0.0, "priced");
        // OpenCode's own figure is kept as it came, beside evald's.
        assert!(call.raw_attributes.contains_key("opencode.usage.cost_usd"));
    }

    // The provider stream inside it names the same model with no usage: the same call, not a
    // second one with its usage missing.
    for stream in named(&spans, "LLM.stream") {
        assert_ne!(stream.oi_kind.as_deref(), Some("LLM"));
        assert!(stream.tokens.is_empty() && stream.cost_usd.is_none());
        assert_eq!(stream.usage_missing(), None);
        assert_eq!(stream.raw_attributes["evald.usage"], json!("copy"));
    }

    let tools = named(&spans, "Tool.execute");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].oi_kind.as_deref(), Some("TOOL"));
    assert_eq!(tools[0].raw_attributes["gen_ai.tool.name"], json!("read"));
}

#[test]
fn the_session_holds_two_model_calls_and_one_tool_call() {
    let spans = spans();
    let session = evald::sessions::rollup(&spans, "ses_01JD7Q", false).expect("a session");
    assert_eq!(
        (session.llm_calls, session.tool_calls),
        (2, 1),
        "{session:?}"
    );
    assert_eq!(session.models, vec!["claude-sonnet-4-5".to_string()]);
    let calls: f64 = named(&spans, "SessionStep.attempt")
        .iter()
        .map(|s| s.cost_usd.unwrap())
        .sum();
    assert!((session.cost_usd.unwrap() - calls).abs() < 1e-12);
}

/// `evald latency` times each call by its stream, the model's own time, not by its attempt, whose
/// span also runs the turn's tools: the first attempt is 2,186 ms, its stream 1,040 ms and the
/// tool 1,120 ms. The attempts stay the priced calls (above).
#[tokio::test]
async fn latency_times_each_call_by_its_stream_not_by_the_turn() {
    let dir = tempfile::tempdir().unwrap();
    let store = evald::Store::open(
        dir.path(),
        evald::StoreConfig {
            compact_interval: None,
            ..evald::StoreConfig::default()
        },
    )
    .unwrap();
    store.ingest_batch(spans(), &[]).await.unwrap();
    let rows = evald::latency::latency_rows(&store, evald::latency::Dimension::Model, 100)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = &rows[0];
    assert_eq!(row.attribution, "claude-sonnet-4-5");
    assert_eq!(row.spans, 2, "one timed span per call: {row:?}");
    assert_eq!((row.p50_ms, row.max_ms), (990.0, 1040.0), "{row:?}");
}
