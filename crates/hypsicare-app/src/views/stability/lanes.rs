//! Pure helpers of the live run panel: the RAM coverage sentence, lane rates and texts. No drawing here,
//! so everything is unit-tested.

// The module is private to the view; its items are documented but not exported.
#![allow(unreachable_pub)]

use crate::services::testctl::RunningTest;
use crate::units::{format_bytes, format_clock};
use crate::widgets::{StateHints, describe_missing};
use hypsicare_core::{Coverage, Reading, TestKind, TestResult};

const MIB: f64 = 1_048_576.0;

/// The sentence every RAM lane shows: how much was covered, of how much is installed, and how much cannot
/// be reached while Linux runs. An unknown part is named as unknown, with its state words; it is never
/// written as a number.
#[must_use]
pub fn coverage_sentence(covered_bytes: u64, installed: &Reading<u64>, inaccessible: &Reading<u64>) -> String {
    let c = format_bytes(covered_bytes as f64);
    let words = |m: &hypsicare_core::Missing, thing: &str| describe_missing(m, &StateHints::thing(thing)).words;
    match (installed, inaccessible) {
        (Reading::Value(i), Reading::Value(z)) => format!(
            "Covered {c} of {} installed; {} not accessible while Linux is running",
            format_bytes(*i as f64),
            format_bytes(*z as f64)
        ),
        (Reading::Value(i), Reading::Unavailable(m)) => format!(
            "Covered {c} of {} installed; the part not accessible while Linux is running is unknown ({})",
            format_bytes(*i as f64),
            words(m, "inaccessible memory")
        ),
        (Reading::Unavailable(m), Reading::Value(z)) => format!(
            "Covered {c} of an unknown amount installed ({}); {} not accessible while Linux is running",
            words(m, "installed memory"),
            format_bytes(*z as f64)
        ),
        (Reading::Unavailable(m), Reading::Unavailable(_)) => format!(
            "Covered {c}; installed memory is unknown ({}), so the part not accessible while Linux is running is unknown too",
            words(m, "installed memory")
        ),
    }
}

/// The coverage sentence of a running RAM lane: covered so far from the engine's `covered_mib`, and what
/// cannot be reached derived from the installed memory.
#[must_use]
pub fn live_coverage_sentence(lane: &RunningTest, installed: &Reading<u64>) -> Option<String> {
    let covered = (lane.metric("covered_mib")? * MIB).max(0.0) as u64;
    let inaccessible = installed.clone().map(|i| i.saturating_sub(covered));
    Some(coverage_sentence(covered, installed, &inaccessible))
}

/// The coverage sentence of a finished RAM result.
#[must_use]
pub fn finished_coverage_sentence(res: &TestResult, installed: &Reading<u64>) -> String {
    match &res.coverage {
        Some(Coverage { covered_bytes, inaccessible_bytes, .. }) => {
            coverage_sentence(*covered_bytes, installed, inaccessible_bytes)
        }
        None => "No memory was covered: the test ended before it tested any".to_string(),
    }
}

/// Key rates of a running lane, as `(label, value)` pairs. A test that reports no rate says so in the
/// caller; nothing is invented here.
#[must_use]
pub fn lane_rates(lane: &RunningTest) -> Vec<(String, String)> {
    let mut v = Vec::new();
    match lane.kind {
        TestKind::CpuStress | TestKind::CpuBench => {
            if let Some(r) = lane.metric("iterations_per_s") {
                v.push(("Rate".to_string(), format!("{r:.0} iterations/s")));
            }
            if let Some(w) = lane.metric("workers") {
                v.push(("Workers".to_string(), format!("{w:.0}")));
            }
        }
        TestKind::Ram => {
            if let Some(r) = lane.metric("verify_mib_per_s") {
                v.push(("Verify rate".to_string(), format!("{}/s", format_bytes(r * MIB))));
            }
            if let Some(b) = lane.metric("verified_mib") {
                v.push(("Verified".to_string(), format_bytes(b * MIB)));
            }
        }
        _ => {
            for (name, value) in lane.metrics.iter().take(3) {
                if value.is_finite() {
                    v.push(metric_words(name, *value));
                }
            }
        }
    }
    v
}

/// Any other metric of an engine in words: `("bytes_written", 1048576.0)` is "Written 1.0 MiB".
fn metric_words(name: &str, value: f64) -> (String, String) {
    if let Some(what) = name.strip_suffix("_mib_per_s") {
        (readable(&format!("{what}_rate")), format!("{}/s", format_bytes(value * MIB)))
    } else if let Some(what) = name.strip_suffix("_mib") {
        (readable(what), format_bytes(value * MIB))
    } else if let Some(what) = name.strip_prefix("bytes_") {
        (readable(what), format_bytes(value))
    } else if value.fract() == 0.0 {
        (readable(name), format!("{value:.0}"))
    } else {
        (readable(name), format!("{value:.1}"))
    }
}

/// An engine's identifier as words: `walking_ones` is "Walking ones", `ram_verify_throughput` "RAM verify throughput".
#[must_use]
pub fn readable(identifier: &str) -> String {
    let words = identifier.replace('_', " ");
    match words.split_once(' ') {
        Some((first @ ("cpu" | "ram" | "gpu" | "vram"), rest)) => format!("{} {rest}", first.to_uppercase()),
        _ => sentence(&words),
    }
}

/// `text` with a capital first letter.
#[must_use]
pub fn sentence(text: &str) -> String {
    let mut c = text.chars();
    c.next().map_or(String::new(), |first| first.to_uppercase().chain(c).collect())
}

/// Elapsed and planned time of a lane: `00:02:18 of 00:05:00`.
#[must_use]
pub fn elapsed_text(lane: &RunningTest, now_ms: i64) -> String {
    let Some(since) = lane.since_ms else { return "starting".to_string() };
    let el = u64::try_from((now_ms - since).max(0) / 1000).unwrap_or(0);
    match lane.spec.duration_limit {
        Some(d) => format!("{} of {}", format_clock(el), format_clock(d.as_secs())),
        None => format_clock(el),
    }
}

/// What stands in the place of the progress bar of a lane whose test gives no fraction.
#[must_use]
pub fn no_percentage(lane: &RunningTest) -> &'static str {
    if lane.updated_ms.is_some() { "This test reports no percentage" } else { "Waiting for the first progress report" }
}

/// `1 min 34 s`-style time to the first error of a lane, `None` while there was no error.
#[must_use]
pub fn time_to_first_error(lane: &RunningTest) -> Option<u64> {
    let (a, b) = (lane.since_ms?, lane.first_error_ms?);
    u64::try_from((b - a).max(0) / 1000).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::{Missing, TestRunId, TestSpec};

    fn lane(kind: TestKind, metrics: &[(&str, f64)]) -> RunningTest {
        RunningTest {
            run: TestRunId("r".into()),
            name: "t".into(),
            kind,
            fraction: Some(0.5),
            phase: "p".into(),
            errors: 0,
            stopping: false,
            spec: TestSpec::new(kind, "t"),
            since_ms: Some(1_000),
            first_error_ms: None,
            mismatches: 0,
            last_mismatch: None,
            metrics: metrics.iter().map(|(n, v)| ((*n).to_string(), *v)).collect(),
            updated_ms: Some(2_000),
        }
    }

    #[test]
    fn the_coverage_sentence_has_the_design_wording() {
        let s = coverage_sentence(8 << 30, &Reading::new(32 << 30), &Reading::new(24 << 30));
        assert_eq!(s, "Covered 8.0 GiB of 32.0 GiB installed; 24.0 GiB not accessible while Linux is running");
    }

    #[test]
    fn unknown_parts_are_named_unknown_never_zero() {
        let none = Reading::Unavailable(Missing::error("MemTotal unreadable"));
        let s = coverage_sentence(1 << 30, &Reading::new(8 << 30), &none);
        assert!(s.contains("unknown (read failed)"), "{s}");
        assert!(!s.contains("0 B"), "{s}");
        let s = coverage_sentence(1 << 30, &Reading::Unavailable(Missing::not_sampled()), &none);
        assert!(s.contains("installed memory is unknown (waiting)"), "{s}");
    }

    #[test]
    fn a_live_ram_lane_derives_what_it_cannot_reach_from_the_installed_memory() {
        let l = lane(TestKind::Ram, &[("covered_mib", 2048.0)]);
        let s = live_coverage_sentence(&l, &Reading::new(8 << 30)).expect("sentence");
        assert_eq!(s, "Covered 2.0 GiB of 8.0 GiB installed; 6.0 GiB not accessible while Linux is running");
        assert!(
            live_coverage_sentence(&lane(TestKind::Ram, &[]), &Reading::new(8 << 30)).is_none(),
            "no metric, no claim"
        );
    }

    #[test]
    fn rates_come_only_from_reported_metrics() {
        let l = lane(TestKind::CpuStress, &[("iterations_per_s", 1840.4), ("workers", 16.0)]);
        assert_eq!(
            lane_rates(&l),
            [("Rate".to_string(), "1840 iterations/s".to_string()), ("Workers".to_string(), "16".to_string())]
        );
        assert!(lane_rates(&lane(TestKind::CpuStress, &[])).is_empty());
        let r = lane(TestKind::Ram, &[("verify_mib_per_s", 5120.0)]);
        assert_eq!(lane_rates(&r)[0].1, "5.0 GiB/s");
    }

    #[test]
    fn engine_names_and_metrics_read_as_words() {
        assert_eq!(readable("walking_ones"), "Walking ones");
        assert_eq!(readable("ram_verify_throughput"), "RAM verify throughput");
        assert_eq!(readable("Average FPS"), "Average FPS");
        assert_eq!(readable(""), "");
        let words = |n, v| {
            let (a, b) = metric_words(n, v);
            format!("{a} {b}")
        };
        assert_eq!(words("bytes_written", 1_048_576.0), "Written 1.0 MiB");
        assert_eq!(words("read_mib_per_s", 512.0), "Read rate 512.0 MiB/s");
        assert_eq!(words("tested_mib", 2048.0), "Tested 2.0 GiB");
        assert_eq!(words("dispatches", 1200.0), "Dispatches 1200");
    }

    #[test]
    fn elapsed_and_first_error_times() {
        let mut l = lane(TestKind::Ram, &[]);
        l.spec.duration_limit = Some(std::time::Duration::from_secs(300));
        assert_eq!(elapsed_text(&l, 139_000), "00:02:18 of 00:05:00");
        l.since_ms = None;
        assert_eq!(elapsed_text(&l, 139_000), "starting");
        l.since_ms = Some(1_000);
        assert_eq!(time_to_first_error(&l), None);
        l.first_error_ms = Some(95_000);
        assert_eq!(time_to_first_error(&l), Some(94));
    }

    #[test]
    fn a_finished_lane_without_coverage_says_nothing_was_covered() {
        let r = TestResult::with_verdict(
            TestRunId("x".into()),
            TestSpec::new(TestKind::Ram, "r"),
            hypsicare_core::Timestamp::new(0, 0),
            hypsicare_core::Timestamp::new(1, 0),
            hypsicare_core::Verdict::Failed { reason: "x".into() },
        );
        assert!(finished_coverage_sentence(&r, &Reading::new(1 << 30)).starts_with("No memory was covered"));
    }
}
