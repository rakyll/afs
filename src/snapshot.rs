//! Workspace snapshots, stored Perkeep-style as a tree of schema blobs.
//!
//! Each regular file is split into content-defined chunks (see `rollsum`),
//! described by a `file` schema blob. Each directory is a `directory` blob
//! pointing at a `static-set` of its entries. A snapshot is an `afs-snapshot`
//! blob naming the root directory, plus a root marker so it can be listed.
//! Everything is content-addressed, so unchanged chunks, files, and subtrees
//! are stored once across all snapshots.

use std::io::{Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{bail, Context};
use futures::future::BoxFuture;
use futures::{StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use crate::blob::{BlobRef, Store};
use crate::layer::{from_unix_secs, join, pread, split, unix_secs, Kind};
use crate::rollsum::Chunker;
use crate::schema::{format_time, parse_time, Blob, Common, Part, Schema, MAX_REFS};
use crate::vfs::{Vfs, HIDDEN_PREFIX};

/// Files read, written, or restored at once.
const FILE_CONCURRENCY: usize = 16;
/// Schema blobs fetched at once while loading a directory.
const FETCH_CONCURRENCY: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Summary {
    /// The snapshot blob's ref.
    pub id: String,
    pub created_at: i64,
    pub label: Option<String>,
    pub files: u64,
    pub bytes: u64,
}

impl Summary {
    /// The id as shown to users: enough of the digest to be unique in practice.
    pub fn short_id(&self) -> &str {
        let hex = self.id.split_once('-').map_or(self.id.as_str(), |(_, h)| h);
        &hex[..hex.len().min(16)]
    }
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    /// The root `directory` blob.
    pub root: BlobRef,
    pub summary: Summary,
}

/// A decoded file, directory, or symlink schema blob.
#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub node: Node,
}

#[derive(Debug, Clone)]
pub enum Node {
    Dir { mode: u32, mtime: i64, entries: BlobRef },
    File { mode: u32, mtime: i64, size: u64, parts: Vec<Part> },
    Symlink { mtime: i64, target: String },
}

impl Node {
    pub fn mtime(&self) -> SystemTime {
        let secs = match self {
            Node::Dir { mtime, .. } | Node::File { mtime, .. } | Node::Symlink { mtime, .. } => *mtime,
        };
        from_unix_secs(secs, 0)
    }
}

/// A contiguous run of a file's bytes: `size` bytes at `start` in the file
/// come from `blob` at `offset`, or are zeros if there is no blob.
#[derive(Debug, Clone)]
pub struct Span {
    pub start: u64,
    pub size: u64,
    pub blob: Option<BlobRef>,
    pub offset: u64,
}

async fn load(store: &Store, r: &BlobRef) -> anyhow::Result<Schema> {
    let data = store.get(r).await?;
    Ok(Blob::parse(&data).with_context(|| format!("parsing schema blob {r}"))?.schema)
}

async fn put(store: &Store, schema: Schema) -> anyhow::Result<BlobRef> {
    store.put(Blob::new(schema).to_bytes()).await
}

/// Loads a file, directory, or symlink blob.
pub async fn entry(store: &Store, r: &BlobRef) -> anyhow::Result<Entry> {
    let (common, node) = match load(store, r).await? {
        Schema::Directory { common, entries } => {
            let node = Node::Dir { mode: common.mode(0o755), mtime: common.mtime(), entries };
            (common, node)
        }
        Schema::File { common, parts } => {
            let size = parts.iter().map(|p| p.size).sum();
            let node = Node::File { mode: common.mode(0o644), mtime: common.mtime(), size, parts };
            (common, node)
        }
        Schema::Symlink { common, symlink_target } => {
            let node = Node::Symlink { mtime: common.mtime(), target: symlink_target };
            (common, node)
        }
        _ => bail!("blob {r} is not a file, directory, or symlink"),
    };
    Ok(Entry { name: common.file_name, node })
}

/// Returns the members of a static-set, following `mergeSets`.
fn members<'a>(store: &'a Store, set: &'a BlobRef) -> BoxFuture<'a, anyhow::Result<Vec<BlobRef>>> {
    Box::pin(async move {
        let Schema::StaticSet { mut members, merge_sets } = load(store, set).await? else {
            bail!("blob {set} is not a static-set");
        };
        for sub in &merge_sets {
            members.extend(self::members(store, sub).await?);
        }
        Ok(members)
    })
}

/// Loads a directory's entries (from its `entries` static-set).
pub async fn children(store: &Store, entries: &BlobRef) -> anyhow::Result<Vec<Entry>> {
    let children: Vec<Entry> = futures::stream::iter(members(store, entries).await?)
        .map(|m| async move { entry(store, &m).await })
        .buffered(FETCH_CONCURRENCY)
        .try_collect()
        .await?;
    for c in &children {
        // Names come from the store: never let one escape its directory.
        if c.name.is_empty() || c.name == "." || c.name == ".." || c.name.contains(['/', '\0']) {
            bail!("invalid entry name {:?} in {entries}", c.name);
        }
    }
    Ok(children)
}

/// Resolves a file's parts, following `bytesRef` trees, into flat spans.
pub async fn spans(store: &Store, parts: &[Part]) -> anyhow::Result<Vec<Span>> {
    let mut out = Vec::new();
    flatten(store, parts, 0, &mut out).await?;
    Ok(out)
}

fn flatten<'a>(store: &'a Store, parts: &'a [Part], base: u64, out: &'a mut Vec<Span>) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
        let mut pos = base;
        for p in parts {
            match (&p.blob_ref, &p.bytes_ref) {
                (Some(_), Some(_)) => bail!("part has both blobRef and bytesRef"),
                (_, Some(r)) => {
                    let Schema::Bytes { parts: sub } = load(store, r).await? else {
                        bail!("blob {r} is not a bytes blob");
                    };
                    let mut inner = Vec::new();
                    flatten(store, &sub, 0, &mut inner).await?;
                    // Keep only the referenced range [offset, offset+size).
                    let (lo, hi) = (p.offset, p.offset + p.size);
                    for s in inner {
                        let (a, b) = (s.start.max(lo), (s.start + s.size).min(hi));
                        if a < b {
                            out.push(Span { start: pos + a - lo, size: b - a, blob: s.blob, offset: s.offset + a - s.start });
                        }
                    }
                }
                (blob, None) => out.push(Span { start: pos, size: p.size, blob: blob.clone(), offset: p.offset }),
            }
            pos += p.size;
        }
        Ok(())
    })
}

/// Reads `len` bytes of span `s` starting `from` bytes into it.
async fn read_span(store: &Store, s: &Span, from: u64, len: u64) -> anyhow::Result<Vec<u8>> {
    match &s.blob {
        Some(r) => {
            let data = pread(&store.local(r).await?, s.offset + from, len as u32)?;
            if (data.len() as u64) < len {
                bail!("blob {r} is shorter than the file says");
            }
            Ok(data)
        }
        None => Ok(vec![0; len as usize]),
    }
}

/// Reads up to `len` bytes at `offset` from a file's spans.
pub async fn read(store: &Store, spans: &[Span], offset: u64, len: u32) -> anyhow::Result<Vec<u8>> {
    let end = offset + len as u64;
    let mut out = Vec::new();
    let first = spans.partition_point(|s| s.start + s.size <= offset);
    for s in spans[first..].iter().take_while(|s| s.start < end) {
        let from = offset.max(s.start) - s.start;
        let to = end.min(s.start + s.size) - s.start;
        out.extend(read_span(store, s, from, to - from).await?);
    }
    Ok(out)
}

/// Downloads every chunk of a file into the local cache.
pub async fn fetch(store: &Store, spans: &[Span]) -> anyhow::Result<()> {
    let refs: Vec<BlobRef> = spans.iter().filter_map(|s| s.blob.clone()).collect();
    futures::stream::iter(refs)
        .map(|r| async move { store.local(&r).await })
        .buffer_unordered(FETCH_CONCURRENCY)
        .try_collect::<Vec<_>>()
        .await?;
    Ok(())
}

/// Writes a file's content to `dest`.
pub async fn write_file(store: &Store, spans: &[Span], dest: &Path) -> anyhow::Result<()> {
    fetch(store, spans).await?;
    let mut out = std::fs::File::create(dest)?;
    let mut size = 0;
    for s in spans {
        match &s.blob {
            Some(_) => {
                out.seek(SeekFrom::Start(s.start))?;
                out.write_all(&read_span(store, s, 0, s.size).await?)?;
            }
            None => {} // a hole: left sparse
        }
        size = s.start + s.size;
    }
    out.set_len(size)?;
    Ok(())
}

/// Lists the snapshots in the store, oldest first.
pub async fn list(store: &Store) -> anyhow::Result<Vec<Summary>> {
    let mut out: Vec<Summary> = futures::stream::iter(store.roots().await?)
        .map(|r| async move { anyhow::Ok(open(store, &r).await?.summary) })
        .buffer_unordered(FETCH_CONCURRENCY)
        .try_collect()
        .await?;
    out.sort_by_key(|s| s.created_at);
    Ok(out)
}

async fn open(store: &Store, r: &BlobRef) -> anyhow::Result<Snapshot> {
    let Schema::Snapshot { root, created_at, label, files, bytes } = load(store, r).await? else {
        bail!("blob {r} is not a snapshot");
    };
    let summary = Summary { id: r.to_string(), created_at: parse_time(&created_at), label, files, bytes };
    Ok(Snapshot { root, summary })
}

/// Finds a snapshot by full ref or by a unique prefix of its digest.
pub async fn find(store: &Store, id: &str) -> anyhow::Result<Snapshot> {
    if let Ok(r) = BlobRef::parse(id) {
        return open(store, &r).await;
    }
    let prefix = id.split_once('-').map_or(id, |(_, h)| h);
    let roots = store.roots().await?;
    let matches: Vec<_> = roots.iter().filter(|r| r.hex().starts_with(prefix)).collect();
    match matches.as_slice() {
        [r] => open(store, r).await,
        [] => bail!("snapshot {id} not found in {}", store.url()),
        _ => bail!("snapshot id {id} is ambiguous"),
    }
}

fn mtime_secs(t: SystemTime) -> i64 {
    unix_secs(t).0
}

/// Stores a list of parts, nesting them in `bytes` blobs if there are too
/// many for one schema blob.
async fn shrink_parts(store: &Store, mut parts: Vec<Part>) -> anyhow::Result<Vec<Part>> {
    while parts.len() > MAX_REFS {
        let mut next = Vec::new();
        for group in parts.chunks(MAX_REFS) {
            let size = group.iter().map(|p| p.size).sum();
            let r = put(store, Schema::Bytes { parts: group.to_vec() }).await?;
            next.push(Part { blob_ref: None, bytes_ref: Some(r), size, offset: 0 });
        }
        parts = next;
    }
    Ok(parts)
}

/// Stores a static-set, splitting it with `mergeSets` if it is too large.
async fn put_set(store: &Store, members: Vec<BlobRef>) -> anyhow::Result<BlobRef> {
    if members.len() <= MAX_REFS {
        return put(store, Schema::StaticSet { members, merge_sets: vec![] }).await;
    }
    let mut sets = Vec::new();
    for group in members.chunks(MAX_REFS) {
        sets.push(put(store, Schema::StaticSet { members: group.to_vec(), merge_sets: vec![] }).await?);
    }
    while sets.len() > MAX_REFS {
        let mut next = Vec::new();
        for group in sets.chunks(MAX_REFS) {
            next.push(put(store, Schema::StaticSet { members: vec![], merge_sets: group.to_vec() }).await?);
        }
        sets = next;
    }
    put(store, Schema::StaticSet { members: vec![], merge_sets: sets }).await
}

/// Chunks a file out of the VFS and stores it. Returns its parts and size.
async fn put_content(vfs: &Vfs, store: &Store, path: &str) -> anyhow::Result<(Vec<Part>, u64)> {
    let mut chunker = Chunker::default();
    let mut parts = Vec::new();
    let mut off = 0u64;
    loop {
        let data = vfs.read_path(path, off, 1 << 20).await?;
        if data.is_empty() {
            break;
        }
        off += data.len() as u64;
        for chunk in chunker.push(&data) {
            parts.push(Part { size: chunk.len() as u64, blob_ref: Some(store.put(chunk).await?), bytes_ref: None, offset: 0 });
        }
    }
    if let Some(chunk) = chunker.finish() {
        parts.push(Part { size: chunk.len() as u64, blob_ref: Some(store.put(chunk).await?), bytes_ref: None, offset: 0 });
    }
    Ok((shrink_parts(store, parts).await?, off))
}

/// Stores the subtree at `path`. Returns its schema blob, file count, and bytes.
fn put_tree<'a>(vfs: &'a Vfs, store: &'a Store, files: &'a Semaphore, path: String) -> BoxFuture<'a, anyhow::Result<(BlobRef, u64, u64)>> {
    Box::pin(async move {
        let attr = vfs.stat_path(&path).await?.with_context(|| format!("{path} vanished"))?;
        let common = |mode| Common::new(split(&path).1, mode, mtime_secs(attr.mtime));
        Ok(match attr.kind {
            Kind::File => {
                let _permit = files.acquire().await?;
                let (parts, size) = put_content(vfs, store, &path).await.with_context(|| format!("snapshotting {path}"))?;
                (put(store, Schema::File { common: common(Some(attr.mode)), parts }).await?, 1, size)
            }
            Kind::Symlink => {
                let symlink_target = vfs.readlink_path(&path).await?;
                (put(store, Schema::Symlink { common: common(None), symlink_target }).await?, 0, 0)
            }
            Kind::Dir => {
                let mut names: Vec<String> = vfs.list_path(&path).await?.into_iter().map(|(n, _)| n).collect();
                names.sort();
                names.retain(|n| !n.starts_with(HIDDEN_PREFIX) && !vfs.excluded_from_snapshot(&join(&path, n)));
                let kids = futures::future::try_join_all(names.iter().map(|n| put_tree(vfs, store, files, join(&path, n)))).await?;
                let (mut nfiles, mut nbytes) = (0, 0);
                let members = kids
                    .into_iter()
                    .map(|(r, f, b)| {
                        nfiles += f;
                        nbytes += b;
                        r
                    })
                    .collect();
                let entries = put_set(store, members).await?;
                (put(store, Schema::Directory { common: common(Some(attr.mode)), entries }).await?, nfiles, nbytes)
            }
        })
    })
}

/// Snapshots the merged workspace. Writers are paused for the duration so the
/// snapshot is a consistent point-in-time view.
pub async fn create(vfs: &Vfs, store: &Store, label: Option<String>) -> anyhow::Result<Snapshot> {
    let _frozen = vfs.freeze().await;
    let files = Semaphore::new(FILE_CONCURRENCY);
    let (root, nfiles, nbytes) = put_tree(vfs, store, &files, String::new()).await?;
    let created_at = mtime_secs(SystemTime::now());
    let r = put(
        store,
        Schema::Snapshot { root: root.clone(), created_at: format_time(created_at), label: label.clone(), files: nfiles, bytes: nbytes },
    )
    .await?;
    store.add_root(&r).await?;
    let summary = Summary { id: r.to_string(), created_at, label, files: nfiles, bytes: nbytes };
    Ok(Snapshot { root, summary })
}

fn set_meta(p: &Path, mode: u32, mtime: i64) -> anyhow::Result<()> {
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))?;
    std::fs::set_times(p, std::fs::FileTimes::new().set_modified(from_unix_secs(mtime, 0)))?;
    Ok(())
}

fn restore_node<'a>(store: &'a Store, files: &'a Semaphore, node: Node, p: PathBuf) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
        match node {
            Node::Dir { mode, mtime, entries } => {
                std::fs::create_dir_all(&p)?;
                let kids = children(store, &entries).await?;
                futures::future::try_join_all(kids.into_iter().map(|e| restore_node(store, files, e.node, p.join(&e.name)))).await?;
                // Last, since creating children bumps the mtime.
                set_meta(&p, mode, mtime)?;
            }
            Node::File { mode, mtime, parts, .. } => {
                let _permit = files.acquire().await?;
                write_file(store, &spans(store, &parts).await?, &p).await.with_context(|| format!("restoring {}", p.display()))?;
                set_meta(&p, mode, mtime)?;
            }
            Node::Symlink { target, .. } => std::os::unix::fs::symlink(target, &p)?,
        }
        Ok(())
    })
}

/// Materializes a snapshot into `dest` (which must be empty or not exist).
pub async fn restore(store: &Store, snapshot: &Snapshot, dest: &Path) -> anyhow::Result<()> {
    if dest.exists() && std::fs::read_dir(dest)?.next().is_some() {
        bail!("{} is not empty", dest.display());
    }
    let root = entry(store, &snapshot.root).await?;
    let files = Semaphore::new(FILE_CONCURRENCY);
    restore_node(store, &files, root.node, dest.to_path_buf()).await
}
