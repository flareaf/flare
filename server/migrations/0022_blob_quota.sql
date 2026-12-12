-- 0022: what a group holds in blobs (docs/guidelines/delivery.md D13). A
-- start sums the declared sizes of its group's blobs not yet ended,
-- uploading or complete; this index serves that sum and the operator's
-- end of a group's blobs without reading the rest of the table.
CREATE INDEX blobs_by_owner ON blobs(owner, expires_at, size) WHERE state <> 'gone';
