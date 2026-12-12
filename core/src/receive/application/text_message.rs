//! Receive an authenticated text inside the same transaction as its MLS
//! state and mailbox cursor (delivery.md D2; envelopes.md E1, E4, E6, E11;
//! text.md T2, T5).

use crate::clock::unix_millis;
use crate::credential::Kind;
use crate::outcome::{ChatKind, Event};
use crate::session::{Failure, Session};
use crate::store::account;
use crate::store::chats::Chat;
use crate::store::members::{self, Names};
use crate::store::messages::{self, State};
use crate::text::clean_received_text;

pub(super) struct Incoming {
    pub sender: [u8; 32],
    pub kind: Kind,
    pub id: String,
    pub at: u64,
    pub body: String,
    pub reply_to: Option<String>,
    pub mentions: Vec<String>,
    pub forwarded: bool,
    /// The sender's marker as received (text.md T5): stored with the source
    /// in this transaction, chosen as the grammar only when it is known.
    pub text_format: Option<u8>,
    /// The private build's sender-approved snapshot, as read (E11), and
    /// core's media offer at receipt: kept only from a person's device,
    /// only on an unedited live row and only when it holds against that
    /// row's own text; its image only while media is on.
    #[cfg(feature = "private-link-previews")]
    pub link_preview: (Option<crate::previews::snapshot::LinkPreview>, bool),
}

pub(super) fn receive(
    session: &mut Session,
    chat: Chat,
    seq: u64,
    incoming: Incoming,
) -> Result<Vec<Event>, Failure> {
    let text = clean_received_text(&incoming.body);
    let person = session.agent.is_none();
    let me = session.me();
    let mine = incoming.sender == me;
    let mentioned = !mine && crate::messages::mentions::names_me(&incoming.mentions, &me);
    let stored = session.save(|tx| {
        account::set_since(tx, seq)?;
        if text.is_empty() {
            return Ok(None);
        }
        let Some(stored) = messages::insert_text(
            tx,
            &chat.id,
            messages::Message {
                id: incoming.id,
                mine,
                text,
                at: incoming.at.min(unix_millis()),
                state: if mine { State::Sent } else { State::Received },
                system: None,
                sender: (!mine).then_some(incoming.sender),
                reply_to: incoming
                    .reply_to
                    .filter(|id| crate::history::valid_message_id(id)),
                forwarded: incoming.forwarded,
                edited_at: None,
                edit_event: None,
                retracted: false,
                expires_at: None,
                mentions_me: mentioned,
            },
            incoming.text_format,
        )?
        else {
            return Ok(None);
        };
        if crate::messages::timer::expire_row(tx, &chat.id, &stored)? {
            return Ok(None);
        }
        // A snapshot rides only with a person's live new text and must hold
        // against the row as it now stands: a late original never lands on
        // a winning edit. No lookup, no request (E11).
        #[cfg(feature = "private-link-previews")]
        if let (Some(preview), media) = incoming.link_preview
            && incoming.kind == Kind::Device
            && stored.message.edit_event.is_none()
            && stored.message.edited_at.is_none()
            && !stored.message.retracted
            && let Some(checked) = preview.checked(
                &stored.message.text,
                crate::previews::snapshot::syntax_of(stored.text_format),
                media,
            )
        {
            crate::previews::keep(tx, &chat.id, &stored.message.id, Some(&checked.preview))?;
        }
        let mut names = Names::new();
        if !mine {
            let name = if !person
                || matches!(chat.kind, ChatKind::Group | ChatKind::Agent)
                || incoming.kind == Kind::Agent
            {
                members::name(tx, &chat.id, &incoming.sender)?
            } else {
                chat.name.clone().or_else(|| chat.name_from_invite.clone())
            };
            names.insert(incoming.sender, name);
        }
        crate::chats::message_for(tx, &chat, &stored, &names, &me).map(Some)
    })?;
    Ok(stored.map_or_else(Vec::new, |message| {
        vec![
            Event::MessagesChanged {
                chat_id: chat.id,
                messages: vec![message],
            },
            Event::ChatsChanged,
        ]
    }))
}
