//! A store built before the recovery key's removal loses its backup, restore
//! and rejoin tables, triggers, columns, rooms and their MLS state, drops a
//! queued rejoin commit that never left the device with the pending commit
//! it staged, strands the chats waiting for one, keeps taking writes, still
//! numbers imported history below its oldest row, and never fails to open
//! over a legacy spool (docs/guidelines/envelopes.md E2, E4).

use ed25519_dalek::SigningKey;
use rusqlite::{Connection, params};

use super::super::{DROP_BACKUPS, DROP_REJOIN, MIGRATIONS, RETIRED, migrate};
use crate::history::archive::ArchivedChat;
use crate::mls::{Change, GroupState, Mls};
use crate::store::history::rows::{merge_chat, tests::archived};
use crate::store::{StoreError, mls_rows};

const PRE_REMOVAL: &str = include_str!("pre_removal_backup.sql");
const IDENTITY: [u8; 32] = [7; 32];

fn write_one(conn: &Connection, id: &str, at: i64) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO messages (chat_id, id, mine, text, at, state)
         VALUES ('a', ?1, 0, 'hello', ?2, 'received')",
        rusqlite::params![id, at],
    )?;
    conn.execute(
        "INSERT INTO attachments (chat_id, message_id, idx, media_type, size, key, digest,
             sealed_len, state, at)
         VALUES ('a', ?1, 0, 'image/png', 1, x'00', x'00', 1, 'pending', ?2)",
        rusqlite::params![id, at],
    )?;
    conn.execute(
        "INSERT INTO reactions (chat_id, message_id, reactor, emoji, at, event)
         VALUES ('a', ?1, zeroblob(32), '👍', ?2, ?1)",
        rusqlite::params![id, at],
    )?;
    Ok(())
}

pub(super) fn count(conn: &Connection, sql: &str) -> Result<i64, StoreError> {
    Ok(conn.query_row(sql, [], |row| row.get(0))?)
}

pub(super) fn device(rows: Vec<mls_rows::Row>) -> Result<Mls, StoreError> {
    let identity = SigningKey::from_bytes(&IDENTITY);
    Mls::new(&identity, &SigningKey::from_bytes(&[8; 32]), rows).map_err(|_| StoreError::Db)
}

/// A sealed commit's wire frame, as `sync::commit::wire` writes it: what
/// matters here is the next delivery token it announces.
pub(super) fn frame(next_token: &[u8]) -> Vec<u8> {
    format!(
        "{{\"epoch\":1,\"commit\":\"\",\"welcomes\":[],\"removed\":[],\
         \"next_delivery_token_hash\":\"{}\"}}",
        crate::tokens::delivery_token_hash(next_token)
    )
    .into_bytes()
}

/// The MLS groups of a restore room and of an ordinary group whose rejoin
/// commit was sealed, so its commit is pending at `epoch` and `frame` is
/// the frame it was sealed in.
pub(super) struct Groups {
    pub room: Vec<u8>,
    pub ordinary: Vec<u8>,
    pub epoch: i64,
    pub frame: Vec<u8>,
}

fn seed_groups(conn: &Connection) -> Result<Groups, StoreError> {
    let mls = device(Vec::new())?;
    let creator = SigningKey::from_bytes(&IDENTITY).verifying_key().to_bytes();
    let state = GroupState::new("Ordinary", &creator, 1);
    let made = (|| {
        let room = mls.create_group(None, "room@cell.test")?;
        let mut ordinary = mls.create_group(Some(&state), "ordinary@cell.test")?;
        mls.commit(&mut ordinary, &Change::default())?;
        let next = mls.next_token(&ordinary)?;
        Ok((room, ordinary, next, mls.changes()?))
    })();
    let (room, ordinary, next, changes) = made.map_err(|_: crate::mls::MlsError| StoreError::Db)?;
    assert!(ordinary.pending_commit().is_some());
    mls_rows::apply(conn, &changes.upserts, &changes.deletes)?;
    Ok(Groups {
        room: room.group_id().as_slice().to_vec(),
        ordinary: ordinary.group_id().as_slice().to_vec(),
        epoch: ordinary.epoch().as_u64() as i64,
        frame: frame(&next),
    })
}

/// The schema as it stood before the removal, the old DDL in the retired
/// positions, with an ordinary group holding a sealed rejoin commit never
/// marked posted, a queued restore room, and a direct and a group waiting
/// for one.
pub(super) fn old_store() -> Result<(Connection, Groups), StoreError> {
    let removal = MIGRATIONS
        .iter()
        .position(|migration| *migration == DROP_BACKUPS)
        .ok_or(StoreError::Db)?;
    assert!(MIGRATIONS[removal + 1] == DROP_REJOIN);
    let conn = Connection::open_in_memory()?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    let mut retired = 0;
    for migration in &MIGRATIONS[..removal] {
        if *migration == RETIRED && retired == 0 {
            conn.execute_batch(PRE_REMOVAL)?;
            retired += 1;
        } else if *migration != RETIRED {
            conn.execute_batch(migration)?;
        }
    }
    conn.pragma_update(None, "user_version", removal as i64)?;
    let groups = seed_groups(&conn)?;
    conn.execute(
        "INSERT INTO chats (id, mls_group_id, group_id, kind, created_at, updated_at)
             VALUES ('a', ?1, 'delivery-a', 'group', 0, 0)",
        [&groups.ordinary],
    )?;
    conn.execute(
        "INSERT INTO chats (id, mls_group_id, group_id, kind, can_post, created_at, updated_at)
             VALUES ('room', ?1, 'delivery-room', 'rejoin', 0, 0, 0)",
        [&groups.room],
    )?;
    conn.execute(
        "INSERT INTO outbox (key, chat_id, kind, token, body, epoch, created_at, intent)
             VALUES ('sealed-rejoin', 'a', 'commit', x'01', ?1, ?2, 0,
                     '{\"kind\":\"rejoin\",\"request\":{\"room\":\"room\"}}')",
        params![groups.frame, groups.epoch],
    )?;
    conn.execute_batch(
        "INSERT INTO outbox (key, chat_id, kind, created_at, intent) VALUES
             ('resumed-rejoin', 'a', 'commit', 0,
              '{\"kind\":\"clear_revocations\",\"agents\":[],\"resume\":{\"kind\":\"rejoin\"}}'),
             ('update', 'a', 'commit', 0, '{\"kind\":\"update\"}'),
             ('unreadable', 'a', 'commit', 0, 'not json');
         INSERT INTO outbox (key, chat_id, kind, plaintext, created_at)
             VALUES ('control', 'a', 'control', x'03', 0);
         INSERT INTO outbox (key, chat_id, kind, token, body, epoch, created_at, intent)
             VALUES ('room-commit', 'room', 'commit', x'01', x'02', 0, 0, '{\"kind\":\"update\"}');
         INSERT INTO outbox (key, chat_id, kind, plaintext, created_at)
             VALUES ('room-control', 'room', 'control', x'03', 0);
         INSERT INTO messages (chat_id, id, mine, text, at, state, system)
             VALUES ('room', 'line', 0, '', 0, 'received', '{\"kind\":\"rejoined\"}');
         INSERT INTO members (chat_id, identity, kind, admin)
             VALUES ('room', zeroblob(32), 'person', 0);
         INSERT INTO uploads (transfer_id, chat_id, path, file_key, digest, plain_len,
                 sealed_len, created_at)
             VALUES ('transfer', 'room', 'sealed', x'00', x'00', 1, 2, 0);
         INSERT INTO rejoin_rooms (chat_id, peer, subject, outbound, expires)
             VALUES ('room', zeroblob(32), zeroblob(32), 1, 0);
         INSERT INTO chats (id, mls_group_id, peer_identity, state, can_post, created_at,
                 updated_at)
             VALUES ('waiting', x'03', zeroblob(32), 'rejoining', 0, 0, 0);
         INSERT INTO chats (id, mls_group_id, group_id, kind, state, can_post, created_at,
                 updated_at)
             VALUES ('waiting-group', x'04', 'delivery-waiting', 'group', 'rejoining', 0, 0, 0);",
    )?;
    Ok((conn, groups))
}

#[test]
fn a_store_from_before_the_removal_drops_its_backups_and_keeps_writing() -> Result<(), StoreError> {
    let (mut conn, groups) = old_store()?;
    write_one(&conn, "before", 1)?;
    assert!(count(&conn, "SELECT count(*) FROM backup_dirty")? > 0);
    let backup = "SELECT count(*) FROM sqlite_master WHERE name LIKE 'backup\\_%' ESCAPE '\\'";
    let restore = "SELECT count(*) FROM sqlite_master WHERE name LIKE 'restore%'";
    let rejoin = "SELECT count(*) FROM sqlite_master WHERE name LIKE 'rejoin%'";
    assert!(count(&conn, restore)? > 0);
    assert!(count(&conn, rejoin)? > 0);

    conn.execute(
        "INSERT INTO settings VALUES ('backup_device', 'x', 1, zeroblob(32), '', '')",
        [],
    )?;
    migrate(&mut conn)?;

    assert_eq!(count(&conn, "SELECT count(*) FROM settings")?, 0);
    assert_eq!(count(&conn, backup)?, 0);
    assert_eq!(count(&conn, restore)?, 0);
    assert_eq!(count(&conn, rejoin)?, 0);
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM pragma_table_info('account') WHERE name LIKE 'recovery%'"
        )?,
        0
    );
    for table in [
        "chats WHERE id",
        "outbox WHERE chat_id",
        "messages WHERE chat_id",
        "members WHERE chat_id",
        "uploads WHERE chat_id",
    ] {
        let sql = format!("SELECT count(*) FROM {table} = 'room'");
        assert_eq!(count(&conn, &sql)?, 0, "{table}");
    }
    // No rejoin commit that never left the device is kept, sealed or not;
    // others stay queued.
    let queued: Vec<String> = conn
        .prepare("SELECT key FROM outbox WHERE chat_id = 'a' ORDER BY seq")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    assert_eq!(queued, ["update", "unreadable", "control"]);
    let waiting: Vec<(String, String, bool)> = conn
        .prepare("SELECT id, state, can_post FROM chats WHERE state != 'active' ORDER BY id")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<Result<_, _>>()?;
    let stranded = |id: &str| (id.to_owned(), "stranded".to_owned(), false);
    assert_eq!(waiting, [stranded("waiting"), stranded("waiting-group")]);
    // The room's MLS state is gone; the ordinary group lost only its
    // pending rejoin commit, and the list of what to clear went with it.
    let mls = device(mls_rows::load(&conn)?)?;
    assert!(
        mls.load_group(&groups.room)
            .is_ok_and(|room| room.is_none())
    );
    let ordinary = mls
        .load_group(&groups.ordinary)
        .map_err(|_| StoreError::Db)?;
    assert!(ordinary.ok_or(StoreError::Db)?.pending_commit().is_none());
    let listed = "SELECT count(*) FROM sqlite_master WHERE name = 'retired_mls'";
    assert_eq!(count(&conn, listed)?, 0);
    write_one(&conn, "after", 2)?;
    assert_eq!(count(&conn, "SELECT count(*) FROM reactions")?, 2);
    conn.execute("DELETE FROM messages WHERE id = 'before'", [])?;
    assert_eq!(count(&conn, "SELECT count(*) FROM attachments")?, 1);
    Ok(())
}

#[test]
fn history_imported_after_the_removal_numbers_below_the_oldest_row() -> Result<(), StoreError> {
    let (mut conn, _) = old_store()?;
    migrate(&mut conn)?;
    conn.execute(
        "INSERT INTO messages (rowid, chat_id, id, mine, text, at, state)
         VALUES (-5, 'a', 'recovered', 0, 'old', 1, 'received')",
        [],
    )?;
    let chat = ArchivedChat {
        group_id: "delivery-a".into(),
        messages: vec![archived(1, 2), archived(2, 3)],
    };
    merge_chat(&conn, "a", &chat)?;
    let rows: Vec<i64> = conn
        .prepare("SELECT rowid FROM messages ORDER BY rowid")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    assert_eq!(rows, vec![-7, -6, -5]);
    Ok(())
}

#[test]
fn a_spool_entry_that_cannot_be_unlinked_never_blocks_an_open() -> Result<(), StoreError> {
    use crate::store::Store;
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().map_err(|_| StoreError::Db)?;
    let spool = dir.path().join("backup-spool");
    let mode = |mode| std::fs::set_permissions(&spool, std::fs::Permissions::from_mode(mode));
    std::fs::create_dir_all(&spool)
        .and_then(|()| std::fs::write(spool.join("state.sealed"), b"x"))
        .and_then(|()| mode(0o500))
        .map_err(|_| StoreError::Db)?;
    // Root unlinks regardless; the denial is then not observable here.
    let denied = std::fs::write(spool.join("probe"), b"").is_err();
    let opened = Store::open(&dir.path().join("flare.db"), &[9; 32]);
    let left = spool.join("state.sealed").exists();
    // As root the open removed the spool already; there is nothing to restore.
    if spool.exists() {
        mode(0o700).map_err(|_| StoreError::Db)?;
    }
    drop(opened?);
    assert_eq!(left, denied);
    // The next open, past the migration, finishes the removal.
    drop(Store::open(&dir.path().join("flare.db"), &[9; 32])?);
    assert!(!spool.exists());
    Ok(())
}
