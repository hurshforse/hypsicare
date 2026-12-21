//! Parser for `/proc/self/mountinfo`.

use serde::{Deserialize, Serialize};

/// One line of `/proc/self/mountinfo`. All text fields are untrusted data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountInfoEntry {
    /// Unique mount id.
    pub mount_id: u64,
    /// Parent mount id.
    pub parent_id: u64,
    /// Device major number (0 for anonymous devices such as btrfs and tmpfs).
    pub major: u32,
    /// Device minor number.
    pub minor: u32,
    /// Root of the mount within the filesystem.
    pub root: String,
    /// Mount point.
    pub mount_point: String,
    /// Per-mount options.
    pub options: Vec<String>,
    /// Optional fields before the `-` separator (`shared:1`, `master:2`, ...).
    pub optional_fields: Vec<String>,
    /// Filesystem type.
    pub fs_type: String,
    /// Mount source.
    pub source: String,
    /// Per-superblock options.
    pub super_options: Vec<String>,
}

impl MountInfoEntry {
    /// `true` if either the mount or the superblock options contain `ro`.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.options.iter().chain(&self.super_options).any(|o| o == "ro")
    }
}

/// Decodes the kernel's `\ooo` octal escapes (space is `\040`, tab `\011`, newline `\012`, backslash `\134`).
/// Malformed escapes are kept literally.
#[must_use]
pub fn unescape_octal(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() {
            let d = &b[i + 1..i + 4];
            if d.iter().all(|c| (b'0'..=b'7').contains(c)) {
                let v = (u32::from(d[0] - b'0') << 6) | (u32::from(d[1] - b'0') << 3) | u32::from(d[2] - b'0');
                if let Ok(byte) = u8::try_from(v) {
                    out.push(byte);
                    i += 4;
                    continue;
                }
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn split_opts(s: &str) -> Vec<String> {
    s.split(',').filter(|o| !o.is_empty()).map(str::to_string).collect()
}

/// Parses one mountinfo line. `None` when the line is malformed.
#[must_use]
pub fn parse_mountinfo_line(line: &str) -> Option<MountInfoEntry> {
    let fields: Vec<&str> = line.split_ascii_whitespace().collect();
    // id parent maj:min root mount_point options [optional...] - fstype source super_options
    let sep = fields.iter().position(|f| *f == "-")?;
    if sep < 6 || fields.len() < sep + 4 {
        return None;
    }
    let (maj, min) = fields[2].split_once(':')?;
    Some(MountInfoEntry {
        mount_id: fields[0].parse().ok()?,
        parent_id: fields[1].parse().ok()?,
        major: maj.parse().ok()?,
        minor: min.parse().ok()?,
        root: unescape_octal(fields[3]),
        mount_point: unescape_octal(fields[4]),
        options: split_opts(fields[5]),
        optional_fields: fields[6..sep].iter().map(|s| (*s).to_string()).collect(),
        fs_type: unescape_octal(fields[sep + 1]),
        source: unescape_octal(fields[sep + 2]),
        super_options: split_opts(fields[sep + 3]),
    })
}

/// Parses the whole file. Returns the entries and the number of malformed lines that were skipped.
#[must_use]
pub fn parse_mountinfo(text: &str) -> (Vec<MountInfoEntry>, usize) {
    let mut out = Vec::new();
    let mut bad = 0;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        match parse_mountinfo_line(line) {
            Some(e) => out.push(e),
            None => bad += 1,
        }
    }
    (out, bad)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_btrfs_with_anonymous_device_and_escapes() {
        let l = r"46 1 0:37 /@ / rw,relatime shared:1 - btrfs /dev/sda3 rw,compress=zstd:1,ssd,subvolid=259,subvol=/@";
        let e = parse_mountinfo_line(l).expect("parses");
        assert_eq!((e.major, e.minor), (0, 37));
        assert_eq!(e.root, "/@");
        assert_eq!(e.fs_type, "btrfs");
        assert_eq!(e.source, "/dev/sda3");
        assert_eq!(e.optional_fields, vec!["shared:1"]);
        assert!(e.super_options.contains(&"subvol=/@".to_string()));
        assert!(!e.is_read_only());
        let l2 = r"60 46 8:17 / /run/media/a\040b/My\134Disk rw,nosuid - ext4 /dev/sdb1 ro";
        let e2 = parse_mountinfo_line(l2).expect("parses");
        assert_eq!(e2.mount_point, "/run/media/a b/My\\Disk");
        assert!(e2.is_read_only());
        // No optional fields at all.
        let l3 = "1 0 8:1 / /boot rw - vfat /dev/sda1 rw";
        assert!(parse_mountinfo_line(l3).expect("parses").optional_fields.is_empty());
    }

    #[test]
    fn malformed_lines_are_counted_not_fatal() {
        let (e, bad) =
            parse_mountinfo("garbage\n\n1 0 8:1 / / rw - ext4 /dev/sda1 rw\n1 2 x:y / / rw - a b c\n- - -\n");
        assert_eq!(e.len(), 1);
        assert_eq!(bad, 3);
    }

    #[test]
    fn unescape_edge_cases() {
        assert_eq!(unescape_octal(r"a\040b"), "a b");
        assert_eq!(unescape_octal(r"a\04"), r"a\04");
        assert_eq!(unescape_octal(r"a\"), r"a\");
        assert_eq!(unescape_octal(r"\999"), r"\999");
        assert_eq!(unescape_octal(r"\777"), r"\777");
        assert_eq!(unescape_octal("héllo\\040x"), "héllo x");
    }
}
