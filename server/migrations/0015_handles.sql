-- Handles and requests to connect (docs/guidelines/keys.md K7;
-- docs/guidelines/delivery.md D10, D19; ARCHITECTURE.md D3, D13).
-- handles is the current state, one row per handle and one handle per
-- identity key; the key log is the history, and every write here appends
-- its leaf in the same transaction. identity_key has no foreign key to
-- accounts: the directory cell holds the handles of accounts homed on other
-- cells (task 19). A freed handle is kept for its last key in handles_freed
-- for 30 days, so nobody else takes it the moment it is let go.
-- mailbox_requests is the index the full-mailbox pass and the cap on a
-- mailbox's requests read; only requests, which are rare, pay for it.
CREATE TABLE handles (
  handle TEXT PRIMARY KEY,
  identity_key BLOB NOT NULL UNIQUE
) WITHOUT ROWID;

CREATE TABLE handles_freed (
  handle TEXT PRIMARY KEY,
  identity_key BLOB NOT NULL,
  freed_at INTEGER NOT NULL
) WITHOUT ROWID;

CREATE INDEX mailbox_requests ON mailbox_items(mailbox_id, seq) WHERE kind = 'request';
