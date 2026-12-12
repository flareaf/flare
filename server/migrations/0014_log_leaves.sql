-- The key-transparency log (docs/guidelines/keys.md K5, K6; ARCHITECTURE.md
-- D11). A row of log_leaves is one leaf: inserted with the next index, never
-- changed or deleted. idx is the rowid, so the leaves lie in log order. A
-- leaf with no handle is an account's identity key; one with a handle binds
-- it, and one with a handle and 32 zero bytes frees it. appended_at never
-- goes back, so the last leaf appended by a time is found through its
-- index: a head covers only leaves old enough to have been copied (K6).
-- log_nodes holds the hash of every complete subtree above the leaves,
-- written with the leaf that completes it, so a root or a proof reads a
-- few rows and not the whole log.
CREATE TABLE log_leaves (
  idx INTEGER PRIMARY KEY,
  leaf_hash BLOB NOT NULL,
  handle TEXT,
  identity_key BLOB NOT NULL,
  appended_at INTEGER NOT NULL
);

CREATE INDEX log_leaves_handle ON log_leaves(handle);
CREATE INDEX log_leaves_by_time ON log_leaves(appended_at);

CREATE TABLE log_nodes (
  level INTEGER NOT NULL,
  idx INTEGER NOT NULL,
  hash BLOB NOT NULL,
  PRIMARY KEY (level, idx)
) WITHOUT ROWID;
