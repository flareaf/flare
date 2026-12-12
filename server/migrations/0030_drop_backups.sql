-- 0030: hosted backups leave Flare (ARCHITECTURE.md §7; docs/guidelines/delivery.md
-- D11-D13). Every blob a backup owns ends now, as `end_owner` ends an
-- owner's blobs; the next blob sweep removes the bytes. Then the table goes.
UPDATE blobs SET expires_at = CAST(strftime('%s', 'now') AS INTEGER)
WHERE owner >= 'backup:' AND owner < 'backup;' AND state <> 'gone'
  AND (expires_at IS NULL OR expires_at > CAST(strftime('%s', 'now') AS INTEGER));

DROP INDEX IF EXISTS backups_by_update;
DROP TABLE IF EXISTS backups;
