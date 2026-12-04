-- Screen groups: a group is a target like a screen, with its own background and schedule.

-- The groups every server has (`all`, `space:<space id>`) are not stored, except for their background.
CREATE TABLE screen_groups (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  fallback_playlist_id TEXT REFERENCES playlists(id) ON DELETE SET NULL,
  -- Members this group's background leaves alone, because something else is their background.
  fallback_skip_screen_ids TEXT NOT NULL DEFAULT '[]',
  fallback_set_at TEXT,
  created_at TEXT NOT NULL
);

CREATE TABLE screen_group_spaces (
  group_id TEXT NOT NULL REFERENCES screen_groups(id) ON DELETE CASCADE,
  space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
  PRIMARY KEY (group_id, space_id)
);

CREATE TABLE screen_group_screens (
  group_id TEXT NOT NULL REFERENCES screen_groups(id) ON DELETE CASCADE,
  screen_id TEXT NOT NULL REFERENCES screens(id) ON DELETE CASCADE,
  PRIMARY KEY (group_id, screen_id)
);
CREATE INDEX screen_group_screens_screen ON screen_group_screens(screen_id);

ALTER TABLE schedule_entries ADD COLUMN group_ids TEXT NOT NULL DEFAULT '[]';
ALTER TABLE schedule_entries ADD COLUMN skip_screen_ids TEXT NOT NULL DEFAULT '[]';

-- Set when a screen's override was made through a group: it holds only while the screen is in that group.
ALTER TABLE screens ADD COLUMN override_group_id TEXT;
