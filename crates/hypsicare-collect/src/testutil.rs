//! Fixture helpers for unit tests (compiled only for tests).

use hypsicare_core::SysRoot;
use std::path::{Path, PathBuf};

/// A temporary directory that stands in for `/`.
pub(crate) struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    /// An empty tree.
    pub(crate) fn empty() -> Self {
        Self { dir: tempfile::tempdir().expect("tempdir") }
    }

    /// A copy of `tests/fixtures/<name>` (symlinks preserved) that tests may modify freely.
    pub(crate) fn from_fixture(name: &str) -> Self {
        let f = Self::empty();
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name);
        copy_tree(&src, f.dir.path());
        f
    }

    pub(crate) fn root(&self) -> SysRoot {
        SysRoot::new(self.dir.path())
    }

    fn real(&self, logical: &str) -> PathBuf {
        self.root().path(logical)
    }

    /// Writes (creating parents) a file.
    pub(crate) fn put(&self, logical: &str, text: &str) {
        let p = self.real(logical);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, text).expect("write");
    }

    /// Removes a file.
    pub(crate) fn remove(&self, logical: &str) {
        std::fs::remove_file(self.real(logical)).expect("remove");
    }

    /// Creates a symlink `logical -> target` (target is stored verbatim).
    pub(crate) fn symlink(&self, logical: &str, target: &str) {
        let p = self.real(logical);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::os::unix::fs::symlink(target, p).expect("symlink");
    }
}

fn copy_tree(src: &Path, dst: &Path) {
    for entry in std::fs::read_dir(src).expect("read_dir") {
        let entry = entry.expect("entry");
        let to = dst.join(entry.file_name());
        let ty = entry.file_type().expect("type");
        if ty.is_symlink() {
            let target = std::fs::read_link(entry.path()).expect("readlink");
            std::os::unix::fs::symlink(target, &to).expect("symlink");
        } else if ty.is_dir() {
            std::fs::create_dir_all(&to).expect("mkdir");
            copy_tree(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), &to).expect("copy");
        }
    }
}

/// A real child process that waits until it is told to end.
pub(crate) struct Child {
    process: std::process::Child,
    answers: std::io::BufReader<std::process::ChildStdout>,
}

impl Child {
    /// A shell that runs the lines it is given and does nothing in between.
    pub(crate) fn sleeping() -> Self {
        use std::process::{Command, Stdio};
        let mut process = Command::new("/bin/sh")
            .args(["-c", "while read -r line; do eval \"$line\"; echo done; done"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start a shell");
        let answers = std::io::BufReader::new(process.stdout.take().expect("piped"));
        let mut child = Self { process, answers };
        child.run(":"); // it is running the loop now, not still starting
        child
    }

    pub(crate) fn pid(&self) -> u32 {
        self.process.id()
    }

    /// Lets the shell run one line (for example `exec 7</dev/null`) and waits for it.
    pub(crate) fn run(&mut self, line: &str) {
        use std::io::{BufRead, Write};
        let input = self.process.stdin.as_mut().expect("piped");
        writeln!(input, "{line}").expect("write");
        let mut answer = String::new();
        self.answers.read_line(&mut answer).expect("read");
        assert_eq!(answer, "done\n");
    }

    pub(crate) fn signal(&self, name: &str) {
        let kill = std::process::Command::new("/bin/sh")
            .args(["-c", &format!("kill -{name} {}", self.pid())])
            .status()
            .expect("kill");
        assert!(kill.success());
    }

    /// Ends the process and waits until its pid is free.
    pub(crate) fn end(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        self.end();
    }
}
