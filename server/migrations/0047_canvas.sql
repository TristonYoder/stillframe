-- Canvas: playlist sections, and templates with the files they use. Slide, trim and notes live
-- inside `playlists.items`.
ALTER TABLE playlists ADD COLUMN sections TEXT NOT NULL DEFAULT '[]';

CREATE TABLE templates (
  id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL REFERENCES spaces(id),
  name TEXT NOT NULL,
  version INTEGER NOT NULL,
  source TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  updated_by TEXT
);
CREATE INDEX templates_space ON templates(space_id);

CREATE TABLE template_media (
  template_id TEXT NOT NULL REFERENCES templates(id) ON DELETE CASCADE,
  media_id TEXT NOT NULL REFERENCES media(id),
  PRIMARY KEY (template_id, media_id)
);
CREATE INDEX template_media_media ON template_media(media_id);
