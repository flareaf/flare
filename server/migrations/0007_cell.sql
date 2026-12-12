-- 0007: the key this database belongs to (docs/guidelines/cells.md C4;
-- ARCHITECTURE.md D14, D16). One row: the public half of the cell's signing
-- key, written at the first start after this migration and compared at every
-- start after it. A database put beside another cell's key does not start.
CREATE TABLE cell (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  public_key BLOB NOT NULL
);
