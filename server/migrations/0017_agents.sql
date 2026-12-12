-- Pairings and agents (docs/guidelines/agents.md A1 to A5; ARCHITECTURE.md §6, D12).
-- token_once is the one place a token's text is kept: from the approval until
-- the host's first read with its claim or the pairing's expires_at, whichever
-- comes first, and the sweeper clears what nobody read (A2). code_selector is
-- unique among live pairings: an ended pairing holds NULL, so its code is free
-- again. agent_key is the key the host proved when it left its details; NULL
-- until then. pairings holds sealed bytes, so it keeps its rowid.
CREATE TABLE pairings (
  pairing_id TEXT PRIMARY KEY,
  code_selector TEXT UNIQUE,
  hello BLOB NOT NULL,
  claim_hash BLOB NOT NULL,
  answer BLOB,
  details BLOB,
  agent_key BLOB,
  answered_by TEXT,
  reply BLOB,
  state TEXT NOT NULL,
  agent_id TEXT,
  token_once TEXT,
  expires_at INTEGER NOT NULL
);

-- What the freeing of ended pairings reads: only rows that still hold a code
-- or a token, so opening a pairing never scans the ones already cleared.
-- The sweeper's hourly delete reads pairings_by_end.
CREATE INDEX pairings_left_over ON pairings(expires_at)
  WHERE code_selector IS NOT NULL OR token_once IS NOT NULL;
CREATE INDEX pairings_by_end ON pairings(expires_at);

-- An agent's row hangs on its devices row (kind 'agent'): the device row is
-- its key, its mailbox and its key packages; this one is what only an agent
-- has. Of its token the server keeps the selector and the SHA-256.
CREATE TABLE agents (
  agent_id TEXT PRIMARY KEY REFERENCES devices(device_id),
  sponsor_identity BLOB NOT NULL,
  expires_at INTEGER NOT NULL,
  revoked_at INTEGER,
  token_selector TEXT NOT NULL UNIQUE,
  token_hash BLOB NOT NULL,
  rate_per_minute INTEGER NOT NULL
);

CREATE INDEX agents_by_sponsor ON agents(sponsor_identity);
