use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use anyhow::{bail, Context};
use clap::{Parser, Subcommand};

use afs::config::Config;
use afs::control::{self, Request, Response};
use afs::snapshot::{self, Store};
use afs::workspace::Workspace;

#[derive(Parser)]
#[command(name = "afs", version, about = "Overlay filesystem for agent workspaces")]
struct Cli {
    /// Workspace config file.
    #[arg(short, long, global = true, default_value = "afs.yaml")]
    config: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Serve the workspace over NFS (runs until Ctrl-C).
    Serve {
        /// Override the configured mountpoint.
        #[arg(long)]
        mountpoint: Option<PathBuf>,
        /// Override the NFS listen address (host:port).
        #[arg(long)]
        listen: Option<String>,
        /// Also mount the export at the mountpoint (needs mount privileges).
        #[arg(long)]
        mount: bool,
        /// Boot the workspace from a snapshot instead of the configured sources.
        #[arg(long)]
        from_snapshot: Option<String>,
        /// Discard all local changes (overlay upper layers) before starting.
        #[arg(long)]
        reset: bool,
    },
    /// Manage workspace snapshots.
    Snapshot {
        #[command(subcommand)]
        cmd: SnapshotCmd,
    },
    /// Show the running daemon's mounts.
    Status,
}

#[derive(Subcommand)]
enum SnapshotCmd {
    /// Snapshot the workspace (via the running daemon if there is one).
    Create {
        #[arg(short, long)]
        message: Option<String>,
    },
    /// List snapshots in the store.
    List,
    /// Materialize a snapshot into an empty directory.
    Restore { id: String, dest: PathBuf },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("AFS_LOG").unwrap_or_else(|_| "afs=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let mut config = Config::load(&cli.config)?;

    match cli.cmd {
        Cmd::Serve { mountpoint, listen, mount, from_snapshot, reset } => {
            if let Some(mp) = mountpoint {
                config.mountpoint = mp;
            }
            if let Some(l) = listen {
                config.nfs.listen = l;
            }
            serve(config, mount, from_snapshot.as_deref(), reset).await
        }
        Cmd::Status => match control::request(&config.control_socket(), &Request::Status).await? {
            Some(Response::Status { mountpoint, mounts }) => {
                println!("mountpoint: {mountpoint}");
                for (path, desc) in mounts {
                    println!("  {path:<24} {desc}");
                }
                Ok(())
            }
            Some(other) => bail!("unexpected response: {other:?}"),
            None => bail!("no afs daemon is running for {}", config.state_dir.display()),
        },
        Cmd::Snapshot { cmd } => match cmd {
            SnapshotCmd::Create { message } => {
                let req = Request::Snapshot { label: message.clone() };
                let summary = match control::request(&config.control_socket(), &req).await? {
                    Some(Response::Snapshot { summary }) => summary,
                    Some(Response::Error { message }) => bail!(message),
                    Some(other) => bail!("unexpected response: {other:?}"),
                    // No daemon: open the workspace directly.
                    None => Workspace::open(config, None, false).await?.snapshot(message).await?.summary,
                };
                eprintln!("{} files, {} bytes", summary.files, summary.bytes);
                println!("{}", summary.id);
                Ok(())
            }
            SnapshotCmd::List => {
                let store = Store::open(&config.snapshot_store())?;
                for s in store.list().await? {
                    println!(
                        "{}  {}  {:>8} files  {:>12} bytes  {}",
                        s.id,
                        s.created_at,
                        s.files,
                        s.bytes,
                        s.label.unwrap_or_default()
                    );
                }
                Ok(())
            }
            SnapshotCmd::Restore { id, dest } => {
                let store = Store::open(&config.snapshot_store())?;
                let manifest = store.manifest(&id).await?;
                snapshot::restore(&store, &manifest, &dest, &config.cache_dir()).await?;
                eprintln!("restored {} into {}", manifest.summary.id, dest.display());
                Ok(())
            }
        },
    }
}

async fn serve(
    config: Config,
    mount: bool,
    from_snapshot: Option<&str>,
    reset: bool,
) -> anyhow::Result<()> {
    let ws = Arc::new(Workspace::open(config, from_snapshot, reset).await?);
    for m in ws.vfs.mounts() {
        tracing::info!("mount /{} <- {}", m.path, m.overlay.describe());
    }
    let control = tokio::spawn(control::serve(ws.clone()));
    let mp = ws.config.mountpoint.clone();

    let listener = afs::nfs::serve(ws.vfs.clone(), &ws.config.nfs.listen).await?;
    let cmd = afs::nfs::mount_command(&ws.config.nfs.listen, &mp, ws.config.nfs.actimeo);
    tracing::info!("NFS server listening on {}", ws.config.nfs.listen);
    let server = tokio::spawn(afs::nfs::run(listener));
    if mount {
        std::fs::create_dir_all(&mp).with_context(|| format!("creating {}", mp.display()))?;
        let status = Command::new(&cmd[0]).args(&cmd[1..]).status()?;
        if !status.success() {
            bail!("{} failed: {status}", cmd.join(" "));
        }
        tracing::info!("mounted at {}", mp.display());
    } else {
        tracing::info!("mount with: {}", cmd.join(" "));
    }
    tokio::select! {
        r = server => r??,
        r = control => r??,
        _ = tokio::signal::ctrl_c() => {}
    }
    if mount {
        let _ = Command::new("umount").arg(&mp).status();
    }
    let _ = std::fs::remove_file(ws.config.control_socket());
    tracing::info!("stopped");
    Ok(())
}
