-- A downloaded copy being loaded into this organization: one row per upload.
CREATE TABLE imports (
  id TEXT PRIMARY KEY,
  requested_by TEXT NOT NULL,
  requested_by_name TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  status TEXT NOT NULL,
  attempts INTEGER NOT NULL DEFAULT 0,
  size INTEGER NOT NULL,
  part_size INTEGER NOT NULL,
  -- Which bucket the upload went to.
  storage TEXT NOT NULL,
  bytes_done INTEGER NOT NULL DEFAULT 0,
  bytes_total INTEGER NOT NULL DEFAULT 0,
  finished_at TEXT,
  error TEXT,
  result TEXT
);

CREATE TABLE import_parts (
  import_id TEXT NOT NULL REFERENCES imports(id) ON DELETE CASCADE,
  number INTEGER NOT NULL,
  size INTEGER NOT NULL,
  etag TEXT NOT NULL,
  PRIMARY KEY (import_id, number)
);

-- Objects an import has written that no row owns yet; deleted unless it finishes.
CREATE TABLE import_objects (
  object_key TEXT PRIMARY KEY,
  import_id TEXT NOT NULL,
  upload_id TEXT
);
