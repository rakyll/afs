use std::collections::HashSet;
use std::fs::File;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context};
use fs4::fs_std::FileExt;

use crate::blob::Store;
use crate::config::{Config, Mode, MountConfig};
use crate::layer::gcs::GcsLower;
use crate::layer::git::{self, GitSource};
use crate::layer::inline::{self, InlineLower};
use crate::layer::snapshot::SnapshotLower;
use crate::layer::{join, split, Lower};
use crate::overlay::Overlay;
use crate::snapshot::{self, Snapshot};
use crate::vfs::{Mount, Vfs};

/// A workspace opened from its config: the VFS plus the snapshot store. Holds
/// an exclusive lock on the state dir, since one process must own the uppers.
pub struct Workspace {
    pub config: Config,
    pub vfs: Arc<Vfs>,
    pub store: Arc<Store>,
    _lock: File,
}

fn upper_key(path: &str) -> String {
    if path.is_empty() {
        "_root".into()
    } else {
        format!("m_{}", path.replace('/', "__"))
    }
}

/// For each mount, the stub directory paths (relative to that mount) that
/// `Vfs::new` creates in its upper layer to make child mount points visible.
fn mount_stubs(mount_paths: &[&str]) -> Vec<HashSet<String>> {
    let mut out = vec![HashSet::new(); mount_paths.len()];
    for &p in mount_paths {
        if p.is_empty() {
            continue;
        }
        let parent = mount_paths
            .iter()
            .enumerate()
            .filter_map(|(i, &m)| {
                if m == p {
                    return None;
                }
                let rel = if m.is_empty() {
                    Some(p)
                } else {
                    p.strip_prefix(m).and_then(|r| r.strip_prefix('/'))
                };
                rel.map(|r| (i, m.len(), r))
            })
            .max_by_key(|(_, len, _)| *len);
        if let Some((i, _, mut rel)) = parent {
            while !rel.is_empty() {
                out[i].insert(rel.to_string());
                rel = split(rel).0;
            }
        }
    }
    out
}

/// Returns whether `dir` contains anything other than empty stub directories
/// listed in `stubs` (paths relative to `dir`).
fn has_changes(dir: &Path, rel: &str, stubs: &HashSet<String>) -> std::io::Result<bool> {
    let entries = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            return Ok(true);
        };
        let child = join(rel, &name);
        if entry.file_type()?.is_dir() && stubs.contains(&child) {
            if has_changes(&entry.path(), &child, stubs)? {
                return Ok(true);
            }
        } else {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn open_lower(src: &str, mc: &MountConfig, cfg: &Config, store: &Arc<Store>) -> anyhow::Result<Arc<dyn Lower>> {
    let cache = cfg.cache_dir();
    Ok(if src.starts_with("gs://") {
        Arc::new(GcsLower::new(src, &cache, mc.listing_ttl_secs.map(Duration::from_secs))?)
    } else if src.starts_with("git+") {
        let gs = GitSource::parse(src)?;
        let (depth, update) = (mc.depth, mc.update);
        Arc::new(tokio::task::spawn_blocking(move || git::open(&gs, &cache, depth, update)).await??)
    } else if let Some(id) = src.strip_prefix("snapshot:") {
        let snap = snapshot::find(store, id).await?;
        Arc::new(SnapshotLower::open(store.clone(), &snap).await?)
    } else {
        bail!("unsupported source {src:?}");
    })
}

impl Workspace {
    /// Opens the workspace. With `from_snapshot`, the root is rebuilt from that
    /// snapshot: mounts that were captured in it are replaced by its content,
    /// while mounts excluded from snapshots stay live.
    pub async fn open(config: Config, from_snapshot: Option<&str>, reset: bool) -> anyhow::Result<Workspace> {
        std::fs::create_dir_all(&config.host.state_dir)
            .with_context(|| format!("creating state dir {}", config.host.state_dir.display()))?;
        let lock = File::create(config.host.state_dir.join("lock"))?;
        if !lock.try_lock_exclusive()? {
            bail!(
                "workspace state {} is in use by another afs process",
                config.host.state_dir.display()
            );
        }

        let uppers = config.host.state_dir.join("upper");
        if reset && uppers.exists() {
            std::fs::remove_dir_all(&uppers)?;
        }
        let store = Arc::new(Store::open(&config.snapshot_store(), &config.cache_dir())?);

        let base: Option<Snapshot> = match from_snapshot {
            Some(id) => Some(snapshot::find(&store, id).await?),
            None => None,
        };

        let mut mcs = config.mounts.clone();
        if !mcs.iter().any(|m| m.path.is_empty()) {
            mcs.insert(
                0,
                MountConfig {
                    path: String::new(),
                    source: None,
                    mode: Mode::Rw,
                    depth: None,
                    update: false,
                    listing_ttl_secs: None,
                },
            );
        }

        let mount_paths: Vec<&str> = mcs.iter().map(|m| m.path.as_str()).collect();
        if base.is_some() {
            let stubs = mount_stubs(&mount_paths);
            let mut stale_uppers = Vec::new();
            for (mc, stub) in mcs.iter().zip(stubs.iter()) {
                if mc.path.is_empty() || !config.snapshot_excluded(&mc.path) {
                    let dir = uppers.join(upper_key(&mc.path));
                    if has_changes(&dir, "", stub)? {
                        bail!("workspace has local changes; pass --reset to discard them and boot from the snapshot");
                    }
                    stale_uppers.push(dir);
                }
            }
            // Clear leftover empty mount-point stub dirs from replaced mounts so
            // they don't shadow snapshot metadata or linger as phantom dirs.
            for dir in stale_uppers {
                if dir.exists() {
                    std::fs::remove_dir_all(&dir)?;
                }
            }
        }
        let mut inline = inline::assign(&mount_paths, config.files.iter().map(|f| (f.path.as_str(), f.content.as_str())));

        let mut mounts = Vec::new();
        for (mc, files) in mcs.iter().zip(inline.iter_mut()) {
            let is_root = mc.path.is_empty();
            let snapshot = !config.snapshot_excluded(&mc.path);
            if base.is_some() && !is_root && snapshot {
                continue; // content comes from the snapshot
            }
            let mut lower: Option<Arc<dyn Lower>> = match (&base, is_root) {
                (Some(s), true) => Some(Arc::new(SnapshotLower::open(store.clone(), s).await?)),
                _ => match &mc.source {
                    Some(src) => Some(open_lower(src, mc, &config, &store).await.with_context(|| format!("mount /{}", mc.path))?),
                    None => None,
                },
            };
            // A snapshot already holds the inline files as they were then
            // (including any agent edits), so they're only added to live sources.
            let from_snapshot = base.is_some() && is_root;
            if !files.is_empty() && !from_snapshot {
                lower = Some(Arc::new(InlineLower::new(lower, std::mem::take(files))));
            }
            let overlay = Overlay::new(uppers.join(upper_key(&mc.path)), lower, mc.mode == Mode::Ro)?;
            mounts.push(Mount { path: mc.path.clone(), overlay, snapshot });
        }

        let vfs = Arc::new(Vfs::new(mounts)?);
        Ok(Workspace { config, vfs, store, _lock: lock })
    }

    pub async fn snapshot(&self, label: Option<String>) -> anyhow::Result<Snapshot> {
        snapshot::create(&self.vfs, &self.store, label).await
    }
}
