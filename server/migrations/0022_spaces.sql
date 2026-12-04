-- Spaces replace libraries, teams and content groups. A space is where content lives and who may touch it; screens
-- belong to spaces. Content, schedules and API keys are test data and are dropped. Screens and devices stay paired.

DELETE FROM notices;
DELETE FROM screen_events;
DELETE FROM api_keys;
DELETE FROM device_authorizations;
UPDATE screens SET fallback_playlist_id = NULL, override_set = 0, override_playlist_id = NULL, override_until = NULL,
  override_set_at = NULL, override_set_by = NULL, override_set_by_name = NULL, override_team_id = NULL;
-- Images lived under a library's prefix; they have to be uploaded again.
UPDATE floor_plans SET image_sha256 = NULL, image_width = NULL, image_height = NULL;
DELETE FROM settings WHERE key = 'org_image';

DELETE FROM schedule_entries;
DELETE FROM playlist_media;
DELETE FROM playlists;

DROP TABLE schedule_entries;
DROP TABLE playlist_media;
DROP TABLE playlist_content_groups;
DROP TABLE playlist_teams;
DROP TABLE screen_content_groups;
DROP TABLE team_content_groups;
DROP TABLE content_groups;
DROP TABLE library_teams;
DROP TABLE media_upload_parts;
DROP TABLE media_uploads;
DROP TABLE media_upload_targets;
DROP TABLE bucket_blobs;
DROP TABLE media;
DROP TABLE media_folders;
DROP TABLE libraries;
DROP TABLE playlists;
DROP TABLE playlist_folders;
DROP TABLE teams;

CREATE TABLE spaces (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  -- All screens are in it, and everyone with a role anywhere has one here.
  everyone INTEGER NOT NULL DEFAULT 0,
  oidc_bindings TEXT NOT NULL DEFAULT '[]',
  quota_bytes INTEGER,
  position INTEGER NOT NULL,
  created_at TEXT NOT NULL
);
INSERT INTO spaces (id, name, position, created_at)
  VALUES ('main', 'Main', 0, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'));

CREATE TABLE space_members (
  space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
  subject TEXT NOT NULL,
  role TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (space_id, subject)
);
CREATE INDEX space_members_subject ON space_members(subject);

-- `email` is stored in lower case.
CREATE TABLE space_invites (
  id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
  email TEXT NOT NULL,
  role TEXT NOT NULL,
  created_by TEXT NOT NULL,
  created_at TEXT NOT NULL,
  UNIQUE (space_id, email)
);
CREATE INDEX space_invites_email ON space_invites(email);

CREATE TABLE screen_spaces (
  screen_id TEXT NOT NULL REFERENCES screens(id) ON DELETE CASCADE,
  space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
  PRIMARY KEY (screen_id, space_id)
);
CREATE INDEX screen_spaces_space ON screen_spaces(space_id);

-- The spaces of screens a device creates for itself later.
CREATE TABLE node_spaces (
  node_id TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
  space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
  PRIMARY KEY (node_id, space_id)
);

CREATE TABLE media_folders (
  id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL REFERENCES spaces(id),
  parent_id TEXT REFERENCES media_folders(id),
  name TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX media_folders_parent ON media_folders(parent_id);
CREATE UNIQUE INDEX media_folders_name ON media_folders(space_id, COALESCE(parent_id, ''), name COLLATE NOCASE);

-- `object_key` is the bucket key: never changed by a rename or move, new for every upload, and shared only by copies.
-- folder_id is null once the file is missing; path keeps where it was.
CREATE TABLE media (
  id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL REFERENCES spaces(id),
  folder_id TEXT REFERENCES media_folders(id),
  name TEXT NOT NULL,
  path TEXT NOT NULL,
  object_key TEXT NOT NULL,
  kind TEXT NOT NULL,
  sha256 TEXT NOT NULL,
  mime TEXT NOT NULL,
  width INTEGER,
  height INTEGER,
  duration_ms INTEGER,
  codec TEXT,
  hdr INTEGER,
  frame_rate REAL,
  source_filename TEXT,
  source_sha256 TEXT,
  thumbnail_sha256 TEXT,
  size INTEGER NOT NULL,
  missing_at TEXT,
  created_by TEXT,
  created_at TEXT NOT NULL
);
CREATE INDEX media_sha ON media(sha256);
CREATE INDEX media_thumbnail_sha256 ON media(thumbnail_sha256);
CREATE INDEX media_source_sha256 ON media(source_sha256);
CREATE INDEX media_space ON media(space_id);
CREATE INDEX media_object_key ON media(object_key);
CREATE UNIQUE INDEX media_name ON media(folder_id, name COLLATE NOCASE) WHERE folder_id IS NOT NULL;

CREATE TABLE playlist_folders (
  id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL REFERENCES spaces(id),
  parent_id TEXT REFERENCES playlist_folders(id),
  name TEXT NOT NULL,
  position INTEGER NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX playlist_folders_space ON playlist_folders(space_id);

CREATE TABLE playlists (
  id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL REFERENCES spaces(id),
  folder_id TEXT REFERENCES playlist_folders(id) ON DELETE SET NULL,
  name TEXT NOT NULL,
  version INTEGER NOT NULL,
  loop INTEGER NOT NULL,
  defaults TEXT NOT NULL,
  items TEXT NOT NULL,
  beds TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  updated_by TEXT
);
CREATE INDEX playlists_space ON playlists(space_id);

CREATE TABLE playlist_media (
  playlist_id TEXT NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
  media_id TEXT NOT NULL REFERENCES media(id),
  PRIMARY KEY (playlist_id, media_id)
);
CREATE INDEX playlist_media_media ON playlist_media(media_id);

-- Multipart uploads in progress.
CREATE TABLE media_uploads (
  id TEXT PRIMARY KEY,
  s3_upload_id TEXT NOT NULL,
  space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
  folder_id TEXT NOT NULL,
  name TEXT NOT NULL,
  replaces TEXT,
  object_key TEXT NOT NULL UNIQUE,
  sha256 TEXT NOT NULL,
  size INTEGER NOT NULL,
  part_size INTEGER NOT NULL,
  part_count INTEGER NOT NULL,
  created_by TEXT NOT NULL,
  created_at TEXT NOT NULL
);

CREATE TABLE media_upload_parts (
  upload_id TEXT NOT NULL REFERENCES media_uploads(id) ON DELETE CASCADE,
  number INTEGER NOT NULL,
  sha256 TEXT NOT NULL,
  PRIMARY KEY (upload_id, number)
);

-- Objects signed (or joined) but not registered as media yet.
CREATE TABLE media_upload_targets (
  object_key TEXT PRIMARY KEY,
  space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
  folder_id TEXT NOT NULL,
  name TEXT NOT NULL,
  replaces TEXT,
  sha256 TEXT NOT NULL,
  size INTEGER NOT NULL,
  created_by TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX media_upload_targets_created_at ON media_upload_targets(created_at);

-- Thumbnails, floor plan images and the org picture: one object per content hash.
CREATE TABLE bucket_blobs (
  sha256 TEXT PRIMARY KEY,
  space_id TEXT REFERENCES spaces(id) ON DELETE SET NULL,
  size INTEGER NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX bucket_blobs_created_at ON bucket_blobs(created_at);

CREATE TABLE schedule_entries (
  id TEXT PRIMARY KEY,
  playlist_id TEXT REFERENCES playlists(id) ON DELETE CASCADE,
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
  created_by TEXT,
  needs_resolution INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

ALTER TABLE screens RENAME COLUMN override_team_id TO override_space_id;
ALTER TABLE screen_events RENAME COLUMN team_id TO space_id;
ALTER TABLE api_keys RENAME COLUMN team_ids TO space_ids;

-- Until an org admin puts them in a space, existing screens play nothing.
INSERT INTO notices (id, kind, screen_id, detail, created_at)
  SELECT lower(hex(randomblob(16))), 'spaceless_screen', id, json_object('screen_name', name),
         strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
  FROM screens;
