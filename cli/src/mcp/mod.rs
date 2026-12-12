//! `flare mcp`: the agent's MCP server over stdio. The process boundary is
//! the authorisation; tool descriptions are compiled in; host files stay
//! inside the operator's `--files` root (ARCHITECTURE.md §6;
//! docs/guidelines/app.md F4; docs/guidelines/agents.md A11).

mod attachment_text;
mod attachments;
mod describe;
mod describe_engagement;
mod document;
mod files;
mod host;
mod line;
mod request;
mod result;
mod rpc;
mod text_slot;
mod tools;
mod tools_engagement;
mod wrap;

pub(crate) use files::FilesRoot;
pub(crate) use host::{Advance, Host, Seen};
pub(crate) use request::{PROTOCOL_VERSION, Request, scope_name};

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use flare_core::outcome::Event;
use tokio::io::BufReader;
use tokio::sync::watch;

use crate::out::{Out, Printer};
use crate::{Device, Outcome, agent, open_device};

pub async fn start(
    base: &Path,
    name: Option<&str>,
    print: Printer,
    files: Option<&Path>,
) -> Outcome {
    let dir = agent::paired_directory(base, name)?;
    let files = files
        .map(|files| FilesRoot::open(files, base).map(Arc::new))
        .transpose()?;
    let mut device = open_device(dir, None, print)
        .await
        .map_err(private_startup_error)?;
    serve(&mut device, files).await
}

async fn serve(device: &mut Device, files: Option<Arc<FilesRoot>>) -> Outcome {
    if !device.core.host_identity().await {
        return Err(Out::error("not_an_agent", "run flare agent pair first"));
    }
    agent::offered(&device.core).await?;
    let (signal, changes) = watch::channel(());
    // Take the process's baseline before the mailbox can deliver anything.
    let host = Host::new(device.core.clone(), changes)
        .await
        .with_files(files);
    device.run();
    let commands = rpc::serve(
        BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
        host,
    );
    let events = forward_events(&mut device.events, signal);
    tokio::select! {
        result = commands => result.map_err(|_| Out::error("stdio", "MCP transport closed with an error")),
        () = events => Err(Out::error("unavailable", "agent event stream closed")),
    }
}

pub(crate) async fn forward_events(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<Event>,
    signal: watch::Sender<()>,
) {
    while let Some(event) = events.recv().await {
        if matches!(
            event,
            Event::MessagesChanged { .. }
                | Event::Connection(_)
                | Event::ChatsChanged
                | Event::MembersChanged { .. }
                | Event::AgentsChanged
                | Event::NeedsYouChanged
        ) {
            signal.send_replace(());
        }
    }
}

fn private_startup_error(out: Out) -> Out {
    // Other CLI modes include filesystem paths in these errors; MCP only
    // prints a closed outcome and a fixed recovery instruction.
    match out {
        Out::Error { code: "busy", .. } => Out::error("busy", "another flare is using this agent"),
        Out::Error {
            code: "key_file_exposed",
            ..
        } => Out::error("key_file_exposed", "make the agent key file owner-only"),
        Out::Error {
            code: "key_file_unreadable",
            ..
        } => Out::error("key_file_unreadable", "cannot read the agent key file"),
        Out::Error { code: "failed", .. } => {
            Out::error("failed", "cannot open the agent directory")
        }
        other => other,
    }
}

// Used only when clap rejected the invocation, before it could select the
// print mode. A flag's value named `mcp` is not a subcommand.
pub fn invoked() -> bool {
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--dir" | "--url" | "--agent") => {
                let _ = args.next();
            }
            Some(flag) if flag.starts_with('-') => {}
            Some(command) => return command == "mcp",
            None => return false,
        }
    }
    false
}

fn log(method: &'static str, tool: Option<&'static str>, outcome: &'static str, start: Instant) {
    let _ = writeln!(
        std::io::stderr().lock(),
        "mcp method={method} tool={} outcome={outcome} ms={}",
        tool.unwrap_or("-"),
        start.elapsed().as_millis()
    );
}
