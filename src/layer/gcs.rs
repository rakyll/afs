use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use futures::StreamExt;
use object_store::gcp::GoogleCloudStorageBuilder;
use object_store::path::Path as ObjPath;
use object_store::{ObjectStore, ObjectStoreExt};
use parking_lot::Mutex;

use super::{pread, split, Attr, Lower};
use crate::error::{Errno, FsResult};

#[derive(Clone)]
struct Entry {
    attr: Attr,
    /// Identifies the object's content (etag, or mtime+size) for cache keys.
    version: String,
}

type Listing = Arc<BTreeMap<String, Entry>>;

/// A GCS bucket prefix exposed as a read-only tree.
///
/// Directory listings are fetched lazily and cached (optionally with a TTL so
/// external changes show up). Object bodies are downloaded on first read into a
/// content-keyed cache directory that can be shared by many workspaces.
pub struct GcsLower {
    store: Arc<dyn ObjectStore>,
    bucket: String,
    prefix: String,
    cache_dir: PathBuf,
    ttl: Option<Duration>,
    listings: Mutex<HashMap<String, (Instant, Listing)>>,
    downloads: Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
}

impl GcsLower {
    /// `url` is `gs://bucket[/prefix]`.
    pub fn new(url: &str, cache_dir: &Path, ttl: Option<Duration>) -> anyhow::Result<GcsLower> {
        let rest = url
            .strip_prefix("gs://")
            .ok_or_else(|| anyhow::anyhow!("GCS source must start with gs://: {url}"))?;
        let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
        let store = GoogleCloudStorageBuilder::from_env()
            .with_bucket_name(bucket)
            .build()?;
        let cache_dir = cache_dir.join("gcs");
        std::fs::create_dir_all(&cache_dir)?;
        Ok(GcsLower {
            store: Arc::new(store),
            bucket: bucket.to_string(),
            prefix: prefix.trim_matches('/').to_string(),
            cache_dir,
            ttl,
            listings: Mutex::new(HashMap::new()),
            downloads: Mutex::new(HashMap::new()),
        })
    }

    fn key(&self, path: &str) -> String {
        super::join(&self.prefix, path)
    }

    async fn listing(&self, dir: &str) -> FsResult<Listing> {
        if let Some((at, l)) = self.listings.lock().get(dir) {
            if self.ttl.is_none_or(|ttl| at.elapsed() < ttl) {
                return Ok(l.clone());
            }
        }
        let key = self.key(dir);
        let prefix = (!key.is_empty()).then(|| ObjPath::from(key.as_str()));
        let res = self.store.list_with_delimiter(prefix.as_ref()).await?;
        let mut map = BTreeMap::new();
        for obj in res.objects {
            let Some(name) = obj.location.filename() else { continue };
            // Zero-byte "folder" placeholder objects show up as the directory itself.
            if name.is_empty() || obj.location.as_ref() == key {
                continue;
            }
            let mtime = SystemTime::from(obj.last_modified);
            let version = obj
                .e_tag
                .clone()
                .or(obj.version.clone())
                .unwrap_or_else(|| format!("{}-{}", obj.last_modified.timestamp(), obj.size));
            map.insert(
                name.to_string(),
                Entry { attr: Attr::file(obj.size, 0o644, mtime), version },
            );
        }
        for p in res.common_prefixes {
            if let Some(name) = p.filename() {
                // A "directory" wins over an object with the same name.
                map.insert(
                    name.to_string(),
                    Entry { attr: Attr::dir(0o755, SystemTime::UNIX_EPOCH), version: String::new() },
                );
            }
        }
        let listing = Arc::new(map);
        self.listings
            .lock()
            .insert(dir.to_string(), (Instant::now(), listing.clone()));
        Ok(listing)
    }

    async fn entry(&self, path: &str) -> FsResult<Option<Entry>> {
        let (parent, name) = split(path);
        Ok(self.listing(parent).await?.get(name).cloned())
    }

    async fn download(&self, key: &str, tmp: &Path, local: &Path) -> FsResult<()> {
        let mut out = std::fs::File::create(tmp)?;
        let mut stream = self.store.get(&ObjPath::from(key)).await?.into_stream();
        while let Some(chunk) = stream.next().await {
            out.write_all(&chunk?)?;
        }
        out.sync_all()?;
        std::fs::rename(tmp, local)?;
        Ok(())
    }

    /// Downloads the object (once) into the shared cache and returns its local path.
    async fn cached(&self, path: &str) -> FsResult<PathBuf> {
        let entry = self.entry(path).await?.ok_or(Errno::NOENT)?;
        if entry.attr.is_dir() {
            return Err(Errno::ISDIR);
        }
        let key = self.key(path);
        let id = blake3::hash(format!("{}\0{}\0{}", self.bucket, key, entry.version).as_bytes());
        let local = self.cache_dir.join(id.to_hex().as_str());
        if local.exists() {
            return Ok(local);
        }

        let lock = self
            .downloads
            .lock()
            .entry(local.clone())
            .or_default()
            .clone();
        let _guard = lock.lock().await;
        if local.exists() {
            return Ok(local);
        }
        tracing::debug!("downloading gs://{}/{key}", self.bucket);
        let tmp = local.with_extension(format!("tmp.{}", std::process::id()));
        let res = self.download(&key, &tmp, &local).await;
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        self.downloads.lock().remove(&local);
        res?;
        Ok(local)
    }
}

#[async_trait]
impl Lower for GcsLower {
    fn describe(&self) -> String {
        format!("gs://{}/{}", self.bucket, self.prefix)
    }

    async fn stat(&self, path: &str) -> FsResult<Option<Attr>> {
        if path.is_empty() {
            return Ok(Some(Attr::dir(0o755, SystemTime::UNIX_EPOCH)));
        }
        let (parent, _) = split(path);
        if !parent.is_empty() {
            match self.stat(parent).await? {
                Some(a) if a.is_dir() => {}
                _ => return Ok(None),
            }
        }
        Ok(self.entry(path).await?.map(|e| e.attr))
    }

    async fn list(&self, path: &str) -> FsResult<Vec<(String, Attr)>> {
        Ok(self
            .listing(path)
            .await?
            .iter()
            .map(|(name, e)| (name.clone(), e.attr))
            .collect())
    }

    async fn read(&self, path: &str, offset: u64, len: u32) -> FsResult<Vec<u8>> {
        let local = self.cached(path).await?;
        pread(&local, offset, len)
    }

    async fn readlink(&self, _path: &str) -> FsResult<String> {
        Err(Errno::INVAL)
    }

    async fn prefetch(&self, path: &str) -> FsResult<()> {
        if self.entry(path).await?.is_some_and(|e| !e.attr.is_dir()) {
            self.cached(path).await?;
        }
        Ok(())
    }

    async fn copy_to(&self, path: &str, dest: &Path) -> FsResult<()> {
        let local = self.cached(path).await?;
        std::fs::copy(local, dest)?;
        Ok(())
    }
}
