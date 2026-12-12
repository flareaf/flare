//! Ports a test holds while nothing serves them (docs/guidelines/cells.md C10).
//!
//! A peer that is away, or a cell that is stopped, keeps its port: a
//! listener that closes every connection it takes before reading a byte,
//! so a request to it fails at once, as one to a port nobody listens on
//! does, and no other socket of the test binary is given the port until
//! `listen` serves it again. A socket bound and never listened on would
//! hold the port too, but macOS drops what is sent to one, and every
//! request would wait out its connect timeout.

use std::net::SocketAddr;

use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// A port held by a listener that closes every connection.
pub struct Reserved {
    addr: SocketAddr,
    stop: oneshot::Sender<()>,
    task: JoinHandle<TcpListener>,
}

impl Reserved {
    pub async fn new() -> Reserved {
        Reserved::hold(TcpListener::bind("127.0.0.1:0").await.unwrap())
    }

    /// `addr` again, once what served it let it go.
    pub async fn at(addr: SocketAddr) -> Reserved {
        Reserved::hold(TcpListener::bind(addr).await.unwrap())
    }

    fn hold(listener: TcpListener) -> Reserved {
        let addr = listener.local_addr().unwrap();
        let (stop, mut stopped) = oneshot::channel();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut stopped => return listener,
                    taken = listener.accept() => drop(taken),
                }
            }
        });
        Reserved { addr, stop, task }
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Serves the port: what was away comes back.
    pub async fn listen(self) -> TcpListener {
        let _ = self.stop.send(());
        self.task.await.unwrap()
    }
}
