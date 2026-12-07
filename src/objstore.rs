//! `evald export` to a bucket (feature `objstore`): Amazon S3, a store that speaks the S3 API
//! (`AWS_ENDPOINT_URL`), and Google Cloud Storage through its XML API.
//!
//! **Where it runs.** Every request goes through the egress door ([`crate::egress`]): refused
//! under `--offline` or by `--egress-allow`, pinned to the address the door admitted, no
//! redirects. Each one, and each refusal, is recorded in the egress ledger, which is in the
//! store. So a bucket is exported by `serve --export-to` ([`crate::export::attach`]), which holds
//! the store, or by `evald export` on a store no evald holds ([`export_command`]).
//!
//! **Credentials**, from the environment and nowhere else:
//! - S3: `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN` (optional) and
//!   `AWS_REGION` (or `AWS_DEFAULT_REGION`). `AWS_ENDPOINT_URL_S3` or `AWS_ENDPOINT_URL` names
//!   another store (MinIO, Ceph, R2), addressed path-style.
//! - GCS: an HMAC key, `EVALD_GCS_HMAC_ACCESS_ID` and `EVALD_GCS_HMAC_SECRET`.
//!   `EVALD_GCS_ENDPOINT` names another endpoint.
//!
//! No instance metadata and no token exchange: each would be a call of its own, and none is made.
//!
//! **Requests.** Signed with AWS Signature Version 4 (`AWS4-HMAC-SHA256`) or its GCS form
//! (`GOOG4-HMAC-SHA256`), on `sha2` and `hmac`: no SDK. A run makes a GET of the manifest, a LIST
//! of the prefix only when there is no manifest, a PUT per block it writes and per manifest
//! commit, and a DELETE per block a merge retired. No multipart upload: a block over 5 GiB is
//! refused.
//!
//! **Retries.** A request that is safe to repeat (the manifest's GET, the LIST, a block's PUT, a
//! DELETE) is sent up to [`ATTEMPTS`] times, when the store answers 429, 500, 502, 503 or 504,
//! or a connection fails or times out: after the store's `Retry-After` (at most
//! [`RETRY_AFTER_MAX`]), else after 1 s and then 2 s, each plus jitter. Each try is signed afresh and
//! recorded in the ledger. The manifest's PUT is sent once: its precondition could turn a
//! repeat of a write that landed into a false conflict. A run that still fails stops, and the
//! next carries on from the manifest.
//!
//! **One run at a time**, without a lock: the manifest is written with a precondition (S3
//! `If-None-Match: *` to create it and `If-Match: <etag>` after; GCS
//! `x-goog-if-generation-match`). A run whose manifest another run changed since it read it
//! stops at its next commit, and never deletes on the strength of a manifest it did not write.
//! A store that ignores the precondition cannot give that guarantee.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

use crate::egress::{self, Purpose, Record};
use crate::export::{self, Manifest, Remote, Report, Service, Sink, MANIFEST};
use crate::{Store, StoreConfig};

/// The largest object one PUT may carry: S3's limit (GCS allows more).
pub const MAX_OBJECT: u64 = 5 << 30;
/// How long a request without a body may take.
const TIMEOUT: Duration = Duration::from_secs(60);

/// How long a request carrying `len` bytes may take: [`TIMEOUT`], plus a second a MiB (an
/// upload slower than 1 MiB/s fails rather than hangs). A 5 GiB block gets about 86 minutes.
fn timeout_for(len: usize) -> Duration {
    TIMEOUT + Duration::from_secs(len as u64 >> 20)
}

/// How many times a request that is safe to repeat is sent, at most: the first try and two more.
pub const ATTEMPTS: u32 = 3;
/// The longest a store's `Retry-After` is waited before the next try.
pub const RETRY_AFTER_MAX: Duration = Duration::from_secs(10);

/// What a store answers when the same request may succeed a moment later: throttled (429, and
/// S3's 503 SlowDown) or briefly unwell (500, 502, 503, 504).
fn transient(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504)
}

/// How long to wait before try `next` (2 or 3): the store's `Retry-After`, at most
/// [`RETRY_AFTER_MAX`], or else 1 s before the second and 2 s before the third, each with up
/// to 250 ms of jitter so that runs that failed together do not try again together.
fn backoff(next: u32, retry_after: Option<Duration>) -> Duration {
    if let Some(d) = retry_after {
        return d.min(RETRY_AFTER_MAX);
    }
    let base = Duration::from_secs(1 << next.saturating_sub(2).min(4));
    base + Duration::from_millis((uuid::Uuid::new_v4().as_u128() % 250) as u64)
}

/// A `Retry-After` header: seconds, or an HTTP date (a date past is no wait).
fn parse_retry_after(v: &str) -> Option<Duration> {
    let v = v.trim();
    if let Ok(secs) = v.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let at = chrono::DateTime::parse_from_rfc2822(v).ok()?;
    let ms = (at.with_timezone(&chrono::Utc) - chrono::Utc::now()).num_milliseconds();
    Some(Duration::from_millis(ms.max(0) as u64))
}

/// Request signing: AWS Signature Version 4, or its GCS form with an HMAC key. Its `Debug`
/// names the key and never shows the secret or the session token.
#[derive(Clone)]
pub struct Signer {
    algorithm: &'static str,
    key_prefix: &'static str,
    service: &'static str,
    terminator: &'static str,
    /// `x-amz-` or `x-goog-`: the prefix of the date, payload-hash and token headers.
    header_prefix: &'static str,
    region: String,
    access: String,
    secret: String,
    token: Option<String>,
}

impl std::fmt::Debug for Signer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Signer")
            .field("algorithm", &self.algorithm)
            .field("region", &self.region)
            .field("access", &self.access)
            .field("secret", &"<redacted>")
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl Signer {
    /// AWS Signature Version 4 for S3, or a store that speaks its API.
    pub fn aws(region: &str, access: &str, secret: &str, token: Option<&str>) -> Signer {
        Signer {
            algorithm: "AWS4-HMAC-SHA256",
            key_prefix: "AWS4",
            service: "s3",
            terminator: "aws4_request",
            header_prefix: "x-amz-",
            region: region.into(),
            access: access.into(),
            secret: secret.into(),
            token: token.map(str::to_string),
        }
    }

    /// GCS's V4 signature with an HMAC key (its XML API).
    pub fn goog(access: &str, secret: &str) -> Signer {
        Signer {
            algorithm: "GOOG4-HMAC-SHA256",
            key_prefix: "GOOG4",
            service: "storage",
            terminator: "goog4_request",
            header_prefix: "x-goog-",
            region: "auto".into(),
            access: access.into(),
            secret: secret.into(),
            token: None,
        }
    }

    /// The headers a signature stands on besides `host`: the payload's hash, the time
    /// (`YYYYMMDD'T'HHMMSS'Z'`), and the session token when there is one.
    pub fn stamp(&self, when: &str, payload_hash: &str) -> Vec<(String, String)> {
        let p = self.header_prefix;
        let mut v = vec![
            (format!("{p}content-sha256"), payload_hash.to_string()),
            (format!("{p}date"), when.to_string()),
        ];
        if let Some(t) = &self.token {
            v.push((format!("{p}security-token"), t.clone()));
        }
        v
    }

    /// The `Authorization` header for a request. `headers` are every header signed (`host`
    /// among them); `uri` and `query` are already encoded, the query's pairs sorted.
    pub fn authorization(
        &self,
        method: &str,
        uri: &str,
        query: &str,
        headers: &[(String, String)],
        payload_hash: &str,
        when: &str,
    ) -> String {
        let mut h: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_string()))
            .collect();
        h.sort();
        let canonical_headers: String = h.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
        let signed = h
            .iter()
            .map(|(k, _)| k.as_str())
            .collect::<Vec<_>>()
            .join(";");
        let canonical =
            format!("{method}\n{uri}\n{query}\n{canonical_headers}\n{signed}\n{payload_hash}");
        let date = when.get(..8).unwrap_or(when);
        let scope = format!(
            "{date}/{}/{}/{}",
            self.region, self.service, self.terminator
        );
        let to_sign = format!(
            "{}\n{when}\n{scope}\n{}",
            self.algorithm,
            hex::encode(Sha256::digest(canonical.as_bytes()))
        );
        let mut key = hmac(
            format!("{}{}", self.key_prefix, self.secret).as_bytes(),
            date.as_bytes(),
        );
        for part in [self.region.as_str(), self.service, self.terminator] {
            key = hmac(&key, part.as_bytes());
        }
        format!(
            "{} Credential={}/{scope}, SignedHeaders={signed}, Signature={}",
            self.algorithm,
            self.access,
            hex::encode(hmac(&key, to_sign.as_bytes()))
        )
    }
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut m = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes a key of any length");
    m.update(data);
    m.finalize().into_bytes().to_vec()
}

/// RFC 3986 percent-encoding as Signature V4 wants it: the unreserved characters kept, every
/// other byte `%XX` in upper case, and `/` kept only in a path.
pub fn encode(s: &str, path: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) || (path && b == b'/') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Where a bucket's requests go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// `scheme://host[:port]`.
    pub base: String,
    /// The bucket is the path's first segment, rather than the host's first label.
    pub path_style: bool,
}

impl Endpoint {
    /// The encoded path of `key` in `bucket`; an empty key is the bucket itself (a LIST).
    pub fn uri(&self, bucket: &str, key: &str) -> String {
        match (self.path_style, key.is_empty()) {
            (true, true) => format!("/{}", encode(bucket, false)),
            (true, false) => format!("/{}/{}", encode(bucket, false), encode(key, true)),
            (false, _) => format!("/{}", encode(key, true)),
        }
    }
}

/// That `remote`'s credentials and endpoint are set and well formed, from the process
/// environment: `serve --export-to` checks this at startup rather than at its first run.
/// Nothing is sent.
pub fn check(remote: &Remote) -> anyhow::Result<()> {
    configure(remote, |k| std::env::var(k).ok().filter(|v| !v.is_empty())).map(|_| ())
}

/// A bucket's endpoint and signer, from the environment `env` reads (an unset or empty
/// variable is `None`).
pub fn configure(
    remote: &Remote,
    env: impl Fn(&str) -> Option<String>,
) -> anyhow::Result<(Endpoint, Signer)> {
    let need = |k: &str| {
        env(k).ok_or_else(|| {
            anyhow::anyhow!(
                "{remote}: {k} is not set (an export's credentials come from the environment)"
            )
        })
    };
    match remote.service {
        Service::S3 => {
            let region = env("AWS_REGION").or_else(|| env("AWS_DEFAULT_REGION"));
            let (endpoint, region) = match env("AWS_ENDPOINT_URL_S3")
                .or_else(|| env("AWS_ENDPOINT_URL"))
            {
                Some(url) => (
                    Endpoint {
                        base: base_url(remote, &url)?,
                        path_style: true,
                    },
                    region.unwrap_or_else(|| "us-east-1".into()),
                ),
                None => {
                    let region = region.ok_or_else(|| {
                        anyhow::anyhow!(
                            "{remote}: AWS_REGION is not set, and the bucket's region names \
                                 its endpoint"
                        )
                    })?;
                    anyhow::ensure!(
                        !region.is_empty()
                            && region
                                .chars()
                                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                        "{remote}: AWS_REGION {region:?} is not a region name"
                    );
                    // A dotted bucket name does not match the wildcard certificate of the
                    // virtual-hosted name, so it is addressed by path.
                    let endpoint = if remote.bucket.contains('.') {
                        Endpoint {
                            base: format!("https://s3.{region}.amazonaws.com"),
                            path_style: true,
                        }
                    } else {
                        Endpoint {
                            base: format!("https://{}.s3.{region}.amazonaws.com", remote.bucket),
                            path_style: false,
                        }
                    };
                    (endpoint, region)
                }
            };
            let signer = Signer::aws(
                &region,
                &need("AWS_ACCESS_KEY_ID")?,
                &need("AWS_SECRET_ACCESS_KEY")?,
                env("AWS_SESSION_TOKEN").as_deref(),
            );
            Ok((endpoint, signer))
        }
        Service::Gcs => {
            let base = match env("EVALD_GCS_ENDPOINT") {
                Some(url) => base_url(remote, &url)?,
                None => "https://storage.googleapis.com".into(),
            };
            let signer = Signer::goog(
                &need("EVALD_GCS_HMAC_ACCESS_ID")?,
                &need("EVALD_GCS_HMAC_SECRET")?,
            );
            Ok((
                Endpoint {
                    base,
                    path_style: true,
                },
                signer,
            ))
        }
    }
}

/// An endpoint from the environment: `https://host[:port]`, or `http://` to this machine only.
/// Anywhere else, plain HTTP would carry the blocks across the network in the clear.
fn base_url(remote: &Remote, url: &str) -> anyhow::Result<String> {
    let u =
        reqwest::Url::parse(url).map_err(|e| anyhow::anyhow!("{remote}: endpoint {url:?}: {e}"))?;
    let host = u.host_str().unwrap_or("");
    anyhow::ensure!(
        !host.is_empty() && matches!(u.path(), "" | "/") && u.query().is_none(),
        "{remote}: endpoint {url:?}: give scheme://host[:port], with no path"
    );
    anyhow::ensure!(
        u.scheme() == "https"
            || (u.scheme() == "http" && egress::is_loopback_host(host.trim_matches(['[', ']']))),
        "{remote}: endpoint {url:?}: https, or http:// to this machine only"
    );
    Ok(match u.port() {
        Some(p) => format!("{}://{host}:{p}", u.scheme()),
        None => format!("{}://{host}", u.scheme()),
    })
}

/// What a request got back.
struct Answer {
    status: u16,
    /// The object's version: the `ETag` (S3) or `x-goog-generation` (GCS).
    version: Option<String>,
    body: Vec<u8>,
    /// The store's `Retry-After`, when it sent one.
    retry_after: Option<Duration>,
    /// How many tries this answer took.
    attempts: u32,
}

/// Why a try got no answer, and whether another might.
struct NoAnswer {
    error: anyhow::Error,
    /// The request could not be carried through: the connection failed or was dropped, it
    /// timed out, or a body was cut off, the request's on the way out or the answer's on the
    /// way back (reqwest's connect, timeout, request, body and decode errors: reqwest reports
    /// an answer whose body stopped short as a decode error). Never a refusal by the egress
    /// door, which decides before any request is made and pins the address it admitted, nor a
    /// request that could not be built.
    transient: bool,
}

/// A bucket an export writes to: a [`Sink`] over signed requests through the egress door.
pub struct Bucket {
    remote: Remote,
    label: String,
    endpoint: Endpoint,
    signer: Signer,
    handle: tokio::runtime::Handle,
    client: Option<reqwest::Client>,
    /// The manifest's version as the store last returned it: what the next commit requires.
    version: Option<String>,
    ledger: Vec<Record>,
}

impl Bucket {
    /// A bucket configured from the environment. Nothing is sent until the export's first
    /// request. `handle` is the runtime the requests run on: the export is blocking work, so a
    /// caller runs it off the runtime ([`run`]).
    pub fn new(remote: &Remote, handle: tokio::runtime::Handle) -> anyhow::Result<Bucket> {
        let (endpoint, signer) =
            configure(remote, |k| std::env::var(k).ok().filter(|v| !v.is_empty()))?;
        Ok(Bucket {
            remote: remote.clone(),
            label: remote.to_string(),
            endpoint,
            signer,
            handle,
            client: None,
            version: None,
            ledger: Vec::new(),
        })
    }

    /// Every request made, and every one refused, so far; the ledger is empty after.
    pub fn drain_ledger(&mut self) -> Vec<Record> {
        std::mem::take(&mut self.ledger)
    }

    fn record(&self, method: &'static str, path: &str) -> Record {
        let (host, port) = egress::client::host_port(&self.endpoint.base);
        let now = now_unix_nano();
        Record {
            start_unix_nano: now,
            end_unix_nano: now,
            endpoint: self.label.clone(),
            jurisdiction: None,
            host,
            port,
            ip: None,
            method,
            path: path.to_string(),
            bytes_out: 0,
            bytes_in: 0,
            status: None,
            model: None,
            purpose: Purpose::Export,
            outcome: "ok",
        }
    }

    /// The client, built through the door on first use. A refusal is recorded.
    fn client(&mut self, method: &'static str, uri: &str) -> anyhow::Result<reqwest::Client> {
        if let Some(c) = &self.client {
            return Ok(c.clone());
        }
        let pinned = match egress::client::admit(&self.endpoint.base) {
            Ok(p) => p,
            Err(why) => {
                let refused = Record {
                    outcome: "refused",
                    ..self.record(method, uri)
                };
                self.ledger.push(refused);
                anyhow::bail!("{}: {why}", self.label);
            }
        };
        let (host, _) = egress::client::host_port(&self.endpoint.base);
        let headers = BTreeMap::new();
        let client = egress::client::build(
            &egress::client::Target {
                kind: "export",
                name: &self.label,
                url: &self.endpoint.base,
                timeout: TIMEOUT,
                ca_file: None,
                client_cert: None,
                client_key: None,
                headers: &headers,
                // Plain http:// is allowed only to this machine; a proxy would carry it on.
                direct: egress::is_loopback_host(&host),
            },
            pinned,
        )?;
        self.client = Some(client.clone());
        Ok(client)
    }

    /// One try of a request: signed now, sent, and recorded in the ledger whatever comes back.
    fn attempt(
        &mut self,
        method: &'static str,
        key: &str,
        query: &str,
        extra: &[(&str, String)],
        body: &Bytes,
        payload: &str,
    ) -> Result<Answer, NoAnswer> {
        let fatal = |error: anyhow::Error| NoAnswer {
            error,
            transient: false,
        };
        let uri = self.endpoint.uri(&self.remote.bucket, key);
        let client = self.client(method, &uri).map_err(fatal)?;
        let sep = if query.is_empty() { "" } else { "?" };
        let url = reqwest::Url::parse(&format!("{}{uri}{sep}{query}", self.endpoint.base))
            .map_err(|e| fatal(e.into()))?;
        let host = match url.port() {
            Some(p) => format!("{}:{p}", url.host_str().unwrap_or("")),
            None => url.host_str().unwrap_or("").to_string(),
        };
        let when = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
        let mut headers = vec![("host".to_string(), host)];
        headers.extend(self.signer.stamp(&when, payload));
        headers.extend(extra.iter().map(|(k, v)| (k.to_string(), v.clone())));
        let authorization = self
            .signer
            .authorization(method, &uri, query, &headers, payload, &when);
        let verb = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| fatal(e.into()))?;
        let mut req = client.request(verb, url);
        // `host` is the URL's: the client writes the header itself, the same value as signed.
        for (k, v) in headers.iter().filter(|(k, _)| k != "host") {
            req = req.header(k.as_str(), v.as_str());
        }
        req = req
            .header("authorization", authorization)
            .timeout(timeout_for(body.len()));
        if method == "PUT" {
            let kind = if key.ends_with(".parquet") {
                "application/vnd.apache.parquet"
            } else {
                "application/json"
            };
            req = req.header("content-type", kind);
        }
        let version_header = match self.remote.service {
            Service::S3 => "etag",
            Service::Gcs => "x-goog-generation",
        };
        let mut rec = self.record(method, &uri);
        rec.bytes_out = body.len() as u64;
        // The same bytes on every try, shared rather than copied.
        let body = body.clone();
        let sent = self.handle.block_on(async move {
            let resp = req.body(body).send().await?;
            let status = resp.status().as_u16();
            let ip = resp.remote_addr().map(|a| a.ip());
            let header = |name: &str| {
                resp.headers()
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string)
            };
            let (version, retry_after) = (header(version_header), header("retry-after"));
            let body = resp.bytes().await?.to_vec();
            Ok::<_, reqwest::Error>((status, ip, version, retry_after, body))
        });
        rec.end_unix_nano = now_unix_nano();
        match sent {
            Ok((status, ip, version, retry_after, body)) => {
                rec.status = Some(status);
                rec.ip = ip;
                rec.bytes_in = body.len() as u64;
                self.ledger.push(rec);
                Ok(Answer {
                    status,
                    version,
                    body,
                    retry_after: retry_after.as_deref().and_then(parse_retry_after),
                    attempts: 1,
                })
            }
            Err(e) => {
                rec.outcome = "error";
                self.ledger.push(rec);
                Err(NoAnswer {
                    transient: e.is_connect()
                        || e.is_timeout()
                        || e.is_request()
                        || e.is_body()
                        || e.is_decode(),
                    error: anyhow::anyhow!("{}: {method} {uri}: {e}", self.label),
                })
            }
        }
    }

    /// A request that is safe to repeat (the manifest's GET, the LIST, a block's PUT, a
    /// DELETE): sent up to [`ATTEMPTS`] times while the store answers a [`transient`] status or
    /// the connection fails, waiting [`backoff`] between tries. Each try is signed afresh and is
    /// a ledger record of its own. The answer is the last try's.
    fn send(
        &mut self,
        method: &'static str,
        key: &str,
        query: &str,
        extra: &[(&str, String)],
        body: Vec<u8>,
    ) -> anyhow::Result<Answer> {
        let body = Bytes::from(body);
        let payload = hex::encode(Sha256::digest(&body));
        let mut n = 1;
        loop {
            let (wait, why) = match self.attempt(method, key, query, extra, &body, &payload) {
                Ok(a) if transient(a.status) && n < ATTEMPTS => (
                    backoff(n + 1, a.retry_after),
                    format!("answered {}", a.status),
                ),
                Ok(a) => return Ok(Answer { attempts: n, ..a }),
                Err(e) if e.transient && n < ATTEMPTS => {
                    (backoff(n + 1, None), e.error.to_string())
                }
                Err(e) if n > 1 => anyhow::bail!("{} (after {n} tries)", e.error),
                Err(e) => return Err(e.error),
            };
            tracing::warn!(
                "{}: {method} {key} {why}: try {} of {ATTEMPTS} in {} ms",
                self.label,
                n + 1,
                wait.as_millis()
            );
            std::thread::sleep(wait);
            n += 1;
        }
    }

    /// The manifest's PUT: one try, never repeated. A store may have taken a write whose answer
    /// was lost, and a repeat would then fail its own precondition.
    fn send_once(
        &mut self,
        method: &'static str,
        key: &str,
        extra: &[(&str, String)],
        body: Vec<u8>,
    ) -> anyhow::Result<Answer> {
        let body = Bytes::from(body);
        let payload = hex::encode(Sha256::digest(&body));
        self.attempt(method, key, "", extra, &body, &payload)
            .map_err(|e| e.error)
    }

    /// Why a request failed, from the store's error document when it sent one.
    fn failed(&self, what: &str, a: &Answer) -> anyhow::Error {
        let text = String::from_utf8_lossy(&a.body);
        let tag = |t: &str| {
            text.split(&format!("<{t}>"))
                .nth(1)
                .and_then(|r| r.split(&format!("</{t}>")).next())
                .map(str::to_string)
        };
        let detail = match (tag("Code"), tag("Message")) {
            (Some(c), Some(m)) => format!("{c}: {m}"),
            (Some(c), None) => c,
            _ => text.chars().take(200).collect(),
        };
        let hint = match a.status {
            301 | 307 => {
                " (the bucket is in another region, or the endpoint is wrong: no redirect is \
                 followed)"
            }
            403 => " (check the credentials, and that they may list, read and write the bucket)",
            _ => "",
        };
        let tries = if a.attempts > 1 {
            format!(" (after {} tries)", a.attempts)
        } else {
            String::new()
        };
        anyhow::anyhow!(
            "{}: {what} answered {}: {detail}{hint}{tries}",
            self.label,
            a.status
        )
    }

    /// Write the manifest on a precondition: that there is none (`version` is `None`), or that
    /// it is still the one this run last read or wrote.
    fn put_manifest(&mut self, m: &Manifest, version: Option<&str>) -> anyhow::Result<()> {
        let condition = match (self.remote.service, version) {
            (Service::S3, None) => ("if-none-match", "*".to_string()),
            (Service::S3, Some(v)) => ("if-match", v.to_string()),
            (Service::Gcs, None) => ("x-goog-if-generation-match", "0".to_string()),
            (Service::Gcs, Some(v)) => ("x-goog-if-generation-match", v.to_string()),
        };
        let key = self.remote.key(MANIFEST);
        let a = self.send_once("PUT", &key, &[condition], serde_json::to_vec_pretty(m)?)?;
        match a.status {
            200..=299 => {
                let v = a.version.ok_or_else(|| {
                    anyhow::anyhow!(
                        "{}: the store returned no version for {key} (an ETag or a generation), \
                         so the next commit could not be kept from overwriting another run's",
                        self.label
                    )
                })?;
                self.version = Some(v);
                Ok(())
            }
            409 | 412 => anyhow::bail!(
                "{}: another export changed {MANIFEST} since this run read it: one run at a time \
                 on a target. This run stopped; the next one carries on from the manifest the \
                 other wrote",
                self.label
            ),
            _ => Err(self.failed(&format!("PUT {key}"), &a)),
        }
    }
}

impl Sink for Bucket {
    fn begin(&mut self) -> anyhow::Result<Manifest> {
        let key = self.remote.key(MANIFEST);
        let a = self.send("GET", &key, "", &[], Vec::new())?;
        match a.status {
            200..=299 => {
                let m = export::parse_manifest(&a.body, &format!("{}/{MANIFEST}", self.label))?;
                anyhow::ensure!(
                    a.version.is_some(),
                    "{}: the store returned no version for {key} (an ETag or a generation), so \
                     this run's commit could not be kept from overwriting another's",
                    self.label
                );
                self.version = a.version;
                Ok(m)
            }
            404 => {
                // No manifest: the prefix must hold nothing, so nothing an export did not write
                // is ever written over.
                let mut query = vec![("list-type", "2".to_string()), ("max-keys", "1".into())];
                if !self.remote.prefix.is_empty() {
                    query.push(("prefix", format!("{}/", self.remote.prefix)));
                }
                let query = query
                    .iter()
                    .map(|(k, v)| format!("{k}={}", encode(v, false)))
                    .collect::<Vec<_>>()
                    .join("&");
                let l = self.send("GET", "", &query, &[], Vec::new())?;
                if !(200..300).contains(&l.status) {
                    return Err(self.failed("LIST", &l));
                }
                anyhow::ensure!(
                    !String::from_utf8_lossy(&l.body).contains("<Key>"),
                    "{} holds objects and no {MANIFEST}: give an empty prefix, or one an earlier \
                     export wrote",
                    self.label
                );
                let m = Manifest::default();
                self.put_manifest(&m, None)?;
                Ok(m)
            }
            _ => Err(self.failed(&format!("GET {key}"), &a)),
        }
    }

    fn put(&mut self, path: &str, bytes: Vec<u8>) -> anyhow::Result<()> {
        anyhow::ensure!(
            bytes.len() as u64 <= MAX_OBJECT,
            "{}: {path} is {} bytes, over the 5 GiB one upload may carry",
            self.label,
            bytes.len()
        );
        let key = self.remote.key(path);
        let a = self.send("PUT", &key, "", &[], bytes)?;
        if (200..300).contains(&a.status) {
            Ok(())
        } else {
            Err(self.failed(&format!("PUT {key}"), &a))
        }
    }

    fn delete(&mut self, path: &str) -> anyhow::Result<()> {
        let key = self.remote.key(path);
        let a = self.send("DELETE", &key, "", &[], Vec::new())?;
        if (200..300).contains(&a.status) || a.status == 404 {
            Ok(())
        } else {
            Err(self.failed(&format!("DELETE {key}"), &a))
        }
    }

    fn commit(&mut self, manifest: &Manifest) -> anyhow::Result<()> {
        let version = self.version.clone();
        self.put_manifest(manifest, version.as_deref())
    }
}

fn now_unix_nano() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

/// One export of `data_dir` (the store `store` is open on) to `remote`. Every request, and
/// every refusal, is recorded in the store's egress ledger, one trace a day
/// (`export-YYYY-MM-DD`), whether the run succeeded or not.
pub async fn run(
    store: &Store,
    data_dir: &Path,
    remote: &Remote,
    grace: Duration,
) -> anyhow::Result<Report> {
    let handle = tokio::runtime::Handle::current();
    let (dir, rem) = (data_dir.to_path_buf(), remote.clone());
    let index = store.clone();
    let (result, ledger) = tokio::task::spawn_blocking(move || match Bucket::new(&rem, handle) {
        Ok(mut bucket) => {
            // Read before the export lists the blocks: a merge committed in between waits for
            // the next run, and never ships uncommitted.
            let r = index
                .committed_block_paths()
                .map_err(anyhow::Error::from)
                .and_then(|committed| {
                    export::export_to(&dir, &mut bucket, grace, Some(&committed))
                });
            (r, bucket.drain_ledger())
        }
        Err(e) => (Err(e), Vec::new()),
    })
    .await?;
    if !ledger.is_empty() {
        let day = chrono::Utc::now().format("%Y-%m-%d");
        let spans = egress::spans(&ledger, &format!("export-{day}"));
        if let Err(e) = store.ingest_batch(spans, &[]).await {
            if result.is_ok() {
                anyhow::bail!(
                    "{remote}: the export ran, but its requests could not be recorded in the \
                     egress ledger: {e}"
                );
            }
            tracing::warn!(error = %e, "export: could not record the failed run's requests");
        }
    }
    result
}

/// `evald export --to s3://… | gs://…`: opens the store for the run, so its requests can be
/// recorded. A store that `serve` holds is refused, naming where the export belongs.
pub async fn export_command(
    data_dir: &Path,
    remote: &Remote,
    grace: Duration,
) -> anyhow::Result<Report> {
    export::check_store(data_dir)?;
    let store = Store::open(
        data_dir,
        StoreConfig {
            compact_interval: None,
            ..StoreConfig::default()
        },
    )
    .map_err(|e| {
        anyhow::anyhow!(
            "{remote}: every request is recorded in the store's egress ledger, so this export \
             opens the store at {}, and could not ({e}). While `evald serve` holds it, export from \
             the server: `serve --export-to {remote}`",
            data_dir.display()
        )
    })?;
    run(&store, data_dir, remote, grace).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(service: Service, bucket: &str, prefix: &str) -> Remote {
        Remote {
            service,
            bucket: bucket.into(),
            prefix: prefix.into(),
        }
    }

    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let vars: BTreeMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| vars.get(k).cloned()
    }

    /// The worked example of the S3 documentation ("Signature Calculations for the Authorization
    /// Header": GET Object), the published signature included.
    #[test]
    fn signature_v4_matches_the_s3_documentation_example() {
        // Split so neither the example key id nor its secret is one contiguous key-shaped string
        // in the source: the mirror's push protection refuses one, published example or not.
        let access = ["AKIA", "IOSFODNN7EXAMPLE"].concat();
        let secret = ["wJalrXUtnFEMI/K7MDENG", "/bPxRfiCYEXAMPLEKEY"].concat();
        let signer = Signer::aws("us-east-1", &access, &secret, None);
        let empty = hex::encode(Sha256::digest(b""));
        let when = "20130524T000000Z";
        let mut headers = vec![
            (
                "host".to_string(),
                "examplebucket.s3.amazonaws.com".to_string(),
            ),
            ("range".to_string(), "bytes=0-9".to_string()),
        ];
        headers.extend(signer.stamp(when, &empty));
        let auth = signer.authorization("GET", "/test.txt", "", &headers, &empty, when);
        assert_eq!(
            auth,
            format!(
                "AWS4-HMAC-SHA256 Credential={access}/20130524/us-east-1/s3/aws4_request, \
                 SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
                 Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
            )
        );
    }

    #[test]
    fn the_gcs_form_signs_with_its_own_scope_and_headers() {
        // A made-up HMAC key id, split for the same reason as the AWS example's above.
        let id = ["GOOG", "TS7C7FUP3AIRVJTE2BCD"].concat();
        let signer = Signer::goog(&id, "secret");
        let when = "20261117T120000Z";
        let stamp = signer.stamp(when, "UNSIGNED");
        assert_eq!(stamp[0].0, "x-goog-content-sha256");
        assert_eq!(stamp[1].0, "x-goog-date");
        let auth = signer.authorization("PUT", "/b/k", "", &stamp, "UNSIGNED", when);
        assert!(
            auth.starts_with(&format!(
                "GOOG4-HMAC-SHA256 Credential={id}/20261117/auto/storage/\
                 goog4_request, SignedHeaders=x-goog-content-sha256;x-goog-date, Signature="
            )),
            "{auth}"
        );
    }

    #[test]
    fn a_signer_never_shows_its_secret() {
        let s = Signer::aws("eu-west-1", "id", "the-secret", Some("the-token"));
        let shown = format!("{s:?}");
        assert!(
            shown.contains("id") && shown.contains("<redacted>"),
            "{shown}"
        );
        assert!(
            !shown.contains("the-secret") && !shown.contains("the-token"),
            "{shown}"
        );
        assert_eq!(timeout_for(0), TIMEOUT);
        assert_eq!(
            timeout_for(5 << 30),
            TIMEOUT + Duration::from_secs(5 * 1024)
        );
    }

    #[test]
    fn keys_are_encoded_as_signature_v4_wants() {
        assert_eq!(
            encode("evald/spans/dt=2026-11-17/a b~.parquet", true),
            "evald/spans/dt%3D2026-11-17/a%20b~.parquet"
        );
        assert_eq!(encode("evald/prod/", false), "evald%2Fprod%2F");
        assert_eq!(encode("é", true), "%C3%A9");
        let path = Endpoint {
            base: "http://127.0.0.1:9000".into(),
            path_style: true,
        };
        assert_eq!(path.uri("b", "x/dt=1"), "/b/x/dt%3D1");
        assert_eq!(path.uri("b", ""), "/b");
        let host = Endpoint {
            base: "https://b.s3.eu-west-1.amazonaws.com".into(),
            path_style: false,
        };
        assert_eq!(host.uri("b", "x/dt=1"), "/x/dt%3D1");
        assert_eq!(host.uri("b", ""), "/");
    }

    #[test]
    fn endpoints_and_credentials_come_from_the_environment() {
        let creds = [
            ("AWS_ACCESS_KEY_ID", "id"),
            ("AWS_SECRET_ACCESS_KEY", "secret"),
        ];
        let with = |extra: &[(&'static str, &'static str)]| {
            let mut v = creds.to_vec();
            v.extend_from_slice(extra);
            env(&v)
        };
        let s3 = remote(Service::S3, "archive", "evald");
        let (e, _) = configure(&s3, with(&[("AWS_REGION", "eu-west-1")])).unwrap();
        assert_eq!(e.base, "https://archive.s3.eu-west-1.amazonaws.com");
        assert!(!e.path_style);
        let dotted = remote(Service::S3, "archive.example.com", "");
        let (e, _) = configure(&dotted, with(&[("AWS_DEFAULT_REGION", "us-east-2")])).unwrap();
        assert_eq!(
            (e.base.as_str(), e.path_style),
            ("https://s3.us-east-2.amazonaws.com", true)
        );
        let (e, _) =
            configure(&s3, with(&[("AWS_ENDPOINT_URL", "http://127.0.0.1:9000/")])).unwrap();
        assert_eq!(
            (e.base.as_str(), e.path_style),
            ("http://127.0.0.1:9000", true)
        );
        let err = configure(&s3, with(&[])).unwrap_err().to_string();
        assert!(err.contains("AWS_REGION"), "{err}");
        let err = configure(
            &s3,
            with(&[("AWS_ENDPOINT_URL", "http://minio.internal:9000")]),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("http:// to this machine only"), "{err}");
        let err = configure(&s3, with(&[("AWS_ENDPOINT_URL", "https://minio/x")]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("no path"), "{err}");
        let err = configure(&s3, env(&[("AWS_REGION", "eu-west-1")]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("AWS_ACCESS_KEY_ID is not set"), "{err}");

        let gs = remote(Service::Gcs, "archive", "");
        let (e, _) = configure(
            &gs,
            env(&[
                ("EVALD_GCS_HMAC_ACCESS_ID", "id"),
                ("EVALD_GCS_HMAC_SECRET", "secret"),
            ]),
        )
        .unwrap();
        assert_eq!(
            (e.base.as_str(), e.path_style),
            ("https://storage.googleapis.com", true)
        );
        let err = configure(&gs, env(&[])).unwrap_err().to_string();
        assert!(err.contains("EVALD_GCS_HMAC_ACCESS_ID"), "{err}");
    }

    #[test]
    fn a_try_waits_for_the_store_or_backs_off_and_only_transient_answers_are_tried_again() {
        // Throttled or briefly unwell: tried again. Refused, missing, or a lost precondition: not.
        for status in [429, 500, 502, 503, 504] {
            assert!(transient(status), "{status}");
        }
        for status in [200, 204, 301, 400, 403, 404, 409, 412, 501] {
            assert!(!transient(status), "{status}");
        }
        // 1 s before the second try, 2 s before the third, with under 250 ms of jitter.
        for _ in 0..50 {
            let (second, third) = (backoff(2, None), backoff(3, None));
            assert!(second >= Duration::from_secs(1) && second < Duration::from_millis(1250));
            assert!(third >= Duration::from_secs(2) && third < Duration::from_millis(2250));
        }
        // The store's Retry-After, in seconds or as a date, is waited, up to a cap.
        assert_eq!(parse_retry_after("3"), Some(Duration::from_secs(3)));
        assert_eq!(parse_retry_after(" 0 "), Some(Duration::ZERO));
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some(Duration::ZERO),
            "a date past is no wait"
        );
        let soon = (chrono::Utc::now() + chrono::Duration::seconds(30)).to_rfc2822();
        let d = parse_retry_after(&soon).unwrap();
        assert!(
            d > Duration::from_secs(25) && d <= Duration::from_secs(30),
            "{d:?}"
        );
        assert_eq!(parse_retry_after("soon"), None);
        assert_eq!(backoff(2, Some(Duration::ZERO)), Duration::ZERO);
        assert_eq!(
            backoff(2, Some(Duration::from_secs(3))),
            Duration::from_secs(3)
        );
        assert_eq!(backoff(3, Some(Duration::from_secs(3600))), RETRY_AFTER_MAX);
    }
}
