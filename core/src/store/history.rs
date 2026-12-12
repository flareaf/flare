//! Durable history transfer lives only in the encrypted account store
//! (ARCHITECTURE.md D12; docs/guidelines/envelopes.md E2).

pub(crate) mod incoming;
pub(crate) mod outgoing;
pub(crate) mod rows;

pub(super) const MIGRATION: &str = "
    CREATE TABLE history_out (
        subject BLOB PRIMARY KEY CHECK (length(subject) = 32),
        admitted_epoch INTEGER NOT NULL,
        held INTEGER NOT NULL DEFAULT 0,
        due_at INTEGER NOT NULL,
        expedited INTEGER NOT NULL DEFAULT 0,
        retry_at INTEGER NOT NULL DEFAULT 0,
        retry_delay INTEGER NOT NULL DEFAULT 0,
        phase TEXT NOT NULL DEFAULT 'pending' CHECK (phase IN ('pending', 'queued', 'sent', 'retired', 'failed')),
        outbox_seq INTEGER UNIQUE,
        pointer TEXT
    );
    CREATE TABLE history_in (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        admitted INTEGER NOT NULL DEFAULT 0,
        due_at INTEGER NOT NULL,
        retry_at INTEGER NOT NULL DEFAULT 0,
        retry_delay INTEGER NOT NULL DEFAULT 0,
        phase TEXT NOT NULL DEFAULT 'waiting' CHECK (phase IN ('waiting', 'ready', 'done', 'failed')),
        pointer TEXT,
        packet BLOB
    );
    CREATE TABLE history_senders (leaf_key BLOB PRIMARY KEY CHECK (length(leaf_key) = 32));
    CREATE TABLE history_seen (blob_id TEXT PRIMARY KEY);
    CREATE TABLE history_chats (group_id TEXT PRIMARY KEY, packet BLOB NOT NULL);
    CREATE TABLE history_members (
        leaf_key BLOB PRIMARY KEY CHECK (length(leaf_key) = 32),
        first_epoch INTEGER NOT NULL
    );
    CREATE TABLE history_peer_offers (
        seq INTEGER PRIMARY KEY,
        device_id TEXT NOT NULL,
        sender BLOB NOT NULL CHECK (length(sender) = 32),
        blob_id TEXT NOT NULL,
        UNIQUE (device_id, sender)
    );
    CREATE TABLE history_contact_reach (
        contact_id TEXT PRIMARY KEY NOT NULL REFERENCES contacts(id) ON DELETE CASCADE,
        token TEXT NOT NULL,
        reach_generation INTEGER NOT NULL,
        grant_generation INTEGER NOT NULL
    );";
