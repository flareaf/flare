-- 0021: the key log, version 2 (docs/guidelines/keys.md K5, K6; ARCHITECTURE.md
-- D11; decision 42). A leaf names its handle or account by the first 32 bytes
-- of a VRF output (its slot) and its key by a commitment, so leaves may be
-- served. The v1 rows named both in the clear and are dropped: the directory
-- appends the key leaf, then a leaf for every account and handle, at its next
-- start (key_log_adopt).
DROP TABLE log_leaves;
DROP TABLE log_nodes;
CREATE TABLE log_leaves (
  idx INTEGER PRIMARY KEY,
  leaf_hash BLOB NOT NULL,
  kind INTEGER NOT NULL,
  slot BLOB NOT NULL,
  commitment BLOB NOT NULL,
  opening BLOB,
  identity_key BLOB,
  appended_at INTEGER NOT NULL
);
CREATE INDEX log_leaves_by_slot ON log_leaves(slot, idx);
CREATE INDEX log_leaves_by_time ON log_leaves(appended_at);
CREATE TABLE log_nodes (
  level INTEGER NOT NULL,
  idx INTEGER NOT NULL,
  hash BLOB NOT NULL,
  PRIMARY KEY (level, idx)
) WITHOUT ROWID;
ALTER TABLE handles ADD COLUMN slot BLOB;
ALTER TABLE cell ADD COLUMN vrf_public_key BLOB;
