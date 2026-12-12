-- 0011: what each mailbox holds, counted (docs/guidelines/delivery.md D19).
-- A mailbox holds 64 MiB or 50,000 unacknowledged items at most, and its
-- oldest give way to a new one. Summing a mailbox's items on every enqueue
-- would read all of them, so the mailbox row counts them: every insert adds,
-- every delete takes off, in the same transaction. The counts start from
-- what is there.
ALTER TABLE mailboxes ADD COLUMN held_items INTEGER NOT NULL DEFAULT 0;
ALTER TABLE mailboxes ADD COLUMN held_bytes INTEGER NOT NULL DEFAULT 0;

UPDATE mailboxes SET
  held_items = (SELECT COUNT(*) FROM mailbox_items i WHERE i.mailbox_id = mailboxes.mailbox_id),
  held_bytes = (SELECT COALESCE(SUM(length(i.ciphertext)), 0) FROM mailbox_items i
                WHERE i.mailbox_id = mailboxes.mailbox_id);
