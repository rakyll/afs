//! Read-only data sources ("lower layers") that an overlay mount is built on.

use std::fs::File;
use std::io::Write;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::FsResult;

pub mod gcs;
pub mod git;
pub mod inline;
pub mod snapshot;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    File,
    Dir,
    Symlink,
}

#[derive(Clone, Copy, Debug)]
pub struct Attr {
    /// Filled in by the VFS; layers leave it as 0.
    pub ino: u64,
    pub kind: Kind,
    pub size: u64,
    /// Permission bits only (e.g. 0o644).
    pub mode: u32,
    pub mtime: SystemTime,
}

impl Attr {
    pub fn dir(mode: u32, mtime: SystemTime) -> Attr {
        Attr { ino: 0, kind: Kind::Dir, size: 0, mode, mtime }
    }

    pub fn file(size: u64, mode: u32, mtime: SystemTime) -> Attr {
        Attr { ino: 0, kind: Kind::File, size, mode, mtime }
    }

    pub fn is_dir(&self) -> bool {
        self.kind == Kind::Dir
    }

    pub fn from_metadata(m: &std::fs::Metadata) -> Attr {
        let kind = if m.file_type().is_symlink() {
            Kind::Symlink
        } else if m.is_dir() {
            Kind::Dir
        } else {
            Kind::File
        };
        Attr {
            ino: 0,
            kind,
            size: m.len(),
            mode: m.mode() & 0o7777,
            mtime: m.modified().unwrap_or(UNIX_EPOCH),
        }
    }
}

pub fn unix_secs(t: SystemTime) -> (i64, u32) {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(_) => (0, 0),
    }
}

pub fn from_unix_secs(secs: i64, nanos: u32) -> SystemTime {
    UNIX_EPOCH + Duration::new(secs.max(0) as u64, nanos)
}

/// A read-only tree. Paths are relative, '/'-separated, and "" is the root.
#[async_trait]
pub trait Lower: Send + Sync {
    fn describe(&self) -> String;

    async fn stat(&self, path: &str) -> FsResult<Option<Attr>>;

    /// Lists a directory. Only called for paths that `stat` reported as directories.
    async fn list(&self, path: &str) -> FsResult<Vec<(String, Attr)>>;

    async fn read(&self, path: &str, offset: u64, len: u32) -> FsResult<Vec<u8>>;

    async fn readlink(&self, path: &str) -> FsResult<String>;

    /// Makes sure the file's bytes are available locally so a later copy-up is
    /// cheap. Remote layers override this to download outside of VFS locks.
    async fn prefetch(&self, _path: &str) -> FsResult<()> {
        Ok(())
    }

    /// Copies a regular file's content to `dest` (used for copy-up).
    async fn copy_to(&self, path: &str, dest: &Path) -> FsResult<()> {
        let mut out = File::create(dest)?;
        let mut off = 0u64;
        loop {
            let chunk = self.read(path, off, 1 << 20).await?;
            if chunk.is_empty() {
                break;
            }
            out.write_all(&chunk)?;
            off += chunk.len() as u64;
        }
        Ok(())
    }
}

/// Reads up to `len` bytes at `offset` from a local file.
pub fn pread(path: &Path, offset: u64, len: u32) -> FsResult<Vec<u8>> {
    let f = File::open(path)?;
    let mut buf = vec![0u8; len as usize];
    let mut filled = 0;
    while filled < buf.len() {
        let n = f.read_at(&mut buf[filled..], offset + filled as u64)?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    Ok(buf)
}

/// Joins two relative paths ("" is the root).
pub fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else if name.is_empty() {
        parent.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

/// Splits a relative path into (parent, name).
pub fn split(path: &str) -> (&str, &str) {
    match path.rfind('/') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => ("", path),
    }
}
