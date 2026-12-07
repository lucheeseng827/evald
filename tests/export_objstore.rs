//! `evald export` and `serve --export-to` to a bucket (feature `objstore`, ROADMAP-0.6-1.0
//! §5.10 part 3), against a fake object store on loopback. The fake checks every request's
//! signature with its own implementation of Signature V4, from the request as it arrived, so a
//! request that is signed one way and sent another is refused.
#![cfg(feature = "objstore")]

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Output;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use hmac::{Hmac, Mac};
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};
use serde_json::Value;
use sha2::{Digest, Sha256};

use evald::{Store, StoreConfig};

const DAY: u64 = 86_400_000_000_000;
/// 2023-11-14 22:13:20 UTC: two days in the past, so a merge closes them.
const T0: u64 = 1_700_000_000_000_000_000;
const SECRET: &str = "fake-secret-of-the-test-store";

// ---- the fake object store ----

#[derive(Default)]
struct Objects {
    /// `bucket/key` → (body, generation).
    map: BTreeMap<String, (Vec<u8>, u64)>,
    next: u64,
    /// Every request: method, raw path and query, and the precondition headers it carried.
    log: Vec<String>,
}

/// An answer the fake gives instead of serving a request, to the next `left` requests whose
/// method is `method` and whose path and query hold `matching`.
struct Fault {
    method: Method,
    matching: String,
    left: usize,
    status: StatusCode,
    retry_after: Option<String>,
    /// Serve the request first, then answer this: a write that landed and an answer lost.
    after: bool,
    /// Answer 200 and then drop the connection partway through the body.
    cut_off: bool,
}

#[derive(Clone)]
struct Fake {
    objects: Arc<Mutex<Objects>>,
    gcs: bool,
    /// Another run commits the manifest just before this one's next update to it.
    race: Arc<AtomicBool>,
    faults: Arc<Mutex<Vec<Fault>>>,
}

impl Fake {
    fn keys(&self) -> Vec<String> {
        self.objects.lock().unwrap().map.keys().cloned().collect()
    }
    fn body(&self, key: &str) -> Option<Vec<u8>> {
        self.objects
            .lock()
            .unwrap()
            .map
            .get(key)
            .map(|(b, _)| b.clone())
    }
    fn insert(&self, key: &str, body: &[u8]) {
        let mut o = self.objects.lock().unwrap();
        o.next += 1;
        let g = o.next;
        o.map.insert(key.into(), (body.to_vec(), g));
    }
    fn log(&self) -> Vec<String> {
        self.objects.lock().unwrap().log.clone()
    }
    /// Answer the next `times` requests like it with `status` (and `Retry-After`, when given),
    /// after checking their signature and logging them, and without serving them.
    fn fail(
        &self,
        method: Method,
        matching: &str,
        times: usize,
        status: StatusCode,
        retry_after: Option<&str>,
    ) {
        self.faults.lock().unwrap().push(Fault {
            method,
            matching: matching.into(),
            left: times,
            status,
            retry_after: retry_after.map(str::to_string),
            after: false,
            cut_off: false,
        });
    }
    /// As [`Fake::fail`], but the request is served first: what the store did is done, and
    /// the client hears `status` instead.
    fn lose_answer(&self, method: Method, matching: &str, status: StatusCode) {
        self.faults.lock().unwrap().push(Fault {
            method,
            matching: matching.into(),
            left: 1,
            status,
            retry_after: Some("0".into()),
            after: true,
            cut_off: false,
        });
    }
    /// The next request like it is answered 200, and the connection is dropped partway through
    /// the body: headers that arrived, and an answer that did not.
    fn cut_off(&self, method: Method, matching: &str) {
        self.faults.lock().unwrap().push(Fault {
            method,
            matching: matching.into(),
            left: 1,
            status: StatusCode::OK,
            retry_after: None,
            after: false,
            cut_off: true,
        });
    }
    /// The logged requests that hold every one of `parts`.
    fn count(&self, parts: &[&str]) -> usize {
        self.log()
            .iter()
            .filter(|l| parts.iter().all(|p| l.contains(p)))
            .count()
    }
}

async fn fake(gcs: bool) -> (Fake, u16) {
    let f = Fake {
        objects: Arc::default(),
        gcs,
        race: Arc::default(),
        faults: Arc::default(),
    };
    let app = axum::Router::new().fallback(handle).with_state(f.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (f, port)
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let mut m = Hmac::<Sha256>::new_from_slice(key).unwrap();
    m.update(data.as_bytes());
    m.finalize().into_bytes().to_vec()
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

/// The canonical form a store computes itself, whatever the client sent: decoded, then every
/// byte but the unreserved ones (and `/` in a path) encoded again, in upper-case hex.
fn canonical(s: &str, path: bool) -> String {
    decode(s)
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            b'/' if path => "/".to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Signature V4 checked from the request as received: its raw path and query, the headers it
/// says it signed, and its body.
fn verify(
    f: &Fake,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<(), String> {
    let get = |k: &str| {
        headers
            .get(k)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
            .ok_or(format!("no {k} header"))
    };
    let auth = get("authorization")?;
    let (algorithm, prefix, service, terminator, hp) = if f.gcs {
        (
            "GOOG4-HMAC-SHA256",
            "GOOG4",
            "storage",
            "goog4_request",
            "x-goog-",
        )
    } else {
        ("AWS4-HMAC-SHA256", "AWS4", "s3", "aws4_request", "x-amz-")
    };
    let rest = auth
        .strip_prefix(&format!("{algorithm} "))
        .ok_or(format!("not {algorithm}: {auth}"))?;
    let field = |name: &str| {
        rest.split(", ")
            .find_map(|p| p.strip_prefix(&format!("{name}=")))
            .map(str::to_string)
            .ok_or(format!("no {name} in {auth}"))
    };
    let credential = field("Credential")?;
    let signed = field("SignedHeaders")?;
    let signature = field("Signature")?;
    let scope: Vec<&str> = credential.splitn(2, '/').collect();
    let scope = scope[1];
    let parts: Vec<&str> = scope.split('/').collect();
    if parts.len() != 4 || parts[2] != service || parts[3] != terminator {
        return Err(format!("scope {scope}"));
    }
    let payload = get(&format!("{hp}content-sha256"))?;
    if payload != hex::encode(Sha256::digest(body)) {
        return Err("the payload hash is not the body's".into());
    }
    let when = get(&format!("{hp}date"))?;
    let mut query: Vec<String> = uri
        .query()
        .unwrap_or("")
        .split('&')
        .filter(|q| !q.is_empty())
        .map(|q| {
            let (k, v) = q.split_once('=').unwrap_or((q, ""));
            format!("{}={}", canonical(k, false), canonical(v, false))
        })
        .collect();
    query.sort();
    let mut canonical_headers = String::new();
    for name in signed.split(';') {
        canonical_headers.push_str(&format!("{name}:{}\n", get(name)?.trim()));
    }
    let request = format!(
        "{method}\n{}\n{}\n{canonical_headers}\n{signed}\n{payload}",
        canonical(uri.path(), true),
        query.join("&")
    );
    let to_sign = format!(
        "{algorithm}\n{when}\n{scope}\n{}",
        hex::encode(Sha256::digest(request.as_bytes()))
    );
    let mut key = hmac(format!("{prefix}{SECRET}").as_bytes(), parts[0]);
    for p in &parts[1..] {
        key = hmac(&key, p);
    }
    if hex::encode(hmac(&key, &to_sign)) != signature {
        return Err(format!("signature mismatch over:\n{request}"));
    }
    Ok(())
}

fn xml_error(status: StatusCode, code: &str) -> Response {
    (
        status,
        format!("<Error><Code>{code}</Code><Message>{code}</Message></Error>"),
    )
        .into_response()
}

async fn handle(
    State(f): State<Fake>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(why) = verify(&f, &method, &uri, &headers, &body) {
        return (
            StatusCode::FORBIDDEN,
            format!("<Error><Code>SignatureDoesNotMatch</Code><Message>{why}</Message></Error>"),
        )
            .into_response();
    }
    let path = decode(uri.path().trim_start_matches('/'));
    let header = |k: &str| {
        headers
            .get(k)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let mut o = f.objects.lock().unwrap();
    let conditions: Vec<String> = ["if-none-match", "if-match", "x-goog-if-generation-match"]
        .iter()
        .filter_map(|k| header(k).map(|v| format!("{k}={v}")))
        .collect();
    o.log.push(format!(
        "{method} {}{}{} {}",
        uri.path(),
        if uri.query().is_some() { "?" } else { "" },
        uri.query().unwrap_or(""),
        conditions.join(",")
    ));
    let target = format!("{}?{}", uri.path(), uri.query().unwrap_or(""));
    let mut lost = None;
    if let Some(fault) = f
        .faults
        .lock()
        .unwrap()
        .iter_mut()
        .find(|x| x.left > 0 && x.method == method && target.contains(&x.matching))
    {
        fault.left -= 1;
        if fault.cut_off {
            let chunks: Vec<Result<Bytes, std::io::Error>> = vec![
                Ok(Bytes::from_static(b"{\"blocks\":")),
                Err(std::io::Error::other("the store went away")),
            ];
            // A pause before each part, so the headers and the first part are sent (flushed)
            // before the connection is dropped: the client has its answer's head, not its body.
            let parts = futures::StreamExt::then(futures::stream::iter(chunks), |c| async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                c
            });
            return Response::builder()
                .status(StatusCode::OK)
                .body(axum::body::Body::from_stream(parts))
                .unwrap();
        }
        let mut r = xml_error(fault.status, "SlowDown");
        if let Some(after) = &fault.retry_after {
            r.headers_mut()
                .insert("retry-after", after.parse().unwrap());
        }
        if !fault.after {
            return r;
        }
        lost = Some(r);
    }
    let (bucket, key) = path.split_once('/').unwrap_or((path.as_str(), ""));
    let version = |g: u64| {
        [
            ("etag", format!("\"v{g}\"")),
            ("x-goog-generation", g.to_string()),
        ]
    };
    let served = match method {
        Method::GET if key.is_empty() => {
            let prefix = uri
                .query()
                .unwrap_or("")
                .split('&')
                .find_map(|q| q.strip_prefix("prefix="))
                .map(decode)
                .unwrap_or_default();
            let full = format!("{bucket}/{prefix}");
            let keys: String = o
                .map
                .keys()
                .filter(|k| k.starts_with(&full))
                .map(|k| format!("<Contents><Key>{}</Key></Contents>", &k[bucket.len() + 1..]))
                .collect();
            (
                StatusCode::OK,
                format!("<ListBucketResult>{keys}</ListBucketResult>"),
            )
                .into_response()
        }
        Method::GET => match o.map.get(&path) {
            Some((b, g)) => {
                let mut r = (StatusCode::OK, b.clone()).into_response();
                for (k, v) in version(*g) {
                    r.headers_mut().insert(k, v.parse().unwrap());
                }
                r
            }
            None => xml_error(StatusCode::NOT_FOUND, "NoSuchKey"),
        },
        Method::PUT => {
            let mut current = o.map.get(&path).map(|(_, g)| *g);
            if path.ends_with("_evald_export.json")
                && current.is_some()
                && f.race.swap(false, Ordering::SeqCst)
            {
                // Another run's commit lands first.
                o.next += 1;
                let g = o.next;
                o.map.get_mut(&path).unwrap().1 = g;
                current = Some(g);
            }
            let refused = match (
                header("if-none-match"),
                header("if-match"),
                header("x-goog-if-generation-match"),
            ) {
                (Some(v), _, _) if v == "*" => current.is_some(),
                (_, Some(v), _) => current.map(|g| format!("\"v{g}\"")) != Some(v),
                (_, _, Some(v)) => current.unwrap_or(0).to_string() != v,
                _ => false,
            };
            if refused {
                return xml_error(StatusCode::PRECONDITION_FAILED, "PreconditionFailed");
            }
            o.next += 1;
            let g = o.next;
            o.map.insert(path, (body.to_vec(), g));
            let mut r = StatusCode::OK.into_response();
            for (k, v) in version(g) {
                r.headers_mut().insert(k, v.parse().unwrap());
            }
            r
        }
        // S3 answers 204 for a key that is not there; GCS answers 404.
        Method::DELETE => match o.map.remove(&path) {
            None if f.gcs => xml_error(StatusCode::NOT_FOUND, "NoSuchKey"),
            _ => StatusCode::NO_CONTENT.into_response(),
        },
        _ => xml_error(StatusCode::METHOD_NOT_ALLOWED, "MethodNotAllowed"),
    };
    lost.unwrap_or(served)
}

// ---- the store, and the binary ----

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

async fn flush(store: &Store, batch: Vec<evald::model::NormalizedSpan>) {
    store.ingest_batch(batch, &[]).await.unwrap();
    store.seal_now().await.unwrap();
    store.compact_now().await.unwrap();
}

fn s3_env(port: u16) -> Vec<(&'static str, String)> {
    vec![
        ("AWS_ACCESS_KEY_ID", "test-access-id".into()),
        ("AWS_SECRET_ACCESS_KEY", SECRET.into()),
        ("AWS_REGION", "eu-west-1".into()),
        ("AWS_ENDPOINT_URL", format!("http://127.0.0.1:{port}")),
    ]
}

fn gcs_env(port: u16) -> Vec<(&'static str, String)> {
    vec![
        ("EVALD_GCS_HMAC_ACCESS_ID", "GOOGTESTACCESSID".into()),
        ("EVALD_GCS_HMAC_SECRET", SECRET.into()),
        ("EVALD_GCS_ENDPOINT", format!("http://127.0.0.1:{port}")),
    ]
}

/// The binary with `env`, and with no `EVALD_*` or `AWS_*` variable from the test's own.
async fn evald(args: Vec<String>, env: Vec<(&'static str, String)>) -> Output {
    tokio::task::spawn_blocking(move || {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_evald"));
        for (k, _) in std::env::vars() {
            if k.starts_with("EVALD_") || k.starts_with("AWS_") {
                cmd.env_remove(k);
            }
        }
        cmd.envs(env).args(args).output().unwrap()
    })
    .await
    .unwrap()
}

fn export_args(data: &Path, to: &str, before: &[&str]) -> Vec<String> {
    let mut args: Vec<String> = before.iter().map(|s| s.to_string()).collect();
    args.extend(
        [
            "export",
            "--data-dir",
            &data.display().to_string(),
            "--to",
            to,
            "--grace-secs",
            "0",
            "--json",
        ]
        .map(String::from),
    );
    args
}

async fn export(data: &Path, to: &str, env: Vec<(&'static str, String)>) -> Value {
    let out = evald(export_args(data, to, &[]), env).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

async fn export_fails(
    data: &Path,
    to: &str,
    before: &[&str],
    env: Vec<(&'static str, String)>,
) -> String {
    let out = evald(export_args(data, to, before), env).await;
    assert!(
        !out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The egress ledger's export records: (outcome, method, count).
async fn ledger(data: &Path) -> Vec<(String, String, i64)> {
    let store = open(data);
    let r = evald::sql::query(
        &store,
        "SELECT attr(raw_attributes_json, 'evald.egress.outcome') AS outcome, \
         attr(raw_attributes_json, 'http.request.method') AS method, count(*) AS n \
         FROM spans WHERE service_name = 'evald.egress' \
         AND attr(raw_attributes_json, 'evald.egress.purpose') = 'export' \
         GROUP BY 1, 2 ORDER BY 1, 2",
        100,
    )
    .await
    .unwrap();
    r.rows
        .iter()
        .map(|row| {
            (
                row["outcome"].as_str().unwrap().to_string(),
                row["method"].as_str().unwrap().to_string(),
                row["n"].as_i64().unwrap(),
            )
        })
        .collect()
}

fn manifest(f: &Fake, key: &str) -> Value {
    serde_json::from_slice(&f.body(key).expect("a manifest")).unwrap()
}

// ---- the tests ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bucket_gets_the_cold_tier_by_day_each_span_once_and_every_request_is_in_the_ledger() {
    let (f, port) = fake(false).await;
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    {
        let store = open(&data);
        flush(&store, spans(0..20, T0)).await;
        flush(&store, spans(20..30, T0 + DAY)).await;
    }
    let to = "s3://archive/evald/prod";
    let r = export(&data, to, s3_env(port)).await;
    assert_eq!(
        (r["exported"].as_u64(), r["total_rows"].as_u64()),
        (Some(2), Some(30)),
        "{r}"
    );
    let keys = f.keys();
    let blocks: Vec<&String> = keys.iter().filter(|k| k.ends_with(".parquet")).collect();
    assert_eq!(blocks.len(), 2, "{keys:?}");
    assert!(
        blocks[0].starts_with("archive/evald/prod/spans/dt=2023-11-14/"),
        "{keys:?}"
    );
    assert!(
        blocks[1].starts_with("archive/evald/prod/spans/dt=2023-11-15/"),
        "{keys:?}"
    );
    // Each object is the block, byte for byte, as the manifest records it.
    let m = manifest(&f, "archive/evald/prod/_evald_export.json");
    for (rel, e) in m["blocks"].as_object().unwrap() {
        let body = f
            .body(&format!(
                "archive/evald/prod/{}",
                e["path"].as_str().unwrap()
            ))
            .unwrap();
        assert_eq!(body, std::fs::read(data.join(rel)).unwrap());
        assert_eq!(
            e["sha256"].as_str().unwrap(),
            hex::encode(Sha256::digest(&body))
        );
    }
    // The manifest was created only if absent, then updated only if unchanged.
    let log = f.log();
    let manifest_puts: Vec<&String> = log
        .iter()
        .filter(|l| l.starts_with("PUT") && l.contains("_evald_export.json"))
        .collect();
    assert!(manifest_puts[0].ends_with("if-none-match=*"), "{log:#?}");
    assert!(
        manifest_puts[1..]
            .iter()
            .all(|l| l.contains("if-match=\"v")),
        "{log:#?}"
    );
    // Every request is in the store's egress ledger, as the fake saw it.
    let recorded: i64 = ledger(&data).await.iter().map(|(_, _, n)| n).sum();
    assert_eq!(recorded as usize, log.len(), "{log:#?}");

    // Nothing new: nothing written but the manifest's run stamp.
    let r = export(&data, to, s3_env(port)).await;
    assert_eq!(r["exported"], 0, "{r}");

    // The store merges the first day's blocks with a late one; the bucket gets the merge and
    // loses the inputs, so it holds each span once.
    {
        let store = open(&data);
        flush(&store, spans(30..35, T0 + 5)).await;
        let merged = store
            .merge_now(evald::store::MergeScope::Full, false)
            .await
            .unwrap();
        assert!(merged.merges >= 1, "{merged:?}");
    }
    let r = export(&data, to, s3_env(port)).await;
    assert_eq!(
        r["retired"], 1,
        "the first day's block, replaced by the merge: {r}"
    );
    let m = manifest(&f, "archive/evald/prod/_evald_export.json");
    // By partition: the two test days hold their 35 spans once each. The earlier runs' ledger
    // records are spans too, flushed with the late block, and exported as the cold tier they
    // are part of, under today's partition.
    let mut by_day: BTreeMap<String, u64> = BTreeMap::new();
    for e in m["blocks"].as_object().unwrap().values() {
        let day = e["path"]
            .as_str()
            .unwrap()
            .split('/')
            .nth(1)
            .unwrap()
            .to_string();
        *by_day.entry(day).or_default() += e["rows"].as_u64().unwrap();
    }
    assert_eq!(by_day.remove("dt=2023-11-14"), Some(25), "{by_day:?}");
    assert_eq!(by_day.remove("dt=2023-11-15"), Some(10), "{by_day:?}");
    let today = format!("dt={}", chrono::Utc::now().format("%Y-%m-%d"));
    assert!(
        by_day.keys().all(|d| *d == today) && by_day.values().sum::<u64>() > 0,
        "the ledger's own spans, from the earlier runs: {by_day:?}"
    );
    let mut listed: Vec<String> = m["blocks"]
        .as_object()
        .unwrap()
        .values()
        .map(|e| format!("archive/evald/prod/{}", e["path"].as_str().unwrap()))
        .collect();
    listed.sort();
    let held: Vec<String> = f
        .keys()
        .into_iter()
        .filter(|k| k.ends_with(".parquet"))
        .collect();
    assert_eq!(
        held, listed,
        "the bucket holds what the manifest lists, and nothing else"
    );
    assert!(m["pending_deletes"].as_array().unwrap().is_empty());
    let deletes = ledger(&data)
        .await
        .iter()
        .find(|(o, m, _)| o == "ok" && m == "DELETE")
        .map(|(_, _, n)| *n);
    assert_eq!(
        deletes,
        r["retired"].as_i64(),
        "each delete is in the ledger"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bucket_is_the_export_s_alone_and_one_run_at_a_time_writes_it() {
    let (f, port) = fake(false).await;
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    {
        let store = open(&data);
        flush(&store, spans(0..10, T0)).await;
        flush(&store, spans(10..20, T0 + 1_000_000)).await;
    }
    // A prefix that holds an object and no manifest is not the export's.
    f.insert("archive/shared/notes.csv", b"a,b\n");
    let err = export_fails(&data, "s3://archive/shared", &[], s3_env(port)).await;
    assert!(
        err.contains("holds objects and no _evald_export.json"),
        "{err}"
    );
    assert_eq!(
        f.keys(),
        vec!["archive/shared/notes.csv".to_string()],
        "nothing written"
    );
    assert_eq!(f.body("archive/shared/notes.csv").unwrap(), b"a,b\n");

    // Another prefix in the same bucket is.
    let to = "s3://archive/evald";
    let r = export(&data, to, s3_env(port)).await;
    assert_eq!(r["total_blocks"], 2, "{r}");
    let inputs: Vec<String> = f
        .keys()
        .into_iter()
        .filter(|k| k.starts_with("archive/evald/") && k.ends_with(".parquet"))
        .collect();

    // A merge makes deletes due. Another run commits first: this one stops at its commit, and
    // deletes nothing on the strength of a manifest it did not write.
    {
        let store = open(&data);
        store
            .merge_now(evald::store::MergeScope::Full, false)
            .await
            .unwrap();
    }
    f.race.store(true, Ordering::SeqCst);
    let err = export_fails(&data, to, &[], s3_env(port)).await;
    assert!(
        err.contains("another export changed _evald_export.json"),
        "{err}"
    );
    for k in &inputs {
        assert!(
            f.body(k).is_some(),
            "{k} was deleted by a run that lost the race"
        );
    }
    // The next run carries on, and makes the deletes.
    let r = export(&data, to, s3_env(port)).await;
    assert_eq!(r["retired"], 2, "{r}");
    for k in &inputs {
        assert!(f.body(k).is_none(), "{k} is still there");
    }

    // Under --offline the door refuses before anything connects, and says so in the ledger.
    let sent = f.log().len();
    let err = export_fails(&data, to, &["--offline"], s3_env(port)).await;
    assert!(err.contains("--offline"), "{err}");
    assert_eq!(f.log().len(), sent, "nothing reached the store");
    let refused: Vec<_> = ledger(&data)
        .await
        .into_iter()
        .filter(|(o, _, _)| o == "refused")
        .collect();
    assert_eq!(refused, vec![("refused".to_string(), "GET".to_string(), 1)]);

    // Without credentials, the run names the variable it needs and sends nothing.
    let mut env = s3_env(port);
    env.retain(|(k, _)| *k != "AWS_SECRET_ACCESS_KEY");
    let err = export_fails(&data, to, &[], env).await;
    assert!(err.contains("AWS_SECRET_ACCESS_KEY is not set"), "{err}");
    assert_eq!(f.log().len(), sent);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gcs_takes_the_export_signed_with_an_hmac_key_on_generation_preconditions() {
    let (f, port) = fake(true).await;
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    {
        let store = open(&data);
        flush(&store, spans(0..10, T0)).await;
    }
    let r = export(&data, "gs://archive", gcs_env(port)).await;
    assert_eq!(
        (r["exported"].as_u64(), r["total_rows"].as_u64()),
        (Some(1), Some(10)),
        "{r}"
    );
    assert!(f.keys().contains(&"archive/_evald_export.json".to_string()));
    let log = f.log();
    let manifest_puts: Vec<&String> = log
        .iter()
        .filter(|l| l.starts_with("PUT") && l.contains("_evald_export.json"))
        .collect();
    assert!(
        manifest_puts[0].ends_with("x-goog-if-generation-match=0"),
        "{log:#?}"
    );
    assert!(
        manifest_puts[1..]
            .iter()
            .all(|l| l.contains("x-goog-if-generation-match=") && !l.ends_with("=0")),
        "{log:#?}"
    );
    let r = export(&data, "gs://archive", gcs_env(port)).await;
    assert_eq!(r["exported"], 0, "{r}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn serve_exports_on_its_schedule_and_the_cli_points_to_it() {
    let (f, port) = fake(false).await;
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    {
        let store = open(&data);
        flush(&store, spans(0..10, T0)).await;
    }
    // A server that could never export stops at startup, naming what it needs.
    let mut env = s3_env(port);
    env.retain(|(k, _)| *k != "AWS_SECRET_ACCESS_KEY");
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_evald"));
    for (k, _) in std::env::vars() {
        if k.starts_with("EVALD_") || k.starts_with("AWS_") {
            cmd.env_remove(k);
        }
    }
    let mut child = cmd
        .envs(env)
        .args([
            "serve",
            "--otlp-http",
            "127.0.0.1:0",
            "--otlp-grpc",
            "",
            "--data-dir",
        ])
        .arg(&data)
        .args(["--export-to", "s3://archive/evald"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if std::time::Instant::now() > deadline {
            child.kill().unwrap();
            panic!("serve started without the bucket's credentials");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let mut stderr = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr).unwrap();
    assert_eq!(status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("AWS_SECRET_ACCESS_KEY is not set"),
        "{stderr}"
    );
    assert!(f.log().is_empty(), "nothing was sent");

    let env: Vec<(&str, String)> = s3_env(port);
    let env_refs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let mut server = common::Server::start_with_env(
        env!("CARGO_BIN_EXE_evald"),
        &data,
        dir.path().join("serve.log"),
        1_000,
        3_600,
        &[
            "--export-to",
            "s3://archive/evald",
            "--export-every",
            "1",
            "--export-grace-secs",
            "0",
        ],
        &env_refs,
    )
    .unwrap_or_else(|e| panic!("{e}"));

    // The first run is at start.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !f.keys().iter().any(|k| k.ends_with(".parquet")) {
        assert!(
            std::time::Instant::now() < deadline,
            "nothing exported\n{}",
            server.stderr_tail()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // While serve holds the store, the CLI cannot record its requests, and says where to go.
    let err = export_fails(&data, "s3://archive/evald", &[], s3_env(port)).await;
    assert!(
        err.contains("serve --export-to s3://archive/evald"),
        "{err}"
    );

    // The server recorded its requests in its own ledger.
    let sql = serde_json::json!({
        "sql": "SELECT count(*) AS n FROM spans WHERE service_name = 'evald.egress' \
                AND attr(raw_attributes_json, 'evald.egress.purpose') = 'export'"
    })
    .to_string();
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let (code, resp) = tokio::task::block_in_place(|| {
            common::request(server.port, "POST", "/v1/sql", &sql).unwrap()
        });
        assert_eq!(code, 200, "{resp}");
        // The raw response: the JSON is the body, after the headers.
        let body = resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
        let n = serde_json::from_str::<Value>(body).unwrap()["rows"][0]["n"]
            .as_i64()
            .unwrap_or(0);
        if n > 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no export in the ledger: {body}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    server.kill9();
}

// ---- retries ----

/// A store that throttles or is briefly unwell gets the same request again: the manifest's GET,
/// the LIST, a block's PUT and a DELETE. Every try is in the ledger.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn transient_answers_are_tried_again_and_every_try_is_in_the_ledger() {
    let (f, port) = fake(false).await;
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    {
        let store = open(&data);
        flush(&store, spans(0..20, T0)).await;
        flush(&store, spans(20..30, T0 + DAY)).await;
    }
    let to = "s3://archive/evald/retry";
    // Each fails once, and the store says to try again at once.
    let now = Some("0");
    f.fail(
        Method::GET,
        "_evald_export.json",
        1,
        StatusCode::INTERNAL_SERVER_ERROR,
        now,
    );
    f.fail(
        Method::GET,
        "list-type=2",
        1,
        StatusCode::TOO_MANY_REQUESTS,
        now,
    );
    f.fail(
        Method::PUT,
        ".parquet",
        1,
        StatusCode::SERVICE_UNAVAILABLE,
        now,
    );
    let r = export(&data, to, s3_env(port)).await;
    assert_eq!(
        (r["exported"].as_u64(), r["total_rows"].as_u64()),
        (Some(2), Some(30)),
        "{r}"
    );
    let log = f.log();
    assert_eq!(f.count(&["GET", "_evald_export.json"]), 2, "{log:#?}");
    assert_eq!(f.count(&["list-type=2"]), 2, "{log:#?}");
    assert_eq!(
        f.count(&["PUT", ".parquet"]),
        3,
        "two blocks, one sent twice: {log:#?}"
    );
    // Each block landed whole, as the manifest records it.
    let m = manifest(&f, "archive/evald/retry/_evald_export.json");
    for (rel, e) in m["blocks"].as_object().unwrap() {
        let key = format!("archive/evald/retry/{}", e["path"].as_str().unwrap());
        assert_eq!(
            f.body(&key).unwrap(),
            std::fs::read(data.join(rel)).unwrap()
        );
    }

    // A merge retires the first day's block; its DELETE fails once and is sent again.
    {
        let store = open(&data);
        flush(&store, spans(30..35, T0 + 5)).await;
        let merged = store
            .merge_now(evald::store::MergeScope::Full, false)
            .await
            .unwrap();
        assert!(merged.merges >= 1, "{merged:?}");
    }
    f.fail(Method::DELETE, ".parquet", 1, StatusCode::BAD_GATEWAY, now);
    let r = export(&data, to, s3_env(port)).await;
    assert_eq!(r["retired"], 1, "{r}");
    assert_eq!(f.count(&["DELETE"]), 2, "{:#?}", f.log());

    // Every try, the failed ones included, is a ledger record of its own.
    let recorded: i64 = ledger(&data).await.iter().map(|(_, _, n)| n).sum();
    assert_eq!(recorded as usize, f.log().len(), "{:#?}", f.log());
}

/// The manifest's PUT is sent once, whether it creates the manifest or commits to it: a repeat
/// of a write that landed would fail its own precondition. The run stops, and the next one
/// carries on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_manifest_put_is_sent_once_and_the_next_run_carries_on() {
    let (f, port) = fake(false).await;
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    {
        let store = open(&data);
        flush(&store, spans(0..10, T0)).await;
    }
    let to = "s3://archive/evald/once";
    let manifest_puts = || f.count(&["PUT", "_evald_export.json"]);

    // Creating it.
    f.fail(
        Method::PUT,
        "_evald_export.json",
        1,
        StatusCode::SERVICE_UNAVAILABLE,
        Some("0"),
    );
    let err = export_fails(&data, to, &[], s3_env(port)).await;
    assert!(err.contains("503"), "{err}");
    assert_eq!(manifest_puts(), 1, "{:#?}", f.log());
    assert_eq!(f.count(&["PUT", ".parquet"]), 0, "stopped before any block");
    let r = export(&data, to, s3_env(port)).await;
    assert_eq!(r["exported"], 1, "{r}");

    // Committing to it.
    {
        let store = open(&data);
        flush(&store, spans(10..20, T0 + DAY)).await;
    }
    let before = manifest_puts();
    f.fail(
        Method::PUT,
        "_evald_export.json",
        1,
        StatusCode::SERVICE_UNAVAILABLE,
        Some("0"),
    );
    let err = export_fails(&data, to, &[], s3_env(port)).await;
    assert!(err.contains("503"), "{err}");
    assert_eq!(manifest_puts() - before, 1, "{:#?}", f.log());
    // The next run sends again what the stopped one sent (and the ledger's own spans, which
    // are in the store too), and commits every block.
    let r = export(&data, to, s3_env(port)).await;
    assert!(r["exported"].as_u64().unwrap() >= 1, "{r}");
    let m = manifest(&f, "archive/evald/once/_evald_export.json");
    assert_eq!(
        m["blocks"].as_object().unwrap().len() as u64,
        r["total_blocks"].as_u64().unwrap(),
        "{m}"
    );
}

/// Three tries and no more, 1 s and then 2 s apart when the store names no wait. The run stops
/// naming the tries, and the next run recovers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_that_keeps_failing_stops_the_run_after_three_tries() {
    let (f, port) = fake(true).await;
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    {
        let store = open(&data);
        flush(&store, spans(0..10, T0)).await;
    }
    let to = "gs://archive/evald/stuck";
    f.fail(
        Method::PUT,
        ".parquet",
        3,
        StatusCode::SERVICE_UNAVAILABLE,
        None,
    );
    let started = std::time::Instant::now();
    let err = export_fails(&data, to, &[], gcs_env(port)).await;
    assert!(
        started.elapsed() >= Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert!(
        err.contains("503") && err.contains("after 3 tries"),
        "{err}"
    );
    assert_eq!(f.count(&["PUT", ".parquet"]), 3, "{:#?}", f.log());
    let recorded: i64 = ledger(&data).await.iter().map(|(_, _, n)| n).sum();
    assert_eq!(recorded as usize, f.log().len(), "{:#?}", f.log());

    let r = export(&data, to, gcs_env(port)).await;
    assert_eq!(r["exported"], 1, "{r}");
}

/// A store nothing answers for: three tries, each an error in the ledger, then the run stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_store_that_cannot_be_reached_is_tried_three_times() {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    {
        let store = open(&data);
        flush(&store, spans(0..10, T0)).await;
    }
    let err = export_fails(&data, "s3://archive/evald/gone", &[], s3_env(port)).await;
    assert!(err.contains("after 3 tries"), "{err}");
    assert_eq!(
        ledger(&data).await,
        [("error".to_string(), "GET".to_string(), 3)]
    );
}

/// A DELETE the store carried out but whose answer was lost is sent again, and the 404 GCS then
/// answers counts as done: the run goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delete_whose_answer_was_lost_is_done_when_sent_again() {
    let (f, port) = fake(true).await;
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    {
        let store = open(&data);
        flush(&store, spans(0..20, T0)).await;
        flush(&store, spans(20..30, T0 + DAY)).await;
    }
    let to = "gs://archive/evald/lost";
    let r = export(&data, to, gcs_env(port)).await;
    assert_eq!(r["exported"], 2, "{r}");
    let retiring: Vec<String> = f
        .keys()
        .into_iter()
        .filter(|k| k.contains("dt=2023-11-14") && k.ends_with(".parquet"))
        .collect();
    assert_eq!(retiring.len(), 1, "{retiring:?}");
    {
        let store = open(&data);
        flush(&store, spans(30..35, T0 + 5)).await;
        let merged = store
            .merge_now(evald::store::MergeScope::Full, false)
            .await
            .unwrap();
        assert!(merged.merges >= 1, "{merged:?}");
    }
    f.lose_answer(Method::DELETE, ".parquet", StatusCode::SERVICE_UNAVAILABLE);
    let r = export(&data, to, gcs_env(port)).await;
    assert_eq!(r["retired"], 1, "{r}");
    assert_eq!(f.count(&["DELETE"]), 2, "{:#?}", f.log());
    assert!(f.body(&retiring[0]).is_none(), "the retired block is gone");
}

/// An answer whose headers arrived and whose body did not (the connection dropped mid-body) is
/// a failed try like any other: the request is sent again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_cut_off_mid_body_is_tried_again() {
    let (f, port) = fake(false).await;
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    {
        let store = open(&data);
        flush(&store, spans(0..10, T0)).await;
    }
    f.cut_off(Method::GET, "_evald_export.json");
    let r = export(&data, "s3://archive/evald/cut", s3_env(port)).await;
    assert_eq!(r["exported"], 1, "{r}");
    assert_eq!(f.count(&["GET", "_evald_export.json"]), 2, "{:#?}", f.log());
    let recorded: i64 = ledger(&data).await.iter().map(|(_, _, n)| n).sum();
    assert_eq!(recorded as usize, f.log().len(), "{:#?}", f.log());
}
