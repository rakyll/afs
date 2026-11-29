use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context};
use async_trait::async_trait;

use super::{pread, Attr, Lower};
use crate::error::{Errno, FsResult};

/// A read-only view of a cached git checkout.
pub struct Checkout {
    root: PathBuf,
}

impl Checkout {
    fn abs(&self, path: &str) -> PathBuf {
        if path.is_empty() {
            self.root.clone()
        } else {
            self.root.join(path)
        }
    }
}

#[async_trait]
impl Lower for Checkout {
    fn describe(&self) -> String {
        format!("git checkout {}", self.root.display())
    }

    async fn stat(&self, path: &str) -> FsResult<Option<Attr>> {
        match std::fs::symlink_metadata(self.abs(path)) {
            Ok(m) => Ok(Some(Attr::from_metadata(&m))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    async fn list(&self, path: &str) -> FsResult<Vec<(String, Attr)>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(self.abs(path))? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue; // non-UTF-8 names are not supported
            };
            let m = entry.path().symlink_metadata()?;
            out.push((name, Attr::from_metadata(&m)));
        }
        Ok(out)
    }

    async fn read(&self, path: &str, offset: u64, len: u32) -> FsResult<Vec<u8>> {
        pread(&self.abs(path), offset, len)
    }

    async fn readlink(&self, path: &str) -> FsResult<String> {
        let target = std::fs::read_link(self.abs(path))?;
        target.into_os_string().into_string().map_err(|_| Errno::INVAL)
    }

    async fn copy_to(&self, path: &str, dest: &Path) -> FsResult<()> {
        std::fs::copy(self.abs(path), dest)?;
        Ok(())
    }
}

/// A git source: `git+<url>[#<branch|tag|commit>]`, e.g.
/// `git+https://github.com/org/repo.git#main`.
#[derive(Debug, Clone)]
pub struct GitSource {
    pub url: String,
    pub reference: Option<String>,
}

impl GitSource {
    pub fn parse(spec: &str) -> anyhow::Result<GitSource> {
        let rest = spec
            .strip_prefix("git+")
            .with_context(|| format!("git source must start with git+: {spec}"))?;
        let (url, reference) = match rest.rsplit_once('#') {
            Some((u, r)) if !r.is_empty() => (u, Some(r.to_string())),
            _ => (rest, None),
        };
        Ok(GitSource { url: url.to_string(), reference })
    }
}

fn looks_like_commit(r: &str) -> bool {
    r.len() >= 7 && r.len() <= 40 && r.chars().all(|c| c.is_ascii_hexdigit())
}

fn git(args: &[&str], cwd: Option<&Path>) -> anyhow::Result<()> {
    let mut cmd = Command::new("git");
    cmd.args(args);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    let status = cmd.status().context("failed to run git (is it installed?)")?;
    if !status.success() {
        bail!("git {} failed: {status}", args.join(" "));
    }
    Ok(())
}

/// Clones the repo into the shared cache (once per url+ref) and returns a
/// read-only layer over the checkout. Workspaces never write into the clone;
/// their changes live in their own overlay upper directory, so one clone can
/// back any number of workspaces.
pub fn open(
    src: &GitSource,
    cache_dir: &Path,
    depth: Option<u32>,
    update: bool,
) -> anyhow::Result<Checkout> {
    let key = blake3::hash(format!("{}#{}", src.url, src.reference.as_deref().unwrap_or("")).as_bytes());
    let dir: PathBuf = cache_dir.join("git").join(&key.to_hex()[..16]);
    std::fs::create_dir_all(dir.parent().unwrap())?;

    if !dir.join(".git").exists() {
        let tmp = dir.with_extension(format!("tmp.{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let tmp_s = tmp.to_str().context("non-UTF-8 cache path")?;
        let depth_s = depth.map(|d| d.to_string());
        tracing::info!("cloning {} into {}", src.url, dir.display());

        match src.reference.as_deref() {
            Some(r) if looks_like_commit(r) => {
                // Branch-less clone of a specific commit.
                git(&["init", "-q", tmp_s], None)?;
                git(&["remote", "add", "origin", &src.url], Some(&tmp))?;
                let mut fetch = vec!["fetch", "-q"];
                if let Some(d) = &depth_s {
                    fetch.extend(["--depth", d]);
                }
                fetch.extend(["origin", r]);
                git(&fetch, Some(&tmp))?;
                git(&["checkout", "-q", "--detach", "FETCH_HEAD"], Some(&tmp))?;
            }
            r => {
                let mut clone = vec!["clone", "-q"];
                if let Some(d) = &depth_s {
                    clone.extend(["--depth", d]);
                }
                if let Some(r) = r {
                    clone.extend(["--branch", r]);
                }
                clone.extend([src.url.as_str(), tmp_s]);
                git(&clone, None)?;
            }
        }
        // Another process may have won the race; either clone is fine.
        if std::fs::rename(&tmp, &dir).is_err() {
            let _ = std::fs::remove_dir_all(&tmp);
        }
    } else if update && !src.reference.as_deref().is_some_and(looks_like_commit) {
        // Best effort: the cache is shared and read-only to workspaces, so a
        // fast-forward pull is safe.
        if let Err(e) = git(&["pull", "-q", "--ff-only"], Some(&dir)) {
            tracing::warn!("git update of {} failed: {e:#}", src.url);
        }
    }
    Ok(Checkout { root: dir })
}
