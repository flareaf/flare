//! View invalidation for authenticated shared settings across this account
//! (ARCHITECTURE.md D5; docs/guidelines/app.md F6, envelopes.md E4).

use rusqlite::Connection;

use crate::content::SyncSetting;
use crate::messages::{notify, privacy};
use crate::outcome::Event;
use crate::store::{StoreError, settings};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SettingImpact {
    Privacy,
    Chats,
}

impl SettingImpact {
    pub(super) fn event(self) -> Event {
        match self {
            Self::Privacy => Event::PrivacyChanged,
            Self::Chats => Event::ChatsChanged,
        }
    }
}

/// Hosted backups' settings. A 1.0.x sibling may still sync them; they are
/// dropped before storage, so linked history never forwards them either.
const RETIRED: [&str; 3] = ["backup_device", "backup_enabled", "backup_media"];

pub(super) fn valid_value(key: &str, value: &str) -> bool {
    if RETIRED.contains(&key) {
        false
    } else if privacy::is_privacy_key(key) {
        privacy::valid_value(key, value)
    } else if notify::is_mute_key(key) {
        notify::parse_mute(value).is_some()
    } else {
        !notify::is_key(key) || notify::parse(value).is_some()
    }
}

pub(super) fn impact(key: &str, previous: Option<&str>, value: &str) -> Option<SettingImpact> {
    if privacy::is_privacy_key(key) {
        privacy::effective_value_changed(key, previous, value).then_some(SettingImpact::Privacy)
    } else if notify::is_key(key) {
        let previous = previous.and_then(notify::parse).unwrap_or_default();
        (Some(previous) != notify::parse(value)).then_some(SettingImpact::Chats)
    } else if notify::is_mute_key(key) {
        let previous = previous.and_then(notify::parse_mute).unwrap_or(0);
        (Some(previous) != notify::parse_mute(value)).then_some(SettingImpact::Chats)
    } else {
        None
    }
}

/// Merge an already verified exact writer/version; stale updates never repaint.
pub(crate) fn merge_setting(
    conn: &Connection,
    key: &str,
    setting: &SyncSetting,
    writer: &[u8; 32],
) -> Result<Option<SettingImpact>, StoreError> {
    merge_setting_at(conn, key, setting, writer, crate::clock::unix_millis())
}

/// A mute version dated beyond this device's clock allowance, or whose
/// deadline runs further than a set allows, is never stored: it could
/// neither outrank a later clear nor keep a chat silent past the bound. An
/// older version never replaces a newer one, so a replay cannot revive one.
fn merge_setting_at(
    conn: &Connection,
    key: &str,
    setting: &SyncSetting,
    writer: &[u8; 32],
    now: u64,
) -> Result<Option<SettingImpact>, StoreError> {
    if !valid_value(key, &setting.value)
        || (notify::is_mute_key(key) && !notify::mute_acceptable(&setting.value, setting.at, now))
    {
        return Ok(None);
    }
    let effect = if privacy::is_privacy_key(key) || notify::is_key(key) || notify::is_mute_key(key)
    {
        let previous = settings::get(conn, key)?;
        impact(
            key,
            previous.as_ref().map(|(value, _)| value.as_str()),
            &setting.value,
        )
    } else {
        None
    };
    Ok(settings::put(conn, key, setting, writer)?
        .then_some(effect)
        .flatten())
}

#[cfg(test)]
mod tests;
