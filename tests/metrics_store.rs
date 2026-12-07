//! The metrics store, proved from outside: the real `evald serve`, OTLP metrics over HTTP, and
//! a graceful stop that closes the open minute into a block before the process exits.

mod common;

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use common::{request, Server};

const BIN: &str = env!("CARGO_BIN_EXE_evald");

fn now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

/// A vLLM gauge, a vLLM counter and one metric off the allowlist, stamped a second ago.
fn export(time_ns: u128) -> String {
    format!(
        r#"{{"resourceMetrics":[{{"resource":{{"attributes":[
            {{"key":"service.name","value":{{"stringValue":"vllm"}}}},
            {{"key":"service.instance.id","value":{{"stringValue":"vllm:8000"}}}}]}},
          "scopeMetrics":[{{"metrics":[
            {{"name":"vllm:num_requests_running","gauge":{{"dataPoints":[
              {{"timeUnixNano":"{time_ns}","asDouble":4,"attributes":[{{"key":"model_name","value":{{"stringValue":"Qwen2.5-7B-Instruct"}}}}]}}]}}}},
            {{"name":"vllm:prompt_tokens_total","sum":{{"aggregationTemporality":2,"isMonotonic":true,"dataPoints":[
              {{"timeUnixNano":"{time_ns}","startTimeUnixNano":"{time_ns}","asDouble":512}}]}}}},
            {{"name":"process_resident_memory_bytes","gauge":{{"dataPoints":[{{"timeUnixNano":"{time_ns}","asDouble":1}}]}}}}
          ]}}]}}]}}"#
    )
}

fn blocks(data_dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![data_dir.join("metrics")];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "parquet") {
                out.push(p);
            }
        }
    }
    out
}

/// SIGTERM, then wait for a clean exit.
fn stop_gracefully(server: &mut Server) {
    let status = Command::new("kill")
        .args(["-TERM", &server.child.id().to_string()])
        .status()
        .expect("send SIGTERM");
    assert!(status.success());
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            assert!(
                status.success(),
                "serve exited {status}: {}",
                server.stderr_tail()
            );
            return;
        }
        assert!(
            Instant::now() < deadline,
            "serve did not stop: {}",
            server.stderr_tail()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn serve_takes_otlp_metrics_and_a_clean_stop_writes_the_open_minute() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let mut server =
        Server::start(BIN, &data, tmp.path().join("serve.log"), 1_000_000, 3_600).unwrap();

    let (code, resp) = request(
        server.port,
        "POST",
        "/v1/metrics",
        &export(now_ns() - 1_000_000_000),
    )
    .unwrap();
    assert_eq!(code, 200, "{resp}\n{}", server.stderr_tail());
    assert!(resp.ends_with("{}"), "full success: {resp}");

    let (code, metrics) = request(server.port, "GET", "/metrics", "").unwrap();
    assert_eq!(code, 200);
    assert!(
        metrics.contains(r#"evald_metric_points_total{outcome="accepted"} 2"#),
        "{metrics}"
    );
    assert!(
        metrics.contains(r#"evald_metric_points_total{outcome="not_allowed"} 1"#),
        "{metrics}"
    );
    assert!(blocks(&data).is_empty(), "the minute is still open");

    stop_gracefully(&mut server);
    let written = blocks(&data);
    assert_eq!(
        written.len(),
        1,
        "the open minute was closed on the way out: {}",
        server.stderr_tail()
    );
    assert!(data.join("metrics/state.json").exists(), "and checkpointed");
    let marker = std::fs::read_to_string(data.join("FORMAT")).unwrap();
    assert!(marker.contains(r#""format": 2"#), "{marker}");
}

#[test]
fn a_format_1_dir_keeps_taking_spans_and_says_to_migrate_for_metrics() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(
        data.join("FORMAT"),
        r#"{"format": 1, "evald_version": "0.6.0", "created_unix_ms": 1}"#,
    )
    .unwrap();
    let server = Server::start(BIN, &data, tmp.path().join("serve.log"), 1_000_000, 3_600).unwrap();

    assert_eq!(
        common::post_span(server.port, &common::span_body(1)),
        Some(200),
        "spans still land"
    );
    let (code, resp) = request(server.port, "POST", "/v1/metrics", &export(now_ns())).unwrap();
    assert_eq!(code, 404, "{resp}");
    assert!(resp.contains(r#""code":12"#), "OTLP UNIMPLEMENTED: {resp}");
    assert!(resp.contains("evald migrate"), "{resp}");
    assert!(!data.join("metrics").exists(), "serving never migrates");
}
