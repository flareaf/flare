//! `flare engagement`: a person's side of engagements in a terminal: open,
//! accept or decline a link, mark one done and list them; and for a sponsor,
//! the agents' requests to confirm or refuse, and closing a room
//! (docs/guidelines/agents.md A8–A10; docs/guidelines/envelopes.md E7, E8;
//! docs/guidelines/text.md T1–T3). A link is read from stdin with `-`, so
//! its secret need not be in argv; only the confirming sponsor is shown it.

use std::time::Duration;

use flare_core::engagement::{
    AcceptEngagement, CloseEngagement, ConfirmEngagement, DeclineEngagement, EngagementDone,
    EngagementEdits, EngagementRole, EngagementSide, EngagementStage, OpenEngagement,
    PendingEngagement, PendingEngagements, RefuseEngagement,
};
use flare_core::outcome::Chats;
use tokio::time::{Instant, timeout_at};

use crate::commands::{failed, find_chat, no_chat, ready, unreachable};
use crate::live::{not_sent, wait_sent};
use crate::out::{EngagementLine, Out};
use crate::{Device, Outcome, invite_argument};

/// How long a command waits for what it queued to leave.
const SEND_WAIT: Duration = Duration::from_secs(60);

#[derive(clap::Subcommand)]
pub(super) enum EngagementCommand {
    /// Show what an engagement link offers, checked, before you choose; a
    /// link or - to read it from stdin.
    Open { link: String },
    /// Join the engagement a link offers; a link or - for stdin.
    Accept { link: String },
    /// Decline the engagement a link offers; a link or - for stdin.
    Decline { link: String },
    /// Mark your side of an engagement done.
    Done {
        #[arg(allow_hyphen_values = true)]
        chat: String,
    },
    /// List the engagement rooms you are in.
    List,
    /// List your agents' requests waiting for you.
    Pending,
    /// Confirm an agent's request: the room is made and its link printed.
    /// The lander is the request's unless an option changes it.
    Confirm {
        #[arg(allow_hyphen_values = true)]
        request: String,
        #[arg(long, allow_hyphen_values = true)]
        title: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        purpose: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        opener: Option<String>,
        /// Whether the agent replies there without your approval.
        #[arg(long)]
        reply_without_asking: Option<bool>,
    },
    /// Refuse an agent's request.
    Refuse {
        #[arg(allow_hyphen_values = true)]
        request: String,
    },
    /// Close an engagement room: the agent leaves and it stays to read.
    Close {
        #[arg(allow_hyphen_values = true)]
        chat: String,
    },
}

impl EngagementCommand {
    pub(super) async fn run(self, device: &mut Device) -> Outcome {
        match self {
            Self::Open { link } => open(device, &link).await,
            Self::Accept { link } => accept(device, &link).await,
            Self::Decline { link } => decline(device, &link).await,
            Self::Done { chat } => done(device, &chat).await,
            Self::List => list(device).await,
            Self::Pending => pending(device).await,
            Self::Confirm {
                request,
                title,
                purpose,
                opener,
                reply_without_asking,
            } => {
                let edits = Edits {
                    title,
                    purpose,
                    opener,
                    reply_without_asking,
                };
                confirm(device, &request, edits).await
            }
            Self::Refuse { request } => refuse(device, &request).await,
            Self::Close { chat } => close(device, &chat).await,
        }
    }
}

async fn open(device: &mut Device, link: &str) -> Outcome {
    let link = invite_argument(link.to_owned())?;
    match device.core.open_engagement(link.trim()).await {
        OpenEngagement::Ready { preview } => {
            device.print.print(&Out::EngagementPreview { preview });
            Ok(())
        }
        OpenEngagement::Gone => Err(gone()),
        OpenEngagement::Invalid => Err(invalid()),
        OpenEngagement::Unreachable => Err(unreachable()),
        OpenEngagement::Failed => Err(failed("could not open the link")),
    }
}

async fn accept(device: &mut Device, link: &str) -> Outcome {
    let link = invite_argument(link.to_owned())?;
    ready(device).await?;
    device.run();
    let chat_id = match device.core.accept_engagement(link.trim()).await {
        AcceptEngagement::Joined { chat_id } => chat_id,
        AcceptEngagement::NoAccount => {
            return Err(Out::error("no_account", "run flare create <name> first"));
        }
        AcceptEngagement::NotForYou => {
            return Err(Out::error("not_for_you", "this link is for someone else"));
        }
        AcceptEngagement::Gone => return Err(gone()),
        AcceptEngagement::Invalid => return Err(invalid()),
        AcceptEngagement::Unreachable => return Err(unreachable()),
        AcceptEngagement::Failed => return Err(failed("could not join")),
    };
    // Your consent to its agent and your name go out through the outbox.
    let delivered = wait_sent(device, &chat_id).await;
    let Chats::Ok { chats } = device.core.chats().await else {
        return Err(failed("could not read the chats"));
    };
    let Some(chat) = chats.iter().find(|chat| chat.id == chat_id) else {
        return Err(failed("the room was not stored"));
    };
    device.print.started(chat);
    if delivered {
        Ok(())
    } else {
        Err(not_sent(
            "you are in the room, but your name is still sending",
        ))
    }
}

async fn decline(device: &mut Device, link: &str) -> Outcome {
    let link = invite_argument(link.to_owned())?;
    match device.core.decline_engagement(link.trim()).await {
        DeclineEngagement::Declined => status(device, None, "declined"),
        DeclineEngagement::Gone => Err(gone()),
        DeclineEngagement::Invalid => Err(invalid()),
        DeclineEngagement::Unreachable => Err(unreachable()),
        DeclineEngagement::Failed => Err(failed("could not decline")),
    }
}

async fn done(device: &mut Device, chat: &str) -> Outcome {
    ready(device).await?;
    let chat_id = find_chat(&device.core, chat).await?;
    device.run();
    match device.core.engagement_done(&chat_id).await {
        EngagementDone::Sent => {}
        EngagementDone::NotFound => return Err(no_chat(chat)),
        EngagementDone::Closed => return Err(closed()),
        EngagementDone::Failed => return Err(failed("could not mark it done")),
    }
    if !wait_sent(device, &chat_id).await {
        return Err(not_sent("done is still sending"));
    }
    status(device, Some(chat_id), "done")
}

async fn list(device: &mut Device) -> Outcome {
    ready(device).await?;
    let Chats::Ok { chats } = device.core.chats().await else {
        return Err(failed("could not read the chats"));
    };
    for chat in chats {
        let Some(engagement) = chat.engagement else {
            continue;
        };
        device
            .print
            .print(&Out::Engagement(Box::new(EngagementLine {
                chat: chat.id,
                name: chat.name,
                role: match engagement.role {
                    EngagementRole::Sponsor => "sponsor",
                    EngagementRole::Client => "client",
                    EngagementRole::Agent => "agent",
                },
                state: match engagement.state {
                    EngagementStage::Open => "open",
                    EngagementStage::Joined => "joined",
                    EngagementStage::Closed => "closed",
                },
                done_by: engagement
                    .done_by
                    .iter()
                    .map(|side| match side {
                        EngagementSide::Sponsor => "sponsor",
                        EngagementSide::Client => "client",
                    })
                    .collect(),
                closes_at: (engagement.closes_at != 0).then_some(engagement.closes_at),
            })));
    }
    Ok(())
}

async fn requests(device: &Device) -> Result<Vec<PendingEngagement>, Out> {
    match device.core.pending_engagements().await {
        PendingEngagements::List { items } => Ok(items),
        PendingEngagements::Failed => Err(failed("could not read the requests")),
    }
}

async fn pending(device: &mut Device) -> Outcome {
    ready(device).await?;
    for request in requests(device).await? {
        device.print.print(&Out::EngagementRequest {
            request: Box::new(request),
        });
    }
    Ok(())
}

struct Edits {
    title: Option<String>,
    purpose: Option<String>,
    opener: Option<String>,
    reply_without_asking: Option<bool>,
}

async fn confirm(device: &mut Device, request_id: &str, edits: Edits) -> Outcome {
    ready(device).await?;
    let Some(request) = requests(device)
        .await?
        .into_iter()
        .find(|request| request.request_id == request_id)
    else {
        return Err(gone());
    };
    let lander = request.lander;
    let edits = EngagementEdits {
        title: edits.title.unwrap_or(lander.title),
        purpose: edits.purpose.unwrap_or(lander.purpose),
        opener: edits.opener.unwrap_or(lander.opener),
        reply_without_asking: edits
            .reply_without_asking
            .unwrap_or(lander.reply_without_asking),
    };
    device.run();
    let (chat_id, link) = match device.core.confirm_engagement(request_id, edits).await {
        ConfirmEngagement::Started { chat_id, link } => (chat_id, link),
        ConfirmEngagement::Gone => return Err(gone()),
        ConfirmEngagement::Invalid => {
            return Err(Out::error("invalid", "the lander is too long or empty"));
        }
        ConfirmEngagement::NoPackage => {
            return Err(Out::error("no_package", "the agent cannot be added now"));
        }
        ConfirmEngagement::Unreachable => return Err(unreachable()),
        ConfirmEngagement::Failed => return Err(failed("could not make the room")),
    };
    // The agent's Add, then its setting and link in your room with it.
    let deadline = Instant::now() + SEND_WAIT;
    while device.core.engagement_announcing(&chat_id).await
        || device.core.sending(&chat_id).await
        || device.core.sending(&request.chat_id).await
    {
        let tick = (Instant::now() + Duration::from_millis(500)).min(deadline);
        if Instant::now() >= deadline
            || matches!(timeout_at(tick, device.events.recv()).await, Ok(None))
        {
            return Err(not_sent(
                "the room is made, but the agent has not been told yet",
            ));
        }
    }
    device.print.print(&Out::EngagementLink {
        chat: chat_id,
        link,
    });
    Ok(())
}

async fn refuse(device: &mut Device, request_id: &str) -> Outcome {
    ready(device).await?;
    let Some(request) = requests(device)
        .await?
        .into_iter()
        .find(|request| request.request_id == request_id)
    else {
        return Err(gone());
    };
    device.run();
    match device.core.refuse_engagement(request_id).await {
        RefuseEngagement::Sent => {}
        RefuseEngagement::Gone => return Err(gone()),
        RefuseEngagement::Failed => return Err(failed("could not refuse")),
    }
    if !wait_sent(device, &request.chat_id).await {
        return Err(not_sent("the refusal is still sending"));
    }
    status(device, Some(request_id.to_owned()), "refused")
}

async fn close(device: &mut Device, chat: &str) -> Outcome {
    ready(device).await?;
    let chat_id = find_chat(&device.core, chat).await?;
    device.run();
    match device.core.close_engagement(&chat_id).await {
        CloseEngagement::Queued => {}
        CloseEngagement::NotAllowed => {
            return Err(Out::error(
                "not_allowed",
                "only the sponsor closes before both sides are done",
            ));
        }
        CloseEngagement::NotFound => return Err(no_chat(chat)),
        CloseEngagement::Failed => return Err(failed("could not close the room")),
    }
    if !wait_sent(device, &chat_id).await {
        return Err(not_sent("the close is still sending"));
    }
    status(device, Some(chat_id), "closed")
}

fn status(device: &Device, id: Option<String>, status: &'static str) -> Outcome {
    device.print.print(&Out::EngagementStatus { id, status });
    Ok(())
}

fn gone() -> Out {
    Out::error(
        "gone",
        "that engagement was taken, declined, closed or has expired",
    )
}

fn invalid() -> Out {
    Out::error("invalid", "that is not a Flare engagement link")
}

fn closed() -> Out {
    Out::error("closed", "that engagement is closed")
}
