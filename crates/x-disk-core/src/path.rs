use std::fmt;

use x_disk_spec::{VfsError, VfsResult};

/// Validated, canonical absolute virtual path inside `x-disk` (`/`, `/a`, `/a/b`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VfsPath(String);

impl VfsPath {
    /// Parses and normalizes an input path, rejecting relative paths, NUL bytes,
    /// backslashes, and `.` / `..` traversal segments.
    pub fn parse(raw: &str) -> VfsResult<Self> {
        if raw.is_empty() || raw.contains('\0') || raw.contains('\\') {
            return Err(VfsError::InvalidPath(raw.to_string()));
        }
        if !raw.starts_with('/') {
            return Err(VfsError::InvalidPath(raw.to_string()));
        }

        let mut segments = Vec::new();
        for seg in raw.split('/') {
            if seg.is_empty() {
                continue;
            }
            if seg == "." || seg == ".." {
                return Err(VfsError::InvalidPath(raw.to_string()));
            }
            segments.push(seg);
        }

        if segments.is_empty() {
            Ok(Self("/".to_string()))
        } else {
            Ok(Self(format!("/{}", segments.join("/"))))
        }
    }

    /// Returns the canonical root path `/`.
    pub fn root() -> Self {
        Self("/".to_string())
    }

    /// Returns the canonical string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns `true` if this path is `/`.
    pub fn is_root(&self) -> bool {
        self.0 == "/"
    }

    /// Returns the final path component, or `None` for `/`.
    pub fn file_name(&self) -> Option<&str> {
        if self.is_root() {
            None
        } else {
            self.0.rsplit('/').next()
        }
    }

    /// Returns the parent directory path, or `None` for `/`.
    pub fn parent(&self) -> Option<Self> {
        if self.is_root() {
            return None;
        }
        match self.0.rfind('/') {
            Some(0) => Some(Self::root()),
            Some(idx) => Some(Self(self.0[..idx].to_string())),
            None => None,
        }
    }

    /// Appends a single relative segment (or normalized sub-path) to this path.
    pub fn join(&self, segment: &str) -> VfsResult<Self> {
        let trimmed = segment.trim_start_matches('/');
        if trimmed.is_empty() {
            return Ok(self.clone());
        }
        if self.is_root() {
            Self::parse(&format!("/{trimmed}"))
        } else {
            Self::parse(&format!("{}/{trimmed}", self.0))
        }
    }

    /// Strips `prefix` from `self`, returning a canonical path relative to `prefix` (starting at `/`).
    pub fn strip_prefix(&self, prefix: &VfsPath) -> Option<Self> {
        if prefix.is_root() {
            return Some(self.clone());
        }
        if self == prefix {
            return Some(Self::root());
        }
        let rest = self.0.strip_prefix(prefix.as_str())?;
        if rest.starts_with('/') {
            Some(Self(rest.to_string()))
        } else {
            None
        }
    }

    /// Returns an iterator over non-empty path segments.
    pub fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('/').filter(|s| !s.is_empty())
    }

    /// Detects OS metadata noise such as macOS Finder `.DS_Store` and AppleDouble `._*` probes
    /// so the VFS boundary can short-circuit them without hitting cloud backends.
    pub fn is_os_metadata_noise(&self) -> bool {
        self.segments()
            .any(|seg| seg == ".DS_Store" || seg.starts_with("._"))
    }
}

impl fmt::Display for VfsPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
