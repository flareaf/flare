//! The local store's tables, made and moved forward by `user_version`
//! (docs/guidelines/envelopes.md E2). Every text a person wrote, every key
//! and every token in here is inside SQLCipher's encryption.

use rusqlite::Connection;

use super::StoreError;
mod retired;
use retired::{DROP_REJOIN, RECOVERY_CONFIRMATION, clear_retired_mls};

/// Holds the position of a migration whose tables a later one drops.
const RETIRED: &str = "SELECT 1;";

/// Removes the retired backup settings from the own updates `$table` holds
/// as plaintext JSON; other rows keep their bytes.
macro_rules! scrub_backup_settings {
    ($table:literal) => {
        concat!(
            "UPDATE ", $table, " SET plaintext = CAST(json_remove(CAST(plaintext AS TEXT),
                 '$.settings.backup_device', '$.settings.backup_enabled', '$.settings.backup_media')
                 AS BLOB)
             WHERE plaintext IS NOT NULL AND json_valid(CAST(plaintext AS TEXT))
               AND json_extract(CAST(plaintext AS TEXT), '$.kind') = 'sync'
               AND (json_type(CAST(plaintext AS TEXT), '$.settings.backup_device') IS NOT NULL
                 OR json_type(CAST(plaintext AS TEXT), '$.settings.backup_enabled') IS NOT NULL
                 OR json_type(CAST(plaintext AS TEXT), '$.settings.backup_media') IS NOT NULL);"
        )
    };
}

// Triggers first: a trigger left on a dropped table fails every write. The
// backup settings go too, from the table and from own updates still queued
// as plaintext (`outbox`, `own_pending`); bytes already sealed for MLS are
// left, and a sibling on this version discards those keys before storage,
// as it does a later copy from a shipped sibling (`own::setting_effect`).
const DROP_BACKUPS: &str = concat!(
    scrub_backup_settings!("outbox"),
    scrub_backup_settings!("own_pending"),
    "
    DELETE FROM settings WHERE key IN ('backup_device', 'backup_enabled', 'backup_media');
    DROP TRIGGER IF EXISTS backup_messages_in;
    DROP TRIGGER IF EXISTS backup_messages_up;
    DROP TRIGGER IF EXISTS backup_messages_out;
    DROP TRIGGER IF EXISTS backup_chats_up;
    DROP TRIGGER IF EXISTS backup_forgotten_in;
    DROP TRIGGER IF EXISTS backup_attachments_in;
    DROP TRIGGER IF EXISTS backup_attachments_up;
    DROP TRIGGER IF EXISTS backup_attachments_out;
    DROP TRIGGER IF EXISTS backup_cards_in;
    DROP TRIGGER IF EXISTS backup_cards_up;
    DROP TRIGGER IF EXISTS backup_cards_out;
    DROP TRIGGER IF EXISTS backup_reactions_in;
    DROP TRIGGER IF EXISTS backup_reactions_up;
    DROP TRIGGER IF EXISTS backup_reactions_out;
    DROP TRIGGER IF EXISTS backup_asks_in;
    DROP TRIGGER IF EXISTS backup_asks_up;
    DROP TRIGGER IF EXISTS backup_asks_out;
    DROP TRIGGER IF EXISTS backup_ask_answers_in;
    DROP TRIGGER IF EXISTS backup_ask_answers_up;
    DROP TRIGGER IF EXISTS backup_ask_answers_out;
    DROP VIEW IF EXISTS backup_collectible;
    DROP TABLE IF EXISTS backup_reservations;
    DROP TABLE IF EXISTS backup_runtime;
    DROP TABLE IF EXISTS backup_orphans;
    DROP TABLE IF EXISTS backup_publication;
    DROP TABLE IF EXISTS backup_chunks;
    DROP TABLE IF EXISTS backup_media;
    DROP TABLE IF EXISTS backup_dirty;
    DROP TABLE IF EXISTS backup_clock;
    DROP TABLE IF EXISTS backup_state;
    ALTER TABLE account DROP COLUMN recovery_confirmed_at;
    ALTER TABLE account DROP COLUMN recovery_incarnation;
    DELETE FROM settings WHERE key IN ('backup_device', 'backup_enabled', 'backup_media');"
);

pub(super) const MIGRATIONS: &[&str] = &[
    // 1: the account, its key packages, MLS state, the invite, chats,
    // messages and what waits to be sent.
    "CREATE TABLE account (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        name TEXT NOT NULL,
        cell_host TEXT NOT NULL,
        server TEXT,
        cells TEXT,
        device_id TEXT,
        since_seq INTEGER,
        created_at INTEGER NOT NULL
    );
    CREATE TABLE key_packages (
        server_ref TEXT PRIMARY KEY,
        mls_ref BLOB NOT NULL,
        bytes BLOB NOT NULL,
        last_resort INTEGER NOT NULL,
        uploaded INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL
    );
    CREATE TABLE mls (
        key BLOB PRIMARY KEY,
        value BLOB NOT NULL
    );
    CREATE TABLE invite (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        selector TEXT NOT NULL,
        host TEXT NOT NULL,
        secret TEXT NOT NULL,
        registered INTEGER NOT NULL
    );
    CREATE TABLE chats (
        id TEXT PRIMARY KEY,
        group_id TEXT UNIQUE,
        mls_group_id BLOB NOT NULL UNIQUE,
        peer_identity BLOB,
        name TEXT,
        name_from_invite TEXT,
        unread INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    );
    CREATE INDEX chats_by_peer ON chats (peer_identity);
    CREATE TABLE messages (
        chat_id TEXT NOT NULL REFERENCES chats (id),
        id TEXT NOT NULL,
        mine INTEGER NOT NULL,
        text TEXT NOT NULL,
        at INTEGER NOT NULL,
        state TEXT NOT NULL,
        PRIMARY KEY (chat_id, id)
    );
    CREATE INDEX messages_by_time ON messages (chat_id, at);
    CREATE TABLE outbox (
        seq INTEGER PRIMARY KEY AUTOINCREMENT,
        key TEXT NOT NULL UNIQUE,
        chat_id TEXT NOT NULL REFERENCES chats (id),
        kind TEXT NOT NULL,
        message_id TEXT,
        plaintext BLOB,
        token BLOB,
        body BLOB,
        epoch INTEGER,
        attempts INTEGER NOT NULL DEFAULT 0,
        failed INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL
    );",
    // 2: a read marker, the rowid of the newest message read, replaces the
    // unread counter so the count comes from the query; an index finds the
    // received messages after it. A store from 1 keeps its unread count.
    "ALTER TABLE chats ADD COLUMN read_rowid INTEGER NOT NULL DEFAULT 0;
    CREATE INDEX messages_unread ON messages (chat_id, mine);
    UPDATE chats SET read_rowid = coalesce((
        SELECT m.rowid FROM messages m
        WHERE m.chat_id = chats.id AND m.mine = 0 AND (
            SELECT count(*) FROM messages x
            WHERE x.chat_id = m.chat_id AND x.mine = 0 AND x.rowid > m.rowid
        ) = chats.unread
    ), 0);
    ALTER TABLE chats DROP COLUMN unread;",
    // 3: a chat is shown in the order its messages arrived on this device,
    // by rowid, not by time: an index on the chat alone ends in the rowid.
    "DROP INDEX messages_by_time;
    CREATE INDEX messages_by_arrival ON messages (chat_id);",
    // 4: an outbox entry refused for now waits until this Unix second.
    // Zero means it can be attempted at once.
    "ALTER TABLE outbox ADD COLUMN not_before INTEGER NOT NULL DEFAULT 0;",
    // 5: the purpose of a queued commit (NULL for older commits) and
    // the number of epoch races for which a send was made again.
    "ALTER TABLE outbox ADD COLUMN intent TEXT;
    ALTER TABLE outbox ADD COLUMN remade INTEGER NOT NULL DEFAULT 0;",
    // 6: a transfer, its sealed file, and the cell reservation needed to
    // resume. The key and the upload id stay in the encrypted store.
    "CREATE TABLE uploads (
        transfer_id TEXT PRIMARY KEY,
        chat_id TEXT NOT NULL REFERENCES chats(id),
        path TEXT NOT NULL,
        file_key BLOB NOT NULL,
        digest BLOB NOT NULL,
        plain_len INTEGER NOT NULL,
        sealed_len INTEGER NOT NULL,
        upload_id TEXT,
        blob_id TEXT,
        created_at INTEGER NOT NULL
    );",
    // Chat lifecycle, timeline events and the mailbox sequence space.
    "ALTER TABLE chats ADD COLUMN state TEXT NOT NULL DEFAULT 'active';
    ALTER TABLE messages ADD COLUMN system TEXT;
    ALTER TABLE account ADD COLUMN mailbox_generation INTEGER NOT NULL DEFAULT 0;",
    // The original wait bounds a restored deadline after a backward clock
    // correction while this process wasn't running.
    "ALTER TABLE outbox ADD COLUMN retry_delay INTEGER NOT NULL DEFAULT 0;",
    // A person chat's contact, the token minted for them and theirs for me.
    "CREATE TABLE contacts (
        id TEXT PRIMARY KEY,
        identity BLOB NOT NULL UNIQUE,
        name TEXT,
        chat_id TEXT REFERENCES chats (id) ON DELETE SET NULL,
        mine_selector TEXT UNIQUE,
        mine_secret TEXT,
        mine_registered INTEGER NOT NULL DEFAULT 0,
        reach_sent INTEGER NOT NULL DEFAULT 0,
        reach TEXT,
        removed INTEGER NOT NULL DEFAULT 0,
        blocked INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL
    );",
    // Membership and author data are projections of the encrypted group.
    "ALTER TABLE chats ADD COLUMN kind TEXT NOT NULL DEFAULT 'person';
    ALTER TABLE chats ADD COLUMN can_post INTEGER NOT NULL DEFAULT 1;
    ALTER TABLE chats ADD COLUMN leave_sent_at INTEGER;
    ALTER TABLE messages ADD COLUMN sender BLOB;
    CREATE TABLE members (
        chat_id TEXT NOT NULL REFERENCES chats (id),
        identity BLOB NOT NULL,
        name TEXT,
        kind TEXT NOT NULL,
        admin INTEGER NOT NULL,
        left_at INTEGER,
        PRIMARY KEY (chat_id, identity)
    );
    CREATE INDEX members_active_identity ON members (identity, chat_id) WHERE left_at IS NULL;",
    // A verification attests to the exact compared identity key.
    "ALTER TABLE contacts ADD COLUMN verified_key BLOB;
    ALTER TABLE contacts ADD COLUMN verified_at INTEGER;",
    // While a tree upload remains, the prepared commit cannot take its turn.
    "CREATE TABLE outbox_trees (
        seq INTEGER PRIMARY KEY REFERENCES outbox (seq) ON DELETE CASCADE,
        upload_id TEXT NOT NULL,
        blob_id TEXT NOT NULL,
        cipher BLOB NOT NULL
    );",
    // The posting policy that authenticated each still-decryptable prior epoch.
    "CREATE TABLE epoch_posting (
        chat_id TEXT NOT NULL REFERENCES chats (id) ON DELETE CASCADE,
        epoch INTEGER NOT NULL,
        rules TEXT NOT NULL,
        PRIMARY KEY (chat_id, epoch)
    );",
    // The prepared MLS state and immutable create request survive a lost 201.
    "CREATE TABLE own_group (
        singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
        creation_key TEXT,
        mls_group_id BLOB,
        member_ref TEXT,
        delivery_token_hash TEXT,
        group_id TEXT,
        CHECK (group_id IS NOT NULL OR (
            creation_key IS NOT NULL AND mls_group_id IS NOT NULL
            AND member_ref IS NOT NULL AND delivery_token_hash IS NOT NULL
        ))
    );",
    // Two authenticated leaf/ref offers install a refs-only direct context.
    "CREATE TABLE legacy_refs (
        chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
        leaf_key BLOB NOT NULL,
        member_ref TEXT NOT NULL,
        ack_pair TEXT,
        offer_at INTEGER,
        offer_epoch INTEGER,
        offer_seq INTEGER REFERENCES outbox(seq) ON DELETE SET NULL,
        offer_attempts INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (chat_id, leaf_key)
    ) WITHOUT ROWID;",
    // A cache of the cell's shared grant and the exact pending CAS attempt.
    "ALTER TABLE contacts ADD COLUMN mine_generation INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE contacts ADD COLUMN reach_generation INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE contacts ADD COLUMN reach_pending TEXT;",
    // Private device state. A pending application waits here until admission.
    "ALTER TABLE account ADD COLUMN device_name TEXT;
    ALTER TABLE contacts ADD COLUMN reach_dirty INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE contacts ADD COLUMN reach_suspended INTEGER NOT NULL DEFAULT 0;
    CREATE TABLE settings (
        key TEXT PRIMARY KEY, value TEXT NOT NULL, at INTEGER NOT NULL, writer BLOB NOT NULL,
        credential TEXT NOT NULL, signature TEXT NOT NULL
    );
    CREATE TABLE notices (
        id TEXT PRIMARY KEY, event TEXT NOT NULL, name TEXT NOT NULL, approved_on TEXT NOT NULL,
        device_id TEXT, at INTEGER NOT NULL, dismissed INTEGER NOT NULL DEFAULT 0
    );
    CREATE TABLE device_names (device_id TEXT PRIMARY KEY, name TEXT NOT NULL);
    CREATE TABLE own_pending (
        seq INTEGER PRIMARY KEY, key TEXT NOT NULL UNIQUE, plaintext BLOB NOT NULL
    );
    CREATE TABLE own_seed (
        chat_id TEXT PRIMARY KEY REFERENCES chats(id) ON DELETE CASCADE,
        contacts INTEGER NOT NULL DEFAULT 0, after TEXT NOT NULL DEFAULT ''
    );",
    // Opaque reach restrictions and allocation refusals stay on the device.
    "ALTER TABLE contacts ADD COLUMN cap_limited INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE contacts ADD COLUMN removal_hint INTEGER CHECK (removal_hint > 0);
    ALTER TABLE contacts ADD COLUMN restriction_generation INTEGER NOT NULL DEFAULT 0;
    UPDATE contacts SET restriction_generation = mine_generation WHERE blocked OR removed;",
    super::link::MIGRATION,
    super::leaves::MIGRATION,
    super::history::MIGRATION,
    "CREATE TABLE agent_cards (
        agent_key BLOB PRIMARY KEY,
        sponsor BLOB NOT NULL,
        card BLOB NOT NULL,
        expires_at INTEGER NOT NULL,
        seen_at INTEGER NOT NULL
    );",
    super::agents::MIGRATION,
    super::agent_decisions::MIGRATION,
    super::agent_renewals::MIGRATION,
    "ALTER TABLE outbox ADD COLUMN parked_epoch INTEGER;",
    super::agent_votes::MIGRATION,
    super::asks::MIGRATION,
    super::agent_activity::MIGRATION,
    super::agent_status::MIGRATION,
    super::agent_self::MIGRATION,
    super::agent_self::TRANSPORT_MIGRATION,
    super::attachments::MIGRATION,
    super::host_activity::MIGRATION,
    super::host_settings::MIGRATION,
    super::host_activity::VERDICTS_MIGRATION,
    super::host_holds::MIGRATION,
    super::host_files::MIGRATION,
    super::oauth::MIGRATION,
    super::agent_status::APP_VERSIONS_MIGRATION,
    super::messages::AGENT_ADMISSIONS_MIGRATION,
    super::keylog::MIGRATION,
    super::requests::MIGRATION,
    super::contacts::requests::HINT_MIGRATION,
    super::profiles::MIGRATION,
    "ALTER TABLE contacts ADD COLUMN changed_seen INTEGER NOT NULL DEFAULT 0;",
    super::forgotten::MIGRATION,
    super::edits::MIGRATION,
    super::receipts::MIGRATION,
    super::timer::MIGRATION,
    super::host_activity::TIMELINE_MIGRATION,
    super::search::MIGRATION,
    super::attachments::outgoing::MIGRATION,
    super::attachments::incoming::MIGRATION,
    crate::media::prefs::MIGRATION,
    super::cards::MIGRATION,
    crate::media::index::MIGRATION,
    crate::media::storage::MIGRATION,
    super::photos::MIGRATION,
    "ALTER TABLE chats ADD COLUMN group_photo TEXT;",
    super::deletion::MIGRATION,
    super::notify::MIGRATION,
    "ALTER TABLE account ADD COLUMN cell_base TEXT;",
    super::push::MIGRATION,
    RECOVERY_CONFIRMATION,
    // Backups (removed with the recovery key; DROP_BACKUPS clears them).
    RETIRED,
    RETIRED,
    // Restore and its rooms (DROP_REJOIN clears them).
    RETIRED,
    RETIRED,
    super::calls::MIGRATION,
    super::chats::MENTION_MIGRATION,
    super::references::MIGRATION,
    crate::media::index::LINK_MIGRATION,
    super::messages::FORMAT_MIGRATION,
    super::drafts::MIGRATION,
    super::engagements::MIGRATION,
    super::attachments::ALT_MIGRATION,
    super::engagements::LIFECYCLE_MIGRATION,
    super::host_engagements::MIGRATION,
    super::attachments::DOCUMENT_MIGRATION,
    super::engagements::SPONSOR_MIGRATION,
    super::attachments::PDF_MIGRATION,
    crate::media::prefs::POLICY_MIGRATION,
    super::host_files::REBUILD_MIGRATION,
    super::agent_activity::REVIEW_MIGRATION,
    super::host_holds::RECEIPTS_MIGRATION,
    super::host_files::REVIEW_POST_MIGRATION,
    // A message's sender-approved link preview (envelopes.md E11): nullable in
    // every build, written only by the private one (release.md R9).
    "ALTER TABLE messages ADD COLUMN link_preview BLOB;",
    // The message an agent's file answers (agents.md A12).
    super::host_files::REPLY_MIGRATION,
    // A short held send's sponsor announcement settles with its outbox post.
    super::host_holds::ANNOUNCEMENT_MIGRATION,
    // Progressive-video commitments and owed final-byte reads (E12, D13):
    // nullable and empty in every build, written only by the rehearsal one.
    super::attachments::PROGRESSIVE_MIGRATION,
    // A progressive receipt names its exact transfer and is payable only
    // once that transfer settles cached (E12, D13).
    super::attachments::progressive::TRANSFER_MIGRATION,
    // A Play's demand for a row, apart from the download policy (F8, D13).
    super::attachments::demand::MIGRATION,
    // This device's minimized cards and web previews switch (E2, R9): local
    // only, in every build; no sync carries them.
    super::card_display::MIGRATION,
    DROP_BACKUPS,
    DROP_REJOIN,
    super::copies::MIGRATION,
];

pub fn migrate(conn: &mut Connection) -> Result<(), StoreError> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let done = usize::try_from(version).unwrap_or(0);
    for (index, migration) in MIGRATIONS.iter().enumerate().skip(done) {
        let tx = conn.transaction()?;
        tx.execute_batch(migration)?;
        tx.execute_batch(&format!("PRAGMA user_version = {}", index + 1))?;
        tx.commit()?;
    }
    clear_retired_mls(conn)
}

#[cfg(test)]
mod tests;
