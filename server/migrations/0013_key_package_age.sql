-- An ordinary key package is handed out for 56 days after its upload, then
-- deleted (docs/guidelines/keys.md K12). The server never reads a package's
-- lifetime, so it counts from the upload, in server time. A row from before
-- this column has no known age and counts as stale: it is never handed out,
-- the next sweep deletes it, and the device's next upload is told how few
-- wait. The index is the sweeper's: it holds the packages nobody has
-- claimed, oldest upload first.
ALTER TABLE key_packages ADD COLUMN published_at INTEGER NOT NULL DEFAULT 0;
CREATE INDEX key_packages_unclaimed ON key_packages(published_at)
  WHERE last_resort = 0 AND claimed_at IS NULL;
