//! What the restore-only rejoin protocol leaves in a store: its rooms and
//! their MLS state, rejoin commits queued on ordinary chats, and the chats
//! still waiting for a room, which become stranded: archive kept, no local
//! group, readmitted only through the stranded Welcome check
//! (docs/guidelines/envelopes.md E2, E4; docs/guidelines/delivery.md D2,
//! D15–D17).
//!
//! A queued rejoin commit the cell may hold stays queued: the old client
//! marked its request posted at the commit's epoch before the first post, so
//! a sealed, unfailed commit with that mark (or a sealed commit it resumes
//! after) keeps its bytes, its key and its pending commit, and settles like
//! any commit whose answer was lost: the replay is answered for its key, or
//! its echo merges it (`sync::commit_apply::on_echo`). Its intent is cleared,
//! so nothing resumes a rejoin after it. Every other rejoin commit goes, and
//! a group loses a pending commit only when it is exactly the one a
//! never-posted sealed rejoin commit staged.

use openmls::prelude::{GroupId, MlsGroup};
use openmls_libcrux_crypto::CryptoProvider;
use openmls_memory_storage::MemoryStorage;
use rusqlite::Connection;
use serde::Deserialize;
use std::collections::HashMap;

use super::super::{StoreError, mls_rows};

/// Columns of the retired recovery key, kept at their position; the
/// backup drop removes them.
pub(super) const RECOVERY_CONFIRMATION: &str = "
    ALTER TABLE account ADD COLUMN recovery_confirmed_at INTEGER;
    ALTER TABLE account ADD COLUMN recovery_incarnation BLOB;";

/// An outbox row `o` whose intent, or the commit it resumes, is a rejoin.
/// Unreadable intent text matches nothing rather than failing the open.
macro_rules! rejoin_intent {
    () => {
        "EXISTS (SELECT 1 FROM json_tree(CASE WHEN json_valid(o.intent) THEN o.intent END) t
             WHERE t.key = 'kind' AND t.atom = 'rejoin'
               AND replace(t.path, '.resume', '') = '$')"
    };
}

/// A sealed, unfailed rejoin commit `o` whose request was never marked
/// posted at its epoch: no attempt of it left this device.
macro_rules! never_posted {
    () => {
        "(o.kind = 'commit' AND o.failed = 0 AND o.body IS NOT NULL AND o.epoch IS NOT NULL
          AND EXISTS (SELECT 1 FROM json_each(CASE WHEN json_valid(o.intent) THEN o.intent END) t
              WHERE t.key = 'kind' AND t.atom = 'rejoin')
          AND NOT EXISTS (SELECT 1 FROM rejoin_requests r
              WHERE r.target = o.chat_id AND r.posted_epoch = o.epoch))"
    };
}

macro_rules! rooms {
    () => {
        "(SELECT id FROM chats WHERE kind = 'rejoin')"
    };
}

// Triggers before their tables. A room's rows reference it without a
// cascade, so they go before the room; deleting its messages runs the
// search and attachment cleanup. A store made after the removal never had
// the requests table, so it reads an empty one. `retired_mls` names the MLS
// state that `clear_retired_mls` removes once OpenMLS can read it.
pub(super) const DROP_REJOIN: &str = concat!(
    "
    DROP TRIGGER IF EXISTS restore_promoted_media;
    DROP TABLE IF EXISTS restore_media;
    DROP TABLE IF EXISTS restore_chats;
    DROP TABLE IF EXISTS restore_seen;
    DROP TABLE IF EXISTS restore_media_expected;
    DROP TABLE IF EXISTS restore;
    CREATE TABLE IF NOT EXISTS rejoin_requests (target TEXT, posted_epoch INTEGER);
    CREATE TABLE retired_mls (
        mls_group_id BLOB NOT NULL,
        room INTEGER NOT NULL,
        epoch INTEGER,
        frame BLOB
    );
    INSERT INTO retired_mls (mls_group_id, room) SELECT mls_group_id, 1 FROM chats WHERE id IN ",
    rooms!(),
    ";
    INSERT INTO retired_mls (mls_group_id, room, epoch, frame)
        SELECT c.mls_group_id, 0, o.epoch, o.body FROM outbox o JOIN chats c ON c.id = o.chat_id
        WHERE ",
    never_posted!(),
    ";
    DELETE FROM outbox AS o WHERE o.chat_id IN ",
    rooms!(),
    " OR ",
    never_posted!(),
    " OR ((o.body IS NULL OR o.failed = 1) AND ",
    rejoin_intent!(),
    ");
    UPDATE outbox AS o SET intent = NULL WHERE ",
    rejoin_intent!(),
    ";
    DROP INDEX IF EXISTS rejoin_room_peer;
    DROP INDEX IF EXISTS rejoin_asks_room;
    DROP INDEX IF EXISTS rejoin_requests_due;
    DROP INDEX IF EXISTS rejoin_requests_room;
    DROP TABLE IF EXISTS rejoin_claim_after;
    DROP TABLE IF EXISTS rejoin_budgets;
    DROP TABLE IF EXISTS rejoin_requests;
    DROP TABLE IF EXISTS rejoin_asks;
    DROP TABLE IF EXISTS rejoin_rooms;
    DELETE FROM uploads WHERE chat_id IN ",
    rooms!(),
    ";
    DELETE FROM messages WHERE chat_id IN ",
    rooms!(),
    ";
    DELETE FROM members WHERE chat_id IN ",
    rooms!(),
    ";
    DELETE FROM chats WHERE kind = 'rejoin';
    UPDATE chats SET state = 'stranded' WHERE state = 'rejoining';"
);

/// One entry of `retired_mls`: a room's group, or a group and the sealed
/// frame of a dropped rejoin commit staged at `epoch`.
struct Retired {
    group: Vec<u8>,
    room: bool,
    epoch: Option<i64>,
    frame: Option<Vec<u8>>,
}

/// Deletes the retired rooms' groups and the pending commit each dropped
/// rejoin commit staged, then forgets the list, in one transaction. A store
/// without the list costs one lookup.
pub(super) fn clear_retired_mls(conn: &mut Connection) -> Result<(), StoreError> {
    let tx = conn.transaction()?;
    let listed: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'retired_mls')",
        [],
        |row| row.get(0),
    )?;
    if !listed {
        return Ok(());
    }
    let retired: Vec<Retired> = tx
        .prepare("SELECT mls_group_id, room, epoch, frame FROM retired_mls")?
        .query_map([], |row| {
            Ok(Retired {
                group: row.get(0)?,
                room: row.get(1)?,
                epoch: row.get(2)?,
                frame: row.get(3)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    if !retired.is_empty() {
        let before: HashMap<Vec<u8>, Vec<u8>> = mls_rows::load(&tx)?.into_iter().collect();
        let storage = MemoryStorage::default();
        storage
            .values
            .write()
            .map_err(|_| StoreError::Db)?
            .clone_from(&before);
        let crypto = CryptoProvider::new().ok();
        for entry in &retired {
            retire(&storage, crypto.as_ref(), entry);
        }
        let after = storage.values.read().map_err(|_| StoreError::Db)?;
        let upserts: Vec<_> = after
            .iter()
            .filter(|(key, value)| before.get(*key) != Some(*value))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let deletes: Vec<_> = before
            .keys()
            .filter(|key| !after.contains_key(*key))
            .cloned()
            .collect();
        mls_rows::apply(&tx, &upserts, &deletes)?;
    }
    tx.execute_batch("DROP TABLE retired_mls")?;
    tx.commit()?;
    Ok(())
}

/// A room's group goes whole. A target group loses its pending commit only
/// when that commit is the one the frame carries: same epoch, and the next
/// delivery token it derives is the one the frame announced. Leftover state
/// never keeps a store from opening: a group OpenMLS cannot read, or cannot
/// change, stays as it is.
fn retire(storage: &MemoryStorage, crypto: Option<&CryptoProvider>, entry: &Retired) {
    let Ok(Some(mut group)) = MlsGroup::load(storage, &GroupId::from_slice(&entry.group)) else {
        return;
    };
    if entry.room {
        let _ = group.delete(storage);
    } else if entry.epoch == i64::try_from(group.epoch().as_u64()).ok()
        && let (Some(crypto), Some(frame)) = (crypto, entry.frame.as_deref())
        && staged_by(&group, crypto, frame)
    {
        let _ = group.clear_pending_commit(storage);
    }
}

fn staged_by(group: &MlsGroup, crypto: &CryptoProvider, frame: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct Frame {
        next_delivery_token_hash: String,
    }

    let Ok(frame) = serde_json::from_slice::<Frame>(frame) else {
        return false;
    };
    group
        .pending_commit()
        .and_then(|staged| {
            staged
                .export_secret(crypto, crate::mls::TOKEN_LABEL, &[], 32)
                .ok()
        })
        .is_some_and(|token| {
            crate::tokens::delivery_token_hash(&token) == frame.next_delivery_token_hash
        })
}
