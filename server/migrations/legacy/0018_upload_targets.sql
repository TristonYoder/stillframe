-- Single-PUT targets that were signed but whose file has not been registered yet.
CREATE TABLE media_upload_targets (
  library_id TEXT NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
  path TEXT NOT NULL,
  sha256 TEXT NOT NULL,
  size INTEGER NOT NULL,
  created_by TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (library_id, path)
);

CREATE INDEX media_upload_targets_created_at ON media_upload_targets(created_at);
