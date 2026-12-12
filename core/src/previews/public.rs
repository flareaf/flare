//! The real network a sender's consented preview request uses: the
//! device's own resolver, a fresh TLS connection per request with the
//! public web roots, no proxy, no resumption, HTTP/1.1 only
//! (docs/guidelines/release.md R9; docs/guidelines/envelopes.md E11).

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use super::fetch::{BoxFuture, Io, Network};

/// The device's own resolver and a fresh TLS connection per request, with
/// the public web roots, the name's own SNI and certificate check, no
/// session resumption and HTTP/1.1 only. It reads no proxy setting.
pub struct PublicNetwork;

impl Network for PublicNetwork {
    fn resolve<'a>(&'a self, host: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>> {
        let host = host.to_owned();
        Box::pin(async move {
            // A lookup abandoned by a cancel or the deadline before its job
            // starts never reaches the system resolver; one already started
            // is bounded by that resolver's own timeout, its answer unused.
            let abandoned = Abandoned::default();
            let flag = Arc::clone(&abandoned.0);
            tokio::task::spawn_blocking(move || {
                if flag.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(io::Error::other("abandoned"));
                }
                std::net::ToSocketAddrs::to_socket_addrs(&(host.as_str(), 443))
                    .map(|found| found.map(|address| address.ip()).collect())
            })
            .await
            .map_err(|_| io::Error::other("resolver stopped"))?
        })
    }

    fn connect<'a>(
        &'a self,
        address: SocketAddr,
        host: &'a str,
    ) -> BoxFuture<'a, io::Result<Box<dyn Io>>> {
        Box::pin(async move {
            let name = rustls::pki_types::ServerName::try_from(host.to_owned())
                .map_err(|_| io::Error::other("not a server name"))?;
            let tcp = tokio::net::TcpStream::connect(address).await?;
            let tls = tokio_rustls::TlsConnector::from(tls_config()?)
                .connect(name, tcp)
                .await?;
            Ok(Box::new(tls) as Box<dyn Io>)
        })
    }
}

#[allow(
    deprecated,
    reason = "ring is the provider this graph already builds for reqwest; aws-lc-rs would add a native toolchain to every target"
)]
fn tls_config() -> io::Result<Arc<rustls::ClientConfig>> {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config.resumption = rustls::client::Resumption::disabled();
    Ok(Arc::new(config))
}

/// Marks a lookup abandoned once the future waiting on it goes away.
#[derive(Default)]
struct Abandoned(Arc<std::sync::atomic::AtomicBool>);

impl Drop for Abandoned {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}
