//! Local agent tools: parse arguments, ask core for authorised
//! outcomes, and keep one notification cursor per process (ARCHITECTURE.md
//! §6; docs/guidelines/agents.md A1–A4, A12; docs/guidelines/text.md T1–T3,
//! T5).

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use flare_core::Core;
use flare_core::agent_card::Role;
use flare_core::agents::host::HostRead;
use flare_core::outcome::TextFormat;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};
use tokio::sync::watch;

use super::attachments::{self, AttachmentGet, AttachmentSend};
use super::document::{self, DocumentSend};
use super::host::Host;
use super::result::{ResultPage, send_result};
use super::tools_engagement::Engagement;
use super::wrap;

pub const DEFAULT_LIMIT: u32 = 50;
pub const MAX_LIMIT: u32 = 100;
pub const DEFAULT_WAIT: u32 = 25;
pub const MAX_WAIT: u32 = 60;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CallArgs {
    name: String,
    #[serde(default)]
    arguments: Map<String, Value>,
    #[serde(default, rename = "_meta")]
    _meta: Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Read {
    conversation_id: String,
    #[serde(default, deserialize_with = "optional")]
    since: Option<String>,
    #[serde(default = "default_limit")]
    limit: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Wait {
    #[serde(default = "default_wait")]
    timeout_seconds: u32,
    /// The `checkpoint` of the last page received: its receipts are spent.
    #[serde(default, deserialize_with = "optional")]
    checkpoint: Option<String>,
    #[serde(skip)]
    spent: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Send {
    conversation_id: String,
    text: String,
    #[serde(default, deserialize_with = "optional")]
    reply_to: Option<String>,
    /// Only `1`, format v1 (text.md T5); any other value, null included,
    /// refuses the call. Only omission sends no format.
    #[serde(default, deserialize_with = "optional")]
    text_format: Option<TextFormat>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct React {
    conversation_id: String,
    message_id: String,
    emoji: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ask {
    conversation_id: String,
    question: String,
    options: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Status {
    conversation_id: String,
    working: bool,
}

pub enum Call {
    Conversations,
    Read(Read, Option<i64>),
    Wait(Wait),
    Send(Send),
    React(React),
    Ask(Ask),
    Attachment(AttachmentGet),
    AttachmentSend(AttachmentSend),
    DocumentSend(DocumentSend),
    Status(Status),
    Engagement(Engagement),
}

impl Call {
    pub fn parse(params: Value) -> Option<Self> {
        let CallArgs {
            name, arguments, ..
        } = serde_json::from_value(params).ok()?;
        let args = Value::Object(arguments);
        match name.as_str() {
            "conversations_list" => {
                let _: Empty = serde_json::from_value(args).ok()?;
                Some(Self::Conversations)
            }
            "messages_read" => {
                let read: Read = serde_json::from_value(args).ok()?;
                let since = match read.since.as_deref() {
                    Some(encoded) => Some(decode_cursor(encoded)?),
                    None => None,
                };
                (!read.conversation_id.is_empty() && (1..=MAX_LIMIT).contains(&read.limit))
                    .then_some(Self::Read(read, since))
            }
            "messages_wait" => {
                let mut wait: Wait = serde_json::from_value(args).ok()?;
                wait.spent = match &wait.checkpoint {
                    Some(token) => Some(super::host::parse_checkpoint(token)?),
                    None => None,
                };
                (1..=MAX_WAIT)
                    .contains(&wait.timeout_seconds)
                    .then_some(Self::Wait(wait))
            }
            "message_send" => {
                let send: Send = serde_json::from_value(args).ok()?;
                (!send.conversation_id.is_empty()
                    && !send.text.is_empty()
                    && send.reply_to.as_ref().is_none_or(|id| !id.is_empty()))
                .then_some(Self::Send(send))
            }
            "reaction_add" => {
                let react: React = serde_json::from_value(args).ok()?;
                (!react.conversation_id.is_empty()
                    && !react.message_id.is_empty()
                    && (1..=16).contains(&react.emoji.len())
                    && !react.emoji.chars().any(char::is_control))
                .then_some(Self::React(react))
            }
            "ask" => parse_ask(args).map(Self::Ask),
            "attachment_get" => attachments::parse_get(args).map(Self::Attachment),
            "attachment_send" => attachments::parse_send(args).map(Self::AttachmentSend),
            "document_send" => document::parse(args).map(Self::DocumentSend),
            "status_set" => {
                let status: Status = serde_json::from_value(args).ok()?;
                (!status.conversation_id.is_empty()).then_some(Self::Status(status))
            }
            other => Engagement::parse(other, args).map(Self::Engagement),
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Conversations => "conversations_list",
            Self::Read(..) => "messages_read",
            Self::Wait(_) => "messages_wait",
            Self::Send(_) => "message_send",
            Self::React(_) => "reaction_add",
            Self::Ask(_) => "ask",
            Self::Attachment(_) => "attachment_get",
            Self::AttachmentSend(_) => "attachment_send",
            Self::DocumentSend(_) => "document_send",
            Self::Status(_) => "status_set",
            Self::Engagement(engagement) => engagement.name(),
        }
    }

    /// The role a tool needs. `messages_wait` needs none: without Read, core
    /// hands an agent only the receipts of its own sends (A11).
    pub(super) fn role(&self) -> Option<Role> {
        Some(match self {
            Self::Wait(_) => return None,
            Self::Conversations | Self::Read(..) | Self::Attachment(_) => Role::Read,
            Self::Send(_) | Self::Status(_) => Role::Send,
            Self::React(_) => Role::React,
            Self::Ask(_) => Role::Ask,
            Self::AttachmentSend(_) | Self::DocumentSend(_) => Role::SendFiles,
            Self::Engagement(engagement) => engagement.role(),
        })
    }

    pub async fn run(self, host: &Host) -> ResultPage {
        let mut changes = host.changes.clone();
        match host.preflight(&mut changes).await {
            Ok(()) => self.run_authorised(host, &mut changes).await,
            Err(error) => ResultPage::error(error),
        }
    }

    async fn run_authorised(self, host: &Host, changes: &mut watch::Receiver<()>) -> ResultPage {
        let core = &host.core;
        let data = match self {
            Self::Conversations => core
                .host_conversations()
                .await
                .map(|chats| Value::Array(chats.into_iter().map(wrap::conversation).collect())),
            Self::Read(read, since) => read_page(core, read, since).await,
            Self::Engagement(engagement) => return engagement.run(host).await,
            Self::Wait(wait) => {
                return match host.wait(wait.timeout_seconds, wait.spent, changes).await {
                    Ok((data, advance)) => ResultPage::ok(data, "ok").with_advance(advance),
                    Err(error) => ResultPage::error(error),
                };
            }
            Self::Send(a) => {
                return send_result(
                    core.host_send_formatted(
                        &a.conversation_id,
                        &a.text,
                        a.reply_to.as_deref(),
                        a.text_format,
                    )
                    .await,
                    "message_id",
                );
            }
            Self::React(a) => {
                return send_result(
                    core.host_react(&a.conversation_id, &a.message_id, &a.emoji)
                        .await,
                    "message_id",
                );
            }
            Self::Ask(a) => {
                return send_result(
                    core.host_ask(&a.conversation_id, &a.question, a.options)
                        .await,
                    "ask_id",
                );
            }
            Self::Attachment(a) => return attachments::get(a, host).await,
            Self::AttachmentSend(a) => return attachments::send(a, host).await,
            Self::DocumentSend(a) => return document::send(a, host).await,
            Self::Status(a) => {
                return send_result(
                    core.host_status(&a.conversation_id, a.working).await,
                    "message_id",
                );
            }
        };
        match data {
            Ok(value) => ResultPage::ok(value, "ok"),
            Err(error) => ResultPage::error(error),
        }
    }
}

fn parse_ask(args: Value) -> Option<Ask> {
    let ask: Ask = serde_json::from_value(args).ok()?;
    if ask.conversation_id.is_empty()
        || ask.question.is_empty()
        || !(2..=4).contains(&ask.options.len())
        || ask
            .options
            .iter()
            .enumerate()
            .any(|(index, option)| option.is_empty() || ask.options[..index].contains(option))
    {
        return None;
    }
    Some(ask)
}

pub(super) fn optional<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

fn default_limit() -> u32 {
    DEFAULT_LIMIT
}

fn default_wait() -> u32 {
    DEFAULT_WAIT
}

fn decode_cursor(encoded: &str) -> Option<i64> {
    if encoded.len() != 11 {
        return None;
    }
    let mut bytes = [0; 9];
    let len = URL_SAFE_NO_PAD.decode_slice(encoded, &mut bytes).ok()?;
    let order = i64::from_be_bytes(bytes[..len].try_into().ok()?);
    (order >= 0).then_some(order)
}

async fn read_page(core: &Core, a: Read, since: Option<i64>) -> HostRead<Value> {
    let page = core
        .host_messages(&a.conversation_id, since, a.limit)
        .await?;
    let order = page.last().map(|m| m.order).or(since).unwrap_or(0);
    wrap::page(page, Some(order))
}
