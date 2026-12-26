-- Downloads of the whole organization: one row per request, removed when the file is.
CREATE TABLE exports (
  id TEXT PRIMARY KEY,
  requested_by TEXT NOT NULL,
  requested_by_name TEXT,
  created_at TEXT NOT NULL,
  include_media INTEGER NOT NULL,
  include_audit_log INTEGER NOT NULL,
  status TEXT NOT NULL,
  attempts INTEGER NOT NULL DEFAULT 0,
  finished_at TEXT,
  expires_at TEXT,
  object_key TEXT,
  upload_id TEXT,
  -- Which bucket the file went to; a storage move leaves it behind.
  storage TEXT,
  size INTEGER NOT NULL DEFAULT 0,
  bytes_done INTEGER NOT NULL DEFAULT 0,
  bytes_total INTEGER NOT NULL DEFAULT 0,
  files INTEGER NOT NULL DEFAULT 0,
  missing_files INTEGER NOT NULL DEFAULT 0,
  error TEXT
);

-- Files of removed or abandoned copies that storage has not let go of yet.
CREATE TABLE export_leftovers (
  object_key TEXT PRIMARY KEY,
  upload_id TEXT,
  storage TEXT NOT NULL,
  tries INTEGER NOT NULL DEFAULT 0,
  retry_at TEXT NOT NULL
);
