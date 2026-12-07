//! Cost & token attribution report (`evald cost`).
//!
//! Groups the already-normalized per-span `cost_usd` + token counts by an attribution
//! dimension (model / user / session / service / provider), straight over the `spans` SQL
//! table — no new storage, the data is captured at ingest. Spans that lack the dimension are
//! surfaced as `(untagged)`, so **partial tagging** (the usual attribution failure — you can't
//! govern spend you can't attribute) is visible rather than silently folded away.
//!
//! `cost_usd` is the span's own `llm.cost.*` when it carried one, and otherwise the cost
//! [`crate::price`] derived at ingest from the span's model and token counts. Nothing marks a
//! derived cost per span: a reported cost always comes with the attribute it was read from
//! ([`crate::price::COST_ATTRIBUTES`], kept in `raw_attributes`), so a span with a cost and no such
//! attribute was priced by evald. A span whose model is not in the price table has no cost and is
//! shown as `(no price)`, never `$0`. `evald cost --price-table <file>` **re-prices in the query**
//! from the stored token counts (only spans whose cost was derived or is missing; a cost the
//! instrumentor reported is kept) and rewrites nothing.

use std::path::Path;

use crate::{Store, StoreConfig};

/// The attribution dimension to group spend by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dimension {
    Model,
    User,
    Session,
    Service,
    Provider,
    /// A value read from each span's attributes: the app's or the prompt's version, or any
    /// attribute ([`crate::facet`]).
    Facet(crate::facet::Facet),
}

impl Dimension {
    /// Parse the `--by` value.
    pub fn parse(s: &str) -> anyhow::Result<Dimension> {
        if let Some(facet) = crate::facet::Facet::parse(s)? {
            return Ok(Dimension::Facet(facet));
        }
        Ok(match s.to_ascii_lowercase().as_str() {
            "model" => Dimension::Model,
            "user" => Dimension::User,
            "session" => Dimension::Session,
            "service" => Dimension::Service,
            "provider" => Dimension::Provider,
            other => anyhow::bail!(
                "unknown --by {other:?} (expected one of: model, user, session, service, \
                 provider, {})",
                crate::facet::FACETS_HELP
            ),
        })
    }

    /// The SQL over `spans` this dimension groups on: a column, or a facet's expression.
    fn column(&self) -> String {
        match self {
            Dimension::Model => "model".into(),
            Dimension::User => "user_id".into(),
            Dimension::Session => "session_id".into(),
            Dimension::Service => "service_name".into(),
            Dimension::Provider => "provider".into(),
            Dimension::Facet(f) => f.sql(),
        }
    }

    /// Human label for the report header.
    fn label(&self) -> String {
        match self {
            Dimension::Model => "model".into(),
            Dimension::User => "user".into(),
            Dimension::Session => "session".into(),
            Dimension::Service => "service".into(),
            Dimension::Provider => "provider".into(),
            Dimension::Facet(f) => f.label(),
        }
    }
}

/// Run the attribution query and return the rows (one JSON object per attribution group, keyed
/// `attribution` / `spans` / `tokens` / `cost_usd`). Factored out of [`cost_command`] so it is
/// testable without capturing stdout.
pub async fn cost_rows(
    store: &Store,
    dimension: &Dimension,
    limit: usize,
) -> anyhow::Result<Vec<serde_json::Value>> {
    let col = dimension.column();
    // Order biggest spend first (NULLs last so a populated row never hides behind an unknown-cost
    // one). `missing_cost` counts the spans in each bucket that carry no `cost_usd`, so a bucket
    // with mixed known/unknown cost can be flagged partial instead of silently understating spend.
    // GROUP BY the RAW column (not COALESCE) so a real value literally named '(untagged)' stays its
    // own group instead of merging into the NULL bucket; the '(untagged)' label is applied in the
    // projection only, for display.
    let sql = format!(
        "SELECT CASE WHEN {col} IS NULL THEN '(untagged)' ELSE {col} END AS attribution, \
                COUNT(*) AS spans, \
                SUM(total_tokens) AS tokens, \
                SUM(cost_usd) AS cost_usd, \
                SUM(CASE WHEN cost_usd IS NULL THEN 1 ELSE 0 END) AS missing_cost \
         FROM spans \
         GROUP BY {col} \
         ORDER BY cost_usd DESC NULLS LAST, spans DESC"
    );
    Ok(crate::sql::query(store, &sql, limit).await?.rows)
}

/// The TRUE grand totals over **every** span (no `GROUP BY`, no `limit`) — so the footer is a real
/// total, not the sum of only the displayed (possibly limited) buckets. Also returns the total
/// number of attribution groups (to report truncation) and how many spans lack `cost_usd` (to
/// mark the total partial). Returns one JSON row.
async fn grand_total(store: &Store, dimension: &Dimension) -> anyhow::Result<serde_json::Value> {
    let col = dimension.column();
    // groups = distinct non-null values + 1 for the NULL/untagged bucket if any exists. Counting
    // DISTINCT COALESCE(...) would fold a real '(untagged)' value into the NULL count and
    // undercount by one.
    let sql = format!(
        "SELECT COUNT(*) AS spans, \
                SUM(total_tokens) AS tokens, \
                SUM(cost_usd) AS cost_usd, \
                SUM(CASE WHEN cost_usd IS NULL THEN 1 ELSE 0 END) AS missing_cost, \
                COUNT(DISTINCT {col}) \
                  + CASE WHEN SUM(CASE WHEN {col} IS NULL THEN 1 ELSE 0 END) > 0 THEN 1 ELSE 0 END \
                  AS groups \
         FROM spans"
    );
    Ok(crate::sql::query(store, &sql, 1)
        .await?
        .rows
        .into_iter()
        .next()
        .unwrap_or_else(|| serde_json::json!({})))
}

/// Rows fetched when re-pricing: one per distinct (attribution, model, token counts, flags), so
/// this bounds the *distinct* usage shapes, not the span count.
const REPRICE_MAX_GROUPS: usize = 1_000_000;

/// `evald cost` — open the store, run the attribution report, print it. With `price_table`, the
/// costs are re-priced from the stored token counts under that table (layered over the baseline).
pub async fn cost_command(
    dimension: &Dimension,
    data_dir: &Path,
    limit: usize,
    price_table: Option<&Path>,
    as_json: bool,
) -> anyhow::Result<()> {
    let store = Store::open(
        data_dir,
        StoreConfig {
            compact_interval: None,
            ..StoreConfig::default()
        },
    )
    .map_err(|e| anyhow::anyhow!("opening store at {}: {e}", data_dir.display()))?;
    let (rows, total, repriced) = match price_table {
        None => (
            cost_rows(&store, dimension, limit).await?,
            grand_total(&store, dimension).await?,
            None,
        ),
        Some(path) => {
            let table = crate::price::PriceTable::load_over_baseline(path)?;
            crate::price::warn_if_stale(&table);
            let (rows, total) = reprice(&store, dimension, limit, &table).await?;
            (rows, total, Some((table.version.clone(), table.len())))
        }
    };
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&cost_json(dimension, &rows, &total, repriced))?
        );
        return Ok(());
    }
    if let Some((version, models)) = &repriced {
        println!("\nre-priced under table {version} ({models} models); stored spans are unchanged");
    }
    print_report(dimension, &rows, &total);
    Ok(())
}

/// `evald cost --json`: the rows and the total the table is printed from, with counts as
/// numbers. `cost_usd` is `null` where no span of the row had a cost; `missing_cost` counts
/// the spans without one, so a cost beside a non-zero `missing_cost` understates spend.
/// `groups` is how many groups there are in all, of which `rows` holds the top `--limit`.
pub fn cost_json(
    dimension: &Dimension,
    rows: &[serde_json::Value],
    total: &serde_json::Value,
    repriced: Option<(String, usize)>,
) -> serde_json::Value {
    let count = |v: &serde_json::Value| json_i64(v);
    let tokens = |v: &serde_json::Value| (!v.is_null()).then(|| json_i64(v));
    let rows: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            serde_json::json!({
                "attribution": r["attribution"],
                "spans": count(&r["spans"]),
                "tokens": tokens(&r["tokens"]),
                "cost_usd": r["cost_usd"].as_f64(),
                "missing_cost": count(&r["missing_cost"]),
            })
        })
        .collect();
    serde_json::json!({
        "by": dimension.label(),
        "rows": rows,
        "total": {
            "spans": count(&total["spans"]),
            "tokens": tokens(&total["tokens"]),
            "cost_usd": total["cost_usd"].as_f64(),
            "missing_cost": count(&total["missing_cost"]),
            "groups": count(&total["groups"]),
        },
        "repriced_under": repriced.map(|(version, models)| serde_json::json!({
            "version": version,
            "models": models,
        })),
    })
}

/// One row per distinct usage shape (attribution, model, token counts, cost, flags) among the
/// spans `filter` selects, with `n` the spans of that shape: re-pricing reads these, so the work
/// is bounded by the distinct shapes, not the span count.
async fn usage_shapes(
    store: &Store,
    col: &str,
    filter: &str,
) -> anyhow::Result<Vec<serde_json::Value>> {
    use crate::price::COST_ATTRIBUTES;
    // A derived cost is one evald filled in: the span has a cost and none of the attributes a
    // reported cost is read from (the normalizer keeps every attribute, so a reported cost always
    // carries its key). Nothing per span says "derived" — that is the point of not stamping it.
    let not_reported = COST_ATTRIBUTES
        .iter()
        .map(|k| format!(r#"raw_attributes_json NOT LIKE '%"{k}":%'"#))
        .collect::<Vec<_>>()
        .join(" AND ");
    // Group by the usage shape so identical requests collapse to one row: the number of rows
    // is the number of DISTINCT (model, token counts), not the number of spans.
    // The service tier the span ran on, and the model it asked for, price it as at ingest
    // (`price::derive`).
    let tier = crate::price::service_tier_sql();
    // One column per requested-model attribute, so each is tried in turn, as at ingest.
    let requested = crate::price::requested_model_sql();
    let requested_cols = (0..requested.len())
        .map(|i| format!("requested_model_{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let requested_exprs = requested
        .iter()
        .enumerate()
        .map(|(i, e)| format!("{e} AS requested_model_{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let group_by = (1..=13 + requested.len())
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        r#"SELECT attribution, model, prompt_tokens, completion_tokens, total_tokens,
                  cache_read_tokens, cache_write_tokens, reasoning_tokens, cost_usd,
                  derived, cache_excl, reasoning_add, service_tier, {requested_cols},
                  COUNT(*) AS n
           FROM (SELECT {col} AS attribution, model, prompt_tokens, completion_tokens,
                        total_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens,
                        cost_usd, {tier} AS service_tier, {requested_exprs},
                        CASE WHEN cost_usd IS NOT NULL AND {not_reported}
                             THEN 1 ELSE 0 END AS derived,
                        CASE WHEN raw_attributes_json LIKE '%"evald.cost.basis":"%cache_excl%'
                             THEN 1 ELSE 0 END AS cache_excl,
                        CASE WHEN raw_attributes_json LIKE '%"evald.cost.basis":"%reasoning_add%'
                             THEN 1 ELSE 0 END AS reasoning_add
                 FROM spans WHERE {filter})
           GROUP BY {group_by}"#
    );
    let resp = crate::sql::query(store, &sql, REPRICE_MAX_GROUPS).await?;
    if resp.truncated {
        anyhow::bail!("more than {REPRICE_MAX_GROUPS} distinct usage shapes; cannot re-price");
    }
    Ok(resp.rows)
}

/// The token counts of a usage-shape row.
fn shape_tokens(r: &serde_json::Value) -> crate::model::Tokens {
    let opt = |k: &str| r[k].as_u64().or_else(|| r[k].as_i64().map(|v| v as u64));
    crate::model::Tokens {
        prompt: opt("prompt_tokens"),
        completion: opt("completion_tokens"),
        total: opt("total_tokens"),
        cache_read: opt("cache_read_tokens"),
        cache_write: opt("cache_write_tokens"),
        reasoning: opt("reasoning_tokens"),
    }
}

/// How a shape's counts are to be read: the basis evald recorded when it priced the span at
/// ingest, else worked out from the counts.
fn shape_basis(
    r: &serde_json::Value,
    tokens: &crate::model::Tokens,
    derived: bool,
) -> crate::price::Basis {
    use crate::price::{detect_basis, Basis};
    if derived {
        return Basis {
            cache_excl: json_i64(&r["cache_excl"]) == 1,
            reasoning_add: json_i64(&r["reasoning_add"]) == 1,
        };
    }
    // Legacy span: only the stored total is left to read the counts by, and the normalizer
    // synthesises that column as prompt + completion when the instrumentor reported no total
    // (which `price::reported_total` avoids at ingest by reading the raw attribute). A
    // synthesized total is not evidence: it makes `extra` zero, which would silence the "cache
    // larger than the whole prompt" rule and price a cached span inclusively. Drop it and let
    // the arithmetic decide.
    let synthesized = tokens.prompt.zip(tokens.completion).map(|(p, c)| p + c);
    detect_basis(tokens, tokens.total.filter(|t| Some(*t) != synthesized))
}

/// The attribution report with every derivable cost recomputed under `table`, from the stored
/// token counts. A span whose cost the instrumentor reported keeps that cost; a span whose cost
/// evald derived at ingest (or that has none) is priced again. Returns the same row shape as
/// [`cost_rows`] plus the grand total, so [`print_report`] renders either.
pub async fn reprice(
    store: &Store,
    dimension: &Dimension,
    limit: usize,
    table: &crate::price::PriceTable,
) -> anyhow::Result<(Vec<serde_json::Value>, serde_json::Value)> {
    use crate::price::price_tokens;

    #[derive(Default)]
    struct Acc {
        spans: i64,
        tokens: i64,
        cost: Option<f64>,
        missing: i64,
    }
    let mut groups: std::collections::BTreeMap<String, Acc> = Default::default();
    let mut all = Acc::default();
    for r in &usage_shapes(store, &dimension.column(), "TRUE").await? {
        let n = json_i64(&r["n"]);
        let key = r["attribution"]
            .as_str()
            .unwrap_or("(untagged)")
            .to_string();
        let tokens = shape_tokens(r);
        let derived = json_i64(&r["derived"]) == 1;
        let stored = r["cost_usd"].as_f64();
        let per_span: Option<f64> = match stored {
            // The instrumentor's own number: kept.
            Some(c) if !derived => Some(c),
            // Derived at ingest, or absent: price it again under this table.
            _ => r["model"].as_str().and_then(|m| {
                if tokens.prompt.is_none() && tokens.completion.is_none() {
                    return None;
                }
                let requested: Vec<&str> = (0..crate::price::REQUESTED_MODEL_ATTRIBUTES.len())
                    .filter_map(|i| r.get(format!("requested_model_{i}"))?.as_str())
                    .collect();
                let (_, price) = crate::price::lookup_for(table, m, &requested)?;
                let tier = crate::price::ServiceTier::parse(
                    r["service_tier"].as_str().unwrap_or_default(),
                );
                Some(price_tokens(
                    price.for_tier(tier),
                    &tokens,
                    shape_basis(r, &tokens, derived),
                ))
            }),
        };
        let toks = tokens.total.unwrap_or(0) as i64 * n;
        for a in [groups.entry(key).or_default(), &mut all] {
            a.spans += n;
            a.tokens += toks;
            match per_span {
                Some(c) => *a.cost.get_or_insert(0.0) += c * n as f64,
                None => a.missing += n,
            }
        }
    }

    let row = |k: &str, a: &Acc| {
        serde_json::json!({
            "attribution": k, "spans": a.spans, "tokens": a.tokens,
            "cost_usd": a.cost, "missing_cost": a.missing,
        })
    };
    let mut rows: Vec<serde_json::Value> = groups.iter().map(|(k, a)| row(k, a)).collect();
    rows.sort_by(|a, b| {
        let (ca, cb) = (a["cost_usd"].as_f64(), b["cost_usd"].as_f64());
        // Biggest spend first, unknown cost last, then most spans (the SQL report's order).
        cb.partial_cmp(&ca)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(json_i64(&b["spans"]).cmp(&json_i64(&a["spans"])))
    });
    let mut total = row("TOTAL", &all);
    total["groups"] = serde_json::json!(groups.len());
    rows.truncate(limit);
    Ok((rows, total))
}

/// `models` as a SQL `IN (…)` list, quoted.
fn sql_in(models: &[String]) -> String {
    models
        .iter()
        .map(|m| format!("'{}'", m.replace('\'', "''")))
        .collect::<Vec<_>>()
        .join(", ")
}

/// One row of [`reprice_as`]: a group's model calls, what they cost as stored, and what the same
/// tokens cost at the hosted model's list price.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct AsHostedRow {
    pub attribution: String,
    pub calls: i64,
    pub tokens: i64,
    /// The stored cost, where the calls had one (`None`: none did).
    pub cost_usd: Option<f64>,
    /// Calls with no stored cost.
    pub missing_cost: i64,
    pub as_hosted_usd: f64,
    /// Calls with no token counts, so they could not be re-priced.
    pub no_tokens: i64,
}

/// What this traffic would have cost at `hosted`'s list price: every model call (of `models`,
/// when given) priced from its own token counts under the hosted model's rates, beside the cost
/// stored for it. Groups by `dimension`; the last row is the total.
pub async fn reprice_as(
    store: &Store,
    dimension: &Dimension,
    limit: usize,
    table: &crate::price::PriceTable,
    hosted: &str,
    models: &[String],
) -> anyhow::Result<Vec<AsHostedRow>> {
    use crate::price::price_tokens;
    let (_, price) = table.lookup(hosted).ok_or_else(|| {
        anyhow::anyhow!(
            "{hosted:?} is not in the price table — name a model it prices (`evald cost --by \
             model` shows what is priced), or add it with --price-table"
        )
    })?;
    let mut filter = crate::latency::LLM_PREDICATE.to_string();
    if !models.is_empty() {
        filter = format!("{filter} AND model IN ({})", sql_in(models));
    }
    let mut groups: std::collections::BTreeMap<String, AsHostedRow> = Default::default();
    let blank = |k: &str| AsHostedRow {
        attribution: k.to_string(),
        calls: 0,
        tokens: 0,
        cost_usd: None,
        missing_cost: 0,
        as_hosted_usd: 0.0,
        no_tokens: 0,
    };
    let mut total = blank("TOTAL");
    for r in &usage_shapes(store, &dimension.column(), &filter).await? {
        let n = json_i64(&r["n"]);
        let key = r["attribution"]
            .as_str()
            .unwrap_or("(untagged)")
            .to_string();
        let tokens = shape_tokens(r);
        let derived = json_i64(&r["derived"]) == 1;
        let priced = (tokens.prompt.is_some() || tokens.completion.is_some())
            .then(|| price_tokens(price, &tokens, shape_basis(r, &tokens, derived)));
        let entry = groups.entry(key.clone()).or_insert_with(|| blank(&key));
        for a in [entry, &mut total] {
            a.calls += n;
            a.tokens += tokens.total.unwrap_or(0) as i64 * n;
            match r["cost_usd"].as_f64() {
                Some(c) => *a.cost_usd.get_or_insert(0.0) += c * n as f64,
                None => a.missing_cost += n,
            }
            match priced {
                Some(c) => a.as_hosted_usd += c * n as f64,
                None => a.no_tokens += n,
            }
        }
    }
    let mut rows: Vec<AsHostedRow> = groups.into_values().collect();
    rows.sort_by(|a, b| {
        b.as_hosted_usd
            .total_cmp(&a.as_hosted_usd)
            .then(b.calls.cmp(&a.calls))
    });
    rows.truncate(limit);
    rows.push(total);
    Ok(rows)
}

fn print_as_hosted(dimension: &Dimension, hosted: &str, price: (f64, f64), rows: &[AsHostedRow]) {
    let col = format!("as {}", truncate(hosted, 20));
    println!(
        "\nevald cost — model calls by {}, priced as {hosted} (${:.2} / ${:.2} per 1M input / output)",
        dimension.label(),
        price.0 * 1e6,
        price.1 * 1e6
    );
    println!(
        "{:<28} {:>10} {:>16} {:>13} {:>16}",
        dimension.label(),
        "calls",
        "tokens",
        "cost_usd",
        col
    );
    for r in rows {
        let stored = match r.cost_usd {
            Some(c) if r.missing_cost > 0 => format!("${c:.4}*"),
            Some(c) => format!("${c:.4}"),
            None => "(no price)".to_string(),
        };
        let hosted = if r.no_tokens > 0 {
            format!("${:.4}*", r.as_hosted_usd)
        } else {
            format!("${:.4}", r.as_hosted_usd)
        };
        println!(
            "{:<28} {:>10} {:>16} {:>13} {:>16}",
            truncate(&r.attribution, 28),
            r.calls,
            r.tokens,
            stored,
            hosted
        );
    }
    let total = rows.last().expect("the total row");
    if total.missing_cost > 0 {
        println!(
            "\nnote: {} call(s) have no stored cost (`*` where some of a row's calls do, \
             `(no price)` where none do): a self-hosted model is unpriced until it is in \
             --price-table, and `evald cost gpu-rate` derives a rate for it.",
            total.missing_cost
        );
    }
    if total.no_tokens > 0 {
        println!(
            "note: `*` in the last column: {} call(s) carry no token counts, so they are not in it.",
            total.no_tokens
        );
    }
}

/// The amortised rate of a self-hosted model: what its GPUs cost over a window, spread over the
/// tokens the traffic evald saw used.
#[derive(Debug, Clone, PartialEq)]
pub struct GpuRate {
    pub models: Vec<String>,
    pub window_hours: f64,
    pub gpus: u32,
    pub gpu_hour_usd: f64,
    /// `gpus × window_hours × gpu_hour_usd`.
    pub gpu_cost_usd: f64,
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// The first call's start and the last call's end in the window (unix ns).
    pub first_unix_nano: Option<u64>,
    pub last_unix_nano: Option<u64>,
    /// How much of the window the calls span, in `[0, 1]`.
    pub coverage: f64,
    /// An output token costs this many input tokens' worth of GPU time.
    pub output_ratio: f64,
    pub input_per_token: f64,
    pub output_per_token: f64,
}

/// The checks both `gpu-rate` modes make; the window in nanoseconds.
fn gpu_rate_args(
    models: &[String],
    window: std::time::Duration,
    gpus: u32,
    gpu_hour_usd: f64,
    output_ratio: f64,
) -> anyhow::Result<u64> {
    anyhow::ensure!(
        !models.is_empty(),
        "name the model(s) these GPUs serve with --model"
    );
    anyhow::ensure!(gpus > 0, "--gpus must be at least 1");
    anyhow::ensure!(
        gpu_hour_usd.is_finite() && gpu_hour_usd > 0.0,
        "--gpu-hour-usd must be a positive amount"
    );
    anyhow::ensure!(
        output_ratio.is_finite() && output_ratio > 0.0,
        "--output-ratio must be positive"
    );
    let window_ns = window.as_nanos().min(u64::MAX as u128) as u64;
    anyhow::ensure!(window_ns > 0, "--since must be a positive window");
    Ok(window_ns)
}

/// [`GpuRate`] for `models` over the `window` ending at `now_unix_nano`.
#[allow(clippy::too_many_arguments)]
pub async fn gpu_rate(
    store: &Store,
    models: &[String],
    window: std::time::Duration,
    now_unix_nano: u64,
    gpus: u32,
    gpu_hour_usd: f64,
    output_ratio: f64,
) -> anyhow::Result<GpuRate> {
    let window_ns = gpu_rate_args(models, window, gpus, gpu_hour_usd, output_ratio)?;
    let cutoff = now_unix_nano.saturating_sub(window_ns);
    let sql = format!(
        "SELECT COUNT(*) AS calls, SUM(prompt_tokens) AS input, SUM(completion_tokens) AS output, \
                MIN(start_unix_nano) AS first, MAX(end_unix_nano) AS last \
         FROM spans WHERE {} AND model IN ({}) AND start_unix_nano >= {cutoff}",
        crate::latency::LLM_PREDICATE,
        sql_in(models)
    );
    let row = crate::sql::query(store, &sql, 1)
        .await?
        .rows
        .into_iter()
        .next()
        .unwrap_or_default();
    let u = |k: &str| {
        row[k]
            .as_u64()
            .or_else(|| row[k].as_i64().map(|v| v.max(0) as u64))
    };
    let (calls, input, output) = (
        u("calls").unwrap_or(0),
        u("input").unwrap_or(0),
        u("output").unwrap_or(0),
    );
    let weighted = input as f64 + output_ratio * output as f64;
    anyhow::ensure!(
        weighted > 0.0,
        "no tokens from {} in the last {:.1} h: nothing to spread the GPU cost over (check the \
         model names with `evald cost --by model`)",
        models.join(", "),
        window.as_secs_f64() / 3600.0
    );
    let window_hours = window.as_secs_f64() / 3600.0;
    let gpu_cost_usd = f64::from(gpus) * window_hours * gpu_hour_usd;
    let input_per_token = gpu_cost_usd / weighted;
    let (first, last) = (u("first"), u("last"));
    let coverage = match (first, last) {
        (Some(a), Some(b)) if b > a => ((b - a) as f64 / window_ns as f64).min(1.0),
        _ => 0.0,
    };
    Ok(GpuRate {
        models: models.to_vec(),
        window_hours,
        gpus,
        gpu_hour_usd,
        gpu_cost_usd,
        calls,
        input_tokens: input,
        output_tokens: output,
        first_unix_nano: first,
        last_unix_nano: last,
        coverage,
        output_ratio,
        input_per_token,
        output_per_token: input_per_token * output_ratio,
    })
}

/// A price-table overlay entry for each model, at the derived rate.
pub fn gpu_rate_overlay(r: &GpuRate) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    for m in &r.models {
        out.insert(
            m.clone(),
            serde_json::json!({
                "input_cost_per_token": r.input_per_token,
                "output_cost_per_token": r.output_per_token,
            }),
        );
    }
    serde_json::Value::Object(out)
}

/// One model's part of a GPU bill spread by measured busy time ([`gpu_rate_measured`]).
#[derive(Debug, Clone, PartialEq)]
pub struct MeasuredModel {
    pub model: String,
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// The busy GPU-hours spread to this model: each minute's, by its share of the listed
    /// models' call time in flight in that minute.
    pub busy_gpu_hours: f64,
    /// Its busy GPU-hours over every listed model's, in `[0, 1]`: its part of the bill.
    pub share: f64,
    /// `share` × the bill.
    pub cost_usd: f64,
    /// Its own rate: its cost over its tokens. `None` when its calls carry no token counts.
    pub input_per_token: Option<f64>,
    pub output_per_token: Option<f64>,
}

/// One GPU as DCGM reported it in the window.
#[derive(Debug, Clone, PartialEq)]
pub struct MeasuredGpu {
    /// The exporter's `host` column (its `server.address`, as a Collector scrapes it).
    pub host: String,
    /// DCGM's `gpu` label, the device index; `-` when it sent none.
    pub gpu: String,
    /// The hours it reported a busy share in: one minute for each minute, and for the window's
    /// first and last minutes the part of them inside the window.
    pub reported_gpu_hours: f64,
    pub busy_gpu_hours: f64,
}

/// A GPU bill spread over the models these GPUs serve by their measured busy time.
#[derive(Debug, Clone, PartialEq)]
pub struct MeasuredRate {
    pub window_hours: f64,
    pub gpus: u32,
    pub gpu_hour_usd: f64,
    /// `gpus × window_hours × gpu_hour_usd`. The models' costs sum to it.
    pub gpu_cost_usd: f64,
    pub output_ratio: f64,
    /// Each GPU DCGM reported in the window, busiest first.
    pub gpus_reported: Vec<MeasuredGpu>,
    /// The share of the window's minutes some GPU reported a busy share in, in `[0, 1]`.
    pub coverage: f64,
    /// Busy GPU-hours, every GPU.
    pub busy_gpu_hours: f64,
    /// Busy GPU-hours in minutes when none of the models had a call in flight. They are spread
    /// with the idle time.
    pub unattributed_gpu_hours: f64,
    /// Costliest first.
    pub models: Vec<MeasuredModel>,
}

/// Most rows one of [`gpu_rate_measured`]'s aggregates may return: a minute per row for 30 days
/// is 43,200, and its call groups are fewer than its calls.
const MEASURED_MAX_ROWS: usize = 10_000_000;

async fn all_rows(
    ctx: &datafusion::prelude::SessionContext,
    sql: &str,
) -> anyhow::Result<Vec<serde_json::Value>> {
    let r = crate::sql::run(ctx, sql, MEASURED_MAX_ROWS).await?;
    anyhow::ensure!(
        !r.truncated,
        "more than {MEASURED_MAX_ROWS} rows to spread the GPU bill over: use a shorter --since"
    );
    Ok(r.rows)
}

/// [`MeasuredRate`] for `models` over the `window` ending at `now_unix_nano`: the bill for `gpus`
/// GPUs at `gpu_hour_usd` an hour, spread over the models by the GPUs' measured busy time.
///
/// - **Busy.** Each GPU's busy share in each minute, from DCGM ([`crate::latency::gpu_busy_sql`],
///   the minute's last sample), summed over the GPUs: busy GPU-minutes.
/// - **Whose.** A minute's busy GPU-minutes go to the listed models by their calls' time in
///   flight in that minute: each call's duration, clipped to the minute and the window, as
///   `evald latency` times it. Calls of models not listed (a hosted API's) take no share: these
///   GPUs did not serve them.
/// - **The bill.** Idle time, and busy time in minutes when no listed model had a call in
///   flight, are spread the same way: a model's cost is the bill times its share of the busy
///   time the models were given. So the costs sum to the bill.
#[allow(clippy::too_many_arguments)]
pub async fn gpu_rate_measured(
    store: &Store,
    models: &[String],
    window: std::time::Duration,
    now_unix_nano: u64,
    gpus: u32,
    gpu_hour_usd: f64,
    output_ratio: f64,
) -> anyhow::Result<MeasuredRate> {
    const MINUTE_NS: i64 = 60_000_000_000;
    let window_ns = gpu_rate_args(models, window, gpus, gpu_hour_usd, output_ratio)?;
    let mut names: Vec<String> = Vec::new();
    for m in models {
        if !names.contains(m) {
            names.push(m.clone());
        }
    }
    let now = now_unix_nano.min(i64::MAX as u64) as i64;
    let cutoff = now
        .saturating_sub(window_ns.min(i64::MAX as u64) as i64)
        .max(0);
    let (first_minute, last_minute) = (cutoff / MINUTE_NS, (now - 1).max(0) / MINUTE_NS);
    let window_hours = window.as_secs_f64() / 3600.0;
    let ctx = crate::sql::context(store).await?;
    let f = |v: &serde_json::Value| v.as_f64().unwrap_or(0.0);

    // Busy GPU-minutes in each minute, and each GPU's over the window. The window's first and
    // last minutes count for the part of them inside it, as the calls are clipped to it: a window
    // from 12:00:30 takes half of 12:00's busy time.
    let overlap = |minute: i64| {
        let (lo, hi) = (minute * MINUTE_NS, (minute + 1) * MINUTE_NS);
        (hi.min(now) - lo.max(cutoff)).max(0) as f64 / MINUTE_NS as f64
    };
    let weight = format!(
        "CASE WHEN minute_unix = {} THEN {:?} WHEN minute_unix = {} THEN {:?} ELSE 1.0 END",
        first_minute * 60,
        overlap(first_minute),
        last_minute * 60,
        overlap(last_minute)
    );
    let per_gpu = crate::latency::gpu_busy_sql("gauge_last", first_minute * 60);
    let busy = format!(
        "(CASE WHEN busy > 1.0 THEN 1.0 WHEN busy < 0.0 THEN 0.0 ELSE busy END) * ({weight})"
    );
    let reported = format!(
        "busy IS NOT NULL AND NOT isnan(busy) AND minute_unix <= {}",
        last_minute * 60
    );
    let by_minute = all_rows(
        &ctx,
        &format!(
            "SELECT minute_unix, SUM({busy}) AS busy, MAX({weight}) AS weight FROM ({per_gpu}) \
             WHERE {reported} GROUP BY minute_unix ORDER BY minute_unix"
        ),
    )
    .await?;
    anyhow::ensure!(
        !by_minute.is_empty(),
        "no GPU busy time from DCGM in the last {window_hours:.1} h: --measured reads dcgm-exporter's \
         metrics, through a Collector's metrics pipeline (docs/INFERENCE-SERVERS.md § Server \
         state). Without them, drop --measured for the rate at this traffic"
    );
    let by_gpu = all_rows(
        &ctx,
        &format!(
            "SELECT host, gpu, SUM({weight}) AS reported_minutes, SUM({busy}) AS busy FROM ({per_gpu}) \
             WHERE {reported} GROUP BY resource, host, gpu ORDER BY busy DESC, host, gpu"
        ),
    )
    .await?;

    // Each listed model's call time in flight in each minute of the window. A call is grouped by
    // its first and last minute: its time in the first, in the last, and a whole minute in each
    // between.
    let span_minutes = (last_minute - first_minute + 1).max(1) as usize;
    let mut in_flight = vec![vec![0.0f64; span_minutes]; names.len()];
    let calls = all_rows(
        &ctx,
        &format!(
            "WITH c AS ( \
               SELECT model, \
                      CASE WHEN start_unix_nano < {cutoff} THEN {cutoff} \
                           ELSE CAST(start_unix_nano AS BIGINT) END AS s, \
                      CASE WHEN end_unix_nano > {now} THEN {now} \
                           ELSE CAST(end_unix_nano AS BIGINT) END AS e \
               FROM spans \
               WHERE {} AND model IN ({}) AND end_unix_nano > {cutoff} \
                 AND start_unix_nano < {now}), \
             p AS ( \
               SELECT model, s, e, CAST(s / {MINUTE_NS} AS BIGINT) AS sm, \
                      CAST((e - 1) / {MINUTE_NS} AS BIGINT) AS em \
               FROM c WHERE e > s) \
             SELECT model, sm, em, COUNT(*) AS n, \
                    SUM(CASE WHEN sm = em THEN e - s ELSE (sm + 1) * {MINUTE_NS} - s END) \
                      AS first_ns, \
                    SUM(CASE WHEN sm = em THEN 0 ELSE e - em * {MINUTE_NS} END) AS last_ns \
             FROM p GROUP BY model, sm, em",
            crate::latency::timed_predicate(),
            sql_in(&names)
        ),
    )
    .await?;
    // Whole minutes between a call's first and last go through a difference array.
    let mut between = vec![vec![0.0f64; span_minutes]; names.len()];
    let at = |minute: i64| (minute - first_minute).clamp(0, span_minutes as i64 - 1) as usize;
    for r in &calls {
        let Some(k) = names
            .iter()
            .position(|m| Some(m.as_str()) == r["model"].as_str())
        else {
            continue;
        };
        let (sm, em) = (f(&r["sm"]) as i64, f(&r["em"]) as i64);
        in_flight[k][at(sm)] += f(&r["first_ns"]);
        if em > sm {
            in_flight[k][at(em)] += f(&r["last_ns"]);
            if em > sm + 1 {
                let whole = f(&r["n"]) * MINUTE_NS as f64;
                between[k][at(sm + 1)] += whole;
                between[k][at(em)] -= whole;
            }
        }
    }
    for (k, diff) in between.iter().enumerate() {
        let mut run = 0.0;
        for (i, d) in diff.iter().enumerate() {
            run += d;
            in_flight[k][i] += run;
        }
    }

    // Each minute's busy GPU-minutes, by the models' share of the time in flight in it.
    let mut busy_of = vec![0.0f64; names.len()];
    let (mut busy_minutes, mut unattributed) = (0.0, 0.0);
    for r in &by_minute {
        let b = f(&r["busy"]);
        busy_minutes += b;
        let i = at(f(&r["minute_unix"]) as i64 / 60);
        let total: f64 = in_flight.iter().map(|t| t[i]).sum();
        if total > 0.0 {
            for (k, t) in in_flight.iter().enumerate() {
                busy_of[k] += b * t[i] / total;
            }
        } else {
            unattributed += b;
        }
    }
    let attributed: f64 = busy_of.iter().sum();
    anyhow::ensure!(
        attributed > 0.0,
        "the GPUs reported no busy time while {} had a call in flight in the last {window_hours:.1} h: \
         nothing to spread the bill by (check the model names with `evald cost --by model`)",
        names.join(", ")
    );

    let tokens = all_rows(
        &ctx,
        &format!(
            "SELECT model, COUNT(*) AS calls, SUM(prompt_tokens) AS input, \
                    SUM(completion_tokens) AS output \
             FROM spans WHERE {} AND model IN ({}) AND start_unix_nano >= {cutoff} \
               AND start_unix_nano < {now} \
             GROUP BY model",
            crate::latency::LLM_PREDICATE,
            sql_in(&names)
        ),
    )
    .await?;
    let gpu_cost_usd = f64::from(gpus) * window_hours * gpu_hour_usd;
    let mut out: Vec<MeasuredModel> = names
        .iter()
        .zip(&busy_of)
        .map(|(model, busy)| {
            let row = tokens.iter().find(|r| r["model"].as_str() == Some(model));
            let n = |k: &str| row.map_or(0, |r| f(&r[k]).max(0.0) as u64);
            let (input, output) = (n("input"), n("output"));
            let share = busy / attributed;
            let cost_usd = gpu_cost_usd * share;
            let weighted = input as f64 + output_ratio * output as f64;
            let input_per_token = (weighted > 0.0).then(|| cost_usd / weighted);
            MeasuredModel {
                model: model.clone(),
                calls: n("calls"),
                input_tokens: input,
                output_tokens: output,
                busy_gpu_hours: busy / 60.0,
                share,
                cost_usd,
                input_per_token,
                output_per_token: input_per_token.map(|r| r * output_ratio),
            }
        })
        .collect();
    out.sort_by(|a, b| {
        b.cost_usd
            .total_cmp(&a.cost_usd)
            .then(a.model.cmp(&b.model))
    });
    Ok(MeasuredRate {
        window_hours,
        gpus,
        gpu_hour_usd,
        gpu_cost_usd,
        output_ratio,
        gpus_reported: by_gpu
            .iter()
            .map(|r| MeasuredGpu {
                host: r["host"].as_str().unwrap_or("?").to_string(),
                gpu: r["gpu"].as_str().unwrap_or("-").to_string(),
                reported_gpu_hours: f(&r["reported_minutes"]) / 60.0,
                busy_gpu_hours: f(&r["busy"]) / 60.0,
            })
            .collect(),
        coverage: (by_minute.iter().map(|r| f(&r["weight"])).sum::<f64>() * MINUTE_NS as f64
            / window_ns as f64)
            .min(1.0),
        busy_gpu_hours: busy_minutes / 60.0,
        unattributed_gpu_hours: unattributed / 60.0,
        models: out,
    })
}

/// A price-table overlay entry for each model with a measured rate.
pub fn measured_overlay(r: &MeasuredRate) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    for m in &r.models {
        if let (Some(input), Some(output)) = (m.input_per_token, m.output_per_token) {
            out.insert(
                m.model.clone(),
                serde_json::json!({
                    "input_cost_per_token": input,
                    "output_cost_per_token": output,
                }),
            );
        }
    }
    serde_json::Value::Object(out)
}

fn utc(ns: Option<u64>) -> String {
    ns.and_then(|n| chrono::DateTime::from_timestamp((n / 1_000_000_000) as i64, 0))
        .map_or_else(
            || "-".to_string(),
            |t| t.format("%Y-%m-%d %H:%M UTC").to_string(),
        )
}

/// One row of [`language_tax`]: a model's answers in one language, and how many tokens each
/// character of them took.
#[derive(Debug, Clone, PartialEq)]
pub struct TaxRow {
    /// [`crate::lang::Detected::code`]: ISO 639-1 where there is one.
    pub language: String,
    pub language_name: String,
    pub model: String,
    pub answers: usize,
    pub chars: u64,
    pub tokens: u64,
    /// This model's tokens per character here over its own in English, when it answered in
    /// English too.
    pub vs_english: Option<f64>,
}

impl TaxRow {
    pub fn tokens_per_char(&self) -> f64 {
        self.tokens as f64 / self.chars.max(1) as f64
    }
}

/// The language tax over `(model, answer text, completion tokens)` samples: per language and
/// model, the characters and tokens of the answers the detector could place (the rest are
/// counted, not guessed). Sorted by language, then cheapest model first.
pub fn tax_rows<'a>(
    samples: impl IntoIterator<Item = (&'a str, &'a str, u64)>,
) -> (Vec<TaxRow>, usize) {
    let mut by: std::collections::BTreeMap<(String, String), TaxRow> = Default::default();
    let mut undetected = 0usize;
    for (model, text, tokens) in samples {
        let Some(d) = crate::lang::detect(text).filter(|d| d.reliable) else {
            undetected += 1;
            continue;
        };
        let row = by
            .entry((d.code.to_string(), model.to_string()))
            .or_insert_with(|| TaxRow {
                language: d.code.to_string(),
                language_name: d.name.to_string(),
                model: model.to_string(),
                answers: 0,
                chars: 0,
                tokens: 0,
                vs_english: None,
            });
        row.answers += 1;
        row.chars += text.chars().count() as u64;
        row.tokens += tokens;
    }
    let english: std::collections::BTreeMap<String, f64> = by
        .values()
        .filter(|r| r.language == "en")
        .map(|r| (r.model.clone(), r.tokens_per_char()))
        .collect();
    let mut rows: Vec<TaxRow> = by.into_values().collect();
    for r in &mut rows {
        r.vs_english = english
            .get(&r.model)
            .filter(|en| **en > 0.0)
            .map(|en| r.tokens_per_char() / en);
    }
    rows.sort_by(|a, b| {
        a.language
            .cmp(&b.language)
            .then(a.tokens_per_char().total_cmp(&b.tokens_per_char()))
    });
    (rows, undetected)
}

/// The language tax from the store: the most recent `limit` model calls in `window` (of
/// `models`, when given) that recorded an answer and its completion tokens.
pub async fn language_tax(
    store: &Store,
    window: std::time::Duration,
    now_unix_nano: u64,
    models: &[String],
    limit: usize,
) -> anyhow::Result<(Vec<TaxRow>, usize, usize)> {
    let since = now_unix_nano.saturating_sub(window.as_nanos() as u64);
    let mut filter = format!(
        "{} AND output_value IS NOT NULL AND completion_tokens > 0 AND start_unix_nano >= {since}",
        crate::latency::LLM_PREDICATE
    );
    if !models.is_empty() {
        filter = format!("{filter} AND model IN ({})", sql_in(models));
    }
    let sql = format!(
        "SELECT model, output_value, completion_tokens FROM spans WHERE {filter} \
         ORDER BY start_unix_nano DESC"
    );
    let resp = crate::sql::query(store, &sql, limit).await?;
    let mut samples: Vec<(String, String, u64)> = Vec::with_capacity(resp.rows.len());
    for r in &resp.rows {
        let (Some(text), Some(tokens)) =
            (r["output_value"].as_str(), r["completion_tokens"].as_u64())
        else {
            continue;
        };
        // An answer offloaded to the blob store is read back; one that is gone is left out.
        let text = if text.starts_with(crate::blob::BLOB_REF_PREFIX) {
            match store
                .get_blob(text)
                .ok()
                .flatten()
                .and_then(|b| String::from_utf8(b).ok())
            {
                Some(t) => t,
                None => continue,
            }
        } else {
            text.to_string()
        };
        let model = r["model"].as_str().unwrap_or("(unknown)").to_string();
        samples.push((model, text, tokens));
    }
    let scanned = samples.len();
    let (rows, undetected) = tax_rows(samples.iter().map(|(m, t, n)| (m.as_str(), t.as_str(), *n)));
    Ok((rows, undetected, scanned))
}

/// `evald cost language-tax`: print tokens per character by language and model.
pub async fn language_tax_command(
    data_dir: &Path,
    window: std::time::Duration,
    models: &[String],
    limit: usize,
) -> anyhow::Result<()> {
    let store = Store::open(
        data_dir,
        StoreConfig {
            compact_interval: None,
            ..StoreConfig::default()
        },
    )
    .map_err(|e| anyhow::anyhow!("opening store at {}: {e}", data_dir.display()))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let (rows, undetected, scanned) = language_tax(&store, window, now, models, limit).await?;
    println!(
        "evald cost language-tax — tokens per character of model answers, the last {:.1} d",
        window.as_secs_f64() / 86_400.0
    );
    println!(
        "{:<9} {:<18} {:<28} {:>8} {:>9} {:>9} {:>9} {:>7}",
        "language", "name", "model", "answers", "chars", "tokens", "tok/char", "vs en"
    );
    for r in &rows {
        println!(
            "{:<9} {:<18} {:<28} {:>8} {:>9} {:>9} {:>9.3} {:>7}",
            r.language,
            truncate(&r.language_name, 18),
            truncate(&r.model, 28),
            r.answers,
            r.chars,
            r.tokens,
            r.tokens_per_char(),
            r.vs_english.map_or("-".to_string(), |x| format!("{x:.2}×"))
        );
    }
    println!(
        "\n{scanned} answer(s) read, {undetected} too short or mixed to place. A character carries \
         more in some scripts than others (a Han character is often a word), so compare models \
         within a language; `vs en` is what the same model charges here per character against \
         English."
    );
    Ok(())
}

/// `evald cost gpu-rate`: print the derived rate and the overlay to paste.
pub async fn gpu_rate_command(
    data_dir: &Path,
    models: &[String],
    window: std::time::Duration,
    gpus: u32,
    gpu_hour_usd: f64,
    output_ratio: f64,
    measured: bool,
) -> anyhow::Result<()> {
    let store = Store::open(
        data_dir,
        StoreConfig {
            compact_interval: None,
            ..StoreConfig::default()
        },
    )
    .map_err(|e| anyhow::anyhow!("opening store at {}: {e}", data_dir.display()))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    if measured {
        let r = gpu_rate_measured(
            &store,
            models,
            window,
            now,
            gpus,
            gpu_hour_usd,
            output_ratio,
        )
        .await?;
        return print_measured(&r);
    }
    let r = gpu_rate(
        &store,
        models,
        window,
        now,
        gpus,
        gpu_hour_usd,
        output_ratio,
    )
    .await?;
    println!(
        "\nevald cost gpu-rate — {} over the last {:.1} h",
        r.models.join(", "),
        r.window_hours
    );
    println!(
        "  GPUs          : {} × ${:.2}/h × {:.1} h = ${:.2}",
        r.gpus, r.gpu_hour_usd, r.window_hours, r.gpu_cost_usd
    );
    println!(
        "  calls         : {} (first {}, last {}; {:.0}% of the window)",
        r.calls,
        utc(r.first_unix_nano),
        utc(r.last_unix_nano),
        r.coverage * 100.0
    );
    println!(
        "  tokens served : {} input, {} output",
        r.input_tokens, r.output_tokens
    );
    println!(
        "  rate          : ${:.4} / ${:.4} per 1M input / output (an output token costs {} input \
         tokens' worth)",
        r.input_per_token * 1e6,
        r.output_per_token * 1e6,
        r.output_ratio
    );
    if r.coverage < 0.9 {
        println!(
            "\nnote: the calls span {:.0}% of the window. The GPUs were paid for all of it, so if \
             evald missed traffic (it started later, or retention dropped it) this rate is too \
             high: use a --since evald saw in full.",
            r.coverage * 100.0
        );
    }
    println!(
        "\nThe GPUs cost the same idle or busy: this is the rate at this traffic, and more \
         traffic lowers it. Add it to your --price-table overlay:\n{}",
        serde_json::to_string_pretty(&gpu_rate_overlay(&r))?
    );
    Ok(())
}

/// `evald cost gpu-rate --measured`'s report.
fn print_measured(r: &MeasuredRate) -> anyhow::Result<()> {
    let names: Vec<&str> = r.models.iter().map(|m| m.model.as_str()).collect();
    let paid_gpu_hours = f64::from(r.gpus) * r.window_hours;
    println!(
        "\nevald cost gpu-rate --measured — {} over the last {:.1} h",
        names.join(", "),
        r.window_hours
    );
    println!(
        "  GPUs          : {} × ${:.2}/h × {:.1} h = ${:.2}",
        r.gpus, r.gpu_hour_usd, r.window_hours, r.gpu_cost_usd
    );
    println!(
        "  measured      : {} GPU(s) in DCGM, {:.0}% of the window; busy {:.2} of {:.1} \
         GPU-hours paid ({:.0}%)",
        r.gpus_reported.len(),
        r.coverage * 100.0,
        r.busy_gpu_hours,
        paid_gpu_hours,
        r.busy_gpu_hours / paid_gpu_hours * 100.0
    );
    println!(
        "\n{:<32} {:>8} {:>11} {:>7} {:>11} {:>12} {:>12}",
        "model", "calls", "busy GPU-h", "share", "cost_usd", "$/1M input", "$/1M output"
    );
    let per_m = |v: Option<f64>| v.map_or_else(|| "-".to_string(), |r| format!("${:.4}", r * 1e6));
    for m in &r.models {
        println!(
            "{:<32} {:>8} {:>11.2} {:>6.1}% {:>11} {:>12} {:>12}",
            truncate(&m.model, 32),
            m.calls,
            m.busy_gpu_hours,
            m.share * 100.0,
            format!("${:.2}", m.cost_usd),
            per_m(m.input_per_token),
            per_m(m.output_per_token)
        );
    }
    let sum = |f: fn(&MeasuredModel) -> f64| r.models.iter().map(f).sum::<f64>();
    println!(
        "{:<32} {:>8} {:>11.2} {:>6.1}% {:>11}",
        "TOTAL",
        r.models.iter().map(|m| m.calls).sum::<u64>(),
        sum(|m| m.busy_gpu_hours),
        sum(|m| m.share) * 100.0,
        format!("${:.2}", sum(|m| m.cost_usd))
    );
    println!(
        "\n{:<32} {:>11} {:>11} {:>7}",
        "GPU", "reported h", "busy h", "busy"
    );
    for g in &r.gpus_reported {
        let hours = g.reported_gpu_hours;
        println!(
            "{:<32} {:>11.2} {:>11.2} {:>6.0}%",
            truncate(&format!("{} gpu {}", g.host, g.gpu), 32),
            hours,
            g.busy_gpu_hours,
            g.busy_gpu_hours / hours.max(f64::MIN_POSITIVE) * 100.0
        );
    }
    if r.unattributed_gpu_hours > 0.1 * r.busy_gpu_hours {
        println!(
            "\nnote: {:.0}% of the busy time had none of these models' calls in flight, so it is \
             spread with the idle time. It is traffic evald did not see, or a model these GPUs \
             also serve: name every one with --model.",
            r.unattributed_gpu_hours / r.busy_gpu_hours * 100.0
        );
    }
    if r.gpus_reported.len() != r.gpus as usize {
        println!(
            "\nnote: DCGM reported {} GPU(s), and the bill is for --gpus {}. The split is by the \
             reported GPUs' busy time; the bill is what --gpus says.",
            r.gpus_reported.len(),
            r.gpus
        );
    }
    if r.coverage < 0.9 {
        println!(
            "\nnote: DCGM reported {:.0}% of the window's minutes. The split is from those \
             minutes; the bill is the whole window's.",
            r.coverage * 100.0
        );
    }
    let untokened: Vec<&str> = r
        .models
        .iter()
        .filter(|m| m.input_per_token.is_none())
        .map(|m| m.model.as_str())
        .collect();
    if !untokened.is_empty() {
        println!(
            "\nnote: no token counts for {}: a cost, but no rate.",
            untokened.join(", ")
        );
    }
    println!(
        "\nEach model's cost is the bill times its share of the busy time while it had calls in \
         flight, so the costs sum to the bill: idle time is spread the same way. Add the rates to \
         your --price-table overlay:\n{}",
        serde_json::to_string_pretty(&measured_overlay(r))?
    );
    Ok(())
}

/// `evald cost --reprice-as`: open the store and print what the traffic would have cost hosted.
pub async fn reprice_as_command(
    dimension: &Dimension,
    data_dir: &Path,
    limit: usize,
    price_table: Option<&Path>,
    hosted: &str,
    models: &[String],
    as_json: bool,
) -> anyhow::Result<()> {
    let store = Store::open(
        data_dir,
        StoreConfig {
            compact_interval: None,
            ..StoreConfig::default()
        },
    )
    .map_err(|e| anyhow::anyhow!("opening store at {}: {e}", data_dir.display()))?;
    let table = match price_table {
        Some(p) => std::sync::Arc::new(crate::price::PriceTable::load_over_baseline(p)?),
        None => crate::price::PriceTable::baseline(),
    };
    crate::price::warn_if_stale(&table);
    let rows = reprice_as(&store, dimension, limit, &table, hosted, models).await?;
    let price = table
        .lookup(hosted)
        .expect("checked by reprice_as")
        .1
        .base_rates();
    if as_json {
        let (total, groups) = rows.split_last().expect("the total row");
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "by": dimension.label(),
                "as": hosted,
                "input_usd_per_million": price.0 * 1e6,
                "output_usd_per_million": price.1 * 1e6,
                "rows": groups,
                "total": total,
            }))?
        );
        return Ok(());
    }
    print_as_hosted(dimension, hosted, price, &rows);
    Ok(())
}

fn print_report(dimension: &Dimension, rows: &[serde_json::Value], total: &serde_json::Value) {
    println!("\nevald cost — by {}", dimension.label());
    println!(
        "{:<28} {:>10} {:>16} {:>13}",
        dimension.label(),
        "spans",
        "tokens",
        "cost_usd"
    );
    for r in rows {
        let key = r["attribution"].as_str().unwrap_or("?");
        let spans = json_i64(&r["spans"]);
        let tokens = json_i64(&r["tokens"]);
        let missing = json_i64(&r["missing_cost"]);
        // A bucket with SOME known cost but also missing-cost spans understates spend → flag it
        // partial with a trailing `*`. Entirely-unknown buckets just show `-` (clearly unknown).
        let cost_cell = match r["cost_usd"].as_f64() {
            Some(c) if missing > 0 => format!("${c:.4}*"),
            Some(c) => format!("${c:.4}"),
            // A named model with no cost is one nothing could price: say so instead of `-`
            // (which reads as "not measured") or `$0` (which would be a lie).
            None if *dimension == Dimension::Model && key != "(untagged)" => {
                "(no price)".to_string()
            }
            None => "-".to_string(),
        };
        println!(
            "{:<28} {:>10} {:>16} {:>13}",
            truncate(key, 28),
            spans,
            tokens,
            cost_cell
        );
    }

    // The footer is the TRUE total over every span (not just the displayed buckets).
    let total_spans = json_i64(&total["spans"]);
    let total_tokens = json_i64(&total["tokens"]);
    let total_missing = json_i64(&total["missing_cost"]);
    let total_groups = json_i64(&total["groups"]);
    let total_cost_cell = match total["cost_usd"].as_f64() {
        Some(c) if total_missing > 0 => format!("${c:.4}*"),
        Some(c) => format!("${c:.4}"),
        None => "-".to_string(),
    };
    println!(
        "{:<28} {:>10} {:>16} {:>13}",
        "TOTAL", total_spans, total_tokens, total_cost_cell
    );

    // Truncation: if more attribution groups exist than were shown, say so — the breakdown is
    // partial even though the TOTAL above is complete.
    let shown = rows.len() as i64;
    if total_groups > shown {
        println!(
            "\nnote: showing top {shown} of {total_groups} {} groups (raise --limit to see more); \
             the TOTAL row covers all groups.",
            dimension.label()
        );
    }
    if total_missing > 0 {
        if total["cost_usd"].as_f64().is_some() {
            println!(
                "\nnote: `*` marks a partial cost — {total_missing} span(s) have no cost: the span \
                 reported none and its model is not in the price table (or it has no model or \
                 token counts), so the marked amounts understate spend. Token totals are \
                 complete. Add the model with --price-table <file>."
            );
        } else {
            println!(
                "\nnote: no cost recorded — no span reported one and none could be priced from \
                 the price table (unknown model, or no token counts). Token totals are always \
                 available. Add models with --price-table <file>."
            );
        }
    }
}

/// Read a JSON count as i64 (arrow-json may serialize an aggregate as a number or a string),
/// defaulting to 0 for a SQL NULL (e.g. SUM over all-NULL tokens).
fn json_i64(v: &serde_json::Value) -> i64 {
    v.as_i64()
        .or_else(|| v.as_u64().map(|u| u as i64))
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(0)
}

/// Truncate a label to `max` chars (so a long session id doesn't break the table).
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_language_tax_is_tokens_per_character_by_language_and_model() {
        let en = "The clinic opens at nine in the morning on Saturdays and closes at noon.";
        let ms =
            "Klinik dibuka pada pukul sembilan pagi setiap hari Sabtu dan ditutup tengah hari.";
        let th = "คลินิกเปิดเวลาเก้าโมงเช้าทุกวันเสาร์และปิดตอนเที่ยง";
        let n = |s: &str| s.chars().count() as u64;
        // Model a: 1 token per 4 characters in English, 1 per 3 in Malay, 1 per character in
        // Thai. Model b: 1 per 2 characters in Thai, and no English answers.
        let samples = [
            ("a", en, n(en) / 4),
            ("a", ms, n(ms) / 3),
            ("a", th, n(th)),
            ("b", th, n(th) / 2),
            ("a", "ok", 1),
        ];
        let (rows, undetected) = super::tax_rows(samples);
        assert_eq!(undetected, 1, "too short to place");
        let row = |lang: &str, model: &str| {
            rows.iter()
                .find(|r| r.language == lang && r.model == model)
                .unwrap_or_else(|| panic!("no {lang}/{model} in {rows:#?}"))
        };
        assert!((row("en", "a").tokens_per_char() - 0.25).abs() < 0.02);
        let thai_a = row("th", "a");
        assert_eq!(thai_a.answers, 1);
        assert!((thai_a.vs_english.unwrap() - 4.0).abs() < 0.3, "{thai_a:?}");
        assert!(row("ms", "a").vs_english.unwrap() > 1.0);
        assert_eq!(
            row("th", "b").vs_english,
            None,
            "b never answered in English"
        );
        // Within a language, the cheaper tokenizer first.
        let thai: Vec<&str> = rows
            .iter()
            .filter(|r| r.language == "th")
            .map(|r| r.model.as_str())
            .collect();
        assert_eq!(thai, ["b", "a"]);
    }

    use super::*;
    use crate::store::test_span;

    fn span_with(
        trace: &str,
        id: &str,
        ts: u64,
        model: Option<&str>,
        tokens: u64,
        cost: Option<f64>,
    ) -> crate::NormalizedSpan {
        let mut s = test_span(trace, id, ts);
        s.model = model.map(String::from);
        s.tokens.total = Some(tokens);
        s.cost_usd = cost;
        s
    }

    /// A span priced the way ingest would have priced it: a cost, and no cost attribute.
    fn derived_span(
        id: &str,
        model: &str,
        prompt: u64,
        completion: u64,
        cost: f64,
    ) -> crate::NormalizedSpan {
        let mut s = test_span("t", id, 1);
        s.model = Some(model.into());
        s.tokens.prompt = Some(prompt);
        s.tokens.completion = Some(completion);
        s.tokens.total = Some(prompt + completion);
        s.cost_usd = Some(cost);
        s
    }

    #[tokio::test]
    async fn repricing_changes_the_report_and_leaves_the_stored_spans_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            dir.path(),
            StoreConfig {
                compact_interval: None,
                ..StoreConfig::default()
            },
        )
        .unwrap();
        // Two derived spans priced at ingest under an old table ($1 per 1M in, $2 per 1M out) …
        let mut reported = span_with("t", "03", 3, Some("gpt-4o"), 100, Some(5.0)); // … one the app priced itself,
        reported.tokens.prompt = Some(50);
        reported.tokens.completion = Some(50);
        // The attribute the normalizer read the cost from: what marks the cost as reported.
        reported
            .raw_attributes
            .insert("llm.cost.total".into(), 5.0.into());
        let mut unknown = span_with("t", "04", 4, Some("mystery"), 40, None); // … and one nobody could price.
        unknown.tokens.prompt = Some(30);
        unknown.tokens.completion = Some(10);
        store
            .append(vec![
                derived_span("01", "gpt-4o", 1_000_000, 1_000_000, 3.0),
                derived_span("02", "gpt-4o", 1_000_000, 1_000_000, 3.0),
                reported,
                unknown,
            ])
            .await
            .unwrap();
        let stored_before = cost_rows(&store, &Dimension::Model, 100).await.unwrap();

        // The corrected table: $10 in / $20 out per 1M. Each derived span is now 10 + 20 = $30.
        let table = crate::price::PriceTable::from_json(
            r#"{"gpt-4o": {"input_cost_per_token": 1e-5, "output_cost_per_token": 2e-5}}"#,
        )
        .unwrap();
        let (rows, total) = reprice(&store, &Dimension::Model, 100, &table)
            .await
            .unwrap();
        let gpt = rows.iter().find(|r| r["attribution"] == "gpt-4o").unwrap();
        assert_eq!(json_i64(&gpt["spans"]), 3);
        // 2 re-priced derived spans ($30 each) + the reported $5 kept as-is.
        assert!(
            (gpt["cost_usd"].as_f64().unwrap() - 65.0).abs() < 1e-6,
            "{gpt}"
        );
        // The stored report (no re-pricing) is exactly what it was: nothing was rewritten.
        let stored_after = cost_rows(&store, &Dimension::Model, 100).await.unwrap();
        assert_eq!(stored_before, stored_after);
        let stored_gpt = stored_after
            .iter()
            .find(|r| r["attribution"] == "gpt-4o")
            .unwrap();
        assert!((stored_gpt["cost_usd"].as_f64().unwrap() - 11.0).abs() < 1e-6); // 3 + 3 + 5

        // The unpriceable model stays unpriced (missing), not $0, and marks the total partial.
        let mystery = rows.iter().find(|r| r["attribution"] == "mystery").unwrap();
        assert!(mystery["cost_usd"].is_null());
        assert_eq!(json_i64(&mystery["missing_cost"]), 1);
        assert_eq!(json_i64(&total["missing_cost"]), 1);
        assert_eq!(json_i64(&total["spans"]), 4);
        assert_eq!(json_i64(&total["groups"]), 2);
    }

    #[tokio::test]
    async fn repricing_prices_each_span_at_the_service_tier_it_ran_on() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            dir.path(),
            StoreConfig {
                compact_interval: None,
                ..StoreConfig::default()
            },
        )
        .unwrap();
        // Three derived spans of 1M in + 1M out, priced at ingest as standard ($3 each), one of
        // them on flex and one on priority by what the response said.
        let on = |id: &str, key: &str, tier: &str| {
            let mut s = derived_span(id, "m-svc", 1_000_000, 1_000_000, 3.0);
            s.raw_attributes.insert(key.into(), tier.into());
            s
        };
        let mut asked = on("03", "openai.request.service_tier", "priority");
        asked
            .raw_attributes
            .insert("openai.response.service_tier".into(), "default".into());
        store
            .append(vec![
                derived_span("01", "m-svc", 1_000_000, 1_000_000, 3.0),
                on("02", "openai.response.service_tier", "flex"),
                asked,
                on("04", "gen_ai.openai.request.service_tier", "priority"),
                on("05", "openai.response.service_tier", "Batch"),
            ])
            .await
            .unwrap();
        // Standard $1 + $2 per 1M; flex and batch half that; priority triple (so no mix of
        // tiers comes to the all-standard total).
        let table = crate::price::PriceTable::from_json(
            r#"{"m-svc": {"input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6,
                          "input_cost_per_token_flex": 5e-7, "output_cost_per_token_flex": 1e-6,
                          "input_cost_per_token_batches": 5e-7, "output_cost_per_token_batches": 1e-6,
                          "input_cost_per_token_priority": 3e-6, "output_cost_per_token_priority": 6e-6}}"#,
        )
        .unwrap();
        let (_, total) = reprice(&store, &Dimension::Model, 100, &table)
            .await
            .unwrap();
        // standard 3 + flex 1.5 + (asked priority, given default) 3 + priority 9 + batch 1.5;
        // all standard would be 15.
        assert!(
            (total["cost_usd"].as_f64().unwrap() - 18.0).abs() < 1e-9,
            "{total}"
        );
        // The same spans priced at ingest under this table come to the same: one rule.
        let ingest: f64 = store
            .query(None, 100)
            .unwrap()
            .into_iter()
            .map(|mut s| {
                s.cost_usd = None;
                crate::price::derive(&table, &s).unwrap().cost
            })
            .sum();
        assert!((ingest - 18.0).abs() < 1e-9, "{ingest}");
    }

    #[tokio::test]
    async fn repricing_falls_back_to_the_model_a_span_asked_for_as_ingest_does() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            dir.path(),
            StoreConfig {
                compact_interval: None,
                ..StoreConfig::default()
            },
        )
        .unwrap();
        // Answered as a server path the table does not know; asked for `m-plain`.
        let mut s = derived_span("01", "local-weights-a7", 1_000_000, 0, 9.0);
        s.raw_attributes
            .insert("gen_ai.request.model".into(), "m-plain".into());
        store.append(vec![s.clone()]).await.unwrap();
        let table = crate::price::PriceTable::from_json(
            r#"{"m-plain": {"input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6}}"#,
        )
        .unwrap();
        let (_, total) = reprice(&store, &Dimension::Model, 100, &table)
            .await
            .unwrap();
        assert!(
            (total["cost_usd"].as_f64().unwrap() - 1.0).abs() < 1e-9,
            "{total}"
        );
        s.cost_usd = None;
        assert!((crate::price::derive(&table, &s).unwrap().cost - 1.0).abs() < 1e-9);

        // When the first requested model is unknown too, the next one is tried: as at ingest.
        let mut t = derived_span("02", "local-weights-a7", 1_000_000, 0, 9.0);
        t.raw_attributes
            .insert("gen_ai.request.model".into(), "an-alias-of-nothing".into());
        t.raw_attributes
            .insert("llm.model_name".into(), "m-plain".into());
        store.append(vec![t.clone()]).await.unwrap();
        let (_, total) = reprice(&store, &Dimension::Model, 100, &table)
            .await
            .unwrap();
        assert!(
            (total["cost_usd"].as_f64().unwrap() - 2.0).abs() < 1e-9,
            "{total}"
        );
        t.cost_usd = None;
        assert!((crate::price::derive(&table, &t).unwrap().cost - 1.0).abs() < 1e-9);
    }

    /// The roll-ups by session and by user, and `evald sessions`, each equal the sum over the
    /// distinct calls: a span sent again after it went cold, or twice into the hot tier, is
    /// one call, and a span with no cost adds nothing (and is counted as missing, not as $0).
    #[tokio::test]
    async fn session_and_user_roll_ups_equal_the_per_call_sums() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            dir.path(),
            StoreConfig {
                compact_interval: None,
                ..StoreConfig::default()
            },
        )
        .unwrap();
        let call = |id: &str, ts: u64, session: &str, user: &str, cost: Option<f64>| {
            let mut s = span_with("t", id, ts, Some("gpt-4o"), 10, cost);
            s.session_id = Some(session.into());
            s.user_id = Some(user.into());
            s
        };
        let calls = [
            call("01", 1, "A", "u1", Some(0.10)),
            call("02", 2, "A", "u1", Some(0.20)),
            call("03", 3, "A", "u2", None),
            call("04", 4, "B", "u2", Some(0.05)),
            call("05", 5, "B", "u1", Some(0.07)),
        ];
        // Three calls go cold; then the rest, one of the cold ones sent again, and one twice.
        store.append(calls[..3].to_vec()).await.unwrap();
        store.seal_now().await.unwrap();
        store.compact_now().await.unwrap();
        store
            .append(vec![
                calls[3].clone(),
                calls[4].clone(),
                calls[1].clone(),
                calls[3].clone(),
            ])
            .await
            .unwrap();

        // The per-call sums, from the calls themselves.
        let per_call = |key: fn(&crate::NormalizedSpan) -> Option<&str>, value: &str| -> f64 {
            calls
                .iter()
                .filter(|c| key(c) == Some(value))
                .filter_map(|c| c.cost_usd)
                .sum()
        };
        fn session(c: &crate::NormalizedSpan) -> Option<&str> {
            c.session_id.as_deref()
        }
        fn user(c: &crate::NormalizedSpan) -> Option<&str> {
            c.user_id.as_deref()
        }
        let row_cost = |rows: &[serde_json::Value], key: &str| {
            rows.iter()
                .find(|r| r["attribution"] == key)
                .and_then(|r| r["cost_usd"].as_f64())
                .unwrap()
        };
        let close =
            |a: f64, b: f64, what: &str| assert!((a - b).abs() < 1e-12, "{what}: {a} vs {b}");

        let by_session = cost_rows(&store, &Dimension::Session, 100).await.unwrap();
        let by_user = cost_rows(&store, &Dimension::User, 100).await.unwrap();
        let rollups = crate::sessions::rollups(&store.query(None, 1000).unwrap(), false);
        for s in ["A", "B"] {
            let want = per_call(session, s);
            close(row_cost(&by_session, s), want, "evald cost --by session");
            let r = rollups.iter().find(|r| r.session_id == s).unwrap();
            close(r.cost_usd.unwrap(), want, "evald sessions");
        }
        for u in ["u1", "u2"] {
            close(
                row_cost(&by_user, u),
                per_call(user, u),
                "evald cost --by user",
            );
        }
        // The span with no cost is counted missing, in its session and its user.
        let a = by_session.iter().find(|r| r["attribution"] == "A").unwrap();
        assert_eq!(json_i64(&a["missing_cost"]), 1);
        assert_eq!(json_i64(&a["spans"]), 3);
    }

    #[tokio::test]
    async fn repricing_reads_the_stored_basis_so_the_cache_is_not_counted_twice() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            dir.path(),
            StoreConfig {
                compact_interval: None,
                ..StoreConfig::default()
            },
        )
        .unwrap();
        // An input count that EXCLUDES the cache (stamped at ingest): 600 uncached + 400 cached.
        let mut s = derived_span("01", "m", 600, 200, 0.0);
        s.tokens.cache_read = Some(400);
        s.tokens.total = Some(1200);
        s.raw_attributes
            .insert("evald.cost.basis".into(), "cache_excl".into());
        store.append(vec![s]).await.unwrap();
        let table = crate::price::PriceTable::from_json(
            r#"{"m": {"input_cost_per_token": 1e-6, "output_cost_per_token": 4e-6,
                      "cache_read_input_token_cost": 1e-7}}"#,
        )
        .unwrap();
        let (rows, _) = reprice(&store, &Dimension::Model, 10, &table)
            .await
            .unwrap();
        // 600*1e-6 + 400*1e-7 + 200*4e-6 = 0.00144 (the inclusive reading would give 0.00136).
        assert!(
            (rows[0]["cost_usd"].as_f64().unwrap() - 0.00144).abs() < 1e-12,
            "{}",
            rows[0]
        );
    }

    #[tokio::test]
    async fn groups_cost_and_tokens_by_model_and_surfaces_untagged() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            dir.path(),
            StoreConfig {
                compact_interval: None,
                ..StoreConfig::default()
            },
        )
        .unwrap();
        store
            .append(vec![
                span_with("t", "01", 1, Some("gpt-4o"), 100, Some(0.10)),
                span_with("t", "02", 2, Some("gpt-4o"), 50, Some(0.05)),
                span_with("t", "03", 3, None, 30, None), // untagged, no cost
            ])
            .await
            .unwrap();

        let rows = cost_rows(&store, &Dimension::Model, 100).await.unwrap();
        // gpt-4o: 2 spans, 150 tokens, $0.15; (untagged): 1 span, 30 tokens, no cost.
        let gpt = rows
            .iter()
            .find(|r| r["attribution"] == "gpt-4o")
            .expect("gpt-4o row");
        assert_eq!(json_i64(&gpt["spans"]), 2);
        assert_eq!(json_i64(&gpt["tokens"]), 150);
        assert!((gpt["cost_usd"].as_f64().unwrap() - 0.15).abs() < 1e-9);

        let untagged = rows
            .iter()
            .find(|r| r["attribution"] == "(untagged)")
            .expect("untagged row");
        assert_eq!(json_i64(&untagged["spans"]), 1);
        assert_eq!(json_i64(&untagged["tokens"]), 30);
        assert!(untagged["cost_usd"].is_null(), "untagged has no cost");
    }

    #[tokio::test]
    async fn grand_total_is_unbounded_and_flags_partial_cost() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            dir.path(),
            StoreConfig {
                compact_interval: None,
                ..StoreConfig::default()
            },
        )
        .unwrap();
        store
            .append(vec![
                span_with("t", "01", 1, Some("gpt-4o"), 100, Some(0.10)),
                span_with("t", "02", 2, Some("gpt-4o"), 50, None), // gpt-4o: known + unknown → partial
                span_with("t", "03", 3, Some("claude"), 20, Some(0.02)),
                span_with("t", "04", 4, None, 30, None), // untagged, no cost
            ])
            .await
            .unwrap();

        // The breakdown honors --limit (only the top bucket), but the grand total must NOT —
        // it covers every span/group so the footer isn't a misleading subtotal.
        let shown = cost_rows(&store, &Dimension::Model, 1).await.unwrap();
        assert_eq!(shown.len(), 1, "limit applies to the displayed breakdown");

        let total = grand_total(&store, &Dimension::Model).await.unwrap();
        assert_eq!(
            json_i64(&total["spans"]),
            4,
            "total covers all spans, not the shown bucket"
        );
        assert_eq!(json_i64(&total["tokens"]), 200);
        assert_eq!(json_i64(&total["groups"]), 3, "gpt-4o, claude, (untagged)");
        assert_eq!(
            json_i64(&total["missing_cost"]),
            2,
            "span 02 + span 04 lack cost"
        );
        assert!((total["cost_usd"].as_f64().unwrap() - 0.12).abs() < 1e-9); // 0.10 + 0.02 only

        // The gpt-4o bucket is itself partial: 1 of its 2 spans has no cost.
        let full = cost_rows(&store, &Dimension::Model, 100).await.unwrap();
        let gpt = full.iter().find(|r| r["attribution"] == "gpt-4o").unwrap();
        assert_eq!(json_i64(&gpt["spans"]), 2);
        assert_eq!(json_i64(&gpt["missing_cost"]), 1);
    }

    #[tokio::test]
    async fn a_real_untagged_value_does_not_merge_with_null() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            dir.path(),
            StoreConfig {
                compact_interval: None,
                ..StoreConfig::default()
            },
        )
        .unwrap();
        store
            .append(vec![
                span_with("t", "01", 1, None, 10, Some(0.01)), // NULL model → untagged bucket
                span_with("t", "02", 2, Some("(untagged)"), 20, Some(0.02)), // a model literally named so
                span_with("t", "03", 3, Some("gpt-4o"), 30, Some(0.03)),
            ])
            .await
            .unwrap();

        // The literal '(untagged)' model and the NULL model are DISTINCT groups — not merged.
        let total = grand_total(&store, &Dimension::Model).await.unwrap();
        assert_eq!(
            json_i64(&total["groups"]),
            3,
            "NULL, '(untagged)', gpt-4o are 3 groups"
        );

        // GROUP BY the raw column keeps them separate (two rows display '(untagged)' but their
        // span/token counts are not collapsed into one).
        let rows = cost_rows(&store, &Dimension::Model, 100).await.unwrap();
        assert_eq!(rows.len(), 3, "three distinct groups, not two");
        let untagged_spans: i64 = rows
            .iter()
            .filter(|r| r["attribution"] == "(untagged)")
            .map(|r| json_i64(&r["spans"]))
            .sum();
        assert_eq!(
            untagged_spans, 2,
            "1 NULL + 1 literal, each its own group's span"
        );
    }

    #[test]
    fn dimension_parse_rejects_unknown() {
        assert_eq!(Dimension::parse("model").unwrap(), Dimension::Model);
        assert_eq!(Dimension::parse("USER").unwrap(), Dimension::User);
        assert!(Dimension::parse("team").is_err());
    }

    const HOUR_NS: u64 = 3_600_000_000_000;

    /// A model call of `model` at `ts` with `prompt` / `completion` tokens.
    fn call(id: &str, model: &str, ts: u64, prompt: u64, completion: u64) -> crate::NormalizedSpan {
        let mut s = test_span("t", id, ts);
        s.oi_kind = Some("LLM".into());
        s.model = Some(model.into());
        s.tokens.prompt = Some(prompt);
        s.tokens.completion = Some(completion);
        s.tokens.total = Some(prompt + completion);
        s.end_unix_nano = ts + 1_000_000;
        s
    }

    async fn store_with(spans: Vec<crate::NormalizedSpan>) -> (tempfile::TempDir, Store) {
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
        (dir, store)
    }

    #[tokio::test]
    async fn the_language_tax_reads_the_stored_answers() {
        let now = 1_000 * HOUR_NS;
        let answer = |id: &str, model: &str, text: &str, tokens: u64, at: u64| {
            let mut s = call(id, model, at, 10, tokens);
            s.output_value = Some(text.into());
            s
        };
        let th = "คลินิกเปิดเวลาเก้าโมงเช้าทุกวันเสาร์และปิดตอนเที่ยง";
        let en = "The clinic opens at nine in the morning on Saturdays and closes at noon.";
        let mut tool = answer("tool", "m", en, 999, now - HOUR_NS);
        tool.oi_kind = Some("TOOL".into()); // not a model's answer
        let (_d, store) = store_with(vec![
            answer("a", "m", en, 18, now - HOUR_NS),
            answer("b", "m", th, 50, now - HOUR_NS),
            answer("c", "other", th, 25, now - HOUR_NS),
            answer("old", "m", th, 9_999, now - 40 * 24 * HOUR_NS), // before the window
            tool,
        ])
        .await;
        let window = std::time::Duration::from_secs(30 * 24 * 3600);
        let (rows, undetected, scanned) =
            language_tax(&store, window, now, &[], 100).await.unwrap();
        assert_eq!((scanned, undetected), (3, 0));
        let thai: Vec<(&str, u64)> = rows
            .iter()
            .filter(|r| r.language == "th")
            .map(|r| (r.model.as_str(), r.tokens))
            .collect();
        assert_eq!(
            thai,
            [("other", 25), ("m", 50)],
            "cheapest first, old and tool calls out"
        );
        let only_m = language_tax(&store, window, now, &["m".into()], 100)
            .await
            .unwrap();
        assert!(only_m.0.iter().all(|r| r.model == "m"));
    }

    #[tokio::test]
    async fn gpu_rate_spreads_what_the_gpus_cost_over_the_tokens_served() {
        let now = 1_000 * HOUR_NS;
        let mut agent = call("agent", "local-qwen", now - HOUR_NS, 9_000, 9_000);
        agent.oi_kind = Some("AGENT".into()); // its usage is its calls': not counted again
        let (_d, store) = store_with(vec![
            call("a", "local-qwen", now - 20 * HOUR_NS, 1_000, 250),
            call("b", "local-qwen", now - 10 * HOUR_NS, 1_000, 250),
            call("c", "local-qwen", now - HOUR_NS, 1_000, 250),
            call("old", "local-qwen", now - 30 * HOUR_NS, 50_000, 50_000), // before the window
            call("other", "gpt-4.1-mini", now - HOUR_NS, 7_000, 7_000),
            agent,
        ])
        .await;
        let window = std::time::Duration::from_secs(24 * 3600);
        let r = gpu_rate(&store, &["local-qwen".into()], window, now, 2, 2.0, 3.0)
            .await
            .unwrap();
        assert_eq!((r.calls, r.input_tokens, r.output_tokens), (3, 3_000, 750));
        // 2 GPUs × $2/h × 24 h = $96, over 3000 + 3 × 750 = 5250 input-token equivalents.
        assert!((r.gpu_cost_usd - 96.0).abs() < 1e-9);
        assert!((r.input_per_token - 96.0 / 5250.0).abs() < 1e-12);
        assert!((r.output_per_token - 3.0 * 96.0 / 5250.0).abs() < 1e-12);
        // The calls span 19 of the 24 hours.
        assert!((r.coverage - (19.0 * 3600.0 + 0.001) / (24.0 * 3600.0)).abs() < 1e-6);
        let overlay = gpu_rate_overlay(&r);
        assert_eq!(
            overlay["local-qwen"]["output_cost_per_token"].as_f64(),
            Some(r.output_per_token)
        );
        // The overlay is a price table evald loads, and it prices the model at the rate.
        let table = crate::price::PriceTable::from_json(&overlay.to_string()).unwrap();
        assert_eq!(
            table.lookup("local-qwen").unwrap().1.base_rates(),
            (r.input_per_token, r.output_per_token)
        );

        let none = gpu_rate(&store, &["nobody".into()], window, now, 1, 1.0, 1.0).await;
        assert!(none
            .unwrap_err()
            .to_string()
            .contains("no tokens from nobody"));
        assert!(gpu_rate(&store, &[], window, now, 1, 1.0, 1.0)
            .await
            .is_err());
        assert!(
            gpu_rate(&store, &["local-qwen".into()], window, now, 0, 1.0, 1.0)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn reprice_as_prices_the_same_tokens_at_a_hosted_list_price() {
        let mut priced = call("p", "gpt-4.1-mini", 10, 1_000_000, 100_000);
        priced.cost_usd = Some(0.56);
        let (_d, store) = store_with(vec![
            call("a", "local-qwen", 10, 1_000_000, 100_000),
            call("b", "local-qwen", 11, 2_000_000, 200_000),
            priced,
        ])
        .await;
        let table = crate::price::PriceTable::from_json(
            r#"{"hosted-x": {"input_cost_per_token": 0.000002, "output_cost_per_token": 0.000008}}"#,
        )
        .unwrap();
        let rows = reprice_as(&store, &Dimension::Model, 10, &table, "hosted-x", &[])
            .await
            .unwrap();
        let get = |k: &str| rows.iter().find(|r| r.attribution == k).unwrap().clone();
        let local = get("local-qwen");
        // 3M input × $2/M + 300k output × $8/M = $6 + $2.40.
        assert_eq!(local.calls, 2);
        assert!((local.as_hosted_usd - 8.4).abs() < 1e-9, "{local:?}");
        assert_eq!((local.cost_usd, local.missing_cost), (None, 2));
        let hosted = get("gpt-4.1-mini");
        assert_eq!(hosted.cost_usd, Some(0.56));
        assert!((hosted.as_hosted_usd - 2.8).abs() < 1e-9);
        let total = rows.last().unwrap();
        assert_eq!(total.attribution, "TOTAL");
        assert_eq!(total.calls, 3);
        assert!((total.as_hosted_usd - 11.2).abs() < 1e-9);

        // Only the self-hosted model's calls.
        let only = reprice_as(
            &store,
            &Dimension::Model,
            10,
            &table,
            "hosted-x",
            &["local-qwen".into()],
        )
        .await
        .unwrap();
        assert_eq!(only.len(), 2, "one model and the total");
        assert!(
            reprice_as(&store, &Dimension::Model, 10, &table, "unpriced", &[])
                .await
                .unwrap_err()
                .to_string()
                .contains("not in the price table")
        );
    }
}
