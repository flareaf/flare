-- 0010: delivery groups and the answers kept for retries
-- (docs/guidelines/delivery.md D15, D16, D17; ARCHITECTURE.md D14, §5).
-- 0008 took WITHOUT ROWID from mailbox_items because a send wrote one page
-- per member there. None of these tables is written once per member per
-- send and none holds ciphertext, so each keeps it:
-- groups is one short row per group, found by its id on every send and
-- rewritten in place by a commit.
-- group_members is written by commits only. Every send reads all the rows
-- of one group, and under (group_id, member_ref) they lie side by side.
-- idempotency gets one row per send or commit, not per member: a status
-- and a short answer. Its key is most of the row, so a rowid would store
-- the key twice and a send would write two pages for it. The index is the
-- sweeper's.
CREATE TABLE groups (
  group_id TEXT PRIMARY KEY,
  epoch INTEGER NOT NULL,
  token_hash BLOB NOT NULL,
  prev_token_hash BLOB
) WITHOUT ROWID;

CREATE TABLE group_members (
  group_id TEXT NOT NULL REFERENCES groups(group_id),
  member_ref TEXT NOT NULL,
  mailbox_id INTEGER REFERENCES mailboxes(mailbox_id),
  cell_host TEXT,
  agent_id TEXT,
  PRIMARY KEY (group_id, member_ref)
) WITHOUT ROWID;

CREATE INDEX group_members_by_agent ON group_members(agent_id) WHERE agent_id IS NOT NULL;

CREATE TABLE idempotency (
  scope TEXT NOT NULL,
  key TEXT NOT NULL,
  status INTEGER NOT NULL,
  body BLOB NOT NULL,
  created_at INTEGER NOT NULL,
  PRIMARY KEY (scope, key)
) WITHOUT ROWID;

CREATE INDEX idempotency_by_age ON idempotency(created_at);
