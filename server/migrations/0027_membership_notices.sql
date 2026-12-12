-- 0027: membership lookups and notices (docs/guidelines/cells.md C10, C11;
-- docs/guidelines/delivery.md D9). A device's own reference in a group
-- homed here is found by group and mailbox among the live local rows. The
-- two always-NULL columns make the index cover the lookup, so SQLite, with
-- no statistics, chooses it over the primary key's scan of the group.
CREATE INDEX group_members_live_by_mailbox
  ON group_members(group_id, mailbox_id, left_at, agent_revoked_at)
  WHERE mailbox_id IS NOT NULL AND left_at IS NULL AND agent_revoked_at IS NULL;

-- An outbox row's `message` is 1 for a message, 2 for a membership notice
-- (`left`, `agent_revoked`) and 0 for anything else. A notice is never
-- expired for its age: it waits until delivered, set aside, or its peer
-- leaves the peers file, so no member's cell keeps a removed member live.
UPDATE outbox SET message = 2
  WHERE message = 0 AND CASE WHEN json_valid(CAST(body AS TEXT))
    THEN json_extract(CAST(body AS TEXT), '$.notice') END IS NOT NULL;
