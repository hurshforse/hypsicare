//! Correlation of network dropouts with system events and load.
//!
//! Given dropout windows (from guided-test outages or monitor periods), events (driver resets, link changes,
//! service failures, kernel warnings) and load samples (CPU, disk, memory pressure, ...), this module returns
//! [`Evidence`] entries that say what coincided with each dropout. It reports **coincidence, not causation**:
//! every description says so, and a window with nothing nearby gets an explicit "nothing correlated" entry so the
//! absence is visible too.

use crate::stats::Outage;
use hypsicare_core::{Event, EventSource, EventTag, Evidence, MetricId, Reading, Sample, Severity, TimeRange};
use std::collections::BTreeMap;

/// A period during which the network was not working.
#[derive(Debug, Clone, PartialEq)]
pub struct DropoutWindow {
    /// Wall-clock range of the dropout.
    pub range: TimeRange,
    /// Human label (`"gateway outage"`, `"DNS failure"`).
    pub label: String,
}

/// Converts outages measured relative to a test start (`start_wall_ms`) into windows.
#[must_use]
pub fn windows_from_outages(start_wall_ms: i64, outages: &[Outage], label: &str) -> Vec<DropoutWindow> {
    outages
        .iter()
        .map(|o| DropoutWindow {
            range: TimeRange::new(
                start_wall_ms + i64::try_from(o.start_ms).unwrap_or(i64::MAX / 2),
                start_wall_ms + i64::try_from(o.end_ms.max(o.start_ms + 1)).unwrap_or(i64::MAX / 2),
            ),
            label: label.to_string(),
        })
        .collect()
}

/// Tunables.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CorrelationOptions {
    /// Events up to this long before the dropout start are considered (ms).
    pub lead_ms: i64,
    /// Events up to this long after the dropout end are considered (ms).
    pub lag_ms: i64,
    /// Length of the baseline window before the dropout used to judge load changes (ms).
    pub baseline_ms: i64,
    /// A load metric is flagged when its in-window mean is at least this multiple of the baseline mean ...
    pub min_ratio: f64,
    /// ... and exceeds it by at least this absolute amount (in the metric's own unit).
    pub min_abs_delta: f64,
    /// Kernel/hardware/service events below this severity are ignored unless they carry a relevant tag.
    pub min_severity: Severity,
}

impl Default for CorrelationOptions {
    fn default() -> Self {
        Self {
            lead_ms: 30_000,
            lag_ms: 5_000,
            baseline_ms: 60_000,
            min_ratio: 1.5,
            min_abs_delta: 10.0,
            min_severity: Severity::Warning,
        }
    }
}

fn relevant(e: &Event, min: Severity) -> bool {
    let tagged = e.tags.iter().any(|t| {
        matches!(
            t,
            EventTag::DriverReset
                | EventTag::NetLinkDown
                | EventTag::UnitFailed
                | EventTag::Thermal
                | EventTag::Lockup
                | EventTag::PcieAer
                | EventTag::Watchdog
                | EventTag::Oom
                | EventTag::Panic
        )
    });
    tagged
        || (matches!(
            e.source,
            EventSource::Kernel | EventSource::Hardware | EventSource::Service | EventSource::Network
        ) && e.severity.is_at_least(min))
}

fn mean_in(samples: &[&Sample], from: i64, to: i64) -> Option<(f64, usize)> {
    let v: Vec<f64> = samples
        .iter()
        .filter(|s| s.ts.wall_ms >= from && s.ts.wall_ms < to)
        .filter_map(|s| match &s.value {
            Reading::Value(x) if x.is_finite() => Some(*x),
            _ => None,
        })
        .collect();
    (!v.is_empty()).then(|| (v.iter().sum::<f64>() / v.len() as f64, v.len()))
}

fn secs(ms: i64) -> String {
    format!("{:.1} s", ms as f64 / 1000.0)
}

/// Correlates every window with nearby events and load changes. Returns at least one [`Evidence`] per window.
#[must_use]
pub fn correlate(
    windows: &[DropoutWindow],
    events: &[Event],
    load: &[Sample],
    opts: &CorrelationOptions,
) -> Vec<Evidence> {
    let mut by_metric: BTreeMap<&str, Vec<&Sample>> = BTreeMap::new();
    for s in load {
        by_metric.entry(s.metric.as_str()).or_default().push(s);
    }
    let mut out = Vec::new();
    for w in windows {
        let (start, end) = (w.range.start_ms, w.range.end_ms);
        let header = format!(
            "{} from {} to {} ({})",
            w.label,
            hypsicare_core::time::format_rfc3339_ms(start),
            hypsicare_core::time::format_rfc3339_ms(end),
            secs(end - start)
        );
        let mut found = false;

        let near: Vec<&Event> = events
            .iter()
            .filter(|e| {
                e.ts.wall_ms >= start - opts.lead_ms
                    && e.ts.wall_ms < end + opts.lag_ms
                    && relevant(e, opts.min_severity)
            })
            .collect();
        if !near.is_empty() {
            found = true;
            let mut lines: Vec<String> = near
                .iter()
                .map(|e| {
                    let rel = e.ts.wall_ms - start;
                    let when = if rel < 0 {
                        format!("{} before the dropout", secs(-rel))
                    } else if e.ts.wall_ms < end {
                        format!("{} into the dropout", secs(rel))
                    } else {
                        format!("{} after the dropout ended", secs(e.ts.wall_ms - end))
                    };
                    let tags = if e.tags.is_empty() {
                        String::new()
                    } else {
                        format!(" [{}]", e.tags.iter().map(|t| format!("{t:?}")).collect::<Vec<_>>().join(", "))
                    };
                    format!(
                        "{when}: {}{tags}",
                        e.component.as_deref().map_or(String::new(), |c| format!("{c}: "))
                            + &truncate(&e.message, MAX_EVENT_TEXT)
                    )
                })
                .collect();
            lines.sort();
            out.push(Evidence {
                description: format!(
                    "{header}: {} (coincidence, not proof of cause): {}",
                    crate::util::counted(near.len() as u64, "event coincides", "events coincide"),
                    lines.join(" | ")
                ),
                events: near.iter().map(|e| e.origin.clone()).collect(),
                metrics: Vec::new(),
                test: None,
            });
        }

        for (id, samples) in &by_metric {
            let Some((inside, n)) = mean_in(samples, start, end.max(start + 1)) else { continue };
            let Some((base, _)) = mean_in(samples, start - opts.baseline_ms, start) else { continue };
            if inside >= base * opts.min_ratio && inside - base >= opts.min_abs_delta {
                found = true;
                out.push(Evidence {
                    description: format!("{header}: load metric {id} averaged {inside:.1} during the dropout ({n} samples) versus {base:.1} in the preceding {} (coincidence, not proof of cause)", secs(opts.baseline_ms)),
                    events: Vec::new(),
                    metrics: vec![(MetricId::new(*id), TimeRange::new(start - opts.baseline_ms, end.max(start + 1)))],
                    test: None,
                });
            }
        }

        if !found {
            let covered = by_metric.values().any(|s| mean_in(s, start, end.max(start + 1)).is_some());
            out.push(Evidence {
                description: format!(
                    "{header}: no relevant events within {} before / {} after and no load change above {}x baseline{}",
                    secs(opts.lead_ms),
                    secs(opts.lag_ms),
                    opts.min_ratio,
                    if events.is_empty() {
                        "; note: no events were supplied, so event correlation was not possible"
                    } else if !covered {
                        "; note: no load samples cover this window"
                    } else {
                        ""
                    }
                ),
                events: Vec::new(),
                metrics: Vec::new(),
                test: None,
            });
        }
    }
    out
}

/// Longest event text kept in a finding: a guard against a pathological line, far above any display length.
/// Cutting shorter than what is shown leaves the prefix of an identifier that straddles the cut, where no
/// redactor can recognise it; the display cut happens after redaction.
const MAX_EVENT_TEXT: usize = 8192;

fn truncate(s: &str, max: usize) -> String {
    // Event text is untrusted: strip control characters, then bound the length on a char boundary.
    let clean: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    if clean.chars().count() <= max { clean } else { format!("{}...", clean.chars().take(max).collect::<String>()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::{EventOrigin, Timestamp, Unavailable};

    const T0: i64 = 1_700_000_000_000;

    fn ev(offset_ms: i64, sev: Severity, src: EventSource, msg: &str, tags: Vec<EventTag>, loc: &str) -> Event {
        let mut e = Event::new(Timestamp::new(T0 + offset_ms, 0), sev, src, msg, EventOrigin::new("test", loc));
        e.tags = tags;
        e
    }

    fn load(metric: &str, points: &[(i64, f64)]) -> Vec<Sample> {
        points.iter().map(|(t, v)| Sample::new(Timestamp::new(T0 + t, 0), metric, Reading::Value(*v))).collect()
    }

    fn window() -> DropoutWindow {
        DropoutWindow { range: TimeRange::new(T0 + 100_000, T0 + 106_000), label: "gateway outage".to_string() }
    }

    #[test]
    fn events_before_during_and_after_are_attached_with_origins() {
        let events = vec![
            ev(
                90_000,
                Severity::Error,
                EventSource::Kernel,
                "iwlwifi: Microcode SW error detected",
                vec![EventTag::DriverReset],
                "kmsg:1",
            ),
            ev(
                103_000,
                Severity::Notice,
                EventSource::Network,
                "wlan0: link went down",
                vec![EventTag::NetLinkDown],
                "link:2",
            ),
            ev(
                108_000,
                Severity::Error,
                EventSource::Service,
                "NetworkManager.service failed",
                vec![EventTag::UnitFailed],
                "svc:3",
            ),
            ev(50_000, Severity::Error, EventSource::Kernel, "too early", vec![], "kmsg:4"),
            ev(101_000, Severity::Info, EventSource::Journal, "irrelevant chatter", vec![], "j:5"),
            ev(101_500, Severity::Debug, EventSource::Kernel, "low severity kernel", vec![], "kmsg:6"),
            ev(120_000, Severity::Error, EventSource::Kernel, "too late", vec![], "kmsg:7"),
        ];
        let out = correlate(&[window()], &events, &[], &CorrelationOptions::default());
        assert_eq!(out.len(), 1);
        let origins: Vec<&str> = out[0].events.iter().map(|o| o.locator.as_str()).collect();
        assert_eq!(origins, vec!["kmsg:1", "link:2", "svc:3"]);
        let d = &out[0].description;
        assert!(
            d.contains("10.0 s before the dropout")
                && d.contains("3.0 s into the dropout")
                && d.contains("2.0 s after the dropout ended"),
            "{d}"
        );
        assert!(d.contains("coincidence, not proof of cause") && d.contains("DriverReset"));
    }

    #[test]
    fn load_spike_is_flagged_only_when_materially_higher() {
        let mut samples = load(
            "cpu.total.util",
            &[(45_000, 10.0), (60_000, 12.0), (80_000, 11.0), (101_000, 95.0), (103_000, 97.0), (105_000, 96.0)],
        );
        samples.extend(load("disk.sda.util", &[(70_000, 40.0), (102_000, 45.0)])); // not 1.5x
        samples.extend(load("mem.pressure", &[(70_000, 0.1), (102_000, 3.0)])); // ratio huge but delta < 10
        let out = correlate(&[window()], &[], &samples, &CorrelationOptions::default());
        assert_eq!(out.len(), 1, "{out:#?}");
        assert!(
            out[0].description.contains("cpu.total.util") && out[0].description.contains("96."),
            "{}",
            out[0].description
        );
        assert_eq!(out[0].metrics[0].0.as_str(), "cpu.total.util");
        assert_eq!(out[0].metrics[0].1.end_ms, T0 + 106_000);
    }

    #[test]
    fn nothing_correlated_is_stated_explicitly() {
        let out = correlate(&[window()], &[], &[], &CorrelationOptions::default());
        assert_eq!(out.len(), 1);
        assert!(
            out[0].description.contains("no relevant events") && out[0].description.contains("no events were supplied")
        );
        let out = correlate(
            &[window()],
            &[ev(0, Severity::Info, EventSource::Journal, "x", vec![], "a")],
            &load("cpu", &[(101_000, 5.0), (80_000, 5.0)]),
            &CorrelationOptions::default(),
        );
        assert!(!out[0].description.contains("no load samples"), "{}", out[0].description);
    }

    #[test]
    fn unavailable_samples_and_hostile_text_are_safe() {
        let mut samples = vec![
            Sample::new(Timestamp::new(T0 + 101_000, 0), "cpu", Reading::missing(Unavailable::NotSampled)),
            Sample::new(Timestamp::new(T0 + 80_000, 0), "cpu", Reading::Value(f64::NAN)),
        ];
        samples.extend(load("cpu", &[]));
        let hostile = ev(
            101_000,
            Severity::Error,
            EventSource::Kernel,
            &format!("bad\u{0}\u{1b}[31m\n{}", "x".repeat(10_000)),
            vec![EventTag::DriverReset],
            "k:1",
        );
        let out = correlate(&[window()], &[hostile], &samples, &CorrelationOptions::default());
        assert!(out.iter().all(|e| !e.description.contains('\u{0}')
            && !e.description.contains('\u{1b}')
            && !e.description.contains('\n')));
        // bounded (a hostile megabyte is cut), but far above any display length
        assert!(out[0].description.len() < MAX_EVENT_TEXT + 600);
    }

    /// Event text used to be cut at 140 characters here, before any redactor saw the finding: an address that
    /// straddled the cut left a prefix of it behind. The text is kept whole now (the display cut is applied after
    /// redaction).
    #[test]
    fn an_identifier_that_straddles_the_old_cut_is_kept_whole() {
        let mut samples = Vec::new();
        samples.extend(load("cpu", &[]));
        let ip = "198.51.100.234";
        for start in 125..=145_usize {
            let e = ev(
                101_000,
                Severity::Error,
                EventSource::Kernel,
                &format!("{} {ip} tail", "x".repeat(start)),
                vec![EventTag::DriverReset],
                "k:1",
            );
            let out = correlate(&[window()], &[e], &samples, &CorrelationOptions::default());
            assert!(out[0].description.contains(&format!("{ip} tail")), "cut at {start}: {}", out[0].description);
        }
    }

    #[test]
    fn outages_convert_to_windows() {
        let o = Outage { start_ms: 1000, end_ms: 4000, duration_ms: 3000, lost_probes: 12, ongoing: false };
        let w = windows_from_outages(T0, &[o], "gateway outage");
        assert_eq!(w[0].range, TimeRange::new(T0 + 1000, T0 + 4000));
        assert!(correlate(&[], &[], &[], &CorrelationOptions::default()).is_empty());
    }
}
