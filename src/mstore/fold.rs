//! Folding OTLP points into one-minute rollups (`METRICS_STORE_DECISION.md` §6.4): what each
//! point adds to its minute, and the per-stream state a cumulative point is measured against.
//!
//! Pure functions over plain values, so every rule here is tested without a store:
//! - a **gauge** keeps the minute's last, min and max;
//! - a **delta** sum or histogram adds to its minute as it comes;
//! - a **cumulative** sum, histogram or summary is turned into an increase by subtracting the
//!   stream's previous point. A point no newer than the previous one is a resend or out of
//!   order, and changes nothing. A **reset** (the start time moved, or the total fell: TGI,
//!   llama.cpp and dcgm-exporter send no start time) counts the new total as the increase
//!   since the restart. A stream's **first** point is only a baseline, unless its start time
//!   says the counter began moments ago, in which case its whole total is the increase.
//! - A point whose start time **equals its own time** is OTLP's reset with an unknown start:
//!   its total since that unknown start is not an increase, so it is only a baseline, first
//!   point or not.

use serde::{Deserialize, Serialize};

/// Unix minutes: a point at `t` nanoseconds belongs to minute `t / 60e9`.
pub type Minute = i64;

pub const NANOS_PER_MINUTE: u64 = 60_000_000_000;

/// A first point whose counter started at most this long before it counts from zero.
pub const FIRST_POINT_WINDOW_NS: u64 = 2 * NANOS_PER_MINUTE;

/// The minute a point at `time_unix_nano` belongs to.
pub fn minute_of(time_unix_nano: u64) -> Minute {
    (time_unix_nano / NANOS_PER_MINUTE) as Minute
}

/// What a cumulative stream's last point said: what the next one is subtracted from. This
/// is what the checkpoint keeps across a restart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cumulative {
    /// The point's start time; 0 when the source sends none.
    pub start_ns: u64,
    /// The point's own time: a later point must be newer.
    pub last_ns: u64,
    /// A sum's total, or a histogram's or summary's sum of observations.
    pub value: f64,
    /// A histogram's or summary's count of observations.
    #[serde(default)]
    pub count: u64,
    /// A histogram's explicit bounds and per-bucket counts (cumulative over the stream's life).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bounds: Vec<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub buckets: Vec<u64>,
}

/// What one cumulative point means for its minute.
#[derive(Debug, Clone, PartialEq)]
pub enum Step<T> {
    /// It adds this much.
    Increase(T),
    /// It is the first point (or the first after the histogram's bounds changed): it sets
    /// the baseline and adds nothing, because what came before it is unknown.
    Baseline,
    /// It is no newer than the stream's last point: a resend or out of order. Nothing changes.
    Stale,
}

/// A histogram's (or summary's) increase over an interval.
#[derive(Debug, Clone, PartialEq)]
pub struct HistIncrease {
    pub count: u64,
    pub sum: f64,
    pub buckets: Vec<u64>,
}

/// Whether a counter that has no history may count its whole total: it says it started, at a
/// known time, moments before this point.
fn started_recently(start_ns: u64, time_ns: u64) -> bool {
    start_ns > 0 && start_ns < time_ns && time_ns - start_ns <= FIRST_POINT_WINDOW_NS
}

/// OTLP's reset with an unknown start: the start time set to the point's own time. What the
/// total counted before this point is not known, so the point is a baseline and adds nothing.
fn unknown_start(start_ns: u64, time_ns: u64) -> bool {
    start_ns != 0 && start_ns == time_ns
}

/// A cumulative monotonic sum's increase at this point.
pub fn sum_increase(
    state: &mut Option<Cumulative>,
    start_ns: u64,
    time_ns: u64,
    value: f64,
) -> Step<f64> {
    let next = Cumulative {
        start_ns,
        last_ns: time_ns,
        value,
        count: 0,
        bounds: Vec::new(),
        buckets: Vec::new(),
    };
    match state {
        None => {
            *state = Some(next);
            if started_recently(start_ns, time_ns) {
                Step::Increase(value)
            } else {
                Step::Baseline
            }
        }
        Some(prev) => {
            if time_ns <= prev.last_ns {
                return Step::Stale;
            }
            if unknown_start(start_ns, time_ns) {
                *prev = next;
                return Step::Baseline;
            }
            let reset = restarted(prev.start_ns, start_ns) || value < prev.value;
            let increase = if reset { value } else { value - prev.value };
            *prev = next;
            Step::Increase(increase)
        }
    }
}

/// A cumulative histogram's increase at this point. Changed bounds start a new baseline: the
/// buckets before and after do not line up.
pub fn histogram_increase(
    state: &mut Option<Cumulative>,
    start_ns: u64,
    time_ns: u64,
    count: u64,
    sum: f64,
    bounds: &[f64],
    buckets: &[u64],
) -> Step<HistIncrease> {
    let next = Cumulative {
        start_ns,
        last_ns: time_ns,
        value: sum,
        count,
        bounds: bounds.to_vec(),
        buckets: buckets.to_vec(),
    };
    match state {
        None => {
            *state = Some(next);
            if started_recently(start_ns, time_ns) {
                Step::Increase(HistIncrease {
                    count,
                    sum,
                    buckets: buckets.to_vec(),
                })
            } else {
                Step::Baseline
            }
        }
        Some(prev) => {
            if time_ns <= prev.last_ns {
                return Step::Stale;
            }
            if prev.bounds != bounds || prev.buckets.len() != buckets.len() {
                *prev = next;
                return Step::Baseline;
            }
            let fell = count < prev.count
                || buckets
                    .iter()
                    .zip(&prev.buckets)
                    .any(|(now, was)| now < was);
            if unknown_start(start_ns, time_ns) {
                *prev = next;
                return Step::Baseline;
            }
            let reset = restarted(prev.start_ns, start_ns) || fell;
            let increase = if reset {
                HistIncrease {
                    count,
                    sum,
                    buckets: buckets.to_vec(),
                }
            } else {
                HistIncrease {
                    count: count - prev.count,
                    sum: sum - prev.value,
                    buckets: buckets
                        .iter()
                        .zip(&prev.buckets)
                        .map(|(now, was)| now - was)
                        .collect(),
                }
            };
            *prev = next;
            Step::Increase(increase)
        }
    }
}

/// A summary's increase in count and sum at this point (a summary is always cumulative).
pub fn summary_increase(
    state: &mut Option<Cumulative>,
    start_ns: u64,
    time_ns: u64,
    count: u64,
    sum: f64,
) -> Step<HistIncrease> {
    let next = Cumulative {
        start_ns,
        last_ns: time_ns,
        value: sum,
        count,
        bounds: Vec::new(),
        buckets: Vec::new(),
    };
    match state {
        None => {
            *state = Some(next);
            if started_recently(start_ns, time_ns) {
                Step::Increase(HistIncrease {
                    count,
                    sum,
                    buckets: Vec::new(),
                })
            } else {
                Step::Baseline
            }
        }
        Some(prev) => {
            if time_ns <= prev.last_ns {
                return Step::Stale;
            }
            if unknown_start(start_ns, time_ns) {
                *prev = next;
                return Step::Baseline;
            }
            let reset = restarted(prev.start_ns, start_ns) || count < prev.count;
            let increase = if reset {
                HistIncrease {
                    count,
                    sum,
                    buckets: Vec::new(),
                }
            } else {
                HistIncrease {
                    count: count - prev.count,
                    sum: sum - prev.value,
                    buckets: Vec::new(),
                }
            };
            *prev = next;
            Step::Increase(increase)
        }
    }
}

/// A start time that moved means the source restarted. Unknown on either side (0) says nothing.
fn restarted(prev_start: u64, start: u64) -> bool {
    prev_start != 0 && start != 0 && prev_start != start
}

/// One stream's rollup for one minute.
#[derive(Debug, Clone, PartialEq)]
pub enum Agg {
    /// A sampled value: the minute's last, min and max.
    Gauge {
        last: f64,
        last_ns: u64,
        min: f64,
        max: f64,
    },
    /// A counter's (or delta sum's) increase over the minute.
    Sum { delta: f64 },
    /// An explicit-bucket histogram's increase over the minute.
    Histogram {
        count: u64,
        sum: f64,
        bounds: Vec<f64>,
        buckets: Vec<u64>,
    },
    /// A summary's increase in count and sum: its quantiles do not roll up.
    Summary { count: u64, sum: f64 },
}

impl Agg {
    /// The `kind` column's value.
    pub fn kind(&self) -> &'static str {
        match self {
            Agg::Gauge { .. } => "gauge",
            Agg::Sum { .. } => "sum",
            Agg::Histogram { .. } => "histogram",
            Agg::Summary { .. } => "summary",
        }
    }
}

/// Add a gauge sample. The minute's `last` is the newest sample by time, not by arrival.
pub fn add_gauge(agg: &mut Option<Agg>, time_ns: u64, value: f64) {
    match agg {
        Some(Agg::Gauge {
            last,
            last_ns,
            min,
            max,
        }) => {
            if time_ns >= *last_ns {
                *last = value;
                *last_ns = time_ns;
            }
            *min = min.min(value);
            *max = max.max(value);
        }
        _ => {
            *agg = Some(Agg::Gauge {
                last: value,
                last_ns: time_ns,
                min: value,
                max: value,
            })
        }
    }
}

/// Add an increase to a sum.
pub fn add_sum(agg: &mut Option<Agg>, delta: f64) {
    match agg {
        Some(Agg::Sum { delta: d }) => *d += delta,
        _ => *agg = Some(Agg::Sum { delta }),
    }
}

/// Add a histogram increase. The count and sum always add up. Buckets add bucket by bucket
/// when the bounds match what the minute holds; when they differ (the source changed its
/// bounds within the minute) the two cannot be added, so the minute keeps no buckets.
pub fn add_histogram(agg: &mut Option<Agg>, bounds: &[f64], inc: &HistIncrease) {
    match agg {
        Some(Agg::Histogram {
            count,
            sum,
            bounds: b,
            buckets,
        }) => {
            *count += inc.count;
            *sum += inc.sum;
            if b.as_slice() == bounds && buckets.len() == inc.buckets.len() {
                for (acc, x) in buckets.iter_mut().zip(&inc.buckets) {
                    *acc += x;
                }
            } else {
                b.clear();
                buckets.clear();
            }
        }
        _ => {
            *agg = Some(Agg::Histogram {
                count: inc.count,
                sum: inc.sum,
                bounds: bounds.to_vec(),
                buckets: inc.buckets.clone(),
            })
        }
    }
}

/// Add a summary increase.
pub fn add_summary(agg: &mut Option<Agg>, inc: &HistIncrease) {
    match agg {
        Some(Agg::Summary { count, sum }) => {
            *count += inc.count;
            *sum += inc.sum;
        }
        _ => {
            *agg = Some(Agg::Summary {
                count: inc.count,
                sum: inc.sum,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: u64 = NANOS_PER_MINUTE;
    const S: u64 = 1_000_000_000;

    #[test]
    fn a_counter_with_no_start_time_is_a_baseline_then_increases() {
        let mut st = None;
        assert_eq!(sum_increase(&mut st, 0, 10 * M, 100.0), Step::Baseline);
        assert_eq!(
            sum_increase(&mut st, 0, 10 * M + 15 * S, 130.0),
            Step::Increase(30.0)
        );
        assert_eq!(
            sum_increase(&mut st, 0, 10 * M + 30 * S, 130.0),
            Step::Increase(0.0)
        );
    }

    #[test]
    fn a_resent_or_older_point_changes_nothing() {
        let mut st = None;
        sum_increase(&mut st, 0, 10 * M, 100.0);
        sum_increase(&mut st, 0, 10 * M + 15 * S, 130.0);
        assert_eq!(
            sum_increase(&mut st, 0, 10 * M + 15 * S, 130.0),
            Step::Stale,
            "a resend"
        );
        assert_eq!(
            sum_increase(&mut st, 0, 10 * M + 5 * S, 110.0),
            Step::Stale,
            "out of order"
        );
        assert_eq!(
            sum_increase(&mut st, 0, 10 * M + 30 * S, 140.0),
            Step::Increase(10.0)
        );
    }

    #[test]
    fn a_fall_is_a_restart_from_zero() {
        let mut st = None;
        sum_increase(&mut st, 0, 10 * M, 500.0);
        assert_eq!(
            sum_increase(&mut st, 0, 10 * M + 15 * S, 20.0),
            Step::Increase(20.0)
        );
        assert_eq!(
            sum_increase(&mut st, 0, 10 * M + 30 * S, 25.0),
            Step::Increase(5.0)
        );
    }

    #[test]
    fn a_moved_start_time_is_a_restart_even_when_the_total_grew() {
        let mut st = None;
        sum_increase(&mut st, M, 10 * M, 5.0);
        // The process restarted and has already counted past the old total.
        assert_eq!(
            sum_increase(&mut st, 10 * M + 5 * S, 10 * M + 30 * S, 9.0),
            Step::Increase(9.0)
        );
    }

    #[test]
    fn a_first_point_counts_from_zero_only_when_it_started_moments_ago() {
        let mut fresh = None;
        assert_eq!(
            sum_increase(&mut fresh, 10 * M, 10 * M + 15 * S, 7.0),
            Step::Increase(7.0)
        );
        let mut old = None;
        assert_eq!(
            sum_increase(&mut old, M, 10 * M + 15 * S, 7.0),
            Step::Baseline
        );
        let mut future_start = None;
        assert_eq!(
            sum_increase(&mut future_start, 11 * M, 10 * M, 7.0),
            Step::Baseline
        );
    }

    #[test]
    fn a_point_that_starts_at_its_own_time_is_a_baseline_first_or_after_a_reset() {
        // OTLP's reset with an unknown start: what it counted before is not an increase.
        let mut st = None;
        assert_eq!(sum_increase(&mut st, 10 * M, 10 * M, 100.0), Step::Baseline);
        assert_eq!(
            sum_increase(&mut st, 10 * M, 10 * M + 15 * S, 105.0),
            Step::Increase(5.0),
            "105, not 105 counted from zero"
        );
        // A reset that names its own time as the start: a baseline again.
        assert_eq!(sum_increase(&mut st, 11 * M, 11 * M, 3.0), Step::Baseline);
        assert_eq!(
            sum_increase(&mut st, 11 * M, 11 * M + 15 * S, 4.0),
            Step::Increase(1.0)
        );
        // A reset with a known start before the point still counts from zero.
        assert_eq!(
            sum_increase(&mut st, 12 * M, 12 * M + 15 * S, 2.0),
            Step::Increase(2.0)
        );
        // An unknown start is a baseline even when nothing else says the counter reset: here
        // the stream sent no start time before, so its start did not visibly move.
        let mut no_start = None;
        sum_increase(&mut no_start, 0, 10 * M, 100.0);
        assert_eq!(
            sum_increase(&mut no_start, 11 * M, 11 * M, 150.0),
            Step::Baseline,
            "not an increase of 50"
        );

        let b = [1.0];
        let mut h = None;
        assert_eq!(
            histogram_increase(&mut h, 10 * M, 10 * M, 4, 2.0, &b, &[2, 2]),
            Step::Baseline
        );
        assert_eq!(
            histogram_increase(&mut h, 11 * M, 11 * M, 1, 0.5, &b, &[1, 0]),
            Step::Baseline,
            "a reset at an unknown start"
        );
        let mut q = None;
        assert_eq!(
            summary_increase(&mut q, 10 * M, 10 * M, 4, 2.0),
            Step::Baseline
        );
        assert_eq!(
            summary_increase(&mut q, 11 * M, 11 * M, 1, 0.5),
            Step::Baseline
        );
    }

    #[test]
    fn a_minute_whose_histogram_bounds_change_keeps_its_count_and_sum() {
        let mut h = None;
        add_histogram(
            &mut h,
            &[1.0],
            &HistIncrease {
                count: 2,
                sum: 1.0,
                buckets: vec![1, 1],
            },
        );
        add_histogram(
            &mut h,
            &[2.0],
            &HistIncrease {
                count: 3,
                sum: 4.0,
                buckets: vec![2, 1],
            },
        );
        assert_eq!(
            h,
            Some(Agg::Histogram {
                count: 5,
                sum: 5.0,
                bounds: vec![],
                buckets: vec![]
            }),
            "the counts add; buckets that do not line up are dropped"
        );
    }

    #[test]
    fn a_histogram_increases_bucket_by_bucket_and_rebaselines_on_new_bounds() {
        let b = [0.1, 1.0];
        let mut st = None;
        assert_eq!(
            histogram_increase(&mut st, 0, 10 * M, 10, 5.0, &b, &[2, 5, 3]),
            Step::Baseline
        );
        assert_eq!(
            histogram_increase(&mut st, 0, 10 * M + 15 * S, 14, 7.5, &b, &[3, 7, 4]),
            Step::Increase(HistIncrease {
                count: 4,
                sum: 2.5,
                buckets: vec![1, 2, 1]
            })
        );
        // A bucket that fell is a restart.
        assert_eq!(
            histogram_increase(&mut st, 0, 10 * M + 30 * S, 15, 8.0, &b, &[1, 9, 5]),
            Step::Increase(HistIncrease {
                count: 15,
                sum: 8.0,
                buckets: vec![1, 9, 5]
            })
        );
        // New bounds: the buckets do not line up, so this is a new baseline.
        assert_eq!(
            histogram_increase(&mut st, 0, 10 * M + 45 * S, 20, 9.0, &[0.5], &[10, 10]),
            Step::Baseline
        );
        assert_eq!(
            histogram_increase(&mut st, 0, 10 * M + 60 * S, 22, 9.5, &[0.5], &[11, 11]),
            Step::Increase(HistIncrease {
                count: 2,
                sum: 0.5,
                buckets: vec![1, 1]
            })
        );
    }

    #[test]
    fn a_summary_keeps_count_and_sum() {
        let mut st = None;
        assert_eq!(summary_increase(&mut st, 0, 10 * M, 4, 2.0), Step::Baseline);
        assert_eq!(
            summary_increase(&mut st, 0, 10 * M + 15 * S, 6, 3.5),
            Step::Increase(HistIncrease {
                count: 2,
                sum: 1.5,
                buckets: vec![]
            })
        );
        assert_eq!(
            summary_increase(&mut st, 0, 10 * M + 30 * S, 1, 0.5),
            Step::Increase(HistIncrease {
                count: 1,
                sum: 0.5,
                buckets: vec![]
            }),
            "a fall is a restart"
        );
    }

    #[test]
    fn a_gauge_keeps_the_newest_value_by_time_and_the_extremes() {
        let mut agg = None;
        add_gauge(&mut agg, 30 * S, 0.5);
        add_gauge(&mut agg, 45 * S, 0.9);
        add_gauge(&mut agg, 15 * S, 0.1); // arrives late, but is older
        assert_eq!(
            agg,
            Some(Agg::Gauge {
                last: 0.9,
                last_ns: 45 * S,
                min: 0.1,
                max: 0.9
            })
        );
    }

    #[test]
    fn increases_accumulate_within_a_minute() {
        let mut s = None;
        add_sum(&mut s, 3.0);
        add_sum(&mut s, 4.0);
        assert_eq!(s, Some(Agg::Sum { delta: 7.0 }));
        let mut h = None;
        add_histogram(
            &mut h,
            &[1.0],
            &HistIncrease {
                count: 2,
                sum: 1.0,
                buckets: vec![1, 1],
            },
        );
        add_histogram(
            &mut h,
            &[1.0],
            &HistIncrease {
                count: 3,
                sum: 4.0,
                buckets: vec![1, 2],
            },
        );
        assert_eq!(
            h,
            Some(Agg::Histogram {
                count: 5,
                sum: 5.0,
                bounds: vec![1.0],
                buckets: vec![2, 3]
            })
        );
        let mut q = None;
        add_summary(
            &mut q,
            &HistIncrease {
                count: 2,
                sum: 1.0,
                buckets: vec![],
            },
        );
        add_summary(
            &mut q,
            &HistIncrease {
                count: 1,
                sum: 0.5,
                buckets: vec![],
            },
        );
        assert_eq!(q, Some(Agg::Summary { count: 3, sum: 1.5 }));
    }

    #[test]
    fn a_minute_is_the_floor_of_the_point_time() {
        assert_eq!(minute_of(0), 0);
        assert_eq!(minute_of(M - 1), 0);
        assert_eq!(minute_of(M), 1);
        assert_eq!(minute_of(29_400_000 * M + 59 * S), 29_400_000);
    }
}
