-- The backup, restore and rejoin migrations as the pre-removal schema ran
-- them, used to build an old store for the upgrade test
-- (docs/guidelines/envelopes.md E2).
-- 1: backups::MIGRATION
-- Backup writer's local journal in SQLCipher (docs/guidelines/envelopes.md E2;
-- ARCHITECTURE.md D6, §7). Not part of the portable backup.
CREATE TABLE backup_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    include_media INTEGER NOT NULL DEFAULT 1 CHECK (include_media IN (0, 1)),
    registered INTEGER NOT NULL DEFAULT 0 CHECK (registered IN (0, 1)),
    state_blob TEXT,
    state_key BLOB CHECK (length(state_key) = 32),
    state_digest BLOB CHECK (length(state_digest) = 32),
    state_plain_len INTEGER CHECK (state_plain_len > 0),
    state_sealed_len INTEGER CHECK (state_sealed_len > state_plain_len),
    state_hash BLOB CHECK (length(state_hash) = 32),
    last_put_at INTEGER CHECK (last_put_at >= 0),
    last_try_at INTEGER CHECK (last_try_at >= 0),
    problem TEXT CHECK (problem IN ('unreachable', 'full', 'server_full', 'not_kept', 'failed')),
    problem_since INTEGER CHECK (problem_since >= 0),
    bytes INTEGER NOT NULL DEFAULT 0 CHECK (bytes >= 0),
    CHECK ((state_blob IS NULL) = (state_key IS NULL) AND
           (state_blob IS NULL) = (state_digest IS NULL) AND
           (state_blob IS NULL) = (state_plain_len IS NULL) AND
           (state_blob IS NULL) = (state_sealed_len IS NULL) AND
           (state_blob IS NULL) = (state_hash IS NULL)),
    CHECK ((problem IS NULL) = (problem_since IS NULL))
) STRICT;
INSERT INTO backup_state(id) VALUES (1);

CREATE TABLE backup_chunks (
    blob_id TEXT PRIMARY KEY NOT NULL, lo INTEGER NOT NULL, hi INTEGER NOT NULL CHECK (hi >= lo),
    rows INTEGER NOT NULL CHECK (rows BETWEEN 1 AND 2000),
    key BLOB NOT NULL CHECK (length(key) = 32), digest BLOB NOT NULL CHECK (length(digest) = 32),
    plain_len INTEGER NOT NULL CHECK (plain_len BETWEEN 3 AND 4194304),
    sealed_len INTEGER NOT NULL CHECK (sealed_len > plain_len)
) STRICT;
CREATE UNIQUE INDEX backup_chunks_by_lo ON backup_chunks(lo);

CREATE TABLE backup_media (
    media_id TEXT PRIMARY KEY NOT NULL, blob_id TEXT NOT NULL UNIQUE,
    key BLOB NOT NULL CHECK (length(key) = 32), digest BLOB NOT NULL CHECK (length(digest) = 32),
    source_digest BLOB CHECK (length(source_digest) = 32),
    plain_len INTEGER NOT NULL CHECK (plain_len >= 0), sealed_len INTEGER NOT NULL CHECK (sealed_len > plain_len)
) STRICT;
-- Locally reserved blobs and retirements of a confirmed CAS predecessor.
-- A local catalog row is not, by itself, proof a blob may be collected.
CREATE TABLE backup_orphans (blob_id TEXT PRIMARY KEY NOT NULL) STRICT, WITHOUT ROWID;

-- Written before PUT. A crash or lost answer must replay these exact bytes
-- before cleaning orphans; the remote manifest might already refer to them.
CREATE TABLE backup_publication (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    sealed_manifest BLOB NOT NULL CHECK (length(sealed_manifest) BETWEEN 1 AND 1048576),
    predecessor TEXT,
    changes BLOB NOT NULL,
    dirty_through INTEGER CHECK (dirty_through >= 0),
    bytes INTEGER NOT NULL CHECK (bytes >= length(sealed_manifest))
) STRICT;

CREATE VIEW backup_collectible AS
    SELECT o.blob_id FROM backup_orphans o
    WHERE NOT EXISTS (SELECT 1 FROM backup_publication)
      AND NOT EXISTS (SELECT 1 FROM backup_chunks c WHERE c.blob_id = o.blob_id)
      AND NOT EXISTS (SELECT 1 FROM backup_media m WHERE m.blob_id = o.blob_id)
      AND NOT EXISTS (SELECT 1 FROM backup_state s WHERE s.state_blob = o.blob_id);

-- Never reset this clock when toggling backup off or rebuilding its cache.
-- STRICT rejects integer overflow rather than reusing a generation.
CREATE TABLE backup_clock (id INTEGER PRIMARY KEY CHECK (id = 1), n INTEGER NOT NULL CHECK (n >= 0)) STRICT;
INSERT INTO backup_clock(id, n) VALUES (1, 1);
CREATE TABLE backup_dirty (
    row INTEGER PRIMARY KEY, version INTEGER NOT NULL CHECK (version > 0)
) STRICT, WITHOUT ROWID;
INSERT INTO backup_dirty(row, version) SELECT rowid, 1 FROM messages;

CREATE TRIGGER backup_messages_in AFTER INSERT ON messages BEGIN
    UPDATE backup_clock SET n = n + 1 WHERE id = 1;
    INSERT INTO backup_dirty(row, version) VALUES (NEW.rowid, (SELECT n FROM backup_clock WHERE id = 1))
       ON CONFLICT(row) DO UPDATE SET version = excluded.version;
END;
CREATE TRIGGER backup_messages_up AFTER UPDATE ON messages BEGIN
    UPDATE backup_clock SET n = n + 1 WHERE id = 1;
    INSERT INTO backup_dirty(row, version) VALUES (OLD.rowid, (SELECT n FROM backup_clock WHERE id = 1)),
                                                 (NEW.rowid, (SELECT n FROM backup_clock WHERE id = 1))
       ON CONFLICT(row) DO UPDATE SET version = excluded.version;
END;
CREATE TRIGGER backup_messages_out AFTER DELETE ON messages BEGIN
    UPDATE backup_clock SET n = n + 1 WHERE id = 1;
    INSERT INTO backup_dirty(row, version) VALUES (OLD.rowid, (SELECT n FROM backup_clock WHERE id = 1))
       ON CONFLICT(row) DO UPDATE SET version = excluded.version;
END;

-- Changes to a chat's visibility also invalidate already published chunks.
CREATE TRIGGER backup_chats_up AFTER UPDATE OF kind, group_id, state ON chats
WHEN OLD.kind IS NOT NEW.kind OR OLD.group_id IS NOT NEW.group_id OR OLD.state IS NOT NEW.state BEGIN
    UPDATE backup_clock SET n = n + 1 WHERE id = 1;
    INSERT INTO backup_dirty(row, version)
        SELECT rowid, (SELECT n FROM backup_clock WHERE id = 1) FROM messages WHERE chat_id = NEW.id
        ON CONFLICT(row) DO UPDATE SET version = excluded.version;
END;

-- Tombstones normally follow a delete in the same transaction. Also dirty a
-- surviving counterpart if the marker arrives independently of the row.
CREATE TRIGGER backup_forgotten_in AFTER INSERT ON forgotten BEGIN
    UPDATE backup_clock SET n = n + 1 WHERE id = 1;
    INSERT INTO backup_dirty(row, version)
        SELECT rowid, (SELECT n FROM backup_clock WHERE id = 1) FROM messages WHERE id = NEW.id AND system IS NULL
        ON CONFLICT(row) DO UPDATE SET version = excluded.version;
END;

CREATE TRIGGER backup_attachments_in AFTER INSERT ON attachments BEGIN
                UPDATE backup_clock SET n = n + 1 WHERE id = 1;
                INSERT INTO backup_dirty(row, version)
                    SELECT rowid, (SELECT n FROM backup_clock WHERE id = 1) FROM messages
                    WHERE (chat_id, id) = (NEW.chat_id, NEW.message_id)
                    ON CONFLICT(row) DO UPDATE SET version = excluded.version;
             END;
             CREATE TRIGGER backup_attachments_up AFTER UPDATE OF chat_id, message_id, idx, media_type, name, size, width, height, duration_ms ON attachments BEGIN
                UPDATE backup_clock SET n = n + 1 WHERE id = 1;
                INSERT INTO backup_dirty(row, version)
                    SELECT rowid, (SELECT n FROM backup_clock WHERE id = 1) FROM messages
                    WHERE (chat_id, id) = (OLD.chat_id, OLD.message_id)
                       OR (chat_id, id) = (NEW.chat_id, NEW.message_id)
                    ON CONFLICT(row) DO UPDATE SET version = excluded.version;
             END;
             CREATE TRIGGER backup_attachments_out AFTER DELETE ON attachments BEGIN
                UPDATE backup_clock SET n = n + 1 WHERE id = 1;
                INSERT INTO backup_dirty(row, version)
                    SELECT rowid, (SELECT n FROM backup_clock WHERE id = 1) FROM messages
                    WHERE (chat_id, id) = (OLD.chat_id, OLD.message_id)
                    ON CONFLICT(row) DO UPDATE SET version = excluded.version;
             END;
CREATE TRIGGER backup_cards_in AFTER INSERT ON cards BEGIN
                UPDATE backup_clock SET n = n + 1 WHERE id = 1;
                INSERT INTO backup_dirty(row, version)
                    SELECT rowid, (SELECT n FROM backup_clock WHERE id = 1) FROM messages
                    WHERE (chat_id, id) = (NEW.chat_id, NEW.message_id)
                    ON CONFLICT(row) DO UPDATE SET version = excluded.version;
             END;
             CREATE TRIGGER backup_cards_up AFTER UPDATE OF chat_id, message_id, name ON cards BEGIN
                UPDATE backup_clock SET n = n + 1 WHERE id = 1;
                INSERT INTO backup_dirty(row, version)
                    SELECT rowid, (SELECT n FROM backup_clock WHERE id = 1) FROM messages
                    WHERE (chat_id, id) = (OLD.chat_id, OLD.message_id)
                       OR (chat_id, id) = (NEW.chat_id, NEW.message_id)
                    ON CONFLICT(row) DO UPDATE SET version = excluded.version;
             END;
             CREATE TRIGGER backup_cards_out AFTER DELETE ON cards BEGIN
                UPDATE backup_clock SET n = n + 1 WHERE id = 1;
                INSERT INTO backup_dirty(row, version)
                    SELECT rowid, (SELECT n FROM backup_clock WHERE id = 1) FROM messages
                    WHERE (chat_id, id) = (OLD.chat_id, OLD.message_id)
                    ON CONFLICT(row) DO UPDATE SET version = excluded.version;
             END;
CREATE TRIGGER backup_reactions_in AFTER INSERT ON reactions BEGIN
                UPDATE backup_clock SET n = n + 1 WHERE id = 1;
                INSERT INTO backup_dirty(row, version)
                    SELECT rowid, (SELECT n FROM backup_clock WHERE id = 1) FROM messages
                    WHERE (chat_id, id) = (NEW.chat_id, NEW.message_id)
                    ON CONFLICT(row) DO UPDATE SET version = excluded.version;
             END;
             CREATE TRIGGER backup_reactions_up AFTER UPDATE OF chat_id, message_id, reactor, emoji, at, event ON reactions BEGIN
                UPDATE backup_clock SET n = n + 1 WHERE id = 1;
                INSERT INTO backup_dirty(row, version)
                    SELECT rowid, (SELECT n FROM backup_clock WHERE id = 1) FROM messages
                    WHERE (chat_id, id) = (OLD.chat_id, OLD.message_id)
                       OR (chat_id, id) = (NEW.chat_id, NEW.message_id)
                    ON CONFLICT(row) DO UPDATE SET version = excluded.version;
             END;
             CREATE TRIGGER backup_reactions_out AFTER DELETE ON reactions BEGIN
                UPDATE backup_clock SET n = n + 1 WHERE id = 1;
                INSERT INTO backup_dirty(row, version)
                    SELECT rowid, (SELECT n FROM backup_clock WHERE id = 1) FROM messages
                    WHERE (chat_id, id) = (OLD.chat_id, OLD.message_id)
                    ON CONFLICT(row) DO UPDATE SET version = excluded.version;
             END;
CREATE TRIGGER backup_asks_in AFTER INSERT ON asks BEGIN
                UPDATE backup_clock SET n = n + 1 WHERE id = 1;
                INSERT INTO backup_dirty(row, version)
                    SELECT rowid, (SELECT n FROM backup_clock WHERE id = 1) FROM messages
                    WHERE (chat_id, id) = (NEW.chat_id, NEW.message_id)
                    ON CONFLICT(row) DO UPDATE SET version = excluded.version;
             END;
             CREATE TRIGGER backup_asks_up AFTER UPDATE OF chat_id, message_id, asker, from_agent, options, at ON asks BEGIN
                UPDATE backup_clock SET n = n + 1 WHERE id = 1;
                INSERT INTO backup_dirty(row, version)
                    SELECT rowid, (SELECT n FROM backup_clock WHERE id = 1) FROM messages
                    WHERE (chat_id, id) = (OLD.chat_id, OLD.message_id)
                       OR (chat_id, id) = (NEW.chat_id, NEW.message_id)
                    ON CONFLICT(row) DO UPDATE SET version = excluded.version;
             END;
             CREATE TRIGGER backup_asks_out AFTER DELETE ON asks BEGIN
                UPDATE backup_clock SET n = n + 1 WHERE id = 1;
                INSERT INTO backup_dirty(row, version)
                    SELECT rowid, (SELECT n FROM backup_clock WHERE id = 1) FROM messages
                    WHERE (chat_id, id) = (OLD.chat_id, OLD.message_id)
                    ON CONFLICT(row) DO UPDATE SET version = excluded.version;
             END;
CREATE TRIGGER backup_ask_answers_in AFTER INSERT ON ask_answers BEGIN
                UPDATE backup_clock SET n = n + 1 WHERE id = 1;
                INSERT INTO backup_dirty(row, version)
                    SELECT rowid, (SELECT n FROM backup_clock WHERE id = 1) FROM messages
                    WHERE (chat_id, id) = (NEW.chat_id, NEW.ask_id)
                    ON CONFLICT(row) DO UPDATE SET version = excluded.version;
             END;
             CREATE TRIGGER backup_ask_answers_up AFTER UPDATE OF chat_id, ask_id, voter, from_agent, option, sent_at, event_id ON ask_answers BEGIN
                UPDATE backup_clock SET n = n + 1 WHERE id = 1;
                INSERT INTO backup_dirty(row, version)
                    SELECT rowid, (SELECT n FROM backup_clock WHERE id = 1) FROM messages
                    WHERE (chat_id, id) = (OLD.chat_id, OLD.ask_id)
                       OR (chat_id, id) = (NEW.chat_id, NEW.ask_id)
                    ON CONFLICT(row) DO UPDATE SET version = excluded.version;
             END;
             CREATE TRIGGER backup_ask_answers_out AFTER DELETE ON ask_answers BEGIN
                UPDATE backup_clock SET n = n + 1 WHERE id = 1;
                INSERT INTO backup_dirty(row, version)
                    SELECT rowid, (SELECT n FROM backup_clock WHERE id = 1) FROM messages
                    WHERE (chat_id, id) = (OLD.chat_id, OLD.ask_id)
                    ON CONFLICT(row) DO UPDATE SET version = excluded.version;
             END;

-- 2: backup_runtime::MIGRATION

    CREATE TABLE backup_runtime (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        confirmed BLOB CHECK (length(confirmed) = 32),
        pending_base BLOB CHECK (length(pending_base) = 32),
        pending_authority BLOB CHECK (length(pending_authority) = 32),
        enabled_at INTEGER,
        retry_at INTEGER,
        retry_delay INTEGER,
        hard_retry INTEGER NOT NULL DEFAULT 0 CHECK (hard_retry IN (0, 1)),
        remove_requested INTEGER NOT NULL DEFAULT 0 CHECK (remove_requested IN (0, 1)),
        deletion_authority BLOB CHECK (length(deletion_authority) = 32),
        CHECK ((retry_at IS NULL) = (retry_delay IS NULL))
    ) STRICT;
    INSERT INTO backup_runtime(id) VALUES (1);
    CREATE TABLE backup_reservations (
        blob_id TEXT PRIMARY KEY REFERENCES backup_orphans(blob_id) ON DELETE CASCADE,
        upload_id TEXT NOT NULL UNIQUE
    ) STRICT, WITHOUT ROWID;

-- 3: restore::MIGRATION (restore.sql)
-- Restore checkpoint, ownership link and projections (envelopes.md E2; D6).
CREATE TABLE restore (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    attempt TEXT NOT NULL,
    host TEXT NOT NULL,
    sealed_manifest BLOB,
    state_hash BLOB,
    phase TEXT NOT NULL CHECK (phase IN ('messages','media','finish','done','damaged','changed')),
    message_next INTEGER NOT NULL CHECK (message_next >= 0),
    message_done INTEGER NOT NULL DEFAULT 0 CHECK (message_done BETWEEN 0 AND message_total),
    message_total INTEGER NOT NULL CHECK (message_total >= 0),
    media_next INTEGER NOT NULL DEFAULT 0 CHECK (media_next BETWEEN 0 AND media_total),
    media_total INTEGER NOT NULL CHECK (media_total >= 0),
    archive_floor INTEGER NOT NULL CHECK (archive_floor <= 0),
    contacts_due INTEGER NOT NULL DEFAULT 0 CHECK (contacts_due IN (0,1)),
    own_check_at INTEGER,
    own_source TEXT,
    own_finished INTEGER NOT NULL DEFAULT 0 CHECK (own_finished IN (0,1)),
    handle TEXT,
    handle_slot BLOB,
    CHECK ((handle IS NULL) = (handle_slot IS NULL)),
    CHECK ((phase IN ('done','changed','damaged')) = (sealed_manifest IS NULL)),
    CHECK ((phase IN ('done','changed','damaged')) = (state_hash IS NULL))
) STRICT;
CREATE TABLE restore_media_expected (
    chat_id TEXT NOT NULL, message_id TEXT NOT NULL, idx INTEGER NOT NULL,
    size INTEGER NOT NULL CHECK (size >= 0),
    matched INTEGER NOT NULL DEFAULT 0 CHECK (matched IN (0,1)),
    PRIMARY KEY (chat_id, message_id, idx)
) STRICT, WITHOUT ROWID;
CREATE TABLE restore_seen (
    chat_id TEXT NOT NULL, message_id TEXT NOT NULL,
    PRIMARY KEY (chat_id, message_id)
) STRICT, WITHOUT ROWID;

-- Keep original graph coordinates after a live delete. An unknown chat in a
-- chunk is damage; an original chat since deleted/superseded is a live veto.
CREATE TABLE restore_chats (
    id TEXT PRIMARY KEY, group_id TEXT NOT NULL, rejoin INTEGER NOT NULL CHECK (rejoin IN (0,1))
) STRICT, WITHOUT ROWID;
CREATE TABLE restore_media (
    chat_id TEXT NOT NULL, message_id TEXT NOT NULL, idx INTEGER NOT NULL,
    transfer_id TEXT NOT NULL UNIQUE,
    PRIMARY KEY (chat_id, message_id, idx),
    FOREIGN KEY (chat_id, message_id, idx) REFERENCES attachments(chat_id, message_id, idx) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

-- A later live delivery can promote a recovered nonpositive row and install
-- its own pointer. Only delete the attachment that actually came from us.
CREATE TRIGGER restore_promoted_media AFTER UPDATE OF rowid ON messages
    WHEN OLD.rowid <= 0 AND NEW.rowid > 0
BEGIN
    DELETE FROM attachments WHERE (chat_id, message_id) = (NEW.chat_id, NEW.id)
        AND EXISTS (SELECT 1 FROM restore_media r WHERE (r.chat_id,r.message_id,r.idx)
                    = (attachments.chat_id,attachments.message_id,attachments.idx));
END;

-- 4: rejoin::MIGRATION
-- Keep the private halves for Welcomes already addressed to these tickets.
-- New signups still need their unuploaded registration packages.
UPDATE key_packages SET withdrawn = 1 WHERE uploaded AND NOT last_resort;
CREATE TABLE rejoin_rooms (
    chat_id TEXT PRIMARY KEY REFERENCES chats(id) ON DELETE CASCADE NOT NULL,
    peer BLOB NOT NULL, subject BLOB NOT NULL, outbound INTEGER NOT NULL,
    expires INTEGER NOT NULL, received INTEGER NOT NULL DEFAULT 0,
    ack_generation INTEGER, ack_seq INTEGER,
    retry_at INTEGER NOT NULL DEFAULT 0,
    registration BLOB, grant_digest BLOB
);
CREATE INDEX rejoin_room_peer ON rejoin_rooms(peer, outbound);
CREATE TABLE rejoin_asks (
    chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    peer BLOB NOT NULL, status TEXT NOT NULL, deadline INTEGER NOT NULL,
    room TEXT, sent INTEGER, sent_grant BLOB,
    first_at INTEGER, claims INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(chat_id, peer)
);
CREATE INDEX rejoin_asks_room ON rejoin_asks(room, status);
CREATE TABLE rejoin_requests (
    target TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    peer BLOB NOT NULL, subject BLOB NOT NULL,
    room TEXT NOT NULL,
    due INTEGER NOT NULL, expires INTEGER NOT NULL,
    queued INTEGER NOT NULL DEFAULT 0,
    posted_epoch INTEGER,
    PRIMARY KEY(target, peer, subject)
);
CREATE INDEX rejoin_requests_due ON rejoin_requests(queued, due, target);
CREATE INDEX rejoin_requests_room ON rejoin_requests(room);
-- Rotating to a new room or device cannot reset an account's target budget.
CREATE TABLE rejoin_budgets (
    target TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    peer BLOB NOT NULL, expires INTEGER NOT NULL,
    attempts INTEGER NOT NULL, PRIMARY KEY(target, peer)
);
CREATE TABLE rejoin_claim_after (grant_digest BLOB PRIMARY KEY NOT NULL, retry_at INTEGER NOT NULL);
