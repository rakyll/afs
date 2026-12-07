//! afs: an overlay filesystem for agent workspaces.
//!
//! A workspace is a set of copy-on-write overlay mounts composed under one
//! root (e.g. `/workspace`). Each mount layers a private upper directory over
//! a read-only source: a GCS prefix, a git repo, or a snapshot. The
//! workspace is mounted as a local directory (with FUSE on Linux, over loopback
//! NFS elsewhere), and its merged content can be captured as a deduplicated,
//! content-addressed snapshot.

pub mod blob;
pub mod config;
pub mod control;
pub mod error;
#[cfg(target_os = "linux")]
pub mod fuse;
pub mod layer;
#[cfg(not(target_os = "linux"))]
pub mod nfs;
pub mod overlay;
pub mod rollsum;
pub mod schema;
pub mod snapshot;
pub mod vfs;
pub mod workspace;
