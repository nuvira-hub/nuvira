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

/// The file of a download, removed unless the download got to its end: also when
/// its task is cut short with the session.
struct Partial(Option<PathBuf>);

impl Partial {
    fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Sends the file `path` to the computer's Downloads folder as `name`; the
/// computer answers with `FileReceived` (the control loop tells the app).
pub async fn upload(view: Arc<View>, conn: quinn::Connection, id: u32, path: PathBuf, name: String) {
    if let Err(e) = send(&view, &conn, id, &path, &name).await {
        warn!("{name} not sent: {e:#}");
        view.emit(ViewEvent::TransferDone { id, ok: false, message: format!("{e:#}") });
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
            view.emit(ViewEvent::Transfer { id, done, total: size });
        }
    }
    if done != size {
        bail!("the file changed while it was sent ({done} bytes out of {size})");
    }
    tx.finish()?;
    view.emit(ViewEvent::Transfer { id, done, total: size });
    info!("{name} sent ({size} bytes)");
    Ok(())
}

/// The computer's unidirectional streams after the video one: the files asked
/// for are written where the app said; the rest (clipboard images, printed
/// documents) is not taken here. Ends only with the connection.
pub async fn accept_downloads(view: Arc<View>, conn: quinn::Connection, downloads: Downloads) -> Result<()> {
    loop {
        let rx = FramedRecv::new(conn.accept_uni().await?);
        let (owner, downloads) = (view.clone(), downloads.clone());
        view.spawn_transfer(async move {
            let view = owner;
            let mut rx = rx;
            let Ok(Some(first)) = rx.recv::<FileChunk>().await else { return };
            if first.transfer_id == 0 {
                return;
            }
            let id = first.transfer_id;
            let Some(to) = downloads.remove(id) else { return };
            let partial = Partial(Some(to.clone()));
            let outcome = receive(&view, first, rx, &to).await;
            let (ok, message) = match outcome {
                Ok(size) => {
                    partial.keep();
                    info!("downloaded {} ({size} bytes)", to.display());
                    (true, to.display().to_string())
                }
                Err(e) => {
                    warn!("download into {} failed: {e:#}", to.display());
                    drop(partial);
                    (false, format!("{e:#}"))
                }
            };
            view.emit(ViewEvent::TransferDone { id, ok, message });
        });
    }
}

async fn receive(view: &View, first: FileChunk, mut rx: FramedRecv, to: &std::path::Path) -> Result<u64> {
    let (id, size) = (first.transfer_id, first.size);
    if !first.error.is_empty() {
        bail!("{}", first.error);
    }
    // Not tokio's create: a task cut short there would leave the file made after `Partial` is gone.
    let file = std::fs::File::create(to).with_context(|| format!("creating {}", to.display()))?;
    let mut file = tokio::fs::File::from_std(file);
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
            view.emit(ViewEvent::Transfer { id, done, total: size });
        }
    }
    file.flush().await?;
    view.emit(ViewEvent::Transfer { id, done, total: size });
    if done != size {
        bail!("interrupted at {done} bytes out of {size}");
    }
    Ok(size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::Sink;

    /// The computer sends two files, one whole and one it stops in the middle of: the
    /// first stays, the second goes away with the session.
    #[tokio::test]
    async fn a_download_cut_short_leaves_no_file() {
        let (server, print) = nuvira_transport::server_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.local_addr().unwrap();
        let accept = tokio::spawn(async move { server.accept().await.unwrap().await.unwrap() });
        let conn = nuvira_transport::connect(addr, Some(print)).await.unwrap();
        let computer = accept.await.unwrap();

        let dir = std::env::temp_dir().join(format!("nuvira-mobile-transfer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (whole, cut) = (dir.join("whole"), dir.join("cut"));
        let downloads = Downloads::default();
        downloads.insert(1, whole.clone());
        downloads.insert(2, cut.clone());
        let (view, _channels) = View::new(Sink::none());
        let streams = tokio::spawn(accept_downloads(view.clone(), conn.clone(), downloads.clone()));

        let chunk = |id: u32, size: u64| FileChunk { transfer_id: id, size, data: b"half".to_vec(), ..Default::default() };
        let mut tx = FramedSend::new(computer.open_uni().await.unwrap());
        tx.send(&chunk(1, 4)).await.unwrap();
        tx.finish().unwrap();
        let mut tx = FramedSend::new(computer.open_uni().await.unwrap());
        tx.send(&chunk(2, 8)).await.unwrap();
        // The second one written so far, then nothing more comes.
        tokio::time::timeout(Duration::from_secs(10), async {
            while !cut.exists() || std::fs::read(&whole).unwrap_or_default() != b"half" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // The whole one is over, not only written.
            while Arc::strong_count(&view) > 3 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        streams.abort();
        let _ = streams.await;
        view.end_transfers().await;
        assert!(!cut.exists());
        assert_eq!(std::fs::read(&whole).unwrap(), b"half");
        assert_eq!(Arc::strong_count(&view), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
