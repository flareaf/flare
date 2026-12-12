//! The group and contact commands (ARCHITECTURE.md C4, §4; wireframes 4.1,
//! 4.4). Only typed outcomes and opaque ids leave core (docs/guidelines/
//! app.md F3; docs/guidelines/envelopes.md E3; docs/guidelines/text.md T1, T3).

use flare_core::Core;
mod lookup;

use flare_core::outcome::{
    ChangeKind, ChatState, ChatSummary, CreateGroup, GroupChange, GroupSettings, MemberKindOut,
    Messages, SystemLine,
};
use flare_core::text::clean_name;
use lookup::{Selector, contact_ids, contact_list, find_group, group_info, group_list, resolve};

use crate::commands::{failed, no_chat, rate_limited, ready, unreachable};
use crate::live::{not_sent, wait_sent};
use crate::out::Out;
use crate::{Device, Outcome};

#[derive(clap::Subcommand)]
pub(super) enum GroupCommand {
    /// Make a group with one or more contacts. Put --sensitive (and any
    /// other option) before the name: everything after the contacts is a
    /// contact, so ids that begin with '-' work.
    Create {
        /// Only allow contacts whose safety numbers you have verified.
        #[arg(long)]
        sensitive: bool,
        #[arg(allow_hyphen_values = true)]
        name: String,
        #[arg(required = true, allow_hyphen_values = true)]
        contacts: Vec<String>,
    },
    /// Add contacts to a group.
    Add {
        #[arg(allow_hyphen_values = true)]
        group: String,
        #[arg(required = true, allow_hyphen_values = true)]
        contacts: Vec<String>,
    },
    /// Remove members from a group.
    Remove {
        #[arg(allow_hyphen_values = true)]
        group: String,
        #[arg(required = true, allow_hyphen_values = true)]
        members: Vec<String>,
    },
    /// Give a group a new name.
    Rename {
        #[arg(allow_hyphen_values = true)]
        group: String,
        #[arg(allow_hyphen_values = true)]
        name: String,
    },
    /// Ask the other members to confirm your departure.
    Leave {
        #[arg(allow_hyphen_values = true)]
        group: String,
    },
    /// List your group chats.
    List,
    /// List a group's members.
    Members {
        #[arg(allow_hyphen_values = true)]
        group: String,
    },
}

impl GroupCommand {
    pub(super) async fn run(self, device: &mut Device) -> Outcome {
        match self {
            Self::Create {
                name,
                contacts,
                sensitive,
            } => create(device, &name, &contacts, sensitive).await,
            Self::Add { group, contacts } => add(device, &group, &contacts).await,
            Self::Remove { group, members } => remove(device, &group, &members).await,
            Self::Rename { group, name } => rename(device, &group, &name).await,
            Self::Leave { group } => leave(device, &group).await,
            Self::List => list(device).await,
            Self::Members { group } => members(device, &group).await,
        }
    }
}

pub async fn create(
    device: &mut Device,
    name: &str,
    contacts: &[String],
    sensitive: bool,
) -> Outcome {
    ready(device).await?;
    let ids = contact_ids(&device.core, contacts).await?;
    device.run();
    let chat_id = match device.core.create_group(name, &ids, sensitive).await {
        CreateGroup::Started { chat_id } => chat_id,
        CreateGroup::InvalidName => return Err(invalid_name()),
        CreateGroup::NoMembers => return Err(Out::error("usage", "a group needs a contact")),
        CreateGroup::NotReachable { names } => return Err(not_reachable(&names)),
        CreateGroup::Unverified { names } => return Err(unverified(&names)),
        CreateGroup::Spent { names } => {
            return Err(named_error("spent", &names, "may have removed you"));
        }
        CreateGroup::Outdated { names } => {
            return Err(named_error(
                "outdated",
                &names,
                "need a newer version of Flare",
            ));
        }
        CreateGroup::Full => return Err(group_full()),
        CreateGroup::Unreachable => return Err(unreachable()),
        CreateGroup::RateLimited => return Err(rate_limited()),
        CreateGroup::Failed => return Err(failed("could not make the group")),
    };
    let chat = settle(device, &chat_id, None, &ChangeKind::Add).await?;
    if !membership(&device.core, &chat_id, &ids, true).await? {
        return Err(failed(
            "the group was created, but not all contacts were added",
        ));
    }
    device.print.print(&Out::group(chat));
    Ok(())
}

pub async fn add(device: &mut Device, group: &str, contacts: &[String]) -> Outcome {
    ready(device).await?;
    let chat = find_group(&device.core, group).await?;
    let ids = contact_ids(&device.core, contacts).await?;
    let before = start_change(device, &chat).await?;
    let outcome = device.core.add_members(&chat, &ids).await;
    finish_change(device, &chat, before, outcome, Effect::Add(&ids)).await
}

pub async fn remove(device: &mut Device, group: &str, members: &[String]) -> Outcome {
    ready(device).await?;
    let chat = find_group(&device.core, group).await?;
    let before = start_change(device, &chat).await?;
    let info = group_info(&device.core, &chat).await?;
    let ids = members
        .iter()
        .map(|wanted| {
            resolve(
                Selector::Member,
                wanted,
                info.members.iter().map(|m| (&m.id, m.name.as_deref())),
            )
            .cloned()
        })
        .collect::<Result<Vec<_>, _>>()?;
    let outcome = device.core.remove_members(&chat, &ids).await;
    finish_change(device, &chat, before, outcome, Effect::Remove(&ids)).await
}

pub async fn rename(device: &mut Device, group: &str, name: &str) -> Outcome {
    ready(device).await?;
    let chat = find_group(&device.core, group).await?;
    let Some(name) = clean_name(name) else {
        return Err(invalid_name());
    };
    let before = start_change(device, &chat).await?;
    let outcome = device
        .core
        .set_group_settings(
            &chat,
            GroupSettings {
                name: Some(name.clone()),
                ..Default::default()
            },
        )
        .await;
    finish_change(device, &chat, before, outcome, Effect::Rename(&name)).await
}

pub async fn leave(device: &mut Device, group: &str) -> Outcome {
    ready(device).await?;
    let chat = find_group(&device.core, group).await?;
    device.run();
    let status = change(&chat, device.core.leave_group(&chat).await)?;
    drain(device, &chat).await?;
    match device.core.messages(&chat, None, Some(1)).await {
        Messages::Ok { chat, .. }
            if matches!(chat.state, ChatState::Leaving | ChatState::Removed) => {}
        Messages::NotFound => return Err(no_chat(&chat)),
        Messages::Ok { .. } | Messages::Failed => {
            return Err(failed("could not confirm the leave request"));
        }
    }
    // Leaving records a proposal, not a commit. Another member must confirm it.
    print_change(device, &chat, status);
    Ok(())
}

pub async fn list(device: &Device) -> Outcome {
    ready(device).await?;
    for chat in group_list(&device.core).await? {
        device.print.print(&Out::group(chat));
    }
    Ok(())
}

pub async fn members(device: &Device, group: &str) -> Outcome {
    ready(device).await?;
    let chat = find_group(&device.core, group).await?;
    for member in group_info(&device.core, &chat).await?.members {
        device.print.print(&Out::Member {
            group: chat.clone(),
            id: member.id,
            name: member.name,
            kind: match member.kind {
                MemberKindOut::Person => "person",
                MemberKindOut::Agent => "agent",
            },
            admin: member.admin,
            me: member.me,
        });
    }
    Ok(())
}

pub async fn contacts(device: &Device) -> Outcome {
    ready(device).await?;
    for contact in contact_list(&device.core).await? {
        device.print.print(&Out::Contact {
            id: contact.id,
            name: contact.name,
            reachable: contact.reachable,
            blocked: contact.blocked,
        });
    }
    Ok(())
}

fn change(chat: &str, outcome: GroupChange) -> Result<&'static str, Out> {
    match outcome {
        GroupChange::Done => Ok("done"),
        GroupChange::Pending => Ok("pending"),
        GroupChange::NotAllowed => Err(not_allowed()),
        GroupChange::NotFound => Err(no_chat(chat)),
        GroupChange::InvalidName => Err(invalid_name()),
        GroupChange::NotReachable { names } => Err(not_reachable(&names)),
        GroupChange::Unverified { names } => Err(unverified(&names)),
        GroupChange::Full => Err(group_full()),
        GroupChange::Unreachable => Err(unreachable()),
        GroupChange::RateLimited => Err(rate_limited()),
        GroupChange::Failed => Err(failed("could not change the group")),
    }
}

fn print_change(device: &Device, chat: &str, status: &'static str) {
    device.print.print(&Out::GroupChange {
        group: chat.to_owned(),
        status,
    });
}

async fn start_change(device: &mut Device, chat: &str) -> Result<Option<i64>, Out> {
    device.run();
    // A previous invocation may have left a queued change. Settle it before
    // recording the boundary for this invocation's failure lines.
    if !wait_sent(device, chat).await {
        return Err(Out::error(
            "not_sent",
            "an earlier change is still sending; this change was not queued; retry it later",
        ));
    }
    match device.core.messages(chat, None, Some(1)).await {
        Messages::Ok { messages, .. } => Ok(messages.last().map(|message| message.order)),
        Messages::NotFound => Err(no_chat(chat)),
        Messages::Failed => Err(failed("could not read the group history")),
    }
}

async fn drain(device: &mut Device, chat: &str) -> Outcome {
    if wait_sent(device, chat).await {
        Ok(())
    } else {
        Err(not_sent("the group change is queued and still sending"))
    }
}

async fn settle(
    device: &mut Device,
    chat_id: &str,
    order: Option<i64>,
    change: &ChangeKind,
) -> Result<ChatSummary, Out> {
    drain(device, chat_id).await?;
    // Empty outbox also means a permanent failure was discarded. Read the
    // durable result, not just the notifications the wait happened to see.
    let mut before = None;
    loop {
        let page = device.core.messages(chat_id, before.as_deref(), None).await;
        let (chat, messages, more) = match page {
            Messages::Ok {
                chat,
                messages,
                more,
            } => (chat, messages, more),
            Messages::NotFound => return Err(no_chat(chat_id)),
            Messages::Failed => return Err(failed("could not confirm the group change")),
        };
        for message in messages.iter().rev() {
            if order.is_some_and(|order| message.order <= order) {
                return Ok(chat);
            }
            match message.system.as_deref() {
                Some(SystemLine::ChangeNotAllowed { change: kind }) if kind == change => {
                    return Err(not_allowed());
                }
                Some(SystemLine::Refused { change: kind, code }) if kind == change => {
                    return Err(match code.as_str() {
                        "group_full" => group_full(),
                        "unverified" => Out::error(
                            "unverified",
                            "verify the members' safety numbers, then retry the group change",
                        ),
                        _ => Out::error("refused", "the cell refused the group change"),
                    });
                }
                _ => {}
            }
        }
        if !more {
            return Ok(chat);
        }
        before = messages.into_iter().next().map(|message| message.cursor);
    }
}

enum Effect<'a> {
    Add(&'a [String]),
    Remove(&'a [String]),
    Rename(&'a str),
}

async fn finish_change(
    device: &mut Device,
    chat_id: &str,
    before: Option<i64>,
    outcome: GroupChange,
    effect: Effect<'_>,
) -> Outcome {
    let status = change(chat_id, outcome)?;
    let kind = match effect {
        Effect::Add(_) => ChangeKind::Add,
        Effect::Remove(_) => ChangeKind::Remove,
        Effect::Rename(_) => ChangeKind::Settings,
    };
    let chat = settle(device, chat_id, before, &kind).await?;
    let applied = chat.state != ChatState::Removed
        && match effect {
            Effect::Add(ids) => membership(&device.core, chat_id, ids, true).await?,
            Effect::Remove(ids) => membership(&device.core, chat_id, ids, false).await?,
            Effect::Rename(name) => chat.name.as_deref() == Some(name),
        };
    if !applied {
        return Err(failed("the requested group change did not take effect"));
    }
    print_change(device, chat_id, status);
    Ok(())
}

async fn membership(core: &Core, chat: &str, ids: &[String], present: bool) -> Result<bool, Out> {
    let info = group_info(core, chat).await?;
    Ok(ids
        .iter()
        .all(|id| info.members.iter().any(|m| m.id == *id) == present))
}

fn invalid_name() -> Out {
    Out::error("usage", "give the group a name")
}

fn not_allowed() -> Out {
    Out::error("not_allowed", "you cannot make that change in this group")
}

fn group_full() -> Out {
    Out::error("group_full", "the group can have at most 1000 devices")
}

fn named_error(code: &'static str, names: &[String], detail: &str) -> Out {
    Out::error(code, format!("{}: {detail}", names.join(", ")))
}

fn not_reachable(names: &[String]) -> Out {
    named_error("not_reachable", names, "can't be added until they connect")
}

fn unverified(names: &[String]) -> Out {
    named_error("unverified", names, "verify their safety numbers first")
}
