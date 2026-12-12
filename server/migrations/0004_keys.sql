-- 0004: key packages and contact tokens (docs/guidelines/keys.md K3;
-- ARCHITECTURE.md D4). A key package is handed out once: claimed_at marks
-- it, and the row is kept so a welcome can name it. The last-resort package
-- is handed out when the others are gone and is never marked. key_packages
-- keeps its rowid: the oldest free package is the lowest. Of a contact
-- token the server holds the hash of the secret half, never the secret.
CREATE TABLE key_packages (
  ref TEXT PRIMARY KEY,
  device_id TEXT NOT NULL REFERENCES devices(device_id),
  bytes BLOB NOT NULL,
  last_resort INTEGER NOT NULL DEFAULT 0,
  claimed_at INTEGER
);

CREATE INDEX key_packages_free ON key_packages(device_id, last_resort, claimed_at);

CREATE TABLE contact_tokens (
  selector TEXT PRIMARY KEY,
  secret_hash BLOB NOT NULL,
  identity_key BLOB NOT NULL REFERENCES accounts(identity_key),
  uses TEXT NOT NULL CHECK (uses IN ('once', 'many')),
  expires_at INTEGER,
  spent_at INTEGER
) WITHOUT ROWID;
