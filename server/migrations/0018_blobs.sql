-- Blobs and the uploads that fill them (docs/guidelines/delivery.md D11 to
-- D13; ARCHITECTURE.md §5, §7). A blob's bytes are in the backend, never
-- here: a row is an id, a size, a state, an owner, a time and two counts.
-- expires_at is an unfinished upload's deadline, after completion the time
-- the blob stops being served, and for a gone row the time the row goes.
-- owner is the group whose token started the upload, as 'group:<id>',
-- never a member. readers is how many devices were members of that group
-- when the upload completed, NULL when the server keeps files and counts
-- nothing; reads is how many member devices read the last byte with their
-- own signature, each once, as blob_reads records. A gone row keeps its id
-- and its end and nothing else. The tables are small rows found by a text
-- id, so none keeps a rowid.
CREATE TABLE blobs (
  blob_id TEXT PRIMARY KEY,
  size INTEGER,
  state TEXT NOT NULL CHECK (state IN ('uploading', 'complete', 'gone')),
  owner TEXT,
  expires_at INTEGER,
  readers INTEGER,
  reads INTEGER DEFAULT 0
) WITHOUT ROWID;

CREATE INDEX blobs_by_expiry ON blobs(expires_at);

CREATE TABLE uploads (
  upload_id TEXT PRIMARY KEY,
  blob_id TEXT NOT NULL REFERENCES blobs(blob_id) ON DELETE CASCADE,
  length INTEGER NOT NULL,
  offset INTEGER NOT NULL
) WITHOUT ROWID;

CREATE INDEX uploads_by_blob ON uploads(blob_id);

-- Which devices read a blob to its last byte: a device counts once
-- however often it reads. Deleted when the blob is gone.
CREATE TABLE blob_reads (
  blob_id TEXT NOT NULL REFERENCES blobs(blob_id) ON DELETE CASCADE,
  device_id TEXT NOT NULL,
  PRIMARY KEY (blob_id, device_id)
) WITHOUT ROWID;
