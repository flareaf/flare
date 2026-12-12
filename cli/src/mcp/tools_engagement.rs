//! The engagement tools: typed arguments within what a lander holds, the
//! send role to act and read to list, and core's outcomes as results
//! (ARCHITECTURE.md §6; docs/guidelines/agents.md A8–A10;
//! docs/guidelines/text.md T2, T5).

use flare_core::agent_card::Role;
use flare_core::agents::host::{HostClose, HostCreate, HostEngagementAsk};
use flare_core::engagement::{MAX_LIFETIME_DAYS, MAX_OPENER, MAX_PURPOSE, MAX_TITLE};
use serde::Deserialize;
use serde_json::{Value, json};

use super::host::Host;
use super::result::ResultPage;
use super::tools::optional;
use super::wrap;

pub const DEFAULT_LIFETIME_DAYS: u8 = 7;
/// Core's ids are 22 characters; anything far longer names nothing.
const MAX_ID: usize = 64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Create {
    title: String,
    purpose: String,
    opener: String,
    /// Only `1`; null refuses the call, as message_send's text_format.
    #[serde(default, deserialize_with = "optional")]
    opener_format: Option<u8>,
    #[serde(default, deserialize_with = "optional")]
    recipient_handle: Option<String>,
    #[serde(default = "default_lifetime")]
    lifetime_days: u8,
    #[serde(default = "yes")]
    reply_without_asking: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Close {
    engagement_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

pub enum Engagement {
    Create(Create),
    List,
    Close(Close),
}

impl Engagement {
    pub fn parse(name: &str, args: Value) -> Option<Self> {
        match name {
            "engagement_create" => {
                let create: Create = serde_json::from_value(args).ok()?;
                (!create.title.is_empty()
                    && create.title.len() <= MAX_TITLE
                    && create.purpose.len() <= MAX_PURPOSE
                    && create.opener.len() <= MAX_OPENER
                    && create.opener_format.is_none_or(|format| format == 1)
                    && create
                        .recipient_handle
                        .as_ref()
                        .is_none_or(|handle| !handle.is_empty())
                    && (1..=MAX_LIFETIME_DAYS).contains(&create.lifetime_days))
                .then_some(Self::Create(create))
            }
            "engagement_list" => {
                let _: Empty = serde_json::from_value(args).ok()?;
                Some(Self::List)
            }
            "engagement_close" => {
                let close: Close = serde_json::from_value(args).ok()?;
                (!close.engagement_id.is_empty() && close.engagement_id.len() <= MAX_ID)
                    .then_some(Self::Close(close))
            }
            _ => None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Create(_) => "engagement_create",
            Self::List => "engagement_list",
            Self::Close(_) => "engagement_close",
        }
    }

    pub fn role(&self) -> Role {
        match self {
            Self::Create(_) | Self::Close(_) => Role::Send,
            Self::List => Role::Read,
        }
    }

    pub async fn run(self, host: &Host) -> ResultPage {
        let core = &host.core;
        match self {
            Self::Create(create) => match core
                .host_engagement_create(HostEngagementAsk {
                    title: create.title,
                    purpose: create.purpose,
                    opener: create.opener,
                    opener_format: create.opener_format,
                    recipient_handle: create.recipient_handle,
                    lifetime_days: create.lifetime_days,
                    reply_without_asking: create.reply_without_asking,
                })
                .await
            {
                HostCreate::Requested { engagement_id } => ResultPage::ok(
                    json!({"state":"requested","engagement_id":engagement_id}),
                    "requested",
                ),
                HostCreate::Invalid => ResultPage::refusal("invalid"),
                HostCreate::NoRecipient => ResultPage::refusal("no_such_recipient"),
                HostCreate::Failed(error) => ResultPage::error(error),
            },
            Self::List => match core.host_engagements().await.and_then(|list| {
                list.into_iter()
                    .map(wrap::engagement)
                    .collect::<Result<Vec<_>, _>>()
            }) {
                Ok(list) => ResultPage::ok(Value::Array(list), "ok"),
                Err(error) => ResultPage::error(error),
            },
            Self::Close(close) => match core.host_engagement_close(&close.engagement_id).await {
                HostClose::Sent => ResultPage::ok(json!({"state":"sent"}), "sent"),
                HostClose::Closed => ResultPage::ok(json!({"state":"closed"}), "closed"),
                HostClose::NotReady => ResultPage::refusal("not_ready"),
                HostClose::NotFound => ResultPage::refusal("no_such_engagement"),
                HostClose::Failed(error) => ResultPage::error(error),
            },
        }
    }
}

fn default_lifetime() -> u8 {
    DEFAULT_LIFETIME_DAYS
}

fn yes() -> bool {
    true
}
