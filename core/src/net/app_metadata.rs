//! Proof of an OAuth client's metadata URL (RFC 7591 fields;
//! docs/guidelines/agents.md A5, app.md F4 and text.md T1, T3).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::time::Duration;

use reqwest::Url;
use serde::Deserialize;

use super::{CellAddr, NetError};
use crate::agent_card::AiLine;
use crate::text::{clean_name, plain_token};

const MAX_BODY: usize = 16 * 1024;
const BUDGET: Duration = Duration::from_secs(5);

/// Metadata obtained directly from its guarded document URL. Its name is
/// document-controlled display text, not a verified publisher identity.
pub struct VerifiedClient {
    client_id: String,
    name: String,
    host: String,
    origin: String,
    loopback: bool,
}

impl VerifiedClient {
    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    pub(crate) fn allowed_on(&self, cell: &CellAddr) -> bool {
        !self.loopback || local_cell(cell)
    }

    pub(crate) fn ai_line(&self) -> AiLine {
        AiLine {
            name: self.name.clone(),
            vendor: self.host.clone(),
            proven_url: Some(self.client_id.clone()),
        }
    }
}

/// A local cell has both an explicit HTTP loopback endpoint and a loopback
/// signing authority on the same port. A proxy for a remote cell isn't one.
pub fn local_cell(cell: &CellAddr) -> bool {
    let Some(authority) = loopback_authority(&cell.base) else {
        return false;
    };
    let base = authority
        .split_once(':')
        .map_or(authority, |(host, _)| host);
    let Ok(url) = Url::parse(&cell.base) else {
        return false;
    };
    let Some(port) = url.port_or_known_default() else {
        return false;
    };
    port != 0
        && url.host_str() == Some(base)
        && matches!(
            cell.base
                .strip_prefix("http://")
                .and_then(|raw| raw.strip_prefix(authority)),
            Some("" | "/")
        )
        && (cell.host == format!("localhost:{port}")
            || cell.host == format!("127.0.0.1:{port}")
            || (port == 80 && matches!(cell.host.as_str(), "localhost" | "127.0.0.1")))
}

/// Fetch a client's self-identifying document. On the host, require the
/// requested redirect as an exact registered string; on the sponsor, no
/// redirect is being used but the registered set must still be safe.
pub async fn verify(
    client_id: &str,
    redirect_uri: Option<&str>,
    allow_loopback: bool,
) -> Result<VerifiedClient, NetError> {
    tokio::time::timeout(BUDGET, async {
        let url = parse(client_id, allow_loopback, true)?;
        if let Some(redirect) = redirect_uri {
            parse(redirect, allow_loopback, false)?;
        }
        let body = fetch(&url).await?;
        from_document(client_id, &url, redirect_uri, allow_loopback, &body)
    })
    .await
    .map_err(|_| NetError::Unreachable)?
}

#[derive(Deserialize)]
struct Document {
    client_id: String,
    #[serde(default)]
    client_name: Option<String>,
    redirect_uris: Vec<String>,
}

fn from_document(
    client_id: &str,
    url: &Url,
    redirect_uri: Option<&str>,
    allow_loopback: bool,
    body: &[u8],
) -> Result<VerifiedClient, NetError> {
    let doc: Document = serde_json::from_slice(body).map_err(|_| NetError::Unexpected)?;
    if doc.client_id != client_id
        || doc.redirect_uris.is_empty()
        || doc
            .redirect_uris
            .iter()
            .any(|uri| parse(uri, allow_loopback, false).is_err())
        || redirect_uri.is_some_and(|uri| !doc.redirect_uris.iter().any(|item| item == uri))
    {
        return Err(NetError::Unexpected);
    }
    let host = url.host_str().ok_or(NetError::Unexpected)?;
    let name = clean_name(doc.client_name.as_deref().unwrap_or(host))
        .or_else(|| clean_name(host))
        .ok_or(NetError::Unexpected)?;
    Ok(VerifiedClient {
        client_id: client_id.to_owned(),
        name,
        host: host.to_owned(),
        origin: url.origin().ascii_serialization(),
        loopback: url.scheme() == "http",
    })
}

fn parse(raw: &str, allow_loopback: bool, document: bool) -> Result<Url, NetError> {
    let invalid = NetError::Unexpected;
    if raw.contains('\\') || !plain_token(raw) {
        return Err(invalid);
    }
    let (scheme, rest) = raw.split_once("://").ok_or(NetError::Unexpected)?;
    let authority = rest.split(['/', '?', '#']).next().filter(|s| !s.is_empty());
    let Some(authority) = authority.filter(|value| !value.contains('@')) else {
        return Err(invalid);
    };
    let url = Url::parse(raw).map_err(|_| NetError::Unexpected)?;
    if url.fragment().is_some() || url.port() == Some(0) || (document && url.path() == "/") {
        return Err(invalid);
    }
    match scheme {
        "http" if allow_loopback && loopback_authority(raw) == Some(authority) => Ok(url),
        "https" if url.host_str().is_some_and(public_host) => Ok(url),
        _ => Err(invalid),
    }
}

fn loopback_authority(raw: &str) -> Option<&str> {
    let authority = raw.strip_prefix("http://")?.split(['/', '?', '#']).next()?;
    let host = if let Some((host, port)) = authority.split_once(':') {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        host
    } else {
        authority
    };
    matches!(host, "localhost" | "127.0.0.1").then_some(authority)
}

fn host_ip(host: &str) -> Option<IpAddr> {
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .parse()
        .ok()
}

fn public_host(host: &str) -> bool {
    if let Some(ip) = host_ip(host) {
        return public_ip(ip);
    }
    let domain = host.trim_end_matches('.');
    domain.contains('.')
        && !domain.ends_with(".localhost")
        && !domain.ends_with(".local")
        && !domain.ends_with(".home.arpa")
        && domain != "home.arpa"
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !matches!(
            ip.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 88, 99, _]
                | [192, 168, ..]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        // Only global unicast, minus special assignments (including tunnels,
        // benchmarking and documentation). Mapped IPv4 and NAT64 aren't in it.
        IpAddr::V6(ip) => {
            matches!(ip.segments(), [0x2000..=0x3fff, ..])
                && !matches!(
                    ip.segments(),
                    [0x2001, 0..=0x01ff | 0x0db8, ..] | [0x2002, ..] | [0x3ffe..=0x3fff, ..]
                )
        }
    }
}

fn vetted(addrs: Vec<SocketAddr>) -> Result<Vec<SocketAddr>, NetError> {
    if addrs.is_empty() || addrs.iter().any(|addr| !public_ip(addr.ip())) {
        return Err(NetError::Unexpected);
    }
    Ok(addrs)
}

async fn fetch(url: &Url) -> Result<Vec<u8>, NetError> {
    let mut client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never());
    if let Some(host) = url.host_str().filter(|host| host_ip(host).is_none()) {
        let port = url.port_or_known_default().ok_or(NetError::Unexpected)?;
        let addrs = if url.scheme() == "http" {
            vec![
                SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
                SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
            ]
        } else {
            // Resolve an absolute name so the system search list can't
            // substitute a different authority. Keep the URL host for TLS.
            let name = format!("{}.", host.trim_end_matches('.'));
            let addrs = tokio::task::spawn_blocking(move || {
                (name.as_str(), port)
                    .to_socket_addrs()
                    .map(|addrs| addrs.collect())
            })
            .await
            .map_err(|_| NetError::Unreachable)?
            .map_err(|_| NetError::Unreachable)?;
            vetted(addrs)?
        };
        client = client.resolve_to_addrs(host, &addrs);
    }
    let mut reply = client
        .build()
        .map_err(|_| NetError::Unreachable)?
        .get(url.clone())
        .send()
        .await
        .map_err(|_| NetError::Unreachable)?;
    if !reply.status().is_success() || reply.content_length().is_some_and(|n| n > MAX_BODY as u64) {
        return Err(NetError::Unexpected);
    }
    let mut body = Vec::new();
    while let Some(chunk) = reply.chunk().await.map_err(|_| NetError::Unreachable)? {
        if chunk.len() > MAX_BODY - body.len() {
            return Err(NetError::Unexpected);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(test)]
mod tests;
