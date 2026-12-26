-- Recently Deleted: one row per thing a person deleted, kept until restored or purged.
CREATE TABLE trash (
  id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
  -- playlist, file or folder
  kind TEXT NOT NULL,
  name TEXT NOT NULL,
  deleted_at TEXT NOT NULL,
  deleted_by TEXT,
  deleted_by_name TEXT,
  data TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX trash_space ON trash(space_id);
CREATE INDEX trash_deleted_at ON trash(deleted_at);

-- A file in Recently Deleted is also marked missing, so players and lists leave it out.
ALTER TABLE media ADD COLUMN trash_id TEXT;
ALTER TABLE media ADD COLUMN trash_folder_id TEXT;
CREATE INDEX media_trash ON media(trash_id) WHERE trash_id IS NOT NULL;
