//! Small parsing and reading helpers shared by the section collectors.
//!
//! Everything here is pure or goes through [`SysRoot`] / [`CommandRunner`], so it is fixture-testable.

use hypsicare_core::{CancelToken, CommandOutput, CommandRunner, CommandSpec, Missing, Reading, SysRoot, Unavailable};
use std::time::Duration;

/// Upper bound on the number of CPUs a parsed cpu list may expand to (hostile input guard).
pub(crate) const MAX_CPU_LIST: usize = 65_536;

/// Default timeout for external tools.
pub(crate) const TOOL_TIMEOUT: Duration = Duration::from_secs(8);

/// Reads a sysfs attribute as trimmed text; an empty value is reported as `NotPresent`.
pub(crate) fn read_text(root: &SysRoot, path: &str) -> Reading<String> {
    match root.read_trimmed(path) {
        Reading::Value(v) if v.is_empty() => Reading::missing_with(Unavailable::NotPresent, format!("{path} is empty")),
        other => other,
    }
}

/// Reads a hexadecimal attribute such as `0x10de` (the `0x` prefix is optional).
pub(crate) fn read_hex(root: &SysRoot, path: &str) -> Reading<u32> {
    read_text(root, path).and_then(|t| match parse_hex(&t) {
        Some(v) => Reading::Value(v),
        None => Reading::missing_with(Unavailable::Error, format!("{path}: not a hex number")),
    })
}

/// Reads an unsigned decimal attribute.
pub(crate) fn read_num(root: &SysRoot, path: &str) -> Reading<u64> {
    root.read_u64(path)
}

/// Parses `0x1af4`, `1AF4` or `0X10` into a number. Anything else is `None`.
pub(crate) fn parse_hex(text: &str) -> Option<u32> {
    let t = text.trim();
    let t = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    if t.is_empty() || t.len() > 8 {
        return None;
    }
    u32::from_str_radix(t, 16).ok()
}

/// Parses a kernel cpu list (`0-3,8,10-11`). Returns `None` for malformed input or when it would expand
/// to more than [`MAX_CPU_LIST`] entries. The result is sorted and de-duplicated.
pub(crate) fn parse_cpu_list(text: &str) -> Option<Vec<u32>> {
    let mut out: Vec<u32> = Vec::new();
    let t = text.trim();
    if t.is_empty() {
        return Some(out);
    }
    for part in t.split(',') {
        let part = part.trim();
        let (a, b) = match part.split_once('-') {
            Some((a, b)) => (a.trim().parse::<u32>().ok()?, b.trim().parse::<u32>().ok()?),
            None => {
                let v = part.parse::<u32>().ok()?;
                (v, v)
            }
        };
        if b < a || (b - a) as usize >= MAX_CPU_LIST || out.len() + (b - a) as usize + 1 > MAX_CPU_LIST {
            return None;
        }
        out.extend(a..=b);
    }
    out.sort_unstable();
    out.dedup();
    Some(out)
}

/// Formats a sorted cpu list back into `0-3,8` form.
pub(crate) fn format_cpu_list(cpus: &[u32]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < cpus.len() {
        let start = cpus[i];
        let mut end = start;
        while i + 1 < cpus.len() && cpus[i + 1] == end.saturating_add(1) {
            i += 1;
            end = cpus[i];
        }
        parts.push(if start == end { start.to_string() } else { format!("{start}-{end}") });
        i += 1;
    }
    parts.join(",")
}

/// Parses a size such as `32K`, `1024K`, `32M`, `4G` (powers of 1024) into bytes.
pub(crate) fn parse_size_suffix(text: &str) -> Option<u64> {
    let t = text.trim();
    let (num, mult) = match t.chars().last()? {
        'K' | 'k' => (&t[..t.len() - 1], 1024_u64),
        'M' | 'm' => (&t[..t.len() - 1], 1024 * 1024),
        'G' | 'g' => (&t[..t.len() - 1], 1024 * 1024 * 1024),
        c if c.is_ascii_digit() => (t, 1),
        _ => return None,
    };
    num.trim().parse::<u64>().ok()?.checked_mul(mult)
}

/// Maps a command that produced no stdout usable by the caller to the right [`Missing`].
pub(crate) fn classify_failure(program: &str, out: &CommandOutput) -> Missing {
    if out.timed_out {
        return Missing::error(format!("{program} timed out"));
    }
    if out.cancelled {
        return Missing::error(format!("{program} cancelled"));
    }
    let err = out.stderr_lossy();
    let lower = err.to_ascii_lowercase();
    let first = err
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .take(MAX_ERROR_TEXT)
        .collect::<String>();
    if lower.contains("permission denied")
        || lower.contains("operation not permitted")
        || lower.contains("not authorized")
    {
        return Missing::permission_denied(format!("{program}: {first}"));
    }
    let code = out.exit.code.map_or_else(|| "killed by signal".to_string(), |c| format!("exit {c}"));
    Missing::error(format!("{program} failed ({code}): {first}"))
}

/// Runs `program args...` with a timeout and the cancel token. `Err` carries why there is no output
/// (absent tool, timeout, cancellation). A non-zero exit is **not** an error here: the caller inspects it.
pub(crate) fn run_tool(
    runner: &dyn CommandRunner,
    cancel: &CancelToken,
    program: &str,
    args: &[&str],
) -> Result<CommandOutput, Missing> {
    let spec = CommandSpec::new(program, args.iter().copied())
        .timeout(TOOL_TIMEOUT)
        .output_cap(2 * 1024 * 1024)
        .with_cancel(cancel.child());
    let out = runner.run(&spec)?;
    if out.timed_out || out.cancelled || out.output_incomplete {
        return Err(classify_failure(program, &out));
    }
    Ok(out)
}

/// Runs a tool and returns stdout only on success (exit 0).
pub(crate) fn run_stdout(
    runner: &dyn CommandRunner,
    cancel: &CancelToken,
    program: &str,
    args: &[&str],
) -> Reading<String> {
    match run_tool(runner, cancel, program, args) {
        Ok(out) if out.success() => Reading::Value(out.stdout_lossy()),
        Ok(out) => Reading::Unavailable(classify_failure(program, &out)),
        Err(m) => Reading::Unavailable(m),
    }
}

/// Splits `key = value` / `key: value` lines (first separator wins). Keys are trimmed, values are trimmed.
pub(crate) fn split_kv(line: &str, sep: char) -> Option<(&str, &str)> {
    let (k, v) = line.split_once(sep)?;
    Some((k.trim(), v.trim()))
}

/// Truncates untrusted text to a sane length for storage.
/// Longest error line kept in a `Missing` detail: a guard against a pathological line, far above any display
/// length, because a cut shorter than what is shown leaves the prefix of an identifier that straddles it.
const MAX_ERROR_TEXT: usize = 4096;

pub(crate) fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max { text.to_string() } else { text.chars().take(max).collect() }
}

/// Reads an `Option`-like value into a `Reading` with `NotPresent`.
pub(crate) fn some_or_absent<T>(v: Option<T>, detail: &str) -> Reading<T> {
    match v {
        Some(v) => Reading::Value(v),
        None => Reading::missing_with(Unavailable::NotPresent, detail),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn cpu_lists() {
        assert_eq!(parse_cpu_list("0-3,8,10-11"), Some(vec![0, 1, 2, 3, 8, 10, 11]));
        assert_eq!(parse_cpu_list(""), Some(vec![]));
        assert_eq!(parse_cpu_list("3-1"), None);
        assert_eq!(parse_cpu_list("0-4294967295"), None);
        assert_eq!(parse_cpu_list("a"), None);
        assert_eq!(format_cpu_list(&[0, 1, 2, 3, 8, 10, 11]), "0-3,8,10-11");
    }

    #[test]
    fn hex_and_sizes() {
        assert_eq!(parse_hex("0x10de"), Some(0x10de));
        assert_eq!(parse_hex("10DE\n"), Some(0x10de));
        assert_eq!(parse_hex("0x"), None);
        assert_eq!(parse_hex("123456789"), None);
        assert_eq!(parse_size_suffix("512K"), Some(524_288));
        assert_eq!(parse_size_suffix("32M"), Some(33_554_432));
        assert_eq!(parse_size_suffix("zz"), None);
        assert_eq!(parse_size_suffix("99999999999999999999G"), None);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]
        #[test]
        fn cpu_list_never_panics(s in ".{0,40}") {
            let _ = parse_cpu_list(&s);
        }
        #[test]
        fn cpu_list_roundtrip(mut v in proptest::collection::vec(0u32..512, 0..40)) {
            v.sort_unstable();
            v.dedup();
            prop_assert_eq!(parse_cpu_list(&format_cpu_list(&v)), Some(v));
        }
    }
}
