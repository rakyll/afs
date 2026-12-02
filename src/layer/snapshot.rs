use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::BoxFuture;
use parking_lot::Mutex;

use super::{split, Attr, Kind, Lower};
use crate::blob::Store;
use crate::error::{Errno, FsResult};
use crate::snapshot::{self, Entry, Node, Snapshot, Span};

type Dir = Arc<BTreeMap<String, Arc<Entry>>>;

/// A snapshot exposed as a read-only layer. Directories are loaded as they
/// are visited, and only the chunks a read touches are downloaded.
pub struct SnapshotLower {
    store: Arc<Store>,
    id: String,
    root: Arc<Entry>,
    dirs: Mutex<HashMap<String, Dir>>,
    spans: Mutex<HashMap<String, Arc<Vec<Span>>>>,
}

fn io_error(what: &str, path: &str, e: anyhow::Error) -> Errno {
    tracing::warn!("{what} {path}: {e:#}");
    Errno::IO
}

impl SnapshotLower {
    pub async fn open(store: Arc<Store>, snapshot: &Snapshot) -> anyhow::Result<SnapshotLower> {
        let root = Arc::new(snapshot::entry(&store, &snapshot.root).await?);
        Ok(SnapshotLower {
            store,
            id: snapshot.summary.short_id().to_string(),
            root,
            dirs: Mutex::new(HashMap::new()),
            spans: Mutex::new(HashMap::new()),
        })
    }

    fn attr(node: &Node) -> Attr {
        let mtime = node.mtime();
        match node {
            Node::Dir { mode, .. } => Attr::dir(*mode, mtime),
            Node::File { mode, size, .. } => Attr::file(*size, *mode, mtime),
            Node::Symlink { target, .. } => {
                Attr { ino: 0, kind: Kind::Symlink, size: target.len() as u64, mode: 0o777, mtime }
            }
        }
    }

    fn entry<'a>(&'a self, path: &'a str) -> BoxFuture<'a, FsResult<Option<Arc<Entry>>>> {
        Box::pin(async move {
            if path.is_empty() {
                return Ok(Some(self.root.clone()));
            }
            let (parent, name) = split(path);
            Ok(self.dir(parent).await?.and_then(|d| d.get(name).cloned()))
        })
    }

    /// The directory's entries, or `None` if `path` is missing or not a directory.
    async fn dir(&self, path: &str) -> FsResult<Option<Dir>> {
        if let Some(d) = self.dirs.lock().get(path) {
            return Ok(Some(d.clone()));
        }
        let Some(e) = self.entry(path).await? else { return Ok(None) };
        let Node::Dir { entries, .. } = &e.node else { return Ok(None) };
        let kids = snapshot::children(&self.store, entries)
            .await
            .map_err(|e| io_error("loading directory", path, e))?;
        let d: Dir = Arc::new(kids.into_iter().map(|e| (e.name.clone(), Arc::new(e))).collect());
        self.dirs.lock().insert(path.to_string(), d.clone());
        Ok(Some(d))
    }

    async fn spans(&self, path: &str) -> FsResult<Arc<Vec<Span>>> {
        if let Some(s) = self.spans.lock().get(path) {
            return Ok(s.clone());
        }
        let e = self.entry(path).await?.ok_or(Errno::NOENT)?;
        let parts = match &e.node {
            Node::File { parts, .. } => parts,
            Node::Dir { .. } => return Err(Errno::ISDIR),
            Node::Symlink { .. } => return Err(Errno::INVAL),
        };
        let spans = Arc::new(
            snapshot::spans(&self.store, parts)
                .await
                .map_err(|e| io_error("loading", path, e))?,
        );
        self.spans.lock().insert(path.to_string(), spans.clone());
        Ok(spans)
    }
}

#[async_trait]
impl Lower for SnapshotLower {
    fn describe(&self) -> String {
        format!("snapshot:{}", self.id)
    }

    async fn stat(&self, path: &str) -> FsResult<Option<Attr>> {
        Ok(self.entry(path).await?.map(|e| Self::attr(&e.node)))
    }

    async fn list(&self, path: &str) -> FsResult<Vec<(String, Attr)>> {
        match self.dir(path).await? {
            Some(d) => Ok(d.iter().map(|(n, e)| (n.clone(), Self::attr(&e.node))).collect()),
            None if self.entry(path).await?.is_some() => Err(Errno::NOTDIR),
            None => Err(Errno::NOENT),
        }
    }

    async fn read(&self, path: &str, offset: u64, len: u32) -> FsResult<Vec<u8>> {
        let spans = self.spans(path).await?;
        snapshot::read(&self.store, &spans, offset, len)
            .await
            .map_err(|e| io_error("reading", path, e))
    }

    async fn readlink(&self, path: &str) -> FsResult<String> {
        match self.entry(path).await?.as_deref() {
            Some(Entry { node: Node::Symlink { target, .. }, .. }) => Ok(target.clone()),
            _ => Err(Errno::INVAL),
        }
    }

    async fn prefetch(&self, path: &str) -> FsResult<()> {
        if let Some(Entry { node: Node::File { .. }, .. }) = self.entry(path).await?.as_deref() {
            let spans = self.spans(path).await?;
            snapshot::fetch(&self.store, &spans)
                .await
                .map_err(|e| io_error("fetching", path, e))?;
        }
        Ok(())
    }

    async fn copy_to(&self, path: &str, dest: &std::path::Path) -> FsResult<()> {
        let spans = self.spans(path).await?;
        snapshot::write_file(&self.store, &spans, dest)
            .await
            .map_err(|e| io_error("copying", path, e))
    }
}
