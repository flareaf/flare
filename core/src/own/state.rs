//! The account's own application outbox and local presentation (D12,
//! docs/guidelines/delivery.md D2 and envelopes.md E2).

use rusqlite::{Connection, OptionalExtension, params};

use crate::clock::{unix_millis, unix_seconds};
use crate::codec::{new_id, unb64url};
use crate::content::{Body, Envelope, Sync, SyncBlock, SyncContact};
use crate::engine::Core;
use crate::outcome::{DismissNotice, Notices, SharedSettingError};
use crate::session::Failure;
use crate::store::{StoreError, contacts::shared, notices, outbox, settings};

use super::setting_effect;
use super::signed_setting::{sign, valid};

pub(crate) fn write_setting(
    conn: &Connection,
    key: &str,
    value: &str,
    credential: &[u8],
    device: &ed25519_dalek::SigningKey,
) -> Result<(bool, Option<setting_effect::SettingImpact>), StoreError> {
    let previous = settings::get(conn, key)?;
    if previous
        .as_ref()
        .is_some_and(|(held, at)| *at > 0 && held == value)
    {
        return Ok((false, None));
    }
    let now = i64::try_from(unix_millis()).map_err(|_| StoreError::Db)?;
    let at = match &previous {
        Some((_, last)) => now.max(last.checked_add(1).ok_or(StoreError::Db)?),
        None => now,
    } as u64;
    let signed = Signing { credential, device };
    publish(conn, key, value, previous, (at, false), signed)
}

/// Signs and sends a new version even when the stored value is the same, so
/// asking again re-sends it. `now` is the cell-corrected clock in Unix
/// milliseconds. A stored version dated more than siblings' allowance past
/// it can only be this device's own, written while its clock ran ahead and
/// refused by every sibling; it is replaced, not outranked, so the new
/// version carries a time siblings accept.
///
/// Residual: while this device's clock runs ahead and it has not yet seen
/// the cell's time, siblings refuse what it signs, yet the change holds
/// here and the call succeeds. Asking again once the clock, or the cell
/// offset, is right sends a version they accept.
pub(crate) fn write_fresh_setting(
    conn: &Connection,
    key: &str,
    value: &str,
    now: u64,
    credential: &[u8],
    device: &ed25519_dalek::SigningKey,
) -> Result<(bool, Option<setting_effect::SettingImpact>), StoreError> {
    let previous = settings::get(conn, key)?;
    let now = i64::try_from(now).map_err(|_| StoreError::Db)?;
    let ahead = now.saturating_add(crate::messages::timer::MAX_CLOCK_AHEAD_MS as i64);
    let (at, replace) = match &previous {
        Some((_, last)) if *last > ahead => (now, true),
        Some((_, last)) => (now.max(last.checked_add(1).ok_or(StoreError::Db)?), false),
        None => (now, false),
    };
    let signed = Signing { credential, device };
    publish(conn, key, value, previous, (at as u64, replace), signed)
}

struct Signing<'a> {
    credential: &'a [u8],
    device: &'a ed25519_dalek::SigningKey,
}

/// Stores the signed version (`replace` overrides order) and queues it.
fn publish(
    conn: &Connection,
    key: &str,
    value: &str,
    previous: Option<(String, i64)>,
    (at, replace): (u64, bool),
    signed: Signing<'_>,
) -> Result<(bool, Option<setting_effect::SettingImpact>), StoreError> {
    let impact =
        setting_effect::impact(key, previous.as_ref().map(|(held, _)| held.as_str()), value);
    let version = sign(key, value, at, signed.credential, signed.device);
    let writer = signed.device.verifying_key().to_bytes();
    let applied = if replace {
        settings::replace(conn, key, &version, &writer)?
    } else {
        settings::put(conn, key, &version, &writer)?
    };
    let queued = queue(
        conn,
        &Envelope::new(
            new_id(),
            at,
            Body::Sync(Sync {
                settings: [(key.to_owned(), version)].into(),
                ..Sync::default()
            }),
        ),
    )?;
    Ok((queued, if applied { impact } else { None }))
}

impl Core {
    pub async fn shared_setting(&self, key: &str) -> Result<Option<String>, SharedSettingError> {
        if !valid(key, "") {
            return Err(SharedSettingError::Invalid);
        }
        self.with_session(|session| {
            Ok(settings::get(session.store.conn(), key)?.map(|(value, _)| value))
        })
        .await
        .map_err(|_| SharedSettingError::Unavailable)
    }
    pub async fn set_shared_setting(
        &self,
        key: &str,
        value: &str,
    ) -> Result<(), SharedSettingError> {
        self.put_shared(key, value, false).await
    }

    /// A timed mute: always signed afresh and sent, dated by the cell-
    /// corrected clock (`write_fresh_setting`), so a retry re-sends it.
    pub(crate) async fn set_mute_setting(
        &self,
        key: &str,
        value: &str,
    ) -> Result<(), SharedSettingError> {
        self.put_shared(key, value, true).await
    }

    async fn put_shared(
        &self,
        key: &str,
        value: &str,
        fresh: bool,
    ) -> Result<(), SharedSettingError> {
        if !valid(key, value) || !setting_effect::valid_value(key, value) {
            return Err(SharedSettingError::Invalid);
        }
        let (queued, impact) = self
            .with_session(|session| {
                if session.net.agent_token().is_some() {
                    return Err(Failure::State);
                }
                let device = session.net.clone();
                let credential = session.mls.envelope()?;
                // The cell's clock, kept only when this device's is off by
                // more than half of K1's window; otherwise the device's own.
                let offset = device.client.cell_now() as i64 - unix_seconds() as i64;
                let now = (unix_millis() as i64).saturating_add(offset.saturating_mul(1_000));
                let signer = device.registration_signer().key;
                session.save(|tx| match u64::try_from(now) {
                    Ok(now) if fresh => {
                        write_fresh_setting(tx, key, value, now, &credential, signer)
                    }
                    _ => write_setting(tx, key, value, &credential, signer),
                })
            })
            .await
            .map_err(|_| SharedSettingError::Unavailable)?;
        if queued {
            self.inner.wake.notify_one();
        }
        if let Some(event) = impact.map(setting_effect::SettingImpact::event) {
            self.emit(event);
        }
        Ok(())
    }

    pub async fn notices(&self) -> Notices {
        match self
            .with_session(|session| Ok(notices::listed(session.store.conn())?))
            .await
        {
            Ok(notices) => Notices::Ok { notices },
            Err(_) => Notices::Failed,
        }
    }

    pub async fn dismiss_notice(&self, id: &str) -> DismissNotice {
        match self
            .with_session(|session| Ok(notices::dismiss(session.store.conn(), id)?))
            .await
        {
            Ok(true) => DismissNotice::Done,
            Ok(false) => DismissNotice::NotFound,
            Err(_) => DismissNotice::Failed,
        }
    }
}

fn ready(conn: &Connection) -> Result<Option<String>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT c.id FROM own_group o JOIN chats c ON c.group_id = o.group_id
         WHERE c.kind = 'own' AND c.state = 'active' AND c.can_post = 1",
        )?
        .query_row([], |row| row.get(0))
        .optional()?)
}

/// Use the same ordered application outbox as other groups. Store private
/// work separately only while there is no admitted peer to receive it.
pub(crate) fn queue(conn: &Connection, envelope: &Envelope) -> Result<bool, StoreError> {
    let target = ready(conn)?;
    // An original alone already has the current materialized settings and
    // contacts that its first admission will seed. A device awaiting its
    // first or replacement Welcome must preserve its edits for its peers.
    if target.is_none() && matches!(envelope.body, Body::Sync(_)) && !awaiting_welcome(conn)? {
        return Ok(false);
    }
    let bytes = envelope.to_bytes().map_err(|_| StoreError::Db)?;
    enqueue(conn, target.as_deref(), &bytes)
}

/// Queue an encoded profile for admitted peers or a device waiting to be readmitted.
/// A sole original will seed the latest version when another device joins.
pub(crate) fn queue_plaintext(conn: &Connection, bytes: &[u8]) -> Result<bool, StoreError> {
    let target = ready(conn)?;
    if target.is_none() && !awaiting_welcome(conn)? {
        return Ok(false);
    }
    enqueue(conn, target.as_deref(), bytes)
}

fn awaiting_welcome(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM own_group o LEFT JOIN chats c ON c.id = o.group_id AND c.kind = 'own'
            WHERE o.group_id IS NOT NULL AND (o.mls_group_id IS NULL OR c.state = 'removed')
        )",
        [],
        |row| row.get(0),
    )?)
}

fn enqueue(conn: &Connection, target: Option<&str>, bytes: &[u8]) -> Result<bool, StoreError> {
    if let Some(chat) = target {
        outbox::queue_message(conn, chat, None, bytes, unix_seconds())?;
        return Ok(true);
    }
    conn.execute(
        "INSERT INTO own_pending (key, plaintext) VALUES (?1, ?2)",
        params![new_id(), bytes],
    )?;
    Ok(false)
}

/// Set from the validated MLS membership, in the same transaction as that
/// membership. Only an active conversation can hold sendable work.
pub(crate) fn activate(
    conn: &Connection,
    id: &str,
    peer_present: bool,
) -> Result<bool, StoreError> {
    let changed = conn.execute(
        "UPDATE chats SET can_post = ?2 WHERE id = ?1 AND kind = 'own'",
        params![id, peer_present],
    )?;
    if peer_present && changed != 0 {
        return crate::store::own::attach_pending(conn, id);
    }
    Ok(false)
}

pub(crate) fn contact_changed(conn: &Connection, peer: &[u8; 32]) -> Result<bool, StoreError> {
    let Some((contact, _)) = shared::project(conn, peer)? else {
        return Ok(false);
    };
    share(
        conn,
        Sync {
            contacts: vec![contact],
            handle_proofs: crate::store::contacts::handles::projection(conn, *peer)?
                .into_iter()
                .collect(),
            ..Sync::default()
        },
    )
}

pub(crate) fn contact_restriction(
    conn: &Connection,
    peer: &[u8; 32],
    blocked: bool,
    removed: bool,
    grant_generation: u64,
) -> Result<bool, StoreError> {
    let handle_hint = if blocked && !removed {
        crate::store::contacts::requests::stored_hint(conn, peer)?
    } else {
        None
    };
    let identity_key = crate::codec::b64url(peer);
    let contact = (removed || handle_hint.is_some()).then(|| SyncContact {
        identity_key: identity_key.clone(),
        name: None,
        handle_hint,
        reach_for_me: None,
        reach_generation: 0,
        grant_generation: if removed { grant_generation } else { 0 },
        removed,
    });
    share(
        conn,
        Sync {
            contacts: contact.into_iter().collect(),
            blocks: (!removed)
                .then_some(SyncBlock {
                    identity_key,
                    blocked,
                    grant_generation,
                })
                .into_iter()
                .collect(),
            ..Sync::default()
        },
    )
}

fn share(conn: &Connection, delta: Sync) -> Result<bool, StoreError> {
    queue(
        conn,
        &Envelope::new(new_id(), unix_millis(), Body::Sync(delta)),
    )
}

pub(super) fn key32(text: &str) -> Option<[u8; 32]> {
    unb64url(text)?.try_into().ok()
}

pub(crate) async fn admission_ready(core: &Core) -> Result<bool, Failure> {
    core.with_session(|session| {
        let Some(id) = crate::store::own::delivery_id(session.store.conn())? else {
            return Ok(false);
        };
        Ok(
            crate::store::chats::target_by_id(session.store.conn(), &id)?
                .is_some_and(|chat| chat.state == crate::store::chats::ChatState::Active),
        )
    })
    .await
}
