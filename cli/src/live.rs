//! The commands that keep core's mailbox loop running while they wait:
//! accept (until the new chat's welcome has left), send (until the message
//! is sent or failed) and listen (until its time is up), driven by core's
//! events as the app's shell is (ARCHITECTURE.md C1, C4; docs/guidelines/
//! app.md F3; docs/guidelines/delivery.md D17; docs/guidelines/text.md T2).

use std::collections::HashSet;
use std::time::Duration;

use flare_core::Draft;
use flare_core::outcome::{Accept, ChatKind, Chats, Event, Message, MessageState, Send};
use tokio::time::{Instant, timeout_at};

use crate::commands::{failed, find_chat, no_chat, rate_limited, ready, unreachable};
use crate::out::{Out, chat_name};
use crate::{Device, Outcome};

/// How long `send` and `accept` wait for the cell before giving up; what
/// is queued stays queued and leaves with the next send or listen.
const SEND_WAIT: Duration = Duration::from_secs(60);
/// How long `listen` waits for its last echoes once its time is up.
const ECHO_WAIT: Duration = Duration::from_secs(15);
const ECHO: &str = "echo: ";

pub async fn accept(device: &mut Device, link: &str) -> Outcome {
    ready(device).await?;
    device.run();
    let (chat_id, started) = match device.core.accept(link).await {
        Accept::Started { chat_id } => (chat_id, true),
        Accept::Existing { chat_id } => (chat_id, false),
        Accept::Own => return Err(Out::error("own", "that is your own invite")),
        Accept::Invalid => return Err(Out::error("invalid", "that is not a Flare invite")),
        Accept::Spent => return Err(Out::error("spent", "that invite has ended")),
        Accept::Unreachable => return Err(unreachable()),
        Accept::RateLimited => return Err(rate_limited()),
        Accept::Failed => return Err(failed("could not accept the invite")),
    };
    // The welcome and this device's profile go out through the outbox.
    let delivered = !started || wait_sent(device, &chat_id).await;
    let Chats::Ok { chats } = device.core.chats().await else {
        return Err(failed("could not read the chats"));
    };
    let Some(chat) = chats.iter().find(|chat| chat.id == chat_id) else {
        return Err(failed("the chat was not stored"));
    };
    device.print.started(chat);
    if delivered {
        Ok(())
    } else {
        Err(not_sent(
            "the chat is started but its welcome is still sending",
        ))
    }
}

/// Waits, up to `SEND_WAIT`, until the outbox holds nothing for the chat;
/// checked on each event and every half second.
pub(crate) async fn wait_sent(device: &mut Device, chat_id: &str) -> bool {
    let deadline = Instant::now() + SEND_WAIT;
    while device.core.sending(chat_id).await {
        if Instant::now() >= deadline {
            return false;
        }
        let tick = (Instant::now() + Duration::from_millis(500)).min(deadline);
        if let Ok(None) = timeout_at(tick, device.events.recv()).await {
            return false;
        }
    }
    true
}

pub async fn send(device: &mut Device, chat: &str, text: &str) -> Outcome {
    ready(device).await?;
    let chat_id = find_chat(&device.core, chat).await?;
    device.run();
    let id = match device.core.send(&chat_id, Draft::from(text)).await {
        Send::Queued { message } => message.id,
        Send::Empty => return Err(Out::error("empty", "the text is empty")),
        Send::TooLong => return Err(Out::error("too_long", "the text is over 8192 bytes")),
        Send::Removed => return Err(cannot_send_in_chat()),
        Send::NotAllowed => return Err(post_not_allowed()),
        Send::NotFound => return Err(no_chat(chat)),
        Send::Failed => return Err(failed("could not queue the message")),
    };
    let deadline = Instant::now() + SEND_WAIT;
    loop {
        let messages = match timeout_at(deadline, device.events.recv()).await {
            Ok(Some(Event::MessagesChanged {
                chat_id: changed,
                messages,
            })) if changed == chat_id => messages,
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => return Err(not_sent("the message is still sending")),
        };
        match settled(&messages, &id) {
            Some(MessageState::Sent) => {
                device.print.print(&Out::Sent { chat: chat_id, id });
                return Ok(());
            }
            Some(_) => return Err(refused("the cell refused the message")),
            None => {}
        }
    }
}

/// The message's state once it is sent or failed.
fn settled(messages: &[Message], id: &str) -> Option<MessageState> {
    messages
        .iter()
        .find(|message| message.id == id)
        .map(|message| match message.state {
            MessageState::Read => MessageState::Sent,
            state => state,
        })
        .filter(|state| matches!(state, MessageState::Sent | MessageState::Failed))
}

fn refused(detail: &str) -> Out {
    Out::error("send_failed", detail)
}

fn cannot_send_in_chat() -> Out {
    Out::error("removed", "you cannot send messages in this chat")
}

fn post_not_allowed() -> Out {
    Out::error("not_allowed", "you cannot post in this group")
}

pub(crate) fn not_sent(detail: &str) -> Out {
    Out::error(
        "not_sent",
        format!("{detail}; it leaves with the next send or listen"),
    )
}

/// What `listen` has already printed or answered.
struct Listening {
    seen: HashSet<String>,
    /// Echoes queued and not yet sent or failed: (chat, message).
    echoes: Vec<(String, String)>,
    echo: bool,
}

pub async fn listen(device: &mut Device, echo: bool, seconds: Option<u64>) -> Outcome {
    ready(device).await?;
    let mut state = Listening {
        seen: HashSet::new(),
        echoes: Vec::new(),
        echo,
    };
    // Core names each message it stores as it stores it, so every received
    // message an event carries is new, including what waited in the mailbox.
    device.run();
    let until = seconds.map(|seconds| Instant::now() + Duration::from_secs(seconds));
    let ends = async {
        match until {
            Some(until) => tokio::time::sleep_until(until).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(ends);
    let interrupted = tokio::signal::ctrl_c();
    tokio::pin!(interrupted);
    loop {
        tokio::select! {
            event = device.events.recv() => match event {
                Some(Event::MessagesChanged { chat_id, messages }) => {
                    heard(device, &mut state, &chat_id, &messages).await;
                }
                Some(_) => {}
                None => break,
            },
            () = &mut ends => break,
            _ = &mut interrupted => return Ok(()),
        }
    }
    state.echo = false;
    let deadline = Instant::now() + ECHO_WAIT;
    while !state.echoes.is_empty() {
        match timeout_at(deadline, device.events.recv()).await {
            Ok(Some(Event::MessagesChanged { chat_id, messages })) => {
                heard(device, &mut state, &chat_id, &messages).await;
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return Err(not_sent("an echo is still sending")),
        }
    }
    Ok(())
}

/// Prints each newly received message, answers it when echoing, and
/// reports each queued echo once it has left.
async fn heard(device: &Device, state: &mut Listening, chat_id: &str, messages: &[Message]) {
    let mut peer = None;
    for message in messages {
        let received = !message.mine && message.state == MessageState::Received;
        if !received && message.system.is_none() {
            continue;
        }
        if !state.seen.insert(message.id.clone()) {
            continue;
        }
        if let Some(line) = &message.system {
            device.print.print(&Out::system(chat_id, line));
            continue;
        }
        let from = if let Some(sender) = &message.sender {
            sender.name.clone()
        } else {
            if peer.is_none() {
                peer = Some(peer_name(device, chat_id).await);
            }
            peer.as_ref().and_then(Clone::clone)
        };
        device.print.print(&Out::Received {
            chat: chat_id.to_owned(),
            from,
            text: message.text.clone(),
        });
        if state.echo && !message.text.starts_with(ECHO) {
            answer(device, state, chat_id, &message.text).await;
        }
    }
    let mut waiting = Vec::new();
    for (chat, id) in std::mem::take(&mut state.echoes) {
        match (chat == chat_id).then(|| settled(messages, &id)).flatten() {
            Some(MessageState::Sent) => device.print.print(&Out::Sent { chat, id }),
            Some(_) => device.print.print(&refused("the cell refused an echo")),
            None => waiting.push((chat, id)),
        }
    }
    state.echoes = waiting;
}

/// The chat's name as `received` shows it.
async fn peer_name(device: &Device, chat_id: &str) -> Option<String> {
    match device.core.chats().await {
        Chats::Ok { chats } => chats
            .iter()
            .find(|chat| chat.id == chat_id && chat.kind == ChatKind::Person)
            .and_then(chat_name),
        Chats::Failed => None,
    }
}

async fn answer(device: &Device, state: &mut Listening, chat_id: &str, text: &str) {
    let draft = Draft {
        text: format!("{ECHO}{text}"),
        ..Draft::default()
    };
    match device.core.send(chat_id, draft).await {
        Send::Queued { message } => state.echoes.push((chat_id.to_owned(), message.id)),
        Send::TooLong => device
            .print
            .print(&Out::error("too_long", "the echo would be over 8192 bytes")),
        Send::Removed => device.print.print(&cannot_send_in_chat()),
        Send::NotAllowed => device.print.print(&post_not_allowed()),
        _ => device
            .print
            .print(&Out::error("failed", "could not queue an echo")),
    }
}
