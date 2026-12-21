//! The bearer token of the HTTP transport (`<config>/mcp-http-token`).
//!
//! * The token is 32 bytes from the OS random source ([`getrandom`]), shown as 64 lower-case hex characters.
//!   **Only its SHA-256 is stored** (`sha256:<hex>`), in a file with mode 0600 inside the 0700 config
//!   directory. The token itself exists only at the moment it is created, so it is *shown once*:
//!   `hypsicare-mcp token show` prints it when it creates the first token, and `token rotate` prints a new
//!   one; neither can print an existing token again, because it is not stored. It is never logged,
//!   audited or echoed in an error.
//! * The HTTP server re-reads the file on every request, so `token rotate` invalidates the old token
//!   immediately. A token file readable by group or others, owned by someone else, or malformed makes
//!   every request fail (fail closed).
//! * The presented token is hashed and the two fixed-size hashes are compared in constant time
//!   ([`subtle`]), so neither the content nor the length of a correct token is revealed by timing. (The
//!   token has 256 bits of entropy, so an unsalted fast hash is sufficient.)

use hypsicare_core::Paths;
use sha2::{Digest, Sha256};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use subtle::ConstantTimeEq;

/// Token length in bytes of entropy.
pub const TOKEN_BYTES: usize = 32;
/// Length of the stored hex string.
pub const TOKEN_HEX_LEN: usize = TOKEN_BYTES * 2;
/// Prefix of the stored value.
const STORED_PREFIX: &str = "sha256:";
/// File name inside the config directory.
pub const TOKEN_FILE_NAME: &str = "mcp-http-token";

/// Why the token could not be read or written.
#[derive(Debug, thiserror::Error)]
pub enum TokenError {
    /// An I/O error.
    #[error("token file {path}: {source}")]
    Io {
        /// The path.
        path: PathBuf,
        /// The OS error.
        #[source]
        source: std::io::Error,
    },
    /// The file is not trusted (permissions, owner, content).
    #[error("token file is not trusted: {0}")]
    Untrusted(String),
    /// The OS random source failed.
    #[error("no OS randomness: {0}")]
    Random(String),
}

/// The token file.
#[derive(Debug, Clone)]
pub struct TokenStore {
    path: PathBuf,
}

impl TokenStore {
    /// The token store under `paths.config_dir()`.
    #[must_use]
    pub fn new(paths: &Paths) -> Self {
        Self { path: paths.config_dir().join(TOKEN_FILE_NAME) }
    }

    /// A store for an explicit file (tests).
    #[must_use]
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reads the stored token hash (lower-case hex). `Ok(None)` if there is no token yet.
    ///
    /// # Errors
    /// [`TokenError::Untrusted`] if the file is readable by group or others, owned by another user or not
    /// a `sha256:` line; [`TokenError::Io`] otherwise.
    pub fn load(&self) -> Result<Option<String>, TokenError> {
        let file = match std::fs::File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(TokenError::Io { path: self.path.clone(), source: e }),
        };
        let io = |e| TokenError::Io { path: self.path.clone(), source: e };
        let meta = file.metadata().map_err(io)?;
        if !meta.is_file() {
            return Err(TokenError::Untrusted("not a regular file".into()));
        }
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(TokenError::Untrusted("readable or writable by group or others (must be 0600)".into()));
        }
        if meta.uid() != rustix::process::getuid().as_raw() {
            return Err(TokenError::Untrusted("owned by another user".into()));
        }
        let mut text = String::new();
        std::io::Read::read_to_string(&mut std::io::Read::take(file, 4096), &mut text).map_err(io)?;
        let hash = text.trim().strip_prefix(STORED_PREFIX).unwrap_or("").to_string();
        if hash.len() != TOKEN_HEX_LEN || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(TokenError::Untrusted("not a sha256 token hash (run `hypsicare-mcp token rotate`)".into()));
        }
        Ok(Some(hash.to_ascii_lowercase()))
    }

    /// `true` if a token has been issued.
    ///
    /// # Errors
    /// As [`TokenStore::load`].
    pub fn is_issued(&self) -> Result<bool, TokenError> {
        Ok(self.load()?.is_some())
    }

    /// Creates the first token and returns it, or returns `None` when a token was issued before (it
    /// cannot be shown again: only its hash is stored).
    ///
    /// # Errors
    /// As [`TokenStore::load`] and [`TokenStore::rotate`].
    pub fn show_once(&self) -> Result<Option<String>, TokenError> {
        match self.load()? {
            Some(_) => Ok(None),
            None => Ok(Some(self.rotate()?)),
        }
    }

    /// Replaces the token with a new random one (atomically, mode 0600; only its hash is written) and
    /// returns it. This is the only moment the token exists in the clear.
    ///
    /// # Errors
    /// [`TokenError::Random`], [`TokenError::Io`].
    pub fn rotate(&self) -> Result<String, TokenError> {
        let mut raw = [0_u8; TOKEN_BYTES];
        getrandom::fill(&mut raw).map_err(|e| TokenError::Random(e.to_string()))?;
        let token = crate::grants::hex_encode(&raw);
        let io = |e| TokenError::Io { path: self.path.clone(), source: e };
        let dir = self.path.parent().ok_or_else(|| TokenError::Untrusted("token file has no directory".into()))?;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(io)?;
        let mut nonce = [0_u8; 6];
        getrandom::fill(&mut nonce).map_err(|e| TokenError::Random(e.to_string()))?;
        let tmp = dir.join(format!(".{TOKEN_FILE_NAME}.{}.tmp", crate::grants::hex_encode(&nonce)));
        let result = (|| {
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
            f.write_all(STORED_PREFIX.as_bytes())?;
            f.write_all(token_hash(&token).as_bytes())?;
            f.write_all(b"\n")?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, &self.path)?;
            std::fs::File::open(dir)?.sync_all()
        })();
        if let Err(e) = result {
            let _ = std::fs::remove_file(&tmp);
            return Err(io(e));
        }
        Ok(token)
    }

    /// `true` if `presented` hashes to the stored token hash. Re-reads the file; any problem with the file
    /// is `false`.
    #[must_use]
    pub fn verify(&self, presented: &str) -> bool {
        let presented_hash = token_hash(presented);
        match self.load() {
            Ok(Some(stored)) => constant_time_eq(stored.as_bytes(), presented_hash.as_bytes()),
            _ => {
                // Do the same amount of work as a real comparison.
                let _ = constant_time_eq(&[0_u8; TOKEN_HEX_LEN], presented_hash.as_bytes());
                false
            }
        }
    }
}

/// SHA-256 of a token as 64 lower-case hex characters.
#[must_use]
pub fn token_hash(token: &str) -> String {
    crate::grants::hex_encode(&Sha256::digest(token.as_bytes()))
}

const CMP_WIDTH: usize = 128;

/// Constant-time equality over fixed-size buffers: the time depends neither on where the inputs differ nor
/// on their lengths (inputs longer than [`CMP_WIDTH`] are never equal to a stored token).
#[must_use]
pub fn constant_time_eq(stored: &[u8], presented: &[u8]) -> bool {
    let mut a = [0_u8; CMP_WIDTH];
    let mut b = [0_u8; CMP_WIDTH];
    let la = stored.len().min(CMP_WIDTH);
    let lb = presented.len().min(CMP_WIDTH);
    a[..la].copy_from_slice(&stored[..la]);
    b[..lb].copy_from_slice(&presented[..lb]);
    let same_len = (stored.len() as u64).ct_eq(&(presented.len() as u64));
    let same_bytes = a.ct_eq(&b);
    bool::from(same_len & same_bytes) && stored.len() <= CMP_WIDTH
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hash_is_standard_sha256() {
        // FIPS 180-2 test vectors.
        assert_eq!(token_hash("abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(token_hash(""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }

    #[test]
    fn comparison_behaves() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(!constant_time_eq(b"abc", b""));
        assert!(!constant_time_eq(&[b'a'; 200], &[b'a'; 200]));
    }
}
