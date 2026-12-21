//! Every special character the UI strings use must exist in the bundled fonts. egui's harness panics on a
//! missing glyph (a real window would draw a box), so this fails loudly instead of shipping tofu.

use egui_kittest::Harness;
use std::path::Path;

/// Characters known to exist in the bundled proportional font.
const ALLOWED: &[char] =
    &['\u{b7}', '\u{b0}', '\u{2014}', '\u{2013}', '\u{2026}', '\u{2212}', '\u{d7}', '\u{2264}', '\u{2265}', '\u{2022}'];

#[test]
fn allowed_characters_render() {
    let text: String = ALLOWED.iter().flat_map(|c| ['x', *c]).collect();
    let mut h = Harness::builder().with_size(egui::vec2(400.0, 100.0)).build_ui(move |ui| {
        ui.label(text.clone());
    });
    h.run();
}

fn rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).expect("read_dir").flatten() {
        let p = e.path();
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

#[test]
fn source_strings_use_only_allowed_special_characters() {
    let mut files = Vec::new();
    rust_files(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
    assert!(files.len() > 30);
    let mut bad = Vec::new();
    for f in files {
        let src = std::fs::read_to_string(&f).expect("read");
        for (n, line) in src.lines().enumerate() {
            // Comments, and the ranges of characters that are filtered out of untrusted text.
            if line.trim_start().starts_with("//") || line.contains("..=") {
                continue;
            }
            // Literal non-ASCII characters.
            for c in line.chars().filter(|c| !c.is_ascii()) {
                if !ALLOWED.contains(&c) {
                    bad.push(format!("{}:{}: {c:?}", f.display(), n + 1));
                }
            }
            // `\u{..}` escapes.
            let mut rest = line;
            while let Some(i) = rest.find("\\u{") {
                let tail = &rest[i + 3..];
                let code = tail.find('}').and_then(|j| u32::from_str_radix(&tail[..j], 16).ok());
                // Controls and ASCII are test inputs, not display text.
                if let Some(cp) = code
                    && cp > 0x7f
                    && char::from_u32(cp).is_some_and(|c| !ALLOWED.contains(&c))
                    && !(0x1f600..=0x1f64f).contains(&cp)
                    && cp != 0x202e
                {
                    bad.push(format!("{}:{}: \\u{{{:x}}}", f.display(), n + 1, cp));
                }
                rest = &rest[i + 3..];
            }
        }
    }
    assert!(bad.is_empty(), "characters the bundled fonts cannot draw:\n{}", bad.join("\n"));
}
