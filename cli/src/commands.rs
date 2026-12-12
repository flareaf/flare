//! The commands that ask core once and print what it answered: create,
//! whoami, invite, chats and read (ARCHITECTURE.md C4; docs/guidelines/
//! app.md F3 for the outcomes; docs/guidelines/text.md T1 for the name).
//! Only the person's own invite link leaves core (docs/guidelines/
//! envelopes.md E3, E5).

use crate::out::{Out, chat_name};
use crate::{Device, Outcome};
use flare_core::Core;
use flare_core::outcome::{
    AccountState, Chats, CreateKeys, InviteResult, MarkRead, Messages, Publish,
};
use flare_core::text::clean_name;

/// The largest page core gives.
const MAX_PAGE: u32 = 200;

pub async fn create(device: &Device, name: &str) -> Outcome {
    match device.core.create_keys(name).await {
        CreateKeys::Created => {}
        CreateKeys::Exists => match device.core.account().await {
            AccountState::Ready { me } if Some(&me.name) == clean_name(name).as_ref() => {
                device
                    .print
                    .print(&Out::account(&AccountState::Ready { me }));
                return Ok(());
            }
            AccountState::Ready { me } => {
                return Err(Out::error(
                    "exists",
                    format!(
                        "{} already holds the account {}",
                        device.dir.display(),
                        me.name
                    ),
                ));
            }
            AccountState::Unpublished { .. } => {}
            state => return Err(not_ready(device, &state)),
        },
        CreateKeys::Locked => return Err(locked()),
        CreateKeys::InvalidName => {
            return Err(Out::error(
                "invalid_name",
                "a name is one line of 1 to 64 visible characters",
            ));
        }
        CreateKeys::Failed => return Err(failed("could not make the keys")),
    }
    match device.core.publish().await {
        Publish::Ready { me } => {
            device
                .print
                .print(&Out::account(&AccountState::Ready { me }));
            Ok(())
        }
        Publish::Unreachable => Err(unreachable()),
        Publish::Refused => Err(Out::error(
            "refused",
            "the cell refused the account; run create again",
        )),
        Publish::RateLimited => Err(rate_limited()),
        Publish::Busy => Err(Out::error("busy", "the cell is busy; run create again")),
        Publish::Failed => Err(failed("could not publish; run create again")),
    }
}

pub async fn whoami(device: &Device) -> Outcome {
    device
        .print
        .print(&Out::account(&device.core.account().await));
    Ok(())
}

pub async fn invite(device: &Device, reset: bool) -> Outcome {
    ready(device).await?;
    match device.core.invite(reset).await {
        InviteResult::Ok { invite } => {
            device.print.print(&Out::Link { link: invite.link });
            Ok(())
        }
        InviteResult::Unreachable => Err(unreachable()),
        InviteResult::RateLimited => Err(rate_limited()),
        InviteResult::Failed => Err(failed("could not make the invite")),
    }
}

pub async fn chats(device: &Device) -> Outcome {
    ready(device).await?;
    let Chats::Ok { chats } = device.core.chats().await else {
        return Err(failed("could not read the chats"));
    };
    for chat in &chats {
        device.print.print(&Out::chat(chat));
    }
    Ok(())
}

pub async fn read(device: &mut Device, chat: &str) -> Outcome {
    ready(device).await?;
    let chat_id = find_chat(&device.core, chat).await?;
    // Pages come newest first, each in display order: older ones go before.
    let mut pages = Vec::new();
    let mut before: Option<String> = None;
    loop {
        match device
            .core
            .messages(&chat_id, before.as_deref(), Some(MAX_PAGE))
            .await
        {
            Messages::Ok { messages, more, .. } => {
                before = messages.first().map(|message| message.cursor.clone());
                pages.push(messages);
                if !more || before.is_none() {
                    break;
                }
            }
            Messages::NotFound => return Err(no_chat(chat)),
            Messages::Failed => return Err(failed("could not read the chat")),
        }
    }
    for message in pages.iter().rev().flatten() {
        device.print.print(&Out::timeline(&chat_id, message));
    }
    // Reading in a terminal is reading: the chat's unread count clears.
    match device.core.mark_read(&chat_id).await {
        MarkRead::Ok => {
            if device.core.sending(&chat_id).await {
                device.run();
                // Reading succeeded locally. A receipt still held after
                // this short flush remains in the durable outbox.
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    crate::live::wait_sent(device, &chat_id),
                )
                .await;
            }
            Ok(())
        }
        MarkRead::NotFound => Err(no_chat(chat)),
        MarkRead::Failed => Err(failed("could not mark the chat read")),
    }
}

/// The account is published, or the error that says what to do.
pub async fn ready(device: &Device) -> Outcome {
    match device.core.account().await {
        AccountState::Ready { .. } => Ok(()),
        state => Err(not_ready(device, &state)),
    }
}

fn not_ready(device: &Device, state: &AccountState) -> Out {
    let dir = device.dir.display();
    match state {
        AccountState::None => Out::error(
            "no_account",
            format!("no account in {dir}; run flare create <name>"),
        ),
        AccountState::Unpublished { .. } => Out::error(
            "unpublished",
            format!(
                "the account in {dir} is not published; run flare create again, or flare link \
                 again if it was linked"
            ),
        ),
        AccountState::Locked => locked(),
        AccountState::DeviceAccessLost { .. } => Out::error(
            "device_access_lost",
            "this device cannot access the server; local data is still on this device",
        ),
        AccountState::Unavailable | AccountState::Ready { .. } => Out::error(
            "unavailable",
            format!("the account in {dir} cannot be opened"),
        ),
    }
}

/// A chat by id, or by a peer name that matches exactly one chat.
pub async fn find_chat(core: &Core, wanted: &str) -> Result<String, Out> {
    let Chats::Ok { chats } = core.chats().await else {
        return Err(failed("could not read the chats"));
    };
    if let Some(chat) = chats.iter().find(|chat| chat.id == wanted) {
        return Ok(chat.id.clone());
    }
    let mut named = chats
        .iter()
        .filter(|chat| chat_name(chat).as_deref() == Some(wanted));
    match (named.next(), named.next()) {
        (Some(chat), None) => Ok(chat.id.clone()),
        (Some(_), Some(_)) => Err(Out::error(
            "ambiguous_chat",
            format!("more than one chat is named {wanted}; use its id"),
        )),
        (None, _) => Err(no_chat(wanted)),
    }
}

pub fn no_chat(wanted: &str) -> Out {
    Out::error("no_chat", format!("no chat {wanted}"))
}

pub fn failed(detail: &str) -> Out {
    Out::error("failed", detail)
}

pub fn unreachable() -> Out {
    Out::error("unreachable", "could not reach the cell; try again")
}

pub fn rate_limited() -> Out {
    Out::error(
        "rate_limited",
        "the cell asked to slow down; try again later",
    )
}

pub fn locked() -> Out {
    Out::error("locked", "the key file cannot be read now")
}
