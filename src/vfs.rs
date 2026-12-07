//! The workspace namespace: overlay mounts composed at paths, plus an inode
//! table so path-based overlays can be served over inode-based protocols.
//!
//! One `Vfs` is the single source of truth for a workspace: every process that
//! uses the mount sees the same state.

use std::collections::HashMap;

use parking_lot::Mutex;
use tokio::sync::{RwLock, RwLockReadGuard};

use crate::error::{Errno, FsResult};
use crate::layer::{join, split, Attr};
use crate::overlay::{check_name, Overlay, SetAttr};

pub const ROOT_INO: u64 = 1;

/// Prefix of the names the FUSE frontend gives files that were unlinked while
/// still open. They are hidden from directory listings and snapshots.
pub const HIDDEN_PREFIX: &str = ".afs-hidden-";

pub struct Mount {
    /// Path relative to the workspace root; "" is the root mount.
    pub path: String,
    pub overlay: Overlay,
    /// Whether this mount's content is included in snapshots.
    pub snapshot: bool,
}

struct Inodes {
    by_ino: HashMap<u64, String>,
    by_path: HashMap<String, u64>,
    next: u64,
}

impl Inodes {
    fn new() -> Inodes {
        let mut t = Inodes { by_ino: HashMap::new(), by_path: HashMap::new(), next: ROOT_INO + 1 };
        t.by_ino.insert(ROOT_INO, String::new());
        t.by_path.insert(String::new(), ROOT_INO);
        t
    }

    fn ino(&mut self, path: &str) -> u64 {
        if let Some(&ino) = self.by_path.get(path) {
            return ino;
        }
        let ino = self.next;
        self.next += 1;
        self.by_ino.insert(ino, path.to_string());
        self.by_path.insert(path.to_string(), ino);
        ino
    }

    fn descendants(&self, path: &str) -> Vec<String> {
        let prefix = format!("{path}/");
        self.by_path
            .keys()
            .filter(|p| p.as_str() == path || p.starts_with(&prefix))
            .cloned()
            .collect()
    }

    /// Drops `path` and everything below it, so a new entry created at the same
    /// path gets a fresh inode (and stale handles don't alias it).
    fn forget(&mut self, path: &str) {
        for p in self.descendants(path) {
            if let Some(ino) = self.by_path.remove(&p) {
                self.by_ino.remove(&ino);
            }
        }
    }

    fn rename(&mut self, from: &str, to: &str) {
        self.forget(to);
        for p in self.descendants(from) {
            let ino = self.by_path.remove(&p).unwrap();
            let moved = format!("{to}{}", &p[from.len()..]);
            self.by_ino.insert(ino, moved.clone());
            self.by_path.insert(moved, ino);
        }
    }
}

pub struct Vfs {
    /// Sorted longest path first so the first prefix match is the deepest mount.
    mounts: Vec<Mount>,
    inodes: Mutex<Inodes>,
    /// Namespace lock: readers share, mutations and snapshots are exclusive
    /// with respect to each other.
    lock: RwLock<()>,
}

impl Vfs {
    pub fn new(mut mounts: Vec<Mount>) -> FsResult<Vfs> {
        if !mounts.iter().any(|m| m.path.is_empty()) {
            return Err(Errno::INVAL);
        }
        mounts.sort_by(|a, b| b.path.len().cmp(&a.path.len()));
        let vfs = Vfs { mounts, inodes: Mutex::new(Inodes::new()), lock: RwLock::new(()) };

        // Make every mount point visible as a directory in its parent mount.
        let mut points: Vec<&str> = vfs.mounts.iter().map(|m| m.path.as_str()).filter(|p| !p.is_empty()).collect();
        points.sort_by_key(|p| p.len());
        for p in points {
            let (parent, rel) = vfs.resolve_excluding(p, p);
            parent.overlay.ensure_dir(&rel)?;
        }
        Ok(vfs)
    }

    pub fn mounts(&self) -> impl Iterator<Item = &Mount> {
        self.mounts.iter().rev()
    }

    fn resolve_excluding<'a>(&'a self, path: &str, skip: &str) -> (&'a Mount, String) {
        for m in &self.mounts {
            if m.path == skip {
                continue;
            }
            if m.path.is_empty() {
                return (m, path.to_string());
            }
            if path == m.path {
                return (m, String::new());
            }
            if let Some(rest) = path.strip_prefix(&m.path).and_then(|r| r.strip_prefix('/')) {
                return (m, rest.to_string());
            }
        }
        unreachable!("root mount always matches")
    }

    fn resolve(&self, path: &str) -> (&Mount, String) {
        self.resolve_excluding(path, "\0")
    }

    /// True if `path` is a mount point or contains one.
    fn is_busy(&self, path: &str) -> bool {
        let prefix = format!("{path}/");
        self.mounts
            .iter()
            .any(|m| !m.path.is_empty() && (m.path == path || m.path.starts_with(&prefix)))
    }

    pub fn excluded_from_snapshot(&self, path: &str) -> bool {
        self.mounts.iter().any(|m| m.path == path && !m.snapshot)
    }

    /// Blocks all mutations until the guard is dropped.
    pub async fn freeze(&self) -> RwLockReadGuard<'_, ()> {
        self.lock.read().await
    }

    // ---- Path-based operations. These don't take the namespace lock; callers
    // ---- (the inode API below, or a snapshot holding `freeze`) do.

    pub async fn stat_path(&self, path: &str) -> FsResult<Option<Attr>> {
        let (m, rel) = self.resolve(path);
        m.overlay.stat(&rel).await
    }

    pub async fn list_path(&self, path: &str) -> FsResult<Vec<(String, Attr)>> {
        let (m, rel) = self.resolve(path);
        let mut entries = m.overlay.list(&rel).await?;
        // Mount points show the attributes of the mounted tree, not the stub dir.
        for (name, attr) in entries.iter_mut() {
            let child = join(path, name);
            if self.mounts.iter().any(|m| m.path == child) {
                if let Some(a) = self.stat_path(&child).await? {
                    *attr = a;
                }
            }
        }
        Ok(entries)
    }

    pub async fn read_path(&self, path: &str, offset: u64, len: u32) -> FsResult<Vec<u8>> {
        let (m, rel) = self.resolve(path);
        m.overlay.read(&rel, offset, len).await
    }

    pub async fn readlink_path(&self, path: &str) -> FsResult<String> {
        let (m, rel) = self.resolve(path);
        m.overlay.readlink(&rel).await
    }

    // ---- Inode-based API used by the frontends.

    fn path_of(&self, ino: u64) -> FsResult<String> {
        self.inodes.lock().by_ino.get(&ino).cloned().ok_or(Errno::STALE)
    }

    fn with_ino(&self, path: &str, mut attr: Attr) -> Attr {
        attr.ino = self.inodes.lock().ino(path);
        attr
    }

    async fn attr_of(&self, path: &str) -> FsResult<Attr> {
        let attr = self.stat_path(path).await?.ok_or(Errno::NOENT)?;
        Ok(self.with_ino(path, attr))
    }

    async fn child_path(&self, parent: u64, name: &str) -> FsResult<String> {
        let dir = self.path_of(parent)?;
        match name {
            "." => return Ok(dir),
            ".." => return Ok(split(&dir).0.to_string()),
            _ => {}
        }
        if name.is_empty() || name.contains('/') {
            return Err(Errno::INVAL);
        }
        match self.stat_path(&dir).await? {
            Some(a) if a.is_dir() => Ok(join(&dir, name)),
            Some(_) => Err(Errno::NOTDIR),
            None => Err(Errno::NOENT),
        }
    }

    pub async fn getattr(&self, ino: u64) -> FsResult<Attr> {
        let _g = self.lock.read().await;
        let path = self.path_of(ino)?;
        self.attr_of(&path).await
    }

    pub async fn lookup(&self, parent: u64, name: &str) -> FsResult<Attr> {
        let _g = self.lock.read().await;
        let path = self.child_path(parent, name).await?;
        self.attr_of(&path).await
    }

    pub async fn readdir(&self, ino: u64) -> FsResult<Vec<(String, Attr)>> {
        let _g = self.lock.read().await;
        let path = self.path_of(ino)?;
        match self.stat_path(&path).await? {
            Some(a) if a.is_dir() => {}
            Some(_) => return Err(Errno::NOTDIR),
            None => return Err(Errno::NOENT),
        }
        let entries = self.list_path(&path).await?;
        Ok(entries
            .into_iter()
            .map(|(name, attr)| {
                let a = self.with_ino(&join(&path, &name), attr);
                (name, a)
            })
            .collect())
    }

    pub async fn read(&self, ino: u64, offset: u64, len: u32) -> FsResult<Vec<u8>> {
        let _g = self.lock.read().await;
        let path = self.path_of(ino)?;
        self.read_path(&path, offset, len).await
    }

    pub async fn readlink(&self, ino: u64) -> FsResult<String> {
        let _g = self.lock.read().await;
        let path = self.path_of(ino)?;
        self.readlink_path(&path).await
    }

    pub async fn write(&self, ino: u64, offset: u64, data: &[u8]) -> FsResult<Attr> {
        let path = self.path_of(ino)?;
        {
            // Fetch remote content for a pending copy-up before taking the write lock.
            let _g = self.lock.read().await;
            let (m, rel) = self.resolve(&path);
            m.overlay.prefetch(&rel).await?;
        }
        let _g = self.lock.write().await;
        let path = self.path_of(ino)?;
        let (m, rel) = self.resolve(&path);
        m.overlay.write(&rel, offset, data).await?;
        self.attr_of(&path).await
    }

    pub async fn setattr(&self, ino: u64, set: SetAttr) -> FsResult<Attr> {
        let path = self.path_of(ino)?;
        {
            let _g = self.lock.read().await;
            let (m, rel) = self.resolve(&path);
            m.overlay.prefetch(&rel).await?;
        }
        let _g = self.lock.write().await;
        let path = self.path_of(ino)?;
        let (m, rel) = self.resolve(&path);
        m.overlay.setattr(&rel, set).await?;
        self.attr_of(&path).await
    }

    /// Creates a regular file. With `exclusive == false`, an existing file is
    /// returned as-is.
    pub async fn create(&self, parent: u64, name: &str, mode: u32, exclusive: bool) -> FsResult<Attr> {
        let _g = self.lock.write().await;
        check_name(name)?;
        let path = self.child_path(parent, name).await?;
        if let Some(a) = self.stat_path(&path).await? {
            if exclusive || a.is_dir() {
                return Err(Errno::EXIST);
            }
            return Ok(self.with_ino(&path, a));
        }
        let (m, rel) = self.resolve(&path);
        m.overlay.create(&rel, mode).await?;
        self.attr_of(&path).await
    }

    pub async fn mkdir(&self, parent: u64, name: &str, mode: u32) -> FsResult<Attr> {
        let _g = self.lock.write().await;
        check_name(name)?;
        let path = self.child_path(parent, name).await?;
        let (m, rel) = self.resolve(&path);
        m.overlay.mkdir(&rel, mode).await?;
        self.attr_of(&path).await
    }

    pub async fn symlink(&self, parent: u64, name: &str, target: &str) -> FsResult<Attr> {
        let _g = self.lock.write().await;
        check_name(name)?;
        let path = self.child_path(parent, name).await?;
        let (m, rel) = self.resolve(&path);
        m.overlay.symlink(&rel, target).await?;
        self.attr_of(&path).await
    }

    pub async fn remove(&self, parent: u64, name: &str, dir: bool) -> FsResult<()> {
        let _g = self.lock.write().await;
        let path = self.child_path(parent, name).await?;
        if self.is_busy(&path) {
            return Err(Errno::BUSY);
        }
        let (m, rel) = self.resolve(&path);
        m.overlay.remove(&rel, dir).await?;
        self.inodes.lock().forget(&path);
        Ok(())
    }

    pub async fn rename(&self, parent: u64, name: &str, new_parent: u64, new_name: &str) -> FsResult<()> {
        let _g = self.lock.write().await;
        let from = self.child_path(parent, name).await?;
        let to = self.child_path(new_parent, new_name).await?;
        if from == to {
            return Ok(());
        }
        if to.starts_with(&format!("{from}/")) {
            return Err(Errno::INVAL);
        }
        if self.is_busy(&from) || self.is_busy(&to) {
            return Err(Errno::BUSY);
        }
        let (m1, rel_from) = self.resolve(&from);
        let (m2, rel_to) = self.resolve(&to);
        if !std::ptr::eq(m1, m2) {
            return Err(Errno::XDEV);
        }
        m1.overlay.rename(&rel_from, &rel_to).await?;
        self.inodes.lock().rename(&from, &to);
        Ok(())
    }
}
