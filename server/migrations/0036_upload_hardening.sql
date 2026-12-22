-- Objects deleted while a presigned PUT for their key may still work. After `expires_at` the
-- sweep deletes the key again unless a row owns it, so a replayed URL can't leave bytes behind.
CREATE TABLE object_tombstones (
  object_key TEXT PRIMARY KEY,
  expires_at TEXT NOT NULL
);
CREATE INDEX object_tombstones_expires_at ON object_tombstones(expires_at);

-- Whether S3 checked the file's SHA-256. Multipart uploads carry the client's claim only.
ALTER TABLE media ADD COLUMN sha_verified INTEGER NOT NULL DEFAULT 1;
ALTER TABLE media_upload_targets ADD COLUMN sha_verified INTEGER NOT NULL DEFAULT 1;
