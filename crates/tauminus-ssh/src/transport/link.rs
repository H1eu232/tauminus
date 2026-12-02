// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use tauminus_app::ports::BoxFuture;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::watch;
use tokio::time::Instant;

use super::BoxedIo;

/// Every hop stops on revocation. Only reads from the destination count
/// as link activity, even when a jump host carries the destination's SSH.
pub(crate) struct LinkState {
    received: Arc<Mutex<Instant>>,
    pub(crate) closed: Arc<watch::Sender<bool>>,
}

impl LinkState {
    pub(crate) fn new() -> Self {
        Self {
            received: Arc::new(Mutex::new(Instant::now())),
            closed: Arc::new(watch::Sender::new(false)),
        }
    }

    pub(crate) fn pending(&self) -> PendingLink<'_> {
        PendingLink(Some(self))
    }

    pub(crate) fn wrap(&self, io: BoxedIo, destination: bool) -> BoxedIo {
        Box::new(LinkIo {
            io,
            received: destination.then(|| Arc::clone(&self.received)),
            read_stop: Stop::watch(self.closed.subscribe()),
            write_stop: Stop::watch(self.closed.subscribe()),
        })
    }

    pub(crate) fn idle_for(&self) -> Duration {
        self.received
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .elapsed()
    }

    pub(crate) fn close(&self) {
        self.closed.send_replace(true);
    }
}

/// A dropped authentication future revokes its partial connection chain.
pub(crate) struct PendingLink<'a>(Option<&'a LinkState>);

impl PendingLink<'_> {
    pub(crate) fn established(mut self) {
        self.0 = None;
    }
}

impl Drop for PendingLink<'_> {
    fn drop(&mut self) {
        if let Some(link) = self.0 {
            link.close();
        }
    }
}

struct Stop {
    waiting: BoxFuture<'static, ()>,
    stopped: bool,
}

impl Stop {
    fn watch(mut closed: watch::Receiver<bool>) -> Self {
        Self {
            waiting: Box::pin(async move {
                let _ = closed.wait_for(|closed| *closed).await;
            }),
            stopped: false,
        }
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> bool {
        self.stopped = self.stopped || self.waiting.as_mut().poll(cx).is_ready();
        self.stopped
    }
}

struct LinkIo {
    io: BoxedIo,
    received: Option<Arc<Mutex<Instant>>>,
    read_stop: Stop,
    write_stop: Stop,
}

impl AsyncRead for LinkIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.read_stop.poll(cx) {
            return Poll::Ready(Ok(()));
        }
        let before = buffer.filled().len();
        let result = Pin::new(&mut self.io).poll_read(cx, buffer);
        if buffer.filled().len() > before
            && let Some(received) = &self.received
        {
            *received.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
        }
        result
    }
}

impl AsyncWrite for LinkIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.write_stop.poll(cx) {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        Pin::new(&mut self.io).poll_write(cx, bytes)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        if self.write_stop.poll(cx) {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        Pin::new(&mut self.io).poll_write_vectored(cx, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.write_stop.poll(cx) {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.write_stop.poll(cx) {
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
    use tokio::time::timeout;

    use super::*;

    #[tokio::test]
    async fn only_bytes_from_the_selected_hop_update_activity() {
        let state = LinkState::new();
        let old = Instant::now() - Duration::from_secs(30);
        *state.received.lock().unwrap() = old;
        let (outer, mut outer_peer) = duplex(32);
        let (inner, mut inner_peer) = duplex(32);
        let mut outer = state.wrap(Box::new(outer), false);
        let mut inner = state.wrap(Box::new(inner), true);

        outer_peer.write_all(b"a").await.unwrap();
        assert_eq!(outer.read_u8().await.unwrap(), b'a');
        assert_eq!(*state.received.lock().unwrap(), old);
        inner_peer.write_all(b"b").await.unwrap();
        assert_eq!(inner.read_u8().await.unwrap(), b'b');
        assert!(state.idle_for() < Duration::from_secs(30));
    }

    #[tokio::test]
    async fn closing_wakes_a_pending_read_and_cuts_both_hops() {
        let state = LinkState::new();
        let (outer, _outer_peer) = duplex(32);
        let (inner, _inner_peer) = duplex(32);
        let mut outer = state.wrap(Box::new(outer), false);
        let mut inner = state.wrap(Box::new(inner), true);
        let reader = tokio::spawn(async move { inner.read(&mut [0]).await });
        tokio::task::yield_now().await;
        state.close();
        assert_eq!(
            timeout(Duration::from_secs(1), reader)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            0
        );
        assert_eq!(
            outer.write_all(b"a").await.unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }
}
