//! Self-measurement of the recorder process: CPU time, resident memory and rates.

use hypsicare_core::{Missing, Reading, Unavailable};
use std::time::{Duration, Instant};

/// CPU time of this process's own threads in nanoseconds.
fn own_cpu_ns() -> u64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::ProcessCPUTime);
    u64::try_from(t.tv_sec)
        .unwrap_or(0)
        .saturating_mul(1_000_000_000)
        .saturating_add(u64::try_from(t.tv_nsec).unwrap_or(0))
}

/// CPU time of terminated, waited-for child processes (`journalctl`, `systemctl`, ...) in nanoseconds,
/// from `cutime` and `cstime` in `/proc/self/stat`. The helpers the recorder starts are part of its cost.
fn children_cpu_ns() -> u64 {
    let Ok(text) = std::fs::read_to_string("/proc/self/stat") else { return 0 };
    parse_children_ticks(&text).saturating_mul(1_000_000_000 / rustix::param::clock_ticks_per_second().max(1))
}

/// `cutime + cstime` in clock ticks from the text of `/proc/<pid>/stat`.
fn parse_children_ticks(stat: &str) -> u64 {
    // The command name is in parentheses and may contain spaces and parentheses: skip past the last `)`.
    let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) else { return 0 };
    let f: Vec<&str> = rest.split_whitespace().collect();
    // After the name: state is field 3, so cutime (16) and cstime (17) are at indexes 13 and 14.
    let get = |i: usize| f.get(i).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    get(13).saturating_add(get(14))
}

/// CPU time of this process (all threads) plus its finished child processes, in nanoseconds.
#[must_use]
pub fn process_cpu_ns() -> u64 {
    own_cpu_ns().saturating_add(children_cpu_ns())
}

/// Resident set size of this process in bytes, from `/proc/self/statm`.
#[must_use]
pub fn rss_bytes() -> Reading<u64> {
    let text = match std::fs::read_to_string("/proc/self/statm") {
        Ok(t) => t,
        Err(e) => return Reading::Unavailable(Missing::from_io(&e, "/proc/self/statm")),
    };
    match text.split_whitespace().nth(1).and_then(|v| v.parse::<u64>().ok()) {
        Some(pages) => Reading::Value(pages.saturating_mul(rustix::param::page_size() as u64)),
        None => Reading::Unavailable(Missing::error("unexpected format of /proc/self/statm")),
    }
}

/// One measurement of the process.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessSample {
    /// CPU use over the window since the previous sample, as a percentage of one core.
    pub cpu_percent: Reading<f64>,
    /// CPU time since the process started, in seconds.
    pub cpu_seconds_total: Reading<f64>,
    /// Resident set size.
    pub rss_bytes: Reading<u64>,
}

/// Windowed CPU measurement.
#[derive(Debug)]
pub struct ProcessMeter {
    last: Option<(Instant, u64)>,
}

impl Default for ProcessMeter {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessMeter {
    /// A meter whose first sample has no window yet.
    #[must_use]
    pub fn new() -> Self {
        Self { last: None }
    }

    /// Takes a sample. `cpu_percent` is `NotSampled` for the first call and whenever less than 100 ms have
    /// passed since the previous one (too short a window to mean anything).
    pub fn sample(&mut self) -> ProcessSample {
        let now = Instant::now();
        let cpu = process_cpu_ns();
        let cpu_percent = match self.last {
            Some((t, c)) if now.duration_since(t) >= Duration::from_millis(100) => {
                let wall = now.duration_since(t).as_nanos() as f64;
                Reading::Value(cpu.saturating_sub(c) as f64 / wall * 100.0)
            }
            Some(_) => return self.partial(cpu),
            None => {
                Reading::Unavailable(Missing::with_detail(Unavailable::NotSampled, "first measurement: no window yet"))
            }
        };
        self.last = Some((now, cpu));
        ProcessSample { cpu_percent, cpu_seconds_total: Reading::Value(cpu as f64 / 1e9), rss_bytes: rss_bytes() }
    }

    fn partial(&self, cpu: u64) -> ProcessSample {
        ProcessSample {
            cpu_percent: Reading::Unavailable(Missing::with_detail(
                Unavailable::NotSampled,
                "measurement window too short",
            )),
            cpu_seconds_total: Reading::Value(cpu as f64 / 1e9),
            rss_bytes: rss_bytes(),
        }
    }
}

/// Rate of a monotonically increasing counter over successive observations.
#[derive(Debug, Default)]
pub struct RateMeter {
    last: Option<(Instant, u64)>,
}

impl RateMeter {
    /// Records the counter value and returns the rate per second since the previous call, or
    /// `NotSampled` on the first call, when the window is shorter than 100 ms, or if the counter went down.
    pub fn observe(&mut self, value: u64) -> Reading<f64> {
        let now = Instant::now();
        match self.last {
            Some((t, v)) if now.duration_since(t) >= Duration::from_millis(100) && value >= v => {
                self.last = Some((now, value));
                Reading::Value((value - v) as f64 / now.duration_since(t).as_secs_f64())
            }
            Some((_, v)) if value < v => {
                self.last = Some((now, value));
                Reading::Unavailable(Missing::with_detail(Unavailable::NotSampled, "counter was reset"))
            }
            Some(_) => {
                Reading::Unavailable(Missing::with_detail(Unavailable::NotSampled, "measurement window too short"))
            }
            None => {
                self.last = Some((now, value));
                Reading::Unavailable(Missing::with_detail(Unavailable::NotSampled, "first measurement: no window yet"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_numbers_are_plausible() {
        let mut m = ProcessMeter::new();
        let first = m.sample();
        assert!(first.cpu_percent.is_unavailable());
        assert!(first.rss_bytes.value().is_some_and(|r| *r > 100_000), "{:?}", first.rss_bytes);
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(150) {
            std::hint::black_box(start.elapsed());
        }
        let second = m.sample();
        let p = second.cpu_percent.value().copied().expect("window of 150 ms");
        assert!(p > 10.0 && p < 400.0, "busy loop should show up as CPU use, got {p}");
    }

    #[test]
    fn children_ticks_parse_even_with_hostile_names() {
        let line = "42 (a) b (c d)) S 1 42 42 0 -1 4194560 100 0 0 0 7 3 11 13 20 0 3 0 100 1048576 50 0 0";
        assert_eq!(parse_children_ticks(line), 24);
        assert_eq!(parse_children_ticks("garbage"), 0);
        assert_eq!(parse_children_ticks("1 (x) S 1"), 0);
    }

    #[test]
    fn rate_meter_handles_first_reset_and_short_windows() {
        let mut r = RateMeter::default();
        assert!(r.observe(10).is_unavailable());
        assert!(r.observe(20).is_unavailable(), "window too short");
        std::thread::sleep(Duration::from_millis(120));
        let v = r.observe(1020).value().copied().unwrap();
        assert!(v > 1000.0 && v < 20_000.0, "{v}");
        std::thread::sleep(Duration::from_millis(120));
        assert!(r.observe(5).is_unavailable(), "counter reset is not a negative rate");
    }
}
