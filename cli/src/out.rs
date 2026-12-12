//! What the CLI prints: one fact per line, as a JSON object with `--json`
//! or as plain text without (ARCHITECTURE.md C4). Names and texts are
//! printed as core cleaned them (docs/guidelines/text.md T1, T2): no control
//! character other than a line feed or a tab reaches the terminal, and
//! nothing a person wrote is ever run (T3).

use std::io::Write;

use flare_core::engagement::{EngagementPreview, PendingEngagement};
use flare_core::outcome::{
    AccountState, Approval, ChatKind, ChatSummary, Message, MessageState, SystemLine,
};
use serde::Serialize;

mod devices;
mod engagement;
mod link;
mod mirror;
mod system;
pub use devices::DevicesLine;
pub use engagement::EngagementLine;
pub use link::LinkLine;
pub use mirror::MirrorLine;
use system::system_text;

/// One line of output; `--json` prints it as tagged here.
#[derive(Debug, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Out {
    Account {
        state: &'static str,
        name: Option<String>,
        server: Option<String>,
    },
    Link {
        link: String,
    },
    Chat {
        id: String,
        kind: &'static str,
        name: Option<String>,
        unread: u32,
        last: Option<String>,
    },
    Group {
        id: String,
        name: Option<String>,
        people: u32,
        agents: u32,
    },
    GroupChange {
        group: String,
        status: &'static str,
    },
    Member {
        group: String,
        id: String,
        name: Option<String>,
        kind: &'static str,
        admin: bool,
        me: bool,
    },
    Contact {
        id: String,
        name: Option<String>,
        reachable: bool,
        blocked: bool,
    },
    Message {
        chat: String,
        id: String,
        mine: bool,
        text: String,
        state: &'static str,
    },
    Received {
        chat: String,
        from: Option<String>,
        text: String,
    },
    System {
        chat: String,
        line: Box<SystemLine>,
    },
    Sent {
        chat: String,
        id: String,
    },
    Agent {
        name: String,
        dir: String,
    },
    PairingCode {
        code: String,
        expires_at: String,
    },
    CheckWords {
        words: [String; 3],
    },
    Approved {
        #[serde(flatten)]
        approval: Box<Approval>,
    },
    Joined {
        chat: String,
        #[serde(skip)]
        name: String,
    },
    Mismatch,
    Refused,
    Expired,
    /// What an engagement link offers (E8): the sponsor's words, as text.
    EngagementPreview {
        #[serde(flatten)]
        preview: Box<EngagementPreview>,
    },
    /// An agent's request waiting for its sponsor (A9).
    EngagementRequest {
        #[serde(flatten)]
        request: Box<PendingEngagement>,
    },
    Engagement(Box<EngagementLine>),
    /// A step of linking this directory as a new device (K8).
    Linking(Box<LinkLine>),
    /// A step of `flare devices` (M3, M7).
    Devices(Box<DevicesLine>),
    /// A step of `flare mirror` (M3).
    Mirror(Box<MirrorLine>),
    /// The room a sponsor confirmed, and the link to hand to the person.
    EngagementLink {
        chat: String,
        link: String,
    },
    EngagementStatus {
        id: Option<String>,
        status: &'static str,
    },
    Error {
        code: &'static str,
        detail: String,
    },
}

impl Out {
    pub fn account(state: &AccountState) -> Out {
        let (state, name, server) = match state {
            AccountState::None => ("none", None, None),
            AccountState::Locked => ("locked", None, None),
            AccountState::Unavailable => ("unavailable", None, None),
            AccountState::Unpublished { name, server } => {
                ("unpublished", Some(name.clone()), Some(server.clone()))
            }
            AccountState::Ready { me } => ("ready", Some(me.name.clone()), Some(me.server.clone())),
            AccountState::DeviceAccessLost { me } => (
                "device_access_lost",
                Some(me.name.clone()),
                Some(me.server.clone()),
            ),
        };
        Out::Account {
            state,
            name,
            server,
        }
    }

    pub fn chat(chat: &ChatSummary) -> Out {
        Out::Chat {
            id: chat.id.clone(),
            kind: match chat.kind {
                ChatKind::Person => "person",
                ChatKind::Group => "group",
                ChatKind::Agent => "agent",
            },
            name: chat_name(chat),
            unread: chat.unread,
            last: chat.last.as_ref().map(|last| last.text.clone()),
        }
    }

    pub fn group(chat: ChatSummary) -> Out {
        Out::Group {
            id: chat.id,
            name: chat.name,
            people: chat.people,
            agents: chat.agents,
        }
    }

    pub fn timeline(chat: &str, message: &Message) -> Out {
        if let Some(line) = &message.system {
            return Self::system(chat, line);
        }
        Out::Message {
            chat: chat.to_owned(),
            id: message.id.clone(),
            mine: message.mine,
            text: message.text.clone(),
            state: state_name(message.state),
        }
    }

    pub fn system(chat: &str, line: &SystemLine) -> Out {
        Out::System {
            chat: chat.to_owned(),
            line: Box::new(line.clone()),
        }
    }

    pub fn error(code: &'static str, detail: impl Into<String>) -> Out {
        Out::Error {
            code,
            detail: detail.into(),
        }
    }

    fn plain(&self) -> String {
        match self {
            Out::Account {
                state: "device_access_lost",
                name: Some(name),
                server: Some(server),
            } => format!("device access lost: {name} on {server}"),
            Out::Account {
                state,
                name: Some(name),
                server: Some(server),
            } => format!("{state}: {name} on {server}"),
            Out::Account { state, .. } => (*state).to_owned(),
            Out::Link { link } => link.clone(),
            Out::Chat {
                id,
                name,
                unread,
                last,
                ..
            } => format!(
                "{id}\t{}\t{unread} unread\t{}",
                name.as_deref().unwrap_or("(no name)"),
                last.as_deref().unwrap_or("")
            ),
            Out::Group {
                id, name, people, ..
            } => format!("{id}\t{}\t{people} people", shown_name(name)),
            Out::GroupChange { group, status } => format!("{group}\t{status}"),
            Out::Member {
                id,
                name,
                kind,
                admin,
                ..
            } => {
                let role = if *admin { " admin" } else { "" };
                format!("{id}\t{}\t{kind}{role}", shown_name(name))
            }
            Out::Contact { id, name, .. } => format!("{id}\t{}", shown_name(name)),
            Out::Message {
                id,
                mine,
                text,
                state,
                ..
            } => format!(
                "{id}\t{}\t{state}\t{text}",
                if *mine { "me" } else { "them" }
            ),
            Out::Received { from, text, .. } => {
                format!("{}: {text}", from.as_deref().unwrap_or("(no name)"))
            }
            Out::System { line, .. } => format!("-- {} --", system_text(line)),
            Out::Sent { id, .. } => format!("sent {id}"),
            Out::Agent { name, .. } => format!("Agent {name}"),
            Out::PairingCode { code, .. } => format!("\n  Pairing code   {code}\n"),
            Out::CheckWords { words } => format!("\n  Check words    {}\n", words.join(" · ")),
            Out::Approved { approval } => approval_text(approval),
            Out::Joined { name, .. } => {
                format!("Point your harness at: flare mcp --agent {name} (stdio)")
            }
            Out::Mismatch => "The pairing code did not match. Run flare agent pair again.".into(),
            Out::Refused => "Pairing was refused in Flare.".into(),
            Out::Expired => "The pairing code expired. Run flare agent pair again.".into(),
            Out::EngagementPreview { preview } => engagement::preview(preview),
            Out::EngagementRequest { request } => engagement::request(request),
            Out::Engagement(line) => line.plain(),
            Out::Linking(line) => line.plain(),
            Out::Devices(line) => line.plain(),
            Out::Mirror(line) => line.plain(),
            Out::EngagementLink { chat, link } => format!("{chat}\n{link}"),
            Out::EngagementStatus {
                id: Some(id),
                status,
            } => format!("{status} {id}"),
            Out::EngagementStatus { id: None, status } => (*status).to_owned(),
            Out::Error { code, detail } => format!("error ({code}): {detail}"),
        }
    }
}

fn approval_text(approval: &Approval) -> String {
    let mut text = format!(
        "\n✓ Approved on {}\n  Label   {}\n  Roles   {}\n  Chats   chat with sponsor",
        approval.approved_on,
        approval.label,
        approval.roles.join(" "),
    );
    for chat in &approval.chats {
        text.push_str(", ");
        text.push_str(chat);
    }
    let _ = std::fmt::Write::write_fmt(&mut text, format_args!("\n  Until   {}\n", approval.until));
    text
}

fn shown_name(name: &Option<String>) -> &str {
    name.as_deref().unwrap_or("(no name)")
}

/// The name a chat is shown by: the one its peer gave, else the invite's.
pub fn chat_name(chat: &ChatSummary) -> Option<String> {
    chat.name.clone().or_else(|| chat.name_from_invite.clone())
}

fn state_name(state: MessageState) -> &'static str {
    match state {
        MessageState::Sending => "sending",
        MessageState::Sent => "sent",
        MessageState::Read => "read",
        MessageState::Failed => "failed",
        MessageState::Received => "received",
    }
}

/// Prints lines in the chosen form. Errors go to stderr in plain form and
/// to stdout with the rest under `--json`, so one stream carries every line.
#[derive(Clone, Copy)]
pub struct Printer {
    pub json: bool,
}

impl Printer {
    pub fn print(self, out: &Out) {
        let line = if self.json {
            serde_json::to_string(out).unwrap_or_default()
        } else {
            out.plain()
        };
        if !self.json && matches!(out, Out::Error { .. }) {
            let _ = writeln!(std::io::stderr().lock(), "{line}");
        } else {
            stdout(&line);
        }
    }

    /// A live instruction for a person, never part of the JSON protocol.
    pub fn progress(self, line: &str) {
        if !self.json {
            stdout(line);
        }
    }

    /// `accept`'s answer: the chat's line under `--json`, its bare id
    /// without.
    pub fn started(self, chat: &ChatSummary) {
        if self.json {
            self.print(&Out::chat(chat));
        } else {
            stdout(&chat.id);
        }
    }
}

fn stdout(line: &str) {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{line}");
    let _ = stdout.flush();
}
