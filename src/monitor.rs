//! Monitors you can test (ROADMAP-0.6-1.0 §5.4).
//!
//! A monitor is a SQL rule over the store: a read-only query that returns one row per group,
//! with the group's columns and a numeric `value`, compared with a threshold. `serve --monitors
//! rules.yaml` evaluates each rule on its schedule; `evald monitor test rules.yaml --since 30d`
//! replays it over stored history and says when it would have fired, before it is enabled.
//!
//! ```yaml
//! webhooks:
//!   - name: oncall
//!     url: https://alerts.example.internal/hooks/evald
//!     secret_env: EVALD_MONITOR_SECRET      # the HMAC-SHA256 key, read from the environment
//! monitors:
//!   - name: session-cost
//!     sql: |
//!       SELECT session_id AS session, SUM(cost_usd) AS value
//!       FROM spans
//!       WHERE start_unix_nano >= {start} AND start_unix_nano < {end}
//!         AND session_id IS NOT NULL
//!       GROUP BY session_id
//!     group_by: [session]
//!     above: 5.0
//!     window: 1h
//!     every: 5m
//!     webhook: oncall
//! ```
//!
//! - **The window is the query's.** `{start}` and `{end}` are replaced by the window's bounds in
//!   unix nanoseconds, the unit of `start_unix_nano` and `ts_unix_nano`. A rule must use both: a
//!   query that reads all of history fires on old data, and backtests to nonsense.
//! - **One fire per breach.** A group fires when its value crosses the threshold, and not again
//!   while it stays across. It resolves when the value comes back, or the group is gone from the
//!   result. A breach that starts within `cooldown` of the group's last fire waits for the
//!   cooldown to end, so a flapping value fires once per cooldown rather than once per flap.
//! - **State survives a restart.** Each rule's groups (firing since, last fired) and every
//!   notification not yet delivered are in `monitors.redb` in the data directory, written in one
//!   transaction per evaluation. A restart neither fires an ongoing breach again nor forgets a
//!   notification: an undelivered one is retried under the same delivery id.
//! - **History is in the store.** Each fire and resolve is a span of service `evald.monitor`, one
//!   trace per breach, so `... FROM spans WHERE service_name = 'evald.monitor'` is the history.
//! - **Delivery** is Alertmanager's webhook body (version 4), signed with HMAC-SHA256 in
//!   `X-Evald-Signature: t=<unix seconds>,v1=<hex>` over `<t>.<body>`. It needs the `webhook`
//!   feature and goes through the egress door (`--egress-allow`, `--offline`) as a judge call
//!   does. The default build has no HTTP client: it evaluates, records and logs, and refuses a
//!   rule that names a webhook at startup rather than dropping its alerts.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context as _;
use datafusion::prelude::SessionContext;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::model::NormalizedSpan;
use crate::Store;

/// The `service.name` of the spans that record each fire and resolve.
pub const MONITOR_SERVICE: &str = "evald.monitor";
/// The rules' state and undelivered notifications, in the data directory.
pub const STATE_FILE: &str = "monitors.redb";
/// `t=<unix seconds>,v1=<hex HMAC-SHA256 of "<t>.<body>">`.
pub const SIGNATURE_HEADER: &str = "X-Evald-Signature";
/// The notification's id: the same on every retry, so a receiver can drop a duplicate.
pub const DELIVERY_HEADER: &str = "X-Evald-Delivery";
/// `firing` or `resolved`.
pub const EVENT_HEADER: &str = "X-Evald-Event";
/// Rows (groups) one evaluation reads; the rest are dropped with a warning.
pub const MAX_GROUPS: usize = 10_000;
/// Alerts in one webhook body; more go in further bodies.
pub const MAX_ALERTS_PER_BODY: usize = 100;
/// The shortest `every`.
pub const MIN_EVERY: Duration = Duration::from_secs(1);
/// The shortest signing secret.
pub const MIN_SECRET_BYTES: usize = 16;
/// How long an undelivered notification is retried before it is dropped (and logged).
pub const GIVE_UP_AFTER: Duration = Duration::from_secs(24 * 3600);
/// The most windows a backtest evaluates per rule.
pub const MAX_BACKTEST_WINDOWS: u64 = 200_000;
/// Labels evald sets on every alert, which a rule may not set or group by.
const RESERVED_LABELS: [&str; 2] = ["alertname", "severity"];
/// Headers evald sets on every delivery, which a webhook's `headers:` may not.
const RESERVED_HEADERS: [&str; 4] = [
    "content-type",
    "x-evald-signature",
    "x-evald-delivery",
    "x-evald-event",
];
/// `endsAt` of a firing alert in Alertmanager's webhook body.
const ZERO_TIME: &str = "0001-01-01T00:00:00Z";

// ---- the file ----------------------------------------------------------------------------

/// A monitors file as written.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RulesFile {
    #[serde(default)]
    webhooks: Vec<WebhookSpec>,
    #[serde(default)]
    monitors: Vec<RuleSpec>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WebhookSpec {
    name: String,
    url: String,
    /// The environment variable holding the signing secret. The secret is read at startup only.
    secret_env: String,
    #[serde(default)]
    ca_file: Option<PathBuf>,
    #[serde(default)]
    client_cert: Option<PathBuf>,
    #[serde(default)]
    client_key: Option<PathBuf>,
    #[serde(default = "default_webhook_timeout")]
    timeout_secs: u64,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    jurisdiction: Option<String>,
    /// Allow a plain `http://` url to a host that is not loopback: the body and every header go
    /// over the network unencrypted. Off by default.
    #[serde(default)]
    allow_insecure: bool,
}

fn default_webhook_timeout() -> u64 {
    10
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleSpec {
    name: String,
    sql: String,
    #[serde(default)]
    group_by: Vec<String>,
    #[serde(default)]
    above: Option<f64>,
    #[serde(default)]
    below: Option<f64>,
    window: String,
    #[serde(default)]
    every: Option<String>,
    #[serde(default)]
    cooldown: Option<String>,
    #[serde(default)]
    severity: Option<String>,
    #[serde(default)]
    webhook: Option<String>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    summary: Option<String>,
}

/// Which side of the threshold is a breach.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Threshold {
    Above(f64),
    Below(f64),
}

impl Threshold {
    pub fn breached(self, v: f64) -> bool {
        match self {
            Threshold::Above(t) => v > t,
            Threshold::Below(t) => v < t,
        }
    }

    /// `above 5` / `below 0.8`.
    pub fn describe(self) -> String {
        match self {
            Threshold::Above(t) => format!("above {t}"),
            Threshold::Below(t) => format!("below {t}"),
        }
    }

    /// The worse of two values: the higher for `above`, the lower for `below`.
    fn worse(self, a: f64, b: f64) -> f64 {
        match self {
            Threshold::Above(_) => a.max(b),
            Threshold::Below(_) => a.min(b),
        }
    }
}

/// One rule, validated.
#[derive(Debug, Clone)]
pub struct Rule {
    pub name: String,
    pub sql: String,
    pub group_by: Vec<String>,
    pub threshold: Threshold,
    pub window: Duration,
    pub every: Duration,
    pub cooldown: Duration,
    pub severity: String,
    pub webhook: Option<String>,
    pub labels: BTreeMap<String, String>,
    pub summary: Option<String>,
}

/// A signing secret. Never printed.
#[derive(Clone)]
#[cfg_attr(not(feature = "webhook"), allow(dead_code))]
pub struct Secret(Vec<u8>);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// One webhook, validated. `secret` is read only for a webhook a rule uses, when serving.
#[derive(Debug, Clone)]
pub struct Webhook {
    pub name: String,
    pub url: String,
    pub secret_env: String,
    pub secret: Option<Secret>,
    pub ca_file: Option<PathBuf>,
    pub client_cert: Option<PathBuf>,
    pub client_key: Option<PathBuf>,
    pub timeout: Duration,
    pub headers: BTreeMap<String, String>,
    pub jurisdiction: Option<String>,
}

/// A monitors file, validated.
#[derive(Debug, Clone)]
pub struct Rules {
    pub rules: Vec<Rule>,
    pub webhooks: BTreeMap<String, Webhook>,
}

/// `30s`, `5m`, `1h`, `7d`.
pub fn parse_duration(s: &str) -> anyhow::Result<Duration> {
    let t = s.trim();
    let (num, unit) = match t.char_indices().last() {
        Some((i, 'd')) => (&t[..i], 86_400),
        Some((i, 'h')) => (&t[..i], 3_600),
        Some((i, 'm')) => (&t[..i], 60),
        Some((i, 's')) => (&t[..i], 1),
        _ => anyhow::bail!("duration {s:?} needs a unit: 30s, 5m, 1h or 7d"),
    };
    let n: u64 = num
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("duration {s:?} is not a whole number of s, m, h or d"))?;
    n.checked_mul(unit)
        .map(Duration::from_secs)
        .ok_or_else(|| anyhow::anyhow!("duration {s:?} is too large"))
}

/// A duration as a rule would write it: the largest unit that divides it.
pub fn human(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0 => "0s".into(),
        s if s % 86_400 == 0 => format!("{}d", s / 86_400),
        s if s % 3_600 == 0 => format!("{}h", s / 3_600),
        s if s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

fn ns(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// An Alertmanager (Prometheus) label name.
fn valid_label(s: &str) -> bool {
    let mut cs = s.chars();
    matches!(cs.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && cs.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Whether a url's authority (`host[:port]`, `[v6]:port`) names this machine.
fn is_loopback(authority: &str) -> bool {
    let host = if let Some(v6) = authority.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        authority.rsplit_once(':').map_or(authority, |(h, _)| h)
    };
    crate::egress::is_loopback_host(host)
}

/// `sql` with its window: `{start}` and `{end}` in unix nanoseconds.
pub fn window_sql(sql: &str, start: u64, end: u64) -> String {
    sql.replace("{start}", &start.to_string())
        .replace("{end}", &end.to_string())
}

impl Rules {
    /// Read and validate a monitors file. Relative paths in it resolve against its directory.
    /// No secret is read: [`Monitors::open`] reads those it needs.
    pub fn load(path: &Path) -> anyhow::Result<Rules> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading monitors file {}", path.display()))?;
        let base = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        Rules::parse(&text, base).with_context(|| format!("monitors file {}", path.display()))
    }

    pub fn parse(text: &str, base: &Path) -> anyhow::Result<Rules> {
        let file: RulesFile = serde_yaml::from_str(text)?;
        anyhow::ensure!(!file.monitors.is_empty(), "it declares no monitors");
        let mut webhooks = BTreeMap::new();
        for w in file.webhooks {
            let hook = Webhook::resolve(w, base)?;
            anyhow::ensure!(
                !webhooks.contains_key(&hook.name),
                "webhook {:?} is declared twice",
                hook.name
            );
            webhooks.insert(hook.name.clone(), hook);
        }
        let mut rules = Vec::new();
        let mut names = BTreeSet::new();
        for r in file.monitors {
            let rule = Rule::resolve(r)?;
            anyhow::ensure!(
                names.insert(rule.name.clone()),
                "monitor {:?} is declared twice",
                rule.name
            );
            if let Some(h) = &rule.webhook {
                anyhow::ensure!(
                    webhooks.contains_key(h),
                    "monitor {:?} names webhook {h:?}, which is not declared under webhooks:",
                    rule.name
                );
            }
            rules.push(rule);
        }
        Ok(Rules { rules, webhooks })
    }

    /// Every rule's query plans on `ctx` and returns `value` and its `group_by` columns.
    pub async fn check_columns(&self, ctx: &SessionContext) -> anyhow::Result<()> {
        for r in &self.rules {
            let cols = crate::sql::columns(ctx, &window_sql(&r.sql, 0, 0))
                .await
                .with_context(|| format!("monitor {:?}: its query", r.name))?;
            anyhow::ensure!(
                cols.iter().any(|c| c == "value"),
                "monitor {:?}: the query returns no `value` column (it returns {})",
                r.name,
                cols.join(", ")
            );
            for g in &r.group_by {
                anyhow::ensure!(
                    cols.contains(g),
                    "monitor {:?}: group_by names {g:?}, which the query does not return (it \
                     returns {})",
                    r.name,
                    cols.join(", ")
                );
            }
        }
        Ok(())
    }

    /// The webhooks the rules use, by name.
    fn used_webhooks(&self) -> BTreeSet<String> {
        self.rules
            .iter()
            .filter_map(|r| r.webhook.clone())
            .collect()
    }

    /// Ready the rules' webhooks for delivery: refused outright without the `webhook` feature;
    /// with it, each used webhook's secret is read and its URL must pass the egress door.
    fn prepare_delivery(&mut self) -> anyhow::Result<()> {
        let used = self.used_webhooks();
        let Some(first) = used.iter().next() else {
            return Ok(());
        };
        if cfg!(not(feature = "webhook")) {
            let rule = self
                .rules
                .iter()
                .find(|r| r.webhook.as_deref() == Some(first.as_str()))
                .map_or("", |r| r.name.as_str());
            anyhow::bail!(
                "monitor {rule:?} names webhook {first:?}, and this build has no HTTP client to \
                 deliver it: rebuild with `--features webhook`, or remove `webhook:` to record \
                 and log only"
            );
        }
        for name in &used {
            let hook = self.webhooks.get_mut(name).expect("validated at parse");
            let secret = std::env::var(&hook.secret_env).map_err(|_| {
                anyhow::anyhow!(
                    "webhook {name:?}: {} is not set: export the signing secret (at least {} \
                     bytes)",
                    hook.secret_env,
                    MIN_SECRET_BYTES
                )
            })?;
            anyhow::ensure!(
                secret.len() >= MIN_SECRET_BYTES,
                "webhook {name:?}: the secret in {} is {} bytes; it must be at least {}",
                hook.secret_env,
                secret.len(),
                MIN_SECRET_BYTES
            );
            hook.secret = Some(Secret(secret.into_bytes()));
            #[cfg(feature = "webhook")]
            crate::egress::client::admit(&hook.url)
                .map_err(|why| anyhow::anyhow!("webhook {name:?}: {why}"))?;
        }
        Ok(())
    }
}

impl Webhook {
    fn resolve(w: WebhookSpec, base: &Path) -> anyhow::Result<Webhook> {
        let name = w.name;
        anyhow::ensure!(
            valid_name(&name),
            "webhook {name:?}: a name is 1-64 letters, digits, '-', '_' or '.'"
        );
        let rest = w
            .url
            .strip_prefix("https://")
            .or_else(|| w.url.strip_prefix("http://"));
        let Some(rest) = rest else {
            anyhow::bail!("webhook {name:?}: the url must start with http:// or https://");
        };
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        // The URL is not repeated: it holds a password.
        anyhow::ensure!(
            !authority.contains('@'),
            "webhook {name:?}: the url carries credentials (user:password@); the body is signed \
             with secret_env instead, and a receiver's own token goes in headers:"
        );
        anyhow::ensure!(
            !authority.is_empty(),
            "webhook {name:?}: the url names no host"
        );
        // Plain http carries the alert and every configured header (a receiver's token) in the
        // clear, so it is for a receiver on this machine unless the file says otherwise, as the
        // fleet plane's own urls are.
        if w.url.starts_with("http://") && !w.allow_insecure {
            anyhow::ensure!(
                is_loopback(authority),
                "webhook {name:?}: plain http:// is only for a receiver on this machine \
                 (localhost, 127.0.0.0/8, [::1]); use https://, or set allow_insecure: true to \
                 send the alert and its headers unencrypted"
            );
        }
        let var_ok = {
            let mut cs = w.secret_env.chars();
            matches!(cs.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
                && cs.all(|c| c.is_ascii_alphanumeric() || c == '_')
        };
        anyhow::ensure!(
            var_ok,
            "webhook {name:?}: secret_env {:?} is not an environment variable name",
            w.secret_env
        );
        anyhow::ensure!(
            w.client_cert.is_some() == w.client_key.is_some(),
            "webhook {name:?}: client_cert and client_key go together"
        );
        anyhow::ensure!(
            (1..=120).contains(&w.timeout_secs),
            "webhook {name:?}: timeout_secs must be 1-120"
        );
        for k in w.headers.keys() {
            anyhow::ensure!(
                !RESERVED_HEADERS.contains(&k.to_ascii_lowercase().as_str()),
                "webhook {name:?}: header {k:?} is set by evald"
            );
        }
        let at = |p: Option<PathBuf>| p.map(|p| if p.is_relative() { base.join(p) } else { p });
        Ok(Webhook {
            name,
            url: w.url,
            secret_env: w.secret_env,
            secret: None,
            ca_file: at(w.ca_file),
            client_cert: at(w.client_cert),
            client_key: at(w.client_key),
            timeout: Duration::from_secs(w.timeout_secs),
            headers: w.headers,
            jurisdiction: w.jurisdiction,
        })
    }
}

impl Rule {
    fn resolve(r: RuleSpec) -> anyhow::Result<Rule> {
        let name = r.name;
        anyhow::ensure!(
            valid_name(&name),
            "monitor {name:?}: a name is 1-64 letters, digits, '-', '_' or '.'"
        );
        let threshold = match (r.above, r.below) {
            (Some(a), None) if a.is_finite() => Threshold::Above(a),
            (None, Some(b)) if b.is_finite() => Threshold::Below(b),
            (Some(_), Some(_)) => anyhow::bail!(
                "monitor {name:?}: both above and below; a rule has one threshold (write two \
                 rules)"
            ),
            (None, None) => anyhow::bail!("monitor {name:?}: needs a threshold, above: or below:"),
            _ => anyhow::bail!("monitor {name:?}: the threshold must be a finite number"),
        };
        anyhow::ensure!(
            r.sql.contains("{start}") && r.sql.contains("{end}"),
            "monitor {name:?}: the query must read its window: filter on {{start}} and {{end}} \
             (unix nanoseconds), e.g. WHERE start_unix_nano >= {{start}} AND start_unix_nano < \
             {{end}}"
        );
        crate::sql::ensure_read_only(&window_sql(&r.sql, 0, 0))
            .with_context(|| format!("monitor {name:?}: its query"))?;
        let window = parse_duration(&r.window).with_context(|| format!("monitor {name:?}"))?;
        anyhow::ensure!(!window.is_zero(), "monitor {name:?}: window must be > 0");
        let every = match &r.every {
            Some(e) => parse_duration(e).with_context(|| format!("monitor {name:?}"))?,
            None => Duration::from_secs(60),
        };
        anyhow::ensure!(
            every >= MIN_EVERY,
            "monitor {name:?}: every must be at least {}",
            human(MIN_EVERY)
        );
        anyhow::ensure!(
            window >= every,
            "monitor {name:?}: window {} is shorter than every {}: spans between two windows \
             would never be read",
            human(window),
            human(every)
        );
        let cooldown = match &r.cooldown {
            Some(c) => parse_duration(c).with_context(|| format!("monitor {name:?}"))?,
            None => window,
        };
        anyhow::ensure!(
            r.group_by.len() <= 16,
            "monitor {name:?}: at most 16 group_by columns"
        );
        let mut seen = BTreeSet::new();
        for g in &r.group_by {
            anyhow::ensure!(
                valid_label(g),
                "monitor {name:?}: group_by {g:?} is not a label name (letters, digits and '_'; \
                 alias the column with AS)"
            );
            anyhow::ensure!(
                g != "value" && !RESERVED_LABELS.contains(&g.as_str()),
                "monitor {name:?}: group_by {g:?} is a name evald uses"
            );
            anyhow::ensure!(seen.insert(g), "monitor {name:?}: group_by {g:?} twice");
        }
        for k in r.labels.keys() {
            anyhow::ensure!(
                valid_label(k),
                "monitor {name:?}: label {k:?} is not a label name"
            );
            anyhow::ensure!(
                !RESERVED_LABELS.contains(&k.as_str()) && !r.group_by.contains(k),
                "monitor {name:?}: label {k:?} is set by evald or by group_by"
            );
        }
        let severity = r.severity.unwrap_or_else(|| "warning".into());
        anyhow::ensure!(
            !severity.is_empty() && severity.len() <= 32,
            "monitor {name:?}: severity is 1-32 characters"
        );
        Ok(Rule {
            name,
            sql: r.sql,
            group_by: r.group_by,
            threshold,
            window,
            every,
            cooldown,
            severity,
            webhook: r.webhook,
            labels: r.labels,
            summary: r.summary,
        })
    }
}

// ---- what a rule sees ----------------------------------------------------------------------

/// One row of a rule's result: its group and its value.
#[derive(Debug, Clone, PartialEq)]
pub struct Observation {
    pub group: BTreeMap<String, String>,
    pub value: f64,
}

/// One evaluation's rows, and whether more were dropped at [`MAX_GROUPS`].
#[derive(Debug, Clone, Default)]
pub struct Observed {
    pub rows: Vec<Observation>,
    pub truncated: bool,
}

/// A group's identity: its columns as sorted JSON (`{}` for a rule with no `group_by`).
pub fn group_key(group: &BTreeMap<String, String>) -> String {
    serde_json::to_string(group).unwrap_or_default()
}

/// Run `rule` over the window `[start, end)`. A row whose `value` is NULL is no data, not a
/// breach; a group that appears twice keeps its worse value.
pub async fn observe(
    ctx: &SessionContext,
    rule: &Rule,
    start: u64,
    end: u64,
) -> anyhow::Result<Observed> {
    let res = crate::sql::run(ctx, &window_sql(&rule.sql, start, end), MAX_GROUPS)
        .await
        .with_context(|| format!("monitor {:?}", rule.name))?;
    let mut by_group: BTreeMap<String, Observation> = BTreeMap::new();
    for row in &res.rows {
        let value = match row.get("value") {
            None | Some(Value::Null) => continue,
            Some(Value::Number(n)) => n.as_f64(),
            Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
            Some(_) => None,
        };
        let Some(value) = value.filter(|v| v.is_finite()) else {
            anyhow::bail!(
                "monitor {:?}: `value` is {}, not a number",
                rule.name,
                row.get("value").unwrap_or(&Value::Null)
            );
        };
        let group: BTreeMap<String, String> = rule
            .group_by
            .iter()
            .map(|g| {
                let v = match row.get(g) {
                    None | Some(Value::Null) => String::new(),
                    Some(Value::String(s)) => s.clone(),
                    Some(other) => other.to_string(),
                };
                (g.clone(), v)
            })
            .collect();
        let key = group_key(&group);
        match by_group.get_mut(&key) {
            Some(seen) => seen.value = rule.threshold.worse(seen.value, value),
            None => {
                by_group.insert(key, Observation { group, value });
            }
        }
    }
    Ok(Observed {
        rows: by_group.into_values().collect(),
        truncated: res.truncated,
    })
}

// ---- when it fires ---------------------------------------------------------------------------

/// One group of one rule, between evaluations.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GroupState {
    pub group: BTreeMap<String, String>,
    /// When the current breach started; `None` while the group is not firing.
    #[serde(default)]
    pub firing_since: Option<u64>,
    /// When the group last fired, for the cooldown.
    #[serde(default)]
    pub last_fired: Option<u64>,
    /// The last value seen while firing.
    #[serde(default)]
    pub value: Option<f64>,
}

/// One rule, between evaluations.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RuleState {
    /// The end of the last window evaluated (unix ns).
    #[serde(default)]
    pub last_eval: Option<u64>,
    /// Groups firing, or in their cooldown, by [`group_key`].
    #[serde(default)]
    pub groups: BTreeMap<String, GroupState>,
}

/// What an evaluation changed.
#[derive(Debug, Clone, PartialEq)]
pub enum Transition {
    /// The group crossed the threshold at `at`, with `value`.
    Fire {
        group: BTreeMap<String, String>,
        value: f64,
        at: u64,
    },
    /// The breach that began at `since` ended at `at`. `value` is the group's value now, or
    /// `None` when the group is gone from the result.
    Resolve {
        group: BTreeMap<String, String>,
        value: Option<f64>,
        since: u64,
        at: u64,
    },
}

impl Transition {
    pub fn status(&self) -> &'static str {
        match self {
            Transition::Fire { .. } => "firing",
            Transition::Resolve { .. } => "resolved",
        }
    }

    pub fn group(&self) -> &BTreeMap<String, String> {
        match self {
            Transition::Fire { group, .. } | Transition::Resolve { group, .. } => group,
        }
    }

    /// When the breach began.
    pub fn since(&self) -> u64 {
        match self {
            Transition::Fire { at, .. } => *at,
            Transition::Resolve { since, .. } => *since,
        }
    }

    pub fn at(&self) -> u64 {
        match self {
            Transition::Fire { at, .. } | Transition::Resolve { at, .. } => *at,
        }
    }

    pub fn value(&self) -> Option<f64> {
        match self {
            Transition::Fire { value, .. } => Some(*value),
            Transition::Resolve { value, .. } => *value,
        }
    }
}

/// Apply one evaluation's rows, taken at `at`, to `state`: what fires and what resolves.
/// Pure, so the live evaluator and the backtest decide alike.
pub fn step(rule: &Rule, state: &mut RuleState, rows: &[Observation], at: u64) -> Vec<Transition> {
    step_inner(rule, state, rows, at, false)
}

/// [`step`] on what an evaluation read. When the query returned more than [`MAX_GROUPS`] rows,
/// a firing group missing from those read was not read rather than gone, so it stays firing:
/// a truncated evaluation never resolves a group it did not see.
pub fn step_observed(
    rule: &Rule,
    state: &mut RuleState,
    seen: &Observed,
    at: u64,
) -> Vec<Transition> {
    step_inner(rule, state, &seen.rows, at, seen.truncated)
}

fn step_inner(
    rule: &Rule,
    state: &mut RuleState,
    rows: &[Observation],
    at: u64,
    truncated: bool,
) -> Vec<Transition> {
    let cooldown = ns(rule.cooldown);
    let mut out = Vec::new();
    let mut breaching = BTreeSet::new();
    let mut present = BTreeMap::new();
    for o in rows {
        let key = group_key(&o.group);
        present.insert(key.clone(), o.value);
        if !rule.threshold.breached(o.value) {
            continue;
        }
        breaching.insert(key.clone());
        let g = state.groups.entry(key).or_insert_with(|| GroupState {
            group: o.group.clone(),
            ..GroupState::default()
        });
        if g.firing_since.is_some() {
            g.value = Some(o.value);
            continue;
        }
        if g.last_fired
            .is_none_or(|f| at.saturating_sub(f) >= cooldown)
        {
            g.firing_since = Some(at);
            g.last_fired = Some(at);
            g.value = Some(o.value);
            out.push(Transition::Fire {
                group: o.group.clone(),
                value: o.value,
                at,
            });
        }
    }
    for (key, g) in state.groups.iter_mut() {
        if let Some(since) = g.firing_since {
            if truncated && !present.contains_key(key) {
                continue; // not read this time, not known to have recovered
            }
            if !breaching.contains(key) {
                g.firing_since = None;
                out.push(Transition::Resolve {
                    group: g.group.clone(),
                    value: present.get(key).copied(),
                    since,
                    at,
                });
            }
        }
    }
    // A group neither firing nor cooling down has nothing to remember.
    state.groups.retain(|_, g| {
        g.firing_since.is_some()
            || g.last_fired
                .is_some_and(|f| at.saturating_sub(f) < cooldown)
    });
    state.last_eval = Some(at);
    out
}

// ---- what is sent -------------------------------------------------------------------------

/// One alert of Alertmanager's webhook body.
#[derive(Debug, Clone, PartialEq)]
pub struct Alert {
    pub status: &'static str,
    pub labels: BTreeMap<String, String>,
    pub annotations: BTreeMap<String, String>,
    pub starts_at: u64,
    pub ends_at: Option<u64>,
    /// The alert's identity: a digest of its labels, as Alertmanager's is.
    pub fingerprint: String,
    /// This alert in this state: the same on every retry.
    pub id: String,
}

fn digest_hex(parts: &[&str], bytes: usize) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0u8]);
    }
    hex::encode(&h.finalize()[..bytes])
}

/// RFC 3339, UTC, to the millisecond.
pub fn rfc3339(unix_nano: u64) -> String {
    let ns = i64::try_from(unix_nano).unwrap_or(i64::MAX);
    chrono::DateTime::<chrono::Utc>::from_timestamp_nanos(ns)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn fmt_value(v: f64) -> String {
    format!("{v}")
}

/// The alert a transition becomes.
pub fn alert(rule: &Rule, t: &Transition) -> Alert {
    let mut labels = rule.labels.clone();
    labels.extend(t.group().iter().map(|(k, v)| (k.clone(), v.clone())));
    labels.insert("alertname".into(), rule.name.clone());
    labels.insert("severity".into(), rule.severity.clone());
    let mut annotations = BTreeMap::new();
    if let Some(v) = t.value() {
        annotations.insert("value".into(), fmt_value(v));
    }
    annotations.insert("threshold".into(), rule.threshold.describe());
    annotations.insert("window".into(), human(rule.window));
    if let Some(s) = &rule.summary {
        let mut text = s.replace(
            "{value}",
            &t.value().map(fmt_value).unwrap_or_else(|| "-".into()),
        );
        for (k, v) in t.group() {
            text = text.replace(&format!("{{{k}}}"), v);
        }
        annotations.insert("summary".into(), text);
    }
    let pairs: Vec<String> = labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let pairs: Vec<&str> = pairs.iter().map(String::as_str).collect();
    let fingerprint = digest_hex(&pairs, 8);
    let since = t.since().to_string();
    let id = digest_hex(&[&fingerprint, &since, t.status()], 16);
    Alert {
        status: t.status(),
        labels,
        annotations,
        starts_at: t.since(),
        ends_at: match t {
            Transition::Fire { .. } => None,
            Transition::Resolve { at, .. } => Some(*at),
        },
        fingerprint,
        id,
    }
}

/// The labels and annotations every alert of `alerts` shares.
fn common(maps: Vec<&BTreeMap<String, String>>) -> BTreeMap<String, String> {
    let Some((first, rest)) = maps.split_first() else {
        return BTreeMap::new();
    };
    first
        .iter()
        .filter(|(k, v)| rest.iter().all(|m| m.get(*k) == Some(*v)))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Alertmanager's webhook body (version 4) for `alerts` of one rule, to `receiver`.
pub fn body(rule: &Rule, receiver: &str, alerts: &[Alert]) -> Value {
    let status = if alerts.iter().all(|a| a.status == "resolved") {
        "resolved"
    } else {
        "firing"
    };
    let items: Vec<Value> = alerts
        .iter()
        .map(|a| {
            json!({
                "status": a.status,
                "labels": a.labels,
                "annotations": a.annotations,
                "startsAt": rfc3339(a.starts_at),
                "endsAt": a.ends_at.map_or_else(|| ZERO_TIME.to_string(), rfc3339),
                "generatorURL": "",
                "fingerprint": a.fingerprint,
            })
        })
        .collect();
    json!({
        "version": "4",
        "groupKey": format!("{{}}:{{alertname=\"{}\"}}", rule.name),
        "truncatedAlerts": 0,
        "status": status,
        "receiver": receiver,
        "groupLabels": {"alertname": rule.name},
        "commonLabels": common(alerts.iter().map(|a| &a.labels).collect()),
        "commonAnnotations": common(alerts.iter().map(|a| &a.annotations).collect()),
        "externalURL": "",
        "alerts": items,
    })
}

/// HMAC-SHA256 of `msg` under `key`.
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    use hmac::{Hmac, Mac};
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(msg);
    mac.finalize().into_bytes().into()
}

/// The [`SIGNATURE_HEADER`] value for `body` sent at `unix_secs`: `t=<secs>,v1=<hex>`, the
/// HMAC of `<secs>.<body>`. A receiver recomputes it, compares in constant time, and refuses a
/// `t` far from its own clock.
pub fn sign(secret: &[u8], unix_secs: u64, body: &[u8]) -> String {
    let mut msg = format!("{unix_secs}.").into_bytes();
    msg.extend_from_slice(body);
    format!(
        "t={unix_secs},v1={}",
        hex::encode(hmac_sha256(secret, &msg))
    )
}

// ---- what is kept --------------------------------------------------------------------------

const STATE_TABLE: redb::TableDefinition<&str, &str> = redb::TableDefinition::new("monitor_state");
const OUTBOX_TABLE: redb::TableDefinition<&str, &str> =
    redb::TableDefinition::new("monitor_outbox");

/// A notification not yet delivered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pending {
    /// [`DELIVERY_HEADER`]: the same on every attempt.
    pub id: String,
    pub monitor: String,
    pub webhook: String,
    pub status: String,
    pub alerts: usize,
    pub body: String,
    pub created: u64,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub next_attempt: u64,
    #[serde(default)]
    pub last_error: Option<String>,
}

/// `monitors.redb`: each rule's [`RuleState`] and the outbox of [`Pending`] notifications.
pub struct StateDb {
    db: redb::Database,
}

impl StateDb {
    pub fn open(data_dir: &Path) -> io::Result<StateDb> {
        std::fs::create_dir_all(data_dir)?;
        let db = redb::Database::create(data_dir.join(STATE_FILE)).map_err(io::Error::other)?;
        let txn = db.begin_write().map_err(io::Error::other)?;
        {
            txn.open_table(STATE_TABLE).map_err(io::Error::other)?;
            txn.open_table(OUTBOX_TABLE).map_err(io::Error::other)?;
        }
        txn.commit().map_err(io::Error::other)?;
        Ok(StateDb { db })
    }

    pub fn rule(&self, name: &str) -> io::Result<Option<RuleState>> {
        use redb::ReadableDatabase;
        let txn = self.db.begin_read().map_err(io::Error::other)?;
        let tbl = txn.open_table(STATE_TABLE).map_err(io::Error::other)?;
        let Some(v) = tbl.get(name).map_err(io::Error::other)? else {
            return Ok(None);
        };
        serde_json::from_str(v.value())
            .map(Some)
            .map_err(io::Error::other)
    }

    /// Every rule's state, by name.
    pub fn rules(&self) -> io::Result<BTreeMap<String, RuleState>> {
        use redb::{ReadableDatabase, ReadableTable};
        let txn = self.db.begin_read().map_err(io::Error::other)?;
        let tbl = txn.open_table(STATE_TABLE).map_err(io::Error::other)?;
        let mut out = BTreeMap::new();
        for entry in tbl.iter().map_err(io::Error::other)? {
            let (k, v) = entry.map_err(io::Error::other)?;
            out.insert(
                k.value().to_string(),
                serde_json::from_str(v.value()).map_err(io::Error::other)?,
            );
        }
        Ok(out)
    }

    /// A rule's new state and the notifications it decided on, in one transaction: a crash
    /// keeps both or neither, so a decided notification is never lost and never decided twice.
    pub fn commit(&self, name: &str, state: &RuleState, outbox: &[Pending]) -> io::Result<()> {
        let json = serde_json::to_string(state).map_err(io::Error::other)?;
        let txn = self.db.begin_write().map_err(io::Error::other)?;
        {
            let mut tbl = txn.open_table(STATE_TABLE).map_err(io::Error::other)?;
            tbl.insert(name, json.as_str()).map_err(io::Error::other)?;
            let mut out = txn.open_table(OUTBOX_TABLE).map_err(io::Error::other)?;
            for p in outbox {
                let pj = serde_json::to_string(p).map_err(io::Error::other)?;
                out.insert(p.id.as_str(), pj.as_str())
                    .map_err(io::Error::other)?;
            }
        }
        txn.commit().map_err(io::Error::other)
    }

    /// The notifications not yet delivered, oldest first.
    pub fn outbox(&self) -> io::Result<Vec<Pending>> {
        use redb::{ReadableDatabase, ReadableTable};
        let txn = self.db.begin_read().map_err(io::Error::other)?;
        let tbl = txn.open_table(OUTBOX_TABLE).map_err(io::Error::other)?;
        let mut out: Vec<Pending> = Vec::new();
        for entry in tbl.iter().map_err(io::Error::other)? {
            let (_, v) = entry.map_err(io::Error::other)?;
            out.push(serde_json::from_str(v.value()).map_err(io::Error::other)?);
        }
        out.sort_by(|a, b| (a.created, &a.id).cmp(&(b.created, &b.id)));
        Ok(out)
    }

    /// Replace one pending notification (a retry rescheduled).
    pub fn put_pending(&self, p: &Pending) -> io::Result<()> {
        let pj = serde_json::to_string(p).map_err(io::Error::other)?;
        let txn = self.db.begin_write().map_err(io::Error::other)?;
        {
            let mut out = txn.open_table(OUTBOX_TABLE).map_err(io::Error::other)?;
            out.insert(p.id.as_str(), pj.as_str())
                .map_err(io::Error::other)?;
        }
        txn.commit().map_err(io::Error::other)
    }

    /// A notification delivered, or given up on.
    pub fn remove_pending(&self, id: &str) -> io::Result<()> {
        let txn = self.db.begin_write().map_err(io::Error::other)?;
        {
            let mut out = txn.open_table(OUTBOX_TABLE).map_err(io::Error::other)?;
            out.remove(id).map_err(io::Error::other)?;
        }
        txn.commit().map_err(io::Error::other)
    }

    /// Forget the state of rules no longer in the file; their names, and how many groups each
    /// had firing.
    pub fn retain_rules(&self, keep: &BTreeSet<String>) -> io::Result<Vec<(String, usize)>> {
        let gone: Vec<(String, usize)> = self
            .rules()?
            .into_iter()
            .filter(|(k, _)| !keep.contains(k))
            .map(|(k, s)| {
                let firing = s
                    .groups
                    .values()
                    .filter(|g| g.firing_since.is_some())
                    .count();
                (k, firing)
            })
            .collect();
        if gone.is_empty() {
            return Ok(gone);
        }
        let txn = self.db.begin_write().map_err(io::Error::other)?;
        {
            let mut tbl = txn.open_table(STATE_TABLE).map_err(io::Error::other)?;
            for (k, _) in &gone {
                tbl.remove(k.as_str()).map_err(io::Error::other)?;
            }
        }
        txn.commit().map_err(io::Error::other)?;
        Ok(gone)
    }
}

/// The notifications `transitions` of `rule` become: one body per status, at most
/// [`MAX_ALERTS_PER_BODY`] alerts each. None for a rule without a webhook.
pub fn notifications(rule: &Rule, transitions: &[Transition], now: u64) -> Vec<Pending> {
    let Some(hook) = &rule.webhook else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for status in ["firing", "resolved"] {
        let alerts: Vec<Alert> = transitions
            .iter()
            .filter(|t| t.status() == status)
            .map(|t| alert(rule, t))
            .collect();
        for chunk in alerts.chunks(MAX_ALERTS_PER_BODY) {
            let ids: Vec<&str> = chunk.iter().map(|a| a.id.as_str()).collect();
            let id = if chunk.len() == 1 {
                chunk[0].id.clone()
            } else {
                digest_hex(&ids, 16)
            };
            out.push(Pending {
                id,
                monitor: rule.name.clone(),
                webhook: hook.clone(),
                status: status.into(),
                alerts: chunk.len(),
                body: body(rule, hook, chunk).to_string(),
                created: now,
                attempts: 0,
                next_attempt: now,
                last_error: None,
            });
        }
    }
    out
}

/// Each transition as a span of service [`MONITOR_SERVICE`]: one trace per breach, a `firing`
/// span at its start and a `resolved` span covering it. Status is left unset, so a rule that
/// counts error spans does not count its own alerts.
pub fn spans(rule: &Rule, transitions: &[Transition]) -> Vec<NormalizedSpan> {
    use crate::logs::{derive_id, kv_f64, kv_int, kv_str};
    use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
    use opentelemetry_proto::tonic::common::v1::InstrumentationScope;
    use opentelemetry_proto::tonic::resource::v1::Resource;
    use opentelemetry_proto::tonic::trace::v1::{span::SpanKind, ResourceSpans, ScopeSpans, Span};
    if transitions.is_empty() {
        return Vec::new();
    }
    let spans = transitions
        .iter()
        .map(|t| {
            let key = group_key(t.group());
            let since = t.since().to_string();
            let mut attributes = vec![
                kv_str("evald.monitor.name", &rule.name),
                kv_str("evald.monitor.status", t.status()),
                kv_str("evald.monitor.threshold", &rule.threshold.describe()),
                kv_int(
                    "evald.monitor.window_secs",
                    i64::try_from(rule.window.as_secs()).unwrap_or(i64::MAX),
                ),
                kv_str("evald.monitor.group", &key),
                kv_int(
                    "evald.monitor.since_unix_nano",
                    i64::try_from(t.since()).unwrap_or(i64::MAX),
                ),
            ];
            if let Some(v) = t.value() {
                attributes.push(kv_f64("evald.monitor.value", v));
            }
            if let Some(h) = &rule.webhook {
                attributes.push(kv_str("evald.monitor.webhook", h));
            }
            Span {
                trace_id: derive_id(16, &[MONITOR_SERVICE, &rule.name, &key, &since]),
                span_id: derive_id(
                    8,
                    &[
                        "evald.monitor.transition",
                        &rule.name,
                        &key,
                        &since,
                        t.status(),
                    ],
                ),
                name: format!("{} {}", rule.name, t.status()),
                kind: SpanKind::Internal as i32,
                start_time_unix_nano: t.since(),
                end_time_unix_nano: t.at(),
                attributes,
                ..Default::default()
            }
        })
        .collect();
    crate::normalize::normalize_request(&ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: Some(Resource {
                attributes: vec![kv_str("service.name", MONITOR_SERVICE)],
                ..Default::default()
            }),
            scope_spans: vec![ScopeSpans {
                scope: Some(InstrumentationScope {
                    name: MONITOR_SERVICE.into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    ..Default::default()
                }),
                spans,
                ..Default::default()
            }],
            ..Default::default()
        }],
    })
}

// ---- serving -------------------------------------------------------------------------------

/// What one [`Monitors::tick`] did.
#[derive(Debug, Default)]
pub struct Tick {
    /// The rules evaluated.
    pub evaluated: Vec<String>,
    /// Rules whose query failed: the window is skipped, and logged.
    pub failed: Vec<String>,
    pub transitions: Vec<(String, Transition)>,
}

/// What one [`Monitors::deliver`] pass did.
#[derive(Debug, Default)]
pub struct Delivery {
    pub delivered: usize,
    pub retrying: usize,
    pub dropped: usize,
}

/// The rules of `serve --monitors`, their state, and their delivery.
pub struct Monitors {
    store: Store,
    rules: Rules,
    db: StateDb,
    /// Each rule's last evaluated window end, kept here so a tick reads the database only for
    /// the rules that are due.
    last_eval: Mutex<BTreeMap<String, u64>>,
    #[cfg(feature = "webhook")]
    sender: sender::Sender,
}

fn now_unix_nano() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

impl Monitors {
    /// Load `path`, ready its webhooks, check every query against the store, and open the state.
    pub async fn open(store: &Store, path: &Path, data_dir: &Path) -> anyhow::Result<Monitors> {
        let mut rules = Rules::load(path)?;
        rules.prepare_delivery()?;
        Monitors::assemble(store, rules, data_dir).await
    }

    /// [`Monitors::open`] on rules already loaded and readied.
    pub(crate) async fn assemble(
        store: &Store,
        rules: Rules,
        data_dir: &Path,
    ) -> anyhow::Result<Monitors> {
        let ctx = crate::sql::context(store).await?;
        rules.check_columns(&ctx).await?;
        drop(ctx);
        let db = StateDb::open(data_dir)
            .map_err(|e| anyhow::anyhow!("opening {}: {e}", data_dir.join(STATE_FILE).display()))?;
        let names: BTreeSet<String> = rules.rules.iter().map(|r| r.name.clone()).collect();
        for (name, firing) in db.retain_rules(&names)? {
            if firing > 0 {
                tracing::warn!(monitor = %name, firing, "monitor: removed from the file while firing; its alerts are not resolved");
            }
        }
        let last_eval = db
            .rules()?
            .into_iter()
            .filter_map(|(k, s)| s.last_eval.map(|t| (k, t)))
            .collect();
        Ok(Monitors {
            store: store.clone(),
            rules,
            db,
            last_eval: Mutex::new(last_eval),
            #[cfg(feature = "webhook")]
            sender: sender::Sender::default(),
        })
    }

    pub fn rules(&self) -> &Rules {
        &self.rules
    }

    /// Notifications not yet delivered.
    pub fn outbox(&self) -> io::Result<Vec<Pending>> {
        self.db.outbox()
    }

    /// Evaluate every rule due at `now` (a window ends on each multiple of the rule's `every`),
    /// commit what it decided, record it in the store, and deliver what is due.
    pub async fn tick(&self, now: u64) -> anyhow::Result<Tick> {
        let mut report = Tick::default();
        let due: Vec<(&Rule, u64)> = {
            let last = self.last_eval.lock().unwrap_or_else(|p| p.into_inner());
            self.rules
                .rules
                .iter()
                .filter_map(|r| {
                    let every = ns(r.every).max(1);
                    let at = now - now % every;
                    (last.get(&r.name).is_none_or(|&l| l < at)).then_some((r, at))
                })
                .collect()
        };
        if !due.is_empty() {
            let mut history = Vec::new();
            for (rule, at) in due {
                let mut state = self.db.rule(&rule.name)?.unwrap_or_default();
                let start = at.saturating_sub(ns(rule.window));
                // A context per rule, not per batch: a context names the cold blocks of the moment
                // it is made, and a merge's inputs are deleted `unlink_grace` after it retires
                // them. Several slow rules in one batch could outlast that; one rule's query is the
                // same exposure `/v1/sql` has.
                let seen = match crate::sql::context(&self.store).await {
                    Ok(ctx) => observe(&ctx, rule, start, at).await,
                    Err(e) => Err(e),
                };
                let decided = match seen {
                    Ok(seen) => {
                        if seen.truncated {
                            tracing::warn!(monitor = %rule.name, groups = MAX_GROUPS, "monitor: the query returned more groups than are read; the rest are ignored");
                        }
                        Some(step_observed(rule, &mut state, &seen, at))
                    }
                    Err(e) => {
                        tracing::error!(monitor = %rule.name, error = %format!("{e:#}"), "monitor: evaluation failed; this window is skipped");
                        state.last_eval = Some(at);
                        report.failed.push(rule.name.clone());
                        None
                    }
                };
                let transitions = decided.unwrap_or_default();
                let outbox = notifications(rule, &transitions, now);
                self.db.commit(&rule.name, &state, &outbox)?;
                self.last_eval
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(rule.name.clone(), at);
                for t in &transitions {
                    let group = group_key(t.group());
                    match t {
                        Transition::Fire { value, .. } => {
                            tracing::warn!(monitor = %rule.name, %group, value, threshold = %rule.threshold.describe(), "monitor: firing")
                        }
                        Transition::Resolve { value, .. } => {
                            tracing::info!(monitor = %rule.name, %group, value = ?value, "monitor: resolved")
                        }
                    }
                }
                history.extend(spans(rule, &transitions));
                report.evaluated.push(rule.name.clone());
                report
                    .transitions
                    .extend(transitions.into_iter().map(|t| (rule.name.clone(), t)));
            }
            if !history.is_empty() {
                self.store
                    .ingest_batch(history, &[])
                    .await
                    .map_err(|e| anyhow::anyhow!("recording monitor history: {e}"))?;
            }
        }
        Ok(report)
    }

    /// Send what is due from the outbox. It runs on a schedule of its own beside [`Monitors::tick`]
    /// ([`attach`]), so a slow or unreachable receiver never delays a rule's evaluation. A refused or failed delivery is retried, under the same
    /// id, from the rule's `every` (at most 30 s) doubling to an hour, for [`GIVE_UP_AFTER`].
    ///
    /// Deliveries to one webhook go in the order they were decided: one that is waiting to be
    /// retried holds back those after it, so a receiver never sees an alert resolve before it
    /// fired.
    #[cfg(feature = "webhook")]
    pub async fn deliver(&self, now: u64) -> anyhow::Result<Delivery> {
        let mut report = Delivery::default();
        let mut held: BTreeSet<String> = BTreeSet::new();
        let used = self.rules.used_webhooks();
        for mut p in self.db.outbox()? {
            if held.contains(&p.webhook) {
                continue;
            }
            if p.next_attempt > now {
                held.insert(p.webhook.clone());
                continue;
            }
            let Some(hook) = self
                .rules
                .webhooks
                .get(&p.webhook)
                .filter(|_| used.contains(&p.webhook))
            else {
                tracing::warn!(webhook = %p.webhook, id = %p.id, "monitor: a pending notification's webhook is no longer used by any rule; dropped");
                self.db.remove_pending(&p.id)?;
                report.dropped += 1;
                continue;
            };
            match self.sender.send(hook, &p).await {
                Ok(code) if (200..300).contains(&code) => {
                    self.db.remove_pending(&p.id)?;
                    report.delivered += 1;
                }
                outcome => {
                    held.insert(p.webhook.clone());
                    let why = match outcome {
                        Ok(code) => format!("HTTP {code}"),
                        Err(e) => e,
                    };
                    p.attempts += 1;
                    if now.saturating_sub(p.created) >= ns(GIVE_UP_AFTER) {
                        tracing::error!(monitor = %p.monitor, webhook = %p.webhook, id = %p.id, attempts = p.attempts, error = %why, "monitor: notification not delivered in {}; dropped", human(GIVE_UP_AFTER));
                        self.db.remove_pending(&p.id)?;
                        report.dropped += 1;
                    } else {
                        // From the rule's cadence (at most 30 s), doubling, to at most an hour.
                        let base = self
                            .rules
                            .rules
                            .iter()
                            .find(|r| r.name == p.monitor)
                            .map_or(Duration::from_secs(30), |r| {
                                r.every.min(Duration::from_secs(30))
                            });
                        let backoff = base
                            .saturating_mul(1 << p.attempts.saturating_sub(1).min(12))
                            .min(Duration::from_secs(3_600));
                        tracing::warn!(monitor = %p.monitor, webhook = %p.webhook, id = %p.id, attempts = p.attempts, error = %why, retry_in = %human(backoff), "monitor: delivery failed");
                        p.next_attempt = now.saturating_add(ns(backoff));
                        p.last_error = Some(why);
                        self.db.put_pending(&p)?;
                        report.retrying += 1;
                    }
                }
            }
        }
        let calls = self.sender.ledger.drain();
        if !calls.is_empty() {
            let day = rfc3339(now).get(..10).unwrap_or("").to_string();
            let spans = crate::egress::spans(&calls, &format!("monitor-{day}"));
            self.store
                .ingest_batch(spans, &[])
                .await
                .map_err(|e| anyhow::anyhow!("recording monitor egress: {e}"))?;
        }
        Ok(report)
    }

    /// Without the `webhook` feature nothing is sent: a rule naming a webhook is refused at
    /// [`Monitors::open`], so the outbox stays empty.
    #[cfg(not(feature = "webhook"))]
    pub async fn deliver(&self, _now: u64) -> anyhow::Result<Delivery> {
        Ok(Delivery::default())
    }
}

/// `serve --monitors <path>`: open the rules, evaluate them every second, and (with the `webhook`
/// feature) deliver every second on a task of its own, for as long as the server runs. The two
/// share the state database and nothing else: a receiver that takes its full timeout delays
/// only the deliveries behind it, never an evaluation. A pass that fails is logged, and the next
/// one tries again.
pub async fn attach(store: &Store, path: &Path, data_dir: &Path) -> anyhow::Result<()> {
    let monitors = Arc::new(Monitors::open(store, path, data_dir).await?);
    for r in &monitors.rules.rules {
        tracing::info!(
            monitor = %r.name,
            threshold = %r.threshold.describe(),
            window = %human(r.window),
            every = %human(r.every),
            cooldown = %human(r.cooldown),
            webhook = r.webhook.as_deref().unwrap_or("-"),
            "monitor: watching"
        );
    }
    if cfg!(feature = "webhook") {
        let delivery = monitors.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                if let Err(e) = delivery.deliver(now_unix_nano()).await {
                    tracing::error!(error = %format!("{e:#}"), "monitor: delivery pass failed");
                }
            }
        });
    }
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            if let Err(e) = monitors.tick(now_unix_nano()).await {
                tracing::error!(error = %format!("{e:#}"), "monitor: tick failed");
            }
        }
    });
    Ok(())
}

#[cfg(feature = "webhook")]
mod sender {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::{Pending, Webhook, DELIVERY_HEADER, EVENT_HEADER, SIGNATURE_HEADER};
    use crate::egress::client::{admit, build, host_port, Target};

    /// One client per webhook, built through the egress door the first time it is used, and
    /// the ledger of every attempt.
    #[derive(Default)]
    pub struct Sender {
        clients: Mutex<HashMap<String, reqwest::Client>>,
        pub ledger: crate::egress::Ledger,
    }

    impl Sender {
        fn record(
            &self,
            hook: &Webhook,
            start: u64,
            sent: (u64, u64),
            response: (Option<std::net::IpAddr>, Option<u16>, &'static str),
        ) {
            let (host, port) = host_port(&hook.url);
            let path = reqwest::Url::parse(&hook.url)
                .map(|u| u.path().to_string())
                .unwrap_or_default();
            self.ledger.record(crate::egress::Record {
                start_unix_nano: start,
                end_unix_nano: super::now_unix_nano(),
                endpoint: hook.name.clone(),
                jurisdiction: hook.jurisdiction.clone(),
                host,
                port,
                ip: response.0,
                method: "POST",
                path,
                bytes_out: sent.0,
                bytes_in: sent.1,
                status: response.1,
                model: None,
                purpose: crate::egress::Purpose::Monitor,
                outcome: response.2,
            });
        }

        fn client(&self, hook: &Webhook) -> Result<reqwest::Client, String> {
            let mut clients = self.clients.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(c) = clients.get(&hook.name) {
                return Ok(c.clone());
            }
            let pinned =
                admit(&hook.url).map_err(|why| format!("webhook {:?}: {why}", hook.name))?;
            let c = build(
                &Target {
                    kind: "webhook",
                    name: &hook.name,
                    url: &hook.url,
                    timeout: hook.timeout,
                    ca_file: hook.ca_file.as_deref(),
                    client_cert: hook.client_cert.as_deref(),
                    client_key: hook.client_key.as_deref(),
                    headers: &hook.headers,
                    direct: crate::egress::is_loopback_host(&host_port(&hook.url).0),
                },
                pinned,
            )
            .map_err(|e| format!("{e:#}"))?;
            clients.insert(hook.name.clone(), c.clone());
            Ok(c)
        }

        /// POST one notification, signed now. The HTTP status, or why there is none.
        pub async fn send(&self, hook: &Webhook, p: &Pending) -> Result<u16, String> {
            let start = super::now_unix_nano();
            let client = match self.client(hook) {
                Ok(c) => c,
                Err(why) => {
                    self.record(hook, start, (0, 0), (None, None, "refused"));
                    return Err(why);
                }
            };
            let Some(secret) = &hook.secret else {
                return Err(format!(
                    "webhook {:?}: no signing secret was read",
                    hook.name
                ));
            };
            let unix_secs = start / 1_000_000_000;
            let signature = super::sign(&secret.0, unix_secs, p.body.as_bytes());
            let sent = client
                .post(&hook.url)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(
                    reqwest::header::USER_AGENT,
                    concat!("evald/", env!("CARGO_PKG_VERSION")),
                )
                .header(SIGNATURE_HEADER, signature)
                .header(DELIVERY_HEADER, &p.id)
                .header(EVENT_HEADER, &p.status)
                .body(p.body.clone())
                .send()
                .await;
            let bytes_out = p.body.len() as u64;
            match sent {
                Ok(resp) => {
                    let ip = resp.remote_addr().map(|a| a.ip());
                    let code = resp.status().as_u16();
                    let bytes_in = resp.bytes().await.map_or(0, |b| b.len() as u64);
                    self.record(hook, start, (bytes_out, bytes_in), (ip, Some(code), "ok"));
                    Ok(code)
                }
                Err(e) => {
                    self.record(hook, start, (bytes_out, 0), (None, None, "error"));
                    Err(format!("webhook {:?}: {e}", hook.name))
                }
            }
        }
    }
}

// ---- backtest ------------------------------------------------------------------------------

/// One breach a backtest found.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Episode {
    pub group: BTreeMap<String, String>,
    pub fired_at: u64,
    /// `None`: still breaching at the end of the range.
    pub resolved_at: Option<u64>,
    /// The worst value while it lasted.
    pub peak: f64,
}

/// One rule replayed over a range.
#[derive(Debug, Clone, Serialize)]
pub struct Backtest {
    pub monitor: String,
    pub threshold: String,
    pub window_secs: u64,
    pub step_secs: u64,
    pub cooldown_secs: u64,
    /// Windows evaluated.
    pub windows: u64,
    /// Windows whose query returned at least one row with a value.
    pub windows_with_rows: u64,
    /// Windows that returned more than [`MAX_GROUPS`] rows (the rest were not read).
    pub truncated_windows: u64,
    /// The lowest and highest value any group had.
    pub min: Option<f64>,
    pub max: Option<f64>,
    /// Breaching windows held back by the cooldown.
    pub held_by_cooldown: u64,
    pub episodes: Vec<Episode>,
}

impl Backtest {
    /// One line on what this means for the rule.
    pub fn verdict(&self) -> String {
        let span = format!(
            "{} window{}",
            self.windows,
            if self.windows == 1 { "" } else { "s" }
        );
        if self.windows_with_rows == 0 {
            return format!(
                "no rows in any of {span}: the query matched nothing in this range. Check its \
                 filters before trusting its silence"
            );
        }
        let range = match (self.min, self.max) {
            (Some(lo), Some(hi)) => format!("values {} .. {}", fmt_value(lo), fmt_value(hi)),
            _ => "no values".into(),
        };
        match self.episodes.len() {
            0 => format!(
                "never fired: {range} over {} of {span} ({})",
                self.windows_with_rows, self.threshold
            ),
            n => format!(
                "fired {n} time{} over {span}; {range}",
                if n == 1 { "" } else { "s" }
            ),
        }
    }
}

/// How long one query context serves a backtest before it is made again. A merge can retire a
/// cold block a context names, and the compactor deletes it after `unlink_grace` (60 s by
/// default; see [`crate::sql::context`]), so a backtest on a store whose compactor runs (MCP's
/// `monitor_test` on `serve`) stays well inside that.
pub const BACKTEST_CONTEXT_TTL: Duration = Duration::from_secs(20);

/// Replay every rule over `[from, to]` (unix ns) as the live evaluator would have run it: a
/// window ends on each multiple of `step` (the rule's `every` unless given), and the same
/// [`step`] decides what fires. Nothing is sent and no state is written.
pub async fn backtest(
    store: &Store,
    rules: &Rules,
    from: u64,
    to: u64,
    step_override: Option<Duration>,
) -> anyhow::Result<Vec<Backtest>> {
    let limits = Windows {
        per_rule: MAX_BACKTEST_WINDOWS,
        in_all: u64::MAX,
    };
    backtest_capped(store, rules, from, to, step_override, limits).await
}

/// How many windows a backtest may evaluate: each window is one query.
#[derive(Debug, Clone, Copy)]
pub struct Windows {
    pub per_rule: u64,
    /// Across every rule of the file.
    pub in_all: u64,
}

/// [`backtest`] within `limits`: refused before any query runs when a rule, or the rules
/// together, would take more windows.
pub async fn backtest_capped(
    store: &Store,
    rules: &Rules,
    from: u64,
    to: u64,
    step_override: Option<Duration>,
    limits: Windows,
) -> anyhow::Result<Vec<Backtest>> {
    let mut plan = Vec::with_capacity(rules.rules.len());
    for rule in &rules.rules {
        let step_ns = ns(step_override.unwrap_or(rule.every)).max(1);
        let first = (from / step_ns).saturating_add(1).saturating_mul(step_ns);
        let windows = if to < first {
            0
        } else {
            (to - first) / step_ns + 1
        };
        anyhow::ensure!(
            windows <= limits.per_rule,
            "monitor {:?}: {windows} windows at a step of {} over this range (at most {}); \
             pass a coarser step",
            rule.name,
            human(Duration::from_nanos(step_ns)),
            limits.per_rule,
        );
        plan.push((rule, step_ns, first, windows));
    }
    let total: u64 = plan.iter().map(|p| p.3).sum();
    anyhow::ensure!(
        total <= limits.in_all,
        "{total} windows across {} rules over this range (at most {} in all); pass a coarser \
         step, or fewer rules",
        plan.len(),
        limits.in_all,
    );
    let mut ctx = crate::sql::context(store).await?;
    let mut made = std::time::Instant::now();
    rules.check_columns(&ctx).await?;
    let mut out = Vec::new();
    for (rule, step_ns, first, windows) in plan {
        let mut bt = Backtest {
            monitor: rule.name.clone(),
            threshold: rule.threshold.describe(),
            window_secs: rule.window.as_secs(),
            step_secs: step_ns / 1_000_000_000,
            cooldown_secs: rule.cooldown.as_secs(),
            windows: 0,
            windows_with_rows: 0,
            truncated_windows: 0,
            min: None,
            max: None,
            held_by_cooldown: 0,
            episodes: Vec::new(),
        };
        let mut state = RuleState::default();
        let mut open: BTreeMap<String, usize> = BTreeMap::new();
        let mut t = first;
        while t <= to && windows > 0 {
            if made.elapsed() >= BACKTEST_CONTEXT_TTL {
                ctx = crate::sql::context(store).await?;
                made = std::time::Instant::now();
            }
            let seen = observe(&ctx, rule, t.saturating_sub(ns(rule.window)), t).await?;
            bt.windows += 1;
            bt.truncated_windows += u64::from(seen.truncated);
            if !seen.rows.is_empty() {
                bt.windows_with_rows += 1;
            }
            for o in &seen.rows {
                bt.min = Some(bt.min.map_or(o.value, |m| m.min(o.value)));
                bt.max = Some(bt.max.map_or(o.value, |m| m.max(o.value)));
                if rule.threshold.breached(o.value) {
                    if let Some(&i) = open.get(&group_key(&o.group)) {
                        let e = &mut bt.episodes[i];
                        e.peak = rule.threshold.worse(e.peak, o.value);
                    }
                }
            }
            for tr in step_observed(rule, &mut state, &seen, t) {
                match tr {
                    Transition::Fire { group, value, at } => {
                        open.insert(group_key(&group), bt.episodes.len());
                        bt.episodes.push(Episode {
                            group,
                            fired_at: at,
                            resolved_at: None,
                            peak: value,
                        });
                    }
                    Transition::Resolve { group, at, .. } => {
                        if let Some(i) = open.remove(&group_key(&group)) {
                            bt.episodes[i].resolved_at = Some(at);
                        }
                    }
                }
            }
            bt.held_by_cooldown += seen
                .rows
                .iter()
                .filter(|o| rule.threshold.breached(o.value))
                .filter(|o| {
                    state
                        .groups
                        .get(&group_key(&o.group))
                        .is_none_or(|g| g.firing_since.is_none())
                })
                .count() as u64;
            t = t.saturating_add(step_ns);
        }
        out.push(bt);
    }
    Ok(out)
}

/// `evald monitor test`: replay a monitors file over the last `since` of `data_dir`, and print
/// when each rule would have fired.
pub async fn test_command(
    rules_path: &Path,
    data_dir: &Path,
    since: Duration,
    step: Option<Duration>,
    as_json: bool,
) -> anyhow::Result<()> {
    let rules = Rules::load(rules_path)?;
    let store = Store::open(
        data_dir,
        crate::StoreConfig {
            compact_interval: None,
            ..crate::StoreConfig::default()
        },
    )
    .map_err(|e| anyhow::anyhow!("opening store at {}: {e}", data_dir.display()))?;
    let to = now_unix_nano();
    let from = to.saturating_sub(ns(since));
    let results = backtest(&store, &rules, from, to, step).await?;
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "from": rfc3339(from),
                "to": rfc3339(to),
                "monitors": results.iter().map(|b| {
                    let mut v = serde_json::to_value(b).unwrap_or(Value::Null);
                    v["verdict"] = Value::String(b.verdict());
                    v
                }).collect::<Vec<_>>(),
            }))?
        );
        return Ok(());
    }
    println!(
        "\nevald monitor test: {} rule{} over the last {} ({} to {})",
        results.len(),
        if results.len() == 1 { "" } else { "s" },
        human(since),
        rfc3339(from),
        rfc3339(to)
    );
    for b in &results {
        println!(
            "\n{}  ({}, window {}, step {}, cooldown {})",
            b.monitor,
            b.threshold,
            human(Duration::from_secs(b.window_secs)),
            human(Duration::from_secs(b.step_secs)),
            human(Duration::from_secs(b.cooldown_secs))
        );
        println!("  {}", b.verdict());
        const SHOWN: usize = 20;
        for e in b.episodes.iter().take(SHOWN) {
            let group = if e.group.is_empty() {
                String::new()
            } else {
                let parts: Vec<String> = e.group.iter().map(|(k, v)| format!("{k}={v}")).collect();
                format!("  {{{}}}", parts.join(", "))
            };
            let resolved = e.resolved_at.map_or_else(
                || "still firing at the end".to_string(),
                |r| format!("resolved {}", rfc3339(r)),
            );
            println!(
                "    {}{group}  peak {}  {resolved}",
                rfc3339(e.fired_at),
                fmt_value(e.peak)
            );
        }
        if b.episodes.len() > SHOWN {
            println!(
                "    ... and {} more (--json for all)",
                b.episodes.len() - SHOWN
            );
        }
        if b.held_by_cooldown > 0 {
            println!(
                "  {} breaching window(s) held back by the cooldown",
                b.held_by_cooldown
            );
        }
        if b.truncated_windows > 0 {
            println!(
                "  {} window(s) returned more than {MAX_GROUPS} groups; the rest were not read",
                b.truncated_windows
            );
        }
    }
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: u64 = 1_000_000_000;

    fn rule(yaml: &str) -> Rule {
        let text = format!("monitors:\n{yaml}");
        Rules::parse(&text, Path::new(".")).unwrap().rules.remove(0)
    }

    const COST: &str = "  - name: session-cost
    sql: SELECT session_id AS session, SUM(cost_usd) AS value FROM spans WHERE start_unix_nano >= {start} AND start_unix_nano < {end} AND session_id IS NOT NULL GROUP BY session_id
    group_by: [session]
    above: 5
    window: 10s
    every: 10s
    cooldown: 30s
";

    fn err(text: &str) -> String {
        format!("{:#}", Rules::parse(text, Path::new(".")).unwrap_err())
    }

    fn obs(group: &str, value: f64) -> Observation {
        Observation {
            group: [("session".to_string(), group.to_string())].into(),
            value,
        }
    }

    #[test]
    fn a_rule_is_validated_before_it_runs() {
        let r = rule(COST);
        assert_eq!(r.threshold, Threshold::Above(5.0));
        assert_eq!(r.window, Duration::from_secs(10));
        assert_eq!(r.cooldown, Duration::from_secs(30));
        assert_eq!(r.severity, "warning");
        let m = |body: &str| format!("monitors:\n  - name: m\n{body}");
        let sql = "    sql: SELECT 1 AS value FROM spans WHERE start_unix_nano >= {start} AND start_unix_nano < {end}\n";
        let cases: &[(String, &str)] = &[
            (m(&format!("{sql}    window: 1h\n")), "needs a threshold"),
            (
                m(&format!("{sql}    window: 1h\n    above: 1\n    below: 0\n")),
                "both above and below",
            ),
            (
                m("    sql: SELECT 1 AS value FROM spans\n    window: 1h\n    above: 1\n"),
                "must read its window",
            ),
            (
                m("    sql: INSERT INTO spans SELECT * FROM spans WHERE {start} < {end}\n    window: 1h\n    above: 1\n"),
                "its query",
            ),
            (
                m(&format!("{sql}    window: 1m\n    every: 5m\n    above: 1\n")),
                "shorter than every",
            ),
            (m(&format!("{sql}    window: 1h\n    above: 1\n    webhook: nope\n")), "not declared"),
            (
                m(&format!("{sql}    window: 1h\n    above: 1\n    labels: {{severity: page}}\n")),
                "set by evald",
            ),
            (
                m(&format!("{sql}    window: 1h\n    above: 1\n    group_by: [value]\n")),
                "a name evald uses",
            ),
            (m(&format!("{sql}    window: 1h\n    above: 1\n    tresh: 2\n")), "unknown field"),
            (m(&format!("{sql}    window: 1x\n    above: 1\n")), "needs a unit"),
            ("monitors: []\n".to_string(), "no monitors"),
            (
                format!("{}{}", m(&format!("{sql}    window: 1h\n    above: 1\n")), &m(&format!("{sql}    window: 1h\n    above: 1\n"))["monitors:\n".len()..]),
                "declared twice",
            ),
        ];
        for (text, want) in cases {
            let e = err(text);
            assert!(e.contains(want), "{want:?} not in {e:?} for\n{text}");
        }
    }

    #[test]
    fn a_webhook_url_with_a_password_is_refused_without_repeating_it() {
        let text = "webhooks:\n  - name: h\n    url: https://user:hunter2-secret@alerts.example/x\n    secret_env: S\nmonitors:\n  - name: m\n    sql: SELECT 1 AS value WHERE {start} < {end}\n    window: 1h\n    above: 1\n";
        let e = err(text);
        assert!(e.contains("carries credentials"), "{e}");
        assert!(!e.contains("hunter2"), "the password is not repeated: {e}");
        let ftp = text.replace("https://user:hunter2-secret@alerts.example/x", "ftp://x");
        assert!(err(&ftp).contains("http:// or https://"));
        // Plain http only to this machine, unless the file opts in.
        let plain = text.replace(
            "https://user:hunter2-secret@alerts.example/x",
            "http://alerts.example/x",
        );
        assert!(err(&plain).contains("plain http:// is only for a receiver on this machine"));
        for local in [
            "http://127.0.0.1:9000/x",
            "http://localhost/x",
            "http://[::1]:9/x",
        ] {
            let ok = text.replace("https://user:hunter2-secret@alerts.example/x", local);
            Rules::parse(&ok, Path::new(".")).unwrap();
        }
        let opted = plain.replace(
            "    secret_env: S\n",
            "    secret_env: S\n    allow_insecure: true\n",
        );
        Rules::parse(&opted, Path::new(".")).unwrap();
        let header = text.replace("user:hunter2-secret@", "").replace(
            "    secret_env: S\n",
            "    secret_env: S\n    headers: {X-Evald-Signature: forged}\n",
        );
        assert!(err(&header).contains("set by evald"));
    }

    #[test]
    fn a_breach_fires_once_and_resolves_once() {
        let r = rule(COST);
        let mut s = RuleState::default();
        assert!(step(&r, &mut s, &[obs("a", 1.0)], 10 * SEC).is_empty());
        let t = step(&r, &mut s, &[obs("a", 6.0), obs("b", 2.0)], 20 * SEC);
        assert_eq!(t.len(), 1);
        assert!(
            matches!(&t[0], Transition::Fire { value, at, .. } if *value == 6.0 && *at == 20 * SEC)
        );
        // Still across: nothing new, however high it goes.
        for at in [30, 40, 50] {
            assert!(step(&r, &mut s, &[obs("a", 9.0)], at * SEC).is_empty());
        }
        // Gone from the result: resolved, once, covering the whole breach.
        let t = step(&r, &mut s, &[], 60 * SEC);
        assert_eq!(
            t,
            vec![Transition::Resolve {
                group: obs("a", 0.0).group,
                value: None,
                since: 20 * SEC,
                at: 60 * SEC,
            }]
        );
        assert!(step(&r, &mut s, &[], 70 * SEC).is_empty());
    }

    #[test]
    fn a_breach_inside_the_cooldown_waits_for_it_and_groups_are_independent() {
        let r = rule(COST); // cooldown 30s
        let mut s = RuleState::default();
        assert_eq!(step(&r, &mut s, &[obs("a", 6.0)], 10 * SEC).len(), 1);
        assert_eq!(step(&r, &mut s, &[obs("a", 1.0)], 20 * SEC).len(), 1); // resolved
                                                                           // A flap 10 s after the fire: held, while another group fires at once.
        let t = step(&r, &mut s, &[obs("a", 7.0), obs("b", 8.0)], 30 * SEC);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].group()["session"], "b");
        assert!(step(&r, &mut s, &[obs("a", 7.0), obs("b", 8.0)], 30 * SEC + 1).is_empty());
        // 30 s after its last fire, `a` is still across: it fires now, once.
        let t = step(&r, &mut s, &[obs("a", 7.0), obs("b", 8.0)], 40 * SEC);
        assert_eq!(t.len(), 1);
        assert!(matches!(&t[0], Transition::Fire { group, .. } if group["session"] == "a"));
        // Quiet groups past their cooldown are forgotten.
        step(&r, &mut s, &[], 50 * SEC);
        step(&r, &mut s, &[], 200 * SEC);
        assert!(s.groups.is_empty(), "{:?}", s.groups);
    }

    #[test]
    fn a_truncated_evaluation_resolves_no_group_it_did_not_read() {
        let r = rule(COST);
        let mut s = RuleState::default();
        assert_eq!(
            step(&r, &mut s, &[obs("a", 6.0), obs("b", 7.0)], 10 * SEC).len(),
            2
        );
        // The next window has more groups than are read; `a` is not among those read.
        let seen = Observed {
            rows: vec![obs("b", 1.0)],
            truncated: true,
        };
        let t = step_observed(&r, &mut s, &seen, 20 * SEC);
        assert_eq!(t.len(), 1, "only `b`, read and recovered, resolves: {t:?}");
        assert_eq!(t[0].group()["session"], "b");
        assert!(s.groups[&group_key(&obs("a", 0.0).group)]
            .firing_since
            .is_some());
        // A complete evaluation that does not show `a` resolves it.
        let t = step(&r, &mut s, &[], 30 * SEC);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].group()["session"], "a");
    }

    #[test]
    fn hmac_matches_rfc_4231_and_the_signature_covers_time_and_body() {
        // RFC 4231, test case 2.
        assert_eq!(
            hex::encode(hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        let s = sign(b"0123456789abcdef", 1_700_000_000, b"{\"a\":1}");
        let want = hex::encode(hmac_sha256(b"0123456789abcdef", b"1700000000.{\"a\":1}"));
        assert_eq!(s, format!("t=1700000000,v1={want}"));
        assert_ne!(s, sign(b"0123456789abcdef", 1_700_000_001, b"{\"a\":1}"));
        assert_ne!(s, sign(b"0123456789abcdef", 1_700_000_000, b"{\"a\":2}"));
    }

    #[test]
    fn the_body_is_alertmanagers_webhook_payload() {
        let mut r = rule(COST);
        r.webhook = Some("oncall".into());
        r.labels = [("team".to_string(), "ml".to_string())].into();
        r.summary = Some("session {session} spent ${value}".into());
        let fire = Transition::Fire {
            group: obs("s1", 0.0).group,
            value: 6.5,
            at: 1_700_000_000 * SEC,
        };
        let resolve = Transition::Resolve {
            group: obs("s1", 0.0).group,
            value: Some(1.0),
            since: 1_700_000_000 * SEC,
            at: 1_700_000_600 * SEC,
        };
        let n = notifications(&r, &[fire.clone(), resolve.clone()], 0);
        assert_eq!(n.len(), 2, "one body per status");
        let b: Value = serde_json::from_str(&n[0].body).unwrap();
        assert_eq!(b["version"], "4");
        assert_eq!(b["status"], "firing");
        assert_eq!(b["receiver"], "oncall");
        assert_eq!(b["groupLabels"]["alertname"], "session-cost");
        let a = &b["alerts"][0];
        assert_eq!(a["labels"]["alertname"], "session-cost");
        assert_eq!(a["labels"]["session"], "s1");
        assert_eq!(a["labels"]["team"], "ml");
        assert_eq!(a["labels"]["severity"], "warning");
        assert_eq!(a["annotations"]["summary"], "session s1 spent $6.5");
        assert_eq!(a["annotations"]["threshold"], "above 5");
        assert_eq!(a["startsAt"], "2023-11-14T22:13:20.000Z");
        assert_eq!(a["endsAt"], ZERO_TIME);
        let resolved: Value = serde_json::from_str(&n[1].body).unwrap();
        assert_eq!(resolved["status"], "resolved");
        assert_eq!(resolved["alerts"][0]["endsAt"], "2023-11-14T22:23:20.000Z");
        // One alert's identity across its two states; its delivery ids differ, and are stable.
        assert_eq!(a["fingerprint"], resolved["alerts"][0]["fingerprint"]);
        assert_ne!(n[0].id, n[1].id);
        assert_eq!(n[0].id, notifications(&r, &[fire], 99)[0].id);
        r.webhook = None;
        assert!(notifications(&r, &[resolve], 0).is_empty());
    }

    #[test]
    fn many_alerts_are_split_across_bodies() {
        let mut r = rule(COST);
        r.webhook = Some("h".into());
        let fires: Vec<Transition> = (0..250)
            .map(|i| Transition::Fire {
                group: obs(&format!("s{i}"), 0.0).group,
                value: 9.0,
                at: SEC,
            })
            .collect();
        let n = notifications(&r, &fires, 0);
        assert_eq!(
            n.iter().map(|p| p.alerts).collect::<Vec<_>>(),
            [100, 100, 50]
        );
        let ids: BTreeSet<&str> = n.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids.len(), 3);
    }

    // ---- against a store ----

    async fn store_with(dir: &Path, spans: Vec<NormalizedSpan>) -> Store {
        let store = Store::open(dir, crate::StoreConfig::default()).unwrap();
        store.append(spans).await.unwrap();
        store
    }

    fn costed(id: u64, session: &str, at: u64, cost: f64) -> NormalizedSpan {
        let mut s = crate::store::test_span(&format!("{id:032x}"), &format!("{id:016x}"), at);
        s.session_id = Some(session.into());
        s.cost_usd = Some(cost);
        s.oi_kind = Some("LLM".into());
        s
    }

    /// Session `a` spends 2 then 4 then 1 per 10 s window; `b` spends 6 in one window.
    fn spend() -> Vec<NormalizedSpan> {
        vec![
            costed(1, "a", 1_000 * SEC + 1, 2.0),
            costed(2, "a", 1_010 * SEC + 1, 4.0),
            costed(3, "a", 1_010 * SEC + 2, 3.0),
            costed(4, "b", 1_010 * SEC + 3, 6.0),
            costed(5, "a", 1_020 * SEC + 1, 1.0),
        ]
    }

    #[tokio::test]
    async fn a_backtest_says_when_the_rule_would_have_fired() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_with(dir.path(), spend()).await;
        let rules = Rules::parse(&format!("monitors:\n{COST}"), Path::new(".")).unwrap();
        let bt = backtest(&store, &rules, 1_000 * SEC, 1_060 * SEC, None)
            .await
            .unwrap();
        let b = &bt[0];
        // Windows end at 1010, 1020, ... 1060: six of them.
        assert_eq!(b.windows, 6);
        assert_eq!(b.windows_with_rows, 3);
        assert_eq!((b.min, b.max), (Some(1.0), Some(7.0)));
        let fired: Vec<(&str, u64, Option<u64>, f64)> = b
            .episodes
            .iter()
            .map(|e| {
                (
                    e.group["session"].as_str(),
                    e.fired_at / SEC,
                    e.resolved_at.map(|r| r / SEC),
                    e.peak,
                )
            })
            .collect();
        // [1010,1020) holds a = 4 + 3 and b = 6: both fire at 1020, both resolve at 1030.
        assert_eq!(
            fired,
            [
                ("a", 1_020, Some(1_030), 7.0),
                ("b", 1_020, Some(1_030), 6.0)
            ]
        );
        assert!(b.verdict().starts_with("fired 2 times"), "{}", b.verdict());

        let quiet = Rules::parse(
            &format!("monitors:\n{}", COST.replace("above: 5", "above: 50")),
            Path::new("."),
        )
        .unwrap();
        let b = &backtest(&store, &quiet, 1_000 * SEC, 1_060 * SEC, None)
            .await
            .unwrap()[0];
        assert!(b.episodes.is_empty());
        assert!(
            b.verdict().starts_with("never fired: values 1 .. 7"),
            "{}",
            b.verdict()
        );

        let nothing = Rules::parse(
            &format!(
                "monitors:\n{}",
                COST.replace("session_id IS NOT NULL", "session_id = 'nobody'")
            ),
            Path::new("."),
        )
        .unwrap();
        let b = &backtest(&store, &nothing, 1_000 * SEC, 1_060 * SEC, None)
            .await
            .unwrap()[0];
        assert!(
            b.verdict().starts_with("no rows in any of 6 windows"),
            "{}",
            b.verdict()
        );

        let wrong = Rules::parse(
            &format!(
                "monitors:\n{}",
                COST.replace("SUM(cost_usd) AS value", "SUM(cost_usd) AS total")
            ),
            Path::new("."),
        )
        .unwrap();
        let e = format!(
            "{:#}",
            backtest(&store, &wrong, 0, SEC, None).await.unwrap_err()
        );
        assert!(
            e.contains("no `value` column (it returns session, total)"),
            "{e}"
        );
    }

    #[tokio::test]
    async fn state_and_pending_notifications_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let store = store_with(data, spend()).await;
        let text = format!(
            "webhooks:\n  - name: h\n    url: http://127.0.0.1:9/x\n    secret_env: S\nmonitors:\n{COST}    webhook: h\n"
        );
        let open = || async {
            Monitors::assemble(&store, Rules::parse(&text, Path::new(".")).unwrap(), data)
                .await
                .unwrap()
        };
        let m = open().await;
        // The window [1010, 1020) breaches for a and b.
        let t = m.tick(1_020 * SEC).await.unwrap();
        assert_eq!(t.transitions.len(), 2);
        assert_eq!(m.outbox().unwrap().len(), 1, "two fires, one body");
        // The same instant again is not due.
        assert!(m.tick(1_020 * SEC + 5).await.unwrap().evaluated.is_empty());
        drop(m);

        // Restarted while still inside the breach: nothing fires again, nothing is forgotten.
        let m = open().await;
        let pending = m.outbox().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].status, "firing");
        // Re-evaluating the same window (the server died before it could note it, say) decides
        // nothing new: both groups are already firing.
        let mut db_state = m.db.rule("session-cost").unwrap().unwrap();
        db_state.last_eval = Some(1_010 * SEC);
        m.db.commit("session-cost", &db_state, &[]).unwrap();
        drop(m);
        let m = open().await;
        let t = m.tick(1_020 * SEC).await.unwrap();
        assert_eq!(t.evaluated, ["session-cost"]);
        assert!(t.transitions.is_empty(), "{:?}", t.transitions);
        assert_eq!(
            m.outbox().unwrap(),
            pending,
            "the same notification, same id"
        );

        // The breach ends: one resolve body joins the undelivered fire.
        let t = m.tick(1_030 * SEC).await.unwrap();
        assert_eq!(t.transitions.len(), 2);
        let statuses: Vec<String> = m.outbox().unwrap().into_iter().map(|p| p.status).collect();
        assert_eq!(statuses, ["firing", "resolved"]);

        // The history is in the store: one trace per breach, a fire and a resolve in each.
        let rows = crate::sql::query(
            &store,
            "SELECT trace_id, name FROM spans WHERE service_name = 'evald.monitor' ORDER BY name",
            100,
        )
        .await
        .unwrap()
        .rows;
        assert_eq!(rows.len(), 4, "{rows:?}");
        let traces: BTreeSet<&str> = rows.iter().filter_map(|r| r["trace_id"].as_str()).collect();
        assert_eq!(traces.len(), 2);
    }

    #[tokio::test]
    async fn a_rule_with_a_webhook_needs_the_webhook_build_and_its_secret() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_with(dir.path(), spend()).await;
        let path = dir.path().join("rules.yaml");
        std::fs::write(
            &path,
            format!(
                "webhooks:\n  - name: h\n    url: http://127.0.0.1:9/x\n    secret_env: EVALD_TEST_MONITOR_SECRET_UNSET\nmonitors:\n{COST}    webhook: h\n"
            ),
        )
        .unwrap();
        let e = format!(
            "{:#}",
            Monitors::open(&store, &path, dir.path())
                .await
                .err()
                .unwrap()
        );
        if cfg!(feature = "webhook") {
            assert!(
                e.contains("EVALD_TEST_MONITOR_SECRET_UNSET is not set"),
                "{e}"
            );
        } else {
            assert!(e.contains("rebuild with `--features webhook`"), "{e}");
        }
        // Without `webhook:` the default build watches, records and logs.
        std::fs::write(&path, format!("monitors:\n{COST}")).unwrap();
        let m = Monitors::open(&store, &path, dir.path()).await.unwrap();
        assert_eq!(m.tick(1_020 * SEC).await.unwrap().transitions.len(), 2);
        assert!(m.outbox().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_example_rules_run_against_a_real_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_with(dir.path(), spend()).await;
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/monitors.yaml");
        let rules = Rules::load(&path).unwrap();
        assert!(rules.rules.len() >= 5);
        let results = backtest(
            &store,
            &rules,
            1_000 * SEC,
            1_100 * SEC,
            Some(Duration::from_secs(10)),
        )
        .await
        .unwrap();
        // These spans carry no service name, as from an app that never set `service.name`.
        // Over an hour, session a spends 10 and b 6, both above 5: the example's filter on
        // evald's own spans must not drop them along the way.
        let cost = results
            .iter()
            .find(|b| b.monitor == "session-cost")
            .unwrap();
        let fired: std::collections::BTreeSet<&str> = cost
            .episodes
            .iter()
            .map(|e| e.group["session"].as_str())
            .collect();
        assert_eq!(fired, ["a", "b"].into(), "{}", cost.verdict());
    }

    #[test]
    fn durations_read_and_print_alike() {
        for (s, secs) in [("30s", 30), ("5m", 300), ("1h", 3_600), ("7d", 604_800)] {
            assert_eq!(parse_duration(s).unwrap(), Duration::from_secs(secs));
            assert_eq!(human(Duration::from_secs(secs)), s);
        }
        assert_eq!(human(Duration::from_secs(90)), "90s");
        assert!(parse_duration("5").is_err());
        assert!(parse_duration("m").is_err());
    }
}
