//! Exact local id and name resolution for group commands (ARCHITECTURE.md C4;
//! docs/guidelines/text.md T1, T3). An opaque id wins over a display name.

use flare_core::Core;
use flare_core::outcome::{
    ChatKind, ChatSummary, Chats, Contact, Contacts, GroupInfo, GroupInfoResult,
};
use flare_core::text::clean_name;

use crate::commands::{failed, no_chat};
use crate::out::Out;

pub(super) async fn group_list(core: &Core) -> Result<Vec<ChatSummary>, Out> {
    match core.chats().await {
        Chats::Ok { mut chats } => {
            chats.retain(|chat| chat.kind == ChatKind::Group);
            Ok(chats)
        }
        Chats::Failed => Err(failed("could not read the groups")),
    }
}

pub(super) async fn find_group(core: &Core, wanted: &str) -> Result<String, Out> {
    let groups = group_list(core).await?;
    resolve(
        Selector::Group,
        wanted,
        groups.iter().map(|chat| (&chat.id, chat.name.as_deref())),
    )
    .cloned()
}

pub(super) async fn contact_list(core: &Core) -> Result<Vec<Contact>, Out> {
    match core.contacts().await {
        Contacts::Ok { contacts } => Ok(contacts),
        Contacts::Failed => Err(failed("could not read the contacts")),
    }
}

pub(super) async fn contact_ids(core: &Core, wanted: &[String]) -> Result<Vec<String>, Out> {
    let contacts = contact_list(core).await?;
    wanted
        .iter()
        .map(|name| {
            resolve(
                Selector::Contact,
                name,
                contacts.iter().map(|c| (&c.id, c.name.as_deref())),
            )
            .cloned()
        })
        .collect()
}

pub(super) async fn group_info(core: &Core, chat: &str) -> Result<GroupInfo, Out> {
    match core.group_info(chat).await {
        GroupInfoResult::Ok { info } => Ok(info),
        GroupInfoResult::NotFound => Err(no_chat(chat)),
        GroupInfoResult::Failed => Err(failed("could not read the group")),
    }
}

pub(super) enum Selector {
    Group,
    Contact,
    Member,
}

pub(super) fn resolve<'a>(
    kind: Selector,
    wanted: &str,
    entries: impl Iterator<Item = (&'a String, Option<&'a str>)>,
) -> Result<&'a String, Out> {
    let mut named = None;
    let mut ambiguous = false;
    for (id, name) in entries {
        if id == wanted {
            return Ok(id);
        }
        if name == Some(wanted) {
            ambiguous |= named.replace(id).is_some();
        }
    }
    let (label, missing, multiple) = match kind {
        Selector::Group => ("group", "no_chat", "ambiguous_chat"),
        Selector::Contact => ("contact", "no_contact", "ambiguous_contact"),
        Selector::Member => ("member", "no_member", "ambiguous_member"),
    };
    if let Some(id) = named
        && !ambiguous
    {
        return Ok(id);
    }
    let wanted = clean_name(wanted).unwrap_or_default();
    if ambiguous {
        Err(Out::error(
            multiple,
            format!("more than one {label} is named {wanted}; use its id"),
        ))
    } else {
        Err(Out::error(missing, format!("no {label} {wanted}")))
    }
}
