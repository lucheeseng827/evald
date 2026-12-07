//! A run that stopped, and resuming it (ROADMAP 5.8): `eval run --resume <run_id>`.
//!
//! When a run's budget stops it ([`crate::budget`]), or a judge call fails, the run is not
//! scored: a gate on part of a dataset would mislead. What it did is kept instead:
//!
//! - every request it sent is in the egress ledger, and every judge call is an `evald.judge`
//!   span, so what it cost shows in `evald cost` and `evald egress report`;
//! - every score its judges got is in the judge cache;
//! - a **stop record**, a text score [`STOP_NAME`] on the run (id `{run_id}:stop:{n}`, the run's
//!   `n`th stop), says why it stopped, what it had spent, and which items each judge scored.
//!
//! `eval run --resume <run_id>` runs it again under the same id, under the budget it stopped
//! under, counting on from what it spent. What it scored is restored and only the rest is
//! called: the record keeps, for each item a judge scored, a fingerprint of the answer, and the
//! cache's entry is served only while it is still that answer, so an answer another run wrote
//! over it since is never taken for this run's (a `--no-cache` run, a repeat run for stability,
//! stays one). A reply that held no score is kept as such and restored as the failed 0.0 it
//! scored, with no call. A run that finishes writes its manifest, which lists its stops.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::budget::{Budget, Spent};
use crate::eval::DatasetItem;
use crate::judge::Kept;
use crate::store::Store;
use crate::{Score, ScoreTarget};

/// The score name of a run's stop record.
pub const STOP_NAME: &str = "evald.run.stop";

/// Why and where a run stopped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stop {
    pub stop_version: u32,
    pub run_id: String,
    /// Which stop of the run this is: 1 for its first.
    pub stop: u32,
    pub name: Option<String>,
    pub status: Status,
    pub reason: String,
    pub ts_unix_nano: u64,
    /// The config and the dataset, as the run was given them.
    pub config: String,
    pub dataset: String,
    pub items: usize,
    /// The dataset's hash, as a manifest records it, and the hash of its items in order, which a
    /// resume must match: the record names items by their place.
    pub dataset_hash: String,
    pub ordered_hash: String,
    /// `eval run --no-cache`: every item called afresh.
    pub fresh: bool,
    /// An `evald replay` run, which cannot be resumed.
    pub replay: bool,
    pub budget: Budget,
    /// Over the run so far, its earlier segments included.
    pub spent: Spent,
    pub judges: Vec<JudgeStop>,
}

/// What stopped a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Its budget.
    Stopped,
    /// A judge call.
    Failed,
}

/// One judge's part of a stopped run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JudgeStop {
    pub name: String,
    /// How many items it scored.
    pub scored: usize,
    /// Which, by index in the dataset: `0-41,45,47-50`.
    pub judged: String,
    /// What it kept of each, in the order of `judged`: an answer's fingerprint, or `-` for a
    /// reply that held no score ([`crate::judge::Kept`]), comma-separated.
    #[serde(default)]
    pub kept: String,
    /// The calls it made over the run so far.
    pub calls: u64,
}

/// Where a run picks up: its stops, oldest first, the last one nonempty.
#[derive(Debug, Clone)]
pub struct Resumed {
    pub stops: Vec<Stop>,
}

impl Resumed {
    pub fn last(&self) -> &Stop {
        self.stops.last().expect("a resumed run has stopped")
    }

    pub fn spent(&self) -> Spent {
        self.last().spent
    }

    pub fn fresh(&self) -> bool {
        self.last().fresh
    }

    /// Per judge, what was kept of each item scored before the last stop. A judge whose
    /// record does not read back whole keeps nothing: its items are judged again.
    pub fn kept(&self) -> BTreeMap<String, BTreeMap<usize, Kept>> {
        self.last()
            .judges
            .iter()
            .map(|j| {
                let items = parse_ranges(&j.judged).unwrap_or_default();
                let kept: Vec<&str> = j.kept.split(',').filter(|k| !k.is_empty()).collect();
                let map = if items.len() == kept.len() {
                    items
                        .into_iter()
                        .zip(kept)
                        .map(|(i, k)| (i, Kept::parse(k)))
                        .collect()
                } else {
                    BTreeMap::new()
                };
                (j.name.clone(), map)
            })
            .collect()
    }

    /// Per judge, the calls made before the last stop.
    pub fn calls(&self) -> BTreeMap<String, u64> {
        self.last()
            .judges
            .iter()
            .map(|j| (j.name.clone(), j.calls))
            .collect()
    }
}

/// What a stop record is built from.
pub struct StopInputs<'a> {
    pub run_id: &'a str,
    pub name: Option<&'a str>,
    pub config: &'a Path,
    pub dataset_path: &'a Path,
    pub dataset: &'a [DatasetItem],
    pub fresh: bool,
    pub replay: bool,
    pub budget: Budget,
    /// The run's earlier stops, when this segment was a resume.
    pub before: Option<&'a Resumed>,
    pub ts_unix_nano: u64,
}

/// The stop record of a judge run that stopped: what this segment did, added to what the run
/// had done before it.
pub fn stop_record(inputs: StopInputs<'_>, failed: &crate::judge::FailedRun) -> Stop {
    let progress = &failed.progress;
    // What the run had kept before this segment, and what this one kept (which wins).
    let mut judged: BTreeMap<String, BTreeMap<usize, Kept>> = BTreeMap::new();
    let mut calls: BTreeMap<String, u64> = BTreeMap::new();
    if let Some(before) = inputs.before {
        judged = before.kept();
        calls = before.calls();
    }
    for (name, items) in &progress.judged {
        judged
            .entry(name.clone())
            .or_default()
            .extend(items.iter().cloned());
    }
    for j in &progress.judges {
        *calls.entry(j.name.clone()).or_default() += j.calls.len() as u64;
    }
    let names: BTreeSet<&String> = judged.keys().chain(calls.keys()).collect();
    let judges = names
        .into_iter()
        .map(|name| {
            let empty = BTreeMap::new();
            let kept = judged.get(name).unwrap_or(&empty);
            let items: Vec<usize> = kept.keys().copied().collect();
            JudgeStop {
                name: name.clone(),
                scored: items.len(),
                judged: ranges(&items),
                kept: kept
                    .values()
                    .map(Kept::as_str)
                    .collect::<Vec<_>>()
                    .join(","),
                calls: calls.get(name).copied().unwrap_or(0),
            }
        })
        .collect();
    let (status, reason) = match &progress.budget {
        Some(reached) => (Status::Stopped, reached.to_string()),
        None => (Status::Failed, format!("{:#}", failed.error)),
    };
    Stop {
        stop_version: 1,
        run_id: inputs.run_id.to_string(),
        stop: inputs.before.map_or(0, |b| b.last().stop) + 1,
        name: inputs.name.map(str::to_string),
        status,
        reason,
        ts_unix_nano: inputs.ts_unix_nano,
        config: inputs.config.display().to_string(),
        dataset: inputs.dataset_path.display().to_string(),
        items: inputs.dataset.len(),
        dataset_hash: crate::dataset::version::dataset_hash(inputs.dataset),
        ordered_hash: crate::dataset::version::ordered_hash(inputs.dataset),
        fresh: inputs.fresh,
        replay: inputs.replay,
        budget: inputs.budget,
        spent: progress.spent,
        judges,
    }
}

impl Stop {
    /// The record as a score on the run.
    pub fn score(&self) -> Score {
        Score {
            reviewer: None,
            id: format!("{}:stop:{}", self.run_id, self.stop),
            target: ScoreTarget::Run(self.run_id.clone()),
            name: STOP_NAME.to_string(),
            num_value: None,
            str_value: Some(serde_json::to_string(self).expect("a stop record serializes")),
            data_type: crate::model::DataType::Text,
            source: crate::model::ScoreSource::Eval,
            comment: None,
            config_id: None,
            agg_stats: None,
            ts_unix_nano: self.ts_unix_nano,
        }
    }

    /// What the run had done when it stopped, in a line: each judge's items scored, the calls,
    /// and their cost.
    pub fn summary(&self) -> String {
        let judges = self
            .judges
            .iter()
            .map(|j| format!("{} scored {} of {} item(s)", j.name, j.scored, self.items))
            .collect::<Vec<_>>()
            .join(", ");
        let judges = if judges.is_empty() {
            "no judge scored an item".to_string()
        } else {
            judges
        };
        let Spent {
            calls,
            cost_usd,
            unpriced_calls,
        } = self.spent;
        let cost = match unpriced_calls {
            0 => format!("${cost_usd:.4} spent"),
            _ if cost_usd == 0.0 => "unpriced (the model has no price)".to_string(),
            n => format!("${cost_usd:.4} spent, and {n} call(s) unpriced"),
        };
        format!("{judges}; {calls} judge call(s), {cost}")
    }

    /// The command that continues the run.
    pub fn resume_hint(&self) -> String {
        if self.replay {
            return "an `evald replay` run cannot be resumed: `evald replay --out` writes its \
                    candidates, which `evald eval run` can judge"
                .to_string();
        }
        let raise = match self.status {
            Status::Stopped => ", with a higher budget (--max-calls / --max-cost-usd)",
            Status::Failed => ", once the endpoint answers",
        };
        format!(
            "`evald eval run --config {} --resume {}` continues it{raise}",
            self.config, self.run_id
        )
    }
}

/// A run's stop records, oldest first.
pub fn stops(store: &Store, run_id: &str) -> anyhow::Result<Vec<Stop>> {
    let scores = store
        .scores_for_target(&ScoreTarget::Run(run_id.to_string()))
        .map_err(|e| anyhow::anyhow!("reading scores for run {run_id}: {e}"))?;
    let mut out = scores
        .into_iter()
        .filter(|s| s.name == STOP_NAME)
        .map(|s| {
            serde_json::from_str::<Stop>(s.str_value.as_deref().unwrap_or(""))
                .map_err(|e| anyhow::anyhow!("run {run_id}: unreadable {STOP_NAME} score: {e}"))
        })
        .collect::<anyhow::Result<Vec<Stop>>>()?;
    out.sort_by_key(|s| s.stop);
    Ok(out)
}

/// The run `run_id` stopped on this eval's dataset, to resume; refused when it finished, never
/// stopped, was a replay, or the eval or its dataset is not the one it stopped on.
pub fn resumable(
    store: &Store,
    run_id: &str,
    name: Option<&str>,
    dataset: &[DatasetItem],
) -> anyhow::Result<Resumed> {
    anyhow::ensure!(
        crate::eval::run_manifest(store, run_id)?.is_none(),
        "run {run_id} finished: it has a manifest, and nothing to resume"
    );
    let stops = stops(store, run_id)?;
    let Some(last) = stops.last() else {
        anyhow::bail!(
            "no run {run_id} stopped in {}: only a run its budget stopped, or a failed judge \
             call ended, can be resumed",
            store.data_dir().display()
        );
    };
    anyhow::ensure!(!last.replay, "run {run_id}: {}", last.resume_hint());
    anyhow::ensure!(
        last.name.as_deref() == name,
        "run {run_id} is eval {:?}, and this config is eval {name:?}",
        last.name
    );
    anyhow::ensure!(
        last.ordered_hash == crate::dataset::version::ordered_hash(dataset),
        "the dataset is not the one run {run_id} stopped on ({}, {} item(s)): its items or their \
         order changed, and resuming would score two datasets as one run. Start a new run",
        last.dataset,
        last.items
    );
    Ok(Resumed { stops })
}

/// `0-3,5,7-8` for `[0, 1, 2, 3, 5, 7, 8]`; the indices in any order.
pub fn ranges(indices: &[usize]) -> String {
    let set: BTreeSet<usize> = indices.iter().copied().collect();
    let mut out: Vec<String> = Vec::new();
    let mut iter = set.into_iter().peekable();
    while let Some(start) = iter.next() {
        let mut end = start;
        while iter.peek() == Some(&(end + 1)) {
            end += 1;
            iter.next();
        }
        out.push(if start == end {
            start.to_string()
        } else {
            format!("{start}-{end}")
        });
    }
    out.join(",")
}

/// The inverse of [`ranges`].
pub fn parse_ranges(s: &str) -> anyhow::Result<Vec<usize>> {
    let mut out = Vec::new();
    for part in s.split(',').filter(|p| !p.is_empty()) {
        let parse = |n: &str| {
            n.trim()
                .parse::<usize>()
                .map_err(|e| anyhow::anyhow!("item range {part:?}: {e}"))
        };
        match part.split_once('-') {
            Some((a, b)) => {
                let (a, b) = (parse(a)?, parse(b)?);
                anyhow::ensure!(a <= b, "item range {part:?} runs backwards");
                out.extend(a..=b);
            }
            None => out.push(parse(part)?),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_round_trip() {
        for v in [
            vec![],
            vec![4],
            vec![0, 1, 2, 3, 5, 7, 8],
            vec![9, 2, 3, 1, 2],
        ] {
            let s = ranges(&v);
            let mut want: Vec<usize> = v.clone();
            want.sort();
            want.dedup();
            assert_eq!(parse_ranges(&s).unwrap(), want, "{s}");
        }
        assert_eq!(ranges(&[0, 1, 2, 3, 5, 7, 8]), "0-3,5,7-8");
        assert!(parse_ranges("5-2").is_err());
        assert!(parse_ranges("x").is_err());
    }
}
