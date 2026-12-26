//! The update channel's HTTP response (it can be plain HTTP: anyone on the path can
//! answer), arriving in pieces. The first byte is the size of the pieces. Never more
//! than the limit in memory.
#![no_main]

use std::pin::Pin;
use std::task::Poll;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use libfuzzer_sys::fuzz_target;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

include!(concat!(env!("OUT_DIR"), "/update_http.rs"));

/// What the server sends, and the size of its pieces.
struct Server<'a>(&'a [u8], usize);

type Cx<'a> = std::task::Context<'a>;

impl AsyncRead for Server<'_> {
    fn poll_read(mut self: Pin<&mut Self>, _: &mut Cx, buf: &mut ReadBuf) -> Poll<std::io::Result<()>> {
        let n = self.1.min(self.0.len()).min(buf.remaining());
        buf.put_slice(&self.0[..n]);
        self.0 = &self.0[n..];
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Server<'_> {
    fn poll_write(self: Pin<&mut Self>, _: &mut Cx, data: &[u8]) -> Poll<std::io::Result<usize>> {
        Poll::Ready(Ok(data.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Cx) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Cx) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&piece, data)) = data.split_first() else { return };
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let run = |data: &[u8]| {
        let server = Server(data, usize::from(piece).max(1));
        let got = runtime.block_on(exchange(server, "GET / HTTP/1.1\r\n\r\n", "u", 100, None));
        if let Ok(Some(body)) = got {
            assert!(body.len() <= 100);
        }
    };
    run(data);
    run(&[b"HTTP/1.1 200 OK\r\n", data].concat());
});
