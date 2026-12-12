-- 0026: contact grants (docs/guidelines/keys.md K3, K4; ARCHITECTURE.md
-- D4, §7). Each account's devices address a slot by its blinded value.
-- A slot is ready, live or revoked: the cell never knows whether a
-- revocation was a block or a removal. It keeps its generation after
-- revocation, but not its old selector. Both tables go with their account.
CREATE TABLE contact_reach (
  identity_key BLOB NOT NULL REFERENCES accounts(identity_key) ON DELETE CASCADE,
  slot BLOB NOT NULL CHECK (length(slot) = 32),
  generation INTEGER NOT NULL CHECK (typeof(generation) = 'integer' AND generation > 0),
  status TEXT NOT NULL CHECK (status IN ('ready', 'live', 'revoked')),
  selector TEXT UNIQUE REFERENCES contact_tokens(selector),
  legacy_commitment BLOB REFERENCES reach_selector_commitments(commitment),
  CHECK ((status = 'live') = (selector IS NOT NULL)),
  PRIMARY KEY (identity_key, slot)
) WITHOUT ROWID;

-- Reserve a managed selector at mint time so revocation needs no quota.
-- A legacy selector is reserved when a slot retires it, whether or not its
-- registration has arrived, so a late registration of it is refused.
-- The cell-wide reservation index keeps no account or clear selector.
CREATE TABLE reach_selector_commitments (
  commitment BLOB PRIMARY KEY CHECK (length(commitment) = 32)
) WITHOUT ROWID;

CREATE TABLE contact_reach_usage (
  identity_key BLOB PRIMARY KEY REFERENCES accounts(identity_key) ON DELETE CASCADE,
  slots INTEGER NOT NULL CHECK (slots >= 0),
  minted INTEGER NOT NULL CHECK (minted >= 0)
) WITHOUT ROWID;
