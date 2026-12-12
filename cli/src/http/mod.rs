//! The sponsor's OAuth MCP host (ARCHITECTURE.md §6;
//! wireframes Q25, Q32; docs/guidelines/agents.md A3–A6).

mod form;
mod oauth;
mod pages;
mod reply;
mod request;
mod serve;
mod signin;

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use flare_core::Core;
use flare_core::agents::host::{HostCursor, HostError};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, OnceCell, watch};
use url::Url;

use crate::mcp::{Host, forward_events};
use crate::out::{Out, Printer};
use crate::{Outcome, agent, open_device};

const MAX_FAMILY_CURSORS: usize = 64;

pub(super) struct State {
    pub(super) core: Core,
    pub(super) issuer: Url,
    pub(super) resource: String,
    signins: signin::SignIns,
    pub(super) print: Printer,
    origin: String,
    started: AtomicBool,
    changes: watch::Receiver<()>,
    baseline: Arc<OnceCell<HostCursor>>,
    hosts: Mutex<HashMap<String, Arc<Host>>>,
}

impl State {
    pub(super) fn origin(&self) -> &str {
        &self.origin
    }

    /// Called after a verified pairing installs an agent, or at startup for
    /// an already installed identity. Start the mailbox only once.
    pub(super) fn start_core(&self) {
        if self.started.swap(true, Ordering::Relaxed) {
            return;
        }
        let core = self.core.clone();
        let baseline = Arc::clone(&self.baseline);
        tokio::spawn(async move {
            let _ = baseline.get_or_try_init(|| core.host_cursor()).await;
            core.run().await;
        });
    }

    pub(super) fn changes(&self) -> watch::Receiver<()> {
        self.changes.clone()
    }

    async fn host(&self, family: &str) -> Result<Arc<Host>, HostError> {
        let mut hosts = self.hosts.lock().await;
        if let Some(host) = hosts.get(family) {
            return Ok(Arc::clone(host));
        }
        if hosts.len() >= MAX_FAMILY_CURSORS {
            let live = self
                .core
                .host_oauth_live_families(&self.resource)
                .await
                .map_err(|_| HostError::Unavailable)?;
            hosts.retain(|id, _| live.contains(id));
            if hosts.len() >= MAX_FAMILY_CURSORS {
                return Err(HostError::Unavailable);
            }
        }
        let baseline = self
            .baseline
            .get_or_try_init(|| self.core.host_cursor())
            .await?;
        // The family is the consumer of the receipts of its own sends.
        let host = Arc::new(Host::with_cursor(
            self.core.clone(),
            self.changes(),
            Some(*baseline),
            family.to_owned(),
        ));
        hosts.insert(family.to_owned(), Arc::clone(&host));
        Ok(host)
    }
}

pub(super) async fn start(
    base: &Path,
    name: Option<&str>,
    cell: &str,
    print: Printer,
    listen: Option<SocketAddr>,
    public_url: &str,
) -> Outcome {
    let listen = listen.unwrap_or_else(|| SocketAddr::from((Ipv4Addr::LOCALHOST, 8740)));
    let issuer = issuer(public_url, listen)?;
    let origin = issuer.origin().ascii_serialization();
    let resource = format!("{origin}/mcp");
    let listener = TcpListener::bind(listen)
        .await
        .map_err(|_| Out::error("failed", "cannot bind the MCP HTTP listener"))?;

    let (dir, cell) = if let Some(name) = name {
        let dir = agent::directory(base, name)?;
        // A configured directory stays bound to its original cell, even if
        // the command line names a different one or a previous pairing failed.
        let missing_cache = std::fs::symlink_metadata(dir.join("cell.json"))
            .is_err_and(|error| error.kind() == ErrorKind::NotFound);
        let bootstrap = missing_cache && !agent::key_file_exists(&dir);
        (dir, bootstrap.then_some(cell))
    } else {
        let dir = agent::paired_directory(base, None).map_err(|error| match error {
            Out::Error { code: "usage", .. } => Out::error(
                "usage",
                "pass --agent <slug> for a first pairing or to select an existing agent",
            ),
            other => other,
        })?;
        (dir, None)
    };
    let mut device = open_device(dir, cell, print).await?;
    let (signal, changes) = watch::channel(());
    let state = Arc::new(State {
        core: device.core,
        issuer,
        resource,
        signins: signin::SignIns::default(),
        print,
        origin,
        started: AtomicBool::new(false),
        changes,
        baseline: Arc::new(OnceCell::new()),
        hosts: Mutex::new(HashMap::new()),
    });
    agent::offered(&state.core).await?;
    if state.core.host_identity().await {
        state.start_core();
    } else if name.is_none() {
        return Err(Out::error(
            "usage",
            "pass --agent <slug> for a first pairing",
        ));
    }
    if print.json {
        print.print(&Out::Link {
            link: state.resource.clone(),
        });
    } else {
        print.progress("Agent host ready on this machine");
        print.progress(&format!("MCP endpoint {}", state.resource));
    }
    tokio::select! {
        result = serve::accept(listener, state) => result,
        () = forward_events(&mut device.events, signal) => Err(Out::error("unavailable", "agent event stream closed")),
    }
}

fn issuer(raw: &str, listen: SocketAddr) -> Result<Url, Out> {
    let invalid = || {
        Out::error(
            "usage",
            "--public-url must be a canonical HTTPS origin (HTTP only on loopback)",
        )
    };
    let parsed = Url::parse(raw).map_err(|_| invalid())?;
    match parsed.scheme() {
        "https" => {}
        "http"
            if listen.ip().is_loopback()
                && matches!(parsed.host_str(), Some("localhost" | "127.0.0.1")) => {}
        _ => return Err(invalid()),
    }
    let origin = parsed.origin().ascii_serialization();
    if raw == origin || (parsed.as_str() == raw && raw.strip_suffix('/') == Some(origin.as_str())) {
        Ok(parsed)
    } else {
        Err(invalid())
    }
}
