//! OTel span links, stored and queryable (ROADMAP-0.6-1.0 §5.9). A link joins a span to another
//! that caused it, often in another trace: here a sub-agent's trace to the agent span that
//! started it, and a resumed workflow to the run that paused. The links are kept with the span (`evald.links`)
//! and read back through the `span_links` view, one row per link, from the hot tier and from cold
//! Parquet alike, sent as protobuf types or as OTLP/JSON.

use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::{any_value::Value, AnyValue, KeyValue};
use opentelemetry_proto::tonic::resource::v1::Resource;
use opentelemetry_proto::tonic::trace::v1::{span::Link, ResourceSpans, ScopeSpans, Span};
use serde_json::json;

use evald::{Store, StoreConfig};

fn kv(k: &str, v: &str) -> KeyValue {
    KeyValue {
        key: k.into(),
        value: Some(AnyValue {
            value: Some(Value::StringValue(v.into())),
        }),
        ..Default::default()
    }
}

fn span(trace: u8, id: u8, name: &str, links: Vec<Link>, attributes: Vec<KeyValue>) -> Span {
    Span {
        trace_id: vec![trace; 16],
        span_id: vec![id; 8],
        name: name.into(),
        start_time_unix_nano: 1_700_000_000_000_000_000 + u64::from(id),
        end_time_unix_nano: 1_700_000_000_500_000_000,
        links,
        attributes,
        ..Default::default()
    }
}

fn link(trace: u8, id: u8, kind: &str) -> Link {
    Link {
        trace_id: vec![trace; 16],
        span_id: vec![id; 8],
        attributes: vec![kv("link.kind", kind)],
        ..Default::default()
    }
}

fn hex(byte: u8, len: usize) -> String {
    format!("{byte:02x}").repeat(len)
}

/// Three traces: the agent (0x0a) whose span 0x01 starts a sub-agent (trace 0x0b), and a workflow
/// paused in trace 0x0c and resumed in trace 0x0d. The resumed run links to the pause, and to a
/// span evald never received. A span with a client's own `evald.links` string, and one with no
/// links, give no rows.
fn request() -> ExportTraceServiceRequest {
    let spans = vec![
        span(0x0a, 0x01, "agent.plan", vec![], vec![]),
        span(
            0x0b,
            0x02,
            "subagent.run",
            vec![link(0x0a, 0x01, "started_by")],
            vec![],
        ),
        span(0x0c, 0x03, "workflow.pause", vec![], vec![]),
        span(
            0x0d,
            0x04,
            "workflow.resume",
            vec![
                link(0x0c, 0x03, "resumed_from"),
                link(0x0e, 0x05, "queued_by"),
            ],
            vec![],
        ),
        span(
            0x0f,
            0x06,
            "other",
            vec![],
            vec![kv("evald.links", "theirs")],
        ),
    ];
    ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: Some(Resource {
                attributes: vec![kv("service.name", "links")],
                ..Default::default()
            }),
            scope_spans: vec![ScopeSpans {
                spans,
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}

async fn rows(store: &Store, sql: &str) -> Vec<serde_json::Value> {
    evald::sql::query(store, sql, 100).await.unwrap().rows
}

async fn links_read_back(store: &Store, tier: &str) {
    // One row per link, the link's attributes read with attr().
    let got = rows(
        store,
        "SELECT trace_id, span_id, linked_trace_id, linked_span_id, \
                attr(link_attributes_json, 'link.kind') AS kind \
         FROM span_links ORDER BY span_id, linked_trace_id",
    )
    .await;
    assert_eq!(
        got,
        vec![
            json!({"trace_id": hex(0x0b, 16), "span_id": hex(0x02, 8),
                   "linked_trace_id": hex(0x0a, 16), "linked_span_id": hex(0x01, 8),
                   "kind": "started_by"}),
            json!({"trace_id": hex(0x0d, 16), "span_id": hex(0x04, 8),
                   "linked_trace_id": hex(0x0c, 16), "linked_span_id": hex(0x03, 8),
                   "kind": "resumed_from"}),
            json!({"trace_id": hex(0x0d, 16), "span_id": hex(0x04, 8),
                   "linked_trace_id": hex(0x0e, 16), "linked_span_id": hex(0x05, 8),
                   "kind": "queued_by"}),
        ],
        "{tier}"
    );

    // What caused this trace: join each link to the span it points at. The link to a span evald
    // never received joins to nothing.
    let caused = rows(
        store,
        &format!(
            "SELECT c.name AS cause, l.linked_trace_id \
             FROM span_links l LEFT JOIN spans c \
               ON c.trace_id = l.linked_trace_id AND c.span_id = l.linked_span_id \
             WHERE l.trace_id = '{}' ORDER BY l.linked_trace_id",
            hex(0x0d, 16)
        ),
    )
    .await;
    assert_eq!(
        caused,
        vec![
            json!({"cause": "workflow.pause", "linked_trace_id": hex(0x0c, 16)}),
            // A NULL column is left out of its row.
            json!({"linked_trace_id": hex(0x0e, 16)}),
        ],
        "{tier}"
    );

    // What this span started: the links that point at it, from the other side.
    let started = rows(
        store,
        &format!(
            "SELECT s.name FROM span_links l JOIN spans s \
               ON s.trace_id = l.trace_id AND s.span_id = l.span_id \
             WHERE l.linked_trace_id = '{}' AND l.linked_span_id = '{}'",
            hex(0x0a, 16),
            hex(0x01, 8)
        ),
    )
    .await;
    assert_eq!(started, vec![json!({"name": "subagent.run"})], "{tier}");

    // The links are an attribute of the span, as sent.
    let raw = rows(
        store,
        &format!(
            "SELECT attr(raw_attributes_json, 'evald.links') AS l FROM spans WHERE span_id = '{}'",
            hex(0x02, 8)
        ),
    )
    .await;
    let stored: serde_json::Value = serde_json::from_str(raw[0]["l"].as_str().unwrap()).unwrap();
    assert_eq!(
        stored,
        json!([{"trace_id": hex(0x0a, 16), "span_id": hex(0x01, 8),
                "attributes": {"link.kind": "started_by"}}]),
        "{tier}"
    );
}

#[tokio::test]
async fn span_links_are_stored_and_queryable_in_both_tiers() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(
        dir.path(),
        StoreConfig {
            compact_interval: None,
            ..StoreConfig::default()
        },
    )
    .unwrap();
    let spans = evald::normalize::normalize_request(&request());
    store.ingest_batch(spans, &[]).await.unwrap();

    links_read_back(&store, "hot").await;

    store.seal_now().await.unwrap();
    store.compact_now().await.unwrap();
    assert_eq!(
        store.ingest_stats().hot_spans,
        0,
        "the spans left the hot tier"
    );
    links_read_back(&store, "cold").await;
}

#[tokio::test]
async fn an_empty_store_has_no_span_links() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(
        dir.path(),
        StoreConfig {
            compact_interval: None,
            ..StoreConfig::default()
        },
    )
    .unwrap();
    assert!(rows(&store, "SELECT * FROM span_links").await.is_empty());
}

#[tokio::test]
async fn links_sent_as_otlp_json_carry_hex_ids() {
    // OTLP/JSON writes ids as hex, links' as well as the span's.
    let body = json!({"resourceSpans": [{"scopeSpans": [{"spans": [{
        "traceId": hex(0x0b, 16), "spanId": hex(0x02, 8), "name": "subagent.run",
        "startTimeUnixNano": "1700000000000000000", "endTimeUnixNano": "1700000000500000000",
        "links": [{
            "traceId": hex(0x0a, 16), "spanId": hex(0x01, 8), "traceState": "k=v",
            "attributes": [{"key": "link.attempt", "value": {"intValue": "3"}}]
        }],
        "droppedLinksCount": 2
    }]}]}]});
    let req = evald::ingest::decode_otlp_json(body.to_string().as_bytes()).unwrap();
    let spans = evald::normalize::normalize_request(&req);
    assert_eq!(
        spans[0].raw_attributes["evald.links"],
        json!([{"trace_id": hex(0x0a, 16), "span_id": hex(0x01, 8), "trace_state": "k=v",
                "attributes": {"link.attempt": 3}}])
    );
    assert_eq!(spans[0].raw_attributes["evald.links.dropped"], json!(2));

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(
        dir.path(),
        StoreConfig {
            compact_interval: None,
            ..StoreConfig::default()
        },
    )
    .unwrap();
    store.ingest_batch(spans, &[]).await.unwrap();
    let got = rows(
        &store,
        "SELECT linked_trace_id, CAST(attr(link_attributes_json, 'link.attempt') AS BIGINT) AS n \
         FROM span_links",
    )
    .await;
    assert_eq!(got, vec![json!({"linked_trace_id": hex(0x0a, 16), "n": 3})]);
}
