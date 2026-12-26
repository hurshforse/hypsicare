//! Small shared helpers: tolerant JSON field extraction into [`Reading`], device-name validation.

use hypsicare_core::{Missing, Reading};
use serde_json::Value;

/// `n` with the noun that fits it: `1 sector`, `2 sectors`.
pub(crate) fn counted(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Walks `path` through nested JSON objects. Returns `None` when any step is absent or not an object.
pub(crate) fn dig<'a>(v: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let mut cur = v;
    for key in path {
        cur = cur.as_object()?.get(*key)?;
    }
    if cur.is_null() { None } else { Some(cur) }
}

/// The reading for a field that the tool did not print at all.
pub(crate) fn absent(what: &str) -> Missing {
    Missing::unsupported(format!("not reported by the drive/tool: {what}"))
}

/// Converts a JSON scalar into an unsigned integer. Accepts integers, whole-number floats
/// (very large counters are printed as floats by some tools) and numeric strings (decimal or `0x` hex).
pub(crate) fn value_as_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                Some(u)
            } else if let Some(f) = n.as_f64() {
                // 2^64 as f64 is exactly representable; anything at or above it overflows u64.
                if f.is_finite() && (0.0..18_446_744_073_709_551_616.0).contains(&f) { Some(f as u64) } else { None }
            } else {
                None
            }
        }
        Value::String(s) => parse_u64_text(s),
        _ => None,
    }
}

/// Parses `123`, `  123 `, `0x1f` (no sign, no separators).
pub(crate) fn parse_u64_text(s: &str) -> Option<u64> {
    let t = s.trim();
    if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u64::from_str_radix(h, 16).ok()
    } else {
        t.parse::<u64>().ok()
    }
}

/// Converts a JSON scalar into a finite float. Accepts numbers and numeric strings.
pub(crate) fn value_as_f64(v: &Value) -> Option<f64> {
    let f = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    f.is_finite().then_some(f)
}

/// Unsigned integer at `path`, or the reason it is missing (absent: `Unsupported`; wrong type: `Error`).
pub(crate) fn u64_at(v: &Value, path: &[&str]) -> Reading<u64> {
    match dig(v, path) {
        None => Reading::Unavailable(absent(&path.join("."))),
        Some(x) => value_as_u64(x).map_or_else(
            || Reading::Unavailable(Missing::error(format!("{}: not an unsigned integer", path.join(".")))),
            Reading::Value,
        ),
    }
}

/// First of several alternative paths that exists (field renamed between tool versions).
pub(crate) fn u64_any(v: &Value, paths: &[&[&str]]) -> Reading<u64> {
    for p in paths {
        if dig(v, p).is_some() {
            return u64_at(v, p);
        }
    }
    Reading::Unavailable(absent(&paths.first().map(|p| p.join(".")).unwrap_or_default()))
}

/// Float at `path`.
pub(crate) fn f64_at(v: &Value, path: &[&str]) -> Reading<f64> {
    match dig(v, path) {
        None => Reading::Unavailable(absent(&path.join("."))),
        Some(x) => value_as_f64(x).map_or_else(
            || Reading::Unavailable(Missing::error(format!("{}: not a number", path.join(".")))),
            Reading::Value,
        ),
    }
}

/// Bool at `path`.
pub(crate) fn bool_at(v: &Value, path: &[&str]) -> Reading<bool> {
    match dig(v, path) {
        None => Reading::Unavailable(absent(&path.join("."))),
        Some(Value::Bool(b)) => Reading::Value(*b),
        Some(_) => Reading::Unavailable(Missing::error(format!("{}: not a boolean", path.join(".")))),
    }
}

/// Non-empty trimmed string at `path`, with control characters removed (tool output is untrusted text).
pub(crate) fn string_at(v: &Value, path: &[&str]) -> Reading<String> {
    match dig(v, path) {
        None => Reading::Unavailable(absent(&path.join("."))),
        Some(Value::String(s)) => {
            let t = clean_text(s);
            if t.is_empty() { Reading::Unavailable(absent(&path.join("."))) } else { Reading::Value(t) }
        }
        Some(Value::Number(n)) => Reading::Value(n.to_string()),
        Some(_) => Reading::Unavailable(Missing::error(format!("{}: not a string", path.join(".")))),
    }
}

/// Trims and strips control characters from untrusted text, and bounds its length.
pub(crate) fn clean_text(s: &str) -> String {
    let cleaned: String = s.chars().filter(|c| !c.is_control()).collect();
    let t = cleaned.trim();
    if t.chars().count() > 512 { t.chars().take(512).collect() } else { t.to_string() }
}

/// `true` when `name` is a plausible kernel block-device name: 1..=64 chars of `[A-Za-z0-9_.-]`,
/// not starting with `-` or `.`. This is the gate before a name is ever placed in an argv.
pub(crate) fn valid_device_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with(['-', '.'])
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}
