CREATE TABLE soundtracks (
  id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL REFERENCES spaces(id),
  folder_id TEXT REFERENCES media_folders(id) ON DELETE SET NULL,
  name TEXT NOT NULL,
  version INTEGER NOT NULL,
  shuffle INTEGER NOT NULL DEFAULT 0,
  volume REAL NOT NULL,
  duck_volume REAL NOT NULL,
  fade_ms INTEGER NOT NULL,
  tracks TEXT NOT NULL DEFAULT '[]',
  updated_at TEXT NOT NULL,
  updated_by TEXT
);
CREATE INDEX soundtracks_space ON soundtracks(space_id);

CREATE TABLE soundtrack_media (
  soundtrack_id TEXT NOT NULL REFERENCES soundtracks(id) ON DELETE CASCADE,
  media_id TEXT NOT NULL REFERENCES media(id),
  PRIMARY KEY (soundtrack_id, media_id)
);
CREATE INDEX soundtrack_media_media ON soundtrack_media(media_id);
