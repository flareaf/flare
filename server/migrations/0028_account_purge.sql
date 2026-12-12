-- 0028: deleting an account, and the operator's enforcement
-- (docs/guidelines/keys.md K2, K5, K7; docs/guidelines/agents.md A4;
-- docs/guidelines/release.md R5). When the last device of an account goes,
-- its rows go with it, and of its keys the cell keeps only their SHA-256 in
-- key_tombstones: no time and no link from one hash to another, so a
-- purged key is refused when registered again and nothing says whose it
-- was. suspensions holds the accounts the operator suspended, and goes with
-- its account. A freed handle may be held with no key (identity_key NULL):
-- after a purge, or when the operator removed it, nobody takes it for 30
-- days. handles_freed_by_age is what the sweeper deletes by. A purge
-- deletes mailboxes, and a mailbox id is never given out again: a stream
-- still open on a deleted one must not read a new device's items.
-- mailbox_high is the highest id a purge deleted, one row at most, and a
-- new mailbox takes the next id above it and above every mailbox there is.
CREATE TABLE key_tombstones (
  key_hash BLOB PRIMARY KEY CHECK (length(key_hash) = 32)
) WITHOUT ROWID;

CREATE TABLE suspensions (
  identity_key BLOB PRIMARY KEY REFERENCES accounts(identity_key) ON DELETE CASCADE,
  suspended_at INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE handles_freed_held (
  handle TEXT PRIMARY KEY,
  identity_key BLOB,
  freed_at INTEGER NOT NULL
) WITHOUT ROWID;
INSERT INTO handles_freed_held (handle, identity_key, freed_at)
  SELECT handle, identity_key, freed_at FROM handles_freed;
DROP TABLE handles_freed;
ALTER TABLE handles_freed_held RENAME TO handles_freed;
CREATE INDEX handles_freed_by_age ON handles_freed(freed_at);

CREATE TABLE mailbox_high (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  high INTEGER NOT NULL
);
