-- Link windows (docs/guidelines/keys.md K8; ARCHITECTURE.md D5, D12).
-- A row is a drop box for one sealed offer from an existing device to a new
-- one. It holds a blob, so the table keeps its rowid. `expired` is never
-- stored: a window whose expires_at has passed is reported as expired,
-- whatever its state, and the sweeper deletes it an hour later.
CREATE TABLE link_windows (
  window_id TEXT PRIMARY KEY,
  state TEXT NOT NULL CHECK (state IN ('waiting', 'offered')),
  sealed BLOB,
  expires_at INTEGER NOT NULL
);
