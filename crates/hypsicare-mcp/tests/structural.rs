//! Structural guarantees of `docs/ARCHITECTURE.md` section 7: the MCP server has no shell, no file read by
//! path, no service control and no test start.
//!
//! `hypsicare-core` is a dependency and it *does* contain `RealCommandRunner` (spawns programs) and `SysRoot`
//! (reads arbitrary paths), and cargo features cannot hide them (features are unified across the workspace, so
//! `cargo build --workspace` would build the MCP crate with whatever the GUI enables). The guarantee is
//! therefore enforced here, by looking at the crate's manifest and sources.

use std::path::{Path, PathBuf};

/// Crates that can control the system, start tests or spawn privileged work. `hypsicare-mcp` must not
/// depend on any of them.
const FORBIDDEN_DEPENDENCIES: [&str; 10] = [
    "hypsicare-engines",
    "hypsicare-gpu",
    "hypsicare-sysmgmt",
    "hypsicare-helper",
    "hypsicare-recorder",
    "hypsicare-collect",
    "hypsicare-health",
    "hypsicare-net",
    "hypsicare-inventory",
    "hypsicare-app",
];

/// Symbols whose mere mention in the MCP crate's sources means a shell, a process spawn or a by-path read.
const FORBIDDEN_SYMBOLS: [&str; 8] = [
    "RealCommandRunner",
    "CommandRunner",
    "SysRoot",
    "std::process",
    "Command::new",
    "hypsicare_core::command",
    "hypsicare_core::sysroot",
    "libc::system",
];

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read src dir").flatten() {
        let p = entry.path();
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|e| e == "rs") {
            out.push(p);
        }
    }
}

/// The real package names of the normal, build and target-specific dependencies of a manifest text, whatever
/// the spelling: `a = "1"`, `a.workspace = true`, `[dependencies.a]`, `x = { package = "a" }`, `[target.*.dependencies]`.
fn normal_dependency_packages(manifest: &str) -> Vec<String> {
    fn from_table(tbl: &toml::Table, out: &mut Vec<String>) {
        for (key, spec) in tbl {
            let real = spec.get("package").and_then(toml::Value::as_str).unwrap_or(key);
            out.push(real.to_string());
        }
    }
    let doc: toml::Table = manifest.parse().expect("parse manifest");
    let mut out = Vec::new();
    for kind in ["dependencies", "build-dependencies"] {
        if let Some(t) = doc.get(kind).and_then(toml::Value::as_table) {
            from_table(t, &mut out);
        }
    }
    if let Some(targets) = doc.get("target").and_then(toml::Value::as_table) {
        for cfg in targets.values() {
            for kind in ["dependencies", "build-dependencies"] {
                if let Some(t) = cfg.get(kind).and_then(toml::Value::as_table) {
                    from_table(t, &mut out);
                }
            }
        }
    }
    out
}

#[test]
fn manifest_has_no_service_control_or_test_dependencies() {
    let manifest = std::fs::read_to_string(crate_dir().join("Cargo.toml")).expect("read Cargo.toml");
    let deps = normal_dependency_packages(&manifest);
    assert!(deps.iter().any(|d| d == "hypsicare-store"), "scanner sanity: {deps:?}");
    for dep in FORBIDDEN_DEPENDENCIES {
        assert!(!deps.iter().any(|d| d == dep), "hypsicare-mcp must not depend on {dep}");
    }
}

#[test]
fn the_manifest_scan_sees_renames_tables_and_target_sections() {
    let sample = r#"
[dependencies]
fine = "1"
renamed = { package = "hypsicare-engines", version = "1" }
dotted.workspace = true
[dependencies.hypsicare-gpu]
path = "../gpu"
[target.'cfg(unix)'.dependencies]
hypsicare-sysmgmt = { path = "x" }
[dev-dependencies]
hypsicare-helper = { path = "y" }
"#;
    let deps = normal_dependency_packages(sample);
    for want in ["fine", "hypsicare-engines", "dotted", "hypsicare-gpu", "hypsicare-sysmgmt"] {
        assert!(deps.iter().any(|d| d == want), "{want} missing from {deps:?}");
    }
    assert!(!deps.iter().any(|d| d == "hypsicare-helper"), "dev-dependencies are not normal dependencies");
}

#[test]
fn sources_never_name_process_spawning_or_by_path_reading_symbols() {
    let mut files = Vec::new();
    rust_files(&crate_dir().join("src"), &mut files);
    assert!(!files.is_empty(), "no sources found: the scan would pass vacuously");
    for f in files {
        let text = std::fs::read_to_string(&f).expect("read source");
        for (n, line) in text.lines().enumerate() {
            let code = line.trim_start();
            if code.starts_with("//") {
                continue; // documentation may explain what is forbidden
            }
            for sym in FORBIDDEN_SYMBOLS {
                assert!(!code.contains(sym), "{}:{}: forbidden symbol `{sym}`: {line}", f.display(), n + 1);
            }
        }
    }
}

#[test]
fn the_scan_would_catch_a_violation() {
    // Guard against a silently broken scanner: the forbidden list must flag a sample violation.
    let sample = "let out = std::process::Command::new(\"sh\");";
    assert!(FORBIDDEN_SYMBOLS.iter().any(|s| sample.contains(s)));
}

// ---------------------------------------------------------------------------------------------------------
// Dependency graph (from Cargo.lock) and source guards added with the implementation.
// ---------------------------------------------------------------------------------------------------------

/// Normal (non-dev) package names listed in a workspace crate's manifest.
fn manifest_dependencies(krate: &str) -> Vec<String> {
    let path = crate_dir().join("..").join(krate).join("Cargo.toml");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    normal_dependency_packages(&text)
}

/// Packages `hypsicare-mcp` depends on, transitively, for a normal build: workspace crates through their
/// manifests (so that dev-dependencies, which `Cargo.lock` mixes in, are not counted), everything else
/// through the dependency lists of `Cargo.lock` (registry crates have no dev-dependencies there).
fn dependency_closure() -> std::collections::BTreeSet<String> {
    let lock_path = crate_dir().join("../../Cargo.lock");
    let text = std::fs::read_to_string(&lock_path).expect("read Cargo.lock");
    let lock = toml_lite::parse(&text);
    let mut seen = std::collections::BTreeSet::new();
    let mut todo = vec!["hypsicare-mcp".to_string()];
    while let Some(name) = todo.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        if name.starts_with("hypsicare-") {
            todo.extend(manifest_dependencies(&name));
        } else {
            todo.extend(lock.deps.get(&name).into_iter().flatten().cloned());
        }
    }
    seen
}

/// A tiny reader for the `[[package]]` tables of `Cargo.lock` (name + dependency names), enough for a
/// reachability check without a TOML dependency. Dependencies are written `name` or `name version`.
mod toml_lite {
    use std::collections::BTreeMap;

    pub(crate) struct Lock {
        pub(crate) deps: BTreeMap<String, Vec<String>>,
    }

    pub(crate) fn parse(text: &str) -> Lock {
        let mut deps: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut name = String::new();
        let mut in_deps = false;
        for line in text.lines() {
            let l = line.trim();
            if l == "[[package]]" {
                in_deps = false;
                name.clear();
            } else if let Some(n) = l.strip_prefix("name = ") {
                name = n.trim_matches('"').to_string();
                deps.entry(name.clone()).or_default();
            } else if l.starts_with("dependencies = [") {
                in_deps = true;
            } else if in_deps && l == "]" {
                in_deps = false;
            } else if in_deps {
                let d = l.trim_matches(|c| c == '"' || c == ',');
                let dep_name = d.split(' ').next().unwrap_or("").to_string();
                if !dep_name.is_empty() {
                    deps.entry(name.clone()).or_default().push(dep_name);
                }
            }
        }
        Lock { deps }
    }
}

#[test]
fn the_resolved_dependency_graph_excludes_control_crates_and_async_runtimes() {
    let closure = dependency_closure();
    assert!(
        closure.contains("hypsicare-analyze") && closure.contains("hypsicare-store"),
        "scanner sanity: {closure:?}"
    );
    for forbidden in FORBIDDEN_DEPENDENCIES {
        assert!(!closure.contains(forbidden), "hypsicare-mcp transitively depends on {forbidden}");
    }
    for heavy in ["tokio", "hyper", "axum", "reqwest", "ureq", "rmcp", "wgpu", "eframe", "egui"] {
        assert!(!closure.contains(heavy), "unexpected heavy dependency {heavy}");
    }
}

fn source_lines(f: impl Fn(&Path) -> bool) -> Vec<(PathBuf, usize, String)> {
    let mut files = Vec::new();
    rust_files(&crate_dir().join("src"), &mut files);
    let mut out = Vec::new();
    for file in files.into_iter().filter(|p| f(p)) {
        let text = std::fs::read_to_string(&file).expect("read source");
        let test_start = text.find("#[cfg(test)]").unwrap_or(text.len());
        for (n, line) in text[..test_start].lines().enumerate() {
            if !line.trim_start().starts_with("//") {
                out.push((file.clone(), n + 1, line.to_string()));
            }
        }
    }
    out
}

/// `true` if the line uses `fs` as a path segment or imports it, in any spelling (`std::fs`, `use std::{fs}`,
/// `use std::{io, fs as f}`, `fs::write`, a multi-line import's `fs,` line).
fn mentions_fs_module(line: &str) -> bool {
    let b = line.as_bytes();
    let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut i = 0;
    while let Some(off) = line[i..].find("fs") {
        let s = i + off;
        let e = s + 2;
        let before_ok = s == 0 || !ident(b[s - 1]);
        let after_ok = e >= b.len() || !ident(b[e]);
        if before_ok && after_ok {
            let rest = line[e..].trim_start();
            let prev = line[..s].trim_end();
            // `fs::...`, `{fs}`/`fs,`/`fs as x` inside a `use`, or `use ...::fs;`
            if rest.starts_with("::")
                || ((prev.ends_with('{') || prev.ends_with(',') || prev.ends_with("::") || prev.is_empty())
                    && (rest.starts_with([',', '}', ';']) || rest.starts_with("as ") || rest.is_empty()))
            {
                return true;
            }
        }
        i = e;
    }
    false
}

#[test]
fn the_fs_scan_catches_every_spelling() {
    for bad in [
        "use std::fs;",
        "use std::{fs};",
        "use std::{io, fs as f};",
        "use std::{io::Read, fs::File};",
        "    fs,",
        "    fs::write(p, b);",
        "let x = fs::read_to_string(p);",
    ] {
        assert!(mentions_fs_module(bad), "{bad}");
    }
    for fine in ["let offsets = 3;", "fn refs() {}", "let fsync = 1;", "// prose"] {
        assert!(!mentions_fs_module(fine), "{fine}");
    }
}

#[test]
fn file_access_is_confined_to_the_modules_that_own_a_known_file() {
    const FS_SYMBOLS: [&str; 9] = [
        "std::fs",
        "File::open",
        "File::create",
        "OpenOptions",
        "read_dir",
        "fs::read",
        "remove_file",
        "fs::rename",
        "create_dir",
    ];
    // grants.rs: sharing.json; audit.rs: mcp-audit.jsonl; token.rs: the HTTP token. Nothing else touches a path.
    const OWNERS: [&str; 3] = ["grants.rs", "audit.rs", "token.rs"];
    for (file, n, line) in source_lines(|_| true) {
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        for sym in FS_SYMBOLS {
            if line.contains(sym) {
                assert!(
                    OWNERS.contains(&name.as_str()),
                    "{}:{n}: `{sym}` outside the file-owning modules: {line}",
                    file.display()
                );
            }
        }
        assert!(
            OWNERS.contains(&name.as_str()) || !mentions_fs_module(&line),
            "{}:{n}: the `fs` module outside the file-owning modules: {line}",
            file.display()
        );
        // The owners never use a literal path: every path comes from `Paths` or the caller.
        if OWNERS.contains(&name.as_str()) {
            assert!(
                !line.contains("Path::new(\"") && !line.contains("PathBuf::from(\""),
                "{}:{n}: literal path: {line}",
                file.display()
            );
            assert!(!line.contains("\"/"), "{}:{n}: absolute path literal: {line}", file.display());
        }
    }
}

#[test]
fn the_server_never_spawns_connects_out_or_mutates_the_store() {
    const FORBIDDEN: [&str; 17] = [
        "Command",
        "spawn_process",
        "TcpStream::connect",
        "UdpSocket",
        "UnixStream",
        "UnixListener",
        "libc::",
        "execv",
        "fork(",
        "create_session",
        "reopen_session",
        "SessionWriter",
        "delete_session",
        "retention_sweep",
        ".pin(",
        ".unpin(",
        "set_pinned",
    ];
    for (file, n, line) in source_lines(|_| true) {
        for sym in FORBIDDEN {
            assert!(!line.contains(sym), "{}:{n}: forbidden `{sym}`: {line}", file.display());
        }
    }
}

#[test]
fn only_the_stdio_binary_and_the_http_listener_touch_the_network_or_standard_streams() {
    for (file, n, line) in source_lines(|_| true) {
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        if line.contains("TcpListener") {
            assert_eq!(name, "http.rs", "{}:{n}: listener outside http.rs", file.display());
        }
        let line_no_err = line.replace("eprintln!", "");
        if line_no_err.contains("std::io::stdout")
            || line_no_err.contains("std::io::stdin")
            || line_no_err.contains("println!")
        {
            assert!(
                name == "main.rs" || line.contains("writeln!"),
                "{}:{n}: direct stdout use: {line}",
                file.display()
            );
        }
    }
}
