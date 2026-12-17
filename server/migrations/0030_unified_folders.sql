-- Merge playlist_folders into media_folders so one folder tree holds both media and playlists.
ALTER TABLE media_folders ADD COLUMN position INTEGER NOT NULL DEFAULT 0;

CREATE TEMP TABLE _pf_path(
  id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL,
  parent_id TEXT,
  name TEXT NOT NULL,
  position INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  norm_path TEXT NOT NULL,
  depth INTEGER NOT NULL
);

WITH RECURSIVE walk(id, space_id, parent_id, name, position, created_at, norm_path, depth) AS (
  SELECT id, space_id, parent_id, name, position, created_at, lower(trim(name)), 0
  FROM playlist_folders WHERE parent_id IS NULL
  UNION ALL
  SELECT f.id, f.space_id, f.parent_id, f.name, f.position, f.created_at,
         w.norm_path || '/' || lower(trim(f.name)), w.depth + 1
  FROM playlist_folders f JOIN walk w ON f.parent_id = w.id
)
INSERT INTO _pf_path(id, space_id, parent_id, name, position, created_at, norm_path, depth)
SELECT id, space_id, parent_id, name, position, created_at, norm_path, depth FROM walk;

CREATE TEMP TABLE _mf_path(id TEXT PRIMARY KEY, space_id TEXT NOT NULL, norm_path TEXT NOT NULL);
WITH RECURSIVE walk(id, space_id, parent_id, norm_path) AS (
  SELECT id, space_id, parent_id, lower(trim(name)) FROM media_folders WHERE parent_id IS NULL
  UNION ALL
  SELECT f.id, f.space_id, f.parent_id, w.norm_path || '/' || lower(trim(f.name))
  FROM media_folders f JOIN walk w ON f.parent_id = w.id
)
INSERT INTO _mf_path(id, space_id, norm_path) SELECT id, space_id, norm_path FROM walk;

-- Map each playlist folder to the surviving media folder (matched) or itself (new).
-- Duplicates (same space+path) map to one canonical playlist folder.
CREATE TEMP TABLE _pf_map(old_id TEXT PRIMARY KEY, new_id TEXT NOT NULL);
INSERT INTO _pf_map(old_id, new_id)
SELECT p.id, COALESCE(
  (SELECT m.id FROM _mf_path m WHERE m.space_id = p.space_id AND m.norm_path = p.norm_path LIMIT 1),
  (SELECT p2.id FROM _pf_path p2 WHERE p2.space_id = p.space_id AND p2.norm_path = p.norm_path
   ORDER BY p2.depth ASC, p2.id ASC LIMIT 1)
)
FROM _pf_path p;

-- Insert playlist folders that have no matching media folder. Parents are mapped first.
INSERT INTO media_folders(id, space_id, parent_id, name, position, created_at)
SELECT p.id, p.space_id,
       CASE WHEN p.parent_id IS NULL THEN NULL
            ELSE (SELECT new_id FROM _pf_map WHERE old_id = p.parent_id) END,
       p.name, p.position, p.created_at
FROM _pf_path p
WHERE p.id = (SELECT new_id FROM _pf_map WHERE old_id = p.id)
  AND NOT EXISTS (
    SELECT 1 FROM _mf_path m WHERE m.space_id = p.space_id AND m.norm_path = p.norm_path
  )
ORDER BY p.depth ASC;

-- Save screen/group playlist refs that block dropping playlists.
CREATE TEMP TABLE _screen_pl(id TEXT PRIMARY KEY, fallback_playlist_id TEXT);
INSERT INTO _screen_pl(id, fallback_playlist_id)
SELECT id, fallback_playlist_id FROM screens WHERE fallback_playlist_id IS NOT NULL;
UPDATE screens SET fallback_playlist_id = NULL WHERE fallback_playlist_id IS NOT NULL;

CREATE TEMP TABLE _sg_pl(id TEXT PRIMARY KEY, fallback_playlist_id TEXT);
INSERT INTO _sg_pl(id, fallback_playlist_id)
SELECT id, fallback_playlist_id FROM screen_groups WHERE fallback_playlist_id IS NOT NULL;
UPDATE screen_groups SET fallback_playlist_id = NULL WHERE fallback_playlist_id IS NOT NULL;

-- Recreate playlists so folder_id references media_folders, not playlist_folders.
CREATE TABLE playlists_new (
  id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL REFERENCES spaces(id),
  folder_id TEXT REFERENCES media_folders(id) ON DELETE SET NULL,
  name TEXT NOT NULL,
  version INTEGER NOT NULL,
  loop INTEGER NOT NULL,
  defaults TEXT NOT NULL,
  items TEXT NOT NULL,
  beds TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  updated_by TEXT
);
INSERT INTO playlists_new(id, space_id, folder_id, name, version, loop, defaults, items, beds, updated_at, updated_by)
SELECT id, space_id,
       CASE WHEN folder_id IS NULL THEN NULL
            ELSE (SELECT new_id FROM _pf_map WHERE old_id = folder_id) END,
       name, version, loop, defaults, items, beds, updated_at, updated_by
FROM playlists;

CREATE TABLE schedule_entries_new (
  id TEXT PRIMARY KEY,
  playlist_id TEXT REFERENCES playlists_new(id) ON DELETE CASCADE,
  title TEXT,
  screen_ids TEXT NOT NULL DEFAULT '[]',
  kind TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1,
  days TEXT NOT NULL DEFAULT '[]',
  start_time TEXT,
  end_time TEXT,
  starts_on TEXT,
  ends_on TEXT,
  skip_dates TEXT NOT NULL DEFAULT '[]',
  starts_at TEXT,
  ends_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  group_ids TEXT NOT NULL DEFAULT '[]',
  skip_screen_ids TEXT NOT NULL DEFAULT '[]',
  created_by TEXT,
  needs_resolution INTEGER NOT NULL DEFAULT 0
);
INSERT INTO schedule_entries_new(id, playlist_id, title, screen_ids, kind, enabled, days, start_time, end_time, starts_on, ends_on, skip_dates, starts_at, ends_at, created_at, updated_at, group_ids, skip_screen_ids, created_by, needs_resolution)
SELECT id, playlist_id, title, screen_ids, kind, enabled, days, start_time, end_time, starts_on, ends_on, skip_dates, starts_at, ends_at, created_at, updated_at, group_ids, skip_screen_ids, created_by, needs_resolution FROM schedule_entries;

CREATE TABLE playlist_media_new (
  playlist_id TEXT NOT NULL REFERENCES playlists_new(id) ON DELETE CASCADE,
  media_id TEXT NOT NULL REFERENCES media(id),
  PRIMARY KEY (playlist_id, media_id)
);
INSERT INTO playlist_media_new(playlist_id, media_id) SELECT playlist_id, media_id FROM playlist_media;

DROP TABLE playlist_media;
DROP TABLE schedule_entries;
DROP TABLE playlists;
DROP TABLE playlist_folders;

ALTER TABLE playlists_new RENAME TO playlists;
ALTER TABLE schedule_entries_new RENAME TO schedule_entries;
ALTER TABLE playlist_media_new RENAME TO playlist_media;

CREATE INDEX playlists_space ON playlists(space_id);
CREATE INDEX playlist_media_media ON playlist_media(media_id);

-- Restore saved playlist refs.
UPDATE screens SET fallback_playlist_id = (SELECT fallback_playlist_id FROM _screen_pl WHERE _screen_pl.id = screens.id)
WHERE id IN (SELECT id FROM _screen_pl);
UPDATE screen_groups SET fallback_playlist_id = (SELECT fallback_playlist_id FROM _sg_pl WHERE _sg_pl.id = screen_groups.id)
WHERE id IN (SELECT id FROM _sg_pl);

DROP TABLE _screen_pl;
DROP TABLE _sg_pl;
DROP TABLE _pf_map;
DROP TABLE _mf_path;
DROP TABLE _pf_path;
