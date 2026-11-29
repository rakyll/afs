//! Line-delimited JSON control socket, so `afs snapshot create` can ask a
//! running daemon for a consistent snapshot instead of racing its writes.

use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

use crate::snapshot::Summary;
use crate::workspace::Workspace;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Request {
    Snapshot { label: Option<String> },
    Status,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "lowercase")]
pub enum Response {
    Snapshot { summary: Summary },
    Status { mountpoint: String, mounts: Vec<(String, String)> },
    Error { message: String },
}

pub async fn serve(ws: Arc<Workspace>) -> anyhow::Result<()> {
    let path = ws.config.control_socket();
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    loop {
        let (stream, _) = listener.accept().await?;
        let ws = ws.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(ws, stream).await {
                tracing::warn!("control connection: {e:#}");
            }
        });
    }
}

async fn handle(ws: Arc<Workspace>, stream: UnixStream) -> anyhow::Result<()> {
    let (r, mut w) = stream.into_split();
    let mut lines = BufReader::new(r).lines();
    while let Some(line) = lines.next_line().await? {
        let resp = match serde_json::from_str::<Request>(&line) {
            Ok(Request::Snapshot { label }) => match ws.snapshot(label).await {
                Ok(m) => Response::Snapshot { summary: m.summary },
                Err(e) => Response::Error { message: format!("{e:#}") },
            },
            Ok(Request::Status) => Response::Status {
                mountpoint: ws.config.mountpoint.display().to_string(),
                mounts: ws
                    .vfs
                    .mounts()
                    .map(|m| (format!("/{}", m.path), m.overlay.describe()))
                    .collect(),
            },
            Err(e) => Response::Error { message: format!("bad request: {e}") },
        };
        let mut out = serde_json::to_vec(&resp)?;
        out.push(b'\n');
        w.write_all(&out).await?;
    }
    Ok(())
}

/// Sends a request to a running daemon. Returns `None` if no daemon is listening.
pub async fn request(socket: &Path, req: &Request) -> anyhow::Result<Option<Response>> {
    let Ok(stream) = UnixStream::connect(socket).await else {
        return Ok(None);
    };
    let (r, mut w) = stream.into_split();
    let mut line = serde_json::to_vec(req)?;
    line.push(b'\n');
    w.write_all(&line).await?;
    let mut lines = BufReader::new(r).lines();
    let resp = lines
        .next_line()
        .await?
        .ok_or_else(|| anyhow::anyhow!("daemon closed the control connection"))?;
    Ok(Some(serde_json::from_str(&resp)?))
}
