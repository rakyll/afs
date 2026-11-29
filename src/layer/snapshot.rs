use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;

use super::{pread, Attr, Kind, Lower};
use crate::error::{Errno, FsResult};
use crate::snapshot::{node_mtime, Manifest, Node, Store};

/// A snapshot exposed as a read-only layer; blobs are fetched lazily.
pub struct SnapshotLower {
    store: Arc<Store>,
    manifest: Manifest,
    cache_dir: PathBuf,
}

impl SnapshotLower {
    pub fn new(store: Arc<Store>, manifest: Manifest, cache_dir: PathBuf) -> SnapshotLower {
        SnapshotLower { store, manifest, cache_dir }
    }

    fn attr(node: &Node) -> Attr {
        let mtime = node_mtime(node);
        match node {
            Node::Dir { mode, .. } => Attr::dir(*mode, mtime),
            Node::File { mode, size, .. } => Attr::file(*size, *mode, mtime),
            Node::Symlink { target, .. } => {
                Attr { ino: 0, kind: Kind::Symlink, size: target.len() as u64, mode: 0o777, mtime }
            }
        }
    }

    async fn blob(&self, path: &str) -> FsResult<PathBuf> {
        match self.manifest.lookup(path) {
            Some(Node::File { hash, .. }) => self.store.cached_blob(hash, &self.cache_dir).await.map_err(|e| {
                tracing::warn!("fetching blob for {path}: {e:#}");
                Errno::IO
            }),
            Some(Node::Dir { .. }) => Err(Errno::ISDIR),
            Some(Node::Symlink { .. }) => Err(Errno::INVAL),
            None => Err(Errno::NOENT),
        }
    }
}

#[async_trait]
impl Lower for SnapshotLower {
    fn describe(&self) -> String {
        format!("snapshot:{}", self.manifest.summary.id)
    }

    async fn stat(&self, path: &str) -> FsResult<Option<Attr>> {
        Ok(self.manifest.lookup(path).map(Self::attr))
    }

    async fn list(&self, path: &str) -> FsResult<Vec<(String, Attr)>> {
        match self.manifest.lookup(path) {
            Some(Node::Dir { entries, .. }) => {
                Ok(entries.iter().map(|(n, node)| (n.clone(), Self::attr(node))).collect())
            }
            Some(_) => Err(Errno::NOTDIR),
            None => Err(Errno::NOENT),
        }
    }

    async fn read(&self, path: &str, offset: u64, len: u32) -> FsResult<Vec<u8>> {
        pread(&self.blob(path).await?, offset, len)
    }

    async fn readlink(&self, path: &str) -> FsResult<String> {
        match self.manifest.lookup(path) {
            Some(Node::Symlink { target, .. }) => Ok(target.clone()),
            _ => Err(Errno::INVAL),
        }
    }

    async fn prefetch(&self, path: &str) -> FsResult<()> {
        if let Some(Node::File { .. }) = self.manifest.lookup(path) {
            self.blob(path).await?;
        }
        Ok(())
    }

    async fn copy_to(&self, path: &str, dest: &std::path::Path) -> FsResult<()> {
        std::fs::copy(self.blob(path).await?, dest)?;
        Ok(())
    }
}
