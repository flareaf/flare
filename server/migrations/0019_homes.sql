-- Homes (docs/guidelines/cells.md C6; ARCHITECTURE.md D14, §9): which cell is
-- each account's home, kept by the directory cell alone. `home_record`
-- writes a row in the transaction that appends the identity key's key-log
-- leaf; `homes_adopt` writes one, with no leaf, for each account made before
-- homes were kept, at start. handles is not touched: it never named
-- accounts. A 32-byte key is most of a row, so the key is the table's own
-- order and is stored once (as in 0003, 0010 and 0015).
CREATE TABLE homes (
  identity_key BLOB PRIMARY KEY,
  home TEXT NOT NULL
) WITHOUT ROWID;
