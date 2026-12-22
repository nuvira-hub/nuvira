//! Files of the session menu, as the desktop viewer sends and downloads them
//! (`client/viewer/src/net/transfer.rs`): to the computer's Downloads folder on a
//! stream of its own (`FileChunk` header, then the data), and from the computer
//! the files asked for with `FsRequest.download`, which come on its
//! unidirectional streams with their `transfer_id`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use nuvira_proto::v1::FileChunk;
use nuvira_transport::{FramedRecv, FramedSend};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::{info, warn};

use crate::view::{View, ViewEvent};

/// Bytes per chunk, as the agent sends them.
const CHUNK: usize = 256 * 1024;
/// How often a transfer's progress goes to the app.
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

/// The downloads asked for: where each one is written here.
#[derive(Clone, Default)]
pub struct Downloads(Arc<Mutex<HashMap<u32, PathBuf>>>);

impl Downloads {
    pub fn insert(&self, id: u32, to: PathBuf) {
        self.0.lock().expect("downloads").insert(id, to);
    }

    pub fn contains(&self, id: u32) -> bool {
        self.0.lock().expect("downloads").contains_key(&id)
    }

    pub fn remove(&self, id: u32) -> Option<PathBuf> {
        self.0.lock().expect("downloads").remove(&id)
    }
}

/// Sends the file `path` to the computer's Downloads folder as `name`; the
/// computer answers with `FileReceived` (the control loop tells the app).
pub async fn upload(view: Arc<View>, conn: quinn::Connection, id: u32, path: PathBuf, name: String) {
    if let Err(e) = send(&view, &conn, id, &path, &name).await {
        warn!("{name} not sent: {e:#}");
        view.sink.send(ViewEvent::TransferDone { id, ok: false, message: format!("{e:#}") });
    }
}

async fn send(view: &View, conn: &quinn::Connection, id: u32, path: &std::path::Path, name: &str) -> Result<()> {
    let mut file = tokio::fs::File::open(path).await.with_context(|| format!("opening {}", path.display()))?;
    let size = file.metadata().await?.len();
    let mut tx = FramedSend::new(conn.open_uni().await?);
    tx.send(&FileChunk { name: name.to_string(), size, ..Default::default() }).await?;
    let (mut done, mut last) = (0u64, Instant::now());
    let mut buffer = vec![0u8; CHUNK];
    loop {
        let n = file.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        tx.send(&FileChunk { data: buffer[..n].to_vec(), ..Default::default() }).await?;
        done += n as u64;
        if last.elapsed() >= PROGRESS_EVERY {
            last = Instant::now();
            view.sink.send(ViewEvent::Transfer { id, done, total: size });
        }
    }
    if done != size {
        bail!("the file changed while it was sent ({done} bytes out of {size})");
    }
    tx.finish()?;
    view.sink.send(ViewEvent::Transfer { id, done, total: size });
    info!("{name} sent ({size} bytes)");
    Ok(())
}

/// The computer's unidirectional streams after the video one: the files asked
/// for are written where the app said; the rest (clipboard images, printed
/// documents) is not taken here. Ends only with the connection.
pub async fn accept_downloads(view: Arc<View>, conn: quinn::Connection, downloads: Downloads) -> Result<()> {
    loop {
        let rx = FramedRecv::new(conn.accept_uni().await?);
        let (view, downloads) = (view.clone(), downloads.clone());
        tokio::spawn(async move {
            let mut rx = rx;
            let Ok(Some(first)) = rx.recv::<FileChunk>().await else { return };
            if first.transfer_id == 0 {
                return;
            }
            let id = first.transfer_id;
            let Some(to) = downloads.remove(id) else { return };
            let outcome = receive(&view, first, rx, &to).await;
            let (ok, message) = match outcome {
                Ok(size) => {
                    info!("downloaded {} ({size} bytes)", to.display());
                    (true, to.display().to_string())
                }
                Err(e) => {
                    warn!("download into {} failed: {e:#}", to.display());
                    let _ = tokio::fs::remove_file(&to).await;
                    (false, format!("{e:#}"))
                }
            };
            view.sink.send(ViewEvent::TransferDone { id, ok, message });
        });
    }
}

async fn receive(view: &View, first: FileChunk, mut rx: FramedRecv, to: &std::path::Path) -> Result<u64> {
    let (id, size) = (first.transfer_id, first.size);
    if !first.error.is_empty() {
        bail!("{}", first.error);
    }
    let mut file = tokio::fs::File::create(to).await.with_context(|| format!("creating {}", to.display()))?;
    file.write_all(&first.data).await?;
    let (mut done, mut last) = (first.data.len() as u64, Instant::now());
    while let Some(chunk) = rx.recv::<FileChunk>().await? {
        done += chunk.data.len() as u64;
        if done > size {
            bail!("more data than announced");
        }
        file.write_all(&chunk.data).await?;
        if last.elapsed() >= PROGRESS_EVERY {
            last = Instant::now();
            view.sink.send(ViewEvent::Transfer { id, done, total: size });
        }
    }
    file.flush().await?;
    view.sink.send(ViewEvent::Transfer { id, done, total: size });
    if done != size {
        bail!("interrupted at {done} bytes out of {size}");
    }
    Ok(size)
}
