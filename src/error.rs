use std::fmt;
use std::io;

/// A POSIX errno. Every filesystem operation in afs fails with one of these so
/// the NFS frontend can map errors without losing information.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Errno(pub i32);

pub type FsResult<T> = Result<T, Errno>;

impl Errno {
    pub const NOENT: Errno = Errno(libc::ENOENT);
    pub const EXIST: Errno = Errno(libc::EEXIST);
    pub const NOTDIR: Errno = Errno(libc::ENOTDIR);
    pub const ISDIR: Errno = Errno(libc::EISDIR);
    pub const NOTEMPTY: Errno = Errno(libc::ENOTEMPTY);
    pub const ROFS: Errno = Errno(libc::EROFS);
    pub const XDEV: Errno = Errno(libc::EXDEV);
    pub const BUSY: Errno = Errno(libc::EBUSY);
    pub const INVAL: Errno = Errno(libc::EINVAL);
    pub const IO: Errno = Errno(libc::EIO);
    pub const NOTSUP: Errno = Errno(libc::ENOTSUP);
    pub const NAMETOOLONG: Errno = Errno(libc::ENAMETOOLONG);
    pub const PERM: Errno = Errno(libc::EPERM);
    pub const STALE: Errno = Errno(libc::ESTALE);
}

impl fmt::Debug for Errno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Errno({}: {})", self.0, io::Error::from_raw_os_error(self.0))
    }
}

impl fmt::Display for Errno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", io::Error::from_raw_os_error(self.0))
    }
}

impl std::error::Error for Errno {}

impl From<io::Error> for Errno {
    fn from(e: io::Error) -> Self {
        if let Some(code) = e.raw_os_error() {
            return Errno(code);
        }
        match e.kind() {
            io::ErrorKind::NotFound => Errno::NOENT,
            io::ErrorKind::AlreadyExists => Errno::EXIST,
            io::ErrorKind::PermissionDenied => Errno::PERM,
            io::ErrorKind::InvalidInput => Errno::INVAL,
            _ => {
                tracing::warn!("io error: {e}");
                Errno::IO
            }
        }
    }
}

impl From<object_store::Error> for Errno {
    fn from(e: object_store::Error) -> Self {
        match e {
            object_store::Error::NotFound { .. } => Errno::NOENT,
            e => {
                tracing::warn!("object store error: {e}");
                Errno::IO
            }
        }
    }
}
