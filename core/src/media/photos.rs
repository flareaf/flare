//! Native profile photo intake, ordered announcements, and local scheme access
//! (ARCHITECTURE.md §7; docs/guidelines/envelopes.md E1–E3, app.md F2).

mod jpeg;
#[cfg(test)]
mod tests;
mod worker;

use std::fs::File;
use std::io::Read;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::intake::{Completed, IntakeError};
use crate::blob::{BlobRef, crypto, padme};
use crate::clock::unix_millis;
use crate::codec::{sha256, unb64url};
use crate::content::Attachment;
use crate::engine::Core;
use crate::link::address_host;
use crate::outcome::Event;
use crate::session::Failure;
use crate::store::chats::{self, Chat};
use crate::store::{StoreError, photos};

pub(crate) const PROFILE_SLOT: &str = "profile:photo";
pub(crate) const PROFILE_MAX_BYTES: u64 = 98_304;

/// An independent, replayable edit clock. The enclosing profile's stamp belongs to the name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub struct PhotoStamp {
    pub stamp: i64,
    pub event: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SetProfilePhoto {
    Saved,
    Invalid,
    NotFound,
    MediaOff,
    Failed,
}

impl Core {
    /// Consume only a ready intake in the private profile slot. Staging is
    /// ciphertext; the normalized JPEG lives only in the account's SQLCipher store.
    pub async fn set_profile_photo(&self, transfer_id: Option<&str>) -> SetProfilePhoto {
        let saved = self
            .with_session(|session| {
                if !self.media_known() {
                    return Ok(SetProfilePhoto::MediaOff);
                }
                if session.agent.is_some() || session.net.access_lost() {
                    return Err(Failure::State);
                }
                // The attachment GC also holds this lock; do not expose a taken
                // file to its sweep before we have authenticated and read it.
                let jpeg = match transfer_id {
                    None => None,
                    Some(id) => match self.take_profile_jpeg(id) {
                        Ok(jpeg) => Some(Zeroizing::new(jpeg)),
                        Err(outcome) => return Ok(outcome),
                    },
                };
                session.store.tx(|tx| {
                    let version = photos::next_version(tx, unix_millis())?;
                    photos::set_local(
                        tx,
                        &version,
                        jpeg.as_ref().map(|bytes| bytes.as_slice()),
                        true,
                    )?;
                    photos::enqueue_all(tx, true)
                })?;
                Ok(SetProfilePhoto::Saved)
            })
            .await
            .unwrap_or(SetProfilePhoto::Failed);
        if saved == SetProfilePhoto::Saved {
            self.inner.photo_wake.notify_one();
            self.emit(Event::ChatsChanged);
        }
        saved
    }

    fn take_profile_jpeg(&self, id: &str) -> Result<Vec<u8>, SetProfilePhoto> {
        let completed = self
            .inner
            .intakes
            .take(PROFILE_SLOT, &[id.to_owned()])
            .map_err(|error| match error {
                IntakeError::Unknown => SetProfilePhoto::NotFound,
                _ => SetProfilePhoto::Failed,
            })?;
        let file = completed
            .into_iter()
            .next()
            .ok_or(SetProfilePhoto::NotFound)?;
        open_intake(&file)
    }

    /// Resolve a scheme path against the exact photo version in the loaded account.
    pub async fn photo_bytes(&self, chat_id: &str, owner: &str, stamp: &str) -> Option<Vec<u8>> {
        self.with_session(|session| {
            if !self.media_known() || session.agent.is_some() {
                return Ok(None);
            }
            let conn = session.store.conn();
            match (chat_id, owner) {
                ("account", "me") => Ok(photos::local_bytes(conn, stamp)?),
                ("account", _) | (_, "me") => Ok(None),
                _ => Ok(photos::photo_bytes(conn, chat_id, owner, stamp)?),
            }
        })
        .await
        .ok()
        .flatten()
    }

    /// HEAD names the normalized JPEG's size without materializing it in memory.
    pub async fn photo_len(&self, chat_id: &str, owner: &str, stamp: &str) -> Option<u64> {
        self.with_session(|session| {
            if !self.media_known() || session.agent.is_some() {
                return Ok(None);
            }
            let conn = session.store.conn();
            match (chat_id, owner) {
                ("account", "me") => Ok(photos::local_len(conn, stamp)?),
                ("account", _) | (_, "me") => Ok(None),
                _ => Ok(photos::photo_len(conn, chat_id, owner, stamp)?),
            }
        })
        .await
        .ok()
        .flatten()
    }

    /// Recheck a presentation stamp without reading or allocating its JPEG.
    pub async fn photo_is_current(&self, chat_id: &str, owner: &str, stamp: &str) -> bool {
        self.with_session(|session| {
            if !self.media_known() || session.agent.is_some() {
                return Ok(false);
            }
            let conn = session.store.conn();
            let current = match (chat_id, owner) {
                ("account", "me") => photos::local_stamp(conn)?,
                ("account", _) | (_, "me") => None,
                _ => photos::cached_stamp(conn, chat_id, owner)?,
            };
            Ok(current.as_deref() == Some(stamp))
        })
        .await
        .unwrap_or(false)
    }
}

fn open_intake(file: &Completed) -> Result<Vec<u8>, SetProfilePhoto> {
    let len = file.sealed.plain_len;
    if file.meta.media_type != "image/jpeg"
        || len != file.meta.size
        || !(1..=PROFILE_MAX_BYTES).contains(&len)
    {
        return Err(SetProfilePhoto::Invalid);
    }
    let expected = padme::sealed_len(len);
    let mut sealed = Vec::with_capacity(expected as usize);
    File::open(file.staged.path())
        .and_then(|file| file.take(expected + 1).read_to_end(&mut sealed))
        .map_err(|_| SetProfilePhoto::Failed)?;
    if sealed.len() as u64 != expected || sha256(&sealed) != file.sealed.digest {
        return Err(SetProfilePhoto::Invalid);
    }
    let mut jpeg = Zeroizing::new(
        crypto::open_bytes(&sealed, &file.sealed.key).map_err(|_| SetProfilePhoto::Invalid)?,
    );
    if jpeg.len() as u64 != len || !jpeg::normalize(&mut jpeg) {
        return Err(SetProfilePhoto::Invalid);
    }
    Ok(std::mem::take(&mut *jpeg))
}

pub(crate) fn enqueue(conn: &Connection, chat_id: &str) -> Result<(), StoreError> {
    photos::enqueue(conn, chat_id)
}

/// Called only for device-authored MLS profile application messages.
pub(crate) fn receive(
    conn: &Connection,
    chat: &Chat,
    sender: &[u8; 32],
    stamp: Option<&PhotoStamp>,
    attachment: Option<&Attachment>,
) -> Result<bool, StoreError> {
    let Some((version, blob)) = binding(chat, stamp, attachment) else {
        return Ok(false);
    };
    photos::accept(
        conn,
        chat,
        &crate::member_id(sender),
        version,
        blob.as_ref(),
    )
}

/// An authenticated sibling's announcement shares the independent photo clock,
/// but doesn't become a master until the exact relay is validated and opened.
pub(crate) fn receive_own(
    conn: &Connection,
    chat_id: &str,
    stamp: Option<&PhotoStamp>,
    attachment: Option<&Attachment>,
) -> Result<bool, StoreError> {
    let Some(chat) = chats::target_by_id(conn, chat_id)?.filter(|chat| chat.internal) else {
        return Ok(false);
    };
    let Some((version, blob)) = binding(&chat, stamp, attachment) else {
        return Ok(false);
    };
    let prior = photos::local_version(conn)?;
    if prior.as_ref().is_some_and(|held| version < held)
        || !photos::may_receive_local(conn, version)?
        || !photos::accept(conn, &chat, "me", version, blob.as_ref())?
    {
        return Ok(false);
    }
    if prior.as_ref() != Some(version) {
        photos::set_local(conn, version, None, blob.is_none())?;
        if blob.is_none() {
            photos::enqueue_all(conn, false)?;
        }
    }
    Ok(true)
}

fn binding<'a>(
    chat: &Chat,
    version: Option<&'a PhotoStamp>,
    attachment: Option<&Attachment>,
) -> Option<(&'a PhotoStamp, Option<BlobRef>)> {
    let version = version.filter(|version| {
        (1..i64::MAX).contains(&version.stamp)
            && version.event.len() == 22
            && unb64url(&version.event).is_some_and(|bytes| bytes.len() == 16)
    })?;
    let Some(wire) = attachment else {
        return Some((version, None));
    };
    let host = address_host(chat.group_id.as_deref()?)?;
    if wire.media_type != "image/jpeg"
        || !(1..=PROFILE_MAX_BYTES).contains(&wire.size)
        || address_host(&wire.blob_id) != Some(host)
    {
        return None;
    }
    Some((
        version,
        Some(BlobRef {
            blob_id: wire.blob_id.clone(),
            key: super::receive::decode_32(&wire.key)?,
            digest: Some(super::receive::decode_32(&wire.digest)?),
            plain_len: wire.size,
        }),
    ))
}
