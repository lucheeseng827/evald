//! A metrics merge holds one input open at a time, so a period with more blocks than the process
//! may have descriptors for still merges.
//!
//! A day that was never merged by hour reaches the day merge as up to 1,440 minute blocks: a
//! data-dir a part-2a build wrote, a backup restored onto a new node, or a store whose hour merges
//! kept failing. Opening every input before reading any would need a descriptor each, past a common
//! default of 1,024, and the merge would then fail on every pass. This file is its own test binary
//! because it lowers the process's own descriptor limit.

#![cfg(unix)]

use std::path::Path;

use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::metrics::v1::{
    metric, number_data_point, Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics,
};

const M: u64 = 60_000_000_000;
const S: u64 = 1_000_000_000;
/// 2023-11-14T00:00:00Z, in unix minutes: the start of a UTC day.
const DAY_START: u64 = 1_699_920_000 / 60;
/// Minute blocks in the day: five hours of them, never merged by hour.
const INPUTS: u64 = 300;
/// Far below `INPUTS`, comfortably above what the test process holds besides.
const NOFILE: u64 = 128;

/// One minute block for each of `INPUTS` minutes from `DAY_START`.
fn minute_blocks(data_dir: &Path) {
    let ms = evald::mstore::MetricsStore::open(
        data_dir,
        evald::mstore::MetricsConfig {
            retention: None,
            ..evald::mstore::MetricsConfig::default()
        },
    )
    .unwrap();
    for m in DAY_START..DAY_START + INPUTS {
        let at = m * M + 10 * S;
        let request = ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                scope_metrics: vec![ScopeMetrics {
                    metrics: vec![Metric {
                        name: "vllm:num_requests_running".into(),
                        data: Some(metric::Data::Gauge(Gauge {
                            data_points: vec![NumberDataPoint {
                                time_unix_nano: at,
                                value: Some(number_data_point::Value::AsDouble(1.0)),
                                ..Default::default()
                            }],
                        })),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        assert_eq!(ms.ingest(&request, at + S).rejected(), 0);
        ms.close_due((m + 1) * M + 15 * S).unwrap();
    }
}

/// Run `f` with the soft descriptor limit lowered to `nofile`, then put it back.
fn with_nofile<T>(nofile: u64, f: impl FnOnce() -> T) -> T {
    let mut was = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit and setrlimit only read and write the struct passed to them.
    assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut was) }, 0);
    let lowered = libc::rlimit {
        rlim_cur: (nofile as libc::rlim_t).min(was.rlim_cur),
        rlim_max: was.rlim_max,
    };
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lowered) }, 0);
    let out = f();
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &was) }, 0);
    out
}

#[test]
fn a_day_of_more_minute_blocks_than_descriptors_still_merges_into_one() {
    let dir = tempfile::tempdir().unwrap();
    minute_blocks(dir.path());
    let metrics = dir.path().join("metrics");
    assert_eq!(
        evald::mstore::merge::live_blocks(&metrics).unwrap().len(),
        INPUTS as usize
    );

    // The day ended: everything in it is one merge of INPUTS blocks.
    let day_end = (DAY_START + 1_440) as i64;
    let report = with_nofile(NOFILE, || {
        evald::mstore::merge::merge_frozen(&metrics, day_end).unwrap()
    });
    assert_eq!(
        (report.merges, report.blocks_in, report.failed),
        (1, INPUTS as usize, 0),
        "{report:?}"
    );
    let live = evald::mstore::merge::live_blocks(&metrics).unwrap();
    assert_eq!(live.len(), 1, "{live:?}");
    assert_eq!(
        evald::mstore::merge::read_footer(&live[0]).unwrap().rows,
        INPUTS,
        "every minute's row, once"
    );
}
