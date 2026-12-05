use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use anyhow::{bail, Context};
use clap::{Parser, Subcommand};

use afs::blob::Store;
use afs::config::Config;
use afs::control::{self, Request, Response};
use afs::snapshot;
use afs::workspace::Workspace;

#[derive(Parser)]
#[command(name = "afs", version, about = "Overlay filesystem for agent workspaces")]
struct Cli {
    /// Workspace config file.
    #[arg(short, long, global = true, env = "AFS_CONFIG", default_value = "afs.yaml")]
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
            None => bail!("no afs daemon is running for {}", config.host.state_dir.display()),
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
                println!("{}", summary.short_id());
                Ok(())
            }
            SnapshotCmd::List => {
                let store = Store::open(&config.snapshot_store(), &config.cache_dir())?;
                for s in snapshot::list(&store).await? {
                    println!(
                        "{}  {}  {:>6} files  {:>10} bytes  {}",
                        s.short_id(),
                        format_utc(s.created_at),
                        s.files,
                        s.bytes,
                        s.label.as_deref().unwrap_or_default()
                    );
                }
                Ok(())
            }
            SnapshotCmd::Restore { id, dest } => {
                let store = Store::open(&config.snapshot_store(), &config.cache_dir())?;
                let snap = snapshot::find(&store, &id).await?;
                snapshot::restore(&store, &snap, &dest).await?;
                eprintln!("restored {} into {}", snap.summary.short_id(), dest.display());
                Ok(())
            }
        },
    }
}

async fn shutdown_signal() -> anyhow::Result<()> {
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        r = tokio::signal::ctrl_c() => r?,
        _ = sigterm.recv() => {}
    }
    Ok(())
}

fn mount_export(mp: &std::path::Path, cmd: &[String]) -> anyhow::Result<()> {
    std::fs::create_dir_all(mp).with_context(|| format!("creating {}", mp.display()))?;
    let status = Command::new(&cmd[0]).args(&cmd[1..]).status()?;
    if !status.success() {
        bail!("{} failed: {status}", cmd.join(" "));
    }
    Ok(())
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
    let mp = ws.config.mountpoint.clone();
    let listener = afs::nfs::serve(ws.vfs.clone(), &ws.config.nfs.listen).await?;
    let cmd = afs::nfs::mount_command(&ws.config.nfs.listen, &mp, ws.config.nfs.actimeo);
    tracing::info!("NFS server listening on {}", ws.config.nfs.listen);

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let mut control = tokio::spawn(control::serve(ws.clone(), shutdown_rx));
    let mut server = tokio::spawn(afs::nfs::run(listener));
    if mount {
        if let Err(e) = mount_export(&mp, &cmd) {
            let _ = shutdown_tx.send(true);
            let _ = control.await;
            server.abort();
            return Err(e);
        }
        tracing::info!("mounted at {}", mp.display());
    } else {
        tracing::info!("mount with: {}", cmd.join(" "));
    }
    let mut control_done = false;
    let res = tokio::select! {
        r = &mut server => r.map_err(anyhow::Error::from).and_then(|r| r),
        r = &mut control => {
            control_done = true;
            r.map_err(anyhow::Error::from).and_then(|r| r)
        }
        r = shutdown_signal() => r,
    };
    let _ = shutdown_tx.send(true);
    if !control_done {
        let _ = control.await;
    }
    if mount {
        match Command::new("umount").arg(&mp).status() {
            Ok(s) if s.success() => {}
            Ok(s) => tracing::warn!("umount {} failed: {s}", mp.display()),
            Err(e) => tracing::warn!("umount {} failed: {e}", mp.display()),
        }
    }
    server.abort();
    let _ = std::fs::remove_file(ws.config.control_socket());
    tracing::info!("stopped");
    res
}

/// Formats unix seconds as `YYYY-MM-DD HH:MM UTC`.
fn format_utc(secs: i64) -> String {
    chrono::DateTime::from_timestamp(secs, 0)
        .unwrap_or_default()
        .format("%Y-%m-%d %H:%M UTC")
        .to_string()
}

#[cfg(test)]
mod tests {
    #[test]
    fn format_utc() {
        assert_eq!(super::format_utc(0), "1970-01-01 00:00 UTC");
        assert_eq!(super::format_utc(1_795_913_946), "2026-11-29 00:59 UTC");
        assert_eq!(super::format_utc(951_782_400), "2000-02-29 00:00 UTC");
    }
}
