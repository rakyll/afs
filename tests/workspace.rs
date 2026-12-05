use std::fs;
use std::path::Path;
use std::process::Command;

use afs::blob::Store;
use afs::config::Config;
use afs::error::Errno;
use afs::overlay::SetAttr;
use afs::snapshot;
use afs::vfs::{Vfs, ROOT_INO};
use afs::workspace::Workspace;

fn write(p: &Path, s: &str) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, s).unwrap();
}

/// Commits everything under `dir` to a new git repo on branch main.
fn make_repo(dir: &Path) {
    let git = |args: &[&str]| {
        let ok = Command::new("git")
            .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?} failed");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "init"]);
}

/// A workspace whose root is a git repo, with a second repo mounted at /data
/// and a read-only repo at /ref.
async fn setup(tmp: &Path, extra: &str) -> Workspace {
    setup_with(tmp, extra, "").await
}

async fn setup_with(tmp: &Path, extra: &str, top: &str) -> Workspace {
    write(&tmp.join("base/README"), "base readme");
    write(&tmp.join("base/src/main.rs"), "fn main() {}");
    write(&tmp.join("base/src/lib.rs"), "// lib");
    write(&tmp.join("data/table.csv"), "a,b\n1,2\n");
    write(&tmp.join("ref/doc.txt"), "reference");
    for repo in ["base", "data", "ref"] {
        make_repo(&tmp.join(repo));
    }
    let url = |repo: &str| format!("git+file://{}#main", tmp.join(repo).display());
    let cfg = format!(
        r#"
mountpoint: mnt
host:
  state_dir: state

snapshots:
  exclude: [/ref]
  {extra}

mounts:
  - path: /
    source: "{base}"
  - path: /data
    source: "{data}"
  - path: /ref
    source: "{ref_}"
    mode: ro
{top}
"#,
        base = url("base"),
        data = url("data"),
        ref_ = url("ref"),
    );
    let path = tmp.join("afs.yaml");
    fs::write(&path, cfg).unwrap();
    Workspace::open(Config::load(&path).unwrap(), None, false).await.unwrap()
}

async fn ino(vfs: &Vfs, path: &str) -> Result<u64, Errno> {
    let mut ino = ROOT_INO;
    for c in path.split('/').filter(|c| !c.is_empty()) {
        ino = vfs.lookup(ino, c).await?.ino;
    }
    Ok(ino)
}

async fn read(vfs: &Vfs, path: &str) -> String {
    String::from_utf8(vfs.read(ino(vfs, path).await.unwrap(), 0, 1 << 20).await.unwrap()).unwrap()
}

async fn names(vfs: &Vfs, path: &str) -> Vec<String> {
    let dir = ino(vfs, path).await.unwrap();
    vfs.readdir(dir).await.unwrap().into_iter().map(|(n, _)| n).collect()
}

#[tokio::test]
async fn overlay_copy_on_write() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = setup(tmp.path(), "").await;
    let vfs = &ws.vfs;

    assert_eq!(names(vfs, "").await, [".git", "README", "data", "ref", "src"]);
    assert_eq!(read(vfs, "src/main.rs").await, "fn main() {}");

    // Writes copy up and never touch the source.
    let main = ino(vfs, "src/main.rs").await.unwrap();
    vfs.write(main, 0, b"FN").await.unwrap();
    assert_eq!(read(vfs, "src/main.rs").await, "FN main() {}");
    assert_eq!(fs::read_to_string(tmp.path().join("base/src/main.rs")).unwrap(), "fn main() {}");

    // Deleting a lower file hides it; recreating it starts empty.
    let src = ino(vfs, "src").await.unwrap();
    vfs.remove(src, "lib.rs", false).await.unwrap();
    assert_eq!(names(vfs, "src").await, ["main.rs"]);
    assert!(tmp.path().join("base/src/lib.rs").exists());
    let lib = vfs.create(src, "lib.rs", 0o644, true).await.unwrap();
    assert_eq!(lib.size, 0);

    // Removing a lower dir and recreating it doesn't resurrect its children.
    vfs.remove(src, "lib.rs", false).await.unwrap();
    vfs.remove(src, "main.rs", false).await.unwrap();
    vfs.remove(ROOT_INO, "src", true).await.unwrap();
    assert_eq!(ino(vfs, "src").await, Err(Errno::NOENT));
    vfs.mkdir(ROOT_INO, "src", 0o755).await.unwrap();
    assert!(names(vfs, "src").await.is_empty());

    // Metadata names are reserved.
    assert_eq!(vfs.create(ROOT_INO, ".wh.x", 0o644, true).await.unwrap_err(), Errno::PERM);
}

#[tokio::test]
async fn rename_and_mounts() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = setup(tmp.path(), "").await;
    let vfs = &ws.vfs;

    // Renaming a lower directory moves its full content.
    vfs.rename(ROOT_INO, "src", ROOT_INO, "code").await.unwrap();
    assert_eq!(names(vfs, "code").await, ["lib.rs", "main.rs"]);
    assert_eq!(ino(vfs, "src").await, Err(Errno::NOENT));
    // Recreating the old name must not show the old lower content.
    vfs.mkdir(ROOT_INO, "src", 0o755).await.unwrap();
    assert!(names(vfs, "src").await.is_empty());

    // Inodes follow renames.
    let main = ino(vfs, "code/main.rs").await.unwrap();
    let code = ino(vfs, "code").await.unwrap();
    vfs.rename(code, "main.rs", ROOT_INO, "main.rs").await.unwrap();
    assert_eq!(ino(vfs, "main.rs").await.unwrap(), main);

    // Mounts: separate overlays, can't cross them or remove mount points.
    assert_eq!(read(vfs, "data/table.csv").await, "a,b\n1,2\n");
    let data = ino(vfs, "data").await.unwrap();
    assert_eq!(vfs.rename(data, "table.csv", ROOT_INO, "t.csv").await, Err(Errno::XDEV));
    assert_eq!(vfs.remove(ROOT_INO, "data", true).await, Err(Errno::BUSY));

    // Read-only mounts reject writes.
    let refdir = ino(vfs, "ref").await.unwrap();
    assert_eq!(vfs.create(refdir, "x", 0o644, true).await.unwrap_err(), Errno::ROFS);
    let doc = ino(vfs, "ref/doc.txt").await.unwrap();
    assert_eq!(vfs.write(doc, 0, b"x").await.unwrap_err(), Errno::ROFS);
}

#[tokio::test]
async fn state_dir_is_exclusive() {
    let tmp = tempfile::tempdir().unwrap();
    let _ws = setup(tmp.path(), "").await;
    let cfg = Config::load(&tmp.path().join("afs.yaml")).unwrap();
    assert!(Workspace::open(cfg, None, false).await.is_err());
}

#[tokio::test]
async fn snapshot_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("afs.yaml");
    let id = {
        let ws = setup(tmp.path(), "store: snaps").await;
        let vfs = &ws.vfs;
        let notes = vfs.create(ROOT_INO, "notes.md", 0o600, true).await.unwrap();
        vfs.write(notes.ino, 0, b"agent notes").await.unwrap();
        let data = ino(vfs, "data").await.unwrap();
        vfs.symlink(data, "link", "table.csv").await.unwrap();
        vfs.remove(ROOT_INO, "README", false).await.unwrap();

        let m = ws.snapshot(Some("first".into())).await.unwrap();
        // Unchanged content dedups to the same blobs.
        let m2 = ws.snapshot(None).await.unwrap();
        assert_eq!(m.summary.files, m2.summary.files);
        m.summary.id
    };

    // Materialize it.
    let cfg = Config::load(&cfg_path).unwrap();
    let store = Store::open(&cfg.snapshot_store(), &cfg.cache_dir()).unwrap();
    assert_eq!(snapshot::list(&store).await.unwrap().len(), 2);
    // Ids resolve from a digest prefix, with or without the algorithm.
    let snap = snapshot::find(&store, &id["blake3-".len()..][..6]).await.unwrap();
    assert_eq!(snapshot::find(&store, &id[..13]).await.unwrap().summary.id, id);
    let out = tmp.path().join("restored");
    snapshot::restore(&store, &snap, &out).await.unwrap();
    assert_eq!(fs::read_to_string(out.join("notes.md")).unwrap(), "agent notes");
    assert_eq!(fs::read_to_string(out.join("data/table.csv")).unwrap(), "a,b\n1,2\n");
    assert_eq!(fs::read_link(out.join("data/link")).unwrap().to_str(), Some("table.csv"));
    assert!(!out.join("README").exists());
    assert!(!out.join("ref").exists(), "excluded mounts are not captured");

    // Boot a workspace from it: without --reset, local changes block it.
    assert!(Workspace::open(Config::load(&cfg_path).unwrap(), Some(&id), false).await.is_err());
    let ws = Workspace::open(Config::load(&cfg_path).unwrap(), Some(&id), true).await.unwrap();
    let vfs = &ws.vfs;
    assert_eq!(read(vfs, "notes.md").await, "agent notes");
    assert_eq!(read(vfs, "data/table.csv").await, "a,b\n1,2\n");
    assert_eq!(read(vfs, "ref/doc.txt").await, "reference");
    assert_eq!(ino(vfs, "README").await, Err(Errno::NOENT));
    // And it is writable on top.
    let notes = ino(vfs, "notes.md").await.unwrap();
    vfs.write(notes, 0, b"AGENT").await.unwrap();
    assert_eq!(read(vfs, "notes.md").await, "AGENT notes");
}

fn count_files(dir: &Path) -> usize {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .map(|p| if p.is_dir() { count_files(&p) } else { 1 })
        .sum()
}

#[tokio::test]
async fn chunked_snapshots_replicate() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("afs.yaml");
    let mut x = 1u64;
    let big: Vec<u8> = (0..3 << 20)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect();
    let (id1, id2) = {
        let ws = setup(tmp.path(), "store: [snaps-a, snaps-b]").await;
        let vfs = &ws.vfs;
        let f = vfs.create(ROOT_INO, "big.bin", 0o644, true).await.unwrap();
        vfs.write(f.ino, 0, &big).await.unwrap();
        let id1 = ws.snapshot(None).await.unwrap().summary.id;
        let before = count_files(&tmp.path().join("snaps-a/blobs"));
        // A small edit re-uploads only the chunks around it.
        vfs.write(f.ino, 100, b"edit").await.unwrap();
        let id2 = ws.snapshot(None).await.unwrap().summary.id;
        let added = count_files(&tmp.path().join("snaps-a/blobs")) - before;
        assert!(added < 10, "{added} new blobs for a 4-byte edit");
        (id1, id2)
    };
    // Every blob is in both stores.
    assert_eq!(count_files(&tmp.path().join("snaps-a")), count_files(&tmp.path().join("snaps-b")));

    // With one replica gone (and a cold cache), reads fall back to the other.
    fs::remove_dir_all(tmp.path().join("snaps-a/blobs")).unwrap();
    fs::remove_dir_all(tmp.path().join("state/cache/blobs")).unwrap();
    let ws = Workspace::open(Config::load(&cfg_path).unwrap(), Some(&id2), true).await.unwrap();
    let f = ino(&ws.vfs, "big.bin").await.unwrap();
    let mid = ws.vfs.read(f, 1_500_000, 100_000).await.unwrap();
    assert_eq!(mid, big[1_500_000..1_600_000]);
    assert_eq!(ws.vfs.read(f, 96, 12).await.unwrap(), [&big[96..100], &b"edit"[..], &big[104..108]].concat());
    drop(ws);

    let cfg = Config::load(&cfg_path).unwrap();
    let store = Store::open(&cfg.snapshot_store(), &cfg.cache_dir()).unwrap();
    let out = tmp.path().join("restored");
    snapshot::restore(&store, &snapshot::find(&store, &id1).await.unwrap(), &out).await.unwrap();
    assert!(fs::read(out.join("big.bin")).unwrap() == big);
}

#[tokio::test]
async fn inline_files() {
    let tmp = tempfile::tempdir().unwrap();
    let files = r#"
files:
  - path: /AGENTS.md
    content: |
      - Run tests.
  - path: /README
    content: "inline readme"
  - path: /data/NOTES.md
    content: "notes"
  - path: /ref/deep/x.txt
    content: "x"
"#;
    let cfg_path = tmp.path().join("afs.yaml");
    let id = {
        let ws = setup_with(tmp.path(), "store: snaps", files).await;
        let vfs = &ws.vfs;
        assert_eq!(names(vfs, "").await, [".git", "AGENTS.md", "README", "data", "ref", "src"]);
        assert_eq!(read(vfs, "AGENTS.md").await, "- Run tests.\n");
        // Inline files win over the source and land in the owning mount.
        assert_eq!(read(vfs, "README").await, "inline readme");
        assert_eq!(names(vfs, "data").await, [".git", "NOTES.md", "table.csv"]);
        assert_eq!(names(vfs, "ref").await, [".git", "deep", "doc.txt"]);
        assert_eq!(read(vfs, "ref/deep/x.txt").await, "x");
        let x = ino(vfs, "ref/deep/x.txt").await.unwrap();
        assert_eq!(vfs.write(x, 0, b"y").await.unwrap_err(), Errno::ROFS);

        // They are copy-on-write like any other lower file.
        let agents = ino(vfs, "AGENTS.md").await.unwrap();
        vfs.write(agents, 2, b"RUN").await.unwrap();
        vfs.remove(ROOT_INO, "README", false).await.unwrap();
        ws.snapshot(None).await.unwrap().summary.id
    };

    // Edits survive a restart.
    let ws = Workspace::open(Config::load(&cfg_path).unwrap(), None, false).await.unwrap();
    assert_eq!(read(&ws.vfs, "AGENTS.md").await, "- RUN tests.\n");
    assert_eq!(ino(&ws.vfs, "README").await, Err(Errno::NOENT));
    drop(ws);

    // A snapshot keeps them as captured; inline files don't override it.
    let ws = Workspace::open(Config::load(&cfg_path).unwrap(), Some(&id), true).await.unwrap();
    assert_eq!(read(&ws.vfs, "AGENTS.md").await, "- RUN tests.\n");
    assert_eq!(ino(&ws.vfs, "README").await, Err(Errno::NOENT));
    assert_eq!(read(&ws.vfs, "data/NOTES.md").await, "notes");
    // Excluded mounts stay live, inline files included.
    assert_eq!(read(&ws.vfs, "ref/deep/x.txt").await, "x");
}

#[test]
fn inline_file_conflicts_are_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("afs.yaml");
    for (files, want) in [
        ("  - path: /data\n    content: x\n", "conflicts with mount /data"),
        ("  - path: /a\n    content: x\n  - path: /a/b\n    content: y\n", "conflicts with /a/b"),
        ("  - path: /\n    content: x\n", "not the workspace root"),
    ] {
        let cfg = format!("host:\n  state_dir: s\nmounts:\n  - path: /data\nfiles:\n{files}");
        fs::write(&path, cfg).unwrap();
        let err = format!("{:#}", Config::load(&path).unwrap_err());
        assert!(err.contains(want), "{err}");
    }
}

#[test]
fn example_config_parses() {
    let cfg = Config::load(Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/afs.example.yaml"))).unwrap();
    let paths: Vec<_> = cfg.mounts.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(paths, ["src/app", "data"]);
    assert!(cfg.snapshot_excluded("data"));
}

#[test]
fn local_sources_are_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("afs.yaml");
    fs::write(&path, "host:\n  state_dir: s\nmounts:\n  - path: /\n    source: /opt/tools\n").unwrap();
    let err = Config::load(&path).unwrap_err().to_string();
    assert!(err.contains("unsupported source"), "{err}");
}

#[tokio::test]
async fn from_snapshot_ignores_mount_stubs_but_catches_submount_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("afs.yaml");
    // Open with submounts (creates stub dirs in _root) and take a snapshot without any writes.
    let id = {
        let ws = setup(tmp.path(), "store: snaps").await;
        ws.snapshot(None).await.unwrap().summary.id
    };

    // No user writes were made: booting from the snapshot should succeed without --reset.
    {
        let ws = Workspace::open(Config::load(&cfg_path).unwrap(), Some(&id), false).await.unwrap();
        assert_eq!(read(&ws.vfs, "README").await, "base readme");
        assert_eq!(read(&ws.vfs, "data/table.csv").await, "a,b\n1,2\n");
    }

    // Reopen live and modify only a replaced submount (/data), leaving _root untouched.
    {
        let ws = Workspace::open(Config::load(&cfg_path).unwrap(), None, false).await.unwrap();
        let table = ino(&ws.vfs, "data/table.csv").await.unwrap();
        ws.vfs.write(table, 0, b"X").await.unwrap();
    }
    assert!(Workspace::open(Config::load(&cfg_path).unwrap(), Some(&id), false).await.is_err());
    let ws = Workspace::open(Config::load(&cfg_path).unwrap(), Some(&id), true).await.unwrap();
    assert_eq!(read(&ws.vfs, "data/table.csv").await, "a,b\n1,2\n");
}

#[tokio::test]
async fn symlinks_stale_inodes_and_overwrite_renames() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = setup(tmp.path(), "").await;
    let vfs = &ws.vfs;

    // Operations on symlinks never follow into the target.
    let link = vfs.symlink(ROOT_INO, "link", "README").await.unwrap();
    assert_eq!(
        vfs.setattr(link.ino, SetAttr { mode: Some(0o777), ..Default::default() }).await.unwrap_err(),
        Errno::NOTSUP
    );
    assert_eq!(
        vfs.setattr(link.ino, SetAttr { size: Some(0), ..Default::default() }).await.unwrap_err(),
        Errno::INVAL
    );
    assert_eq!(vfs.write(link.ino, 0, b"nope").await.unwrap_err(), Errno::INVAL);
    assert_eq!(vfs.read(link.ino, 0, 16).await.unwrap_err(), Errno::INVAL);
    assert_eq!(read(vfs, "README").await, "base readme");

    // Removed inodes report ESTALE.
    vfs.remove(ROOT_INO, "link", false).await.unwrap();
    assert_eq!(vfs.getattr(link.ino).await.unwrap_err(), Errno::STALE);

    // Renaming over an existing file or empty directory replaces it cleanly.
    let f = vfs.create(ROOT_INO, "new.txt", 0o644, true).await.unwrap();
    vfs.write(f.ino, 0, b"replacement").await.unwrap();
    vfs.rename(ROOT_INO, "new.txt", ROOT_INO, "README").await.unwrap();
    assert_eq!(read(vfs, "README").await, "replacement");

    vfs.mkdir(ROOT_INO, "empty_dst", 0o755).await.unwrap();
    vfs.rename(ROOT_INO, "src", ROOT_INO, "empty_dst").await.unwrap();
    assert_eq!(names(vfs, "empty_dst").await, ["lib.rs", "main.rs"]);
}
