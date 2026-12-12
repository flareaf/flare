//! Apply a device's encrypted profile with its original ordering stamp
//! (ARCHITECTURE.md D4; delivery.md D2; envelopes.md E4; text.md T1).

use crate::content::Profile;
use crate::groups::apply::reach_counts;
use crate::outcome::{ChatKind, Event};
use crate::session::{Failure, Session};
use crate::store::{
    account,
    chats::{Chat, ChatState},
    contacts, profiles,
};
use crate::text::clean_name;
use crate::tokens::ContactToken;

pub(super) fn receive(
    session: &mut Session,
    chat: Chat,
    seq: u64,
    sender: &[u8; 32],
    message_id: &str,
    at: u64,
    profile: Profile,
) -> Result<(Vec<Event>, bool), Failure> {
    let person = session.agent.is_none();
    let peer = person && reach_counts(&chat, sender);
    let photo_from_peer =
        person && sender != &session.identity && (peer || chat.kind == ChatKind::Group);
    session.save(|tx| {
        account::set_since(tx, seq)?;
        let photo_changed = photo_from_peer
            && crate::media::photos::receive(
                tx,
                &chat,
                sender,
                profile.photo_stamp.as_ref(),
                profile.photo.as_deref(),
            )?;
        let changed = || {
            if photo_changed {
                vec![Event::ChatsChanged]
            } else {
                Vec::new()
            }
        };
        let Some(stamp) = profiles::Stamp::checked(profile.versioned, at, message_id) else {
            return Ok((changed(), false));
        };
        if chat.kind == ChatKind::Group || !person && chat.kind == ChatKind::Agent {
            let mut events = changed();
            if profiles::member(tx, &chat.id, sender, &profile.name, stamp)? {
                // The host's `joined` waits for the person's name.
                if !person {
                    crate::engagement::host_events::joined(tx, &chat, false)?;
                }
                events.push(Event::MembersChanged { chat_id: chat.id });
            }
            return Ok((events, false));
        }
        if let Some(name) = clean_name(&profile.name).filter(|_| peer)
            && profiles::direct(tx, &chat.id, sender, &name, stamp)?
        {
            let wake = contacts::set_name(tx, sender, &chat.id, &name)?
                && crate::own::contact_changed(tx, sender)?;
            Ok((vec![Event::ChatsChanged], wake))
        } else {
            Ok((changed(), false))
        }
    })
}

pub(super) fn receive_reach(
    session: &mut Session,
    chat: &Chat,
    peer: Option<&[u8; 32]>,
    seq: u64,
    contact_token: &str,
    generation: u64,
) -> Result<(Vec<Event>, bool), Failure> {
    let token = peer
        .filter(|_| chat.state == ChatState::Active)
        .and_then(|_| ContactToken::parse(contact_token));
    let trusted = match (peer, token) {
        (Some(peer), Some(token)) => {
            let account = session.account()?;
            (account.cells.contains(&token.host)
                || account.cells.is_empty() && token.host == account.cell_host)
                .then_some(peer)
        }
        _ => None,
    };
    session.save(|tx| {
        account::set_since(tx, seq)?;
        if let Some(peer) = trusted {
            // A finite drain can see an upgraded chat before run adopts it.
            contacts::remember(tx, peer, &chat.id)?;
            if contacts::set_reach(tx, peer, &chat.id, contact_token, generation)? {
                return Ok((
                    vec![Event::ChatsChanged],
                    crate::own::contact_changed(tx, peer)?,
                ));
            }
        }
        Ok((Vec::new(), false))
    })
}
