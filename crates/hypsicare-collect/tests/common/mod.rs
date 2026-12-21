//! Helpers shared by the integration tests: fixture trees copied into temp dirs.
#![allow(dead_code)]

use hypsicare_core::{Reading, Sample, SysRoot, Unavailable};
use std::path::{Path, PathBuf};

/// A writable copy of `tests/fixtures/<name>` (symlinks preserved), or an empty tree.
pub(crate) struct Tree {
    dir: tempfile::TempDir,
}

impl Tree {
    pub(crate) fn empty() -> Self {
        Self { dir: tempfile::tempdir().expect("tempdir") }
    }

    pub(crate) fn fixture(name: &str) -> Self {
        let t = Self::empty();
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name);
        copy_tree(&src, t.dir.path());
        t
    }

    pub(crate) fn root(&self) -> SysRoot {
        SysRoot::new(self.dir.path())
    }

    pub(crate) fn path(&self, logical: &str) -> PathBuf {
        self.root().path(logical)
    }

    pub(crate) fn put(&self, logical: &str, text: &str) {
        let p = self.path(logical);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, text).expect("write");
    }

    pub(crate) fn remove(&self, logical: &str) {
        std::fs::remove_file(self.path(logical)).expect("remove");
    }
}

fn copy_tree(src: &Path, dst: &Path) {
    for entry in std::fs::read_dir(src).expect("read_dir") {
        let entry = entry.expect("entry");
        let to = dst.join(entry.file_name());
        let ty = entry.file_type().expect("type");
        if ty.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(entry.path()).expect("readlink"), &to).expect("symlink");
        } else if ty.is_dir() {
            std::fs::create_dir_all(&to).expect("mkdir");
            copy_tree(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), &to).expect("copy");
        }
    }
}

pub(crate) fn val(s: &[Sample], id: &str) -> Reading<f64> {
    s.iter().find(|x| x.metric.0 == id).unwrap_or_else(|| panic!("no sample {id}")).value.clone()
}

pub(crate) fn kind(s: &[Sample], id: &str) -> Option<Unavailable> {
    val(s, id).missing_reason().map(|m| m.kind)
}
