-- 0020: the outbox and the members handed over between cells
-- (docs/guidelines/cells.md C9, C10, C11; ARCHITECTURE.md §5, §9).
-- outbox is what this cell owes its peers, in id order per peer and group
-- (one group's rows for a peer are delivered in order). It holds
-- ciphertext, so it keeps its rowid (0008 measured what WITHOUT ROWID costs
-- there). key is the row's Idempotency-Key: 16 random bytes, which a
-- restore cannot issue again as it would the ids of sqlite_sequence.
-- refused_since is the time of the first answer in the row's present run
-- of answers that cannot succeed later, or NULL. message is 1 for a row
-- that carries a message: the only rows dropped when the outbox is full.
CREATE TABLE outbox (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  peer_host TEXT NOT NULL,
  group_id TEXT NOT NULL,
  key TEXT NOT NULL,
  body BLOB NOT NULL,
  attempts INTEGER NOT NULL DEFAULT 0,
  next_at INTEGER NOT NULL,
  enqueued_at INTEGER NOT NULL,
  refused_since INTEGER,
  message INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX outbox_by_group ON outbox(peer_host, group_id, id);
CREATE INDEX outbox_by_age ON outbox(enqueued_at);

-- The bytes of body the outbox holds for each (peer, group), and under the
-- group '' for the peer as a whole (D19's caps, kept as a mailbox keeps
-- held_bytes). Kept by outbox_put_tx and every delete of outbox rows; a
-- count that reaches 0 is deleted.
CREATE TABLE outbox_held (
  peer_host TEXT NOT NULL,
  group_id TEXT NOT NULL,
  bytes INTEGER NOT NULL,
  PRIMARY KEY (peer_host, group_id)
) WITHOUT ROWID;

-- On the cell that receives: which of its mailboxes a reference of a group
-- homed elsewhere stands for, written when the welcome arrives, because
-- the welcome deletes the key package's row (K11). One short row a member.
CREATE TABLE handed_members (
  group_id TEXT NOT NULL,
  member_ref TEXT NOT NULL,
  mailbox_id INTEGER NOT NULL REFERENCES mailboxes(mailbox_id),
  PRIMARY KEY (group_id, member_ref)
) WITHOUT ROWID;

CREATE INDEX handed_members_by_mailbox ON handed_members(mailbox_id);

-- On the home, for a member row with a cell_host: the device its cell
-- reported, when its cell reported the agent revoked, and when it left.
ALTER TABLE group_members ADD COLUMN device_id TEXT;
ALTER TABLE group_members ADD COLUMN agent_revoked_at INTEGER;
ALTER TABLE group_members ADD COLUMN left_at INTEGER;
