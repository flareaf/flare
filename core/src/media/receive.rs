//! Validate every pointer before publishing the media message and its sidecars
//! (docs/guidelines/delivery.md D11–D13; docs/guidelines/envelopes.md E1–E3,
//! E6, E10; docs/guidelines/text.md T1–T3, T5, T6).

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rusqlite::Connection;
use zeroize::Zeroizing;

use crate::blob::{BlobRef, padme};
use crate::content::{Attachment, Media};
use crate::link::address_host;
use crate::outcome::Event;
use crate::store::StoreError;
use crate::store::attachments::{self, Incoming};
use crate::store::chats::Chat;
use crate::store::messages::{self, Message, State, Stored};
use crate::text::clean_received_text;

use super::intake_api::{clean_alt, clean_file_name, safe_encoded};
use super::{MAX_COVER, MAX_FILES, MAX_SEALED, MAX_THUMBNAIL, MAX_WAVEFORM};

pub(crate) struct Author<'a> {
    pub id: String,
    pub sender: &'a [u8; 32],
    pub state: State,
    pub at: u64,
    /// The caption's marker as sent (text.md T5); kept only with a caption.
    pub text_format: Option<u8>,
}

/// Called in the same transaction as the MLS state and mailbox cursor.
pub(crate) fn store(
    conn: &Connection,
    chat: &Chat,
    author: Author<'_>,
    media: Media,
) -> Result<Option<Stored>, StoreError> {
    store_for(conn, chat, None, author, media)
}

/// [`store`] on a device that knows its own key, so a long form that names
/// it marks the message as mentioning it (E10).
fn store_for(
    conn: &Connection,
    chat: &Chat,
    me: Option<&[u8; 32]>,
    author: Author<'_>,
    media: Media,
) -> Result<Option<Stored>, StoreError> {
    let mine = author.state != State::Received;
    if !(1..=MAX_FILES).contains(&media.attachments.len()) {
        return Ok(None);
    }
    let claimed = claims_long_form(&media, author.text_format);
    // Only an accepted long form that is no forward names anyone (E10).
    let named = !mine
        && claimed
        && !media.forwarded
        && me.is_some_and(|me| crate::messages::mentions::names_me(&media.mentions, me));
    let Some(mut files) = media
        .attachments
        .into_iter()
        .map(validate)
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    let caption = media
        .caption
        .as_deref()
        .map_or_else(String::new, clean_received_text);
    let text_format = author.text_format.filter(|_| !caption.is_empty());
    let accepted = claimed && !caption.is_empty();
    if let [only] = files.as_mut_slice() {
        only.long_form = accepted;
    }
    let mentions_me = named && accepted;
    let mut stored = messages::insert_text(
        conn,
        &chat.id,
        Message {
            id: author.id,
            mine,
            text: caption,
            at: author.at,
            state: author.state,
            system: None,
            sender: (!mine).then_some(*author.sender),
            reply_to: media
                .reply_to
                .filter(|id| crate::history::valid_message_id(id)),
            forwarded: media.forwarded,
            edited_at: None,
            edit_event: None,
            retracted: false,
            expires_at: None,
            mentions_me,
        },
        text_format,
    )?;
    if let Some(stored) = &mut stored {
        if crate::messages::timer::expire_row(conn, &chat.id, stored)? {
            return Ok(None);
        }
        // A row promoted from the archive may already hold its files (a
        // restored history row): keep them, so its live delivery never
        // inserts them twice.
        if !attachments::has_any(conn, &chat.id, &stored.message.id)? {
            attachments::insert(conn, &chat.id, &stored.message.id, author.at, &files)?;
        }
        stored.has_attachments = true;
    }
    Ok(stored)
}

pub(crate) fn notice(
    conn: &Connection,
    chat: &Chat,
    me: &[u8; 32],
    author: Author<'_>,
    media: Media,
) -> Result<Vec<Event>, StoreError> {
    let Some(stored) = store_for(conn, chat, Some(me), author, media)? else {
        return Ok(Vec::new());
    };
    let sender = stored.message.sender;
    let mut names = crate::store::members::Names::new();
    if let Some(key) = sender {
        names.insert(key, crate::store::members::name(conn, &chat.id, &key)?);
    }
    let message = crate::chats::message_for(conn, chat, &stored, &names, me)?;
    Ok(vec![
        Event::MessagesChanged {
            chat_id: chat.id.clone(),
            messages: vec![message],
        },
        Event::ChatsChanged,
    ])
}

fn validate(wire: Attachment) -> Option<Incoming> {
    let wire_key = Zeroizing::new(wire.key);
    if wire.size > MAX_SEALED {
        return None;
    }
    let sealed_len = padme::sealed_len(wire.size);
    if sealed_len == 0 || sealed_len > MAX_SEALED || !safe_type(&wire.media_type) {
        return None;
    }
    let gone = address_host(&wire.blob_id).is_none();
    let name = match wire.name {
        None => None,
        Some(raw) => Some(clean_file_name(&raw)?),
    };
    let digest = decode_32(&wire.digest)?;
    let key = decode_32(&wire_key)?;
    // An unusable description is dropped; the picture it describes stays.
    let alt = wire
        .alt
        .and_then(|alt| clean_alt(&wire.media_type, &alt).ok().flatten());
    // A PDF's page count and cover, each dropped alone when out of range;
    // on any other file they mean nothing (E10).
    let pdf = wire.document.filter(|_| {
        crate::document::Kind::of(&wire.media_type) == Some(crate::document::Kind::Pdf)
    });
    let pages = pdf
        .as_ref()
        .and_then(|meta| meta.pages)
        .filter(|pages| (1..=u64::from(crate::document::pdf::MAX_PDF_PAGES)).contains(pages))
        .and_then(|pages| u32::try_from(pages).ok());
    let cover = pdf
        .and_then(|meta| meta.cover)
        .filter(|cover| safe_encoded(cover, MAX_COVER));
    let progressive = progressive(&wire.media_type, sealed_len, wire.progressive_v1.as_deref());
    Some(Incoming {
        gone,
        blob: BlobRef {
            blob_id: wire.blob_id,
            digest: Some(digest),
            key,
            plain_len: wire.size,
        },
        media_type: wire.media_type,
        name,
        width: wire.width,
        height: wire.height,
        duration_ms: wire.duration_ms,
        waveform: wire
            .waveform
            .filter(|value| safe_encoded(value, MAX_WAVEFORM)),
        thumbnail: wire
            .thumbnail
            .filter(|value| safe_encoded(value, MAX_THUMBNAIL)),
        alt,
        sealed_len,
        long_form: false,
        pages,
        cover,
        progressive,
    })
}

/// An MP4's verified-prefix commitments (E12), checked against the
/// pointer's own stream length before anything is decoded; anything else
/// is no commitment, and the file plays once it is whole.
#[cfg(feature = "progressive-video")]
fn progressive(media_type: &str, sealed_len: u64, text: Option<&str>) -> Option<Vec<u8>> {
    let text = text.filter(|_| media_type.eq_ignore_ascii_case(super::progressive::MP4))?;
    crate::blob::segments::Commitments::decode(text, sealed_len)
        .map(|commitments| commitments.as_bytes().to_vec())
}

/// A build without verified-prefix playback reads pointers as older ones do.
#[cfg(not(feature = "progressive-video"))]
fn progressive(_: &str, _: u64, _: Option<&str>) -> Option<Vec<u8>> {
    None
}

/// The long form's conditions (E10): one `text/markdown` file whose meta
/// claims it, under a v1 caption with words. Anything else is ordinary
/// media, never a lost message.
fn claims_long_form(media: &Media, text_format: Option<u8>) -> bool {
    let [only] = media.attachments.as_slice() else {
        return false;
    };
    only.document.as_ref().is_some_and(|meta| meta.long_form)
        && only
            .media_type
            .eq_ignore_ascii_case(crate::document::MARKDOWN)
        && text_format == Some(1)
        && media
            .caption
            .as_deref()
            .is_some_and(|caption| !caption.trim().is_empty())
}

pub(super) fn decode_32(text: &str) -> Option<[u8; 32]> {
    if text.len() != 43 {
        return None;
    }
    let mut bytes = Zeroizing::new([0; 32]);
    (URL_SAFE_NO_PAD.decode_slice(text, &mut *bytes).ok()? == bytes.len()).then_some(*bytes)
}

pub(crate) fn safe_type(text: &str) -> bool {
    let token = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&c))
    };
    text.len() <= 127
        && text
            .split_once('/')
            .is_some_and(|(family, subtype)| token(family) && token(subtype))
}

#[cfg(test)]
mod pdf_tests;
#[cfg(test)]
mod tests;
