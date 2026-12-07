# afs

An overlay filesystem for agent workspaces, written in Rust.

afs gives an agent a single directory (e.g. `/workspace`) assembled from
several data sources: GCS buckets, git repos, and earlier snapshots. Every source is mounted copy-on-write, so the agent can
change anything without touching the originals. The workspace is mounted as
a local directory, and its contents can be saved as a deduplicated,
content-addressed snapshot.

```
/workspace                 <- root overlay (empty, a repo, or a snapshot)
├── src/app                <- git+https://github.com/org/app.git#main
└── data                   <- gs://bucket/datasets/v3   (ro)
```

## Features

- **Overlay mounts.** Each mount puts a private, writable upper directory on
  top of a read-only source. Writes copy files up on first modification, and
  deletes are recorded as whiteouts. The on-disk format follows aufs
  (`.wh.<name>`, `.wh..wh..opq`).
- **Sources:**
  - `gs://bucket/prefix`: directories are listed lazily, with an optional TTL.
    An object is downloaded on first read into a content-keyed cache that
    workspaces can share.
  - `git+<url>[#branch|tag|commit]`: cloned once into the shared cache
    (optionally shallow). Each workspace gets its own copy-on-write view.
    Use `git+file:///path/to/repo` for a repo on the same machine.
  - `snapshot:<id>`: a previous snapshot. Its blobs are fetched lazily.
- **Snapshots.** These capture the merged workspace in a
  [Perkeep](https://perkeep.org)-style blob store. Files are split into
  content-defined chunks and described by JSON schema blobs, all addressed by
  BLAKE3 hash. Chunks, files, and directory trees are deduplicated across all
  snapshots. Snapshots go to GCS, S3, or a local directory (or several at
  once, as replicas). They can be restored to a directory or used to boot a
  new workspace.
- **Mounted in user space.** `afs serve` mounts the workspace as a local
  directory: with FUSE on Linux, and over a loopback NFSv3 server on macOS,
  where FUSE would need a kernel extension. Neither needs root.

## Build

```sh
cargo build --release
```

To run:

- **Linux:** install `fuse3`. It provides `fusermount3`, which lets non-root
  users mount.
- **macOS:** nothing to install. The app that runs your shell needs access
  to network volumes (System Settings > Privacy & Security > Files and
  Folders); without it, the mount succeeds but reading it fails with
  "Operation not permitted".

## Demo

`./demo.sh` walks through every feature in a temp directory: overlay mounts,
copy-on-write, whiteouts, git inside the overlay, snapshots, restore, and
booting from a snapshot. It works offline. Set
`AFS_DEMO_GCS=gs://bucket/prefix` to include a GCS mount, and `PAUSE=1` to
step through it.

## Quick start

```yaml
# afs.yaml
mountpoint: /workspace
host:
  state_dir: /var/lib/afs/agent-1
  cache_dir: /var/cache/afs

snapshots:
  store: gs://my-bucket/afs-snapshots
  exclude: [/data]

mounts:
  - path: /src/app
    source: "git+https://github.com/org/app.git#main"
    depth: 1
  - path: /data
    source: gs://my-bucket/datasets/v3
    mode: ro

files:
  - path: /src/app/AGENTS.md
    content: |
      - Run `go test` to ensure that tests are passing.
      - Do not modify the public API.
```

```sh
# Mount the workspace at /workspace. Runs until Ctrl-C or SIGTERM, and
# unmounts on the way out.
afs serve
```

On Linux the mount is private to the user running afs. To let other users
in, for example to bind the mount into a container, set
`fuse.allow_other: true`. Non-root users also need `user_allow_other` in
`/etc/fuse.conf`.

afs reads its config from `afs.yaml` in the current directory, from
`AFS_CONFIG`, or from the file passed with `-c/--config`. See
[`afs.example.yaml`](afs.example.yaml) for every option. The workspace root is
an empty, writable directory unless a mount with `path: /` gives it a source.

`files` adds files with inline content, such as agent instructions. Each one
is layered over the mount that holds it and wins over that mount's source.
Agents can edit or delete them like any other file. Their changes persist and
are captured in snapshots. When booting from a snapshot, the snapshot's copy is
used. An inline file can't be a mount point or contain one.

## Snapshots

```sh
afs snapshot create -m "after refactor"   # prints the snapshot id
afs snapshot list
afs snapshot restore 64e2390823 ./out      # materialize into an empty dir
afs serve --from-snapshot 64e2390823 --reset
```

- **`create`** asks the running daemon through its control socket
  (`<state_dir>/control.sock`). The daemon pauses writers for the duration,
  so the snapshot is a consistent point-in-time view. If no daemon is
  running, the workspace is opened directly.
- **Excluding mounts.** List mount paths in `snapshots.exclude` to leave
  them out. This is useful for large read-only datasets.
- **Booting from a snapshot.** `--from-snapshot` replaces the root's source
  with the snapshot. Mounts that were captured in the snapshot are served
  from it, while excluded mounts stay live. `--reset` discards
  the workspace's existing local changes.
- **Ids.** A snapshot's id is the ref of its snapshot blob
  (`blake3-<hex>`). Any unique prefix of the hex digest works.

### Store

Snapshots are stored the way [Perkeep](https://perkeep.org) stores data.
Everything is an immutable blob named by its hash, and files and directories
are described by JSON [schema blobs](https://perkeep.org/doc/schema/):

- **Chunks.** Regular files are split with bup's rolling checksum into
  content-defined chunks of 64 KiB to 1 MiB. An edit to a large file adds
  only the chunks around it. Mounting a snapshot downloads only the chunks
  that reads touch.
- **`file`** blobs list a file's chunks as `parts` (`blobRef`, `size`). Very
  long lists are nested through `bytes` blobs (`bytesRef`).
- **`directory`** blobs point at a `static-set` holding their entries' schema
  blobs. Large sets are split with `mergeSets`. `symlink` blobs hold
  `symlinkTarget`. Names, `unixPermission`, and `unixMtime` follow Perkeep's
  common attributes.
- **`afs-snapshot`** blobs name a root directory, plus the creation time,
  label, and counts. This is afs's only addition to the schema.

```yaml
snapshots:
  store: s3://my-bucket/afs              # one store
  # store: [gs://a/afs, s3://b/afs]     # or replicas: writes go to all,
                                         # reads use the first that has a blob
```

A store can be `gs://bucket/prefix`, `s3://bucket/prefix`, `file:///path`,
or a local path. A blob is uploaded only to the stores that don't already
have it. Downloads are checked against their hash and cached in
`<cache_dir>/blobs`. Layout inside each store:

```
blobs/<h[0..2]>/blake3-<h>   chunks and schema blobs (deduplicated)
roots/blake3-<h>             empty marker for each snapshot blob
```

Like Perkeep, afs never deletes blobs. There is no garbage collection yet.

## Credentials

GCS access uses Application Default Credentials. afs looks in this order:

1. `GOOGLE_APPLICATION_CREDENTIALS`
2. `gcloud auth application-default login`
3. The GCE/GKE metadata server

S3 stores read the standard AWS environment variables: `AWS_ACCESS_KEY_ID`,
`AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`, `AWS_REGION`, and, for
S3-compatible services such as MinIO or R2, `AWS_ENDPOINT`. On EC2 and ECS,
instance and task credentials are picked up automatically.

Git uses your normal git configuration (SSH keys, credential helpers).

## Layout on disk

```
<state_dir>/upper/_root        root mount's changes
<state_dir>/upper/m_src__app   /src/app mount's changes
<state_dir>/lock               held by the owning afs process
<state_dir>/control.sock       control socket while serving
<cache_dir>/git/<key>          shared git clones
<cache_dir>/gcs/<key>          shared GCS object cache
<cache_dir>/blobs/blake3-<h>   shared snapshot blob cache (chunks, schema blobs)
```

## Semantics and limitations

- **Renames.** Renaming a directory that comes from a source copies the
  whole subtree up first. This always succeeds, but costs time and space
  proportional to the tree. (Linux overlayfs returns `EXDEV` instead.)
- **Not supported:** hard links, xattrs, special files, and non-UTF-8 names.
  Renames across mounts return `EXDEV`. Removing or renaming a mount point
  returns `EBUSY`.
- **Large GCS objects.** A GCS object is downloaded in full on first read.
- **Ownership.** Every file is owned by the user running afs. `chown` is
  accepted and ignored.
- **Inode numbers** are stable only for the life of the `afs serve` process.
- **One host.** The mount is local. To use a workspace on another machine,
  snapshot it and boot from the snapshot there.
- **Linux (FUSE):**
  - Files deleted while open stay usable until they are closed. Until then
    they exist as `.afs-hidden-<n>` in their directory: hidden from listings
    and snapshots, but `rmdir` of that directory fails with `ENOTEMPTY`.
  - `umount` of the mountpoint stops `afs serve`.
  - If afs is killed (`kill -9`), the mountpoint is left behind dead. Clear
    it with `fusermount3 -u <mountpoint>`.
- **macOS (NFS):**
  - Changes to a source that happen behind the mount (a refreshed GCS
    listing) can take a second to show up. There is no byte-range locking.
  - The server listens on a loopback port only. NFSv3 has no authentication,
    so other local users can reach that port.
  - If the mount is still in use when afs stops, it is unmounted by force.
  - If afs is killed (`kill -9`), anything touching the mountpoint hangs
    until you run `umount -f <mountpoint>`.
- **Shared caches.** Git clones are refreshed only when `update: true`, at
  startup. Changing a shared source changes what every workspace sees for
  files it hasn't modified.

## Development

```sh
cargo test     # overlay semantics, mounts, snapshot round trip
AFS_LOG=afs=debug afs serve
```

Code map:

| File | Purpose |
|---|---|
| `src/overlay.rs` | copy-on-write overlay (whiteouts, copy-up, rename) |
| `src/vfs.rs` | mount composition, inode table, namespace lock |
| `src/layer/` | sources: `gcs`, `git`, `snapshot`, `inline` |
| `src/blob.rs` | blob refs, replicated GCS/S3/local blob store |
| `src/schema.rs` | Perkeep schema blobs |
| `src/rollsum.rs` | content-defined chunking |
| `src/snapshot.rs` | snapshot create/list/restore, tree reading |
| `src/fuse.rs` | FUSE frontend (Linux) |
| `src/nfs.rs` | NFSv3 frontend (macOS) |
| `src/control.rs` | daemon control socket |
| `src/workspace.rs` | builds a workspace from `afs.yaml` |
