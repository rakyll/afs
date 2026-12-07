use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Context};
use clap::{Parser, Subcommand};

use afs::blob::Store;
use afs::config::Config;
use afs::control::{self, Request, Response};
use afs::snapshot;
use afs::workspace::Workspace;

#[cfg(target_os = "linux")]
use afs::fuse as frontend;
#[cfg(not(target_os = "linux"))]
use afs::nfs as frontend;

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
    /// Mount the workspace (runs until Ctrl-C).
    Serve {
        /// Override the configured mountpoint.
        #[arg(long)]
        mountpoint: Option<PathBuf>,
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
        Cmd::Serve { mountpoint, from_snapshot, reset } => {
            if let Some(mp) = mountpoint {
                config.mountpoint = mp;
            }
            serve(config, from_snapshot.as_deref(), reset).await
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

async fn serve(config: Config, from_snapshot: Option<&str>, reset: bool) -> anyhow::Result<()> {
    let ws = Arc::new(Workspace::open(config, from_snapshot, reset).await?);
    for m in ws.vfs.mounts() {
        tracing::info!("mount /{} <- {}", m.path, m.overlay.describe());
    }
    let mp = ws.config.mountpoint.clone();
    std::fs::create_dir_all(&mp).with_context(|| format!("creating {}", mp.display()))?;
    let mut mounted = frontend::mount(ws.vfs.clone(), &mp, &ws.config)
        .await
        .with_context(|| format!("mounting {}", mp.display()))?;
    tracing::info!("mounted at {}", mp.display());

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let mut control = tokio::spawn(control::serve(ws.clone(), shutdown_rx));
    let (mut control_done, mut unmounted) = (false, false);
    let res = tokio::select! {
        // The frontend stopped: unmounted from outside (FUSE), or it failed.
        r = mounted.wait() => {
            unmounted = true;
            r
        }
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
    if !unmounted {
        if let Err(e) = mounted.unmount().await {
            tracing::warn!("unmounting {}: {e:#}", mp.display());
        }
    }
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
