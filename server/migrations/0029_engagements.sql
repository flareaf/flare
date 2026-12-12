-- 0029: engagement invites (docs/guidelines/keys.md K13;
-- docs/guidelines/envelopes.md E7, E9; docs/guidelines/agents.md A8, A10;
-- docs/guidelines/delivery.md D1). One open seat in one room: the selector
-- the cell minted, the SHA-256 of the secret's text, the room's delivery
-- id, the identity key that alone may take the seat (or NULL), when the
-- invite ends, and the sealed bundle with the epoch it was sealed at. The
-- cell never holds the bundle's key, the title, the names or the lander.
-- A member registers the invite first and stores the bundle after, since
-- the bundle is sealed to the selector. An invite that was declined,
-- withdrawn, taken or that expired keeps its row, without its bundle,
-- until 30 days after its end: the secret's holder is told it is gone, not
-- that it never was. A room's deletion deletes its invites.
CREATE TABLE engagements (
  selector TEXT PRIMARY KEY,
  secret_hash BLOB NOT NULL CHECK (length(secret_hash) = 32),
  group_id TEXT NOT NULL REFERENCES groups(group_id) ON DELETE CASCADE,
  recipient BLOB CHECK (recipient IS NULL OR length(recipient) = 32),
  expires_at INTEGER NOT NULL,
  bundle BLOB,
  bundle_epoch INTEGER,
  ended_at INTEGER
) WITHOUT ROWID;

CREATE INDEX engagements_by_expiry ON engagements(expires_at);
CREATE INDEX engagements_by_group ON engagements(group_id);

-- A seat item is the cell's own notice to a room's mailboxes that its
-- invite was declined or expired: mailbox_items takes the kind 'seat'.
-- SQLite changes a CHECK only by copying the table, in the order the rows
-- arrived, as 0008 did.
CREATE TABLE mailbox_items_kept (
  mailbox_id INTEGER NOT NULL REFERENCES mailboxes(mailbox_id),
  seq INTEGER NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('message', 'commit', 'welcome', 'request', 'seat')),
  group_id TEXT,
  ciphertext BLOB NOT NULL,
  enqueued_at INTEGER NOT NULL,
  PRIMARY KEY (mailbox_id, seq)
);

INSERT INTO mailbox_items_kept (mailbox_id, seq, kind, group_id, ciphertext, enqueued_at)
  SELECT mailbox_id, seq, kind, group_id, ciphertext, enqueued_at
  FROM mailbox_items ORDER BY rowid;

DROP TABLE mailbox_items;
ALTER TABLE mailbox_items_kept RENAME TO mailbox_items;
CREATE INDEX mailbox_items_by_age ON mailbox_items(enqueued_at);
CREATE INDEX mailbox_requests ON mailbox_items(mailbox_id, seq) WHERE kind = 'request';
