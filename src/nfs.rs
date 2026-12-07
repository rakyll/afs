//! NFSv3 frontend, used where FUSE needs a kernel extension (macOS): serves
//! the VFS on a loopback port and mounts it with the OS's built-in NFS client.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{bail, Context};
use async_trait::async_trait;
use nfsserve::nfs::{
    fattr3, fileid3, filename3, ftype3, nfspath3, nfsstat3, nfstime3, sattr3, set_atime, set_mode3, set_mtime,
    set_size3,
};
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use nfsserve::vfs::{DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};

use crate::config::Config;
use crate::error::Errno;
use crate::layer::{from_unix_secs, unix_secs, Attr, Kind};
use crate::overlay::SetAttr;
use crate::vfs::{Vfs, ROOT_INO};

pub struct NfsFs {
    vfs: Arc<Vfs>,
    uid: u32,
    gid: u32,
}

impl NfsFs {
    pub fn new(vfs: Arc<Vfs>) -> NfsFs {
        // SAFETY: getuid/getgid have no preconditions.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        NfsFs { vfs, uid, gid }
    }

    fn fattr(&self, a: &Attr) -> fattr3 {
        let (secs, nanos) = unix_secs(a.mtime);
        let t = nfstime3 { seconds: secs as u32, nseconds: nanos };
        fattr3 {
            ftype: match a.kind {
                Kind::File => ftype3::NF3REG,
                Kind::Dir => ftype3::NF3DIR,
                Kind::Symlink => ftype3::NF3LNK,
            },
            mode: a.mode,
            nlink: if a.is_dir() { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            size: a.size,
            used: a.size,
            rdev: Default::default(),
            fsid: 0,
            fileid: a.ino,
            atime: t,
            mtime: t,
            ctime: t,
        }
    }
}

fn err(e: Errno) -> nfsstat3 {
    match e.0 {
        libc::ENOENT => nfsstat3::NFS3ERR_NOENT,
        libc::EEXIST => nfsstat3::NFS3ERR_EXIST,
        libc::ENOTDIR => nfsstat3::NFS3ERR_NOTDIR,
        libc::EISDIR => nfsstat3::NFS3ERR_ISDIR,
        libc::ENOTEMPTY => nfsstat3::NFS3ERR_NOTEMPTY,
        libc::EROFS => nfsstat3::NFS3ERR_ROFS,
        libc::EXDEV => nfsstat3::NFS3ERR_XDEV,
        libc::EINVAL => nfsstat3::NFS3ERR_INVAL,
        libc::ENAMETOOLONG => nfsstat3::NFS3ERR_NAMETOOLONG,
        libc::EPERM => nfsstat3::NFS3ERR_PERM,
        libc::EACCES | libc::EBUSY => nfsstat3::NFS3ERR_ACCES,
        libc::ENOSPC => nfsstat3::NFS3ERR_NOSPC,
        libc::ENOTSUP => nfsstat3::NFS3ERR_NOTSUPP,
        libc::ESTALE => nfsstat3::NFS3ERR_STALE,
        _ => nfsstat3::NFS3ERR_IO,
    }
}

fn name(n: &filename3) -> Result<&str, nfsstat3> {
    std::str::from_utf8(&n.0).map_err(|_| nfsstat3::NFS3ERR_INVAL)
}

fn time(t: nfstime3) -> SystemTime {
    from_unix_secs(t.seconds as i64, t.nseconds)
}

fn set_attr(s: &sattr3) -> SetAttr {
    SetAttr {
        mode: match s.mode {
            set_mode3::mode(m) => Some(m),
            set_mode3::Void => None,
        },
        size: match s.size {
            set_size3::size(sz) => Some(sz),
            set_size3::Void => None,
        },
        atime: match s.atime {
            set_atime::DONT_CHANGE => None,
            set_atime::SET_TO_SERVER_TIME => Some(SystemTime::now()),
            set_atime::SET_TO_CLIENT_TIME(t) => Some(time(t)),
        },
        mtime: match s.mtime {
            set_mtime::DONT_CHANGE => None,
            set_mtime::SET_TO_SERVER_TIME => Some(SystemTime::now()),
            set_mtime::SET_TO_CLIENT_TIME(t) => Some(time(t)),
        },
    }
}

fn is_empty(s: &SetAttr) -> bool {
    s.mode.is_none() && s.size.is_none() && s.atime.is_none() && s.mtime.is_none()
}

#[async_trait]
impl NFSFileSystem for NfsFs {
    fn capabilities(&self) -> VFSCapabilities {
        VFSCapabilities::ReadWrite
    }

    fn root_dir(&self) -> fileid3 {
        ROOT_INO
    }

    async fn lookup(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        Ok(self.vfs.lookup(dirid, name(filename)?).await.map_err(err)?.ino)
    }

    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        Ok(self.fattr(&self.vfs.getattr(id).await.map_err(err)?))
    }

    async fn setattr(&self, id: fileid3, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        let set = set_attr(&setattr);
        let a = if is_empty(&set) {
            self.vfs.getattr(id).await
        } else {
            self.vfs.setattr(id, set).await
        };
        Ok(self.fattr(&a.map_err(err)?))
    }

    async fn read(&self, id: fileid3, offset: u64, count: u32) -> Result<(Vec<u8>, bool), nfsstat3> {
        let data = self.vfs.read(id, offset, count).await.map_err(err)?;
        let eof = data.len() < count as usize;
        Ok((data, eof))
    }

    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        Ok(self.fattr(&self.vfs.write(id, offset, data).await.map_err(err)?))
    }

    async fn create(&self, dirid: fileid3, filename: &filename3, attr: sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        let mut set = set_attr(&attr);
        let mode = set.mode.take().unwrap_or(0o644);
        let mut a = self.vfs.create(dirid, name(filename)?, mode, false).await.map_err(err)?;
        if !is_empty(&set) {
            a = self.vfs.setattr(a.ino, set).await.map_err(err)?;
        }
        Ok((a.ino, self.fattr(&a)))
    }

    async fn create_exclusive(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        Ok(self.vfs.create(dirid, name(filename)?, 0o644, true).await.map_err(err)?.ino)
    }

    async fn mkdir(&self, dirid: fileid3, dirname: &filename3) -> Result<(fileid3, fattr3), nfsstat3> {
        let a = self.vfs.mkdir(dirid, name(dirname)?, 0o755).await.map_err(err)?;
        Ok((a.ino, self.fattr(&a)))
    }

    async fn remove(&self, dirid: fileid3, filename: &filename3) -> Result<(), nfsstat3> {
        // NFSv3 uses REMOVE for files and RMDIR for directories, but nfsserve
        // routes both here, so pick based on what the entry is.
        let n = name(filename)?;
        let a = self.vfs.lookup(dirid, n).await.map_err(err)?;
        self.vfs.remove(dirid, n, a.is_dir()).await.map_err(err)
    }

    async fn rename(
        &self,
        from_dirid: fileid3,
        from_filename: &filename3,
        to_dirid: fileid3,
        to_filename: &filename3,
    ) -> Result<(), nfsstat3> {
        self.vfs
            .rename(from_dirid, name(from_filename)?, to_dirid, name(to_filename)?)
            .await
            .map_err(err)
    }

    async fn readdir(&self, dirid: fileid3, start_after: fileid3, max_entries: usize) -> Result<ReadDirResult, nfsstat3> {
        let entries = self.vfs.readdir(dirid).await.map_err(err)?;
        let start = if start_after == 0 {
            0
        } else {
            entries
                .iter()
                .position(|(_, a)| a.ino == start_after)
                .map(|i| i + 1)
                .ok_or(nfsstat3::NFS3ERR_BAD_COOKIE)?
        };
        let page: Vec<DirEntry> = entries[start..]
            .iter()
            .take(max_entries)
            .map(|(n, a)| DirEntry { fileid: a.ino, name: n.as_bytes().into(), attr: self.fattr(a) })
            .collect();
        let end = start + page.len() >= entries.len();
        Ok(ReadDirResult { entries: page, end })
    }

    async fn symlink(
        &self,
        dirid: fileid3,
        linkname: &filename3,
        symlink: &nfspath3,
        _attr: &sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        let target = std::str::from_utf8(&symlink.0).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
        let a = self.vfs.symlink(dirid, name(linkname)?, target).await.map_err(err)?;
        Ok((a.ino, self.fattr(&a)))
    }

    async fn readlink(&self, id: fileid3) -> Result<nfspath3, nfsstat3> {
        Ok(self.vfs.readlink(id).await.map_err(err)?.into_bytes().into())
    }
}

/// Client attribute cache timeout, in seconds. NFS has no way to invalidate
/// the client's cache, so this bounds how stale a changed source can look.
const ACTIMEO: u32 = 1;

fn mount_command(port: u16, mountpoint: &Path) -> Vec<String> {
    let opts = format!("vers=3,tcp,rsize=1048576,wsize=1048576,actimeo={ACTIMEO},port={port},mountport={port}");
    let mp = mountpoint.display().to_string();
    if cfg!(target_os = "macos") {
        vec!["mount_nfs".into(), "-o".into(), format!("nolocks,{opts}"), "127.0.0.1:/".into(), mp]
    } else {
        vec!["mount".into(), "-t".into(), "nfs".into(), "-o".into(), format!("nolock,{opts}"), "127.0.0.1:/".into(), mp]
    }
}

fn run(cmd: &[String]) -> anyhow::Result<()> {
    let out = Command::new(&cmd[0]).args(&cmd[1..]).output().with_context(|| format!("running {}", cmd[0]))?;
    if !out.status.success() {
        bail!("{} failed: {}", cmd.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// A mounted workspace, served until `unmount`.
pub struct Mounted {
    mountpoint: PathBuf,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Mounted {
    /// Resolves if the server stops, which only happens on an error. Unlike
    /// FUSE, the server isn't told when the workspace is unmounted from outside.
    pub async fn wait(&mut self) -> anyhow::Result<()> {
        (&mut self.server).await??;
        bail!("NFS server stopped")
    }

    /// Unmounts, then stops the server. The order matters: anything touching
    /// an NFS mount whose server is gone hangs. So if the mount is busy it is
    /// unmounted by force.
    pub async fn unmount(self) -> anyhow::Result<()> {
        let mp = self.mountpoint.display().to_string();
        let res = tokio::task::spawn_blocking(move || {
            run(&["umount".into(), mp.clone()]).or_else(|_| run(&["umount".into(), "-f".into(), mp]))
        })
        .await?;
        self.server.abort();
        res
    }
}

/// Serves `vfs` on an ephemeral loopback port and mounts it at `mountpoint`.
pub async fn mount(vfs: Arc<Vfs>, mountpoint: &Path, _config: &Config) -> anyhow::Result<Mounted> {
    // NFSv3 has no authentication, so the server is only reachable locally.
    let listener = NFSTcpListener::bind("127.0.0.1:0", NfsFs::new(vfs)).await?;
    let cmd = mount_command(listener.get_listen_port(), mountpoint);
    let server = tokio::spawn(async move { listener.handle_forever().await });
    // The mount talks to the server above, so it must not block the runtime.
    if let Err(e) = tokio::task::spawn_blocking(move || run(&cmd)).await? {
        server.abort();
        return Err(e);
    }
    Ok(Mounted { mountpoint: mountpoint.to_path_buf(), server })
}
