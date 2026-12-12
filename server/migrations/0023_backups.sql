-- 0023: backups (docs/guidelines/keys.md K9, K10; docs/guidelines/delivery.md
-- D13; ARCHITECTURE.md D6, §7). One row per backup: its id, the SHA-256 of
-- its public key in base64url, the public key that verifies its requests,
-- the blob that holds its current manifest, and when the manifest was last
-- stored. No column joins it to an account or a device, and no row holds
-- ciphertext: the manifest is a blob owned by 'backup:<id>'. A backup not
-- stored for 30 days is ended by the sweeper, found through
-- backups_by_update.
CREATE TABLE backups (
  backup_id TEXT PRIMARY KEY,
  public_key BLOB NOT NULL,
  manifest_blob TEXT,
  updated_at INTEGER NOT NULL
) WITHOUT ROWID;

CREATE INDEX backups_by_update ON backups(updated_at);
