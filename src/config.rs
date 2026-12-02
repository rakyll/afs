use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Where the workspace is mounted for the agent.
    #[serde(default = "default_mountpoint")]
    pub mountpoint: PathBuf,
    /// Where this machine keeps the workspace's state and caches.
    pub host: HostConfig,
    #[serde(default)]
    pub snapshots: SnapshotsConfig,
    #[serde(default)]
    pub nfs: NfsConfig,
    #[serde(default)]
    pub mounts: Vec<MountConfig>,
    /// Files whose content is given inline, layered over the mounts' sources.
    #[serde(default)]
    pub files: Vec<FileConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    /// Location inside the workspace, e.g. "/AGENTS.md".
    pub path: String,
    pub content: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostConfig {
    /// Per-workspace state: overlay upper dirs, lock, control socket.
    pub state_dir: PathBuf,
    /// Shared, content-keyed caches (git clones, GCS objects, snapshot blobs).
    /// Point several workspaces at the same dir to share downloads
    /// (default: `<host.state_dir>/cache`).
    pub cache_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotsConfig {
    /// Where snapshot blobs go: `gs://bucket/prefix`, `s3://bucket/prefix`,
    /// `file:///path`, or a local path; or a list of these to replicate to
    /// all of them (default: `<host.state_dir>/snapshots`).
    pub store: Option<Stores>,
    /// Mount paths whose content is left out of snapshots.
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Stores {
    One(String),
    Many(Vec<String>),
}

impl Stores {
    fn urls_mut(&mut self) -> &mut [String] {
        match self {
            Stores::One(s) => std::slice::from_mut(s),
            Stores::Many(v) => v,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NfsConfig {
    /// Use 0.0.0.0:<port> to share the workspace with other hosts. NFSv3 has
    /// no authentication: only do that on a trusted network.
    #[serde(default = "default_listen")]
    pub listen: String,
    /// Client attribute cache timeout used by `--mount`. Lower values make
    /// writes from other clients visible sooner.
    #[serde(default = "default_actimeo")]
    pub actimeo: u32,
}

impl Default for NfsConfig {
    fn default() -> Self {
        NfsConfig { listen: default_listen(), actimeo: default_actimeo() }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Rw,
    Ro,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MountConfig {
    /// Location inside the workspace ("/" for the root).
    pub path: String,
    /// `gs://bucket/prefix`, `git+https://host/repo.git#ref`, `snapshot:<id>`,
    /// or omitted for empty.
    pub source: Option<String>,
    /// `rw` (copy-on-write) or `ro`.
    #[serde(default)]
    pub mode: Mode,
    /// git: shallow clone depth.
    pub depth: Option<u32>,
    /// git: fast-forward the cached clone at startup.
    #[serde(default)]
    pub update: bool,
    /// gcs: re-list directories after this many seconds (default: cache forever).
    pub listing_ttl_secs: Option<u64>,
}

fn default_mountpoint() -> PathBuf {
    PathBuf::from("/workspace")
}
fn default_listen() -> String {
    "127.0.0.1:11111".into()
}
fn default_actimeo() -> u32 {
    1
}

fn expand(p: &Path, base: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    if p.is_relative() {
        base.join(p)
    } else {
        p.to_path_buf()
    }
}

/// Normalizes a mount path to the VFS form: no leading/trailing '/', "" = root.
pub fn normalize_mount_path(p: &str) -> anyhow::Result<String> {
    let parts: Vec<&str> = p.split('/').filter(|c| !c.is_empty() && *c != ".").collect();
    if parts.iter().any(|c| *c == ".." || c.starts_with(".wh.")) {
        bail!("invalid mount path {p:?}");
    }
    Ok(parts.join("/"))
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Config> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut cfg: Config = serde_yaml_ng::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        let base = path
            .canonicalize()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));

        cfg.host.state_dir = expand(&cfg.host.state_dir, &base);
        cfg.host.cache_dir = cfg.host.cache_dir.map(|p| expand(&p, &base));
        cfg.mountpoint = expand(&cfg.mountpoint, &base);
        if let Some(stores) = &mut cfg.snapshots.store {
            let urls = stores.urls_mut();
            if urls.is_empty() {
                bail!("snapshots.store: list at least one store");
            }
            for s in urls {
                if !s.contains("://") {
                    *s = expand(Path::new(s), &base).to_string_lossy().into_owned();
                } else if !["gs://", "s3://", "file://"].iter().any(|p| s.starts_with(p)) {
                    bail!("snapshots.store: unsupported store {s:?} (expected gs://, s3://, file://, or a path)");
                }
            }
        }
        for m in &mut cfg.mounts {
            m.path = normalize_mount_path(&m.path)?;
            if let Some(src) = &m.source {
                if !["gs://", "git+", "snapshot:"].iter().any(|p| src.starts_with(p)) {
                    bail!(
                        "mount /{}: unsupported source {src:?} (expected gs://, git+<url>, or snapshot:<id>)",
                        m.path
                    );
                }
            }
        }
        let mut seen = std::collections::HashSet::new();
        for m in &cfg.mounts {
            if !seen.insert(m.path.clone()) {
                bail!("duplicate mount path /{}", m.path);
            }
        }
        for p in &mut cfg.snapshots.exclude {
            *p = normalize_mount_path(p)?;
            if !seen.contains(p) {
                bail!("snapshots.exclude: /{p} is not a mount path");
            }
        }
        for f in &mut cfg.files {
            f.path = normalize_mount_path(&f.path).with_context(|| format!("files: {:?}", f.path))?;
            if f.path.is_empty() {
                bail!("files: path must name a file, not the workspace root");
            }
        }
        // `p` is `dir` or below it.
        let under = |p: &str, dir: &str| p == dir || p.strip_prefix(dir).is_some_and(|r| r.starts_with('/'));
        for (i, f) in cfg.files.iter().enumerate() {
            if let Some(m) = cfg.mounts.iter().find(|m| !m.path.is_empty() && under(&m.path, &f.path)) {
                bail!("files: /{} conflicts with mount /{}", f.path, m.path);
            }
            if let Some(g) = cfg.files.iter().enumerate().find(|(j, g)| *j != i && under(&g.path, &f.path)) {
                bail!("files: /{} conflicts with /{}", f.path, g.1.path);
            }
        }
        Ok(cfg)
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.host.cache_dir.clone().unwrap_or_else(|| self.host.state_dir.join("cache"))
    }

    /// Whether the mount at `path` (normalized) is left out of snapshots.
    pub fn snapshot_excluded(&self, path: &str) -> bool {
        self.snapshots.exclude.iter().any(|p| p == path)
    }

    /// The snapshot store URLs; blobs are replicated to all of them.
    pub fn snapshot_store(&self) -> Vec<String> {
        match &self.snapshots.store {
            Some(Stores::One(s)) => vec![s.clone()],
            Some(Stores::Many(v)) => v.clone(),
            None => vec![self.host.state_dir.join("snapshots").to_string_lossy().into_owned()],
        }
    }

    pub fn control_socket(&self) -> PathBuf {
        self.host.state_dir.join("control.sock")
    }
}
