//! afs: an overlay filesystem for agent workspaces.
//!
//! A workspace is a set of copy-on-write overlay mounts composed under one
//! root (e.g. `/workspace`). Each mount layers a private upper directory over
//! a read-only source: a GCS prefix, a git repo, or a snapshot. The
//! workspace is served over NFS, so many clients can share it read-write, and
//! its merged content can be captured as a deduplicated, content-addressed
//! snapshot.

pub mod blob;
pub mod config;
pub mod control;
pub mod error;
pub mod layer;
pub mod nfs;
pub mod overlay;
pub mod rollsum;
pub mod schema;
pub mod snapshot;
pub mod vfs;
pub mod workspace;
