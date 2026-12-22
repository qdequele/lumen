//! Server lifecycle: serving with a bounded graceful shutdown.

use axum::serve::{Listener, ListenerExt};
use axum::Router;
use std::future::{Future, IntoFuture};
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpListener;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};
use tokio_util::task::TaskTracker;

/// How long [`serve`] waits, past the drain deadline, for the connections it
/// closed to end their requests.
pub const CUT_TIMEOUT: Duration = Duration::from_secs(1);

/// Wrap the accept loop so every accepted client socket gets `TCP_NODELAY`.
///
/// axum does not set it, and the kernel default is Nagle ON: without this,
/// each small SSE frame the gateway writes can sit in the send buffer waiting
/// for the previous packet's delayed ACK (~40-200 ms per frame on a real
/// network). A streaming completion is hundreds of small frames, so Nagle
/// multiplies total streaming time severalfold - the direct-to-provider
/// baseline (and every hosted gateway) disables it. The upstream leg already
/// has `TCP_NODELAY` via reqwest's default. Failure to set the flag is logged
/// and ignored: a slow socket beats a dropped connection.
fn with_nodelay(
    listener: TcpListener,
) -> impl Listener<Io = tokio::net::TcpStream, Addr = std::net::SocketAddr> {
    listener.tap_io(|stream| {
        if let Err(err) = stream.set_nodelay(true) {
            tracing::debug!(error = %err, "failed to set TCP_NODELAY on accepted connection");
        }
    })
}

/// A listener whose connections all end when `cut` is cancelled.
struct CuttableListener<L> {
    inner: L,
    cut: CancellationToken,
}

impl<L: Listener> Listener for CuttableListener<L> {
    type Io = CuttableIo<L::Io>;
    type Addr = L::Addr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (io, addr) = self.inner.accept().await;
        // A token of its own: polling one takes its locks, on every read and
        // write, and connections must not contend for them.
        let cut = Box::pin(self.cut.child_token().cancelled_owned());
        (CuttableIo { io, cut }, addr)
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

/// A client connection that reads and writes as closed once it is cut. The
/// HTTP layer then drops its requests exactly as when a client leaves: the
/// upstream calls are cancelled and the accounting is settled.
struct CuttableIo<T> {
    io: T,
    cut: Pin<Box<WaitForCancellationFutureOwned>>,
}

impl<T> CuttableIo<T> {
    /// `Err` once the connection is cut; else the task is woken when it is.
    fn check(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        match self.cut.as_mut().poll(cx) {
            Poll::Ready(()) => Err(io::ErrorKind::ConnectionAborted.into()),
            Poll::Pending => Ok(()),
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for CuttableIo<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.check(cx)?;
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for CuttableIo<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.check(cx)?;
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.check(cx)?;
        Pin::new(&mut self.io).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.check(cx)?;
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// Wait, for at most `timeout`, until every open accounting record is closed:
/// the requests [`serve`] just cut, and the background token recounts of
/// requests already answered (ADR 030). Returns whether they all were. The
/// final budget flush comes after.
pub async fn settle_open_accounting(open: &TaskTracker, timeout: Duration) -> bool {
    open.close();
    let settled = tokio::time::timeout(timeout, open.wait()).await.is_ok();
    if !settled {
        tracing::warn!(
            open = open.len(),
            "requests still open after the shutdown wait; their usage may not be recorded"
        );
    }
    settled
}

/// Serve `app` on `listener` until `shutdown` resolves, then drain in-flight
/// requests for at most `drain_timeout` before forcing exit.
///
/// When `shutdown` fires the server stops accepting new connections and waits
/// for in-flight requests to finish. If draining exceeds `drain_timeout`, the
/// connections still open are closed, which ends their requests as if the
/// clients had left (ADR 030), and the function returns shortly after rather
/// than hanging forever.
pub async fn serve<F>(
    listener: TcpListener,
    app: Router,
    drain_timeout: Duration,
    shutdown: F,
) -> std::io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let token = CancellationToken::new();

    // Translate the external shutdown future into a cancellation.
    let signal_token = token.clone();
    tokio::spawn(async move {
        shutdown.await;
        signal_token.cancel();
    });

    let graceful_token = token.clone();
    let cut = CancellationToken::new();
    let listener = CuttableListener {
        inner: with_nodelay(listener),
        cut: cut.clone(),
    };
    let server = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            graceful_token.cancelled().await;
        })
        .into_future();
    tokio::pin!(server);

    // Hard deadline: `drain_timeout` after shutdown begins, give up draining.
    let hard_deadline = async move {
        token.cancelled().await;
        tokio::time::sleep(drain_timeout).await;
    };

    tokio::select! {
        result = &mut server => result,
        () = hard_deadline => {
            tracing::warn!(
                timeout_secs = drain_timeout.as_secs(),
                "graceful shutdown exceeded drain timeout; closing the open connections"
            );
            cut.cancel();
            tokio::time::timeout(CUT_TIMEOUT, server).await.unwrap_or(Ok(()))
        }
    }
}

/// Resolve when the process receives SIGINT (Ctrl-C) or SIGTERM.
///
/// If a signal handler cannot be installed, that branch simply never fires
/// (we never panic here) - the other signal still works.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }

    tracing::info!("shutdown signal received; draining");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every connection accepted through the serving path must have
    /// `TCP_NODELAY` set, or Nagle stalls each small SSE frame behind the
    /// previous packet's delayed ACK and streaming latency blows up.
    #[tokio::test]
    async fn accepted_connections_have_nodelay_set() {
        let raw = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = raw.local_addr().expect("local addr");
        let mut listener = with_nodelay(raw);

        let client =
            tokio::spawn(
                async move { tokio::net::TcpStream::connect(addr).await.expect("connect") },
            );
        let (accepted, _peer) = listener.accept().await;
        assert!(
            accepted.nodelay().expect("read TCP_NODELAY"),
            "accepted socket must have TCP_NODELAY enabled"
        );
        drop(client);
    }

    /// The final flush waits for the records still open (a background token
    /// recount), but never longer than it is told to.
    #[tokio::test]
    async fn shutdown_waits_for_open_accounting_within_its_bound() {
        let open = TaskTracker::new();
        let recount = open.token();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            drop(recount);
        });
        assert!(settle_open_accounting(&open, Duration::from_secs(5)).await);

        let _stuck = open.token();
        assert!(!settle_open_accounting(&open, Duration::from_millis(30)).await);
    }

    /// Every connection ends when the server cuts them: one that waits for
    /// bytes is woken, and one accepted later is closed from the start.
    #[tokio::test]
    async fn a_cut_ends_every_connection() {
        use tokio::io::AsyncReadExt;
        let raw = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = raw.local_addr().expect("local addr");
        let cut = CancellationToken::new();
        let mut listener = CuttableListener {
            inner: with_nodelay(raw),
            cut: cut.clone(),
        };
        let connect = || tokio::net::TcpStream::connect(addr);
        let (_first, _second) = (connect().await.unwrap(), connect().await.unwrap());
        let (mut open, _) = listener.accept().await;
        let waiting = tokio::spawn(async move { open.read_u8().await });
        tokio::task::yield_now().await;
        cut.cancel();
        let (mut late, _) = listener.accept().await;
        for read in [waiting.await.unwrap(), late.read_u8().await] {
            assert_eq!(read.unwrap_err().kind(), io::ErrorKind::ConnectionAborted);
        }
    }
}
