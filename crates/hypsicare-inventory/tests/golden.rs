//! Serde stability: the JSON of each fixture machine is pinned in `tests/golden/<machine>.json`.
//!
//! A deliberate schema change regenerates them: `HYPSICARE_UPDATE_GOLDEN=1 cargo test -p hypsicare-inventory
//! --test golden`, followed by reviewing the diff and bumping `SCHEMA_VERSION` if a field was removed or
//! changed meaning.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{MACHINES, snapshot};
use hypsicare_inventory::InventorySnapshot;
use std::path::Path;

fn golden_path(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden").join(format!("{name}.json"))
}

#[test]
fn golden_json_is_stable() {
    for name in MACHINES {
        let snap = snapshot(name);
        let json = format!("{}\n", snap.to_json_pretty().unwrap());
        let path = golden_path(name);
        if std::env::var_os("HYPSICARE_UPDATE_GOLDEN").is_some() {
            std::fs::write(&path, &json).unwrap();
            continue;
        }
        let expected = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{}: {e} (set HYPSICARE_UPDATE_GOLDEN=1)", path.display()));
        assert!(expected == json, "snapshot of {name} drifted from {}: regenerate deliberately", path.display());
    }
}

#[test]
fn golden_files_decode_and_roundtrip() {
    for name in MACHINES {
        let text = std::fs::read_to_string(golden_path(name)).unwrap();
        let decoded = InventorySnapshot::from_json_str(&text).unwrap();
        assert_eq!(decoded, snapshot(name), "{name}");
        let again = InventorySnapshot::from_json_str(&decoded.to_json_pretty().unwrap()).unwrap();
        assert_eq!(again, decoded);
    }
}

/// Replaces every `Unavailable { kind: Error }` with a marker: those are the only differences tolerated
/// between raw runs (a lost `openat2` read, see `common::stable`); everything else must be identical.
fn mask_read_errors(v: &mut serde_json::Value) {
    use serde_json::Value;
    match v {
        Value::Object(o) => {
            let is_error = o.len() == 1
                && o.get("Unavailable").and_then(|u| u.get("kind")).and_then(Value::as_str) == Some("Error");
            if is_error {
                *v = Value::String("<read error>".to_string());
            } else {
                o.values_mut().for_each(mask_read_errors);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(mask_read_errors),
        _ => {}
    }
}

#[test]
fn collection_is_deterministic() {
    // Deliberately not wrapped in `stable()`: unordered iteration or a racy read must show up here.
    for name in MACHINES {
        let raw = |_: usize| {
            let mut s = common::collector_over(&common::fixture(name), name)
                .snapshot_at(common::TS, &hypsicare_core::CancelToken::new())
                .unwrap();
            s.host.arch = "x86_64".to_string();
            let mut v = serde_json::to_value(&s).unwrap();
            mask_read_errors(&mut v);
            v
        };
        let first = raw(0);
        for i in 1..8 {
            assert_eq!(raw(i), first, "{name}: run {i} differs");
        }
    }
}
