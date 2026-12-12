//! A held file links the copy its agent sent the sponsor to open: only the
//! room's own agent, in its own private room, naming its own held send,
//! with the same name, type and size as the message stored under that id
//! (ARCHITECTURE.md §6; agents.md A1; envelopes.md E2, E4).

use openmls::prelude::MlsGroup;
use rusqlite::Connection;

use super::own_agent;
use crate::agents::held_preview;
use crate::agents::outcome::FileLine;
use crate::content::Media;
use crate::credential::Kind;
use crate::outcome::Event;
use crate::store::chats::Chat;
use crate::store::{StoreError, agent_activity};

/// What a media message claims to be the review copy of, read before the
/// message is stored.
pub(crate) struct Claim {
    author: [u8; 32],
    host_id: String,
    message_id: String,
    blob_id: String,
}

/// `author` is the subject key of the message's leaf, which an agent's
/// stored messages name as their sender.
pub(crate) fn claim(
    kind: Kind,
    author: &[u8; 32],
    message_id: &str,
    review_of: Option<String>,
    media: &Media,
) -> Option<Claim> {
    let host_id = review_of.filter(|id| kind == Kind::Agent && !id.is_empty())?;
    let [attachment] = media.attachments.as_slice() else {
        return None;
    };
    held_preview::file(attachment.clone())?;
    Some(Claim {
        author: *author,
        host_id,
        message_id: message_id.to_owned(),
        blob_id: attachment.blob_id.clone(),
    })
}

/// In the transaction that received the message, after it was stored or
/// ignored; its events pass through, joined by a change to what needs the
/// sponsor. `events` is what storing it gave: none when the envelope was
/// ignored as a duplicate, whose claim then counts for nothing, even over
/// the very same file. The row must be this agent's one file under the
/// claimed blob; its name, type and size are the stored ones.
pub(crate) fn arrived(
    conn: &Connection,
    chat: &Chat,
    group: &MlsGroup,
    me: &[u8; 32],
    claim: Option<Claim>,
    mut events: Vec<Event>,
) -> Result<Vec<Event>, StoreError> {
    let Some(claim) = claim.filter(|_| !events.is_empty()) else {
        return Ok(events);
    };
    let Some((agent, _)) = own_agent(conn, chat, group, me)? else {
        return Ok(events);
    };
    if agent.key != claim.author {
        return Ok(events);
    }
    let stored = agent_activity::stored_copy(
        conn,
        &chat.id,
        &claim.message_id,
        &claim.author,
        &claim.blob_id,
    )?;
    let Some((name, media_type, size)) = stored else {
        return Ok(events);
    };
    // Cleaned as the hold's own name was (`FileDraft::new`), so a long
    // title keeps its `.md` on both sides and the copy links to its hold.
    let file = FileLine {
        name: name
            .as_deref()
            .and_then(crate::media::clean_file_name)
            .unwrap_or_else(|| "File".into()),
        media_type,
        size,
    };
    if agent_activity::review_arrived(conn, &chat.id, &claim.host_id, &claim.message_id, &file)? {
        events.push(Event::NeedsYouChanged);
    }
    Ok(events)
}
