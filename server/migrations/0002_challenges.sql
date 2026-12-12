-- 0002: the nonces request signatures carry (docs/guidelines/keys.md K1).
-- keyid is NULL until a key first signs with the nonce; after that the nonce
-- is that key's alone.
CREATE TABLE challenges (
  nonce TEXT PRIMARY KEY,
  keyid TEXT,
  expires_at INTEGER NOT NULL
) WITHOUT ROWID;
