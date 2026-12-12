//! Per-chat notification policy synced only to my devices (wireframes 4.4,
//! 11.1, Q18; ARCHITECTURE.md §5; docs/guidelines/envelopes.md E4).
//!
//! The base level (all, mentions, none) and a timed mute are two settings
//! under keys derived from the same group digest. A client that knows only
//! the base level keeps it; a mute never rewrites it. Whether a mute still
//! silences is read from the clock when an alert would be drawn, so nothing
//! has to run at its deadline.

use rusqlite::Connection;

use super::timer::MAX_CLOCK_AHEAD_MS;
use crate::Core;
use crate::clock::unix_millis;
use crate::codec::sha256;
use crate::outcome::{NotifyLevel, SetMute, SetNotify};
use crate::store::{StoreError, chats, settings};

const PREFIX: &str = "notify_";
const MUTE_PREFIX: &str = "mute_";
const DIGEST_BYTES: usize = 28;
/// The longest a timed mute may run from the moment it was set.
const MAX_MUTE_MS: u64 = 366 * 86_400_000;

/// Own-group settings allow 64 lowercase ASCII bytes, not delivery addresses.
/// The same full delivery address maps to this key on all of my devices.
fn digest_key(prefix: &str, group_id: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = sha256(group_id.as_bytes());
    let mut key = String::with_capacity(prefix.len() + DIGEST_BYTES * 2);
    key.push_str(prefix);
    for &byte in &digest[..DIGEST_BYTES] {
        key.push(char::from(HEX[usize::from(byte >> 4)]));
        key.push(char::from(HEX[usize::from(byte & 15)]));
    }
    key
}

fn key(group_id: &str) -> String {
    digest_key(PREFIX, group_id)
}

pub(crate) fn mute_key(group_id: &str) -> String {
    digest_key(MUTE_PREFIX, group_id)
}

fn has_digest(key: &str, prefix: &str) -> bool {
    key.strip_prefix(prefix).is_some_and(|digest| {
        digest.len() == DIGEST_BYTES * 2
            && digest
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    })
}

pub(crate) fn is_key(key: &str) -> bool {
    has_digest(key, PREFIX)
}

pub(crate) fn is_mute_key(key: &str) -> bool {
    has_digest(key, MUTE_PREFIX)
}

pub(crate) fn parse(value: &str) -> Option<NotifyLevel> {
    match value {
        "all" => Some(NotifyLevel::All),
        "mentions" => Some(NotifyLevel::Mentions),
        "none" => Some(NotifyLevel::None),
        _ => None,
    }
}

/// A mute deadline in Unix milliseconds as canonical decimal; `0` clears.
pub(crate) fn parse_mute(value: &str) -> Option<u64> {
    if value.is_empty()
        || value.len() > 19
        || !value.bytes().all(|b| b.is_ascii_digit())
        || (value.len() > 1 && value.starts_with('0'))
    {
        return None;
    }
    value
        .parse::<u64>()
        .ok()
        .filter(|until| i64::try_from(*until).is_ok())
}

/// A synced mute version this device may keep: dated no further ahead of
/// its own clock than `MAX_CLOCK_AHEAD_MS`, and its deadline at most
/// `MAX_MUTE_MS` past that stamp, so within the same reach of local time. A
/// fast-clocked sibling can neither pin a chat silent past the bound nor
/// outrank a clear written after it.
pub(crate) fn mute_acceptable(value: &str, at: u64, now: u64) -> bool {
    at <= now.saturating_add(MAX_CLOCK_AHEAD_MS)
        && parse_mute(value).is_some_and(|until| until <= at.saturating_add(MAX_MUTE_MS))
}

impl NotifyLevel {
    fn text(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Mentions => "mentions",
            Self::None => "none",
        }
    }

    fn allows(self, mentions_me: bool) -> bool {
        match self {
            Self::All => true,
            Self::Mentions => mentions_me,
            Self::None => false,
        }
    }
}

pub(crate) fn level(conn: &Connection, group_id: Option<&str>) -> Result<NotifyLevel, StoreError> {
    let Some(id) = group_id else {
        return Ok(NotifyLevel::All);
    };
    Ok(settings::get(conn, &key(id))?
        .as_ref()
        .and_then(|(value, _)| parse(value))
        .unwrap_or_default())
}

/// The deadline of a mute still running at `now`; a past or cleared one is none.
pub(crate) fn mute_until(
    conn: &Connection,
    group_id: Option<&str>,
    now: u64,
) -> Result<Option<u64>, StoreError> {
    let Some(id) = group_id else {
        return Ok(None);
    };
    Ok(settings::get(conn, &mute_key(id))?
        .and_then(|(value, _)| parse_mute(&value))
        .filter(|until| *until > now))
}

/// The base level alone: an ask, a held send or a ringing call waits on me,
/// so a timed mute never hides it.
pub(crate) fn should_notify(
    conn: &Connection,
    chat: &chats::Chat,
    mentions_me: bool,
) -> Result<bool, StoreError> {
    if chat.internal || chat.group_id.is_none() || chat.state != chats::ChatState::Active {
        return Ok(false);
    }
    Ok(level(conn, chat.group_id.as_deref())?.allows(mentions_me))
}

/// A message's alert: the base level, then for a new alert (`now`) any mute
/// still running. An update (`None`) silently replaces an alert already
/// shown, so a mute set since it posted leaves no stale text behind.
pub(crate) fn should_alert(
    conn: &Connection,
    chat: &chats::Chat,
    mentions_me: bool,
    now: Option<u64>,
) -> Result<bool, StoreError> {
    if !should_notify(conn, chat, mentions_me)? {
        return Ok(false);
    }
    Ok(match now {
        Some(now) => mute_until(conn, chat.group_id.as_deref(), now)?.is_none(),
        None => true,
    })
}

impl Core {
    pub async fn set_notify(&self, chat_id: &str, level: NotifyLevel) -> SetNotify {
        match self.group_of(chat_id).await {
            Ok(Some(id))
                if self
                    .set_shared_setting(&key(&id), level.text())
                    .await
                    .is_ok() =>
            {
                SetNotify::Ok
            }
            Ok(None) => SetNotify::NotFound,
            _ => SetNotify::Failed,
        }
    }

    /// Silences this chat's message alerts on my devices until `until` (Unix
    /// milliseconds), or ends a mute early with `0`. The base level, unread
    /// counts and read receipts stay as they are. Every call signs and sends
    /// a fresh version, so repeating it re-sends what a sibling refused.
    pub async fn set_chat_mute(&self, chat_id: &str, until: u64) -> SetMute {
        let now = unix_millis();
        if until != 0 && (until <= now || until > now.saturating_add(MAX_MUTE_MS)) {
            return SetMute::Invalid;
        }
        match self.group_of(chat_id).await {
            Ok(Some(id))
                if self
                    .set_mute_setting(&mute_key(&id), &until.to_string())
                    .await
                    .is_ok() =>
            {
                SetMute::Ok
            }
            Ok(None) => SetMute::NotFound,
            _ => SetMute::Failed,
        }
    }

    /// Check a decrypted new incoming message, before creating a local notification.
    pub async fn should_notify(&self, chat_id: &str, mentions_me: bool) -> bool {
        self.with_session(|session| {
            let conn = session.store.conn();
            match chats::by_id(conn, chat_id)? {
                Some(chat) => Ok(should_alert(conn, &chat, mentions_me, Some(unix_millis()))?),
                None => Ok(false),
            }
        })
        .await
        .unwrap_or(false)
    }

    /// The delivery address a chat's settings are keyed by, on every device.
    async fn group_of(&self, chat_id: &str) -> Result<Option<String>, crate::session::Failure> {
        self.with_session(|session| {
            Ok(chats::target_by_id(session.store.conn(), chat_id)?
                .filter(|chat| !chat.internal)
                .and_then(|chat| chat.group_id))
        })
        .await
    }
}

#[cfg(test)]
mod tests;
