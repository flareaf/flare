//! `flare`: a Flare device in a terminal, on flare-core, for people and
//! agent hosts alike (ARCHITECTURE.md C4; docs/threesix-lineage.md ring 3).
//! Its keys are kept in `<dir>/keys`, owner-only (docs/guidelines/cells.md
//! C4); names and texts are core's, cleaned (docs/guidelines/text.md T1,
//! T2). Exit codes: 0 success, 1 a refused or failed outcome, 2 usage, 3 a
//! removed mirror (docs/guidelines/mirror.md M6).

mod agent;
mod cell;
mod commands;
mod devices;
mod dispatch;
mod engagement;
mod groups;
mod http;
mod keys;
mod link;
mod live;
mod mcp;
mod mirror;
mod out;
mod prompt;

use std::io::Read;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use flare_core::outcome::Event;
use flare_core::{Core, ExclusiveError, ExclusiveWriter};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

use crate::agent::AgentCommand;
use crate::devices::DevicesCommand;
use crate::engagement::EngagementCommand;
use crate::groups::GroupCommand;
use crate::keys::{KeyFile, KeyFileError};
use crate::out::{Out, Printer};

/// Flare in a terminal: make an account, invite, accept, send, read and
/// listen. The account's keys are kept in <dir>/keys, readable by its owner
/// only; flare refuses to start when its group or others can read it.
#[derive(Parser)]
#[command(name = "flare", version)]
struct Cli {
    /// Where the account lives: its keys (<dir>/keys) and its encrypted
    /// store. Default $FLARE_DIR, else ~/.flare.
    #[arg(long, global = true, env = "FLARE_DIR")]
    dir: Option<PathBuf>,
    /// Use the agent named by this slug, under <dir>/agents.
    #[arg(long, global = true, env = "FLARE_AGENT")]
    agent: Option<String>,
    /// The cell to sign up on, by base URL.
    #[arg(long, global = true, default_value = "https://eu1.flareaf.com")]
    url: String,
    /// Print every line as one JSON object.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Pair this machine as an agent's host.
    #[command(subcommand)]
    Agent(AgentCommand),
    /// Serve this agent to an MCP harness over stdio or authenticated HTTP.
    Mcp {
        /// Serve HTTP behind your TLS proxy instead of stdio.
        #[arg(long, requires = "public_url")]
        http: bool,
        /// HTTP listen address (default: 127.0.0.1:8740).
        #[arg(long, requires = "http")]
        listen: Option<SocketAddr>,
        /// The public HTTPS origin of the MCP server.
        #[arg(long, requires = "http")]
        public_url: Option<String>,
        /// The one directory whose files the agent may send and save to
        /// (unix, stdio only: over HTTP every path answers files_off).
        #[arg(long, conflicts_with = "http")]
        files: Option<PathBuf>,
    },
    #[command(flatten)]
    Device(DeviceCommand),
}

#[derive(Subcommand)]
enum DeviceCommand {
    /// Make this directory's account with your name and publish it; run
    /// again to retry publishing (never makes new keys).
    Create {
        #[arg(allow_hyphen_values = true)]
        name: String,
    },
    /// Make this directory a new device of an account you already have:
    /// shows a link and a QR, then asks for the code your other device shows.
    /// With --mirror the directory becomes a mirror for good: only there
    /// does `flare mirror run` start, and nothing there sends or marks read.
    Link {
        #[arg(allow_hyphen_values = true)]
        name: String,
        /// Seconds to wait for your other device to approve.
        #[arg(long, default_value_t = 300)]
        wait: u64,
        /// Link this directory as a mirror (see flare mirror run).
        #[arg(long)]
        mirror: bool,
    },
    /// Show this directory's account: none, unpublished, ready, locked or
    /// unavailable.
    Whoami,
    /// Print your invite link; --reset ends the old one first.
    Invite {
        #[arg(long)]
        reset: bool,
    },
    /// Accept an invite link, or - to read it from stdin without exposing it in argv.
    Accept { link: String },
    /// List your chats.
    Chats,
    /// Print a chat's messages (a chat id or a peer's name).
    Read {
        #[arg(allow_hyphen_values = true)]
        chat: String,
    },
    /// Send a text to a chat; returns once it is sent or has failed.
    Send {
        #[arg(allow_hyphen_values = true)]
        chat: String,
        #[arg(allow_hyphen_values = true)]
        text: String,
    },
    /// Stay online and print each message received, until --seconds pass
    /// or it is interrupted.
    Listen {
        /// Answer every received text with "echo: <text>" (except echoes).
        #[arg(long)]
        echo: bool,
        /// Stop after this many seconds.
        #[arg(long)]
        seconds: Option<u64>,
    },
    /// Make, change and leave groups.
    Group {
        #[command(subcommand)]
        command: GroupCommand,
    },
    /// List your contacts.
    Contacts,
    /// Engagements: open, accept, decline or finish one; as a sponsor,
    /// confirm or refuse your agents' requests and close their rooms.
    Engagement {
        #[command(subcommand)]
        command: EngagementCommand,
    },
    /// Your devices: list them, approve a new one with its link, remove
    /// one, and send history to a new one now.
    Devices {
        #[command(subcommand)]
        command: DevicesCommand,
    },
    /// A mirror: a device of your account, on a machine you own, holding
    /// its keys and a copy of your history; it never sends or marks read.
    Mirror {
        #[command(subcommand)]
        command: mirror::MirrorCommand,
    },
}

/// A command's failure: what to print and how to exit.
pub type Outcome = Result<(), Out>;

/// The running device a command works on.
pub struct Device {
    pub core: Core,
    pub events: mpsc::UnboundedReceiver<Event>,
    pub print: Printer,
    pub dir: PathBuf,
}

impl Device {
    /// Keeps the mailbox and the outbox moving until the command ends.
    pub fn run(&self) {
        let core = self.core.clone();
        tokio::spawn(async move { core.run().await });
    }
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => return usage(error),
    };
    let mcp_stdio = matches!(cli.command, Command::Mcp { http: false, .. });
    let print = Printer {
        json: cli.json && !mcp_stdio,
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        print.print(&Out::error("failed", "could not start"));
        return ExitCode::FAILURE;
    };
    let result = runtime.block_on(start(cli, print));
    if mcp_stdio {
        // Tokio's blocking stdin worker cannot stop a read until the peer closes stdin.
        runtime.shutdown_background();
    }
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(out) => {
            print.print(&out);
            ExitCode::from(out.exit_code())
        }
    }
}

/// Clap's answer: help and version on stdout with 0, a usage error with 2
/// (as a JSON line under `--json`).
fn usage(error: clap::Error) -> ExitCode {
    use clap::error::ErrorKind;
    let code = u8::try_from(error.exit_code()).unwrap_or(2);
    let shown = matches!(
        error.kind(),
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
    );
    if !shown && mcp::invoked() {
        Printer { json: false }.print(&Out::error("usage", "run flare mcp --help"));
    } else if !shown && std::env::args().any(|arg| arg == "--json") {
        let rendered = error.render().to_string();
        let detail = rendered.lines().next().unwrap_or_default();
        let detail = detail.strip_prefix("error: ").unwrap_or(detail);
        Printer { json: true }.print(&Out::error("usage", detail));
    } else {
        let _ = error.print();
    }
    ExitCode::from(code)
}

fn invite_argument(value: String) -> Result<Zeroizing<String>, Out> {
    const LIMIT: u64 = 8192;
    let mut link = Zeroizing::new(value);
    if link.as_str() == "-" {
        link.clear();
        let n = std::io::stdin()
            .lock()
            .take(LIMIT + 1)
            .read_to_string(&mut link)
            .map_err(|_| Out::error("invalid", "could not read an invite from stdin"))?;
        if n as u64 > LIMIT {
            return Err(Out::error("invalid", "the invite from stdin is too long"));
        }
    }
    Ok(link)
}

async fn start(cli: Cli, print: Printer) -> Outcome {
    let base = match cli.dir {
        Some(dir) => dir,
        None => match std::env::var_os("HOME") {
            Some(home) => PathBuf::from(home).join(".flare"),
            None => return Err(Out::error("usage", "no --dir, $FLARE_DIR or $HOME")),
        },
    };
    match cli.command {
        Command::Agent(AgentCommand::Pair { label, ai }) => {
            let label = agent::label(&label)?;
            let ai = agent::ai_line(ai.as_deref())?;
            let name = cli.agent.map_or_else(|| agent::slug(&label), Ok)?;
            let dir = agent::directory(&base, &name)?;
            let url = (!agent::key_file_exists(&dir)).then_some(cli.url.as_str());
            let mut device = open_device(dir, url, print).await?;
            agent::pair(&mut device, name, &label, ai).await
        }
        Command::Mcp {
            public_url: Some(public_url),
            listen,
            ..
        } => {
            http::start(
                &base,
                cli.agent.as_deref(),
                &cli.url,
                print,
                listen,
                &public_url,
            )
            .await
        }
        Command::Mcp { files, .. } => {
            mcp::start(&base, cli.agent.as_deref(), print, files.as_deref()).await
        }
        Command::Device(command) => {
            let (dir, url) = if let Some(name) = cli.agent {
                if !command.agent_inspection() {
                    return Err(Out::error(
                        "usage",
                        "with --agent, use agent pair, mcp, whoami, chats or read",
                    ));
                }
                (agent::paired_directory(&base, Some(&name))?, None)
            } else if let DeviceCommand::Mirror {
                command: mirror::MirrorCommand::Status { interval },
            } = command
            {
                return mirror::show(&base, interval, print);
            } else {
                dispatch::prepare(&command, &base)?;
                (base, Some(cli.url.as_str()))
            };
            dispatch::open_and_run(command, dir, url, print).await
        }
    }
}

async fn open_device(dir: PathBuf, url: Option<&str>, print: Printer) -> Result<Device, Out> {
    let writer = ExclusiveWriter::acquire(&dir).await.map_err(|e| match e {
        ExclusiveError::Busy => {
            Out::error("busy", format!("another flare is using {}", dir.display()))
        }
        ExclusiveError::Io => Out::error("failed", "cannot lock the device directory"),
    })?;
    let keys = KeyFile::open(&dir).map_err(|error| match error {
        KeyFileError::Exposed(path) => Out::error(
            "key_file_exposed",
            format!(
                "{} can be read by others; run chmod 600 on it if it is yours",
                path.display()
            ),
        ),
        KeyFileError::Unreadable(path) => Out::error(
            "key_file_unreadable",
            format!("cannot read {}", path.display()),
        ),
    })?;
    let settings = match url {
        Some(url) => cell::settings(&dir, url).await?,
        None => cell::paired_settings(&dir)?,
    };
    let (send, events) = mpsc::unbounded_channel();
    let core = writer.into_core(
        settings.cell,
        settings.server,
        Arc::new(keys),
        Box::new(move |event| {
            let _ = send.send(event);
        }),
    );
    let device = Device {
        core,
        events,
        print,
        dir,
    };
    Ok(device)
}

#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;
