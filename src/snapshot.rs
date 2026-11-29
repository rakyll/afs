//! Content-addressed workspace snapshots.
//!
//! Layout inside the store (a local directory or a GCS prefix):
//!
//! ```text
//! blobs/<h[0..2]>/<blake3>   file contents, deduplicated across all snapshots
//! snapshots/<id>.json        full manifest (directory tree)
//! index/<id>.json            small summary used by `snapshot list`
//! ```

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{bail, Context};
use futures::future::BoxFuture;
use futures::{StreamExt, TryStreamExt};
use object_store::buffered::BufWriter;
use object_store::gcp::GoogleCloudStorageBuilder;
use object_store::local::LocalFileSystem;
use object_store::path::Path as ObjPath;
use object_store::prefix::PrefixStore;
use object_store::{ObjectStore, ObjectStoreExt, PutPayload};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use crate::layer::{from_unix_secs, join, unix_secs, Kind};
use crate::vfs::Vfs;

const CONCURRENCY: usize = 16;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Node {
    Dir {
        mode: u32,
        mtime: i64,
        entries: BTreeMap<String, Node>,
    },
    File {
        mode: u32,
        mtime: i64,
        size: u64,
        hash: String,
    },
    Symlink {
        mtime: i64,
        target: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Summary {
    pub id: String,
    pub created_at: i64,
    pub label: Option<String>,
    pub files: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u32,
    #[serde(flatten)]
    pub summary: Summary,
    pub root: Node,
}

impl Manifest {
    /// Finds the node at a relative path.
    pub fn lookup(&self, path: &str) -> Option<&Node> {
        let mut node = &self.root;
        for comp in path.split('/').filter(|c| !c.is_empty()) {
            match node {
                Node::Dir { entries, .. } => node = entries.get(comp)?,
                _ => return None,
            }
        }
        Some(node)
    }
}

pub struct Store {
    os: Arc<dyn ObjectStore>,
    url: String,
}

impl Store {
    /// Opens `gs://bucket/prefix`, `file:///abs/path`, or a plain local path.
    pub fn open(url: &str) -> anyhow::Result<Store> {
        let os: Arc<dyn ObjectStore> = if let Some(rest) = url.strip_prefix("gs://") {
            let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
            let gcs = GoogleCloudStorageBuilder::from_env()
                .with_bucket_name(bucket)
                .build()?;
            let prefix = prefix.trim_matches('/');
            if prefix.is_empty() {
                Arc::new(gcs)
            } else {
                Arc::new(PrefixStore::new(gcs, prefix))
            }
        } else {
            let path = url.strip_prefix("file://").unwrap_or(url);
            std::fs::create_dir_all(path)
                .with_context(|| format!("creating snapshot store {path}"))?;
            Arc::new(LocalFileSystem::new_with_prefix(path)?)
        };
        Ok(Store { os, url: url.to_string() })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    fn blob_path(hash: &str) -> ObjPath {
        ObjPath::from(format!("blobs/{}/{hash}", &hash[..2]))
    }

    async fn has_blob(&self, hash: &str) -> anyhow::Result<bool> {
        match self.os.head(&Self::blob_path(hash)).await {
            Ok(_) => Ok(true),
            Err(object_store::Error::NotFound { .. }) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    async fn put_blob(&self, hash: &str, local: &Path) -> anyhow::Result<()> {
        let mut src = tokio::fs::File::open(local).await?;
        let mut w = BufWriter::new(self.os.clone(), Self::blob_path(hash));
        tokio::io::copy(&mut src, &mut w).await?;
        w.shutdown().await?;
        Ok(())
    }

    /// Downloads a blob into `cache_dir/blobs` (once) and returns its local path.
    pub async fn cached_blob(&self, hash: &str, cache_dir: &Path) -> anyhow::Result<PathBuf> {
        let dir = cache_dir.join("blobs");
        let local = dir.join(hash);
        if local.exists() {
            return Ok(local);
        }
        std::fs::create_dir_all(&dir)?;
        let tmp = dir.join(format!("{hash}.tmp.{}.{:?}", std::process::id(), std::thread::current().id()));
        let mut out = std::fs::File::create(&tmp)?;
        let mut hasher = blake3::Hasher::new();
        let mut stream = self.os.get(&Self::blob_path(hash)).await?.into_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            hasher.update(&chunk);
            out.write_all(&chunk)?;
        }
        if hasher.finalize().to_hex().as_str() != hash {
            let _ = std::fs::remove_file(&tmp);
            bail!("blob {hash} is corrupt in store {}", self.url);
        }
        std::fs::rename(&tmp, &local)?;
        Ok(local)
    }

    async fn put_json<T: Serialize>(&self, path: &str, v: &T) -> anyhow::Result<()> {
        let data = serde_json::to_vec(v)?;
        self.os.put(&ObjPath::from(path), PutPayload::from(data)).await?;
        Ok(())
    }

    async fn get_json<T: for<'de> Deserialize<'de>>(&self, path: &str) -> anyhow::Result<T> {
        let data = self.os.get(&ObjPath::from(path)).await?.bytes().await?;
        Ok(serde_json::from_slice(&data)?)
    }

    pub async fn list(&self) -> anyhow::Result<Vec<Summary>> {
        let metas: Vec<_> = self.os.list(Some(&ObjPath::from("index"))).try_collect().await?;
        let mut out = Vec::new();
        for m in metas {
            out.push(self.get_json::<Summary>(m.location.as_ref()).await?);
        }
        out.sort_by_key(|s| s.created_at);
        Ok(out)
    }

    /// Loads a manifest by full id or unique id prefix.
    pub async fn manifest(&self, id: &str) -> anyhow::Result<Manifest> {
        match self.get_json(&format!("snapshots/{id}.json")).await {
            Ok(m) => return Ok(m),
            Err(e) if !is_not_found(&e) => return Err(e),
            Err(_) => {}
        }
        let matches: Vec<_> = self
            .list()
            .await?
            .into_iter()
            .filter(|s| s.id.starts_with(id))
            .collect();
        match matches.as_slice() {
            [s] => self.get_json(&format!("snapshots/{}.json", s.id)).await,
            [] => bail!("snapshot {id} not found in {}", self.url),
            _ => bail!("snapshot id {id} is ambiguous"),
        }
    }
}

fn is_not_found(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref::<object_store::Error>(), Some(object_store::Error::NotFound { .. }))
}

fn mtime_secs(t: SystemTime) -> i64 {
    unix_secs(t).0
}

/// Walks the merged workspace view and builds the tree. Regular files are
/// recorded with an empty hash and their paths collected for hashing.
fn walk<'a>(vfs: &'a Vfs, path: String, files: &'a mut Vec<String>) -> BoxFuture<'a, anyhow::Result<Node>> {
    Box::pin(async move {
        let attr = vfs.stat_path(&path).await?.with_context(|| format!("{path} vanished"))?;
        Ok(match attr.kind {
            Kind::File => {
                files.push(path);
                Node::File { mode: attr.mode, mtime: mtime_secs(attr.mtime), size: attr.size, hash: String::new() }
            }
            Kind::Symlink => Node::Symlink {
                mtime: mtime_secs(attr.mtime),
                target: vfs.readlink_path(&path).await?,
            },
            Kind::Dir => {
                let mut entries = BTreeMap::new();
                for (name, _) in vfs.list_path(&path).await? {
                    let child = join(&path, &name);
                    if vfs.excluded_from_snapshot(&child) {
                        continue;
                    }
                    entries.insert(name, walk(vfs, child, files).await?);
                }
                Node::Dir { mode: attr.mode, mtime: mtime_secs(attr.mtime), entries }
            }
        })
    })
}

/// Streams a file out of the VFS, hashing it, and uploads it if the store
/// doesn't already have that content. Returns (hash, size).
async fn hash_and_upload(vfs: &Vfs, store: &Store, tmp_dir: &Path, path: &str) -> anyhow::Result<(String, u64)> {
    let tmp = tmp_dir.join(blake3::hash(path.as_bytes()).to_hex().as_str());
    let mut out = std::fs::File::create(&tmp)?;
    let mut hasher = blake3::Hasher::new();
    let mut off = 0u64;
    loop {
        let chunk = vfs.read_path(path, off, 1 << 20).await?;
        if chunk.is_empty() {
            break;
        }
        hasher.update(&chunk);
        out.write_all(&chunk)?;
        off += chunk.len() as u64;
    }
    drop(out);
    let hash = hasher.finalize().to_hex().to_string();
    let res = async {
        if !store.has_blob(&hash).await? {
            store.put_blob(&hash, &tmp).await?;
        }
        anyhow::Ok(())
    }
    .await;
    let _ = std::fs::remove_file(&tmp);
    res?;
    Ok((hash, off))
}

fn fill(node: &mut Node, path: &str, hashes: &HashMap<String, (String, u64)>, files: &mut u64, bytes: &mut u64) {
    match node {
        Node::File { hash, size, .. } => {
            let (h, s) = &hashes[path];
            *hash = h.clone();
            *size = *s;
            *files += 1;
            *bytes += *s;
        }
        Node::Dir { entries, .. } => {
            for (name, child) in entries.iter_mut() {
                fill(child, &join(path, name), hashes, files, bytes);
            }
        }
        Node::Symlink { .. } => {}
    }
}

/// Snapshots the merged workspace. Writers are paused for the duration so the
/// snapshot is a consistent point-in-time view.
pub async fn create(vfs: &Vfs, store: &Store, tmp_dir: &Path, label: Option<String>) -> anyhow::Result<Manifest> {
    std::fs::create_dir_all(tmp_dir)?;
    let _frozen = vfs.freeze().await;

    let mut paths = Vec::new();
    let mut root = walk(vfs, String::new(), &mut paths).await?;

    let hashes: HashMap<String, (String, u64)> = futures::stream::iter(paths)
        .map(|p| async move {
            let r = hash_and_upload(vfs, store, tmp_dir, &p)
                .await
                .with_context(|| format!("snapshotting {p}"))?;
            anyhow::Ok((p, r))
        })
        .buffer_unordered(CONCURRENCY)
        .try_collect()
        .await?;

    let (mut files, mut bytes) = (0, 0);
    fill(&mut root, "", &hashes, &mut files, &mut bytes);

    let mut manifest = Manifest {
        version: 1,
        summary: Summary {
            id: String::new(),
            created_at: mtime_secs(SystemTime::now()),
            label,
            files,
            bytes,
        },
        root,
    };
    let id = blake3::hash(&serde_json::to_vec(&manifest)?).to_hex()[..16].to_string();
    manifest.summary.id = id.clone();
    store.put_json(&format!("snapshots/{id}.json"), &manifest).await?;
    store.put_json(&format!("index/{id}.json"), &manifest.summary).await?;
    Ok(manifest)
}

/// Materializes a snapshot into `dest` (which must be empty or not exist).
pub async fn restore(store: &Store, manifest: &Manifest, dest: &Path, cache_dir: &Path) -> anyhow::Result<()> {
    if dest.exists() && std::fs::read_dir(dest)?.next().is_some() {
        bail!("{} is not empty", dest.display());
    }
    std::fs::create_dir_all(dest)?;

    // Create the directory skeleton and symlinks first, collecting files.
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    let mut stack = vec![(dest.to_path_buf(), &manifest.root)];
    while let Some((p, node)) = stack.pop() {
        match node {
            Node::Dir { mode, mtime, entries } => {
                std::fs::create_dir_all(&p)?;
                dirs.push((p.clone(), *mode, *mtime));
                for (name, child) in entries {
                    stack.push((p.join(name), child));
                }
            }
            Node::Symlink { target, .. } => std::os::unix::fs::symlink(target, &p)?,
            Node::File { mode, mtime, hash, .. } => files.push((p, *mode, *mtime, hash.clone())),
        }
    }

    futures::stream::iter(files)
        .map(|(p, mode, mtime, hash)| async move {
            let blob = store.cached_blob(&hash, cache_dir).await?;
            std::fs::copy(&blob, &p)?;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode))?;
            filetime::set_file_mtime(&p, filetime::FileTime::from_unix_time(mtime, 0))?;
            anyhow::Ok(())
        })
        .buffer_unordered(CONCURRENCY)
        .try_collect::<()>()
        .await?;

    // Apply directory metadata last (children creation bumps mtimes), deepest first.
    for (p, mode, mtime) in dirs.into_iter().rev() {
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode))?;
        filetime::set_file_mtime(&p, filetime::FileTime::from_unix_time(mtime, 0))?;
    }
    Ok(())
}

pub fn node_mtime(node: &Node) -> SystemTime {
    let secs = match node {
        Node::Dir { mtime, .. } | Node::File { mtime, .. } | Node::Symlink { mtime, .. } => *mtime,
    };
    from_unix_secs(secs, 0)
}
