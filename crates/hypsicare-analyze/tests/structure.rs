//! The dependency rules of ARCHITECTURE sections 2 and 7: `analyze` links only `core` and `store` (plus data
//! libraries). The read-only MCP server links this crate, so anything that can run commands or read system
//! paths must not come in through it.
#![allow(clippy::unwrap_used)]

use std::path::Path;

#[test]
fn the_library_depends_only_on_core_and_store_among_the_workspace_crates() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let deps: &str = manifest
        .split("[dependencies]")
        .nth(1)
        .and_then(|rest| rest.split("\n[").next())
        .expect("a [dependencies] section");
    let workspace_crates: Vec<&str> = deps
        .lines()
        .filter_map(|l| l.trim().split(['.', ' ', '=']).next())
        .filter(|n| n.starts_with("hypsicare-"))
        .collect();
    assert_eq!(workspace_crates, vec!["hypsicare-core", "hypsicare-store"], "{deps}");
}

#[test]
fn the_sources_never_run_commands_or_name_system_paths() {
    fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }
    let mut files = Vec::new();
    walk(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
    assert!(files.len() > 10);
    for f in files {
        let text = std::fs::read_to_string(&f).unwrap();
        for needle in ["std::process", "Command::", "RealCommandRunner", "SysRoot"] {
            assert!(!text.contains(needle), "{} mentions {needle}", f.display());
        }
    }
}
