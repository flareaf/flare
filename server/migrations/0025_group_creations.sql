-- 0025: a device's retriable group creation (docs/guidelines/delivery.md D17;
-- ARCHITECTURE.md §5, §7). The key is a device-scoped tag,
-- SHA-256("flare group creation v1\0" ‖ device_id ‖ 0x00 ‖ creation_key):
-- neither the device nor its creation key is kept, so a copy of the
-- database cannot say which device opened a group. Beside it, the digest
-- of the validated request. A group's deletion also forgets its tag.
CREATE TABLE group_creations (
  creation_tag BLOB PRIMARY KEY CHECK (length(creation_tag) = 32),
  body_digest BLOB NOT NULL CHECK (length(body_digest) = 32),
  group_id TEXT NOT NULL UNIQUE REFERENCES groups(group_id) ON DELETE CASCADE
) WITHOUT ROWID;
