-- 0003: accounts, devices and their mailboxes (docs/guidelines/keys.md K2;
-- ARCHITECTURE.md D3, D5, §5). An account is an identity key and nothing
-- else. A device is a key the identity key signed; an agent is a row of
-- kind 'agent'. A removed device keeps its row, so its key cannot be
-- registered again. A mailbox id is a row number that never leaves the
-- server, and next_seq is the number its next item takes.
CREATE TABLE accounts (
  identity_key BLOB PRIMARY KEY,
  created_at INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE devices (
  device_id TEXT PRIMARY KEY,
  identity_key BLOB NOT NULL REFERENCES accounts(identity_key),
  kind TEXT NOT NULL CHECK (kind IN ('device', 'agent')),
  subject_key BLOB NOT NULL UNIQUE,
  credential BLOB NOT NULL,
  not_after INTEGER,
  last_seen_at INTEGER,
  removed_at INTEGER
) WITHOUT ROWID;

CREATE INDEX devices_by_identity ON devices(identity_key);

CREATE TABLE mailboxes (
  mailbox_id INTEGER PRIMARY KEY,
  device_id TEXT NOT NULL UNIQUE REFERENCES devices(device_id),
  next_seq INTEGER NOT NULL DEFAULT 1
);
