//! Perkeep-style blob storage: immutable blobs named by the hash of their
//! content, replicated across one or more backends (GCS, S3, local disk).
//!
//! Layout inside each backend:
//!
//! ```text
//! blobs/<h[0..2]>/blake3-<h>   every blob: file chunks and JSON schema blobs
//! roots/blake3-<h>             empty marker naming a snapshot blob
//! ```

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, bail, Context};
use futures::TryStreamExt;
use object_store::aws::AmazonS3Builder;
use object_store::gcp::GoogleCloudStorageBuilder;
use object_store::local::LocalFileSystem;
use object_store::path::Path as ObjPath;
use object_store::prefix::PrefixStore;
use object_store::{ObjectStore, ObjectStoreExt, PutPayload};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

const DIGEST: &str = "blake3";

/// Backend requests in flight at once, across all callers.
const CONCURRENCY: usize = 32;

/// A blob reference, `blake3-<64 hex digits>`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct BlobRef(String);

impl BlobRef {
    pub fn of(data: &[u8]) -> BlobRef {
        BlobRef(format!("{DIGEST}-{}", blake3::hash(data).to_hex()))
    }

    pub fn parse(s: &str) -> anyhow::Result<BlobRef> {
        match s.strip_prefix(DIGEST).and_then(|r| r.strip_prefix('-')) {
            Some(h) if h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) => {
                Ok(BlobRef(s.to_string()))
            }
            _ => bail!("invalid blob ref {s:?}"),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The digest in hex, without the algorithm prefix.
    pub fn hex(&self) -> &str {
        &self.0[DIGEST.len() + 1..]
    }

    fn path(&self) -> ObjPath {
        ObjPath::from(format!("blobs/{}/{}", &self.hex()[..2], self.0))
    }
}

impl std::fmt::Display for BlobRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for BlobRef {
    type Error = anyhow::Error;
    fn try_from(s: String) -> anyhow::Result<BlobRef> {
        BlobRef::parse(&s)
    }
}

impl From<BlobRef> for String {
    fn from(r: BlobRef) -> String {
        r.0
    }
}

struct Backend {
    os: Arc<dyn ObjectStore>,
    url: String,
}

/// Opens `gs://bucket/prefix`, `s3://bucket/prefix`, `file:///abs/path`, or a
/// plain local path.
fn open_backend(url: &str) -> anyhow::Result<Backend> {
    let cloud = |rest: &str, build: &dyn Fn(&str) -> anyhow::Result<Arc<dyn ObjectStore>>| {
        let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
        let os = build(bucket)?;
        let prefix = prefix.trim_matches('/');
        anyhow::Ok(if prefix.is_empty() { os } else { Arc::new(PrefixStore::new(os, prefix)) })
    };
    let os: Arc<dyn ObjectStore> = if let Some(rest) = url.strip_prefix("gs://") {
        cloud(rest, &|b| Ok(Arc::new(GoogleCloudStorageBuilder::from_env().with_bucket_name(b).build()?)))?
    } else if let Some(rest) = url.strip_prefix("s3://") {
        cloud(rest, &|b| Ok(Arc::new(AmazonS3Builder::from_env().with_bucket_name(b).build()?)))?
    } else {
        let path = url.strip_prefix("file://").unwrap_or(url);
        std::fs::create_dir_all(path).with_context(|| format!("creating blob store {path}"))?;
        Arc::new(LocalFileSystem::new_with_prefix(path)?)
    };
    Ok(Backend { os, url: url.to_string() })
}

fn is_not_found(e: &object_store::Error) -> bool {
    matches!(e, object_store::Error::NotFound { .. })
}

/// Blob storage over one or more backends. Writes go to every backend; reads
/// are served from a local cache, filled from the first backend that has the
/// blob. Blobs are verified against their ref when downloaded.
pub struct Store {
    backends: Vec<Backend>,
    cache_dir: PathBuf,
    requests: Semaphore,
}

impl Store {
    /// `cache_dir` holds downloaded blobs and can be shared by many stores.
    pub fn open(urls: &[String], cache_dir: &Path) -> anyhow::Result<Store> {
        if urls.is_empty() {
            bail!("no blob store configured");
        }
        let backends = urls.iter().map(|u| open_backend(u)).collect::<anyhow::Result<_>>()?;
        let cache_dir = cache_dir.join("blobs");
        std::fs::create_dir_all(&cache_dir)?;
        Ok(Store { backends, cache_dir, requests: Semaphore::new(CONCURRENCY) })
    }

    pub fn url(&self) -> String {
        self.backends.iter().map(|b| b.url.as_str()).collect::<Vec<_>>().join(", ")
    }

    /// Stores `data` in every backend that doesn't have it yet; returns its ref.
    pub async fn put(&self, data: Vec<u8>) -> anyhow::Result<BlobRef> {
        let r = BlobRef::of(&data);
        let payload = PutPayload::from(data);
        futures::future::try_join_all(self.backends.iter().map(|b| async {
            let _permit = self.requests.acquire().await?;
            match b.os.head(&r.path()).await {
                Ok(_) => return anyhow::Ok(()),
                Err(e) if is_not_found(&e) => {}
                Err(e) => return Err(e).with_context(|| format!("checking {r} in {}", b.url)),
            }
            b.os.put(&r.path(), payload.clone())
                .await
                .with_context(|| format!("uploading {r} to {}", b.url))?;
            Ok(())
        }))
        .await?;
        Ok(r)
    }

    /// Returns the local path of a blob, downloading it on first use.
    pub async fn local(&self, r: &BlobRef) -> anyhow::Result<PathBuf> {
        let local = self.cache_dir.join(r.as_str());
        if local.exists() {
            return Ok(local);
        }
        let data = self.fetch(r).await?;
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let tmp = local.with_extension(format!("tmp.{}.{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        std::fs::write(&tmp, &data)?;
        std::fs::rename(&tmp, &local)?;
        Ok(local)
    }

    /// Reads a whole blob (through the local cache).
    pub async fn get(&self, r: &BlobRef) -> anyhow::Result<Vec<u8>> {
        Ok(std::fs::read(self.local(r).await?)?)
    }

    async fn fetch(&self, r: &BlobRef) -> anyhow::Result<Vec<u8>> {
        let _permit = self.requests.acquire().await?;
        let mut errors = Vec::new();
        for b in &self.backends {
            match b.os.get(&r.path()).await {
                Ok(res) => {
                    let data = res.bytes().await?;
                    if BlobRef::of(&data) != *r {
                        errors.push(format!("{}: corrupt", b.url));
                        continue;
                    }
                    return Ok(data.to_vec());
                }
                Err(e) if is_not_found(&e) => errors.push(format!("{}: not found", b.url)),
                Err(e) => errors.push(format!("{}: {e}", b.url)),
            }
        }
        Err(anyhow!("fetching blob {r}: {}", errors.join("; ")))
    }

    /// Records `r` as a root (a snapshot) in every backend.
    pub async fn add_root(&self, r: &BlobRef) -> anyhow::Result<()> {
        let path = ObjPath::from(format!("roots/{r}"));
        futures::future::try_join_all(self.backends.iter().map(|b| async {
            b.os.put(&path, PutPayload::default())
                .await
                .with_context(|| format!("adding root {r} to {}", b.url))
        }))
        .await?;
        Ok(())
    }

    /// Lists the roots in all backends.
    pub async fn roots(&self) -> anyhow::Result<Vec<BlobRef>> {
        let mut out = std::collections::BTreeSet::new();
        for b in &self.backends {
            let metas: Vec<_> = b.os.list(Some(&ObjPath::from("roots"))).try_collect().await?;
            for m in metas {
                if let Some(name) = m.location.filename() {
                    out.insert(BlobRef::parse(name)?);
                }
            }
        }
        Ok(out.into_iter().collect())
    }
}
