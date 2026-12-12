-- 0008: mailbox_items keeps its rowid (docs/guidelines/delivery.md D1, D2;
-- ARCHITECTURE.md §5). 0005 made it WITHOUT ROWID, which stores each item
-- between its mailbox's others: a send to a group then writes one page per
-- member's mailbox, wherever that mailbox's rows are. With a rowid a new
-- item goes at the end of the table and only its key goes into the index.
-- Measured on 100,000 items before any production data: a send of 400 bytes
-- to 500 mailboxes wrote 1.5 MB of log where it wrote 6.0 MB, in 4 ms where
-- it took 14; a single send, an expiry and the file size also gain. A read
-- of one mailbox's next 100 small items goes from 0.03 ms to 0.08 ms. The
-- rows are copied in the order they arrived.
CREATE TABLE mailbox_items_kept (
  mailbox_id INTEGER NOT NULL REFERENCES mailboxes(mailbox_id),
  seq INTEGER NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('message', 'commit', 'welcome', 'request')),
  group_id TEXT,
  ciphertext BLOB NOT NULL,
  enqueued_at INTEGER NOT NULL,
  PRIMARY KEY (mailbox_id, seq)
);

INSERT INTO mailbox_items_kept (mailbox_id, seq, kind, group_id, ciphertext, enqueued_at)
  SELECT mailbox_id, seq, kind, group_id, ciphertext, enqueued_at
  FROM mailbox_items ORDER BY enqueued_at, mailbox_id, seq;

DROP TABLE mailbox_items;
ALTER TABLE mailbox_items_kept RENAME TO mailbox_items;
CREATE INDEX mailbox_items_by_age ON mailbox_items(enqueued_at);
