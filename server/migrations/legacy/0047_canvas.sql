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

-- Files only a slide's design names: kept, but not part of what players fetch or the playlist's size.
CREATE TABLE playlist_source_media (
  playlist_id TEXT NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
  media_id TEXT NOT NULL REFERENCES media(id),
  PRIMARY KEY (playlist_id, media_id)
);
CREATE INDEX playlist_source_media_media ON playlist_source_media(media_id);

-- Every file a playlist holds on to. The two tables never share a row.
CREATE VIEW playlist_uses AS
  SELECT playlist_id, media_id FROM playlist_media
  UNION ALL SELECT playlist_id, media_id FROM playlist_source_media;
