//! Chat and timeline presentation data (docs/guidelines/app.md F3, F6;
//! docs/guidelines/envelopes.md E3; docs/guidelines/text.md T4, T5;
//! wireframes 2.4, 4.4, 11.6).

use crate::agents::{agent_panel, asks, consent_gate};
use crate::member_id;
use crate::outcome::{
    ChatKind, ChatState, ChatSummary, Composer, LastMessage, Message, MessageState, Sender,
    SystemLine, Verification,
};
use crate::session::{Failure, Session};
use crate::store::StoreError;
use crate::store::chats::{Chat, ChatState as StoredChatState};
use crate::store::members::{self, Names};
use crate::store::messages::{AgentLine, Cursor, State, Stored, System};
use rusqlite::Connection;

pub(crate) fn title(chat: &Chat) -> Option<&str> {
    chat.name.as_deref().or(chat.name_from_invite.as_deref())
}

pub(crate) fn composer(chat: &Chat) -> Composer {
    match chat.state {
        StoredChatState::Removed | StoredChatState::Stranded | StoredChatState::Superseded => {
            Composer::Removed
        }
        StoredChatState::Leaving => Composer::Leaving,
        StoredChatState::Active if !chat.can_post => Composer::AdminsOnly,
        StoredChatState::Active => Composer::Open,
    }
}

pub(crate) fn summary(session: &Session, chat: &Chat) -> Result<ChatSummary, Failure> {
    let mut composer = composer(chat);
    let engagement = crate::engagement::summary(session.store.conn(), chat, &mut composer)?;
    if matches!(composer, Composer::Open | Composer::AdminsOnly) {
        let contacts = crate::handles::gate::waiting(session, chat)?;
        if !contacts.is_empty() {
            composer = Composer::HeldForKeyChange { contacts };
        } else {
            let agents = consent_gate::waiting(session, chat)?;
            if !agents.is_empty() {
                composer = Composer::NeedsConsent { agents };
            }
        }
    }
    let can_read = session
        .agent
        .as_ref()
        .is_none_or(|host| host.can_read(chat));
    let photo_stamp = if session.agent.is_none()
        && chat.kind == ChatKind::Person
        && let Some(owner) = chat.contact_id.as_deref()
    {
        crate::store::photos::cached_stamp(session.store.conn(), &chat.id, owner)?
    } else {
        None
    };
    Ok(ChatSummary {
        id: chat.id.clone(),
        state: match chat.state {
            StoredChatState::Active => ChatState::Active,
            StoredChatState::Removed | StoredChatState::Superseded => ChatState::Removed,
            StoredChatState::Stranded => ChatState::Stranded,
            StoredChatState::Leaving => ChatState::Leaving,
        },
        composer,
        kind: chat.kind,
        people: if chat.kind == ChatKind::Person {
            2
        } else {
            chat.people
        },
        agents: chat.agents,
        contact_id: chat.contact_id.clone(),
        verification: chat.contact_id.as_ref().map(|_| {
            Verification::for_contact(chat.verified, chat.auto_verified, chat.key_changed)
        }),
        key_change_seen: chat.key_change_seen,
        name: chat.name.clone(),
        name_from_invite: chat.name_from_invite.clone(),
        group_photo: chat.group_photo.clone(),
        photo_stamp,
        last: chat
            .last
            .as_ref()
            .filter(|_| can_read)
            .map(|last| LastMessage {
                text: last.text.clone(),
                at: last.at,
                mine: last.mine,
                retracted: last.retracted,
            }),
        unread: if can_read { chat.unread } else { 0 },
        unread_mention: can_read && !chat.internal && chat.unread_mention,
        // The person's own device state, never an agent's view of the chat.
        draft: session.agent.is_none() && chat.has_draft,
        timer: chat.timer,
        notify: crate::messages::notify::level(session.store.conn(), chat.group_id.as_deref())?,
        mute_until: crate::messages::notify::mute_until(
            session.store.conn(),
            chat.group_id.as_deref(),
            crate::clock::unix_millis(),
        )?,
        updated_at: chat.updated_at,
        engagement,
    })
}

/// Resolve historical senders even after they left the group. A person chat
/// already has the peer's name on its row; no second query is needed.
pub(crate) fn names(conn: &Connection, chat: &Chat) -> Result<Names, StoreError> {
    if matches!(chat.kind, ChatKind::Group | ChatKind::Agent) {
        return members::names(conn, &chat.id);
    }
    let mut names = Names::new();
    if let Some(key) = chat
        .peer_identity
        .as_deref()
        .and_then(|key| key.try_into().ok())
    {
        names.insert(key, title(chat).map(str::to_owned));
    }
    Ok(names)
}

pub(crate) fn page_messages(
    session: &Session,
    chat: &Chat,
    page: &[Stored],
    names: &Names,
) -> Result<Vec<Message>, StoreError> {
    page_messages_at(session, chat, page, names, crate::clock::unix_millis())
}

/// A page decorated at one expiry cutoff: a quote due by `now` shows nothing.
pub(crate) fn page_messages_at(
    session: &Session,
    chat: &Chat,
    page: &[Stored],
    names: &Names,
    now: u64,
) -> Result<Vec<Message>, StoreError> {
    let conn = session.store.conn();
    let me = session.me();
    let has_agents = members::has_agent_history(conn, &chat.id)?;
    let has_asks = asks::has_asks(conn, &chat.id)?;
    let mut badges = std::collections::HashMap::new();
    let mut rendered = page
        .iter()
        .map(|stored| {
            let mut message = message(stored, names, &me);
            if has_agents
                && let (Some(key), Some(from)) = (stored.message.sender, &mut message.sender)
            {
                let badge = match badges.entry(key) {
                    std::collections::hash_map::Entry::Occupied(held) => held.into_mut(),
                    std::collections::hash_map::Entry::Vacant(place) => {
                        place.insert(agent_panel::historical_badge(conn, chat, &me, &key)?)
                    }
                };
                if let Some(badge) = badge {
                    from.name = Some(badge.label.clone());
                    from.agent = Some(Box::new(badge.clone()));
                }
            }
            if has_asks {
                message.ask = asks::view(conn, chat, &message.id, &me)?.map(Box::new);
            }
            if stored.has_attachments {
                message.attachments =
                    crate::store::attachments::views(conn, &chat.id, &message.id)?;
            }
            if stored.has_card {
                message.card = card(conn, chat, &message.id, now)?;
            }
            text(conn, chat, stored, &mut message)?;
            Ok(message)
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    crate::messages::decorate(conn, chat, &me, names, &mut rendered, now)?;
    Ok(rendered)
}

/// Repaint a single stored message after a send, retry or answer changes it.
pub(crate) fn message_for(
    conn: &Connection,
    chat: &Chat,
    stored: &Stored,
    names: &Names,
    me: &[u8; 32],
) -> Result<Message, StoreError> {
    let now = crate::clock::unix_millis();
    let mut rendered = message(stored, names, me);
    if rendered.system.is_none() {
        rendered.ask = asks::view(conn, chat, &rendered.id, me)?.map(Box::new);
    }
    if stored.has_attachments {
        rendered.attachments = crate::store::attachments::views(conn, &chat.id, &rendered.id)?;
    }
    if stored.has_card {
        rendered.card = card(conn, chat, &rendered.id, now)?;
    }
    text(conn, chat, stored, &mut rendered)?;
    if let (Some(key), Some(from)) = (stored.message.sender, &mut rendered.sender)
        && let Some(badge) = agent_panel::historical_badge(conn, chat, me, &key)?
    {
        from.name = Some(badge.label.clone());
        from.agent = Some(Box::new(badge));
    }
    crate::messages::decorate(
        conn,
        chat,
        me,
        names,
        std::slice::from_mut(&mut rendered),
        now,
    )?;
    crate::messages::receipts::state_of(conn, chat, me, std::slice::from_mut(&mut rendered))?;
    Ok(rendered)
}

/// Link runs and formatted blocks only on prose a person reads as text:
/// never a notice, an ask, a contact card or a deleted message. The mode
/// comes from the row's own marker and its authenticated sender (T5).
fn text(
    conn: &Connection,
    chat: &Chat,
    stored: &Stored,
    message: &mut Message,
) -> Result<(), StoreError> {
    if message.system.is_none() && !message.retracted && message.ask.is_none() && !stored.has_card {
        let view = crate::media::index::text_view(
            conn,
            (&chat.id, &message.id),
            stored.message.sender.as_ref(),
            &message.text,
            stored.message.edit_event.as_deref(),
            stored.text_format,
        )?;
        message.text_mode = view.mode;
        message.links = view.links;
        message.blocks = view.blocks;
        message.text_format = crate::text::format::TextFormat::known(stored.text_format);
        if stored.message.mine && stored.message.state == State::Failed {
            message.revision =
                crate::store::outbox::dispatch::revisable(conn, &chat.id, &message.id)?;
        }
    }
    Ok(())
}

/// A card as of `now`, the same cutoff that selected its message.
fn card(
    conn: &Connection,
    chat: &Chat,
    id: &str,
    now: u64,
) -> Result<Option<Box<crate::outcome::CardView>>, StoreError> {
    crate::store::cards::view(conn, &chat.id, id, now).map(|card| card.map(Box::new))
}

pub(crate) fn message(stored: &Stored, names: &Names, me: &[u8; 32]) -> Message {
    let source = &stored.message;
    let sender = |key: &[u8; 32]| Sender {
        id: member_id(key),
        name: names.get(key).and_then(|name| name.clone()),
        agent: None,
    };
    let actor = |key: &[u8; 32]| (key != me).then(|| sender(key));
    let agent_sender = |agent: &AgentLine| Sender {
        id: member_id(&agent.key),
        name: Some(agent.label.clone()),
        agent: None,
    };
    Message {
        id: source.id.clone(),
        mine: source.mine,
        text: source.text.clone(),
        at: source.at,
        expires_at: source.expires_at,
        mentions_me: source.mentions_me,
        attachments: Vec::new(),
        links: Vec::new(),
        text_mode: crate::outcome::TextMode::Literal,
        blocks: Vec::new(),
        text_format: None,
        card: None,
        state: match source.state {
            State::Sending => MessageState::Sending,
            State::Sent => MessageState::Sent,
            State::Failed => MessageState::Failed,
            State::Received => MessageState::Received,
        },
        read_at: None,
        system: source
            .system
            .as_ref()
            .map(|system| match system {
                System::Removed => SystemLine::Removed,
                System::Reset => SystemLine::Reset,
                System::Rejoined => SystemLine::Rejoined,
                System::DeviceJoined { identity } => SystemLine::DeviceJoined {
                    identity: member_id(identity),
                    member: actor(identity),
                },
                System::GroupCreated { by, name } => SystemLine::GroupCreated {
                    by: actor(by),
                    name: name.clone(),
                },
                System::MemberAdded { by, members } => SystemLine::MemberAdded {
                    by: actor(by),
                    members: members.iter().map(sender).collect(),
                },
                System::MemberRemoved { by, members } => SystemLine::MemberRemoved {
                    by: actor(by),
                    members: members.iter().map(sender).collect(),
                },
                System::MemberLeft { member } => SystemLine::MemberLeft {
                    member: sender(member),
                },
                System::GroupRenamed { by, name } => SystemLine::GroupRenamed {
                    by: actor(by),
                    name: name.clone(),
                },
                System::SettingsChanged { by } => SystemLine::SettingsChanged { by: actor(by) },
                System::TimerSet { by, seconds } => SystemLine::TimerSet {
                    by: actor(by),
                    seconds: *seconds,
                },
                System::AgentProposed { by, agent, until } => SystemLine::AgentProposed {
                    by: actor(by),
                    agent: agent_sender(agent),
                    until: *until,
                },
                System::AgentAdded { by, agent, until } => SystemLine::AgentAdded {
                    by: actor(by),
                    agent: agent_sender(agent),
                    until: *until,
                },
                System::AgentRemoved { by, agent } => SystemLine::AgentRemoved {
                    by: actor(by),
                    agent: agent_sender(agent),
                },
                System::AgentsForbidden { by, removed } => SystemLine::AgentsForbidden {
                    by: actor(by),
                    removed: removed.iter().map(agent_sender).collect(),
                },
                System::EngagementOpener { agent, text } => SystemLine::EngagementOpener {
                    agent: agent_sender(agent),
                    text: text.clone(),
                },
                System::EngagementClosed { agents } => SystemLine::EngagementClosed {
                    agents: agents.iter().map(agent_sender).collect(),
                },
                System::ChangeNotAllowed { change } => {
                    SystemLine::ChangeNotAllowed { change: *change }
                }
                System::Refused { code, change } => SystemLine::Refused {
                    code: code.clone(),
                    change: *change,
                },
                System::CallMissed { video } => SystemLine::CallMissed { video: *video },
                System::CallNoAnswer { video } => SystemLine::CallNoAnswer { video: *video },
                System::CallDeclined { by_me } => SystemLine::CallDeclined { by_me: *by_me },
                System::CallEnded { video, seconds } => SystemLine::CallEnded {
                    video: *video,
                    seconds: *seconds,
                },
                System::CallFailed => SystemLine::CallFailed,
            })
            .map(Box::new),
        sender: source.sender.as_ref().map(sender),
        ask: None,
        reply_to: source
            .reply_to
            .as_ref()
            .filter(|_| !source.retracted)
            .map(|id| crate::outcome::ReplyTo {
                id: id.clone(),
                author: None,
                mine: false,
                text: None,
                retracted: false,
                text_version: None,
            }),
        forwarded: source.forwarded,
        reactions: Vec::new(),
        pinned: false,
        revision: None,
        text_version: (source.mine && source.system.is_none()).then_some(stored.text_version),
        edited: source.edited_at.is_some(),
        edited_at: source.edited_at,
        retracted: source.retracted,
        order: stored.rowid,
        cursor: Cursor::of(stored).text(),
    }
}
