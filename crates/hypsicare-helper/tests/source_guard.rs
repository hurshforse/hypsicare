//! Source guard: command construction must never involve a shell, `PATH` lookups or `-c`.
#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::PathBuf;

fn sources() -> Vec<(String, String)> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut out = Vec::new();
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "rs") {
            out.push((p.file_name().unwrap().to_string_lossy().into_owned(), fs::read_to_string(&p).unwrap()));
        }
    }
    assert!(out.len() >= 10);
    out
}

fn code_lines(text: &str) -> Vec<&str> {
    text.lines().filter(|l| !l.trim_start().starts_with("//")).collect()
}

#[test]
fn no_shell_in_any_source() {
    for (name, text) in sources() {
        for l in code_lines(&text) {
            for bad in [
                "\"sh\"",
                "\"bash\"",
                "\"dash\"",
                "\"zsh\"",
                "\"-c\"",
                "/bin/sh",
                "/bin/bash",
                "sh -c",
                "\"-lc\"",
                "\"cmd\"",
                "\"/bin/",
                "\"which\"",
            ] {
                assert!(!l.contains(bad), "{name}: forbidden pattern {bad:?} in {l:?}");
            }
        }
    }
}

#[test]
fn path_is_never_read_and_only_one_command_is_spawned() {
    let mut spawn_sites = 0;
    for (name, text) in sources() {
        for l in code_lines(&text) {
            assert!(!l.contains("var(\"PATH\")") && !l.contains("var_os(\"PATH\")"), "{name}: reads PATH: {l:?}");
            assert!(
                !l.contains("env::vars") && !l.contains("env::var_os(") || name == "main.rs",
                "{name}: reads the environment: {l:?}"
            );
            assert!(
                !l.contains("fs::write")
                    && !l.contains("File::create")
                    && !l.contains("OpenOptions")
                    && !l.contains("remove_file"),
                "{name}: writes files: {l:?}"
            );
            assert!(!l.contains("std::io::stdin") && !l.contains("io::stdin"), "{name}: reads stdin: {l:?}");
            if l.contains("Command::new") {
                spawn_sites += 1;
                assert_eq!(name, "exec.rs");
                assert!(l.contains("Command::new(&plan.program)"), "{l:?}");
            }
        }
    }
    assert_eq!(spawn_sites, 1);
    let exec = fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/exec.rs")).unwrap();
    assert!(exec.contains(".env_clear()"));
    assert!(exec.contains("Stdio::null()"));
}

#[test]
fn no_unsafe_and_no_unwrap_in_library_code() {
    for (name, text) in sources() {
        let prod = text.split("#[cfg(test)]").next().unwrap();
        for l in code_lines(prod) {
            assert!(!l.contains("unsafe "), "{name}: {l:?}");
            assert!(!l.contains(".unwrap()"), "{name}: {l:?}");
        }
    }
}
