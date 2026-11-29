# afs

An overlay filesystem for agent workspaces, written in Rust.

afs gives an agent a single directory (e.g. `/workspace`) assembled from
several data sources: GCS buckets, git repos, and earlier snapshots. Every source is mounted copy-on-write, so the agent can
change anything without touching the originals. The workspace can be shared
read-write by many clients, and its contents can be saved as a deduplicated,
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
- **Shareable read-write.** One `afs serve` process is the single source of
  truth for a workspace. Any number of clients can mount it and see each
  other's writes, locally or over NFS from other hosts.
- **Snapshots.** These capture the merged workspace as a BLAKE3
  content-addressed tree. File contents are deduplicated across all
  snapshots. Snapshots go to a local directory or a GCS prefix, and can be
  restored to a directory or used to boot a new workspace.
- **Served over NFSv3.** This needs no kernel extension and works on macOS
  and Linux.

## Build

```sh
cargo build --release
```

## Demo

`./demo.sh` walks through every feature in a temp directory: overlay mounts,
copy-on-write, whiteouts, git inside the overlay, two clients sharing one
workspace, snapshots, restore, and booting from a snapshot. It works offline.
Set `AFS_DEMO_GCS=gs://bucket/prefix` to include a GCS mount, and `PAUSE=1`
to step through it. It uses `sudo` only for `mount`/`umount` when the OS
requires it.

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
# Serve over NFS and mount at /workspace (mounting needs root).
sudo afs serve --mount

# ...or serve and mount it yourself, possibly from other hosts:
afs serve --listen 0.0.0.0:11111
#   macOS: mount_nfs -o nolocks,vers=3,tcp,port=11111,mountport=11111 host:/ /workspace
#   Linux: mount -t nfs -o vers=3,tcp,nolock,port=11111,mountport=11111 host:/ /workspace
```

afs reads its config from `afs.yaml` in the current directory, or from the
file passed with `-c/--config`. See [`afs.example.yaml`](afs.example.yaml) for
every option. The workspace root is an empty, writable directory unless a
mount with `path: /` gives it a source.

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
- **Ids.** Any unique prefix of a snapshot id works.

Store layout:

```
blobs/<h[0..2]>/<blake3>   file contents (deduplicated)
snapshots/<id>.json        manifest: directory tree with modes, mtimes, hashes
index/<id>.json            summary for `snapshot list`
```

## Credentials

GCS access uses Application Default Credentials. afs looks in this order:

1. `GOOGLE_APPLICATION_CREDENTIALS`
2. `gcloud auth application-default login`
3. The GCE/GKE metadata server

Git uses your normal git configuration (SSH keys, credential helpers).

## Layout on disk

```
<state_dir>/upper/_root        root mount's changes
<state_dir>/upper/m_src__app   /src/app mount's changes
<state_dir>/lock               held by the owning afs process
<state_dir>/control.sock       control socket while serving
<cache_dir>/git/<key>          shared git clones
<cache_dir>/gcs/<key>          shared GCS object cache
<cache_dir>/blobs/<hash>       shared snapshot blob cache
```

## Semantics and limitations

- **Renames.** Renaming a directory that comes from a source copies the
  whole subtree up first. This always succeeds, but costs time and space
  proportional to the tree. (Linux overlayfs returns `EXDEV` instead.)
- **Not supported:** hard links, xattrs, special files, and non-UTF-8 names.
  Renames across mounts return `EXDEV`. Removing or renaming a mount point
  returns `EBUSY`.
- **Large GCS objects.** A GCS object is downloaded in full on first read.
- **Inode numbers** are stable only for the life of the server. NFS clients
  get stale handles after a restart and must remount.
- **Shared read-write.** Consistency is close-to-open, governed by the NFS
  `actimeo` setting. There is no cross-client byte-range locking: NFS is
  mounted with `nolocks`.
- **Loopback NFS on Linux.** A Linux host that mounts its own afs server can
  deadlock under heavy memory pressure. For long-running Linux hosts, consider
  serving from a separate machine, or adding a FUSE frontend.
- **Security.** NFSv3 has no authentication. Bind to `127.0.0.1` unless the
  network is trusted.
- **Shared caches.** Git clones are refreshed only when `update = true`, at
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
| `src/snapshot.rs` | content-addressed store, create/restore |
| `src/nfs.rs` | NFSv3 server |
| `src/control.rs` | daemon control socket |
| `src/workspace.rs` | builds a workspace from `afs.yaml` |
