use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use anyhow::{bail, Context};
use clap::{Parser, Subcommand};

use afs::config::Config;
use afs::control::{self, Request, Response};
use afs::blob::Store;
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

/// Formats unix seconds as `YYYY-MM-DD HH:MM UTC`.
fn format_utc(secs: i64) -> String {
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02} UTC", rem / 3600, rem % 3600 / 60)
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
