//! Perkeep schema blobs: JSON blobs that describe files and directories in
//! terms of other blobs (see perkeep.org/doc/schema). A file is a list of
//! `parts` pointing at content chunks; a directory points at a `static-set`
//! of its entries' schema blobs. The tree is a Merkle DAG, so unchanged
//! files and subtrees are shared between snapshots.
//!
//! afs adds one type, `afs-snapshot`, naming a snapshot's root directory.

use chrono::{DateTime, SecondsFormat};
use serde::{Deserialize, Serialize};

use crate::blob::BlobRef;

/// Parts or members per schema blob, keeping each well under Perkeep's
/// 1 MiB limit. Longer lists are split into a tree.
pub const MAX_REFS: usize = 8192;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Blob {
    pub camli_version: u32,
    #[serde(flatten)]
    pub schema: Schema,
}

impl Blob {
    pub fn new(schema: Schema) -> Blob {
        Blob { camli_version: 1, schema }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("schema blobs serialize")
    }

    pub fn parse(data: &[u8]) -> anyhow::Result<Blob> {
        Ok(serde_json::from_slice(data)?)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "camliType", rename_all = "kebab-case")]
pub enum Schema {
    #[serde(rename_all = "camelCase")]
    File {
        #[serde(flatten)]
        common: Common,
        parts: Vec<Part>,
    },
    Bytes {
        parts: Vec<Part>,
    },
    #[serde(rename_all = "camelCase")]
    Directory {
        #[serde(flatten)]
        common: Common,
        /// A `static-set` of the entries' schema blobs.
        entries: BlobRef,
    },
    #[serde(rename_all = "camelCase")]
    StaticSet {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        members: Vec<BlobRef>,
        /// Large sets are split; their members are the union of these sets.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        merge_sets: Vec<BlobRef>,
    },
    #[serde(rename_all = "camelCase")]
    Symlink {
        #[serde(flatten)]
        common: Common,
        symlink_target: String,
    },
    #[serde(rename = "afs-snapshot", rename_all = "camelCase")]
    Snapshot {
        /// The root `directory` blob.
        root: BlobRef,
        created_at: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        files: u64,
        bytes: u64,
    },
}

/// Attributes shared by file, directory, and symlink blobs.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Common {
    pub file_name: String,
    /// Octal permission bits, e.g. "0644".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unix_permission: Option<String>,
    /// RFC 3339 time, e.g. "2026-11-29T00:59:06Z".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unix_mtime: Option<String>,
}

impl Common {
    pub fn new(name: &str, mode: Option<u32>, mtime: i64) -> Common {
        Common {
            file_name: name.to_string(),
            unix_permission: mode.map(|m| format!("{m:04o}")),
            unix_mtime: Some(format_time(mtime)),
        }
    }

    pub fn mode(&self, default: u32) -> u32 {
        self.unix_permission
            .as_deref()
            .and_then(|p| u32::from_str_radix(p, 8).ok())
            .unwrap_or(default)
    }

    pub fn mtime(&self) -> i64 {
        self.unix_mtime.as_deref().map_or(0, parse_time)
    }
}

/// A run of bytes in a file: from a content blob (`blobRef`), from another
/// `bytes` blob (`bytesRef`), or zeros if neither is set.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Part {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_ref: Option<BlobRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_ref: Option<BlobRef>,
    pub size: u64,
    /// Bytes to skip at the start of the referenced blob.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub offset: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

pub fn format_time(secs: i64) -> String {
    DateTime::from_timestamp(secs, 0)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub fn parse_time(s: &str) -> i64 {
    DateTime::parse_from_rfc3339(s).map_or(0, |t| t.timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perkeep_field_names() {
        let chunk = BlobRef::of(b"hello");
        let file = Blob::new(Schema::File {
            common: Common::new("a.txt", Some(0o644), 0),
            parts: vec![Part { blob_ref: Some(chunk.clone()), bytes_ref: None, size: 5, offset: 0 }],
        });
        let json = String::from_utf8(file.to_bytes()).unwrap();
        assert_eq!(
            json,
            format!(
                r#"{{"camliVersion":1,"camliType":"file","fileName":"a.txt","unixPermission":"0644","unixMtime":"1970-01-01T00:00:00Z","parts":[{{"blobRef":"{chunk}","size":5}}]}}"#
            )
        );
        match Blob::parse(json.as_bytes()).unwrap().schema {
            Schema::File { common, parts } => {
                assert_eq!(common.mode(0), 0o644);
                assert_eq!(parts[0].blob_ref.as_ref(), Some(&chunk));
            }
            other => panic!("{other:?}"),
        }
        let set = Blob::new(Schema::StaticSet { members: vec![chunk], merge_sets: vec![] });
        assert!(String::from_utf8(set.to_bytes()).unwrap().contains(r#""camliType":"static-set","members":["#));
    }
}
