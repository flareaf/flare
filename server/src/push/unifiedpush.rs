//! UnifiedPush (docs/guidelines/push.md P1 to P6): `POST <target>` with the
//! body `wake`, the same for every message, `TTL: 86400` and `Urgency:
//! high`. The target is a URL the client chose, so its host is resolved
//! and every address checked against an allow-list when it is registered
//! and again before every send, and the send goes to the address checked,
//! never to a second lookup. A lookup holds one of `LOOKUPS` permits for as
//! long as its thread does and is given up after 5 seconds, so a resolver
//! that never answers cannot take the blocking pool the store runs on (P6).
//! Nothing about a refused target is logged.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use reqwest::Url;
use reqwest::redirect::Policy;
use tokio::sync::Semaphore;

use super::SendError;

/// The body of every wake (P1).
pub const PAYLOAD: &str = "wake";
/// How many lookups may run at once, cell-wide.
pub const LOOKUPS: usize = 16;
/// How long a lookup may take.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
/// What a distributor keeps a wake for while the phone is away: a day.
const TTL_SECS: &str = "86400";

/// Why a target is not sent to. The answer to a client names none of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetError {
    NotHttps,
    NoHost,
    /// A port other than 443 and 1024 and up.
    Port,
    Unresolvable,
    PrivateAddress,
    /// Every lookup permit is taken: the target is not judged now.
    Busy,
}

/// Whether `ip` is a public unicast address. IPv4: not loopback, private,
/// shared (100.64/10), link-local, unspecified or in 0/8, IETF protocol
/// assignments (192.0.0/24), documentation, the 6to4 relay (192.88.99/24),
/// benchmarking (198.18/15), multicast or reserved (240/4). IPv6: an
/// IPv4-mapped address by the IPv4 rule, else `2000::/3` only, less
/// Teredo (`2001::/32`), 6to4 (`2002::/16`) and documentation
/// (`2001:db8::/32`).
pub fn public_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => public_v4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => public_v4(v4),
            None => public_v6(v6),
        },
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    let shared = a == 100 && (b & 0xc0) == 64;
    let benchmarking = a == 198 && (b & 0xfe) == 18;
    let reserved = a >= 240;
    let protocol = (a, b, c) == (192, 0, 0);
    let documentation = ip.is_documentation();
    let relay = (a, b, c) == (192, 88, 99);
    !(ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || a == 0
        || ip.is_multicast()
        || shared
        || benchmarking
        || reserved
        || protocol
        || documentation
        || relay)
}

fn public_v6(ip: Ipv6Addr) -> bool {
    let [first, second, ..] = ip.segments();
    let global = first & 0xe000 == 0x2000;
    let teredo = first == 0x2001 && second == 0;
    let documentation = first == 0x2001 && second == 0x0db8;
    global && !teredo && !documentation && first != 0x2002
}

/// The address a wake to `target` goes to: `https` (or `http` when
/// `insecure`), a host, port 443 or 1024 and up, and every address it
/// resolves to public (unless `insecure`). The first address, after all
/// of them passed. A name is resolved under one of `lookups`' permits.
pub async fn check_target(
    target: &str,
    insecure: bool,
    lookups: &Arc<Semaphore>,
) -> Result<SocketAddr, TargetError> {
    let url = Url::parse(target).map_err(|_| TargetError::NotHttps)?;
    match url.scheme() {
        "https" => {}
        "http" if insecure => {}
        _ => return Err(TargetError::NotHttps),
    }
    let host = url.host_str().filter(|host| !host.is_empty());
    let host = host.ok_or(TargetError::NoHost)?;
    let port = url.port_or_known_default().ok_or(TargetError::NoHost)?;
    if port != 443 && port < 1024 {
        return Err(TargetError::Port);
    }
    let addresses: Vec<SocketAddr> = match literal(host) {
        Some(ip) => vec![SocketAddr::new(ip, port)],
        None => lookup(host, port, lookups).await?,
    };
    let first = addresses
        .first()
        .copied()
        .ok_or(TargetError::Unresolvable)?;
    if !insecure && !addresses.iter().all(|address| public_address(address.ip())) {
        return Err(TargetError::PrivateAddress);
    }
    Ok(first)
}

/// Resolves `host` on a blocking thread that holds a permit until it ends,
/// whether or not anyone still waits for it.
async fn lookup(
    host: &str,
    port: u16,
    lookups: &Arc<Semaphore>,
) -> Result<Vec<SocketAddr>, TargetError> {
    let permit = Arc::clone(lookups)
        .try_acquire_owned()
        .map_err(|_| TargetError::Busy)?;
    let host = host.to_owned();
    let resolve = tokio::task::spawn_blocking(move || {
        let found = (host.as_str(), port).to_socket_addrs();
        drop(permit);
        found.map(Iterator::collect)
    });
    match tokio::time::timeout(LOOKUP_TIMEOUT, resolve).await {
        Ok(Ok(Ok(addresses))) => Ok(addresses),
        _ => Err(TargetError::Unresolvable),
    }
}

/// The address a URL's host names itself, `[..]` taken off an IPv6 one.
fn literal(host: &str) -> Option<IpAddr> {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    bare.parse().ok()
}

/// Checks `target` again and sends to the address checked. A refused
/// target, or one not judged for want of a permit, is `Refused(0)`, and
/// nothing is sent.
pub(super) async fn send(
    target: &str,
    insecure: bool,
    lookups: &Arc<Semaphore>,
) -> Result<(), SendError> {
    let address = check_target(target, insecure, lookups)
        .await
        .map_err(|_| SendError::Refused(0))?;
    send_to(address, target).await
}

/// `POST target` with the body `wake`, its host pinned to `address`. The
/// one client not `AppState.http`: a pinned name is set on the builder.
/// Dead: 400, 404 or 410, answers about the target, which the distributor
/// chose. A redirect is refused, never followed.
pub async fn send_to(address: SocketAddr, target: &str) -> Result<(), SendError> {
    let url = Url::parse(target).map_err(|_| SendError::Refused(0))?;
    let mut client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(10))
        .no_proxy()
        .redirect(Policy::none())
        .user_agent("flare-server");
    if let Some(name) = url.host_str()
        && literal(name).is_none()
    {
        // `resolve` ignores the address's port and keeps the URL's.
        client = client.resolve(name, address);
    }
    let client = client.build().map_err(|_| SendError::Refused(0))?;
    // The error's text holds the URL, the target: dropped.
    let answer = client
        .post(url)
        .header("ttl", TTL_SECS)
        .header("urgency", "high")
        .body(PAYLOAD)
        .send()
        .await
        .map_err(|_| SendError::Refused(0))?;
    match answer.status().as_u16() {
        200..=299 => Ok(()),
        400 | 404 | 410 => Err(SendError::Dead),
        status => Err(SendError::Refused(status)),
    }
}
