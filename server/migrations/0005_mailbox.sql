-- 0005: what waits in a mailbox (docs/guidelines/delivery.md D1 to D4;
-- ARCHITECTURE.md §5). seq comes from mailboxes.next_seq in the transaction
-- that inserts the item. kind and group_id are what the sender stated;
-- ciphertext is opaque. An acknowledged item is deleted, and so is one
-- older than the mailbox's time to live, found through the index.
CREATE TABLE mailbox_items (
  mailbox_id INTEGER NOT NULL REFERENCES mailboxes(mailbox_id),
  seq INTEGER NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('message', 'commit', 'welcome', 'request')),
  group_id TEXT,
  ciphertext BLOB NOT NULL,
  enqueued_at INTEGER NOT NULL,
  PRIMARY KEY (mailbox_id, seq)
) WITHOUT ROWID;

CREATE INDEX mailbox_items_by_age ON mailbox_items(enqueued_at);
