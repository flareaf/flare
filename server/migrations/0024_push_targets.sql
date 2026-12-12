-- 0024: push targets (docs/guidelines/push.md P3, P4; ARCHITECTURE.md §5,
-- §7). One row per device: where its wakes go, as the device gave it, and
-- when it was last woken. No row holds ciphertext. A target is kept in the
-- clear because a wake is sent to it (P4): it is never logged, never in an
-- answer, never sent to another cell, and deleted when its device is
-- removed, when it unregisters, or when its provider reports it dead (P3).
CREATE TABLE push_targets (
  device_id TEXT PRIMARY KEY REFERENCES devices(device_id),
  provider TEXT NOT NULL,
  target TEXT NOT NULL,
  last_wake_at INTEGER
) WITHOUT ROWID;
