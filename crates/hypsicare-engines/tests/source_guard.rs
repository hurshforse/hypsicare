//! Structural guard: the crate must not be able to write to a device or to existing files.
//! The only write path is the temporary-file test in `src/storage/write.rs`, which creates a brand
//! new file with `create_new`. Test modules (everything after `#[cfg(test)]`) are excluded because
//! they legitimately create fixtures.

use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).expect("read src dir").flatten() {
        let p = e.path();
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// Removes every item that is compiled only in unit tests: each `#[cfg(test)]` attribute together
/// with the item or statement it applies to (up to its `;`, or through its brace-matched block).
/// Unlike cutting the file at the first `#[cfg(test)]`, code after an early test-only helper is
/// still scanned.
fn production(src: &str) -> String {
    const ATTR: &str = "#[cfg(test)]";
    let b = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    while i < b.len() {
        if src[i..].starts_with(ATTR) {
            i = skip_item(b, i + ATTR.len());
        } else {
            let ch = src[i..].chars().next().expect("char boundary");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Index just after the item starting at `i`: through its `;` or its balanced `{ ... }`.
fn skip_item(b: &[u8], mut i: usize) -> usize {
    let mut depth = 0usize;
    while i < b.len() {
        match b[i] {
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
            }
            // Character literal such as '{' (a lifetime like 'a is shorter and has no closing quote here).
            b'\'' if i + 2 < b.len() && b[i + 2] == b'\'' => i += 2,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            b';' if depth == 0 => return i + 1,
            _ => {}
        }
        i += 1;
    }
    b.len()
}

fn needles() -> Vec<String> {
    // Built from pieces so this file does not contain the literal needles itself.
    let j = |a: &str, b: &str| format!("{a}{b}");
    vec![
        j("O_", "WRONLY"),
        j("O_", "RDWR"),
        j("OFlags::", "WRONLY"),
        j("OFlags::", "RDWR"),
        j("OFlags::", "CREATE"),
        j("OFlags::", "TRUNC"),
        j("OFlags::", "APPEND"),
        j(".write(", "true)"),
        j(".append(", "true)"),
        j(".truncate(", "true)"),
        j("File::", "create"),
        j("fs::", "write("),
        j("set_", "len"),
        j("falloc", "ate"),
        j("pwrite", ""),
        j("libc", "::"),
        j("open", "at"),
        j("io::", "write"),
        j("custom_", "flags"),
        j("File::", "options"),
        j("mk", "nod"),
        j("OpenOptions", "Ext"),
    ]
}

fn sources() -> Vec<(PathBuf, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    assert!(files.len() > 15, "source tree not found");
    files
        .into_iter()
        .map(|p| {
            let t = std::fs::read_to_string(&p).expect("read source");
            (p, t)
        })
        .collect()
}

#[test]
fn no_module_but_the_temp_file_test_can_open_anything_for_writing() {
    let write_rs = Path::new("storage").join("write.rs");
    for (path, text) in sources() {
        if path.ends_with(&write_rs) {
            continue;
        }
        let prod = production(&text);
        for n in needles() {
            assert!(!prod.contains(&n), "{} contains a write-capable construct `{n}`", path.display());
        }
        for forbidden in [".remove_file(", "OpenOptions::", "create_new(", "write_all_at(", "sync_all("] {
            assert!(!prod.contains(forbidden), "{} uses `{forbidden}` outside the temp-file test", path.display());
        }
    }
}

#[test]
fn the_temp_file_test_only_creates_new_files_and_never_names_a_device() {
    let (path, text) =
        sources().into_iter().find(|(p, _)| p.ends_with(Path::new("storage").join("write.rs"))).expect("write.rs");
    let prod = production(&text);
    let prod = prod.as_str();
    assert_eq!(prod.matches("OpenOptions::new()").count(), 1, "{}", path.display());
    assert!(prod.contains(".create_new(true)"));
    for banned in [".create(true)", ".truncate(", ".append(", "OFlags::", "libc", "set_len", "pwrite"] {
        assert!(!prod.contains(banned), "write.rs must not use `{banned}`");
    }
    // The only mention of a device path is the refusal list.
    for line in prod.lines().filter(|l| l.contains("\"/dev")) {
        assert!(
            line.contains("starts_with") && line.contains("/proc") && line.contains("/sys"),
            "unexpected /dev use: {line}"
        );
    }
    // The write target is derived from the chosen directory plus a generated name, never from a user file path.
    assert!(prod.contains("dir.join(format!(\".hypsicare-write-test-"));
}

#[test]
fn every_open_in_the_read_path_is_read_only() {
    let (_, text) =
        sources().into_iter().find(|(p, _)| p.ends_with(Path::new("storage").join("target.rs"))).expect("target.rs");
    let prod = production(&text);
    let prod = prod.as_str();
    assert!(prod.contains("OFlags::RDONLY"));
    assert!(prod.contains("OFlags::NONBLOCK"), "opening must never be able to block");
    let (stat_at, open_at) = (prod.find("rustix::fs::stat(path)"), prod.find("rustix::fs::open("));
    assert!(stat_at.is_some() && stat_at < open_at, "the file type must be checked (stat) before anything is opened");
    assert_eq!(
        prod.matches("rustix::fs::open(").count(),
        3,
        "all opens are visible here and use `base` (RDONLY) flags"
    );
    for line in prod.lines().filter(|l| l.contains("rustix::fs::open(")) {
        assert!(line.contains("base"), "open without the read-only base flags: {line}");
    }
    assert!(prod.contains("is_read_only"));
}

/// The guard itself must not be bypassable by an early `#[cfg(test)]` item.
#[test]
fn production_stripping_removes_only_test_items() {
    let n = needles()[0].clone();
    let src = format!(
        "fn a() {{}}\n#[cfg(test)]\nfn helper() {{ let s = \"}}\"; }}\nfn b() {{ let x = \"{n}\"; }}\n#[cfg(test)]\nmod tests {{ fn t() {{ let y = \"{n}\"; }} }}\n#[cfg(test)]\nuse std::io;\nfn c() {{}}\n"
    );
    let p = production(&src);
    assert!(p.contains("fn a()") && p.contains("fn b()") && p.contains("fn c()"), "{p}");
    assert!(!p.contains("helper") && !p.contains("fn t()") && !p.contains("std::io"), "{p}");
    // The needle in `b` (after the early test-only helper) is still seen; the one in `mod tests` is not.
    assert_eq!(p.matches(&n).count(), 1, "{p}");
}
