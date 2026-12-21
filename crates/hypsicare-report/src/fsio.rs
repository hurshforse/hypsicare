//! Writing an export into a destination directory safely.
//!
//! * The destination must be a real directory (never a symlink) that belongs to the current user and that
//!   nobody else can write to. It must be empty, or hold a previous Hypsicare export (recognised by the
//!   marker file *and* by every entry in it being listed there), or the caller must have allowed a non-empty
//!   one.
//! * All content is staged in a private (`0700`) hidden directory *inside* the destination, so the final
//!   moves are same-filesystem renames. Staged files are already redacted: no unredacted temp file ever
//!   exists. Files are created `0600`, exclusively, without following symlinks; directories `0700`.
//! * Nothing in the destination changes until rendering has finished and was not cancelled. Then the files
//!   of a previous export are removed, the marker is written as `incomplete`, the files are renamed into
//!   place and the marker is rewritten as `complete`. A crash in between leaves a marker that says the export
//!   is incomplete.
//! * **The marker is untrusted input.** Anyone can hand the user a directory with a marker in it. It lists
//!   every file with its size and SHA-256 digest, and a listed file is deleted only if it is, at the moment
//!   of deletion, a regular file whose size and digest still match, reached through real directories only:
//!   the walk uses `openat` with `O_NOFOLLOW` from a descriptor of the destination, so a symlink anywhere on
//!   the way (or planted while we run) can neither redirect the deletion nor make it follow a link out of
//!   the destination. A symlink on the way stops the export, before anything is changed. A listed file that
//!   was edited, replaced or is not a regular file is left alone, and an export that needs its name fails
//!   rather than overwrite it.
//! * A path is only ever created if it is relative and made of plain components; an existing path that is a
//!   symlink where a directory is needed, or a file that does not belong to a previous export, stops the
//!   export before anything is changed.

use crate::error::{ReportError, Result};
use crate::model::{ExportFile, LayoutUsed};
use crate::parts::FileSink;
use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags, fstat, openat, statat, unlinkat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Name of the bookkeeping file that marks a directory as a Hypsicare export.
pub const MARKER_FILE: &str = ".hypsicare-export.json";
const MARKER_FORMAT: &str = "hypsicare-export";
/// Version 2 lists size and digest per file; version 1 (paths only) is not trusted and not recognised.
const MARKER_VERSION: u32 = 2;
const STAGING_PREFIX: &str = ".hypsicare-staging-";
const MAX_MARKER_BYTES: u64 = 4 * 1024 * 1024;

static STAGING_COUNTER: AtomicU64 = AtomicU64::new(0);

/// One file of an export as recorded in the marker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct MarkerFile {
    path: String,
    bytes: u64,
    /// Lower-case hex SHA-256 of the content.
    sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Marker {
    format: String,
    version: u32,
    complete: bool,
    layout: String,
    files: Vec<MarkerFile>,
}

/// A validated destination.
#[derive(Debug)]
pub(crate) struct Destination {
    path: PathBuf,
    previous: Option<Marker>,
    /// Owner of the destination directory; the staging directory must have the same owner.
    uid: u32,
}

fn ioerr(path: &Path, e: std::io::Error) -> ReportError {
    ReportError::io(path, e)
}

fn errno(path: &Path, e: Errno) -> ReportError {
    ioerr(path, e.into())
}

fn own_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// `true` for a relative path of plain components made of safe characters only.
pub(crate) fn is_safe_relative(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && path.split('/').all(|c| {
            !c.is_empty()
                && c != "."
                && c != ".."
                && c.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
        })
        && Path::new(path).components().all(|c| matches!(c, Component::Normal(_)))
}

// ------------------------------------------------------------------ SHA-256

const K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// Incremental SHA-256 (FIPS 180-4). The marker's digests only have to tell "the bytes we wrote" from
/// "something else" for an attacker who cannot choose the content of the user's own files, but a standard
/// digest costs nothing more than a made-up one and needs no new dependency.
struct Sha256 {
    state: [u32; 8],
    block: [u8; 64],
    filled: usize,
    len: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09_e667,
                0xbb67_ae85,
                0x3c6e_f372,
                0xa54f_f53a,
                0x510e_527f,
                0x9b05_688c,
                0x1f83_d9ab,
                0x5be0_cd19,
            ],
            block: [0; 64],
            filled: 0,
            len: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0_u32; 64];
        for (i, c) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (s, v) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *s = s.wrapping_add(v);
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.len = self.len.wrapping_add(data.len() as u64);
        while !data.is_empty() {
            let take = (64 - self.filled).min(data.len());
            self.block[self.filled..self.filled + take].copy_from_slice(&data[..take]);
            self.filled += take;
            data = &data[take..];
            if self.filled == 64 {
                let block = self.block;
                Self::compress(&mut self.state, &block);
                self.filled = 0;
            }
        }
    }

    fn finish_hex(mut self) -> String {
        let bits = self.len.wrapping_mul(8);
        self.update(&[0x80]);
        while self.filled != 56 {
            self.update(&[0]);
        }
        self.update(&bits.to_be_bytes());
        self.state.iter().map(|w| format!("{w:08x}")).collect()
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finish_hex()
}

// -------------------------------------------------------------- destination

/// Refuses a destination directory that another user owns or can write to.
fn check_owner_and_mode(path: &Path, md: &fs::Metadata) -> Result<()> {
    if md.uid() != own_uid() {
        return Err(ReportError::UnsafeDestination(format!(
            "{} belongs to another user; choose a directory of your own",
            path.display()
        )));
    }
    if md.mode() & 0o022 != 0 {
        return Err(ReportError::UnsafeDestination(format!(
            "{} can be written to by other users (mode {:o}); remove that permission (chmod go-w) or choose \
             another directory",
            path.display(),
            md.mode() & 0o777
        )));
    }
    Ok(())
}

/// Checks (and, for a missing directory, creates) the destination.
pub(crate) fn prepare(dest: &Path, allow_non_empty: bool) -> Result<Destination> {
    let md = match fs::symlink_metadata(dest) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            DirBuilder::new().recursive(true).mode(0o700).create(dest).map_err(|e| ioerr(dest, e))?;
            let md = fs::symlink_metadata(dest).map_err(|e| ioerr(dest, e))?;
            if !md.is_dir() {
                return Err(ReportError::UnsafeDestination("the destination was replaced while it was created".into()));
            }
            return Ok(Destination { path: dest.to_path_buf(), previous: None, uid: md.uid() });
        }
        Err(e) => return Err(ioerr(dest, e)),
        Ok(md) if md.file_type().is_symlink() => {
            return Err(ReportError::UnsafeDestination(format!("{} is a symbolic link", dest.display())));
        }
        Ok(md) if !md.is_dir() => {
            return Err(ReportError::UnsafeDestination(format!("{} is not a directory", dest.display())));
        }
        Ok(md) => md,
    };
    check_owner_and_mode(dest, &md)?;
    let me = own_uid();
    let mut leftovers = Vec::new();
    let mut names: BTreeSet<String> = BTreeSet::new();
    for entry in fs::read_dir(dest).map_err(|e| ioerr(dest, e))? {
        let entry = entry.map_err(|e| ioerr(dest, e))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // `DirEntry::metadata` does not follow a symlink.
        let ours = entry.metadata().is_ok_and(|m| m.is_dir() && m.uid() == me);
        if name.starts_with(STAGING_PREFIX) && ours {
            leftovers.push(entry.path());
        } else {
            names.insert(name);
        }
    }
    let previous = read_marker(dest)?;
    // Every entry that is not part of the previous export (as listed, not merely as claimed) is foreign.
    let listed: BTreeSet<&str> = previous
        .as_ref()
        .map(|m| m.files.iter().filter_map(|f| f.path.split('/').next()).collect())
        .unwrap_or_default();
    let foreign = names
        .iter()
        .filter(|n| !(previous.is_some() && n.as_str() == MARKER_FILE) && !listed.contains(n.as_str()))
        .count();
    if foreign > 0 && !allow_non_empty {
        return Err(ReportError::DestinationNotEmpty(dest.to_path_buf()));
    }
    for l in leftovers {
        // Staged files of an earlier run that died: ours, redacted, and useless.
        let _ = fs::remove_dir_all(&l);
    }
    Ok(Destination { path: dest.to_path_buf(), previous, uid: md.uid() })
}

fn read_marker(dest: &Path) -> Result<Option<Marker>> {
    let p = dest.join(MARKER_FILE);
    match fs::symlink_metadata(&p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ioerr(&p, e)),
        // A marker that is not a regular file of ours is not one we wrote.
        Ok(md) if !md.is_file() || md.uid() != own_uid() => return Ok(None),
        Ok(_) => {}
    }
    let mut f = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(&p).map_err(|e| ioerr(&p, e))?;
    let mut buf = Vec::new();
    (&mut f).take(MAX_MARKER_BYTES).read_to_end(&mut buf).map_err(|e| ioerr(&p, e))?;
    Ok(serde_json::from_slice::<Marker>(&buf).ok().filter(|m| m.format == MARKER_FORMAT && m.version == MARKER_VERSION))
}

/// What a listed file of a previous export turned out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Old {
    /// Not there (any more).
    Missing,
    /// A regular file with the recorded size and digest: ours, safe to remove.
    Ours,
    /// Something else is there (edited, replaced, not a regular file): not ours, left alone.
    Kept,
}

/// Looks at a listed file of a previous export without ever following a symlink, and removes it (and
/// the directories that became empty) when `delete` is set and the file is verified to be ours.
///
/// Every step is an `openat` with `O_NOFOLLOW` relative to the descriptor of the step before, starting at
/// `root`, so nothing outside the destination can be reached, whatever is planted meanwhile.
///
/// # Errors
/// [`ReportError::UnsafeDestination`] if a symbolic link is on the way.
fn examine_old(root: &OwnedFd, shown: &Path, entry: &MarkerFile, delete: bool) -> Result<Old> {
    let comps: Vec<&str> = entry.path.split('/').collect();
    let (name, dirs) = match comps.split_last() {
        Some(x) => x,
        None => return Ok(Old::Missing),
    };
    let unsafe_link = |at: &str| {
        ReportError::UnsafeDestination(format!(
            "{} is a symbolic link where the previous export put a directory or file; it was not followed and \
             nothing was changed",
            shown.join(at).display()
        ))
    };
    let mut chain: Vec<OwnedFd> = Vec::new();
    for (i, c) in dirs.iter().enumerate() {
        let parent = chain.last().unwrap_or(root);
        match openat(parent, *c, OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())
        {
            Ok(fd) => chain.push(fd),
            Err(Errno::NOENT) => return Ok(Old::Missing),
            Err(Errno::LOOP | Errno::NOTDIR) => {
                // A symlink (refuse) or a plain file where a directory was (not ours).
                return match statat(parent, *c, AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Symlink => {
                        Err(unsafe_link(&dirs[..=i].join("/")))
                    }
                    Ok(_) => Ok(Old::Kept),
                    Err(Errno::NOENT) => Ok(Old::Missing),
                    Err(e) => Err(errno(&shown.join(c), e)),
                };
            }
            Err(e) => return Err(errno(&shown.join(c), e)),
        }
    }
    let parent = chain.last().unwrap_or(root);
    let fd = match openat(
        parent,
        *name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(Old::Missing),
        Err(Errno::LOOP) => return Err(unsafe_link(&entry.path)),
        // A directory or device node that we cannot read as a file, or no permission: not ours.
        Err(Errno::ISDIR | Errno::NXIO | Errno::ACCESS | Errno::PERM) => return Ok(Old::Kept),
        Err(e) => return Err(errno(&shown.join(&entry.path), e)),
    };
    let st = fstat(&fd).map_err(|e| errno(&shown.join(&entry.path), e))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile || u64::try_from(st.st_size) != Ok(entry.bytes) {
        return Ok(Old::Kept);
    }
    let mut h = Sha256::new();
    let mut file = File::from(fd);
    let mut buf = vec![0_u8; 64 * 1024];
    let mut total = 0_u64;
    loop {
        let n = file.read(&mut buf).map_err(|e| ioerr(&shown.join(&entry.path), e))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > entry.bytes {
            return Ok(Old::Kept);
        }
        h.update(&buf[..n]);
    }
    if total != entry.bytes || h.finish_hex() != entry.sha256 {
        return Ok(Old::Kept);
    }
    if delete {
        match unlinkat(parent.as_fd(), *name, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(e) => return Err(errno(&shown.join(&entry.path), e)),
        }
        // Directories that became empty go too (a non-empty one stays and ends the walk).
        for k in (0..dirs.len()).rev() {
            let up = if k == 0 { root } else { &chain[k - 1] };
            if unlinkat(up.as_fd(), dirs[k], AtFlags::REMOVEDIR).is_err() {
                break;
            }
        }
    }
    Ok(Old::Ours)
}

fn open_root(path: &Path) -> Result<OwnedFd> {
    openat(CWD, path, OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty()).map_err(
        |e| match e {
            Errno::LOOP | Errno::NOTDIR => {
                ReportError::UnsafeDestination(format!("{} is not a plain directory", path.display()))
            }
            e => errno(path, e),
        },
    )
}

/// A private staging directory inside the destination.
#[derive(Debug)]
pub(crate) struct Staging {
    dest: Destination,
    dir: PathBuf,
    committed: bool,
    written: BTreeMap<String, MarkerFile>,
}

impl Destination {
    /// Creates the staging directory.
    pub(crate) fn stage(self) -> Result<Staging> {
        loop {
            let n = STAGING_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = self.path.join(format!("{STAGING_PREFIX}{}-{n}", std::process::id()));
            match DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => {
                    // The directory must be ours and inside a directory of the same owner, and a real
                    // directory (not something swapped in).
                    let ok = fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir() && m.uid() == self.uid);
                    let staging = Staging { dest: self, dir, committed: false, written: BTreeMap::new() };
                    if !ok {
                        return Err(ReportError::UnsafeDestination(
                            "the staging directory is not owned by the owner of the destination".into(),
                        ));
                    }
                    return Ok(staging);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(ioerr(&dir, e)),
            }
        }
    }
}

impl FileSink for Staging {
    fn put(&mut self, path: &str, content: &[u8]) -> Result<()> {
        if !is_safe_relative(path) {
            return Err(ReportError::InvalidRequest(format!("generated an unsafe path {path:?}")));
        }
        let target = self.dir.join(path);
        if let Some(parent) = target.parent() {
            DirBuilder::new().recursive(true).mode(0o700).create(parent).map_err(|e| ioerr(parent, e))?;
        }
        write_new(&target, content).map_err(|e| ioerr(&target, e))?;
        self.written.insert(
            path.to_string(),
            MarkerFile { path: path.to_string(), bytes: content.len() as u64, sha256: sha256_hex(content) },
        );
        Ok(())
    }
}

fn write_new(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let mut f =
        OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(path)?;
    f.write_all(content)?;
    f.flush()
}

impl Staging {
    /// Moves the staged files into the destination. `files` is the final, sorted file list.
    pub(crate) fn commit(mut self, files: &[ExportFile], layout: LayoutUsed) -> Result<()> {
        let paths: Vec<String> = files.iter().map(|f| f.path.clone()).collect();
        let marker_files: Vec<MarkerFile> = paths
            .iter()
            .map(|p| {
                self.written
                    .get(p)
                    .cloned()
                    .ok_or_else(|| ReportError::InvalidRequest(format!("{p} is in the file list but was never staged")))
            })
            .collect::<Result<_>>()?;
        let old: Vec<MarkerFile> = self
            .dest
            .previous
            .as_ref()
            .map(|m| m.files.iter().filter(|f| is_safe_relative(&f.path)).cloned().collect())
            .unwrap_or_default();
        let root = self.dest.path.clone();
        let root_fd = open_root(&root)?;
        // 1. Everything that could stop us, checked before anything is changed.
        // 1a. Which files of the previous export are verifiably ours (a symlink on the way stops us here).
        let mut ours: BTreeSet<&str> = BTreeSet::new();
        for f in &old {
            if examine_old(&root_fd, &root, f, false)? == Old::Ours {
                ours.insert(f.path.as_str());
            }
        }
        // 1b. Where the new files go.
        for p in &paths {
            let target = root.join(p);
            let mut dir = root.clone();
            let comps: Vec<&str> = p.split('/').collect();
            for c in &comps[..comps.len() - 1] {
                dir.push(c);
                match fs::symlink_metadata(&dir) {
                    Ok(md) if md.is_dir() => {}
                    Ok(_) => {
                        return Err(ReportError::UnsafeDestination(format!(
                            "{} exists and is not a plain directory",
                            dir.display()
                        )));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                    Err(e) => return Err(ioerr(&dir, e)),
                }
            }
            match fs::symlink_metadata(&target) {
                Ok(_) if !ours.contains(p.as_str()) => return Err(ReportError::WouldOverwrite(target)),
                Ok(md) if md.is_dir() => return Err(ReportError::WouldOverwrite(target)),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(ioerr(&target, e)),
            }
        }
        // 2. The verified files of the previous export go away, and nothing else.
        for f in &old {
            if ours.contains(f.path.as_str()) {
                examine_old(&root_fd, &root, f, true)?;
            }
        }
        // 3. Marker (incomplete), files, marker (complete).
        let layout_name = match layout {
            LayoutUsed::SingleFile => "single-file",
            LayoutUsed::Directory => "directory",
        };
        self.write_marker(false, layout_name, &marker_files)?;
        for p in &paths {
            let from = self.dir.join(p);
            let to = root.join(p);
            let comps: Vec<&str> = p.split('/').collect();
            let mut dir = root.clone();
            for c in &comps[..comps.len() - 1] {
                dir.push(c);
                match DirBuilder::new().mode(0o700).create(&dir) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(ioerr(&dir, e)),
                }
            }
            fs::rename(&from, &to).map_err(|e| ioerr(&to, e))?;
        }
        self.write_marker(true, layout_name, &marker_files)?;
        self.committed = true;
        let _ = fs::remove_dir_all(&self.dir);
        Ok(())
    }

    fn write_marker(&self, complete: bool, layout: &str, files: &[MarkerFile]) -> Result<()> {
        let m = Marker {
            format: MARKER_FORMAT.to_string(),
            version: MARKER_VERSION,
            complete,
            layout: layout.to_string(),
            files: files.to_vec(),
        };
        let bytes = serde_json::to_vec_pretty(&m)
            .map_err(|e| ReportError::InvalidRequest(format!("marker could not be encoded: {e}")))?;
        let tmp = self.dir.join(format!("marker-{}", u8::from(complete)));
        write_new(&tmp, &bytes).map_err(|e| ioerr(&tmp, e))?;
        let to = self.dest.path.join(MARKER_FILE);
        fs::rename(&tmp, &to).map_err(|e| ioerr(&to, e))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn file(p: &str) -> ExportFile {
        ExportFile { path: p.into(), bytes: 1, section: crate::model::SectionKind::Index, rows: 0 }
    }

    #[test]
    fn safe_relative_paths() {
        assert!(is_safe_relative("index.md"));
        assert!(is_safe_relative("sessions/20251009T085320Z-00000001/events-001.md"));
        for bad in ["", "/etc/passwd", "../x", "a/../b", "a//b", "./a", "a b", "a/\u{e9}", "a\\b", "a/."] {
            assert!(!is_safe_relative(bad), "{bad:?}");
        }
    }

    #[test]
    fn staged_files_are_private_and_committed_with_a_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        let d = prepare(&dest, false).unwrap();
        let mut s = d.stage().unwrap();
        s.put("index.md", b"hi").unwrap();
        s.put("sessions/a/x.md", b"yo").unwrap();
        s.commit(&[file("index.md"), file("sessions/a/x.md")], LayoutUsed::Directory).unwrap();
        assert_eq!(fs::read(dest.join("index.md")).unwrap(), b"hi");
        let mode = |p: PathBuf| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(dest.join("index.md")), 0o600);
        assert_eq!(mode(dest.join("sessions")), 0o700);
        assert_eq!(mode(dest.clone()), 0o700);
        let m = read_marker(&dest).unwrap().unwrap();
        assert!(m.complete);
        assert_eq!(m.files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["index.md", "sessions/a/x.md"]);
        assert_eq!(m.files[0].sha256, sha256_hex(b"hi"));
        assert_eq!(m.files[0].bytes, 2);
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 3, "no staging directory left behind");
    }

    #[test]
    fn dropping_the_stage_leaves_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        let mut s = prepare(&dest, false).unwrap().stage().unwrap();
        s.put("index.md", b"x").unwrap();
        drop(s);
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);
    }

    #[test]
    fn symlinked_and_foreign_destinations_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        fs::create_dir(&real).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(matches!(prepare(&link, false), Err(ReportError::UnsafeDestination(_))));
        let file_dest = tmp.path().join("f");
        fs::write(&file_dest, b"x").unwrap();
        assert!(matches!(prepare(&file_dest, false), Err(ReportError::UnsafeDestination(_))));
        fs::write(real.join("mine.txt"), b"x").unwrap();
        assert!(matches!(prepare(&real, false), Err(ReportError::DestinationNotEmpty(_))));
        assert!(prepare(&real, true).is_ok());
    }

    #[test]
    fn a_planted_symlink_directory_inside_the_destination_is_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let dest = tmp.path().join("out");
        fs::create_dir(&dest).unwrap();
        std::os::unix::fs::symlink(&outside, dest.join("sessions")).unwrap();
        let mut s = prepare(&dest, true).unwrap().stage().unwrap();
        s.put("sessions/a/x.md", b"secret").unwrap();
        let r = s.commit(&[file("sessions/a/x.md")], LayoutUsed::Directory);
        assert!(matches!(r, Err(ReportError::UnsafeDestination(_))), "{r:?}");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    }

    #[test]
    fn existing_foreign_files_are_never_overwritten_but_an_old_export_is_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        let mut s = prepare(&dest, false).unwrap().stage().unwrap();
        s.put("index.md", b"one").unwrap();
        s.put("old.md", b"old").unwrap();
        s.commit(&[file("index.md"), file("old.md")], LayoutUsed::Directory).unwrap();
        // Second export over the first: old.md disappears, index.md is replaced.
        let mut s = prepare(&dest, false).unwrap().stage().unwrap();
        s.put("index.md", b"two").unwrap();
        s.commit(&[file("index.md")], LayoutUsed::SingleFile).unwrap();
        assert_eq!(fs::read(dest.join("index.md")).unwrap(), b"two");
        assert!(!dest.join("old.md").exists());
        // A foreign file with a clashing name is refused and the old export stays complete.
        let other = tmp.path().join("other");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("index.md"), b"mine").unwrap();
        let mut s = prepare(&other, true).unwrap().stage().unwrap();
        s.put("index.md", b"x").unwrap();
        assert!(matches!(s.commit(&[file("index.md")], LayoutUsed::Directory), Err(ReportError::WouldOverwrite(_))));
        assert_eq!(fs::read(other.join("index.md")).unwrap(), b"mine");
    }

    #[test]
    fn sha256_matches_the_standard_vectors() {
        assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let mut h = Sha256::new();
        for _ in 0..1000 {
            h.update(&[b'a'; 1000]);
        }
        assert_eq!(h.finish_hex(), "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
    }

    fn export_in(dest: &Path, files: &[(&str, &[u8])], layout: LayoutUsed, allow: bool) -> Result<()> {
        let mut s = prepare(dest, allow)?.stage()?;
        for (p, c) in files {
            s.put(p, c)?;
        }
        let list: Vec<ExportFile> = files.iter().map(|(p, _)| file(p)).collect();
        s.commit(&list, layout)
    }

    #[test]
    fn a_symlinked_directory_of_the_old_export_is_never_followed_when_deleting() {
        // Repro A: directory export, `sessions` swapped for a symlink to a directory with look-alike files,
        // then a single-file export into the same place.
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        let files: [(&str, &[u8]); 3] =
            [("index.md", b"i"), ("sessions/s1/summary.md", b"s"), ("sessions/s1/events-001.md", b"e")];
        export_in(&dest, &files, LayoutUsed::Directory, false).unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir_all(outside.join("s1")).unwrap();
        for (p, c) in &files[1..] {
            fs::write(outside.join(p.strip_prefix("sessions/").unwrap()), c).unwrap();
        }
        fs::remove_dir_all(dest.join("sessions")).unwrap();
        std::os::unix::fs::symlink(&outside, dest.join("sessions")).unwrap();
        let r = export_in(&dest, &[("hypsicare-export.md", b"one file")], LayoutUsed::SingleFile, false);
        assert!(matches!(r, Err(ReportError::UnsafeDestination(_))), "{r:?}");
        assert_eq!(fs::read(outside.join("s1/summary.md")).unwrap(), b"s");
        assert_eq!(fs::read(outside.join("s1/events-001.md")).unwrap(), b"e");
        assert!(outside.join("s1").is_dir());
        // Nothing in the destination changed either.
        assert!(dest.join("index.md").exists());
        assert!(!dest.join("hypsicare-export.md").exists());
    }

    fn forge_marker(dest: &Path, files: &[(&str, &[u8])]) {
        let m = Marker {
            format: MARKER_FORMAT.into(),
            version: MARKER_VERSION,
            complete: true,
            layout: "directory".into(),
            files: files
                .iter()
                .map(|(p, c)| MarkerFile { path: (*p).into(), bytes: c.len() as u64, sha256: sha256_hex(c) })
                .collect(),
        };
        fs::write(dest.join(MARKER_FILE), serde_json::to_vec(&m).unwrap()).unwrap();
    }

    #[test]
    fn a_forged_marker_neither_bypasses_the_non_empty_check_nor_deletes_foreign_files() {
        // Repro B: mine.txt, a symlink into another directory, and a hand-written marker listing both.
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        fs::create_dir(&dest).unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("victim.txt"), b"victim").unwrap();
        fs::write(dest.join("mine.txt"), b"mine").unwrap();
        std::os::unix::fs::symlink(&outside, dest.join("link")).unwrap();
        forge_marker(&dest, &[("mine.txt", b"mine"), ("link/victim.txt", b"victim")]);
        // `link` is listed, but the marker is only trusted when the files it lists are the files that are
        // there; and the symlink entry is refused on the walk. Without permission: not empty.
        let r = export_in(&dest, &[("index.md", b"x")], LayoutUsed::SingleFile, false);
        assert!(matches!(r, Err(ReportError::UnsafeDestination(_) | ReportError::DestinationNotEmpty(_))), "{r:?}");
        assert_eq!(fs::read(outside.join("victim.txt")).unwrap(), b"victim");
        assert_eq!(fs::read(dest.join("mine.txt")).unwrap(), b"mine");
        // With permission it is still refused: a symlink on the way is never followed.
        let r = export_in(&dest, &[("index.md", b"x")], LayoutUsed::SingleFile, true);
        assert!(matches!(r, Err(ReportError::UnsafeDestination(_))), "{r:?}");
        assert_eq!(fs::read(outside.join("victim.txt")).unwrap(), b"victim");
        assert_eq!(fs::read(dest.join("mine.txt")).unwrap(), b"mine");
    }

    #[test]
    fn a_marker_that_does_not_cover_every_entry_is_not_proof_of_a_previous_export() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("mine.txt"), b"mine").unwrap();
        fs::write(dest.join("index.md"), b"old").unwrap();
        forge_marker(&dest, &[("index.md", b"old")]);
        let r = export_in(&dest, &[("index.md", b"new")], LayoutUsed::SingleFile, false);
        assert!(matches!(r, Err(ReportError::DestinationNotEmpty(_))), "{r:?}");
        assert_eq!(fs::read(dest.join("mine.txt")).unwrap(), b"mine");
        assert_eq!(fs::read(dest.join("index.md")).unwrap(), b"old");
    }

    #[test]
    fn a_file_edited_after_the_export_is_neither_deleted_nor_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        let files: [(&str, &[u8]); 2] = [("index.md", b"index"), ("notes.md", b"export text")];
        export_in(&dest, &files, LayoutUsed::Directory, false).unwrap();
        fs::write(dest.join("notes.md"), b"my own notes now").unwrap();
        // Not part of the new export: left in place.
        export_in(&dest, &[("index.md", b"two")], LayoutUsed::SingleFile, false).unwrap();
        assert_eq!(fs::read(dest.join("notes.md")).unwrap(), b"my own notes now");
        assert_eq!(fs::read(dest.join("index.md")).unwrap(), b"two");
        // Needed by the new export: refused, and the edit survives.
        export_in(&dest, &files, LayoutUsed::Directory, true).unwrap_err();
        assert_eq!(fs::read(dest.join("notes.md")).unwrap(), b"my own notes now");
    }

    #[test]
    fn a_destination_that_others_can_write_to_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        fs::create_dir(&dest).unwrap();
        for mode in [0o775, 0o777, 0o722] {
            fs::set_permissions(&dest, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(matches!(prepare(&dest, true), Err(ReportError::UnsafeDestination(_))), "{mode:o}");
        }
        fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(prepare(&dest, true).is_ok());
    }
}
