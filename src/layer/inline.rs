use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;

use super::{split, Attr, Lower};
use crate::error::{Errno, FsResult};

/// Files given inline in the config (e.g. an `AGENTS.md`), layered over a
/// mount's source. Inline files win over the source; missing parent
/// directories are synthesized.
pub struct InlineLower {
    base: Option<Arc<dyn Lower>>,
    /// Path relative to the mount -> content.
    files: BTreeMap<String, Arc<[u8]>>,
    /// Every ancestor directory of an inline file, including the root "".
    dirs: HashSet<String>,
    mtime: SystemTime,
}

impl InlineLower {
    pub fn new(base: Option<Arc<dyn Lower>>, files: Vec<(String, String)>) -> InlineLower {
        let mut dirs = HashSet::new();
        let files: BTreeMap<String, Arc<[u8]>> = files
            .into_iter()
            .map(|(path, content)| {
                let mut dir = split(&path).0;
                loop {
                    dirs.insert(dir.to_string());
                    if dir.is_empty() {
                        break;
                    }
                    dir = split(dir).0;
                }
                (path, Arc::from(content.into_bytes()))
            })
            .collect();
        InlineLower { base, files, dirs, mtime: SystemTime::now() }
    }

    fn file_attr(&self, content: &[u8]) -> Attr {
        Attr::file(content.len() as u64, 0o644, self.mtime)
    }

    /// Whether an inline file sits at a proper ancestor of `path`, hiding
    /// whatever the base has below it.
    fn shadowed(&self, path: &str) -> bool {
        let mut cur = path;
        while !cur.is_empty() {
            cur = split(cur).0;
            if self.files.contains_key(cur) {
                return true;
            }
        }
        false
    }

    async fn base_stat(&self, path: &str) -> FsResult<Option<Attr>> {
        match &self.base {
            Some(b) if !self.shadowed(path) => b.stat(path).await,
            _ => Ok(None),
        }
    }

    fn base_for(&self, path: &str) -> FsResult<&Arc<dyn Lower>> {
        match &self.base {
            Some(b) if !self.shadowed(path) => Ok(b),
            _ => Err(Errno::NOENT),
        }
    }
}

#[async_trait]
impl Lower for InlineLower {
    fn describe(&self) -> String {
        let n = self.files.len();
        match &self.base {
            Some(b) => format!("{} + {n} inline file(s)", b.describe()),
            None => format!("{n} inline file(s)"),
        }
    }

    async fn stat(&self, path: &str) -> FsResult<Option<Attr>> {
        if let Some(c) = self.files.get(path) {
            return Ok(Some(self.file_attr(c)));
        }
        let base = self.base_stat(path).await?;
        if self.dirs.contains(path) {
            return Ok(Some(match base {
                Some(a) if a.is_dir() => a,
                _ => Attr::dir(0o755, self.mtime),
            }));
        }
        Ok(base)
    }

    async fn list(&self, path: &str) -> FsResult<Vec<(String, Attr)>> {
        let mut entries = BTreeMap::new();
        if let Some(base) = &self.base {
            if self.base_stat(path).await?.is_some_and(|a| a.is_dir()) {
                entries.extend(base.list(path).await?);
            }
        }
        let children = self.files.keys().chain(self.dirs.iter()).filter(|p| !p.is_empty() && split(p).0 == path);
        for child in children {
            if let Some(attr) = self.stat(child).await? {
                entries.insert(split(child).1.to_string(), attr);
            }
        }
        Ok(entries.into_iter().collect())
    }

    async fn read(&self, path: &str, offset: u64, len: u32) -> FsResult<Vec<u8>> {
        if let Some(c) = self.files.get(path) {
            let start = (offset as usize).min(c.len());
            let end = start.saturating_add(len as usize).min(c.len());
            return Ok(c[start..end].to_vec());
        }
        if self.dirs.contains(path) {
            return Err(Errno::ISDIR);
        }
        self.base_for(path)?.read(path, offset, len).await
    }

    async fn readlink(&self, path: &str) -> FsResult<String> {
        if self.files.contains_key(path) || self.dirs.contains(path) {
            return Err(Errno::INVAL);
        }
        self.base_for(path)?.readlink(path).await
    }

    async fn prefetch(&self, path: &str) -> FsResult<()> {
        if self.files.contains_key(path) || self.dirs.contains(path) {
            return Ok(());
        }
        match self.base_for(path) {
            Ok(b) => b.prefetch(path).await,
            Err(_) => Ok(()),
        }
    }

    async fn copy_to(&self, path: &str, dest: &Path) -> FsResult<()> {
        if let Some(c) = self.files.get(path) {
            std::fs::write(dest, c)?;
            return Ok(());
        }
        self.base_for(path)?.copy_to(path, dest).await
    }
}

/// Splits workspace-relative inline files among mounts: returns, for each
/// mount path, the files it owns with paths relative to that mount.
pub fn assign<'a>(mount_paths: &[&str], files: impl IntoIterator<Item = (&'a str, &'a str)>) -> Vec<Vec<(String, String)>> {
    let mut out = vec![Vec::new(); mount_paths.len()];
    for (path, content) in files {
        let owner = mount_paths
            .iter()
            .enumerate()
            .filter_map(|(i, m)| {
                let rel = if m.is_empty() {
                    Some(path)
                } else {
                    path.strip_prefix(m).and_then(|r| r.strip_prefix('/'))
                };
                rel.map(|r| (i, m.len(), r))
            })
            .max_by_key(|(_, len, _)| *len);
        if let Some((i, _, rel)) = owner {
            out[i].push((rel.to_string(), content.to_string()));
        }
    }
    out
}
