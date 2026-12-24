-- Blobs stored in a library's bucket: thumbnails and floor plan images.
CREATE TABLE bucket_blobs (
  sha256 TEXT NOT NULL,
  library_id TEXT NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
  size INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (sha256, library_id)
);

CREATE INDEX bucket_blobs_created_at ON bucket_blobs(created_at);
