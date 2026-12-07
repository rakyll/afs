//! FUSE frontend (Linux): mounts the VFS at a local directory.
//!
//! fuser calls the `Filesystem` methods on its session thread. Each one hands
//! the request to the tokio runtime and replies from there, so a slow
//! operation (a GCS download, say) doesn't block the others.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use fuser::{
    Errno as FuseErrno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, LockOwner,
    MountOption, OpenFlags, Owner, RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty,
    ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, ReplyXattr, Request, Session, SessionACL, SessionUnmounter,
    TimeOrNow, WriteFlags,
};
use parking_lot::Mutex;
use tokio::runtime::Handle;
use tokio::sync::oneshot;

use crate::config::Config;
use crate::error::{Errno, FsResult};
use crate::layer::{Attr, Kind};
use crate::overlay::SetAttr;
use crate::vfs::{Vfs, HIDDEN_PREFIX};

/// How long the kernel may cache names and attributes. Everything written
/// through the mount invalidates the cache itself; this bounds how stale a
/// source that changes underneath (a refreshed GCS listing) can look.
const TTL: Duration = Duration::from_secs(1);

const NOREPLACE: RenameFlags = RenameFlags::RENAME_NOREPLACE;

/// A directory listing: (inode, type, name), starting with "." and "..".
type Listing = Vec<(u64, FileType, String)>;

pub struct FuseFs {
    inner: Arc<Inner>,
}

struct Inner {
    vfs: Arc<Vfs>,
    rt: Handle,
    uid: u32,
    gid: u32,
    /// A directory on the filesystem that holds the workspace's changes;
    /// `statfs` reports its free space.
    state_dir: PathBuf,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    next_fh: u64,
    /// Open directory handles: the listing is taken at `opendir`, so paging
    /// through it with `readdir` sees a stable order.
    dirs: HashMap<u64, Arc<Listing>>,
    /// Open handles per file inode.
    open: HashMap<u64, usize>,
    /// Files unlinked while open, as (parent inode, hidden name). The VFS
    /// addresses files by path, so such a file is renamed out of the way and
    /// removed when its last handle closes (like libfuse's `.fuse_hidden`).
    hidden: HashMap<u64, (u64, String)>,
}

fn errno(e: Errno) -> FuseErrno {
    FuseErrno::from_i32(e.0)
}

fn kind(k: Kind) -> FileType {
    match k {
        Kind::File => FileType::RegularFile,
        Kind::Dir => FileType::Directory,
        Kind::Symlink => FileType::Symlink,
    }
}

/// Converts a name from the kernel, or replies with `$err` and returns.
macro_rules! utf8 {
    ($name:expr, $reply:expr, $err:ident) => {
        match $name.to_str() {
            Some(n) => n.to_owned(),
            None => return $reply.error(FuseErrno::$err),
        }
    };
}

impl Inner {
    fn attr(&self, a: &Attr) -> FileAttr {
        FileAttr {
            ino: INodeNo(a.ino),
            size: a.size,
            blocks: a.size.div_ceil(512),
            atime: a.mtime,
            mtime: a.mtime,
            ctime: a.mtime,
            crtime: a.mtime,
            kind: kind(a.kind),
            perm: (a.mode & 0o7777) as u16,
            nlink: if a.is_dir() { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn opened(&self, ino: u64) {
        *self.state.lock().open.entry(ino).or_insert(0) += 1;
    }

    fn is_open(&self, ino: u64) -> bool {
        self.state.lock().open.contains_key(&ino)
    }

    /// Drops one handle; removes the file if it was unlinked while open.
    async fn closed(&self, ino: u64) {
        let hidden = {
            let mut st = self.state.lock();
            match st.open.get_mut(&ino) {
                Some(n) if *n > 1 => {
                    *n -= 1;
                    None
                }
                _ => {
                    st.open.remove(&ino);
                    st.hidden.remove(&ino)
                }
            }
        };
        if let Some((parent, name)) = hidden {
            if let Err(e) = self.vfs.remove(parent, &name, false).await {
                tracing::warn!("removing {name}: {e}");
            }
        }
    }

    /// Moves an open file out of the namespace instead of deleting it.
    async fn hide(&self, parent: u64, name: &str, ino: u64) -> FsResult<()> {
        let hidden = format!("{HIDDEN_PREFIX}{ino}");
        self.vfs.rename(parent, name, parent, &hidden).await?;
        let still_open = {
            let mut st = self.state.lock();
            let open = st.open.contains_key(&ino);
            if open {
                st.hidden.insert(ino, (parent, hidden.clone()));
            }
            open
        };
        if !still_open {
            self.vfs.remove(parent, &hidden, false).await?;
        }
        Ok(())
    }

    /// Undoes `hide` after the operation that needed it failed.
    async fn unhide(&self, parent: u64, name: &str, ino: u64) {
        let hidden = self.state.lock().hidden.remove(&ino);
        if let Some((_, hidden)) = hidden {
            if let Err(e) = self.vfs.rename(parent, &hidden, parent, name).await {
                tracing::warn!("restoring {name}: {e}");
            }
        }
    }

    async fn unlink(&self, parent: u64, name: &str) -> FsResult<()> {
        let a = self.vfs.lookup(parent, name).await?;
        if a.is_dir() {
            return Err(Errno(libc::EPERM));
        }
        if self.is_open(a.ino) {
            return self.hide(parent, name, a.ino).await;
        }
        self.vfs.remove(parent, name, false).await
    }

    async fn rename(&self, parent: u64, name: &str, new_parent: u64, new_name: &str, noreplace: bool) -> FsResult<()> {
        let src = self.vfs.lookup(parent, name).await?;
        // A file that is replaced while open must stay readable through its
        // handles, so it is hidden first. Between the two renames the target
        // name briefly doesn't exist.
        let mut hid = None;
        match self.vfs.lookup(new_parent, new_name).await {
            Ok(_) if noreplace => return Err(Errno::EXIST),
            Ok(dst) if dst.ino != src.ino && !dst.is_dir() && self.is_open(dst.ino) => {
                self.hide(new_parent, new_name, dst.ino).await?;
                hid = Some(dst.ino);
            }
            _ => {}
        }
        let res = self.vfs.rename(parent, name, new_parent, new_name).await;
        if let (Err(_), Some(ino)) = (&res, hid) {
            self.unhide(new_parent, new_name, ino).await;
        }
        res
    }

    async fn create(&self, parent: u64, name: &str, mode: u32, flags: i32) -> FsResult<Attr> {
        let mut a = self.vfs.create(parent, name, mode & 0o7777, flags & libc::O_EXCL != 0).await?;
        // The kernel normally looks a name up before creating it, so an
        // existing file only gets here when another create won the race.
        if flags & libc::O_TRUNC != 0 && a.size > 0 {
            a = self.vfs.setattr(a.ino, SetAttr { size: Some(0), ..Default::default() }).await?;
        }
        self.opened(a.ino);
        Ok(a)
    }

    async fn list(&self, ino: u64) -> FsResult<Listing> {
        let entries = self.vfs.readdir(ino).await?;
        let parent = self.vfs.lookup(ino, "..").await.map(|a| a.ino).unwrap_or(ino);
        let mut out = Vec::with_capacity(entries.len() + 2);
        out.push((ino, FileType::Directory, ".".to_string()));
        out.push((parent, FileType::Directory, "..".to_string()));
        out.extend(
            entries
                .into_iter()
                .filter(|(n, _)| !n.starts_with(HIDDEN_PREFIX))
                .map(|(n, a)| (a.ino, kind(a.kind), n)),
        );
        Ok(out)
    }

    #[allow(clippy::unnecessary_cast)] // statvfs field widths differ by architecture
    fn statfs(&self) -> io::Result<(u64, u64, u64, u64, u64, u32, u32)> {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(self.state_dir.as_os_str().as_bytes())?;
        let mut s = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: `path` is NUL-terminated and `s` is a valid out-pointer;
        // statvfs fills it in when it returns 0.
        let s = unsafe {
            if libc::statvfs(path.as_ptr(), s.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            s.assume_init()
        };
        Ok((
            s.f_blocks as u64,
            s.f_bfree as u64,
            s.f_bavail as u64,
            s.f_files as u64,
            s.f_ffree as u64,
            s.f_frsize as u32,
            s.f_namemax as u32,
        ))
    }
}

impl FuseFs {
    /// Must be called from within the tokio runtime that will run the requests.
    pub fn new(vfs: Arc<Vfs>, state_dir: &Path) -> FuseFs {
        // SAFETY: getuid/getgid have no preconditions.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        FuseFs {
            inner: Arc::new(Inner {
                vfs,
                rt: Handle::current(),
                uid,
                gid,
                state_dir: state_dir.to_path_buf(),
                state: Mutex::new(State::default()),
            }),
        }
    }

    fn run<F, Fut>(&self, f: F)
    where
        F: FnOnce(Arc<Inner>) -> Fut,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        self.inner.rt.spawn(f(self.inner.clone()));
    }
}

fn entry(fs: &Inner, res: FsResult<Attr>, reply: ReplyEntry) {
    match res {
        Ok(a) => reply.entry(&TTL, &fs.attr(&a), Generation(0)),
        Err(e) => reply.error(errno(e)),
    }
}

fn attr(fs: &Inner, res: FsResult<Attr>, reply: ReplyAttr) {
    match res {
        Ok(a) => reply.attr(&TTL, &fs.attr(&a)),
        Err(e) => reply.error(errno(e)),
    }
}

fn empty(res: FsResult<()>, reply: ReplyEmpty) {
    match res {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(errno(e)),
    }
}

fn time(t: TimeOrNow) -> SystemTime {
    match t {
        TimeOrNow::SpecificTime(t) => t,
        TimeOrNow::Now => SystemTime::now(),
    }
}

impl Filesystem for FuseFs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let name = utf8!(name, reply, ENOENT);
        self.run(move |fs| async move { entry(&fs, fs.vfs.lookup(parent.0, &name).await, reply) });
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        self.run(move |fs| async move { attr(&fs, fs.vfs.getattr(ino.0).await, reply) });
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        // Ownership isn't stored: every file belongs to the serving user, so
        // chown is accepted and ignored.
        let set = SetAttr { mode: mode.map(|m| m & 0o7777), size, atime: atime.map(time), mtime: mtime.map(time) };
        self.run(move |fs| async move {
            let unchanged = set.mode.is_none() && set.size.is_none() && set.atime.is_none() && set.mtime.is_none();
            let res = if unchanged { fs.vfs.getattr(ino.0).await } else { fs.vfs.setattr(ino.0, set).await };
            attr(&fs, res, reply)
        });
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        self.run(move |fs| async move {
            match fs.vfs.readlink(ino.0).await {
                Ok(target) => reply.data(target.as_bytes()),
                Err(e) => reply.error(errno(e)),
            }
        });
    }

    fn mknod(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        _rdev: u32,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        if mode & libc::S_IFMT != libc::S_IFREG {
            return reply.error(FuseErrno::EPERM);
        }
        let name = utf8!(name, reply, EINVAL);
        self.run(move |fs| async move {
            entry(&fs, fs.vfs.create(parent.0, &name, mode & 0o7777, true).await, reply)
        });
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        let name = utf8!(name, reply, EINVAL);
        self.run(move |fs| async move { entry(&fs, fs.vfs.mkdir(parent.0, &name, mode & 0o7777).await, reply) });
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = utf8!(name, reply, ENOENT);
        self.run(move |fs| async move { empty(fs.unlink(parent.0, &name).await, reply) });
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = utf8!(name, reply, ENOENT);
        self.run(move |fs| async move { empty(fs.vfs.remove(parent.0, &name, true).await, reply) });
    }

    fn symlink(
        &self,
        _req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        let name = utf8!(link_name, reply, EINVAL);
        let target = utf8!(target, reply, EINVAL);
        self.run(move |fs| async move { entry(&fs, fs.vfs.symlink(parent.0, &name, &target).await, reply) });
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        // Exchange and whiteout renames aren't supported.
        if !flags.difference(NOREPLACE).is_empty() {
            return reply.error(FuseErrno::EINVAL);
        }
        let noreplace = !flags.is_empty();
        let name = utf8!(name, reply, ENOENT);
        let newname = utf8!(newname, reply, EINVAL);
        self.run(move |fs| async move {
            empty(fs.rename(parent.0, &name, newparent.0, &newname, noreplace).await, reply)
        });
    }

    fn open(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, _kill_suid_gid: bool, reply: ReplyOpen) {
        self.inner.opened(ino.0);
        reply.opened(FileHandle(0), FopenFlags::empty());
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        self.run(move |fs| async move {
            match fs.vfs.read(ino.0, offset, size).await {
                Ok(data) => reply.data(&data),
                Err(e) => reply.error(errno(e)),
            }
        });
    }

    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let data = data.to_vec();
        self.run(move |fs| async move {
            match fs.vfs.write(ino.0, offset, &data).await {
                Ok(_) => reply.written(data.len() as u32),
                Err(e) => reply.error(errno(e)),
            }
        });
    }

    fn flush(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _lock_owner: LockOwner, reply: ReplyEmpty) {
        reply.ok();
    }

    fn release(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        self.run(move |fs| async move {
            fs.closed(ino.0).await;
            reply.ok();
        });
    }

    // Writes go straight to the upper directory; there is nothing buffered here.
    fn fsync(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _datasync: bool, reply: ReplyEmpty) {
        reply.ok();
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        self.run(move |fs| async move {
            match fs.list(ino.0).await {
                Ok(entries) => {
                    let fh = {
                        let mut st = fs.state.lock();
                        st.next_fh += 1;
                        let fh = st.next_fh;
                        st.dirs.insert(fh, Arc::new(entries));
                        fh
                    };
                    reply.opened(FileHandle(fh), FopenFlags::empty());
                }
                Err(e) => reply.error(errno(e)),
            }
        });
    }

    fn readdir(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let Some(entries) = self.inner.state.lock().dirs.get(&fh.0).cloned() else {
            return reply.error(FuseErrno::EBADF);
        };
        for (i, (ino, kind, name)) in entries.iter().enumerate().skip(offset as usize) {
            // The offset is that of the next entry.
            if reply.add(INodeNo(*ino), (i + 1) as u64, *kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _flags: OpenFlags, reply: ReplyEmpty) {
        self.inner.state.lock().dirs.remove(&fh.0);
        reply.ok();
    }

    fn fsyncdir(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _datasync: bool, reply: ReplyEmpty) {
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        match self.inner.statfs() {
            Ok((blocks, bfree, bavail, files, ffree, frsize, namelen)) => {
                reply.statfs(blocks, bfree, bavail, files, ffree, frsize, namelen, frsize)
            }
            Err(e) => reply.error(e.into()),
        }
    }

    // Extended attributes aren't supported. Saying so explicitly (instead of
    // the default ENOSYS) keeps macOS from emulating them with `._` files.
    fn setxattr(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _name: &OsStr,
        _value: &[u8],
        _flags: i32,
        _position: u32,
        reply: ReplyEmpty,
    ) {
        reply.error(FuseErrno::ENOTSUP);
    }

    fn getxattr(&self, _req: &Request, _ino: INodeNo, _name: &OsStr, _size: u32, reply: ReplyXattr) {
        reply.error(FuseErrno::NO_XATTR);
    }

    fn listxattr(&self, _req: &Request, _ino: INodeNo, size: u32, reply: ReplyXattr) {
        if size == 0 {
            reply.size(0);
        } else {
            reply.data(&[]);
        }
    }

    fn removexattr(&self, _req: &Request, _ino: INodeNo, _name: &OsStr, reply: ReplyEmpty) {
        reply.error(FuseErrno::NO_XATTR);
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        flags: i32,
        _kill_suid_gid: bool,
        _owner: Owner,
        reply: ReplyCreate,
    ) {
        let name = utf8!(name, reply, EINVAL);
        self.run(move |fs| async move {
            match fs.create(parent.0, &name, mode, flags).await {
                Ok(a) => reply.created(&TTL, &fs.attr(&a), Generation(0), FileHandle(0), FopenFlags::empty()),
                Err(e) => reply.error(errno(e)),
            }
        });
    }
}

/// A mounted workspace. The session runs on its own thread until the
/// filesystem is unmounted, by `unmount` or from outside (`umount`).
pub struct Mounted {
    unmounter: Option<SessionUnmounter>,
    done: oneshot::Receiver<io::Result<()>>,
}

impl Mounted {
    /// Resolves when the session ends.
    pub async fn wait(&mut self) -> anyhow::Result<()> {
        match (&mut self.done).await {
            Ok(res) => Ok(res?),
            Err(_) => anyhow::bail!("FUSE session thread died"),
        }
    }

    /// Unmounts and waits briefly for the session to end. Fails with EBUSY
    /// if the mount is still in use.
    pub async fn unmount(mut self) -> anyhow::Result<()> {
        if let Some(mut u) = self.unmounter.take() {
            tokio::task::spawn_blocking(move || u.unmount()).await??;
        }
        match tokio::time::timeout(Duration::from_secs(5), self.wait()).await {
            Ok(res) => res,
            Err(_) => anyhow::bail!("FUSE session still running after unmount"),
        }
    }
}

/// Mounts `vfs` at `mountpoint`.
pub async fn mount(vfs: Arc<Vfs>, mountpoint: &Path, config: &Config) -> anyhow::Result<Mounted> {
    let fs = FuseFs::new(vfs, &config.host.state_dir);
    let mut options = fuser::Config::default();
    options.mount_options = vec![
        MountOption::FSName("afs".into()),
        MountOption::Subtype("afs".into()),
        // Let the kernel enforce the permission bits.
        MountOption::DefaultPermissions,
        MountOption::NoAtime,
    ];
    if config.fuse.allow_other {
        options.acl = SessionACL::All;
    }
    let mountpoint = mountpoint.to_path_buf();
    let (ready_tx, ready_rx) = oneshot::channel();
    let (done_tx, done_rx) = oneshot::channel();
    std::thread::Builder::new().name("afs-fuse".into()).spawn(move || {
        // Mounting blocks on the kernel handshake, so it happens here too.
        let mut session = match Session::new(fs, &mountpoint, &options) {
            Ok(s) => s,
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        };
        let _ = ready_tx.send(Ok(session.unmount_callable()));
        let _ = done_tx.send(session.run());
    })?;
    let unmounter = ready_rx.await??;
    Ok(Mounted { unmounter: Some(unmounter), done: done_rx })
}
