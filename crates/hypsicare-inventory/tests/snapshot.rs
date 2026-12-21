//! Snapshot persistence: save / load / list under the snapshots directory, schema checks, store bridge.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::snapshot;
use hypsicare_core::{Opaque, Paths, Record};
use hypsicare_inventory::{InventorySnapshot, SCHEMA_ID, SnapshotError, list_snapshots, load_snapshot, save_snapshot};
use std::os::unix::fs::PermissionsExt;

#[test]
fn save_load_list_roundtrip() {
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::under(home.path());
    assert!(list_snapshots(&paths).unwrap().is_empty(), "missing directory is an empty list");

    let mut older = snapshot("amd-desktop-nvidia");
    older.taken_at.wall_ms -= 3_600_000;
    let newer = snapshot("intel-laptop-hybrid");
    let p_old = save_snapshot(&paths, &older).unwrap();
    let p_new = save_snapshot(&paths, &newer).unwrap();
    assert_ne!(p_old, p_new);
    assert!(p_new.starts_with(paths.snapshots_dir()));
    assert_eq!(p_new.file_name().unwrap().to_str().unwrap(), format!("{}.json", newer.id()));

    // Private files, no temp leftovers.
    assert_eq!(std::fs::metadata(&p_new).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::metadata(paths.snapshots_dir()).unwrap().permissions().mode() & 0o777, 0o700);
    let names: Vec<String> = std::fs::read_dir(paths.snapshots_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(names.iter().all(|n| !n.contains(".tmp")), "{names:?}");

    assert_eq!(load_snapshot(&p_old).unwrap(), older);
    assert_eq!(load_snapshot(&p_new).unwrap(), newer);

    let list = list_snapshots(&paths).unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].path, p_new, "newest first");
    let m = list[0].meta.as_ref().unwrap();
    assert_eq!((m.id.as_str(), m.taken_at, m.schema_version), (newer.id().as_str(), newer.taken_at, 1));

    // Saving the same snapshot again replaces the file (idempotent).
    assert_eq!(save_snapshot(&paths, &newer).unwrap(), p_new);
    assert_eq!(list_snapshots(&paths).unwrap().len(), 2);
}

#[test]
fn corrupt_and_foreign_files_are_reported_not_fatal() {
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::under(home.path());
    let good = save_snapshot(&paths, &snapshot("qemu-vm-minimal")).unwrap();
    let dir = paths.snapshots_dir();
    std::fs::write(dir.join("broken.json"), "{ not json").unwrap();
    std::fs::write(dir.join("future.json"), r#"{"schema_version": 99}"#).unwrap();
    std::fs::write(dir.join("notes.txt"), "ignored").unwrap();
    std::fs::write(dir.join(".hidden.json"), "{}").unwrap();
    std::fs::create_dir(dir.join("subdir.json")).unwrap();
    let list = list_snapshots(&paths).unwrap();
    assert_eq!(list.len(), 3, "{list:?}");
    assert_eq!(list[0].path, good);
    assert!(list[1].meta.as_ref().unwrap_err().contains("JSON"));
    assert!(list[2].meta.as_ref().unwrap_err().contains("newer"));
    assert!(matches!(load_snapshot(&dir.join("future.json")), Err(SnapshotError::Schema(_))));
    assert!(matches!(load_snapshot(&dir.join("broken.json")), Err(SnapshotError::Json(_))));
    assert!(matches!(load_snapshot(&dir.join("absent.json")), Err(SnapshotError::Io { .. })));
}

#[test]
fn opaque_bridge() {
    let snap = snapshot("amd-desktop-nvidia");
    let o = snap.to_opaque().unwrap();
    assert_eq!(o.schema, SCHEMA_ID);
    assert_eq!(InventorySnapshot::from_opaque(&o).unwrap(), snap);
    // Through the store's record type and its JSON encoding.
    let rec = Record::Inventory(o.clone());
    let text = serde_json::to_string(&rec).unwrap();
    let Record::Inventory(back) = serde_json::from_str::<Record>(&text).unwrap() else {
        panic!("not an inventory record")
    };
    assert_eq!(InventorySnapshot::from_opaque(&back).unwrap(), snap);
    // Foreign payloads and newer layouts are refused with a reason.
    assert!(matches!(
        InventorySnapshot::from_opaque(&Opaque::new("other/1", serde_json::json!({}))),
        Err(SnapshotError::Schema(_))
    ));
    let mut newer = o.clone();
    newer.json["schema_version"] = serde_json::json!(2);
    let e = InventorySnapshot::from_opaque(&newer).unwrap_err();
    assert!(e.to_string().contains("newer"), "{e}");
    let mut broken = o;
    broken.json["sections"] = serde_json::json!(5);
    assert!(matches!(InventorySnapshot::from_opaque(&broken), Err(SnapshotError::Json(_))));
}

#[test]
fn snapshot_id_is_sortable_and_deterministic() {
    let s = snapshot("amd-desktop-nvidia");
    assert_eq!(s.id(), s.id());
    assert!(s.id().starts_with("2025"), "{}", s.id());
    assert_eq!(s.id().len(), 25);
}
