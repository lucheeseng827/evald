//! Monitors, proved from outside (`--features webhook`): the real `evald serve --monitors`,
//! a receiver on 127.0.0.1 that records every delivery, and a `kill -9` in the middle of a
//! breach. A breach fires exactly once across the restart and resolves once; every body is
//! Alertmanager's webhook payload with a signature the receiver can check; a failed delivery is
//! retried under the same id; a held delivery does not hold back evaluation; a webhook on this
//! machine never goes through a proxy; and a webhook outside `--egress-allow` stops the server at
//! startup.
#![cfg(all(feature = "webhook", unix))]

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::Router;
use common::{request, Server};
use hmac::{Hmac, Mac};
use sha2::Sha256;

const SECRET: &str = "a-test-secret-of-32-bytes-length";
const BIN: &str = env!("CARGO_BIN_EXE_evald");

#[derive(Debug, Clone)]
struct Hit {
    event: String,
    delivery: String,
    signature: String,
    body: String,
}

#[derive(Clone)]
struct Receiver {
    hits: Arc<Mutex<Vec<Hit>>>,
    /// Requests answered 503 before the receiver starts accepting.
    refuse_first: Arc<AtomicUsize>,
    /// Hold the next request open until `release` is notified.
    hold_next: Arc<AtomicBool>,
    release: Arc<tokio::sync::Notify>,
}

async fn alerts(State(r): State<Receiver>, headers: HeaderMap, body: String) -> StatusCode {
    let h = |k: &str| {
        headers
            .get(k)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    };
    r.hits.lock().unwrap().push(Hit {
        event: h("x-evald-event"),
        delivery: h("x-evald-delivery"),
        signature: h("x-evald-signature"),
        body,
    });
    if r.hold_next.swap(false, Ordering::SeqCst) {
        r.release.notified().await;
    }
    let refuse = r
        .refuse_first
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
        .is_ok();
    if refuse {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    }
}

/// A receiver on 127.0.0.1; its port and what it has seen.
async fn receiver(refuse_first: usize) -> (u16, Receiver) {
    let r = Receiver {
        hits: Arc::default(),
        refuse_first: Arc::new(AtomicUsize::new(refuse_first)),
        hold_next: Arc::default(),
        release: Arc::default(),
    };
    let app = Router::new()
        .route("/alerts", post(alerts))
        .with_state(r.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (port, r)
}

fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
}

/// One error span named `boom`, starting now.
fn boom(seq: u64) -> String {
    let start = now_ns();
    format!(
        r#"{{"resourceSpans":[{{"resource":{{"attributes":[{{"key":"service.name","value":{{"stringValue":"app"}}}}]}},"scopeSpans":[{{"spans":[{{"traceId":"{seq:032x}","spanId":"{seq:016x}","name":"boom","kind":1,"startTimeUnixNano":"{start}","endTimeUnixNano":"{}","status":{{"code":2}}}}]}}]}}]}}"#,
        start + 1_000_000
    )
}

fn rules(dir: &std::path::Path, url: &str) -> std::path::PathBuf {
    rules_with_window(dir, url, "6s")
}

fn rules_with_window(dir: &std::path::Path, url: &str, window: &str) -> std::path::PathBuf {
    let path = dir.join("rules.yaml");
    std::fs::write(
        &path,
        format!(
            "webhooks:\n  - name: hook\n    url: {url}\n    secret_env: MONITOR_E2E_SECRET\n\
             monitors:\n  - name: booms\n    sql: SELECT COUNT(*) AS value FROM spans WHERE \
             start_unix_nano >= {{start}} AND start_unix_nano < {{end}} AND name = 'boom'\n    \
             above: 0\n    window: {window}\n    every: 1s\n    cooldown: 1h\n    webhook: hook\n"
        ),
    )
    .unwrap();
    path
}

fn serve(data: &std::path::Path, rules: &std::path::Path, log: &str) -> Server {
    serve_with(data, rules, log, &["--egress-allow", "127.0.0.1"], &[])
}

fn serve_with(
    data: &std::path::Path,
    rules: &std::path::Path,
    log: &str,
    flags: &[&str],
    env: &[(&str, &str)],
) -> Server {
    let mut extra = vec!["--monitors", rules.to_str().unwrap()];
    extra.extend_from_slice(flags);
    let mut vars = vec![("MONITOR_E2E_SECRET", SECRET)];
    vars.extend_from_slice(env);
    Server::start_with_env(
        BIN,
        data,
        data.parent().unwrap().join(log),
        1_000_000,
        3_600,
        &extra,
        &vars,
    )
    .unwrap()
}

async fn wait_for(r: &Receiver, what: impl Fn(&[Hit]) -> bool, secs: u64) -> Vec<Hit> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let hits = r.hits.lock().unwrap().clone();
        if what(&hits) || Instant::now() > deadline {
            return hits;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn count(hits: &[Hit], event: &str) -> usize {
    hits.iter().filter(|h| h.event == event).count()
}

/// The signature checks out against the body, as a receiver would check it.
fn verify(hit: &Hit) {
    let (t, v1) = hit
        .signature
        .split_once(",v1=")
        .and_then(|(t, v)| Some((t.strip_prefix("t=")?, v)))
        .unwrap_or_else(|| panic!("signature {:?}", hit.signature));
    let t: u64 = t.parse().unwrap();
    let skew = (now_ns() / 1_000_000_000).abs_diff(t);
    assert!(skew < 120, "t is the send time: {t}");
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(format!("{t}.{}", hit.body).as_bytes());
    mac.verify_slice(&hex::decode(v1).unwrap())
        .expect("the HMAC matches the body");
}

fn sql(port: u16, q: &str) -> serde_json::Value {
    let body = serde_json::json!({ "sql": q, "limit": 100 }).to_string();
    let (code, resp) = request(port, "POST", "/v1/sql", &body).unwrap();
    assert_eq!(code, 200, "{resp}");
    let json = resp.split_once("\r\n\r\n").unwrap().1;
    serde_json::from_str(json).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_breach_fires_once_across_a_kill_and_restart_and_resolves_once() {
    let (port, r) = receiver(0).await;
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let rules = rules(dir.path(), &format!("http://127.0.0.1:{port}/alerts"));

    let mut server = tokio::task::block_in_place(|| serve(&data, &rules, "first.log"));
    let code = tokio::task::block_in_place(|| common::post_span(server.port, &boom(1)));
    assert_eq!(code, Some(200));
    let hits = wait_for(&r, |h| count(h, "firing") >= 1, 30).await;
    assert_eq!(count(&hits, "firing"), 1, "{}", server.stderr_tail());
    // The breach (6 s) goes on past the instant it fired at, so a server that forgot it on
    // restart would fire it again at a later instant, under a new id, and fail below.
    tokio::time::sleep(Duration::from_secs(2)).await;

    // Killed mid-breach: no destructor, no flush.
    tokio::task::block_in_place(|| server.kill9());
    let server = tokio::task::block_in_place(|| serve(&data, &rules, "second.log"));
    wait_for(&r, |h| count(h, "resolved") >= 1, 30).await;
    // Two seconds more, for anything that would come late.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let hits = r.hits.lock().unwrap().clone();

    // One fire and one resolve were decided. A delivery cut off by the kill may be sent again,
    // and then under the same id, so a receiver drops the copy.
    let ids = |event: &str| {
        hits.iter()
            .filter(|h| h.event == event)
            .map(|h| h.delivery.clone())
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(
        ids("firing").len(),
        1,
        "{hits:#?}\n{}",
        server.stderr_tail()
    );
    assert_eq!(
        ids("resolved").len(),
        1,
        "{hits:#?}\n{}",
        server.stderr_tail()
    );

    for hit in &hits {
        verify(hit);
        let body: serde_json::Value = serde_json::from_str(&hit.body).unwrap();
        assert_eq!(body["version"], "4");
        assert_eq!(body["status"], hit.event.as_str());
        assert_eq!(body["receiver"], "hook");
        assert_eq!(body["alerts"][0]["labels"]["alertname"], "booms");
        assert_eq!(body["alerts"][0]["annotations"]["threshold"], "above 0");
    }
    let fired = hits.iter().find(|h| h.event == "firing").unwrap();
    let resolved = hits.iter().find(|h| h.event == "resolved").unwrap();
    let f: serde_json::Value = serde_json::from_str(&fired.body).unwrap();
    let s: serde_json::Value = serde_json::from_str(&resolved.body).unwrap();
    assert_eq!(f["alerts"][0]["startsAt"], s["alerts"][0]["startsAt"]);
    assert_eq!(f["alerts"][0]["fingerprint"], s["alerts"][0]["fingerprint"]);

    // The history: one breach, one trace, one firing span and one resolved span.
    let port = server.port;
    let rows = tokio::task::block_in_place(|| {
        sql(
            port,
            "SELECT COUNT(DISTINCT trace_id) AS traces, COUNT(*) AS spans FROM spans \
             WHERE service_name = 'evald.monitor'",
        )
    });
    assert_eq!(rows["rows"][0]["traces"], 1, "{rows}");
    assert_eq!(rows["rows"][0]["spans"], 2, "{rows}");
    // And every delivery went through the egress door, into its ledger.
    let rows = tokio::task::block_in_place(|| {
        sql(
            port,
            "SELECT COUNT(*) AS calls FROM spans WHERE service_name = 'evald.egress' \
             AND attr(raw_attributes_json, 'evald.egress.purpose') = 'monitor'",
        )
    });
    assert!(rows["rows"][0]["calls"].as_i64().unwrap() >= 2, "{rows}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_delivery_is_retried_under_the_same_id() {
    let (port, r) = receiver(1).await;
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let rules = rules(dir.path(), &format!("http://127.0.0.1:{port}/alerts"));
    let server = tokio::task::block_in_place(|| serve(&data, &rules, "retry.log"));
    let code = tokio::task::block_in_place(|| common::post_span(server.port, &boom(7)));
    assert_eq!(code, Some(200));
    let hits = wait_for(&r, |h| count(h, "firing") >= 2, 30).await;
    let firing: Vec<&Hit> = hits.iter().filter(|h| h.event == "firing").collect();
    assert_eq!(
        firing.len(),
        2,
        "503, then accepted: {}",
        server.stderr_tail()
    );
    assert_eq!(firing[0].delivery, firing[1].delivery);
    assert_eq!(firing[0].body, firing[1].body);
    for h in firing {
        verify(h);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resolve_is_never_delivered_before_its_fire() {
    // The fire is refused twice, so its third attempt is at least 1 + 2 s after it fired. The
    // breach (a 2 s window) resolves 2 s after it fired: the resolve is decided while the fire
    // still waits to be retried, and must wait behind it.
    let (port, r) = receiver(2).await;
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let rules = rules_with_window(dir.path(), &format!("http://127.0.0.1:{port}/alerts"), "2s");
    let server = tokio::task::block_in_place(|| serve(&data, &rules, "order.log"));
    let code = tokio::task::block_in_place(|| common::post_span(server.port, &boom(9)));
    assert_eq!(code, Some(200));
    let hits = wait_for(&r, |h| count(h, "resolved") >= 1, 30).await;
    // What the receiver accepted, in order: the two refused requests come first.
    let accepted: Vec<&str> = hits.iter().skip(2).map(|h| h.event.as_str()).collect();
    assert_eq!(
        accepted,
        ["firing", "resolved"],
        "{hits:#?}\n{}",
        server.stderr_tail()
    );
    assert!(hits[..2].iter().all(|h| h.event == "firing"), "{hits:#?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_delivery_does_not_hold_back_evaluation() {
    // The receiver holds the fire's request open. The breach (a 2 s window) ends meanwhile, and
    // its resolve must be decided and recorded while the fire is still in flight: evaluation
    // does not wait on delivery. Released, the receiver gets the fire and then the resolve.
    let (port, r) = receiver(0).await;
    r.hold_next.store(true, Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let rules = rules_with_window(dir.path(), &format!("http://127.0.0.1:{port}/alerts"), "2s");
    let server = tokio::task::block_in_place(|| serve(&data, &rules, "held.log"));
    let code = tokio::task::block_in_place(|| common::post_span(server.port, &boom(13)));
    assert_eq!(code, Some(200));
    let hits = wait_for(&r, |h| count(h, "firing") >= 1, 20).await;
    assert_eq!(count(&hits, "firing"), 1, "{}", server.stderr_tail());

    // The fire is in flight and held. Well inside the webhook's 10 s timeout, the resolve is
    // decided: its history span is in the store.
    let held = Instant::now();
    let mut resolved = false;
    while held.elapsed() < Duration::from_secs(7) {
        let rows = tokio::task::block_in_place(|| {
            sql(
                server.port,
                "SELECT COUNT(*) AS n FROM spans WHERE service_name = 'evald.monitor' \
                 AND attr(raw_attributes_json, 'evald.monitor.status') = 'resolved'",
            )
        });
        if rows["rows"][0]["n"].as_i64() == Some(1) {
            resolved = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let sent_while_held = r.hits.lock().unwrap().len();
    r.release.notify_one();
    assert!(
        resolved,
        "no resolve was decided while a delivery was held: {}",
        server.stderr_tail()
    );
    assert_eq!(sent_while_held, 1, "nothing overtakes the held fire");

    let hits = wait_for(&r, |h| count(h, "resolved") >= 1, 20).await;
    let events: Vec<&str> = hits.iter().map(|h| h.event.as_str()).collect();
    assert_eq!(
        events,
        ["firing", "resolved"],
        "{hits:#?}\n{}",
        server.stderr_tail()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_webhook_on_this_machine_never_goes_through_a_proxy() {
    // No --egress-allow, so the client honours the proxy variables, and NO_PROXY is emptied so
    // nothing in the shell exempts loopback. The proxy is a closed port: an alert sent through
    // it never arrives. One that arrives went straight to the receiver.
    let (port, r) = receiver(0).await;
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let rules = rules(dir.path(), &format!("http://127.0.0.1:{port}/alerts"));
    let proxy = "http://127.0.0.1:9";
    let server = tokio::task::block_in_place(|| {
        serve_with(
            &data,
            &rules,
            "proxy.log",
            &[],
            &[
                ("HTTP_PROXY", proxy),
                ("http_proxy", proxy),
                ("HTTPS_PROXY", proxy),
                ("https_proxy", proxy),
                ("ALL_PROXY", proxy),
                ("all_proxy", proxy),
                ("NO_PROXY", ""),
                ("no_proxy", ""),
            ],
        )
    });
    let code = tokio::task::block_in_place(|| common::post_span(server.port, &boom(11)));
    assert_eq!(code, Some(200));
    let hits = wait_for(&r, |h| count(h, "firing") >= 1, 20).await;
    assert_eq!(
        count(&hits, "firing"),
        1,
        "the alert went to the proxy: {}",
        server.stderr_tail()
    );
    verify(&hits[0]);
}

/// The binary with no `EVALD_*` variable inherited from the shell (an `EVALD_EGRESS_ALLOW` would
/// change what these tests assert), as `common::Server` starts it.
fn evald_cmd() -> std::process::Command {
    let mut cmd = std::process::Command::new(BIN);
    for (key, _) in std::env::vars() {
        if key.starts_with("EVALD_") {
            cmd.env_remove(key);
        }
    }
    cmd
}

#[test]
fn a_webhook_the_egress_door_refuses_stops_the_server_at_startup() {
    let dir = tempfile::tempdir().unwrap();
    let rules = rules(dir.path(), "https://203.0.113.7:9/alerts");
    for (flags, want) in [
        (vec!["--egress-allow", "127.0.0.1"], "not in --egress-allow"),
        (vec!["--offline"], "--offline"),
    ] {
        let out = evald_cmd()
            .args(["serve", "--otlp-http", "127.0.0.1:0", "--otlp-grpc", ""])
            .args(["--data-dir", dir.path().join("data").to_str().unwrap()])
            .args(["--monitors", rules.to_str().unwrap()])
            .args(&flags)
            .env("MONITOR_E2E_SECRET", SECRET)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(2),
            "evald could not run: {flags:?}: {stderr}"
        );
        assert!(stderr.contains("webhook \"hook\""), "{flags:?}: {stderr}");
        assert!(stderr.contains(want), "{flags:?}: {stderr}");
    }
    // A secret too short to sign with is refused too, before anything runs.
    let out = evald_cmd()
        .args(["serve", "--otlp-http", "127.0.0.1:0", "--otlp-grpc", ""])
        .args(["--data-dir", dir.path().join("data").to_str().unwrap()])
        .args(["--monitors", rules.to_str().unwrap()])
        .env("MONITOR_E2E_SECRET", "short")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("must be at least 16"), "{stderr}");
}
