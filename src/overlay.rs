//! Copy-on-write overlay of a writable upper directory on top of a read-only
//! lower layer.
//!
//! Uses the aufs-style on-disk format inside the upper directory:
//! - `.wh.<name>` hides `<name>` from the lower layer (deleted entry)
//! - `.wh..wh..opq` in a directory hides *all* lower entries below it

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use filetime::FileTime;

use crate::error::{Errno, FsResult};
use crate::layer::{join, pread, split, Attr, Kind, Lower};

const WH_PREFIX: &str = ".wh.";
const OPAQUE: &str = ".wh..wh..opq";

#[derive(Debug, Default, Clone, Copy)]
pub struct SetAttr {
    pub mode: Option<u32>,
    pub size: Option<u64>,
    pub atime: Option<SystemTime>,
    pub mtime: Option<SystemTime>,
}

pub struct Overlay {
    upper: PathBuf,
    lower: Option<Arc<dyn Lower>>,
    read_only: bool,
}

fn lstat(p: &std::path::Path) -> FsResult<Option<fs::Metadata>> {
    match fs::symlink_metadata(p) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn exists(p: &std::path::Path) -> bool {
    fs::symlink_metadata(p).is_ok()
}

/// Names that would collide with overlay metadata can't be created by users.
pub fn check_name(name: &str) -> FsResult<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(Errno::INVAL);
    }
    if name.len() > 255 {
        return Err(Errno::NAMETOOLONG);
    }
    if name.starts_with(WH_PREFIX) {
        return Err(Errno::PERM);
    }
    Ok(())
}

impl Overlay {
    pub fn new(upper: PathBuf, lower: Option<Arc<dyn Lower>>, read_only: bool) -> FsResult<Overlay> {
        fs::create_dir_all(&upper)?;
        Ok(Overlay { upper, lower, read_only })
    }

    pub fn describe(&self) -> String {
        let lower = self.lower.as_ref().map(|l| l.describe()).unwrap_or_else(|| "(empty)".into());
        format!("{lower} ({})", if self.read_only { "ro" } else { "rw" })
    }

    fn up(&self, rel: &str) -> PathBuf {
        if rel.is_empty() {
            self.upper.clone()
        } else {
            self.upper.join(rel)
        }
    }

    fn whiteout_path(&self, rel: &str) -> PathBuf {
        let (parent, name) = split(rel);
        self.up(parent).join(format!("{WH_PREFIX}{name}"))
    }

    fn writable(&self) -> FsResult<()> {
        if self.read_only {
            Err(Errno::ROFS)
        } else {
            Ok(())
        }
    }

    /// Whether lower-layer content at `rel` shows through the upper layer.
    fn lower_visible(&self, rel: &str) -> bool {
        if self.lower.is_none() {
            return false;
        }
        let mut cur = String::new();
        for comp in rel.split('/').filter(|c| !c.is_empty()) {
            let dir = self.up(&cur);
            if exists(&dir.join(OPAQUE)) || exists(&dir.join(format!("{WH_PREFIX}{comp}"))) {
                return false;
            }
            cur = join(&cur, comp);
            // An upper non-directory shadows everything below it in the lower.
            if let Ok(m) = fs::symlink_metadata(self.up(&cur)) {
                if !m.is_dir() && cur != rel {
                    return false;
                }
            }
        }
        true
    }

    async fn lower_stat(&self, rel: &str) -> FsResult<Option<Attr>> {
        match &self.lower {
            Some(l) if self.lower_visible(rel) => l.stat(rel).await,
            _ => Ok(None),
        }
    }

    pub async fn stat(&self, rel: &str) -> FsResult<Option<Attr>> {
        if let Some(m) = lstat(&self.up(rel))? {
            return Ok(Some(Attr::from_metadata(&m)));
        }
        self.lower_stat(rel).await
    }

    pub async fn list(&self, rel: &str) -> FsResult<Vec<(String, Attr)>> {
        let mut entries = BTreeMap::new();
        let mut whiteouts = HashSet::new();
        let mut opaque = false;
        let updir = self.up(rel);
        match fs::read_dir(&updir) {
            Ok(rd) => {
                for entry in rd {
                    let entry = entry?;
                    let Ok(name) = entry.file_name().into_string() else { continue };
                    if name == OPAQUE {
                        opaque = true;
                    } else if let Some(hidden) = name.strip_prefix(WH_PREFIX) {
                        whiteouts.insert(hidden.to_string());
                    } else if let Some(m) = lstat(&entry.path())? {
                        entries.insert(name, Attr::from_metadata(&m));
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        if !opaque {
            if let Some(lower) = &self.lower {
                if self.lower_stat(rel).await?.is_some_and(|a| a.is_dir()) {
                    for (name, attr) in lower.list(rel).await? {
                        if !whiteouts.contains(&name) && !name.starts_with(WH_PREFIX) {
                            entries.entry(name).or_insert(attr);
                        }
                    }
                }
            }
        }
        Ok(entries.into_iter().collect())
    }

    pub async fn read(&self, rel: &str, offset: u64, len: u32) -> FsResult<Vec<u8>> {
        let up = self.up(rel);
        if let Some(m) = lstat(&up)? {
            if m.file_type().is_symlink() {
                return Err(Errno::INVAL);
            }
            return pread(&up, offset, len);
        }
        match &self.lower {
            Some(l) if self.lower_visible(rel) => l.read(rel, offset, len).await,
            _ => Err(Errno::NOENT),
        }
    }

    pub async fn readlink(&self, rel: &str) -> FsResult<String> {
        let up = self.up(rel);
        if exists(&up) {
            return fs::read_link(up)?.into_os_string().into_string().map_err(|_| Errno::INVAL);
        }
        match &self.lower {
            Some(l) if self.lower_visible(rel) => l.readlink(rel).await,
            _ => Err(Errno::NOENT),
        }
    }

    /// Downloads remote lower content ahead of a copy-up, so the slow part can
    /// happen without holding the VFS write lock.
    pub async fn prefetch(&self, rel: &str) -> FsResult<()> {
        if self.read_only || exists(&self.up(rel)) {
            return Ok(());
        }
        match &self.lower {
            Some(l) if self.lower_visible(rel) => l.prefetch(rel).await,
            _ => Ok(()),
        }
    }

    /// Ensures every directory leading to `dir` exists in the upper layer.
    async fn copy_up_dirs(&self, dir: &str) -> FsResult<()> {
        let mut cur = String::new();
        for comp in dir.split('/').filter(|c| !c.is_empty()) {
            cur = join(&cur, comp);
            let up = self.up(&cur);
            if exists(&up) {
                continue;
            }
            let attr = self.lower_stat(&cur).await?.ok_or(Errno::NOENT)?;
            if !attr.is_dir() {
                return Err(Errno::NOTDIR);
            }
            DirBuilder::new().mode(attr.mode).create(&up)?;
            let _ = filetime::set_file_mtime(&up, FileTime::from_system_time(attr.mtime));
        }
        Ok(())
    }

    /// Copies a single entry (not its children) into the upper layer.
    async fn copy_up(&self, rel: &str) -> FsResult<()> {
        let up = self.up(rel);
        if exists(&up) {
            return Ok(());
        }
        let attr = self.lower_stat(rel).await?.ok_or(Errno::NOENT)?;
        let lower = self.lower.as_ref().ok_or(Errno::NOENT)?;
        self.copy_up_dirs(split(rel).0).await?;
        match attr.kind {
            Kind::Dir => DirBuilder::new().mode(attr.mode).create(&up)?,
            Kind::Symlink => std::os::unix::fs::symlink(lower.readlink(rel).await?, &up)?,
            Kind::File => {
                let tmp = self.upper.join(format!("{WH_PREFIX}copyup.{}", std::process::id()));
                if let Err(e) = lower.copy_to(rel, &tmp).await {
                    let _ = fs::remove_file(&tmp);
                    return Err(e);
                }
                fs::set_permissions(&tmp, fs::Permissions::from_mode(attr.mode))?;
                fs::rename(&tmp, &up)?;
            }
        }
        if attr.kind != Kind::Symlink {
            let _ = filetime::set_file_mtime(&up, FileTime::from_system_time(attr.mtime));
        }
        Ok(())
    }

    /// Copies an entry and, for directories, everything below it.
    fn copy_up_tree<'a>(&'a self, rel: &'a str) -> futures::future::BoxFuture<'a, FsResult<()>> {
        Box::pin(async move {
            self.copy_up(rel).await?;
            if fs::symlink_metadata(self.up(rel))?.is_dir() {
                for (name, _) in self.list(rel).await? {
                    self.copy_up_tree(&join(rel, &name)).await?;
                }
            }
            Ok(())
        })
    }

    /// Prepares the parent of a new entry and clears any whiteout at its name.
    /// Returns whether a whiteout was removed.
    async fn prepare_new(&self, rel: &str) -> FsResult<bool> {
        self.writable()?;
        let (parent, name) = split(rel);
        check_name(name)?;
        if self.stat(rel).await?.is_some() {
            return Err(Errno::EXIST);
        }
        self.copy_up_dirs(parent).await?;
        let wh = self.whiteout_path(rel);
        if exists(&wh) {
            fs::remove_file(&wh)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub async fn create(&self, rel: &str, mode: u32) -> FsResult<()> {
        self.prepare_new(rel).await?;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(self.up(rel))?;
        Ok(())
    }

    pub async fn mkdir(&self, rel: &str, mode: u32) -> FsResult<()> {
        let replaced = self.prepare_new(rel).await?;
        let up = self.up(rel);
        DirBuilder::new().mode(mode).create(&up)?;
        if replaced {
            // A deleted lower directory used to live here; don't resurrect its children.
            fs::File::create(up.join(OPAQUE))?;
        }
        Ok(())
    }

    pub async fn symlink(&self, rel: &str, target: &str) -> FsResult<()> {
        self.prepare_new(rel).await?;
        std::os::unix::fs::symlink(target, self.up(rel))?;
        Ok(())
    }

    pub async fn write(&self, rel: &str, offset: u64, data: &[u8]) -> FsResult<()> {
        self.writable()?;
        let attr = self.stat(rel).await?.ok_or(Errno::NOENT)?;
        if attr.kind != Kind::File {
            return Err(if attr.is_dir() { Errno::ISDIR } else { Errno::INVAL });
        }
        self.copy_up(rel).await?;
        let f = OpenOptions::new().write(true).custom_flags(libc::O_NOFOLLOW).open(self.up(rel))?;
        f.write_all_at(data, offset)?;
        Ok(())
    }

    pub async fn setattr(&self, rel: &str, set: SetAttr) -> FsResult<()> {
        self.writable()?;
        let attr = self.stat(rel).await?.ok_or(Errno::NOENT)?;
        if attr.kind == Kind::Symlink {
            if set.mode.is_some() {
                return Err(Errno::NOTSUP);
            }
            if set.size.is_some() {
                return Err(Errno::INVAL);
            }
        }
        self.copy_up(rel).await?;
        let up = self.up(rel);
        if let Some(mode) = set.mode {
            fs::set_permissions(&up, fs::Permissions::from_mode(mode & 0o7777))?;
        }
        if let Some(size) = set.size {
            OpenOptions::new().write(true).custom_flags(libc::O_NOFOLLOW).open(&up)?.set_len(size)?;
        }
        if set.atime.is_some() || set.mtime.is_some() {
            let m = fs::symlink_metadata(&up)?;
            let atime = set.atime.map(FileTime::from_system_time).unwrap_or_else(|| FileTime::from_last_access_time(&m));
            let mtime = set.mtime.map(FileTime::from_system_time).unwrap_or_else(|| FileTime::from_last_modification_time(&m));
            filetime::set_symlink_file_times(&up, atime, mtime)?;
        }
        Ok(())
    }

    /// Removes a file (`dir == false`) or an empty directory (`dir == true`).
    pub async fn remove(&self, rel: &str, dir: bool) -> FsResult<()> {
        self.writable()?;
        let attr = self.stat(rel).await?.ok_or(Errno::NOENT)?;
        match (dir, attr.is_dir()) {
            (false, true) => return Err(Errno::ISDIR),
            (true, false) => return Err(Errno::NOTDIR),
            (true, true) if !self.list(rel).await?.is_empty() => return Err(Errno::NOTEMPTY),
            _ => {}
        }
        let in_lower = self.lower_stat(rel).await?.is_some();
        let up = self.up(rel);
        if let Some(m) = lstat(&up)? {
            if m.is_dir() {
                // Only overlay metadata can remain inside an empty merged directory.
                fs::remove_dir_all(&up)?;
            } else {
                fs::remove_file(&up)?;
            }
        }
        if in_lower {
            self.copy_up_dirs(split(rel).0).await?;
            fs::File::create(self.whiteout_path(rel))?;
        }
        Ok(())
    }

    pub async fn rename(&self, from: &str, to: &str) -> FsResult<()> {
        self.writable()?;
        check_name(split(to).1)?;
        let src = self.stat(from).await?.ok_or(Errno::NOENT)?;
        let dst = self.stat(to).await?;
        if let Some(dst) = dst {
            match (src.is_dir(), dst.is_dir()) {
                (true, false) => return Err(Errno::NOTDIR),
                (false, true) => return Err(Errno::ISDIR),
                (true, true) if !self.list(to).await?.is_empty() => return Err(Errno::NOTEMPTY),
                _ => {}
            }
        }
        let from_in_lower = self.lower_stat(from).await?.is_some();

        // Directories are copied up in full so the rename is a plain upper
        // rename (overlayfs would return EXDEV here; agents rarely handle that).
        // Do all copy-ups before touching `to` so a failed copy-up leaves it intact.
        if src.is_dir() {
            self.copy_up_tree(from).await?;
        } else {
            self.copy_up(from).await?;
        }
        self.copy_up_dirs(split(to).0).await?;
        if dst.is_some_and(|d| d.is_dir()) {
            let up_to = self.up(to);
            if exists(&up_to) {
                // Only overlay metadata can remain inside an empty merged directory.
                fs::remove_dir_all(&up_to)?;
            }
        }
        fs::rename(self.up(from), self.up(to))?;
        if src.is_dir() {
            // The moved directory now holds its complete content; hide anything
            // the lower layer has at the destination.
            fs::File::create(self.up(to).join(OPAQUE))?;
        }
        let wh = self.whiteout_path(to);
        if exists(&wh) {
            fs::remove_file(&wh)?;
        }
        if from_in_lower {
            fs::File::create(self.whiteout_path(from))?;
        }
        Ok(())
    }

    /// Creates `dir` and its ancestors directly in the upper layer, bypassing
    /// the read-only check. Used to materialize mount points.
    pub fn ensure_dir(&self, dir: &str) -> FsResult<()> {
        let mut cur = String::new();
        for comp in dir.split('/').filter(|c| !c.is_empty()) {
            cur = join(&cur, comp);
            let wh = self.whiteout_path(&cur);
            if exists(&wh) {
                fs::remove_file(&wh)?;
            }
            match lstat(&self.up(&cur))? {
                Some(m) if m.is_dir() => {}
                Some(_) => return Err(Errno::NOTDIR),
                None => DirBuilder::new().mode(0o755).create(self.up(&cur))?,
            }
        }
        Ok(())
    }
}
