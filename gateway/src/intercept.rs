//! The decrypted side of the CONNECT proxies ([`crate::claude_split`], [`crate::desktop_picker`]).
//! An intercepted tunnel's TLS ends in the CONNECT callback, which owns the client's socket. The
//! decrypted bytes go to a second Corten app over an in-memory connection, so its requests have
//! Corten's own HTTP limits, protocol switches and shutdown.
use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use corten::{App, ConnectionInfo, Middleware, http::Extensions};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};
use tokio::sync::{mpsc, watch};

/// How long an accepted CONNECT may take over its TLS handshake.
pub(crate) const HANDSHAKE: Duration = Duration::from_secs(10);
const BUFFER: usize = 64 * 1024;

/// Hands decrypted connections to the app [`serve`] runs. That app ends once every clone is gone.
#[derive(Clone)]
pub(crate) struct Tunnels {
    connections: mpsc::Sender<Tunnel>,
    _open: Arc<watch::Sender<()>>,
}

/// What [`serve`] accepts from [`Tunnels`].
pub(crate) struct Incoming {
    connections: mpsc::Receiver<Tunnel>,
    open: watch::Receiver<()>,
}

/// Resolves once its tunnel's client has left: the sender goes with the tunnel.
#[derive(Clone)]
struct Left(watch::Receiver<()>);

struct Tunnel {
    io: DuplexStream,
    left: Left,
}

pub(crate) fn channel() -> (Tunnels, Incoming) {
    let (send, receive) = mpsc::channel(16);
    let (keep, open) = watch::channel(());
    (
        Tunnels {
            connections: send,
            _open: Arc::new(keep),
        },
        Incoming {
            connections: receive,
            open,
        },
    )
}

impl Tunnels {
    /// Carries a decrypted connection until either side ends it. A client that closes its side has
    /// left: HTTP/1.1 over TLS has no use for a half-closed connection.
    pub(crate) async fn carry(&self, client: impl AsyncRead + AsyncWrite + Unpin) {
        let (near, far) = tokio::io::duplex(BUFFER);
        let (_here, left) = watch::channel(());
        if self
            .connections
            .send(Tunnel {
                io: far,
                left: Left(left),
            })
            .await
            .is_err()
        {
            return;
        }
        let (mut from_client, mut to_client) = tokio::io::split(client);
        let (mut from_app, mut to_app) = tokio::io::split(near);
        tokio::select! {
            _ = tokio::io::copy(&mut from_client, &mut to_app) => {}
            _ = async {
                let _ = tokio::io::copy(&mut from_app, &mut to_client).await;
                let _ = to_client.shutdown().await;
            } => {}
        }
    }
}

/// Serves `app` on the tunnels' decrypted connections until `stop`, the process's shutdown, or the
/// last [`Tunnels`] is gone.
pub(crate) async fn serve<M: Middleware>(
    incoming: Incoming,
    app: App<M>,
    stop: impl Future<Output = ()> + Send,
) {
    let Incoming {
        connections,
        mut open,
    } = incoming;
    let step = |tunnel: Tunnel| std::future::ready(Ok::<_, Infallible>((tunnel.io, tunnel.left)));
    tokio::select! {
        _ = corten::serve_wrapped_with(vec![Connections(connections)], step, app) => {}
        _ = stop => {}
        _ = open.changed() => {}
    }
}

/// Resolves once the client whose tunnel a request came through has left; never for a request that
/// came another way. A handler that waits on an upstream races it, so an abandoned request does not
/// go on upstream until the answer starts.
pub(crate) fn client_left(extensions: &Extensions) -> impl Future<Output = ()> + Send + use<> {
    let left = extensions
        .get::<ConnectionInfo<Left>>()
        .map(|info| info.0.clone());
    async move {
        match left {
            Some(Left(mut here)) => while here.changed().await.is_ok() {},
            None => std::future::pending().await,
        }
    }
}

struct Connections(mpsc::Receiver<Tunnel>);

impl corten::Listener for Connections {
    type Io = Tunnel;
    type Addr = &'static str;

    async fn accept(&mut self) -> (Tunnel, &'static str) {
        match self.0.recv().await {
            Some(tunnel) => (tunnel, "tunnel"),
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> io::Result<&'static str> {
        Ok("tunnel")
    }
}

impl AsyncRead for Tunnel {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl AsyncWrite for Tunnel {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}
